//! CLI for the flint guest agent: ping, exec (pipes or PTY), file copy, sync,
//! configure, shutdown, and an exec round-trip latency bench.
//!
//! The library it wraps (`flint_agent_client`) is what the flint CLI should use
//! for `flintvm exec`, `flintvm shell` and `flintvm cp`; this binary is the
//! human-facing test tool.

use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use flint_agent_client::AgentClient;
use flint_proto::{Event, ExecOptions, NetConfig};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("flint-agent-client: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage() {
    eprintln!(
        "\
usage: flint-agent-client --uds <vsock.sock> [--timeout SECS] <command> [args]

commands:
  ping                            agent version and uptime
  exec [opts] -- CMD [ARG...]     run a command (streams output)
  image-exec [opts] [-- ARG...]   run the image's entrypoint+cmd (or args)
      --tty                       allocate a PTY (stdout+stderr merged)
      --rows N --cols N           PTY size (default 24x80)
      --cwd DIR                   working directory
      --env K=V                   extra environment (repeatable)
      --user USER                 run as user (name or uid)
      --stdin FILE                feed FILE to the command's stdin
  cat REMOTE                      write a guest file to stdout
  put LOCAL REMOTE [--mode OCT]   upload a file (mode defaults to 0644)
  get REMOTE LOCAL                download a file
  forward --local PORT --guest PORT
                                  listen on 127.0.0.1:PORT and pipe each
                                  connection to the guest's 127.0.0.1:PORT
  ready-listen [--expect N]       wait for readiness events on <uds>_5253
  sync                            set guest clock and reseed its RNG
  configure [--hostname H] [--ip CIDR] [--gateway IP] [--dns A,B]
  shutdown [--reboot]             power the guest off (or reboot)
  bench [--runs N] [--cmd CMD]    p50 exec round-trip over N connections (CMD is one argv[0])
  version                         print this client's protocol version

The --uds path is the VMM's --vsock-uds socket (Firecracker CONNECT protocol)."
    );
}

fn run(args: &[String]) -> Result<i32, String> {
    let mut uds: Option<PathBuf> = None;
    let mut timeout: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--uds" => {
                uds = Some(args.get(i + 1).ok_or("--uds needs a path")?.into());
                i += 2;
            }
            "--timeout" => {
                timeout = Some(
                    args.get(i + 1)
                        .ok_or("--timeout needs seconds")?
                        .parse()
                        .map_err(|_| "--timeout must be a number of seconds")?,
                );
                i += 2;
            }
            "-h" | "--help" | "help" => {
                usage();
                return Ok(0);
            }
            _ => break,
        }
    }
    let cmd = args.get(i).ok_or("missing subcommand (try --help)")?;
    let rest = &args[i + 1..];
    let connect = || -> Result<AgentClient, String> {
        let uds = uds.as_deref().ok_or("--uds <vsock.sock> is required")?;
        let c = AgentClient::connect(uds).map_err(|e| format!("connect {}: {e}", uds.display()))?;
        if let Some(secs) = timeout {
            c.set_timeout(Some(Duration::from_secs(secs)))
                .map_err(|e| format!("set timeout: {e}"))?;
        }
        Ok(c)
    };

    match cmd.as_str() {
        "version" => {
            println!(
                "flint-agent-client {} (protocol 1)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(0)
        }
        "ping" => {
            let mut c = connect()?;
            let pong = c.ping().map_err(|e| e.to_string())?;
            println!("pong version={} uptime_ms={}", pong.version, pong.uptime_ms);
            Ok(0)
        }
        "exec" => exec_cmd(&mut connect()?, rest),
        "image-exec" => image_exec_cmd(&mut connect()?, rest),
        "cat" => {
            let path = rest.first().ok_or("cat needs a remote path")?;
            let mut c = connect()?;
            let mut out = std::io::stdout().lock();
            c.read_file_to(path, &mut out).map_err(|e| e.to_string())?;
            out.flush().ok();
            Ok(0)
        }
        "put" => put_cmd(&mut connect()?, rest),
        "get" => {
            let (remote, local) = match rest {
                [r, l] => (r, l),
                _ => return Err("get needs REMOTE LOCAL".into()),
            };
            let mut c = connect()?;
            let mut f = File::create(local).map_err(|e| format!("create {local}: {e}"))?;
            c.read_file_to(remote, &mut f).map_err(|e| e.to_string())?;
            Ok(0)
        }
        "ready-listen" => {
            let mut expect = 1usize;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--expect" => {
                        expect = rest
                            .get(j + 1)
                            .ok_or("--expect needs a count")?
                            .parse()
                            .map_err(|_| "--expect must be a number")?;
                        j += 2;
                    }
                    other => return Err(format!("unknown ready-listen flag {other}")),
                }
            }
            let uds = uds.as_deref().ok_or("--uds <vsock.sock> is required")?;
            let deadline = Duration::from_secs(timeout.unwrap_or(30));
            let events = flint_agent_client::listen_ready(uds, expect, deadline)
                .map_err(|e| e.to_string())?;
            for ev in &events {
                println!(
                    "ready version={} uptime_ms={} boot_id={}",
                    ev.version, ev.uptime_ms, ev.boot_id
                );
            }
            println!("ready-events {}", events.len());
            Ok(0)
        }
        "forward" => {
            let mut local = 0u16;
            let mut guest = None;
            let mut j = 0;
            while j < rest.len() {
                match rest[j].as_str() {
                    "--local" => {
                        local = rest
                            .get(j + 1)
                            .ok_or("--local needs a port")?
                            .parse()
                            .map_err(|_| "--local must be a port")?;
                        j += 2;
                    }
                    "--guest" => {
                        guest = Some(
                            rest.get(j + 1)
                                .ok_or("--guest needs a port")?
                                .parse()
                                .map_err(|_| "--guest must be a port")?,
                        );
                        j += 2;
                    }
                    other => return Err(format!("unknown forward flag {other}")),
                }
            }
            let guest = guest.ok_or("forward needs --guest PORT")?;
            let uds = uds.as_deref().ok_or("--uds <vsock.sock> is required")?;
            let fwd = flint_agent_client::Forwarder::bind(
                std::net::SocketAddr::from(([127, 0, 0, 1], local)),
                uds,
                guest,
            )
            .map_err(|e| e.to_string())?;
            let addr = fwd.local_addr().map_err(|e| e.to_string())?;
            println!("listening {addr} -> guest 127.0.0.1:{guest}");
            std::io::stdout().flush().ok();
            fwd.run().map_err(|e| e.to_string())?;
            Ok(0)
        }
        "sync" => {
            let mut c = connect()?;
            c.sync().map_err(|e| e.to_string())?;
            println!("synced");
            Ok(0)
        }
        "configure" => {
            let mut hostname = None;
            let mut ip = None;
            let mut gateway = None;
            let mut dns = Vec::new();
            let mut j = 0;
            while j < rest.len() {
                let take = |j: usize, what: &str| -> Result<String, String> {
                    rest.get(j + 1)
                        .cloned()
                        .ok_or(format!("{what} needs a value"))
                };
                match rest[j].as_str() {
                    "--hostname" => {
                        hostname = Some(take(j, "--hostname")?);
                        j += 2;
                    }
                    "--ip" => {
                        ip = Some(take(j, "--ip")?);
                        j += 2;
                    }
                    "--gateway" => {
                        gateway = Some(take(j, "--gateway")?);
                        j += 2;
                    }
                    "--dns" => {
                        dns = take(j, "--dns")?
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        j += 2;
                    }
                    other => return Err(format!("unknown configure flag {other}")),
                }
            }
            let net = match ip {
                Some(ip) => Some(NetConfig { ip, gateway, dns }),
                None => {
                    if gateway.is_some() || !dns.is_empty() {
                        return Err("--gateway/--dns require --ip CIDR".into());
                    }
                    None
                }
            };
            if hostname.is_none() && net.is_none() {
                return Err("configure needs --hostname and/or --ip".into());
            }
            let mut c = connect()?;
            c.configure(hostname, net).map_err(|e| e.to_string())?;
            println!("configured");
            Ok(0)
        }
        "shutdown" => {
            let reboot = rest.iter().any(|a| a == "--reboot");
            let mut c = connect()?;
            c.shutdown(reboot).map_err(|e| e.to_string())?;
            println!("{} requested", if reboot { "reboot" } else { "poweroff" });
            Ok(0)
        }
        "bench" => {
            let uds = uds.clone().ok_or("--uds <vsock.sock> is required")?;
            bench_cmd(uds, rest)
        }
        other => Err(format!("unknown subcommand {other} (try --help)")),
    }
}

fn exec_cmd(c: &mut AgentClient, args: &[String]) -> Result<i32, String> {
    let (opts, argv, stdin_path) = parse_exec_flags(args)?;
    if argv.is_empty() {
        return Err("exec needs a command after --".into());
    }
    let session = c.start_exec(argv, opts).map_err(|e| e.to_string())?;
    stream_session(session, stdin_path)
}

/// Like `exec`, but runs the image's own entrypoint/cmd (or the given args).
fn image_exec_cmd(c: &mut AgentClient, args: &[String]) -> Result<i32, String> {
    let (opts, argv, stdin_path) = parse_exec_flags(args)?;
    let session = c.start_image(argv, opts).map_err(|e| e.to_string())?;
    stream_session(session, stdin_path)
}

fn parse_exec_flags(
    args: &[String],
) -> Result<(ExecOptions, Vec<String>, Option<PathBuf>), String> {
    let mut opts = ExecOptions::default();
    let mut stdin_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "--tty" => {
                opts.tty = true;
                i += 1;
            }
            "--cwd" => {
                opts.cwd = Some(args.get(i + 1).ok_or("--cwd needs a dir")?.clone());
                i += 2;
            }
            "--user" => {
                opts.user = Some(args.get(i + 1).ok_or("--user needs a value")?.clone());
                i += 2;
            }
            "--rows" => {
                opts.rows = Some(
                    args.get(i + 1)
                        .ok_or("--rows needs a number")?
                        .parse()
                        .map_err(|_| "--rows must be a number")?,
                );
                i += 2;
            }
            "--cols" => {
                opts.cols = Some(
                    args.get(i + 1)
                        .ok_or("--cols needs a number")?
                        .parse()
                        .map_err(|_| "--cols must be a number")?,
                );
                i += 2;
            }
            "--env" => {
                let kv = args.get(i + 1).ok_or("--env needs K=V")?;
                let (k, v) = kv.split_once('=').ok_or("--env needs K=V")?;
                opts.env.insert(k.to_string(), v.to_string());
                i += 2;
            }
            "--stdin" => {
                stdin_path = Some(args.get(i + 1).ok_or("--stdin needs a file")?.into());
                i += 2;
            }
            flag if flag.starts_with('-') => return Err(format!("unknown exec flag {flag}")),
            _ => break,
        }
    }
    let argv: Vec<String> = args[i..].to_vec();
    if opts.tty {
        opts.rows.get_or_insert(24);
        opts.cols.get_or_insert(80);
    }
    Ok((opts, argv, stdin_path))
}

fn stream_session(
    mut session: flint_agent_client::ExecSession<'_>,
    stdin_path: Option<PathBuf>,
) -> Result<i32, String> {
    if let Some(path) = stdin_path {
        let mut f = File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            session.write_stdin(&buf[..n]).map_err(|e| e.to_string())?;
        }
    }
    session.close_stdin().map_err(|e| e.to_string())?;

    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    while let Some(ev) = session.next_event().map_err(|e| e.to_string())? {
        match ev {
            Event::Stdout { data } => {
                out.write_all(&b64(&data)).ok();
                out.flush().ok();
            }
            Event::Stderr { data } => {
                err.write_all(&b64(&data)).ok();
                err.flush().ok();
            }
            Event::Exit { .. } => break,
            _ => {}
        }
    }
    out.flush().ok();
    err.flush().ok();
    Ok(session.exit_code().unwrap_or(255))
}

fn b64(data: &str) -> Vec<u8> {
    flint_proto::b64_decode(data).unwrap_or_default()
}

fn put_cmd(c: &mut AgentClient, args: &[String]) -> Result<i32, String> {
    let mut positional = Vec::new();
    let mut mode = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                let raw = args.get(i + 1).ok_or("--mode needs an octal mode")?;
                mode = Some(
                    u32::from_str_radix(raw.trim_start_matches("0o"), 8)
                        .map_err(|_| format!("--mode {raw} is not octal"))?,
                );
                i += 2;
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let (local, remote) = match positional.as_slice() {
        [l, r] => (l.clone(), r.clone()),
        _ => return Err("put needs LOCAL REMOTE".into()),
    };
    let mut f = File::open(&local).map_err(|e| format!("open {local}: {e}"))?;
    let n = c
        .write_file_from(&remote, mode, false, &mut f)
        .map_err(|e| e.to_string())?;
    println!("wrote {n} bytes to {remote}");
    Ok(0)
}

fn bench_cmd(uds: PathBuf, args: &[String]) -> Result<i32, String> {
    let mut runs = 50usize;
    let mut cmd = "true".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--runs" => {
                runs = args
                    .get(i + 1)
                    .ok_or("--runs needs a number")?
                    .parse()
                    .map_err(|_| "--runs must be a number")?;
                i += 2;
            }
            "--cmd" => {
                cmd = args.get(i + 1).ok_or("--cmd needs a value")?.clone();
                i += 2;
            }
            other => return Err(format!("unknown bench flag {other}")),
        }
    }
    // Three phases, each over `runs` fresh connections (one op per connection):
    // bare UDS connect + CONNECT handshake, ping round trip, and exec round trip.
    let mut connect_ms = Vec::with_capacity(runs);
    let mut ping_ms = Vec::with_capacity(runs);
    let mut exec_ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let c = AgentClient::connect(&uds).map_err(|e| e.to_string())?;
        connect_ms.push(t.elapsed());
        drop(c);

        let t = Instant::now();
        let mut c = AgentClient::connect(&uds).map_err(|e| e.to_string())?;
        c.ping().map_err(|e| e.to_string())?;
        ping_ms.push(t.elapsed());
        drop(c);

        let t = Instant::now();
        let mut c = AgentClient::connect(&uds).map_err(|e| e.to_string())?;
        let r = c
            .run(vec![cmd.clone()], ExecOptions::default())
            .map_err(|e| e.to_string())?;
        if !r.success() {
            return Err(format!("bench command failed: {:?}", r.code));
        }
        exec_ms.push(t.elapsed());
        // drop closes the connection
    }

    fn stats(mut v: Vec<Duration>) -> (Duration, Duration, Duration, Duration) {
        v.sort();
        let pct = |p: f64| v[((v.len() as f64 - 1.0) * p).round() as usize];
        let mean = v.iter().sum::<Duration>() / v.len() as u32;
        (v[0], pct(0.50), pct(0.95), mean)
    }
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let (cmin, cp50, cp95, _cmean) = stats(connect_ms);
    let (nmin, np50, np95, _nmean) = stats(ping_ms);
    let (emin, ep50, ep95, emean) = stats(exec_ms);
    println!(
        "runs={} cmd={:?} min={:.3}ms p50={:.3}ms p95={:.3}ms mean={:.3}ms",
        runs,
        cmd,
        ms(emin),
        ms(ep50),
        ms(ep95),
        ms(emean)
    );
    println!(
        "phase p50: connect={:.3}ms ping={:.3}ms exec={:.3}ms (min {:.3}/{:.3}/{:.3}, p95 {:.3}/{:.3}/{:.3})",
        ms(cp50),
        ms(np50),
        ms(ep50),
        ms(cmin),
        ms(nmin),
        ms(emin),
        ms(cp95),
        ms(np95),
        ms(ep95)
    );
    Ok(0)
}
