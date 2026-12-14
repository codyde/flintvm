//! Streaming commands: exec, shell, cp, logs.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use flint_api::ExecRequest;

use crate::Ctx;
use crate::error::CliError;
use crate::term;

pub fn exec(ctx: &Ctx, args: crate::ExecArgs) -> Result<i32, CliError> {
    if args.cmd.is_empty() && !args.tty {
        return Err(CliError::new("exec needs a command")
            .hint("for example `flint exec NAME -- uname -a`, or `flint exec -t NAME` for a shell"));
    }
    let vm = ctx.client.get_vm(&args.name).map_err(CliError::from_client)?;
    if !vm.agent {
        return Err(CliError::new(format!(
            "VM {} has no guest agent (bootstrap image)",
            vm.name
        ))
        .hint(format!(
            "this image only answers ping; exec needs an image with flint-agent — `flint logs {}` shows the console",
            vm.name
        )));
    }

    if args.tty {
        let argv = if args.cmd.is_empty() {
            vec![std::env::var("FLINT_SHELL").unwrap_or_else(|_| "/bin/sh".into())]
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
            ..Default::default()
        };
        let session = ctx.client.shell(&vm.name, &req).map_err(CliError::from_client)?;
        term::attach(session, &ctx.ui)?;
        return Ok(0);
    }

    let stdin = if std::io::stdin().is_terminal() {
        None
    } else {
        let mut buf = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut buf);
        Some(buf)
    };
    let req = ExecRequest {
        argv: args.cmd,
        stdin: stdin.map(|b| flint_api::b64_encode(&b)),
        cwd: args.workdir,
        ..Default::default()
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let mut broken_pipe = false;
    let mut agent_error: Option<String> = None;
    let status = ctx
        .client
        .exec(&vm.name, &req, |ev| match ev {
            flint_api::ExecEvent::Stdout(d) => {
                if !broken_pipe && out.write_all(&d).is_err() {
                    broken_pipe = true;
                }
            }
            flint_api::ExecEvent::Stderr(d) => {
                if !broken_pipe && err.write_all(&d).is_err() {
                    broken_pipe = true;
                }
            }
            flint_api::ExecEvent::Error(m) => agent_error = Some(m),
            flint_api::ExecEvent::Exit { .. } => {}
        })
        .map_err(CliError::from_client)?;
    let _ = out.flush();
    let _ = err.flush();
    if let Some(m) = agent_error {
        return Err(CliError::new(m).hint("`flint logs` shows the guest console"));
    }
    Ok(if broken_pipe { 0 } else { status.code() })
}

pub fn shell(ctx: &Ctx, args: crate::ShellArgs) -> Result<i32, CliError> {
    let argv = if args.cmd.is_empty() {
        vec![std::env::var("FLINT_SHELL").unwrap_or_else(|_| "/bin/sh".into())]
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

pub fn cp(ctx: &Ctx, args: crate::CpArgs) -> Result<i32, CliError> {
    let src_remote = remote_side(&args.src);
    let dst_remote = remote_side(&args.dst);
    match (src_remote, dst_remote) {
        (Some((vm, guest)), None) => {
            let data = ctx
                .client
                .download(&vm, &guest)
                .map_err(CliError::from_client)?;
            let mut dst = PathBuf::from(&args.dst);
            if args.dst.ends_with('/') || dst.is_dir() {
                let base = Path::new(&guest)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "copied".into());
                dst = dst.join(base);
            }
            if let Some(parent) = dst.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        CliError::new(format!("cannot create {}: {e}", parent.display()))
                    })?;
                }
            }
            std::fs::write(&dst, &data)
                .map_err(|e| CliError::new(format!("cannot write {}: {e}", dst.display())))?;
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {} → {}",
                    ctx.ui.green("✓"),
                    human_bytes(data.len() as u64),
                    format!("{vm}:{guest}"),
                    dst.display()
                ));
            }
            Ok(0)
        }
        (None, Some((vm, guest))) => {
            let src = PathBuf::from(&args.src);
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
        (Some(_), Some(_)) => Err(CliError::new("copying between two VMs is not supported yet")
            .hint("copy through the host: `flint cp a:/x .` then `flint cp ./x b:/x`")),
        (None, None) => Err(CliError::new("one side of cp must be NAME:/path")
            .hint("for example `flint cp ./file.txt web:/tmp/file.txt`")),
    }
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

pub fn logs(ctx: &Ctx, args: crate::LogsArgs) -> Result<i32, CliError> {
    let vm = ctx.client.get_vm(&args.name).map_err(CliError::from_client)?;
    let mut out = std::io::stdout().lock();
    ctx.client
        .logs(&vm.name, args.follow, args.tail, |chunk| {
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
