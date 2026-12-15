//! Test and publisher tooling (feature `fixtures`): minisign key generation
//! and signing, and a small HTTPS server for serving fixture plugins from
//! loopback. Never compiled into the shipped CLI.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// A fresh Ed25519 minisign key pair.
pub struct KeyPair {
    /// `RW…` base64 public key.
    pub public: String,
    /// Contents of a minisign `.pub` file.
    pub public_file: String,
    /// Contents of an unencrypted minisign secret key file. Test/dev use only.
    pub secret_file: String,
}

pub fn generate_keypair(comment: &str) -> Result<KeyPair, String> {
    let kp = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
        .map_err(|e| e.to_string())?;
    let public = kp.pk.to_base64();
    let public_file = format!("untrusted comment: {comment} public key\n{public}\n");
    let secret_file = kp
        .sk
        .to_box(Some(&format!(
            "{comment} secret key (unencrypted, for testing only)"
        )))
        .map_err(|e| e.to_string())?
        .to_string();
    Ok(KeyPair {
        public,
        public_file,
        secret_file,
    })
}

/// Sign `data` with an unencrypted minisign secret key file's contents,
/// returning the `.minisig` contents.
pub fn sign(secret_file: &str, data: &[u8], trusted_comment: &str) -> Result<String, String> {
    let sk = minisign::SecretKeyBox::from_string(secret_file)
        .and_then(|b| b.into_unencrypted_secret_key())
        .map_err(|e| format!("cannot load secret key: {e}"))?;
    let sig =
        minisign::sign(None, &sk, data, Some(trusted_comment), None).map_err(|e| e.to_string())?;
    Ok(sig.into_string())
}

/// The public key (`RW…`) matching a secret key file.
pub fn public_of(secret_file: &str) -> Result<String, String> {
    let sk = minisign::SecretKeyBox::from_string(secret_file)
        .and_then(|b| b.into_unencrypted_secret_key())
        .map_err(|e| format!("cannot load secret key: {e}"))?;
    minisign::PublicKey::from_secret_key(&sk)
        .map(|pk| pk.to_base64())
        .map_err(|e| e.to_string())
}

/// What the fixture server answers for one path.
#[derive(Clone)]
pub enum Reply {
    Body(Vec<u8>),
    Redirect(String),
    Status(u16),
}

/// A loopback HTTPS server answering GETs from an in-memory path table,
/// for any Host. Stops (and joins its thread) on drop.
pub struct FixtureServer {
    addr: SocketAddr,
    routes: Arc<Mutex<BTreeMap<String, Reply>>>,
    hits: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// A throwaway TLS identity generated in memory: a test CA and a leaf
/// certificate for `localhost`, `127.0.0.1` and the fixture hosts. Only the
/// CA certificate (public) is written to disk, for `FLINTVM_PLUGIN_CA_FILE`.
pub struct Tls {
    pub ca_file: PathBuf,
    cert_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}

/// Hostnames the fixture leaf certificate covers.
pub const FIXTURE_HOSTS: &[&str] = &["hello.example", "hatchway.example", "index.example"];

/// A throwaway CA and a leaf certificate for `hosts`, as PEM:
/// `(ca_cert, leaf_cert, leaf_key)`.
pub fn generate_tls_pem(hosts: &[String]) -> Result<(String, String, String), String> {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    let err = |e: rcgen::Error| e.to_string();
    let mut ca = CertificateParams::new(Vec::<String>::new()).map_err(err)?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(DnType::CommonName, "flintvm plugin throwaway test CA");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().map_err(err)?;
    let ca_cert = ca.self_signed(&ca_key).map_err(err)?;
    let issuer = Issuer::new(ca, ca_key);

    let mut leaf = CertificateParams::new(hosts.to_vec()).map_err(err)?;
    leaf.distinguished_name.push(
        DnType::CommonName,
        hosts.first().map(String::as_str).unwrap_or("localhost"),
    );
    leaf.use_authority_key_identifier_extension = true;
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().map_err(err)?;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).map_err(err)?;
    Ok((ca_cert.pem(), leaf_cert.pem(), leaf_key.serialize_pem()))
}

impl Tls {
    /// Generate a CA and leaf for the fixture hosts in memory; write only the
    /// CA certificate, to `ca_file`.
    pub fn generate(ca_file: &Path) -> Result<Self, String> {
        let mut hosts = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        hosts.extend(FIXTURE_HOSTS.iter().map(|h| h.to_string()));
        let (ca, leaf, key) = generate_tls_pem(&hosts)?;
        std::fs::write(ca_file, &ca).map_err(|e| format!("{}: {e}", ca_file.display()))?;
        let mut cert_chain = Vec::new();
        let mut private = None;
        for pem in [leaf.as_bytes(), key.as_bytes()] {
            for item in ureq::tls::parse_pem(pem) {
                match item.map_err(|e| e.to_string())? {
                    ureq::tls::PemItem::Certificate(c) => {
                        cert_chain.push(rustls::pki_types::CertificateDer::from(c.der().to_vec()));
                    }
                    ureq::tls::PemItem::PrivateKey(k) => {
                        private = Some(
                            rustls::pki_types::PrivateKeyDer::try_from(k.der().to_vec())
                                .map_err(|e| e.to_string())?,
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            ca_file: ca_file.to_path_buf(),
            cert_chain,
            key: private.ok_or("generated key did not parse")?,
        })
    }
}

/// The fixture plugins, ready to serve: a temporary copy of
/// `tests/fixtures/plugins` with freshly generated publisher and index keys
/// substituted for the `FIXTURE:<name>` placeholders, every manifest and the
/// index signed, and a throwaway TLS identity. Secret keys never touch disk;
/// `keys/<name>.pub` and `tls/ca.pem` are written for convenience.
pub struct World {
    pub dir: tempfile::TempDir,
    pub tls: Tls,
    keys: BTreeMap<&'static str, KeyPair>,
}

/// Key name → the files it signs (relative to the fixture directory).
pub const FIXTURE_KEYS: &[(&str, &[&str])] = &[
    ("hello-publisher", &["hello-agent/plugin.toml"]),
    ("hatchway-publisher", &["hatchway/plugin.toml"]),
    ("fixture-index", &["index.toml"]),
];

impl World {
    pub fn prepare(src: &Path) -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("flintvm-plugin-fixtures-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        copy_tree(src, dir.path()).map_err(|e| format!("copying fixtures: {e}"))?;
        std::fs::create_dir_all(dir.path().join("keys")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(dir.path().join("tls")).map_err(|e| e.to_string())?;
        let mut keys = BTreeMap::new();
        for (name, _) in FIXTURE_KEYS {
            let kp = generate_keypair(name)?;
            std::fs::write(dir.path().join(format!("keys/{name}.pub")), &kp.public_file)
                .map_err(|e| e.to_string())?;
            keys.insert(*name, kp);
        }
        let world = Self {
            tls: Tls::generate(&dir.path().join("tls/ca.pem"))?,
            dir,
            keys,
        };
        for (name, files) in FIXTURE_KEYS {
            for file in *files {
                let text = world.read(file);
                world.publish_file(file, &world.substitute(&text), name)?;
            }
        }
        Ok(world)
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// A prepared (substituted and signed) fixture file.
    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    /// `RW…` public key for a fixture key name.
    pub fn public(&self, name: &str) -> String {
        self.keys[name].public.clone()
    }

    /// Path of the `.pub` file for a fixture key name.
    pub fn public_file(&self, name: &str) -> PathBuf {
        self.path(&format!("keys/{name}.pub"))
    }

    /// Sign arbitrary bytes with a fixture key, returning `.minisig` contents.
    pub fn sign(&self, name: &str, data: &[u8]) -> String {
        sign(&self.keys[name].secret_file, data, "fixture").expect("sign")
    }

    /// Replace every `FIXTURE:<name>` placeholder with that key.
    pub fn substitute(&self, text: &str) -> String {
        self.keys.iter().fold(text.to_string(), |t, (name, kp)| {
            t.replace(&format!("FIXTURE:{name}"), &kp.public)
        })
    }

    /// Write `text` to `rel` and sign it with key `name`.
    pub fn publish_file(&self, rel: &str, text: &str, name: &str) -> Result<(), String> {
        let path = self.path(rel);
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        std::fs::write(
            format!("{}.minisig", path.display()),
            self.sign(name, text.as_bytes()),
        )
        .map_err(|e| format!("{}.minisig: {e}", path.display()))
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            std::fs::create_dir_all(&to)?;
            copy_tree(&e.path(), &to)?;
        } else if e.file_type()?.is_file() {
            std::fs::copy(e.path(), &to)?;
        }
    }
    Ok(())
}

impl FixtureServer {
    pub fn start(tls: &Tls) -> std::io::Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .and_then(|b| {
                b.with_no_client_auth()
                    .with_single_cert(tls.cert_chain.clone(), tls.key.clone_key())
            })
            .map_err(std::io::Error::other)?;
        let config = Arc::new(config);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let routes: Arc<Mutex<BTreeMap<String, Reply>>> = Default::default();
        let hits: Arc<Mutex<Vec<String>>> = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (routes, hits, stop) = (routes.clone(), hits.clone(), stop.clone());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(sock) = conn else { continue };
                    let (config, routes, hits) = (config.clone(), routes.clone(), hits.clone());
                    std::thread::spawn(move || {
                        let _ = serve_one(sock, config, &routes, &hits);
                    });
                }
            })
        };
        Ok(Self {
            addr,
            routes,
            hits,
            stop,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_string(), Reply::Body(body.into()));
    }

    pub fn reply(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.to_string(), reply);
    }

    /// Serve every file under `dir` at `/<relative path>`.
    pub fn put_dir(&self, dir: &Path) -> std::io::Result<usize> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
            for e in std::fs::read_dir(dir)? {
                let e = e?;
                let p = e.path();
                if e.file_type()?.is_dir() {
                    walk(base, &p, out)?;
                } else {
                    let rel = p
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((format!("/{rel}"), p));
                }
            }
            Ok(())
        }
        let mut files = Vec::new();
        walk(dir, dir, &mut files)?;
        for (route, path) in &files {
            self.put(route, std::fs::read(path)?);
        }
        Ok(files.len())
    }

    /// Paths requested so far, in order.
    pub fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees `stop`.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve_one(
    sock: TcpStream,
    config: Arc<rustls::ServerConfig>,
    routes: &Mutex<BTreeMap<String, Reply>>,
    hits: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    let conn = rustls::ServerConnection::new(config).map_err(std::io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tls.read(&mut buf)?;
        if n == 0 || head.len() > 16 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    let line = String::from_utf8_lossy(&head);
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    hits.lock().unwrap().push(path.clone());
    let reply = routes.lock().unwrap().get(&path).cloned();
    let (status, extra, body) = match reply {
        Some(Reply::Body(b)) => ("200 OK".to_string(), String::new(), b),
        Some(Reply::Redirect(to)) => (
            "302 Found".to_string(),
            format!("Location: {to}\r\n"),
            Vec::new(),
        ),
        Some(Reply::Status(code)) => (format!("{code} Status"), String::new(), Vec::new()),
        None => (
            "404 Not Found".to_string(),
            String::new(),
            b"not found".to_vec(),
        ),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    tls.write_all(header.as_bytes())?;
    tls.write_all(&body)?;
    tls.flush()?;
    tls.conn.send_close_notify();
    let _ = tls.flush();
    Ok(())
}
