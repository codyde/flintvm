//! Streaming commands: exec, shell, cp, logs.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flint_api::{ExecRequest, VmInfo};

use crate::Ctx;
use crate::error::CliError;
use crate::term;

pub fn exec(ctx: &Ctx, args: crate::ExecArgs) -> Result<i32, CliError> {
    if args.cmd.is_empty() && !args.tty {
        return Err(CliError::new("exec needs a command").hint(
            "for example `flintvm exec NAME -- uname -a`, or `flintvm exec -t NAME` for a shell",
        ));
    }
    let vm = ctx
        .client
        .get_vm(&args.name)
        .map_err(CliError::from_client)?;
    if !vm.agent {
        return Err(
            CliError::new(format!("VM {} has no reachable guest agent", vm.name))
                .hint(format!("`flintvm logs {}` shows the console", vm.name)),
        );
    }

    if args.tty {
        let argv = if args.cmd.is_empty() {
            vec![flint_api::env::var("SHELL").unwrap_or_else(|| "/bin/sh".into())]
        } else {
            args.cmd
        };
        let (rows, cols) = term::size();
        let req = ExecRequest {
            argv,
            tty: true,
            rows: Some(rows),
            cols: Some(cols),
            cwd: args.workdir,
            user: args.user,
            ..Default::default()
        };
        let session = ctx
            .client
            .shell(&vm.name, &req)
            .map_err(CliError::from_client)?;
        term::attach(session, &ctx.ui)?;
        return Ok(0);
    }

    if args.detach {
        let req = ExecRequest {
            argv: args.cmd,
            cwd: args.workdir,
            user: args.user,
            detach: true,
            ..Default::default()
        };
        let pid = ctx
            .client
            .exec_detached(&vm.name, &req)
            .map_err(CliError::from_client)?;
        if ctx.json {
            println!("{}", serde_json::json!({"pid": pid}));
        } else {
            println!("{pid}");
        }
        return Ok(0);
    }
    // Stream stdin as an HTTP chunked body; reading to EOF first made piped
    // input wait for the producer to finish before the guest saw any bytes.
    let stdin: Option<Box<dyn Read + Send>> = if std::io::stdin().is_terminal() {
        None
    } else {
        Some(Box::new(std::io::stdin()))
    };
    let req = ExecRequest {
        argv: args.cmd,
        cwd: args.workdir,
        user: args.user,
        ..Default::default()
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let mut broken_pipe = false;
    let mut agent_error: Option<String> = None;
    let status = ctx
        .client
        .exec_streaming(&vm.name, &req, stdin, |ev| match ev {
            flint_api::ExecEvent::Stdout(d) => {
                if !broken_pipe && out.write_all(&d).is_err() {
                    broken_pipe = true;
                }
                let _ = out.flush();
            }
            flint_api::ExecEvent::Stderr(d) => {
                if !broken_pipe && err.write_all(&d).is_err() {
                    broken_pipe = true;
                }
                let _ = err.flush();
            }
            flint_api::ExecEvent::Error(m) => agent_error = Some(m),
            flint_api::ExecEvent::Exit { .. } => {}
        })
        .map_err(CliError::from_client)?;
    let _ = out.flush();
    let _ = err.flush();
    if let Some(m) = agent_error {
        return Err(CliError::new(m).hint("`flintvm logs` shows the guest console"));
    }
    Ok(if broken_pipe { 0 } else { status.code() })
}

pub fn shell(ctx: &Ctx, args: crate::ShellArgs) -> Result<i32, CliError> {
    let argv = if args.cmd.is_empty() {
        vec![flint_api::env::var("SHELL").unwrap_or_else(|| "/bin/sh".into())]
    } else {
        args.cmd
    };
    let (rows, cols) = term::size();
    let req = ExecRequest {
        argv,
        tty: true,
        rows: Some(rows),
        cols: Some(cols),
        ..Default::default()
    };
    let session = ctx
        .client
        .shell(&args.name, &req)
        .map_err(CliError::from_client)?;
    term::attach(session, &ctx.ui)?;
    Ok(0)
}

/// Copy a file or directory. Directories go through `tar` over exec.
pub fn cp(ctx: &Ctx, args: crate::CpArgs) -> Result<i32, CliError> {
    let src_remote = remote_side(&args.src);
    let dst_remote = remote_side(&args.dst);
    match (src_remote, dst_remote) {
        (Some((vm, guest)), None) => {
            let vm_info = ctx.client.get_vm(&vm).map_err(CliError::from_client)?;
            let mut dst = PathBuf::from(&args.dst);
            if args.dst.ends_with('/') || dst.is_dir() {
                let base = Path::new(&guest)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "copied".into());
                dst = dst.join(base);
            }
            if let Some(parent) = dst.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    CliError::new(format!("cannot create {}: {e}", parent.display()))
                })?;
            }
            match ctx.client.download(&vm_info.name, &guest) {
                Ok(data) => {
                    std::fs::write(&dst, &data).map_err(|e| {
                        CliError::new(format!("cannot write {}: {e}", dst.display()))
                    })?;
                    if !ctx.quiet {
                        let remote = format!("{vm}:{guest}");
                        ctx.ui.say(&format!(
                            "{} {}  {remote} → {}",
                            ctx.ui.green("✓"),
                            human_bytes(data.len() as u64),
                            dst.display()
                        ));
                    }
                    Ok(0)
                }
                Err(e) if e.status() == Some(400) => {
                    // Not a regular file: try the directory path.
                    std::fs::create_dir_all(&dst).map_err(|err| {
                        CliError::new(format!("cannot create {}: {err}", dst.display()))
                    })?;
                    let tar = exec_capture(
                        ctx,
                        &vm_info,
                        &[
                            "tar".into(),
                            "-cf".into(),
                            "-".into(),
                            "-C".into(),
                            guest.clone(),
                            ".".into(),
                        ],
                        None,
                    )?;
                    if tar.code != 0 {
                        return Err(CliError::new(format!(
                            "cannot copy {vm}:{guest}: {}",
                            String::from_utf8_lossy(&tar.stderr).trim()
                        ))
                        .hint("flintvm cp copies files and directories; the guest needs tar"));
                    }
                    extract_tar(&dst, &tar.stdout)?;
                    if !ctx.quiet {
                        let remote = format!("{vm}:{guest}/");
                        ctx.ui.say(&format!(
                            "{} {}  {remote} → {}",
                            ctx.ui.green("✓"),
                            human_bytes(tar.stdout.len() as u64),
                            dst.display()
                        ));
                    }
                    Ok(0)
                }
                Err(e) => Err(CliError::from_client(e)),
            }
        }
        (None, Some((vm, guest))) => {
            let src = PathBuf::from(&args.src);
            let vm_info = ctx.client.get_vm(&vm).map_err(CliError::from_client)?;
            if src.is_dir() {
                let tar = create_tar(&src)?;
                let mkdir = exec_capture(
                    ctx,
                    &vm_info,
                    &["mkdir".into(), "-p".into(), guest.clone()],
                    None,
                )?;
                if mkdir.code != 0 {
                    return Err(CliError::new(format!(
                        "cannot create {vm}:{guest}: {}",
                        String::from_utf8_lossy(&mkdir.stderr).trim()
                    )));
                }
                let unpack = exec_capture(
                    ctx,
                    &vm_info,
                    &[
                        "tar".into(),
                        "-xf".into(),
                        "-".into(),
                        "-C".into(),
                        guest.clone(),
                    ],
                    Some(tar.clone()),
                )?;
                if unpack.code != 0 {
                    return Err(CliError::new(format!(
                        "cannot unpack into {vm}:{guest}: {}",
                        String::from_utf8_lossy(&unpack.stderr).trim()
                    ))
                    .hint("the guest image needs tar (busybox tar is fine)"));
                }
                if !ctx.quiet {
                    ctx.ui.say(&format!(
                        "{} {}  {} → {vm}:{guest}",
                        ctx.ui.green("✓"),
                        human_bytes(tar.len() as u64),
                        src.display()
                    ));
                }
                return Ok(0);
            }
            let data = std::fs::read(&src)
                .map_err(|e| CliError::new(format!("cannot read {}: {e}", src.display())))?;
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&src)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o644);
            ctx.client
                .upload(&vm, &guest, mode, &data)
                .map_err(CliError::from_client)?;
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {} → {vm}:{guest}",
                    ctx.ui.green("✓"),
                    human_bytes(data.len() as u64),
                    src.display()
                ));
            }
            Ok(0)
        }
        (Some(_), Some(_)) => Err(
            CliError::new("copying between two VMs is not supported yet")
                .hint("copy through the host: `flintvm cp a:/x .` then `flintvm cp ./x b:/x`"),
        ),
        (None, None) => Err(CliError::new("one side of cp must be NAME:/path")
            .hint("for example `flintvm cp ./file.txt web:/tmp/file.txt`")),
    }
}

fn create_tar(dir: &Path) -> Result<Vec<u8>, CliError> {
    let out = Command::new("tar")
        // macOS tar otherwise embeds extended attributes as `._name` files,
        // which then appear in the guest as junk.
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "-", "-C"])
        .arg(dir)
        .arg(".")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| CliError::new(format!("cannot run tar: {e}")))?;
    if !out.status.success() {
        return Err(CliError::new(format!(
            "tar failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn extract_tar(dir: &Path, data: &[u8]) -> Result<(), CliError> {
    let mut child = Command::new("tar")
        .args(["-xf", "-", "-C"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CliError::new(format!("cannot run tar: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(data)
            .map_err(|e| CliError::new(format!("tar stdin: {e}")))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| CliError::new(format!("tar: {e}")))?;
    if !out.status.success() {
        return Err(CliError::new(format!(
            "tar extract failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

struct Captured {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: i32,
}

fn exec_capture(
    ctx: &Ctx,
    vm: &VmInfo,
    argv: &[String],
    stdin: Option<Vec<u8>>,
) -> Result<Captured, CliError> {
    let req = ExecRequest {
        argv: argv.to_vec(),
        ..Default::default()
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut on = |ev| match ev {
        flint_api::ExecEvent::Stdout(d) => stdout.extend_from_slice(&d),
        flint_api::ExecEvent::Stderr(d) => stderr.extend_from_slice(&d),
        flint_api::ExecEvent::Error(m) => stderr.extend_from_slice(m.as_bytes()),
        flint_api::ExecEvent::Exit { .. } => {}
    };
    let status = match stdin.as_deref() {
        // Large payloads (directory tarballs) bypass the JSON body limit.
        Some(bytes) => ctx.client.exec_with_stdin(&vm.name, &req, bytes, &mut on),
        None => ctx.client.exec(&vm.name, &req, &mut on),
    }
    .map_err(CliError::from_client)?;
    Ok(Captured {
        stdout,
        stderr,
        code: status.code(),
    })
}

fn remote_side(arg: &str) -> Option<(String, String)> {
    // A remote side is `name:/path` where the name is a VM name, so the prefix
    // must not look like an absolute path, a relative path or a URL scheme.
    if arg.contains("://") {
        return None;
    }
    let (name, path) = arg.split_once(':')?;
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return None;
    }
    if !path.starts_with('/') {
        return None;
    }
    Some((name.to_string(), path.to_string()))
}

/// `flintvm connect NAME PORT`: raw stdio ↔ guest vsock port, like `nc`.
pub fn connect(ctx: &Ctx, args: crate::ConnectArgs) -> Result<i32, CliError> {
    let session = ctx
        .client
        .connect_guest(&args.name, args.port)
        .map_err(CliError::from_client)?;
    let mut writer = session
        .try_clone()
        .map_err(|e| CliError::new(format!("connect: {e}")))?;
    let writer_thread = std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let _ = std::io::copy(&mut stdin, &mut writer);
        let _ = writer.flush();
        // stdin EOF is a write-side half-close, not a reason to close the
        // response direction: the guest can finish replying and then close.
        writer.shutdown_write();
    });
    let mut reader = session;
    let mut stdout = std::io::stdout().lock();
    let mut buf = [0u8; 16 * 1024];
    let result: std::io::Result<u64> = (|| {
        let mut total = 0u64;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return Ok(total),
                Ok(n) => {
                    stdout.write_all(&buf[..n])?;
                    stdout.flush()?;
                    total += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    })();
    // The writer thread blocks on stdin; the process exits after the guest
    // closes, so detach instead of joining an interactive stdin read.
    drop(writer_thread);
    match result {
        Ok(_) => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::new(format!("connect: {e}"))),
    }
}

pub fn logs(ctx: &Ctx, args: crate::LogsArgs) -> Result<i32, CliError> {
    let vm = ctx
        .client
        .get_vm(&args.name)
        .map_err(CliError::from_client)?;
    let mut out = std::io::stdout().lock();
    let source = if args.vmm { Some("vmm") } else { None };
    ctx.client
        .logs_source(&vm.name, args.follow, args.tail, source, |chunk| {
            let _ = out.write_all(chunk);
            let _ = out.flush();
        })
        .map_err(CliError::from_client)?;
    Ok(0)
}

pub fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes} B")
    } else if b < KIB * KIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < KIB * KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else {
        format!("{:.2} GiB", b / (KIB * KIB * KIB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_side_parsing() {
        assert_eq!(
            remote_side("web:/etc/hosts"),
            Some(("web".into(), "/etc/hosts".into()))
        );
        assert_eq!(remote_side("/tmp/file"), None);
        assert_eq!(remote_side("./web:/x"), None);
        assert_eq!(remote_side("http://example.com"), None);
        assert_eq!(remote_side("name:relative"), None);
    }

    #[test]
    fn bytes_formatting() {
        assert_eq!(human_bytes(12), "12 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
    }
}
