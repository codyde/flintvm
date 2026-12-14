//! HTTP/1.1 + JSON API over a unix socket.
//!
//! Exec streams chunked NDJSON lines (`{"stream":"stdout","data":"<b64>"}`,
//! `{"exit":N}`); `shell` upgrades to a raw bidirectional stream; `/v1/events`
//! is SSE.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use flint_api::*;
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::agent;
use crate::error::{DResult, DaemonError};
use crate::manager::Daemon;

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/info", get(info))
        .route("/v1/vms", get(list_vms).post(create_vm))
        .route("/v1/vms/{key}", get(get_vm).delete(delete_vm))
        .route("/v1/vms/{key}/start", post(start_vm))
        .route("/v1/vms/{key}/stop", post(stop_vm))
        .route("/v1/vms/{key}/pause", post(pause_vm))
        .route("/v1/vms/{key}/resume", post(resume_vm))
        .route("/v1/vms/{key}/exec", post(exec_vm))
        .route("/v1/vms/{key}/shell", get(shell_vm))
        .route("/v1/vms/{key}/logs", get(logs_vm))
        .route("/v1/vms/{key}/files", get(download_file).put(upload_file))
        .route("/v1/vms/{key}/snapshots", post(snapshot_vm))
        .route("/v1/vms/{key}/fork", post(fork_vm))
        .route("/v1/snapshots", get(list_snapshots))
        .route("/v1/snapshots/{key}", get(get_snapshot).delete(delete_snapshot))
        .route("/v1/images", get(list_images))
        .route("/v1/images/pull", post(pull_image))
        .route("/v1/images/{reference}", axum::routing::delete(delete_image))
        .route("/v1/events", get(events))
        .route("/v1/shutdown", post(shutdown))
        .fallback(not_found)
        .with_state(d)
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"ok": true}))
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorBody::new("no such endpoint", "not_found").with_hint("the API lives under /v1; see `flint info`")),
    )
}

async fn info(State(d): State<Arc<Daemon>>) -> Json<Info> {
    Json(d.info())
}

async fn list_vms(State(d): State<Arc<Daemon>>) -> DResult<Json<VmList>> {
    let vms = d
        .store
        .list_vms()?
        .into_iter()
        .map(|r| r.info)
        .collect();
    Ok(Json(VmList { vms }))
}

async fn create_vm(State(d): State<Arc<Daemon>>, Json(req): Json<CreateVmRequest>) -> DResult<Response> {
    let info = d.create_vm(req).await?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

async fn get_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.resolve_vm(&key)?.info))
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    #[serde(default)]
    force: Option<String>,
}

async fn delete_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> DResult<StatusCode> {
    let force = matches!(q.force.as_deref(), Some("1" | "true" | "yes"));
    d.remove_vm(&key, force).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.start_vm(&key).await?))
}

async fn stop_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.stop_vm(&key).await?))
}

async fn pause_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.pause_vm(&key).await?))
}

async fn resume_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.resume_vm(&key).await?))
}

// ---------------------------------------------------------------------------
// exec: chunked NDJSON
// ---------------------------------------------------------------------------

async fn exec_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Json(mut req): Json<ExecRequest>,
) -> DResult<Response> {
    let row = d.resolve_vm(&key)?;
    // VM-level env applies to every exec; request-level values win.
    for (k, v) in &row.info.env {
        req.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    if req.argv.is_empty() {
        return Err(DaemonError::bad_request("exec needs an argv")
            .with_hint("for example `flint exec NAME -- uname -a`"));
    }
    let mut conn = d.agent_conn(&row, AGENT_PORT).await?;
    agent::start_exec(&mut conn, &req).await.map_err(agent_io_error)?;

    let stream = futures_util::stream::unfold(
        Some(conn),
        |state| async move {
            let mut conn = state?;
            loop {
                match agent::next_exec_event(&mut conn).await {
                    Ok(ExecEvent::Exit { code, signal }) => {
                        let line = encode_exec_event(&ExecEvent::Exit { code, signal });
                        return Some((Ok::<_, Infallible>(Bytes::from(format!("{line}\n"))), None));
                    }
                    Ok(ExecEvent::Error(msg)) => {
                        let line = encode_exec_event(&ExecEvent::Error(msg));
                        return Some((Ok::<_, Infallible>(Bytes::from(format!("{line}\n"))), None));
                    }
                    Ok(ev) => {
                        let line = encode_exec_event(&ev);
                        return Some((Ok::<_, Infallible>(Bytes::from(format!("{line}\n"))), Some(conn)));
                    }
                    Err(e) => {
                        let line = encode_exec_event(&ExecEvent::Error(e.to_string()));
                        return Some((Ok::<_, Infallible>(Bytes::from(format!("{line}\n"))), None));
                    }
                }
            }
        },
    );
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap())
}

fn no_agent_error(info: &VmInfo) -> DaemonError {
    DaemonError::unavailable(
        format!(
            "VM {} has no guest agent (bootstrap image)",
            info.name
        ),
        "this image's init only answers ping; exec/shell/files need an image with flint-agent. `flint logs` and `flint stop` still work",
    )
}

fn agent_io_error(e: std::io::Error) -> DaemonError {
    DaemonError::unavailable(
        format!("guest agent connection failed: {e}"),
        "the VM may have just stopped; check `flint ls` and `flint logs NAME`",
    )
}

// ---------------------------------------------------------------------------
// shell: HTTP upgrade to a raw stream
// ---------------------------------------------------------------------------

async fn shell_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    req: Request,
) -> DResult<Response> {
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    let (parts, body) = req.into_parts();
    let on_upgrade = parts
        .extensions
        .get::<hyper::upgrade::OnUpgrade>()
        .cloned()
        .ok_or_else(|| {
            DaemonError::bad_request("shell requires an HTTP upgrade")
                .with_hint("use `flint shell NAME`")
        })?;
    let raw = axum::body::to_bytes(body, 1024 * 1024).await.map_err(|e| {
        DaemonError::bad_request(format!("bad shell request body: {e}"))
    })?;
    let mut exec_req: ExecRequest = if raw.is_empty() {
        ExecRequest::default()
    } else {
        serde_json::from_slice(&raw).map_err(|e| DaemonError::bad_request(format!("bad shell request: {e}")))?
    };
    for (k, v) in &row.info.env {
        exec_req.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if exec_req.argv.is_empty() {
        exec_req.argv = vec!["/bin/sh".into()];
    }
    exec_req.tty = true;

    let d2 = Arc::clone(&d);
    let name = row.info.name.clone();
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let io = hyper_util::rt::TokioIo::new(upgraded);
                if let Err(e) = run_shell(d2, row, exec_req, io).await {
                    tracing::debug!(vm = %name, "shell ended: {e}");
                }
            }
            Err(e) => tracing::debug!(vm = %name, "upgrade failed: {e}"),
        }
    });

    Ok(Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "flint-shell")
        .body(Body::empty())
        .unwrap())
}

async fn run_shell<S>(d: Arc<Daemon>, row: crate::store::VmRow, req: ExecRequest, io: S) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let conn = d
        .agent_conn(&row, AGENT_PORT)
        .await
        .map_err(|e| std::io::Error::other(e.body.error))?;
    let mut conn = conn;
    agent::start_exec(&mut conn, &req).await?;
    let boxed = conn.into_inner();
    let (mut agent_r, mut agent_w) = tokio::io::split(boxed);
    let (mut client_r, mut client_w) = tokio::io::split(io);

    let stdin_task = async {
        let mut buf = [0u8; 8192];
        loop {
            match client_r.read(&mut buf).await {
                Ok(0) => {
                    let _ = agent::write_frame(&mut agent_w, &serde_json::json!({"op":"stdin_close"})).await;
                    return Ok::<(), std::io::Error>(());
                }
                Ok(n) => {
                    use base64::Engine as _;
                    let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                    agent::write_frame(&mut agent_w, &serde_json::json!({"op":"stdin","data":data})).await?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    };

    let stdout_task = async {
        loop {
            let frame = match agent::read_frame(&mut agent_r).await {
                Ok(f) => f,
                Err(e) => {
                    tracing::debug!("shell: agent read error: {e}");
                    return Err(e);
                }
            };
            let Some(v) = frame else { break };
            match v.get("kind").and_then(|k| k.as_str()).unwrap_or("") {
                "stdout" | "stderr" => {
                    let data = v.get("data").and_then(|d| d.as_str()).unwrap_or_default();
                    use base64::Engine as _;
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                        client_w.write_all(&bytes).await?;
                        client_w.flush().await?;
                    }
                }
                "exit" => {
                    client_w.flush().await?;
                    break;
                }
                "error" => {
                    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("agent error");
                    client_w
                        .write_all(format!("\r\n[flint] {msg}\r\n").as_bytes())
                        .await?;
                    break;
                }
                _ => {}
            }
        }
        let _ = client_w.shutdown().await;
        Ok::<(), std::io::Error>(())
    };

    tokio::select! {
        r = stdin_task => r,
        r = stdout_task => r,
    }
}

// ---------------------------------------------------------------------------
// logs
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    tail: Option<usize>,
}

async fn logs_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<LogQuery>,
) -> DResult<Response> {
    let row = d.resolve_vm(&key)?;
    let path = std::path::PathBuf::from(&row.info.console_log);
    let follow = matches!(q.follow.as_deref(), Some("1" | "true" | "yes"));
    if !path.exists() {
        std::fs::File::create(&path)?;
    }
    // The prefix is history: the tail when requested, else the whole log so far.
    let mut history = match q.tail {
        Some(n) => crate::fsutil::tail_lines(&path, n)?,
        None => std::fs::read_to_string(&path).unwrap_or_default(),
    };
    if !history.is_empty() && !history.ends_with('\n') {
        history.push('\n');
    }
    if !follow {
        return Ok(Response::builder()
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from(history))
            .unwrap());
    }
    // Follow: serve the history, then poll for appends until the VM is gone.
    use tokio::io::{AsyncSeekExt, SeekFrom};
    let mut file = tokio::fs::File::open(&path).await?;
    file.seek(SeekFrom::End(0)).await?;
    let d2 = Arc::clone(&d);
    let vm_id = row.info.id.clone();
    let prefix = futures_util::stream::once(async move { Ok::<_, Infallible>(Bytes::from(history)) });
    let shutdown = d.shutdown_rx();
    let body_stream = futures_util::stream::unfold((file, d2, vm_id), move |(mut file, d, vm_id)| {
        let mut shutdown = shutdown.clone();
        async move {
        loop {
            if *shutdown.borrow() {
                return None;
            }
            let mut buf = vec![0u8; 16 * 1024];
            match file.read(&mut buf).await {
                Ok(0) => {
                    let active = d
                        .store
                        .get_vm(&vm_id)
                        .ok()
                        .flatten()
                        .map(|r| r.info.state.is_active())
                        .unwrap_or(false);
                    if !active {
                        return None;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                        _ = shutdown.changed() => return None,
                    }
                }
                Ok(n) => {
                    buf.truncate(n);
                    return Some((Ok::<_, Infallible>(Bytes::from(buf)), (file, d, vm_id)));
                }
                Err(_) => return None,
            }
        }
        }
    });
    let stream = prefix.chain(body_stream);
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap())
}

// ---------------------------------------------------------------------------
// files (guest agent)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    path: String,
    #[serde(default)]
    mode: Option<String>,
}

async fn download_file(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<FileQuery>,
) -> DResult<Response> {
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    let conn = d.agent_conn(&row, AGENT_PORT).await?;
    let data = agent::read_file(conn, &q.path).await.map_err(|e| {
        DaemonError::new(StatusCode::BAD_REQUEST, format!("cannot read {}: {e}", q.path), "file_error")
    })?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(data))
        .unwrap())
}

async fn upload_file(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<FileQuery>,
    body: Bytes,
) -> DResult<StatusCode> {
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    let mode = q
        .mode
        .as_deref()
        .and_then(|m| u32::from_str_radix(m.trim_start_matches("0o"), 8).ok())
        .unwrap_or(0o644);
    let conn = d.agent_conn(&row, AGENT_PORT).await?;
    agent::write_file(conn, &q.path, mode, &body).await.map_err(|e| {
        DaemonError::new(
            StatusCode::BAD_REQUEST,
            format!("cannot write {}: {e}", q.path),
            "file_error",
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// snapshots / forks
// ---------------------------------------------------------------------------

async fn snapshot_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Json(req): Json<CreateSnapshotRequest>,
) -> DResult<Response> {
    let snap = d.snapshot_vm(&key, req.name, "").await?;
    Ok((StatusCode::CREATED, Json(snap)).into_response())
}

async fn list_snapshots(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<SnapshotList>> {
    let vm = q
        .iter()
        .find(|(k, _)| k == "vm")
        .map(|(_, v)| v.as_str());
    let snapshots = d.store.list_snapshots(vm)?;
    Ok(Json(SnapshotList { snapshots }))
}

async fn get_snapshot(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<SnapshotInfo>> {
    Ok(Json(d.resolve_snapshot(&key)?))
}

async fn delete_snapshot(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<StatusCode> {
    d.delete_snapshot(&key).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn fork_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Json(req): Json<ForkRequest>,
) -> DResult<Json<VmList>> {
    let vms = d.fork_snapshot(&key, req).await?;
    Ok(Json(VmList { vms }))
}

// ---------------------------------------------------------------------------
// images
// ---------------------------------------------------------------------------

async fn list_images(State(d): State<Arc<Daemon>>) -> DResult<Json<ImageList>> {
    Ok(Json(ImageList { images: d.images.list().await? }))
}

async fn pull_image(
    State(d): State<Arc<Daemon>>,
    Json(req): Json<PullImageRequest>,
) -> DResult<Json<PullImageResponse>> {
    Ok(Json(d.images.pull(&req.reference).await?))
}

async fn delete_image(
    State(d): State<Arc<Daemon>>,
    Path(reference): Path<String>,
) -> DResult<StatusCode> {
    d.images.remove(&reference).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// events / shutdown
// ---------------------------------------------------------------------------

async fn events(State(d): State<Arc<Daemon>>) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = d.subscribe();
    let shutdown = d.shutdown_rx();
    let stream = futures_util::stream::unfold((rx, shutdown), move |(mut rx, mut shutdown)| {
        async move {
            loop {
                if *shutdown.borrow() {
                    return None;
                }
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            let data = serde_json::to_string(&ev).unwrap_or_default();
                            return Some((Ok(SseEvent::default().data(data)), (rx, shutdown)));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = shutdown.changed() => return None,
                }
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn shutdown(State(d): State<Arc<Daemon>>) -> Json<serde_json::Value> {
    let d2 = Arc::clone(&d);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        d2.request_shutdown();
    });
    Json(serde_json::json!({"ok": true}))
}

