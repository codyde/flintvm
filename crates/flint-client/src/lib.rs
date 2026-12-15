//! A small blocking HTTP/1.1 client for flintvmd's unix-socket API.
//!
//! The API is deliberately simple (JSON in, JSON out, a few streaming
//! endpoints), so this speaks HTTP itself instead of pulling in an async
//! runtime. Streaming exec is chunked NDJSON; `shell` upgrades the connection to
//! a raw bidirectional byte stream.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flint_api::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The daemon answered with a non-2xx status.
    Status {
        status: u16,
        body: ApiErrorBody,
    },
    /// Transport-level protocol confusion.
    Protocol(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Status { status, body } => write!(f, "{} (HTTP {status})", body.error),
            Error::Protocol(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl Error {
    /// A one-line hint for the user, when we know one.
    pub fn hint(&self) -> Option<&str> {
        match self {
            Error::Io(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    Some("flintvmd is not running — run `flintvm daemon start`")
                }
                std::io::ErrorKind::ConnectionRefused => {
                    Some("flintvmd is not accepting connections — run `flintvm daemon status`")
                }
                _ => None,
            },
            Error::Status { body, .. } => body.hint.as_deref(),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Opens a connection to a daemon API: plugin clients get theirs from the
/// flintvm launcher (a pre-authenticated restricted-listener connection).
pub type Connector = std::sync::Arc<dyn Fn() -> std::io::Result<UnixStream> + Send + Sync>;

pub struct Client {
    socket: PathBuf,
    connector: Option<Connector>,
}

/// Outcome of a finished exec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitStatus {
    /// Shell-style exit code (128+signal when killed).
    pub fn code(&self) -> i32 {
        match (self.code, self.signal) {
            (Some(c), _) => c,
            (None, Some(s)) => 128 + s,
            _ => 1,
        }
    }
}

fn percent(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

struct ResponseHead {
    status: u16,
    headers: BTreeMap<String, String>,
}

impl ResponseHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|s| s.as_str())
    }

    fn is_chunked(&self) -> bool {
        self.header("transfer-encoding")
            .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"))
    }

    fn content_length(&self) -> Option<usize> {
        self.header("content-length")
            .and_then(|v| v.trim().parse().ok())
    }
}

/// Reads a `Transfer-Encoding: chunked` body.
struct Chunked<B: BufRead> {
    inner: B,
    remaining: usize,
    done: bool,
}

impl<B: BufRead> Chunked<B> {
    fn new(inner: B) -> Self {
        Self {
            inner,
            remaining: 0,
            done: false,
        }
    }
}

impl<B: BufRead> Read for Chunked<B> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut line = String::new();
            let n = self.inner.read_line(&mut line)?;
            if n == 0 {
                self.done = true;
                return Ok(0);
            }
            let hex = line.trim().split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("bad chunk size {hex:?}"),
                )
            })?;
            if size == 0 {
                // Consume trailers up to the blank line.
                loop {
                    let mut t = String::new();
                    if self.inner.read_line(&mut t)? == 0 || t == "\r\n" || t == "\n" {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let want = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            self.done = true;
            return Ok(0);
        }
        self.remaining -= n;
        if self.remaining == 0 {
            // Swallow the CRLF after the chunk.
            let mut crlf = [0u8; 2];
            let _ = self.inner.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

/// Body limited by Content-Length, or read-to-EOF when there is none.
struct Limited<B: BufRead> {
    inner: B,
    remaining: Option<usize>,
}

impl<B: BufRead> Read for Limited<B> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.remaining {
            Some(0) => Ok(0),
            Some(n) => {
                let want = buf.len().min(n);
                let got = self.inner.read(&mut buf[..want])?;
                self.remaining = Some(n - got);
                Ok(got)
            }
            None => self.inner.read(buf),
        }
    }
}

/// The body of a response, decoded per its headers.
enum ResponseBody {
    Chunked(Chunked<BufReader<UnixStream>>),
    Limited(Limited<BufReader<UnixStream>>),
}

impl ResponseBody {
    fn new(head: &ResponseHead, reader: BufReader<UnixStream>) -> Self {
        // `open` always sends `Connection: close`, so read-to-EOF is a valid
        // fallback when neither framing header is present.
        if head.is_chunked() {
            ResponseBody::Chunked(Chunked::new(reader))
        } else {
            ResponseBody::Limited(Limited {
                inner: reader,
                remaining: head.content_length(),
            })
        }
    }

    /// Collect the whole body, mapping an error status to a typed API error.
    fn collect(mut self, head: &ResponseHead) -> Result<Vec<u8>> {
        let mut raw = Vec::new();
        self.read_to_end(&mut raw)?;
        if (200..300).contains(&head.status) {
            Ok(raw)
        } else {
            Err(error_from_body(head.status, &raw))
        }
    }
}

impl Read for ResponseBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ResponseBody::Chunked(c) => c.read(buf),
            ResponseBody::Limited(l) => l.read(buf),
        }
    }
}

fn error_from_body(status: u16, raw: &[u8]) -> Error {
    let body = serde_json::from_slice::<ApiErrorBody>(raw).unwrap_or_else(|_| {
        ApiErrorBody::new(
            String::from_utf8_lossy(raw).trim().to_string(),
            "http_error",
        )
    });
    Error::Status { status, body }
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            connector: None,
        }
    }

    /// A client whose connections come from `connector` (one per request).
    pub fn with_connector(connector: Connector) -> Self {
        Self {
            socket: PathBuf::from("(connector)"),
            connector: Some(connector),
        }
    }

    /// Default socket: `$FLINTVM_SOCKET`, else `~/.flintvm/flintvmd.sock`.
    pub fn from_env() -> Self {
        Self::new(default_socket_path())
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    fn connect(&self) -> Result<UnixStream> {
        let s = match &self.connector {
            Some(c) => c()?,
            None => UnixStream::connect(&self.socket)?,
        };
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        Ok(s)
    }

    fn open(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, &[u8])>,
        extra: &[(&str, &str)],
    ) -> Result<(ResponseHead, BufReader<UnixStream>)> {
        let mut s = self.connect()?;
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: flintvmd\r\nUser-Agent: flint-client/{}\r\n",
            env!("CARGO_PKG_VERSION")
        );
        // One Connection header: upgrades send their own `Connection: Upgrade`.
        if !extra
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("connection"))
        {
            req.push_str("Connection: close\r\n");
        }
        if let Some((ct, body)) = &body {
            req.push_str(&format!(
                "Content-Type: {ct}\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        for (k, v) in extra {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes())?;
        if let Some((_, body)) = body {
            s.write_all(body)?;
        }
        s.flush()?;
        let mut reader = BufReader::new(s);
        let head = read_head(&mut reader)?;
        Ok((head, reader))
    }

    fn raw(&self, method: &str, path: &str) -> Result<Vec<u8>> {
        let (head, reader) = self.open(method, path, None, &[])?;
        ResponseBody::new(&head, reader).collect(&head)
    }

    fn request<T: DeserializeOwned>(&self, method: &str, path: &str) -> Result<T> {
        let raw = self.raw(method, path)?;
        serde_json::from_slice(&raw).map_err(|e| {
            Error::Protocol(format!(
                "bad JSON from flintvmd: {e}: {}",
                String::from_utf8_lossy(&raw)
            ))
        })
    }

    fn request_body<B: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let bytes = serde_json::to_vec(body).expect("request body serialises");
        let (head, reader) = self.open(method, path, Some(("application/json", &bytes)), &[])?;
        let raw = ResponseBody::new(&head, reader).collect(&head)?;
        serde_json::from_slice(&raw).map_err(|e| {
            Error::Protocol(format!(
                "bad JSON from flintvmd: {e}: {}",
                String::from_utf8_lossy(&raw)
            ))
        })
    }

    /// A request with no body (handlers without a JSON extractor). Sending an
    /// unconsumed body on a closing connection can reset the response on macOS.
    fn request_no_body(&self, method: &str, path: &str) -> Result<()> {
        let (head, reader) = self.open(method, path, None, &[])?;
        ResponseBody::new(&head, reader).collect(&head)?;
        Ok(())
    }

    // -- plugins (main socket) ----------------------------------------------

    pub fn plugin_session(&self, req: &PluginSessionRequest) -> Result<PluginSession> {
        self.request_body("POST", "/v1/plugins/sessions", req)
    }

    pub fn plugin_revoke(&self, installation: &str) -> Result<serde_json::Value> {
        self.request("DELETE", &format!("/v1/plugins/{installation}/sessions"))
    }

    /// Move stopped VMs from another data directory into this daemon's store.
    pub fn import_vms(&self, req: &VmImportRequest) -> Result<VmImportResponse> {
        self.request_body("POST", "/v1/vms/import", req)
    }

    /// Live restricted-listener sessions, optionally of one installation.
    pub fn plugin_sessions(&self, installation: Option<&str>) -> Result<Vec<PluginSessionInfo>> {
        let path = match installation {
            Some(i) => format!("/v1/plugins/sessions?installation={}", percent(i)),
            None => "/v1/plugins/sessions".to_string(),
        };
        let l: PluginSessionList = self.request("GET", &path)?;
        Ok(l.sessions)
    }

    pub fn plugin_image(&self, req: &PluginImageRequest) -> Result<ImageInfo> {
        self.request_body("POST", "/v1/plugins/images", req)
    }

    pub fn plugin_adopt(
        &self,
        installation: &str,
        req: &PluginAdoptRequest,
    ) -> Result<PluginAdoptResponse> {
        self.request_body("POST", &format!("/v1/plugins/{installation}/adopt"), req)
    }

    /// Any JSON request (tests and tools that probe arbitrary routes).
    pub fn json(
        &self,
        method: &str,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        match body {
            Some(b) => self.request_body(method, path, b),
            None => {
                let raw = self.raw(method, path)?;
                if raw.is_empty() {
                    return Ok(serde_json::Value::Null);
                }
                serde_json::from_slice(&raw).map_err(|e| Error::Protocol(format!("bad JSON: {e}")))
            }
        }
    }

    /// Open an HTTP upgrade (`connect`, `tcp`) and return the raw stream.
    pub fn upgrade(&self, path: &str, protocol: &str) -> Result<(UnixStream, Vec<u8>)> {
        let (head, reader) = self.open(
            "POST",
            path,
            None,
            &[("Connection", "Upgrade"), ("Upgrade", protocol)],
        )?;
        if head.status != 101 {
            let body = ResponseBody::new(&head, reader).collect(&head);
            return Err(match body {
                Err(e) => e,
                Ok(_) => Error::Protocol(format!("expected 101, got {}", head.status)),
            });
        }
        let pending = reader.buffer().to_vec();
        Ok((reader.into_inner(), pending))
    }

    // -- info / read -------------------------------------------------------

    pub fn info(&self) -> Result<Info> {
        self.request("GET", "/v1/info")
    }

    pub fn list_vms(&self) -> Result<Vec<VmInfo>> {
        self.request::<VmList>("GET", "/v1/vms").map(|l| l.vms)
    }

    /// List VMs filtered by labels (all must match).
    pub fn list_vms_with_labels(
        &self,
        labels: &std::collections::BTreeMap<String, String>,
    ) -> Result<Vec<VmInfo>> {
        let mut path = String::from("/v1/vms");
        let qs: Vec<String> = labels
            .iter()
            .map(|(k, v)| format!("label={}", percent(&format!("{k}={v}"))))
            .collect();
        if !qs.is_empty() {
            path.push('?');
            path.push_str(&qs.join("&"));
        }
        self.request::<VmList>("GET", &path).map(|l| l.vms)
    }

    pub fn get_vm(&self, id: &str) -> Result<VmInfo> {
        self.request("GET", &format!("/v1/vms/{}", percent(id)))
    }

    pub fn list_images(&self) -> Result<Vec<ImageInfo>> {
        self.request::<ImageList>("GET", "/v1/images")
            .map(|l| l.images)
    }

    /// Build an image from a Flintfile recipe on the daemon
    /// (`POST /v1/images/build`).
    pub fn build_image(&self, req: &BuildImageRequest) -> Result<BuildImageResponse> {
        self.request_body("POST", "/v1/images/build", req)
    }

    /// Build with streamed step output/progress frames.
    pub fn build_image_stream(
        &self,
        req: &BuildImageRequest,
        mut on_progress: impl FnMut(BuildProgress),
    ) -> Result<BuildImageResponse> {
        let body = serde_json::to_vec(req).expect("build request serialises");
        let (head, reader) = self.open(
            "POST",
            "/v1/images/build?stream=1",
            Some(("application/json", &body)),
            &[],
        )?;
        let mut body = ResponseBody::new(&head, reader);
        if !(200..300).contains(&head.status) {
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        let mut buf = Vec::new();
        let mut response: Option<BuildImageResponse> = None;
        loop {
            buf.clear();
            if read_line_bytes(&mut body, &mut buf)? == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(line)
                .map_err(|e| Error::Protocol(format!("bad build frame: {e}: {line}")))?;
            if let Some(err) = value.get("error") {
                return Err(Error::Status {
                    status: 400,
                    body: ApiErrorBody {
                        error: err.as_str().unwrap_or("build failed").to_string(),
                        code: "build_failed".into(),
                        hint: value
                            .get("hint")
                            .and_then(|h| h.as_str())
                            .map(str::to_string),
                    },
                });
            }
            if value.get("image").is_some() && value.get("phase").is_none() {
                response = Some(
                    serde_json::from_value(value)
                        .map_err(|e| Error::Protocol(format!("bad build response: {e}")))?,
                );
            } else if value.get("phase").is_some() {
                let p: BuildProgress = serde_json::from_value(value)
                    .map_err(|e| Error::Protocol(format!("bad build progress frame: {e}")))?;
                on_progress(p);
            }
        }
        response.ok_or_else(|| Error::Protocol("build ended without a result".into()))
    }

    pub fn pull_image(&self, reference: &str) -> Result<PullImageResponse> {
        self.request_body(
            "POST",
            "/v1/images/pull",
            &PullImageRequest {
                reference: reference.into(),
            },
        )
    }

    /// Pull with progress frames (`POST /v1/images/pull?stream=1`).
    pub fn pull_image_stream(
        &self,
        reference: &str,
        mut on_progress: impl FnMut(ImageProgress),
    ) -> Result<PullImageResponse> {
        let body = serde_json::to_vec(&PullImageRequest {
            reference: reference.into(),
        })
        .expect("request body serialises");
        let (head, reader) = self.open(
            "POST",
            "/v1/images/pull?stream=1",
            Some(("application/json", &body)),
            &[],
        )?;
        let mut body = ResponseBody::new(&head, reader);
        if !(200..300).contains(&head.status) {
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        let mut buf = Vec::new();
        let mut pulled: Option<ImageInfo> = None;
        loop {
            buf.clear();
            if read_line_bytes(&mut body, &mut buf)? == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(line)
                .map_err(|e| Error::Protocol(format!("bad pull frame: {e}: {line}")))?;
            if let Some(err) = value.get("error") {
                return Err(Error::Status {
                    status: 400,
                    body: ApiErrorBody {
                        error: err.as_str().unwrap_or("pull failed").to_string(),
                        code: "pull_failed".into(),
                        hint: value
                            .get("hint")
                            .and_then(|h| h.as_str())
                            .map(str::to_string),
                    },
                });
            }
            if let Some(img) = value.get("image") {
                let image: ImageInfo = serde_json::from_value(img.clone())
                    .map_err(|e| Error::Protocol(format!("bad image: {e}")))?;
                pulled = Some(image);
            } else if value.get("phase").is_some() {
                let p: ImageProgress = serde_json::from_value(value)
                    .map_err(|e| Error::Protocol(format!("bad progress frame: {e}")))?;
                on_progress(p);
            }
        }
        let image = pulled.ok_or_else(|| Error::Protocol("pull ended without an image".into()))?;
        Ok(PullImageResponse {
            image,
            pulled: true,
        })
    }

    pub fn get_snapshot(&self, key: &str) -> Result<SnapshotInfo> {
        self.request("GET", &format!("/v1/snapshots/{}", percent(key)))
    }

    pub fn delete_image(&self, reference: &str) -> Result<()> {
        self.request_no_body("DELETE", &format!("/v1/images/{}", percent(reference)))
    }

    pub fn list_snapshots(&self, vm: Option<&str>) -> Result<Vec<SnapshotInfo>> {
        self.list_snapshots_labeled(vm, &std::collections::BTreeMap::new())
    }

    /// Snapshots with label filters.
    pub fn list_snapshots_labeled(
        &self,
        vm: Option<&str>,
        labels: &std::collections::BTreeMap<String, String>,
    ) -> Result<Vec<SnapshotInfo>> {
        let mut qs = Vec::new();
        if let Some(v) = vm {
            qs.push(format!("vm={}", percent(v)));
        }
        for (k, v) in labels {
            qs.push(format!("label={}", percent(&format!("{k}={v}"))));
        }
        let path = if qs.is_empty() {
            "/v1/snapshots".to_string()
        } else {
            format!("/v1/snapshots?{}", qs.join("&"))
        };
        self.request::<SnapshotList>("GET", &path)
            .map(|l| l.snapshots)
    }

    // -- lifecycle ---------------------------------------------------------

    pub fn create_vm(&self, req: &CreateVmRequest) -> Result<VmInfo> {
        self.request_body("POST", "/v1/vms", req)
    }

    pub fn update_vm(&self, id: &str, req: &UpdateVmRequest) -> Result<VmInfo> {
        self.request_body("PATCH", &format!("/v1/vms/{}", percent(id)), req)
    }

    pub fn start_vm(&self, id: &str) -> Result<VmInfo> {
        self.request("POST", &format!("/v1/vms/{}/start", percent(id)))
    }

    pub fn stop_vm(&self, id: &str) -> Result<VmInfo> {
        self.request("POST", &format!("/v1/vms/{}/stop", percent(id)))
    }

    pub fn pause_vm(&self, id: &str) -> Result<VmInfo> {
        self.request("POST", &format!("/v1/vms/{}/pause", percent(id)))
    }

    pub fn resume_vm(&self, id: &str) -> Result<VmInfo> {
        self.request("POST", &format!("/v1/vms/{}/resume", percent(id)))
    }

    /// A running VM's egress policy (as the VMM reports it).
    pub fn net_policy(&self, id: &str) -> Result<serde_json::Value> {
        self.request("GET", &format!("/v1/vms/{}/net", percent(id)))
    }

    /// Change a running VM's egress policy live.
    pub fn set_net_policy(&self, id: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.request_body("POST", &format!("/v1/vms/{}/net", percent(id)), body)
    }

    /// A running VM's bounded egress audit log.
    pub fn net_log(&self, id: &str, since: Option<u64>, limit: usize) -> Result<serde_json::Value> {
        let mut path = format!("/v1/vms/{}/net/log?limit={}", percent(id), limit);
        if let Some(s) = since {
            path.push_str(&format!("&since={s}"));
        }
        self.request("GET", &path)
    }

    pub fn remove_vm(&self, id: &str, force: bool) -> Result<()> {
        let path = if force {
            format!("/v1/vms/{}?force=1", percent(id))
        } else {
            format!("/v1/vms/{}", percent(id))
        };
        self.request_no_body("DELETE", &path)
    }

    pub fn snapshot_vm(
        &self,
        id: &str,
        name: Option<&str>,
        labels: std::collections::BTreeMap<String, String>,
    ) -> Result<SnapshotInfo> {
        self.snapshot_vm_with_options(id, name, labels, false)
    }

    pub fn snapshot_vm_with_options(
        &self,
        id: &str,
        name: Option<&str>,
        labels: std::collections::BTreeMap<String, String>,
        allow_secrets_in_snapshot: bool,
    ) -> Result<SnapshotInfo> {
        self.snapshot_vm_with_hooks(
            id,
            name,
            labels,
            allow_secrets_in_snapshot,
            None,
            std::collections::BTreeMap::new(),
        )
    }

    /// Snapshot with optional fork defaults (`--on-fork`, `--env`).
    pub fn snapshot_vm_with_hooks(
        &self,
        id: &str,
        name: Option<&str>,
        labels: std::collections::BTreeMap<String, String>,
        allow_secrets_in_snapshot: bool,
        on_fork: Option<String>,
        env: std::collections::BTreeMap<String, String>,
    ) -> Result<SnapshotInfo> {
        self.request_body(
            "POST",
            &format!("/v1/vms/{}/snapshots", percent(id)),
            &CreateSnapshotRequest {
                name: name.map(str::to_string),
                labels,
                allow_secrets_in_snapshot,
                on_fork,
                env,
            },
        )
    }

    pub fn delete_snapshot(&self, id: &str, force: bool) -> Result<()> {
        let path = if force {
            format!("/v1/snapshots/{}?force=1", percent(id))
        } else {
            format!("/v1/snapshots/{}", percent(id))
        };
        self.request_no_body("DELETE", &path)
    }

    /// Remove orphaned snapshot records/directories.
    pub fn prune_snapshots(&self, dry_run: bool) -> Result<Vec<String>> {
        self.request_body::<_, PruneSnapshotsResponse>(
            "POST",
            "/v1/snapshots/prune",
            &PruneSnapshotsRequest { dry_run },
        )
        .map(|r| r.pruned)
    }

    /// Register a prebuilt ext4 disk as an image.
    pub fn import_image(
        &self,
        name: &str,
        path: &str,
        labels: std::collections::BTreeMap<String, String>,
    ) -> Result<ImageInfo> {
        self.import_image_with_config(name, path, labels, None)
    }

    /// Register a prebuilt ext4 disk with optional image defaults
    /// (entrypoint/cmd/env/workdir/user).
    pub fn import_image_with_config(
        &self,
        name: &str,
        path: &str,
        labels: std::collections::BTreeMap<String, String>,
        config: Option<ImageConfigInfo>,
    ) -> Result<ImageInfo> {
        self.request_body(
            "POST",
            "/v1/images/import",
            &ImportImageRequest {
                name: name.to_string(),
                path: path.to_string(),
                labels,
                config,
            },
        )
    }

    /// Upgrade to a raw bidirectional stream to an arbitrary guest vsock port.
    pub fn connect_guest(&self, id: &str, port: u16) -> Result<ShellSession> {
        let (head, reader) = self.open(
            "POST",
            &format!("/v1/vms/{}/connect?port={port}", percent(id)),
            None,
            &[("Connection", "Upgrade"), ("Upgrade", "flint-connect")],
        )?;
        if head.status != 101 {
            let mut body = ResponseBody::new(&head, reader);
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        let pending = reader.buffer().to_vec();
        Ok(ShellSession {
            inner: reader.into_inner(),
            pending,
            pos: 0,
        })
    }

    pub fn list_vm_ports(&self, id: &str) -> Result<PortList> {
        self.request("GET", &format!("/v1/vms/{}/ports", percent(id)))
    }

    pub fn add_vm_port(&self, id: &str, port: &PortMapping) -> Result<VmInfo> {
        self.request_body("POST", &format!("/v1/vms/{}/ports", percent(id)), port)
    }

    pub fn remove_vm_port(&self, id: &str, host: u16) -> Result<VmInfo> {
        self.request("DELETE", &format!("/v1/vms/{}/ports/{}", percent(id), host))
    }

    pub fn fork_vm(&self, id: &str, req: &ForkRequest) -> Result<ForkResponse> {
        self.request_body("POST", &format!("/v1/vms/{}/fork", percent(id)), req)
    }

    // -- named networks ----------------------------------------------------

    pub fn list_networks(&self) -> Result<Vec<NetworkInfo>> {
        let list: NetworkList = self.request("GET", "/v1/networks")?;
        Ok(list.networks)
    }

    pub fn create_network(&self, name: &str) -> Result<NetworkInfo> {
        self.request_body(
            "POST",
            "/v1/networks",
            &CreateNetworkRequest {
                name: name.to_string(),
            },
        )
    }

    pub fn get_network(&self, name: &str) -> Result<NetworkInfo> {
        self.request("GET", &format!("/v1/networks/{}", percent(name)))
    }

    pub fn remove_network(&self, name: &str) -> Result<()> {
        self.request_no_body("DELETE", &format!("/v1/networks/{}", percent(name)))
    }

    // -- workspaces --------------------------------------------------------

    pub fn create_workspace(&self, req: &WorkspaceCreateRequest) -> Result<WorkspaceInfo> {
        self.request_body("POST", "/v1/workspaces", req)
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.list_workspaces_sized(false)
    }

    pub fn list_workspaces_sized(&self, size: bool) -> Result<Vec<WorkspaceInfo>> {
        let path = if size {
            "/v1/workspaces?size=1"
        } else {
            "/v1/workspaces"
        };
        let list: WorkspaceList = self.request("GET", path)?;
        Ok(list.workspaces)
    }

    pub fn gc_workspaces(&self) -> Result<WorkspaceGcResponse> {
        self.request("POST", "/v1/workspaces/gc")
    }

    pub fn workspace_secret_names(&self, name: &str) -> Result<WorkspaceSecretsResponse> {
        self.request("GET", &format!("/v1/workspaces/{}/secrets", percent(name)))
    }

    pub fn workspace_update_secrets(
        &self,
        name: &str,
        req: &WorkspaceSecretsUpdate,
    ) -> Result<WorkspaceSecretsResponse> {
        self.request_body(
            "POST",
            &format!("/v1/workspaces/{}/secrets", percent(name)),
            req,
        )
    }

    pub fn get_workspace(&self, name: &str) -> Result<WorkspaceInfo> {
        self.request("GET", &format!("/v1/workspaces/{}", percent(name)))
    }

    pub fn delete_workspace(&self, name: &str, force: bool) -> Result<()> {
        let path = if force {
            format!("/v1/workspaces/{}?force=1", percent(name))
        } else {
            format!("/v1/workspaces/{}", percent(name))
        };
        self.request_no_body("DELETE", &path)
    }

    pub fn start_workspace(&self, name: &str) -> Result<WorkspaceInfo> {
        self.request("POST", &format!("/v1/workspaces/{}/start", percent(name)))
    }

    pub fn stop_workspace(&self, name: &str, cold: bool) -> Result<WorkspaceInfo> {
        self.stop_workspace_with_options(name, cold, false)
    }

    pub fn stop_workspace_with_options(
        &self,
        name: &str,
        cold: bool,
        allow_secrets_in_snapshot: bool,
    ) -> Result<WorkspaceInfo> {
        self.request_body(
            "POST",
            &format!("/v1/workspaces/{}/stop", percent(name)),
            &WorkspaceStopRequest {
                cold,
                allow_secrets_in_snapshot,
            },
        )
    }

    pub fn fork_workspace(&self, name: &str, req: &WorkspaceForkRequest) -> Result<ForkResponse> {
        self.request_body(
            "POST",
            &format!("/v1/workspaces/{}/fork", percent(name)),
            req,
        )
    }

    pub fn workspace_diff(&self, name: &str) -> Result<WorkspaceDiffResponse> {
        self.request("POST", &format!("/v1/workspaces/{}/diff", percent(name)))
    }

    pub fn workspace_pull(
        &self,
        name: &str,
        req: &WorkspacePullRequest,
    ) -> Result<WorkspacePullResponse> {
        self.request_body(
            "POST",
            &format!("/v1/workspaces/{}/pull", percent(name)),
            req,
        )
    }

    // -- streaming ---------------------------------------------------------

    /// Run argv in the VM, streaming output to `on_event`. Returns the exit status.
    pub fn exec(
        &self,
        id: &str,
        req: &ExecRequest,
        on_event: impl FnMut(ExecEvent),
    ) -> Result<ExitStatus> {
        let bytes = serde_json::to_vec(req).expect("exec request serialises");
        let (head, reader) = self.open(
            "POST",
            &format!("/v1/vms/{}/exec", percent(id)),
            Some(("application/json", &bytes)),
            &[("Accept", "application/x-ndjson")],
        )?;
        read_exec_stream(head, reader, on_event)
    }

    /// Like `exec`, but sends `stdin` as the raw request body instead of
    /// embedding it base64 in the JSON request. Directories tarball through
    /// this path: one JSON body hit axum's 2 MB limit and surfaced as a
    /// confusing `Broken pipe`.
    pub fn exec_with_stdin(
        &self,
        id: &str,
        req: &ExecRequest,
        stdin: &[u8],
        on_event: impl FnMut(ExecEvent),
    ) -> Result<ExitStatus> {
        let meta = serde_json::to_vec(req).expect("exec request serialises");
        let meta = flint_api::b64_encode(&meta);
        let (head, reader) = self.open(
            "POST",
            &format!("/v1/vms/{}/exec?stdin=raw", percent(id)),
            Some(("application/octet-stream", stdin)),
            &[
                ("Accept", "application/x-ndjson"),
                ("X-Flint-Exec", meta.as_str()),
            ],
        )?;
        read_exec_stream(head, reader, on_event)
    }

    /// Run argv with stdin streamed as an HTTP chunked request body. The
    /// writer thread forwards local stdin chunks as they arrive (no read-to-EOF
    /// buffering), so interactive pipes and `flintvm exec` streams stay low
    /// latency; closing `stdin` ends the HTTP body and sends `stdin_close`.
    pub fn exec_streaming(
        &self,
        id: &str,
        req: &ExecRequest,
        mut stdin: Option<Box<dyn Read + Send>>,
        mut on_event: impl FnMut(ExecEvent),
    ) -> Result<ExitStatus> {
        let (head, reader) = if let Some(mut input) = stdin.take() {
            let meta = serde_json::to_vec(req).expect("exec request serialises");
            let meta = flint_api::b64_encode(&meta);
            let mut s = self.connect()?;
            let req_head = format!(
                "POST /v1/vms/{}/exec?stdin=raw HTTP/1.1\r\nHost: flintvmd\r\nUser-Agent: flint-client/{}\r\nConnection: close\r\nAccept: application/x-ndjson\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nX-Flint-Exec: {meta}\r\n\r\n",
                percent(id),
                env!("CARGO_PKG_VERSION")
            );
            s.write_all(req_head.as_bytes())?;
            s.flush()?;
            let mut writer = s.try_clone()?;
            let _ = std::thread::Builder::new()
                .name("exec-stdin".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 32 * 1024];
                    loop {
                        let n = match input.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        };
                        if writer
                            .write_all(format!("{n:x}\r\n").as_bytes())
                            .and_then(|_| writer.write_all(&buf[..n]))
                            .and_then(|_| writer.write_all(b"\r\n"))
                            .and_then(|_| writer.flush())
                            .is_err()
                        {
                            return;
                        }
                    }
                    let _ = writer.write_all(b"0\r\n\r\n");
                    let _ = writer.flush();
                });
            let mut reader = BufReader::new(s);
            let head = read_head(&mut reader)?;
            (head, reader)
        } else {
            self.open(
                "POST",
                &format!("/v1/vms/{}/exec", percent(id)),
                Some((
                    "application/json",
                    &serde_json::to_vec(req).expect("serialise"),
                )),
                &[("Accept", "application/x-ndjson")],
            )?
        };
        read_exec_stream(head, reader, &mut on_event)
    }

    /// Start argv detached (`ExecRequest.detach = true`) and return its pid.
    pub fn exec_detached(&self, id: &str, req: &ExecRequest) -> Result<u32> {
        let mut req = req.clone();
        req.detach = true;
        let resp: DetachedExec =
            self.request_body("POST", &format!("/v1/vms/{}/exec", percent(id)), &req)?;
        Ok(resp.pid)
    }

    /// Open an interactive shell (raw byte stream after the HTTP upgrade).
    pub fn shell(&self, id: &str, req: &ExecRequest) -> Result<ShellSession> {
        let bytes = serde_json::to_vec(req).expect("shell request serialises");
        let (head, reader) = self.open(
            "GET",
            &format!("/v1/vms/{}/shell", percent(id)),
            Some(("application/json", &bytes)),
            &[("Connection", "Upgrade"), ("Upgrade", "flint-shell")],
        )?;
        if head.status != 101 {
            let mut body = ResponseBody::new(&head, reader);
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        let pending = reader.buffer().to_vec();
        Ok(ShellSession {
            inner: reader.into_inner(),
            pending,
            pos: 0,
        })
    }

    /// Stream the console log. With `follow`, blocks until the connection drops.
    pub fn logs(
        &self,
        id: &str,
        follow: bool,
        tail: Option<usize>,
        on_chunk: impl FnMut(&[u8]),
    ) -> Result<()> {
        self.logs_source(id, follow, tail, None, on_chunk)
    }

    /// Like [`Client::logs`], with `source = Some("vmm")` for VMM diagnostics.
    pub fn logs_source(
        &self,
        id: &str,
        follow: bool,
        tail: Option<usize>,
        source: Option<&str>,
        mut on_chunk: impl FnMut(&[u8]),
    ) -> Result<()> {
        let mut path = format!("/v1/vms/{}/logs", percent(id));
        let mut qs = Vec::new();
        if follow {
            qs.push("follow=1".to_string());
        }
        if let Some(n) = tail {
            qs.push(format!("tail={n}"));
        }
        if let Some(src) = source {
            qs.push(format!("source={}", percent(src)));
        }
        if !qs.is_empty() {
            path.push('?');
            path.push_str(&qs.join("&"));
        }
        let (head, reader) = self.open("GET", &path, None, &[])?;
        let mut body = ResponseBody::new(&head, reader);
        if !(200..300).contains(&head.status) {
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        let mut buf = [0u8; 8192];
        loop {
            match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => on_chunk(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    /// Follow the daemon event stream (SSE). Blocks until the connection drops.
    pub fn events(&self, mut on_event: impl FnMut(Event)) -> Result<()> {
        let (head, reader) = self.open(
            "GET",
            "/v1/events",
            None,
            &[("Accept", "text/event-stream")],
        )?;
        if !(200..300).contains(&head.status) {
            let mut body = ResponseBody::new(&head, reader);
            let mut raw = Vec::new();
            let _ = body.read_to_end(&mut raw);
            return Err(error_from_body(head.status, &raw));
        }
        for line in reader.lines() {
            let line = line?;
            if let Some(data) = line.strip_prefix("data: ")
                && let Ok(ev) = serde_json::from_str::<Event>(data)
            {
                on_event(ev);
            }
        }
        Ok(())
    }

    /// Download a file from the guest (needs the real agent).
    pub fn download(&self, id: &str, guest_path: &str) -> Result<Vec<u8>> {
        let (head, reader) = self.open(
            "GET",
            &format!("/v1/vms/{}/files?path={}", percent(id), percent(guest_path)),
            None,
            &[],
        )?;
        ResponseBody::new(&head, reader).collect(&head)
    }

    /// Upload a file into the guest (needs the real agent).
    pub fn upload(&self, id: &str, guest_path: &str, mode: u32, data: &[u8]) -> Result<()> {
        let (head, reader) = self.open(
            "PUT",
            &format!(
                "/v1/vms/{}/files?path={}&mode={mode:o}",
                percent(id),
                percent(guest_path)
            ),
            Some(("application/octet-stream", data)),
            &[],
        )?;
        ResponseBody::new(&head, reader).collect(&head)?;
        Ok(())
    }

    /// Ask the daemon to exit (used by `flintvm daemon stop` and tests).
    pub fn shutdown(&self) -> Result<()> {
        self.request_no_body("POST", "/v1/shutdown")
    }

    /// Quick liveness probe.
    pub fn ping(&self) -> Result<Info> {
        self.info()
    }
}

/// A raw, upgraded shell connection.
fn read_exec_stream(
    head: ResponseHead,
    reader: BufReader<UnixStream>,
    mut on_event: impl FnMut(ExecEvent),
) -> Result<ExitStatus> {
    let mut body = ResponseBody::new(&head, reader);
    if !(200..300).contains(&head.status) {
        let mut raw = Vec::new();
        let _ = body.read_to_end(&mut raw);
        return Err(error_from_body(head.status, &raw));
    }
    let mut buf = Vec::new();
    let mut status = ExitStatus {
        code: None,
        signal: None,
    };
    loop {
        buf.clear();
        if read_line_bytes(&mut body, &mut buf)? == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        match decode_exec_event(line) {
            Ok(ExecEvent::Exit { code, signal }) => {
                status = ExitStatus { code, signal };
            }
            Ok(ev) => on_event(ev),
            Err(e) => return Err(Error::Protocol(e)),
        }
    }
    Ok(status)
}

pub struct ShellSession {
    inner: UnixStream,
    /// Bytes the HTTP header reader buffered past the response headers; they
    /// are part of the upgraded stream and must not be discarded.
    pending: Vec<u8>,
    pos: usize,
}

impl ShellSession {
    /// Clone the underlying socket for writing. Buffered unread bytes stay with
    /// the original reader (a writer clone never reads them).
    pub fn try_clone(&self) -> std::io::Result<ShellSession> {
        Ok(ShellSession {
            inner: self.inner.try_clone()?,
            pending: Vec::new(),
            pos: 0,
        })
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown(std::net::Shutdown::Both);
    }

    /// Half-close the writing direction (delivers EOF to the peer while reads
    /// keep working; HTTP upgrade tunnels rely on this).
    pub fn shutdown_write(&self) {
        let _ = self.inner.shutdown(std::net::Shutdown::Write);
    }

    /// Bound blocking reads (useful for scripts and tests).
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

impl Read for ShellSession {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.pending.len() {
            let n = buf.len().min(self.pending.len() - self.pos);
            buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == self.pending.len() {
                self.pending.clear();
                self.pos = 0;
            }
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Write for ShellSession {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn read_head(reader: &mut BufReader<UnixStream>) -> Result<ResponseHead> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(Error::Protocol(
            "flintvmd closed the connection without a response".into(),
        ));
    }
    let mut parts = line.trim_end().splitn(3, ' ');
    let _http = parts.next();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Protocol(format!("bad status line {line:?}")))?;
    let mut headers = BTreeMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            return Err(Error::Protocol("truncated response headers".into()));
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(ResponseHead { status, headers })
}

fn read_line_bytes(reader: &mut dyn Read, out: &mut Vec<u8>) -> Result<usize> {
    let mut byte = [0u8; 1];
    let mut total = 0;
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(total),
            Ok(_) => {
                total += 1;
                if byte[0] == b'\n' {
                    return Ok(total);
                }
                out.push(byte[0]);
                if out.len() > 8 * 1024 * 1024 {
                    return Err(Error::Protocol("exec frame over 8 MiB".into()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Io(e)),
        }
    }
}

/// `~/.flintvm/flintvmd.sock`, overridable with `FLINTVM_SOCKET`.
pub fn default_socket_path() -> PathBuf {
    if let Some(p) = flint_api::env::non_empty("SOCKET") {
        return PathBuf::from(p);
    }
    data_dir().join(flint_api::SOCKET_NAME)
}

/// `~/.flintvm`, overridable with `FLINTVM_DATA_DIR`.
pub fn data_dir() -> PathBuf {
    flint_api::data_dir()
}

/// Wait for a daemon socket to answer, up to `timeout`.
#[allow(unused_assignments)]
pub fn wait_for_daemon(socket: &Path, timeout: Duration) -> Result<Info> {
    let start = Instant::now();
    let client = Client::new(socket);
    let mut last = None;
    loop {
        match client.info() {
            Ok(info) => return Ok(info),
            Err(e) => last = Some(e),
        }
        if start.elapsed() >= timeout {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(last.unwrap_or_else(|| Error::Protocol("timed out waiting for flintvmd to start".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_shell_codes() {
        assert_eq!(
            ExitStatus {
                code: Some(0),
                signal: None
            }
            .code(),
            0
        );
        assert_eq!(
            ExitStatus {
                code: Some(7),
                signal: None
            }
            .code(),
            7
        );
        assert_eq!(
            ExitStatus {
                code: None,
                signal: Some(9)
            }
            .code(),
            137
        );
    }

    #[test]
    fn percent_escapes() {
        assert_eq!(percent("/tmp/a b"), "/tmp/a%20b");
        assert_eq!(percent("plain"), "plain");
    }

    #[test]
    fn chunked_decodes() {
        let raw = b"4\r\nwiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut c = Chunked::new(&raw[..]);
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert_eq!(out, "wikipedia");
    }

    #[test]
    fn default_socket_respects_env() {
        // Only checks the shape; env mutation would race other tests.
        assert!(default_socket_path().ends_with("flintvmd.sock"));
    }
}

#[cfg(test)]
mod upgrade_buffer_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn connect_guest_keeps_bytes_buffered_with_the_upgrade_response() {
        let dir = PathBuf::from(format!("/tmp/flint-upg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("d.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match s.read(&mut b) {
                    Ok(0) => return,
                    Ok(_) => head.push(b[0]),
                    Err(_) => return,
                }
            }
            // Coalesce the 101 response with the first tunneled bytes, like a
            // fast guest banner arriving in the same read.
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: flint-connect\r\n\r\nBANNER\n",
            )
            .unwrap();
            s.flush().unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let c = Client::new(&sock);
        let mut session = c.connect_guest("vm", 7000).unwrap();
        let mut got = [0u8; 7];
        session
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        session.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"BANNER\n");
        drop(session);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
