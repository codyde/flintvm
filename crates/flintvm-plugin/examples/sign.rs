//! Publisher and fixture tool: generate minisign keys, sign manifests and
//! indexes, hash artifacts and check a manifest before publishing.
//!
//!     scripts/plugin-sign.sh keygen "$tmp/acme"         # throwaway $tmp/acme.pub, .key
//!     scripts/plugin-sign.sh hash dist/acme-agent        # sha256 and size for [[artifacts]]
//!     scripts/plugin-sign.sh check plugin.toml           # strict schema + validation
//!     scripts/plugin-sign.sh sign "$tmp/acme.key" plugin.toml   # plugin.toml.minisig
//!     scripts/plugin-sign.sh verify "$tmp/acme.pub" plugin.toml
//!     scripts/plugin-sign.sh tls "$tmp" acme.example     # throwaway CA + leaf for local testing
//!
//! Secret keys written by `keygen` are unencrypted: fine for fixtures and CI
//! test keys. Keep a real publisher key in minisign's encrypted format and
//! sign releases with the `minisign` tool itself.

use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use flintvm_plugin::fixtures;
use flintvm_plugin::{PublicKey, manifest};

const USAGE: &str = "usage:
  sign keygen OUT            write OUT.pub and OUT.key (unencrypted Ed25519 minisign key)
  sign sign KEY FILE...      write FILE.minisig for each FILE
  sign verify PUB FILE...    check FILE.minisig against a public key (RW… or .pub file)
  sign hash FILE...          print sha256 and size for [[artifacts]] (streamed; for
                             FILE.zst also compression and download_sha256/_size)
  sign check MANIFEST...     parse and validate a manifest (schema 1) without signing
  sign tls DIR HOST...       write a throwaway test CA (DIR/ca.pem) and a leaf for HOSTs
                             (DIR/server.pem, DIR/server.key) for a local HTTPS server";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("keygen") if args.len() == 2 => keygen(&args[1]),
        Some("sign") if args.len() >= 3 => sign(&args[1], &args[2..]),
        Some("verify") if args.len() >= 3 => verify(&args[1], &args[2..]),
        Some("hash") if args.len() >= 2 => hash(&args[1..]),
        Some("check") if args.len() >= 2 => check(&args[1..]),
        Some("tls") if args.len() >= 3 => tls(&args[1], &args[2..]),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn write_new(path: &str, contents: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("{path}: {e} (refusing to overwrite an existing file)"))?;
    f.write_all(contents.as_bytes())
        .map_err(|e| format!("{path}: {e}"))
}

fn keygen(out: &str) -> Result<(), String> {
    let name = Path::new(out)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| out.to_string());
    let kp = fixtures::generate_keypair(&name)?;
    write_new(&format!("{out}.key"), &kp.secret_file, 0o600)?;
    write_new(&format!("{out}.pub"), &kp.public_file, 0o644)?;
    let key = PublicKey::parse(&kp.public).map_err(|e| e.to_string())?;
    println!("public key  {}", kp.public);
    println!("key ID      {}", key.key_id());
    println!("wrote       {out}.pub, {out}.key (unencrypted; for testing)");
    Ok(())
}

fn sign(key: &str, files: &[String]) -> Result<(), String> {
    let secret = std::fs::read_to_string(key).map_err(|e| format!("{key}: {e}"))?;
    for file in files {
        let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
        let name = Path::new(file)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let sig = fixtures::sign(&secret, &data, &format!("file:{name}"))?;
        let out = format!("{file}.minisig");
        std::fs::write(&out, sig).map_err(|e| format!("{out}: {e}"))?;
        println!("signed {file} -> {out}");
    }
    Ok(())
}

fn verify(public: &str, files: &[String]) -> Result<(), String> {
    let key = PublicKey::from_arg(public).map_err(|e| e.to_string())?;
    for file in files {
        let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
        let sig =
            std::fs::read(format!("{file}.minisig")).map_err(|e| format!("{file}.minisig: {e}"))?;
        key.verify(&data, &sig, file).map_err(|e| e.to_string())?;
        println!("ok {file} (key ID {})", key.key_id());
    }
    Ok(())
}

/// sha256 and length of everything `r` yields, streamed.
fn digest(mut r: impl Read) -> std::io::Result<(String, u64)> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    let n = std::io::copy(&mut r, &mut h)?;
    Ok((hex::encode(h.finalize()), n))
}

fn hash(files: &[String]) -> Result<(), String> {
    for file in files {
        let open = || std::fs::File::open(file).map_err(|e| format!("{file}: {e}"));
        let (sha, size) = digest(open()?).map_err(|e| format!("{file}: {e}"))?;
        if file.ends_with(".zst") {
            // What flintvm installs is the decompressed file.
            let dec =
                zstd::stream::read::Decoder::new(open()?).map_err(|e| format!("{file}: {e}"))?;
            let (inner, inner_size) = digest(dec)
                .map_err(|e| format!("{file}: not a zstd stream flintvm can read: {e}"))?;
            println!(
                "compression = \"zstd\"\nsha256 = \"{inner}\"\nsize = {inner_size}\ndownload_sha256 = \"{sha}\"\ndownload_size = {size}    # {file}"
            );
        } else {
            println!("sha256 = \"{sha}\"\nsize = {size}    # {file}");
        }
    }
    Ok(())
}

fn check(files: &[String]) -> Result<(), String> {
    for file in files {
        let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
        let m = manifest::parse(&data).map_err(|e| format!("{file}: {e}"))?;
        manifest::validate(&m).map_err(|e| format!("{file}: {e}"))?;
        PublicKey::parse(&m.publisher.minisign_key)
            .map_err(|e| format!("{file}: publisher.minisign_key: {e}"))?;
        println!(
            "ok {file}: {} {} (release {}), {} artifacts, {} services",
            m.name,
            m.version,
            m.release,
            m.artifacts.len(),
            m.services.len()
        );
    }
    Ok(())
}

fn tls(dir: &str, hosts: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let (ca, leaf, key) = fixtures::generate_tls_pem(hosts)?;
    write_new(&format!("{dir}/ca.pem"), &ca, 0o644)?;
    write_new(&format!("{dir}/server.pem"), &leaf, 0o644)?;
    write_new(&format!("{dir}/server.key"), &key, 0o600)?;
    println!(
        "wrote {dir}/ca.pem (set FLINTVM_PLUGIN_CA_FILE to it), {dir}/server.pem, {dir}/server.key"
    );
    println!("throwaway: delete {dir} when you are done");
    Ok(())
}
