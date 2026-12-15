//! Tiny static aarch64-musl probe used by tests/net-vm-e2e.sh for raw
//! VM-to-VM TCP throughput and round-trip latency measurements.
//!
//!   netprobe serve PORT
//!   netprobe tput HOST PORT BYTES
//!   netprobe lat HOST PORT COUNT
//!
//! Build on the M1:
//!   rustc --target aarch64-unknown-linux-musl -C linker=rust-lld \
//!     -C link-self-contained=yes -C target-feature=+crt-static \
//!     bench/netprobe.rs -o /tmp/netprobe

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") => {
            let port: u16 = args[2].parse().unwrap();
            let listener = TcpListener::bind(("0.0.0.0", port)).unwrap();
            for conn in listener.incoming() {
                let mut s = conn.unwrap();
                let _ = s.set_nodelay(true);
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }
        Some("tput") => {
            let host = &args[2];
            let port: u16 = args[3].parse().unwrap();
            let bytes: usize = args[4].parse().unwrap();
            let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
            s.set_nodelay(true).unwrap();
            let chunk = vec![0x5au8; 64 * 1024];
            let start = Instant::now();
            let mut sent = 0;
            while sent < bytes {
                let n = chunk.len().min(bytes - sent);
                s.write_all(&chunk[..n]).unwrap();
                sent += n;
            }
            s.flush().unwrap();
            let _ = s.shutdown(std::net::Shutdown::Write);
            // Wait for the server to close so the time covers the whole transfer.
            let mut sink = [0u8; 1];
            let _ = s.read(&mut sink);
            let secs = start.elapsed().as_secs_f64();
            println!(
                "{:.1} MiB/s ({:.3} s for {} MiB)",
                (bytes as f64 / 1_048_576.0) / secs,
                secs,
                bytes / 1_048_576
            );
        }
        Some("lat") => {
            let host = &args[2];
            let port: u16 = args[3].parse().unwrap();
            let count: usize = args[4].parse().unwrap();
            let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
            s.set_nodelay(true).unwrap();
            let mut samples = Vec::with_capacity(count);
            let mut byte = [0u8; 1];
            for _ in 0..count {
                let start = Instant::now();
                s.write_all(b"x").unwrap();
                s.read_exact(&mut byte).unwrap();
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = samples[samples.len() / 2];
            println!(
                "median {:.3} ms, p95 {:.3} ms, min {:.3} ms over {} round trips",
                median,
                samples[(samples.len() * 95) / 100],
                samples[0],
                count
            );
        }
        Some("echo") => {
            let port: u16 = args[2].parse().unwrap();
            let listener = TcpListener::bind(("0.0.0.0", port)).unwrap();
            for conn in listener.incoming() {
                let mut s = conn.unwrap();
                let _ = s.set_nodelay(true);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 256];
                    loop {
                        match s.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        }
        _ => {
            eprintln!("usage: netprobe serve PORT | echo PORT | tput HOST PORT BYTES | lat HOST PORT COUNT");
            std::process::exit(2);
        }
    }
}
