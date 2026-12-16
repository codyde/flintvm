//! Drive flintvm's login-Keychain store (the code `plugin status`, the
//! launcher and the broker use) on throwaway items, to check its behaviour
//! across differently signed builds. macOS only; never point it at
//! flintvm's own services.
//!
//!   keychain_probe SERVICE LEGACY_SERVICE put|get|delete|presence ACCOUNT [VALUE]
//!
//! Build a second variant with PROBE_BUILD=2 to get a different binary.
//! flintvm's own services are refused unless PROBE_ALLOW names one exactly.

#[cfg(target_os = "macos")]
fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: keychain_probe SERVICE LEGACY put|get|delete|presence ACCOUNT [VALUE]");
        std::process::exit(2);
    }
    let leak = |s: &str| -> &'static str { Box::leak(s.to_string().into_boxed_str()) };
    for s in [&a[1], &a[2]] {
        // PROBE_ALLOW=<exact service> to clean up a probe item there.
        if s.starts_with("org.flintvm.plugin")
            && std::env::var("PROBE_ALLOW").ok().as_ref() != Some(s)
        {
            eprintln!("refusing flintvm's own service {s}");
            std::process::exit(2);
        }
    }
    let kc = flintvm_plugin::keychain::login_keychain(leak(&a[1]), leak(&a[2]));
    let (op, account) = (a[3].as_str(), a[4].as_str());
    let out = match op {
        "put" => kc
            .put(account, a.get(5).map(String::as_bytes).unwrap_or(b"x"))
            .map(|_| "ok".to_string()),
        "get" => kc.get(account).map(|v| match v {
            Some(v) => format!("{} bytes", v.len()),
            None => "none".into(),
        }),
        "delete" => kc.delete(account).map(|_| "ok".into()),
        "presence" => kc.presence(account).map(|p| format!("{p:?}")),
        _ => {
            eprintln!("unknown operation {op}");
            std::process::exit(2);
        }
    };
    let build = option_env!("PROBE_BUILD").unwrap_or("1");
    match out {
        Ok(s) => println!("build={build} {op} {account}: {s}"),
        Err(e) => println!("build={build} {op} {account}: error[{}]", e.code),
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("keychain_probe needs macOS");
}
