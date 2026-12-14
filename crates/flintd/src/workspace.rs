//! Workspace helpers that don't need daemon state: on-disk secret storage
//! (0600, outside VM disks), host git inspection/packing, and direct guest
//! agent ops used to populate `/work` and pull branches back.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use flint_agent_client::{AgentClient, ExecResult};
use flint_proto::ExecOptions;

use crate::config::Config;
use crate::error::{DResult, DaemonError};

fn workspace_dir(cfg: &Config, name: &str) -> PathBuf {
    cfg.data_dir.join("workspaces").join(name)
}

fn secrets_path(cfg: &Config, name: &str) -> PathBuf {
    workspace_dir(cfg, name).join("secrets.json")
}

pub fn valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && name.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Persist a workspace's secrets in a 0600 file under the data dir (never in
/// the VM disk, labels, env or state DB).
pub fn write_secrets(cfg: &Config, name: &str, secrets: &BTreeMap<String, String>) -> DResult<()> {
    let dir = workspace_dir(cfg, name);
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let path = secrets_path(cfg, name);
    let tmp = path.with_extension("json.tmp");
    let data =
        serde_json::to_vec(secrets).map_err(|e| DaemonError::internal(format!("secrets: {e}")))?;
    std::fs::write(&tmp, data)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn read_secrets(cfg: &Config, name: &str) -> BTreeMap<String, String> {
    std::fs::read(secrets_path(cfg, name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn remove_secrets(cfg: &Config, name: &str) {
    let _ = std::fs::remove_dir_all(workspace_dir(cfg, name));
}

pub fn secrets_file(cfg: &Config, name: &str) -> PathBuf {
    secrets_path(cfg, name)
}

pub fn looks_like_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("git@") || (s.ends_with(".git") && !Path::new(s).exists())
}

pub fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve a local repo path to its git top level; errors if it isn't a repo.
pub fn git_root(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = run_git(&abs, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(root))
}

pub fn git_head(repo: &Path) -> Result<String, String> {
    run_git(repo, &["rev-parse", "--verify", "HEAD"])
}

pub fn git_is_repo(path: &Path) -> bool {
    run_git(path, &["rev-parse", "--git-dir"]).is_ok()
}

/// Tar the repo's tracked + untracked-not-ignored files plus `.git`, preserving
/// the working tree as-is (uncommitted changes included).
pub fn pack_repo(repo: &Path) -> Result<Vec<u8>, String> {
    let files = run_git(
        repo,
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    )?;
    let tmp = std::env::temp_dir().join(format!(
        "flint-repo-list-{}-{}.txt",
        std::process::id(),
        flint_api::now_ms()
    ));
    let mut list = files;
    if !list.is_empty() && !list.ends_with('\n') {
        list.push('\n');
    }
    list.push_str(".git\n");
    std::fs::write(&tmp, list).map_err(|e| format!("write file list: {e}"))?;
    let out = Command::new("tar")
        .arg("-C")
        .arg(repo)
        .args(["-cf", "-", "-T"])
        .arg(&tmp)
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .output();
    let _ = std::fs::remove_file(&tmp);
    let out = out.map_err(|e| format!("cannot run tar: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// Stream a repo tar from the host `tar` process into a guest temp file via
/// chunked `write_file` frames, then extract it in the guest. This avoids both
/// a multi-hundred-MB host buffer and the 1 MiB protocol frame limit, and it
/// does not grow the agent's exec stdin buffer (the agent writes each chunk to
/// disk as it arrives).
pub fn unpack_repo_streaming(uds: &Path, repo: &Path) -> Result<(), String> {
    // Create the private file as the image USER. The agent's write_file
    // truncates in place, preserving ownership even though PID 1 is root.
    let temp = guest_run(
        uds,
        vec!["mktemp".into(), "/tmp/flint-repo.XXXXXXXX".into()],
        None,
        None,
    )
    .map_err(|e| format!("guest mktemp: {e}"))?;
    let guest_tar = std::str::from_utf8(&temp.stdout).unwrap_or("").trim();
    if !temp.success() || !guest_tar.starts_with("/tmp/flint-repo.") || guest_tar[5..].contains('/')
    {
        return Err("cannot create private repo archive in guest /tmp (requires mktemp)".into());
    }
    let files = run_git(
        repo,
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    )?;
    let tmp = std::env::temp_dir().join(format!(
        "flint-repo-list-{}-{}.txt",
        std::process::id(),
        flint_api::now_ms()
    ));
    let mut list = files;
    if !list.is_empty() && !list.ends_with('\n') {
        list.push('\n');
    }
    list.push_str(".git\n");
    std::fs::write(&tmp, list).map_err(|e| format!("write file list: {e}"))?;
    let mut tar = match Command::new("tar")
        .arg("-C")
        .arg(repo)
        .args(["-cf", "-", "-T"])
        .arg(&tmp)
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("cannot run tar: {e}"));
        }
    };
    let mut stdout = tar.stdout.take().expect("tar stdout");
    let mut host_done = false;
    let result = (|| -> Result<(), String> {
        let mut client = guest_connect(uds).map_err(|e| format!("guest agent: {e}"))?;
        client
            .set_timeout(Some(Duration::from_secs(300)))
            .map_err(|e| format!("guest agent timeout: {e}"))?;
        let uploaded = client
            .write_file_from(guest_tar, Some(0o600), true, &mut stdout)
            .map_err(|e| format!("guest repo upload: {e}"))?;
        if uploaded == 0 {
            return Err("guest repo upload wrote no bytes".into());
        }
        drop(stdout);
        let status = tar.wait().map_err(|e| format!("tar wait: {e}"))?;
        host_done = true;
        let mut tar_err = String::new();
        if let Some(mut e) = tar.stderr.take() {
            let _ = e.read_to_string(&mut tar_err);
        }
        // One operation per connection: the write_file connection is closed by
        // the agent after its `written` reply, so extract on a fresh one.
        let mut cleaner = guest_connect(uds).ok().inspect(|c| {
            let _ = c.set_timeout(Some(Duration::from_secs(30)));
        });
        if !status.success() {
            if let Some(c) = cleaner.as_mut() {
                let _ = c.run(
                    vec!["rm".into(), "-f".into(), guest_tar.into()],
                    ExecOptions::default(),
                );
            }
            return Err(format!("tar failed: {}", tar_err.trim()));
        }
        let mut extractor = guest_connect(uds).map_err(|e| format!("guest agent: {e}"))?;
        extractor
            .set_timeout(Some(Duration::from_secs(300)))
            .map_err(|e| format!("guest agent timeout: {e}"))?;
        let extract = extractor
            .run(
                vec![
                    "tar".into(),
                    // Ignore host UIDs, including when extracting as root.
                    "-xof".into(),
                    guest_tar.into(),
                    "-C".into(),
                    "/work".into(),
                ],
                ExecOptions::default(),
            )
            .map_err(|e| format!("guest tar: {e}"))?;
        if let Some(c) = cleaner.as_mut() {
            let _ = c.run(
                vec!["rm".into(), "-f".into(), guest_tar.into()],
                ExecOptions::default(),
            );
        }
        if !extract.success() {
            return Err(format!(
                "guest tar failed: {}",
                String::from_utf8_lossy(&extract.stderr).trim()
            ));
        }
        Ok(())
    })();
    if !host_done {
        let _ = tar.kill();
        let _ = tar.wait();
    }
    let _ = std::fs::remove_file(&tmp);
    result
}

pub fn guest_connect(uds: &Path) -> std::io::Result<AgentClient> {
    let c = AgentClient::connect_timeout(uds, Duration::from_secs(5))?;
    c.set_timeout(Some(Duration::from_secs(120)))?;
    Ok(c)
}

/// Run one command in the guest directly through the agent (bypasses the
/// streaming HTTP path; used by workspace setup/diff/pull).
pub fn guest_run(
    uds: &Path,
    argv: Vec<String>,
    cwd: Option<&str>,
    input: Option<&[u8]>,
) -> std::io::Result<ExecResult> {
    let mut c = guest_connect(uds)?;
    let opts = ExecOptions {
        cwd: cwd.map(str::to_string),
        ..Default::default()
    };
    match input {
        Some(bytes) => c.run_with_input(argv, opts, bytes),
        None => c.run(argv, opts),
    }
}

pub fn guest_read(uds: &Path, path: &str) -> std::io::Result<Vec<u8>> {
    let mut c = guest_connect(uds)?;
    let (_, data) = c.read_file(path)?;
    Ok(data)
}

/// Prepare `/work` in the running guest: create it, and for `copy`/`url`
/// populate the git checkout. Returns the checkout's base commit.
pub fn setup_guest_repo(
    uds: &Path,
    mode: &str,
    source: &str,
    host_repo: Option<&Path>,
    base: Option<&str>,
) -> Result<Option<String>, String> {
    let mk = guest_run(
        uds,
        vec!["mkdir".into(), "-p".into(), "/work".into()],
        None,
        None,
    )
    .map_err(|e| format!("guest agent: {e}"))?;
    if !mk.success() {
        return Err(format!(
            "mkdir /work failed: {}",
            String::from_utf8_lossy(&mk.stderr).trim()
        ));
    }
    if mode == "none" {
        return Ok(None);
    }
    let gv = guest_run(uds, vec!["git".into(), "--version".into()], None, None)
        .map_err(|e| format!("cannot run git in the guest ({e}); try --image agent"))?;
    if !gv.success() {
        return Err(
            "workspace --repo needs git in the guest image (use --image agent, or an image with git)"
                .into(),
        );
    }
    match mode {
        "copy" => {
            let repo = host_repo.ok_or_else(|| "missing host repo path".to_string())?;
            unpack_repo_streaming(uds, repo)?;
            let r = guest_run(
                uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    "/work".into(),
                    "rev-parse".into(),
                    "--verify".into(),
                    "HEAD".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !r.success() {
                return Err(format!(
                    "guest /work is not a git checkout: {}",
                    String::from_utf8_lossy(&r.stderr).trim()
                ));
            }
            let head = String::from_utf8_lossy(&r.stdout).trim().to_string();
            Ok(Some(base.map(str::to_string).unwrap_or(head)))
        }
        "url" => {
            let r = guest_run(
                uds,
                vec![
                    "git".into(),
                    "clone".into(),
                    "--".into(),
                    source.to_string(),
                    "/work".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !r.success() {
                return Err(format!(
                    "git clone failed: {}",
                    String::from_utf8_lossy(&r.stderr).trim()
                ));
            }
            let r = guest_run(
                uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    "/work".into(),
                    "rev-parse".into(),
                    "--verify".into(),
                    "HEAD".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !r.success() {
                return Err(format!(
                    "git clone left no HEAD: {}",
                    String::from_utf8_lossy(&r.stderr).trim()
                ));
            }
            Ok(Some(String::from_utf8_lossy(&r.stdout).trim().to_string()))
        }
        other => Err(format!("unknown repo mode {other}")),
    }
}

pub fn err_from(result: &ExecResult, what: &str) -> DaemonError {
    let detail = String::from_utf8_lossy(&result.stderr).trim().to_string();
    DaemonError::internal(format!(
        "{what} failed (exit {:?}){}",
        result.code,
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        }
    ))
}

/// Host-side post-fetch check helper for `pull`.
pub fn branch_exists(host_repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(host_repo)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::resolve(true, Some(dir.path().to_path_buf()));
        cfg.data_dir = dir.path().to_path_buf();
        let mut map = BTreeMap::new();
        map.insert("API_KEY".to_string(), "s3cret".to_string());
        write_secrets(&cfg, "demo", &map).unwrap();
        let path = secrets_file(&cfg, "demo");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(read_secrets(&cfg, "demo"), map);
        remove_secrets(&cfg, "demo");
        assert!(read_secrets(&cfg, "demo").is_empty());
    }

    #[test]
    fn packs_tracked_untracked_and_git() {
        let dir = tempfile::tempdir().unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        if !out.success() {
            return;
        }
        std::fs::write(dir.path().join("tracked.txt"), "hello\n").unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "no\n").unwrap();
        let tar = pack_repo(dir.path()).unwrap();
        assert!(!tar.is_empty());
        // Sanity: tar lists the tracked, untracked and .git entries.
        let mut child = Command::new("tar")
            .args(["-tf", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(&tar).unwrap();
        let listing =
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).to_string();
        assert!(listing.contains("tracked.txt"), "{listing}");
        assert!(listing.contains("untracked.txt"), "{listing}");
        assert!(listing.contains(".git/"), "{listing}");
        assert!(!listing.contains("ignored.txt"), "{listing}");
    }
}
