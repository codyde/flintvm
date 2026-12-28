//! HTTP/1.1 + JSON API over a unix socket.
//!
//! Exec streams chunked NDJSON lines (`{"stream":"stdout","data":"<b64>"}`,
//! `{"exit":N}`); `shell` upgrades to a raw bidirectional stream (client→server
//! frames carry stdin/resize, server→client is raw terminal output);
//! `/v1/events` is SSE and `/v1/images/pull?stream=1` streams progress.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use flint_api::*;
use flint_proto::{Event as AgentEvent, ExecOptions, Request};
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::build::BuildProgressFn;
use crate::error::{DResult, DaemonError};
use crate::images::ProgressFn;
use crate::manager::Daemon;
use crate::store::VmRow;

/// Request-side unknown-field validation. Request-only structs use
/// `deny_unknown_fields`; shared response/request types (PortMapping, Volume,
/// WorkspaceMount, ImageConfigInfo) stay lenient on deserialize so clients can
/// read responses from a newer daemon, while nested request objects are
/// checked here before deserialisation.
trait RequestFields {
    fn check_fields(_value: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }
}

fn check_keys(value: &serde_json::Value, allowed: &[&str]) -> Result<(), String> {
    if let Some(obj) = value.as_object() {
        for key in obj.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("unknown field `{key}`"));
            }
        }
    }
    Ok(())
}

fn check_array<T: RequestFields>(value: &serde_json::Value, field: &str) -> Result<(), String> {
    if let Some(arr) = value.get(field).and_then(|v| v.as_array()) {
        for item in arr {
            T::check_fields(item)?;
        }
    }
    Ok(())
}

fn check_nested<T: RequestFields>(value: &serde_json::Value, field: &str) -> Result<(), String> {
    if let Some(item) = value.get(field)
        && !item.is_null()
    {
        T::check_fields(item)?;
    }
    Ok(())
}

impl RequestFields for flint_api::PortMapping {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_keys(value, &["host", "guest", "protocol", "bind", "stride"])
    }
}

impl RequestFields for Volume {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_keys(value, &["host", "guest", "read_only"])
    }
}

impl RequestFields for WorkspaceMount {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_keys(value, &["host", "guest", "read_only"])
    }
}

impl RequestFields for ImageConfigInfo {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_keys(
            value,
            &[
                "entrypoint",
                "cmd",
                "env",
                "working_dir",
                "user",
                "labels",
                "stop_signal",
                "exposed_ports",
            ],
        )
    }
}

impl RequestFields for CreateVmRequest {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_array::<PortMapping>(value, "ports")?;
        check_array::<Volume>(value, "volumes")
    }
}

impl RequestFields for UpdateVmRequest {}

impl RequestFields for ForkRequest {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_array::<PortMapping>(value, "ports")
    }
}

impl RequestFields for WorkspaceCreateRequest {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_array::<PortMapping>(value, "ports")?;
        check_array::<WorkspaceMount>(value, "mounts")
    }
}

impl RequestFields for WorkspaceForkRequest {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_array::<PortMapping>(value, "ports")
    }
}

impl RequestFields for ImportImageRequest {
    fn check_fields(value: &serde_json::Value) -> Result<(), String> {
        check_nested::<ImageConfigInfo>(value, "config")
    }
}

macro_rules! no_nested_request_fields {
    ($($t:ty),* $(,)?) => {
        $(impl RequestFields for $t {})*
    };
}
no_nested_request_fields!(
    CreateSnapshotRequest,
    PruneSnapshotsRequest,
    WorkspaceSecretsUpdate,
    WorkspaceStopRequest,
    WorkspacePullRequest,
    PullImageRequest,
    BuildImageRequest,
    CreateNetworkRequest,
);

/// Strict JSON body extractor: deserialisation failures and unknown fields in
/// request-only types or nested shared types become a 400 `ApiErrorBody`
/// naming the offending field instead of axum's default 422 plain-text
/// rejection. Shared response types themselves remain lenient.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned + RequestFields,
{
    type Rejection = DaemonError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        let value = match axum::Json::<serde_json::Value>::from_request(req, state).await {
            Ok(axum::Json(v)) => v,
            Err(rej) => {
                return Err(DaemonError::bad_request(format!(
                    "invalid request body: {}",
                    rej.body_text()
                )));
            }
        };
        T::check_fields(&value)
            .map_err(|m| DaemonError::bad_request(format!("invalid request body: {m}")))?;
        serde_json::from_value::<T>(value)
            .map(ApiJson)
            .map_err(|e| DaemonError::bad_request(format!("invalid request body: {e}")))
    }
}

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/info", get(info))
        .route("/v1/vms", get(list_vms).post(create_vm))
        .route(
            "/v1/vms/{key}",
            get(get_vm).patch(update_vm).delete(delete_vm),
        )
        .route("/v1/vms/{key}/start", post(start_vm))
        .route("/v1/vms/{key}/stop", post(stop_vm))
        .route("/v1/vms/{key}/pause", post(pause_vm))
        .route("/v1/vms/{key}/resume", post(resume_vm))
        .route("/v1/vms/{key}/exec", post(exec_vm))
        .route("/v1/vms/{key}/shell", get(shell_vm))
        .route("/v1/vms/{key}/logs", get(logs_vm))
        .route("/v1/vms/{key}/files", get(download_file).put(upload_file))
        .route("/v1/vms/{key}/connect", post(connect_vm))
        .route("/v1/vms/{key}/ports", get(list_vm_ports).post(add_vm_port))
        .route(
            "/v1/vms/{key}/ports/{host}",
            axum::routing::delete(remove_vm_port),
        )
        .route(
            "/v1/vms/{key}/net",
            get(net_policy_get).post(net_policy_set),
        )
        .route("/v1/vms/{key}/net/log", get(net_log_get))
        .route("/v1/vms/{key}/snapshots", post(snapshot_vm))
        .route("/v1/vms/{key}/fork", post(fork_vm))
        .route(
            "/v1/workspaces",
            get(list_workspaces).post(create_workspace),
        )
        .route(
            "/v1/workspaces/{name}",
            get(get_workspace).delete(delete_workspace),
        )
        .route("/v1/workspaces/{name}/start", post(start_workspace))
        .route("/v1/workspaces/{name}/stop", post(stop_workspace))
        .route("/v1/workspaces/{name}/fork", post(fork_workspace))
        .route("/v1/workspaces/gc", post(gc_workspaces))
        .route(
            "/v1/workspaces/{name}/secrets",
            get(get_workspace_secrets).post(update_workspace_secrets),
        )
        .route("/v1/workspaces/{name}/diff", post(diff_workspace))
        .route("/v1/workspaces/{name}/pull", post(pull_workspace))
        .route("/v1/snapshots", get(list_snapshots))
        .route("/v1/snapshots/prune", post(prune_snapshots))
        .route(
            "/v1/snapshots/{key}",
            get(get_snapshot).delete(delete_snapshot),
        )
        .route("/v1/images", get(list_images))
        .route("/v1/images/pull", post(pull_image))
        .route("/v1/images/build", post(build_image))
        .route("/v1/images/import", post(import_image))
        .route(
            "/v1/images/{reference}",
            axum::routing::delete(delete_image),
        )
        .route("/v1/networks", get(list_networks).post(create_network))
        .route(
            "/v1/networks/{name}",
            get(get_network).delete(delete_network),
        )
        .route("/v1/events", get(events))
        .route(
            "/v1/plugins/sessions",
            get(plugin_sessions).post(plugin_session),
        )
        .route(
            "/v1/plugins/{installation}/sessions",
            axum::routing::delete(plugin_revoke),
        )
        .route("/v1/plugins/images", post(plugin_image))
        .route("/v1/vms/import", post(import_vms))
        .route("/v1/plugins/{installation}/adopt", post(plugin_adopt))
        .route("/v1/shutdown", post(shutdown))
        .fallback(not_found)
        .with_state(d)
}

/// Plugin-owned objects are stamped only by the restricted listener and
/// explicit adoption; local requests may not use the owner label or the
/// plugin name namespace.
fn reserved_label(labels: &std::collections::BTreeMap<String, String>) -> DResult<()> {
    if labels.contains_key(OWNER_LABEL) {
        return Err(DaemonError::bad_request(format!(
            "the label {OWNER_LABEL:?} is reserved for flintvm plugins"
        )));
    }
    Ok(())
}

fn reserved_name(name: Option<&str>) -> DResult<()> {
    if let Some(n) = name
        && n.starts_with(PLUGIN_NAME_PREFIX)
    {
        return Err(DaemonError::bad_request(format!(
            "names starting with {PLUGIN_NAME_PREFIX:?} are reserved for flintvm plugins"
        )));
    }
    Ok(())
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"ok": true}))
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(
            ApiErrorBody::new("no such endpoint", "not_found")
                .with_hint("the API lives under /v1; see `flintvm info`"),
        ),
    )
}

async fn info(State(d): State<Arc<Daemon>>) -> Json<Info> {
    Json(d.info())
}

pub(crate) fn label_filters(q: &[(String, String)]) -> Vec<(String, String)> {
    q.iter()
        .filter(|(k, _)| k == "label")
        .filter_map(|(_, v)| v.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn list_networks(State(d): State<Arc<Daemon>>) -> DResult<Json<NetworkList>> {
    Ok(Json(NetworkList {
        networks: d.list_networks()?,
    }))
}

async fn create_network(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<CreateNetworkRequest>,
) -> DResult<Response> {
    let info = d.create_network(&req.name)?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

async fn get_network(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<Json<NetworkInfo>> {
    let mut info = d
        .list_networks()?
        .into_iter()
        .find(|n| n.name == name)
        .ok_or_else(|| {
            DaemonError::not_found(
                format!("no network named {name:?}"),
                "run `flintvm network ls`",
            )
        })?;
    info.vms.sort();
    Ok(Json(info))
}

async fn delete_network(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<StatusCode> {
    d.remove_network(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_vms(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<VmList>> {
    let labels = label_filters(&q);
    let mut vms: Vec<VmInfo> = d.store.list_vms()?.into_iter().map(|r| r.info).collect();
    if !labels.is_empty() {
        vms.retain(|v| labels.iter().all(|(k, val)| v.labels.get(k) == Some(val)));
    }
    Ok(Json(VmList { vms }))
}

async fn create_vm(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<CreateVmRequest>,
) -> DResult<Response> {
    reserved_label(&req.labels)?;
    reserved_name(req.name.as_deref())?;
    let info = d.create_vm(req).await?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

async fn update_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    ApiJson(req): ApiJson<UpdateVmRequest>,
) -> DResult<Json<VmInfo>> {
    Ok(Json(d.update_vm(&key, req).await?))
}

async fn get_vm(State(d): State<Arc<Daemon>>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    Ok(Json(d.inspect_vm(&key).await?))
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    #[serde(default)]
    pub(crate) force: Option<String>,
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

async fn list_vm_ports(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
) -> DResult<Json<PortList>> {
    Ok(Json(d.list_vm_ports(&key)?))
}

async fn add_vm_port(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    ApiJson(port): ApiJson<PortMapping>,
) -> DResult<Json<VmInfo>> {
    Ok(Json(d.add_vm_port(&key, port).await?))
}

async fn remove_vm_port(
    State(d): State<Arc<Daemon>>,
    Path((key, host)): Path<(String, String)>,
) -> DResult<Json<VmInfo>> {
    let host: u16 = host
        .parse()
        .map_err(|_| DaemonError::bad_request(format!("bad host port {host:?} (want 1-65535)")))?;
    Ok(Json(d.remove_vm_port(&key, host).await?))
}

// ---------------------------------------------------------------------------
// raw guest vsock port (PROTOCOL §2)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ConnectQuery {
    pub port: u32,
}

async fn connect_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<ConnectQuery>,
    req: axum::extract::Request,
) -> DResult<Response> {
    d.ensure_awake_for_use(&key).await?;
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    let (parts, _body) = req.into_parts();
    let on_upgrade = parts
        .extensions
        .get::<hyper::upgrade::OnUpgrade>()
        .cloned()
        .ok_or_else(|| {
            DaemonError::bad_request("connect requires an HTTP upgrade")
                .with_hint("for example `curl --unix-socket ~/.flintvm/flintvmd.sock -X POST 'http://localhost/v1/vms/NAME/connect?port=5252' -H 'Connection: Upgrade' -H 'Upgrade: flint-connect'`")
        })?;
    let port = q.port;
    let spec = d.spec_for(&row)?;
    // Connect before acknowledging the upgrade so a refused port is a real
    // HTTP error the client can print.
    let mut guest = d.backend.connect_guest(&spec, port).await.map_err(|e| {
        DaemonError::unavailable(
            format!("cannot connect to guest port {port} on VM {}: {e}", row.info.name),
            "check that a service is listening on that guest vsock port (5252 is flint-agent); this is vsock, not TCP — publish TCP services with `flintvm run -p HOST:GUEST`",
        )
    })?;
    let name = row.info.name.clone();
    let vm_id = row.info.id.clone();
    d.vm_activity_begin(&vm_id);
    let act_daemon = Arc::clone(&d);
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let mut io = hyper_util::rt::TokioIo::new(upgraded);
                let _ = tokio::io::copy_bidirectional(&mut io, &mut guest).await;
            }
            Err(e) => tracing::debug!(vm = %name, "connect upgrade failed: {e}"),
        }
        act_daemon.vm_activity_end(&vm_id);
    });
    Ok(Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "flint-connect")
        .body(Body::empty())
        .unwrap())
}

// ---------------------------------------------------------------------------
// exec: chunked NDJSON
// ---------------------------------------------------------------------------

pub(crate) fn no_agent_error(info: &VmInfo) -> DaemonError {
    DaemonError::unavailable(
        format!("VM {} has no reachable guest agent", info.name),
        "the console is available with `flintvm logs NAME`; if the image was built without flint-agent, pull it again",
    )
}

#[derive(Debug, Default, Deserialize)]
pub struct ExecQuery {
    /// `raw` sends the request JSON in `X-Flint-Exec` and stdin in the body.
    #[serde(default)]
    pub(crate) stdin: Option<String>,
}

pub(crate) async fn exec_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<ExecQuery>,
    request: axum::extract::Request,
) -> DResult<Response> {
    let (parts, body) = request.into_parts();
    let (mut req, stdin_stream) = if q.stdin.as_deref() == Some("raw") {
        let meta = parts
            .headers
            .get("x-flint-exec")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                DaemonError::bad_request("exec?stdin=raw needs an X-Flint-Exec header")
            })?;
        let json = b64_decode(meta).map_err(|_| {
            DaemonError::bad_request("X-Flint-Exec must be base64-encoded exec JSON")
        })?;
        let exec: ExecRequest = serde_json::from_slice(&json)
            .map_err(|e| DaemonError::bad_request(format!("bad exec request: {e}")))?;
        (exec, Some(body))
    } else {
        // Same ceiling as the default JSON extractor this replaced.
        let bytes = axum::body::to_bytes(body, 2 * 1024 * 1024)
            .await
            .map_err(|e| DaemonError::bad_request(format!("bad exec body: {e}")))?;
        let exec: ExecRequest = serde_json::from_slice(&bytes)
            .map_err(|e| DaemonError::bad_request(format!("bad exec request: {e}")))?;
        (exec, None)
    };
    d.ensure_awake_for_use(&key).await?;
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    if req.argv.is_empty() && !req.image_exec {
        return Err(DaemonError::bad_request("exec needs an argv")
            .with_hint("for example `flintvm exec NAME -- uname -a`"));
    }
    for (k, v) in &row.info.env {
        req.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if req.cwd.is_none() {
        req.cwd = row.info.workdir.clone();
    }
    if req.user.is_none() {
        req.user = row.info.user.clone();
    }

    if req.detach {
        if req.tty {
            return Err(DaemonError::bad_request(
                "--detach cannot be combined with --tty",
            ));
        }
        if req.image_exec {
            return Err(
                DaemonError::bad_request("detached exec needs an explicit command")
                    .with_hint("for example `flintvm exec -d NAME -- sleep 3600`"),
            );
        }
        let spec = d.spec_for(&row)?;
        let argv = req.argv.clone();
        let env = req.env.clone();
        let cwd = req.cwd.clone();
        let user = req.user.clone();
        let image = row.info.image.clone();
        let pid = tokio::task::spawn_blocking(move || -> std::io::Result<u32> {
            let mut raw = crate::shell::RawAgent::connect(&spec.vsock_uds)?;
            raw.spawn_detached(Request::Spawn {
                argv,
                env,
                cwd,
                user,
            })
        })
        .await
        .map_err(|e| DaemonError::internal(format!("detached exec task: {e}")))?
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("UNSUPPORTED") || msg.contains("invalid request") {
                DaemonError::unavailable(
                    format!("the guest agent in image {image} does not support detached exec"),
                    format!(
                        "image built by an older flintvm; rebuild it: `flintvm pull {image} --refresh` (or re-import an updated disk)"
                    ),
                )
            } else {
                DaemonError::internal(format!("detached exec failed: {msg}"))
            }
        })?;
        return Ok(Json(DetachedExec { pid }).into_response());
    }

    // stdin is either small base64 in the request or the raw HTTP body.
    let stdin_bytes = req.stdin.clone().and_then(|s| b64_decode(&s).ok());
    let (stdin_rx, stdin_body_task) = match stdin_stream {
        Some(body) => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(8);
            let task = tokio::spawn(async move {
                let mut stream = body.into_data_stream();
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(b) if !b.is_empty() => {
                            if tx.send(b).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            });
            (Some(rx), Some(task))
        }
        None => (None, None),
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
    let d2 = Arc::clone(&d);
    let row2 = row.clone();
    let activity_vm = row.info.id.clone();
    d.vm_activity_begin(&activity_vm);
    let activity_daemon = Arc::clone(&d);
    // `flintvm run` asks the daemon to clean up so the CLI can return the exit
    // code without waiting for VMM shutdown and disk removal.
    let cleanup = req.cleanup;
    let cleanup_daemon = Arc::clone(&d);
    let cleanup_name = row.info.name.clone();
    tokio::task::spawn_blocking(move || {
        let send = |ev: ExecEvent| {
            let line = encode_exec_event(&ev);
            let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
        };
        let result = (|| -> std::io::Result<Option<ExecEvent>> {
            let spec = d2
                .spec_for(&row2)
                .map_err(|e| std::io::Error::other(e.body.error))?;
            let mut raw = crate::shell::RawAgent::connect(&spec.vsock_uds)?;
            let opts = ExecOptions {
                env: req.env.clone(),
                cwd: req.cwd.clone(),
                tty: false,
                rows: None,
                cols: None,
                user: req.user.clone(),
            };
            if req.image_exec {
                raw.start_image(req.argv.clone(), opts)?;
            } else {
                raw.start_exec(req.argv.clone(), opts)?;
            }
            let (mut wr, mut rd) = raw.into_parts();
            // stdin is written from a helper thread so a command that exits
            // before reading it cannot turn the close frame into an error.
            let stdin_rx = stdin_rx;
            let stdin_bytes = stdin_bytes.clone();
            let stdin_body_task = stdin_body_task;
            let writer = std::thread::Builder::new()
                .name("exec-stdin".into())
                .spawn(move || {
                    use flint_proto::write_message;
                    if let Some(mut rx) = stdin_rx {
                        while let Some(chunk) = rx.blocking_recv() {
                            if write_message(&mut wr, &Request::stdin(&chunk)).is_err() {
                                return;
                            }
                        }
                    } else if let Some(bytes) = stdin_bytes {
                        for chunk in bytes.chunks(32 * 1024) {
                            if write_message(&mut wr, &Request::stdin(chunk)).is_err() {
                                return;
                            }
                        }
                    }
                    let _ = write_message(&mut wr, &Request::StdinClose);
                })
                .ok();
            loop {
                match flint_proto::read_message::<_, AgentEvent>(&mut rd) {
                    Ok(Some(AgentEvent::Stdout { data })) => {
                        if let Ok(bytes) = b64_decode(&data) {
                            send(ExecEvent::Stdout(bytes));
                        }
                    }
                    Ok(Some(AgentEvent::Stderr { data })) => {
                        if let Ok(bytes) = b64_decode(&data) {
                            send(ExecEvent::Stderr(bytes));
                        }
                    }
                    Ok(Some(AgentEvent::Exit { code, signal })) => {
                        send(ExecEvent::Exit { code, signal });
                        return Ok(Some(ExecEvent::Exit { code, signal }));
                    }
                    Ok(Some(AgentEvent::Error { message, code })) => {
                        send(ExecEvent::Error(format!("{message} ({code})")));
                        break;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        send(ExecEvent::Error(e.to_string()));
                        break;
                    }
                }
            }
            // Do not let an open client stdin body pin the exec response after
            // the main process has exited: abort the body pump (dropping its
            // sender wakes the writer thread) and then join it briefly.
            if let Some(t) = stdin_body_task {
                t.abort();
            }
            if let Some(w) = writer {
                let _ = w.join();
            }
            Ok(None)
        })();
        let exited_cleanly = match result {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) => {
                send(ExecEvent::Error(e.to_string()));
                false
            }
        };
        if cleanup && exited_cleanly {
            tokio::spawn(async move {
                if let Err(e) = cleanup_daemon.remove_vm(&cleanup_name, true).await {
                    tracing::warn!(vm = %cleanup_name, "background cleanup failed: {e}");
                }
            });
        }
        activity_daemon.vm_activity_end(&activity_vm);
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap())
}

// ---------------------------------------------------------------------------
// shell: HTTP upgrade to framed client→server + raw server→client
// ---------------------------------------------------------------------------

async fn shell_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    req: axum::extract::Request,
) -> DResult<Response> {
    d.ensure_awake_for_use(&key).await?;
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
                .with_hint("use `flintvm shell NAME`")
        })?;
    let raw = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .map_err(|e| DaemonError::bad_request(format!("bad shell request body: {e}")))?;
    let mut exec_req: ExecRequest = if raw.is_empty() {
        ExecRequest::default()
    } else {
        serde_json::from_slice(&raw)
            .map_err(|e| DaemonError::bad_request(format!("bad shell request: {e}")))?
    };
    for (k, v) in &row.info.env {
        exec_req.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if exec_req.argv.is_empty() && !exec_req.image_exec {
        exec_req.argv = vec!["/bin/sh".into()];
    }
    if exec_req.cwd.is_none() {
        exec_req.cwd = row.info.workdir.clone();
    }
    if exec_req.user.is_none() {
        exec_req.user = row.info.user.clone();
    }
    exec_req.tty = true;

    let d2 = Arc::clone(&d);
    let name = row.info.name.clone();
    let cleanup = exec_req.cleanup;
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let io = hyper_util::rt::TokioIo::new(upgraded);
                let vm_id = row.info.id.clone();
                d.vm_activity_begin(&vm_id);
                let ended = run_shell(d2, row, exec_req, io).await;
                d.vm_activity_end(&vm_id);
                if let Err(e) = ended {
                    tracing::debug!(vm = %name, "shell ended: {e}");
                } else if cleanup && let Err(e) = d.remove_vm(&name, true).await {
                    tracing::warn!(vm = %name, "background cleanup failed: {e}");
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

async fn run_shell<S>(d: Arc<Daemon>, row: VmRow, req: ExecRequest, io: S) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let spec = d
        .spec_for(&row)
        .map_err(|e| std::io::Error::other(e.body.error))?;
    let uds = spec.vsock_uds.clone();
    let opts = ExecOptions {
        env: req.env.clone(),
        cwd: req.cwd.clone(),
        tty: true,
        rows: req.rows,
        cols: req.cols,
        user: req.user.clone(),
    };
    let argv = req.argv.clone();
    let image_exec = req.image_exec;
    let agent = tokio::task::spawn_blocking(move || {
        let mut raw = crate::shell::RawAgent::connect(&uds)?;
        if image_exec {
            raw.start_image(argv, opts)?;
        } else {
            raw.start_exec(argv, opts)?;
        }
        Ok::<_, std::io::Error>(raw)
    })
    .await
    .map_err(|e| std::io::Error::other(e.to_string()))??;

    let (mut wr, mut rd) = agent.into_parts();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<crate::shell::ShellCmd>();
    let writer = std::thread::Builder::new()
        .name("shell-in".into())
        .spawn(move || {
            use flint_proto::write_message;
            for cmd in cmd_rx {
                let res = match cmd {
                    crate::shell::ShellCmd::Stdin(bytes) => {
                        write_message(&mut wr, &Request::stdin(&bytes))
                    }
                    crate::shell::ShellCmd::Resize(rows, cols) => {
                        write_message(&mut wr, &Request::Resize { rows, cols })
                    }
                    crate::shell::ShellCmd::Close => {
                        let _ = write_message(&mut wr, &Request::StdinClose);
                        break;
                    }
                };
                if res.is_err() {
                    break;
                }
            }
        })?;

    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Option<Bytes>>();
    let reader = std::thread::Builder::new()
        .name("shell-out".into())
        .spawn(move || {
            use flint_proto::read_message;
            loop {
                match read_message::<_, AgentEvent>(&mut rd) {
                    Ok(Some(AgentEvent::Stdout { data }))
                    | Ok(Some(AgentEvent::Stderr { data })) => {
                        if let Ok(bytes) = b64_decode(&data)
                            && out_tx.send(Some(Bytes::from(bytes))).is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(AgentEvent::Error { message, code })) => {
                        let _ = out_tx.send(Some(Bytes::from(format!(
                            "\r\n[flintvm] {message} ({code})\r\n"
                        ))));
                        break;
                    }
                    Ok(Some(AgentEvent::Exit { .. })) | Ok(None) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            let _ = out_tx.send(None);
        })?;

    let (mut client_r, mut client_w) = tokio::io::split(io);
    let input = async {
        loop {
            let mut head = [0u8; 5];
            if client_r.read_exact(&mut head).await.is_err() {
                break;
            }
            let tag = head[0];
            let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > 1024 * 1024 {
                break;
            }
            let mut payload = vec![0u8; len];
            if client_r.read_exact(&mut payload).await.is_err() {
                break;
            }
            match crate::shell::parse_shell_frame(tag, &payload) {
                Some(cmd) => {
                    if cmd_tx.send(cmd).is_err() {
                        break;
                    }
                }
                None => break,
            }
        }
        let _ = cmd_tx.send(crate::shell::ShellCmd::Close);
    };

    let output = async {
        while let Some(msg) = out_rx.recv().await {
            match msg {
                Some(bytes) => {
                    if client_w.write_all(&bytes).await.is_err() {
                        break;
                    }
                    let _ = client_w.flush().await;
                }
                None => break,
            }
        }
        let _ = client_w.shutdown().await;
    };

    tokio::select! {
        _ = input => {}
        _ = output => {}
    }
    drop(cmd_tx);
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || {
            let _ = writer.join();
            let _ = reader.join();
        }),
    )
    .await;
    Ok(())
}

// ---------------------------------------------------------------------------
// logs
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub(crate) follow: Option<String>,
    #[serde(default)]
    pub(crate) tail: Option<usize>,
    /// "console" (default) or "vmm" for VMM diagnostics/events.
    #[serde(default)]
    pub(crate) source: Option<String>,
}

async fn net_policy_get(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
) -> DResult<Json<serde_json::Value>> {
    Ok(Json(d.net_policy(&key).await?))
}

async fn net_policy_set(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> DResult<Json<serde_json::Value>> {
    Ok(Json(d.set_net_policy(&key, body).await?))
}

async fn net_log_get(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<serde_json::Value>> {
    let get = |name: &str| q.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let since = get("since").and_then(|s| s.parse::<u64>().ok());
    let limit = get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100);
    Ok(Json(d.net_log(&key, since, limit).await?))
}

pub(crate) async fn logs_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<LogQuery>,
) -> DResult<Response> {
    let follow = matches!(q.follow.as_deref(), Some("1" | "true" | "yes"));
    if follow {
        // Following the console is an attached view: wake a paused VM and
        // keep it awake while the stream is open.
        d.ensure_awake_for_use(&key).await?;
    }
    let row = d.resolve_vm(&key)?;
    let path = if q.source.as_deref() == Some("vmm") {
        std::path::PathBuf::from(&row.info.vmm_log)
    } else {
        std::path::PathBuf::from(&row.info.console_log)
    };
    if !path.exists() {
        crate::fsutil::create_private(&path)?;
    }
    // Checked once here: following keeps reading this file, whatever takes its name later.
    let mut log = crate::fsutil::read_private(&path)?;
    let mut history = match q.tail {
        Some(n) => crate::fsutil::tail_lines(&path, n)?,
        None => {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut log, &mut data)?;
            String::from_utf8_lossy(&data).into_owned()
        }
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
    use tokio::io::{AsyncSeekExt, SeekFrom};
    let mut file = tokio::fs::File::from_std(log);
    file.seek(SeekFrom::End(0)).await?;
    let d2 = Arc::clone(&d);
    let vm_id = row.info.id.clone();
    let activity = d.activity_guard(&vm_id);
    let shutdown = d.shutdown_rx();
    let prefix =
        futures_util::stream::once(async move { Ok::<_, Infallible>(Bytes::from(history)) });
    let body_stream = futures_util::stream::unfold(
        (file, d2, vm_id, activity),
        move |(mut file, d, vm_id, activity)| {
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
                            return Some((
                                Ok::<_, Infallible>(Bytes::from(buf)),
                                (file, d, vm_id, activity),
                            ));
                        }
                        Err(_) => return None,
                    }
                }
            }
        },
    );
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
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) mode: Option<String>,
}

pub(crate) async fn download_file(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<FileQuery>,
) -> DResult<Response> {
    d.ensure_awake_for_use(&key).await?;
    let row = d.resolve_vm(&key)?;
    d.require_running(&row)?;
    if !row.info.agent {
        return Err(no_agent_error(&row.info));
    }
    let _act = d.activity_guard(&row.info.id);
    let d2 = Arc::clone(&d);
    let row2 = row.clone();
    let path = q.path.clone();
    let data = tokio::task::spawn_blocking(move || {
        let mut client = d2
            .connect_agent(&row2)
            .map_err(|e| std::io::Error::other(e.body.error))?;
        client.read_file(&path).map(|(_, data)| data)
    })
    .await
    .map_err(|e| DaemonError::internal(format!("file task: {e}")))?
    .map_err(|e| {
        DaemonError::new(
            StatusCode::BAD_REQUEST,
            format!("cannot read {}: {e}", q.path),
            "file_error",
        )
    })?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(data))
        .unwrap())
}

/// Streams the request body straight into the agent's `write_file` op in
/// chunks, so uploads are not capped by an in-memory body extractor.
struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    cur: Option<Bytes>,
    pos: usize,
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(cur) = &self.cur {
                if self.pos < cur.len() {
                    let n = (cur.len() - self.pos).min(buf.len());
                    buf[..n].copy_from_slice(&cur[self.pos..self.pos + n]);
                    self.pos += n;
                    if self.pos == cur.len() {
                        self.cur = None;
                        self.pos = 0;
                    }
                    return Ok(n);
                }
                self.cur = None;
                self.pos = 0;
            }
            match self.rx.blocking_recv() {
                Some(b) if !b.is_empty() => {
                    self.cur = Some(b);
                    self.pos = 0;
                }
                Some(_) => continue,
                None => return Ok(0),
            }
        }
    }
}

pub(crate) async fn upload_file(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<FileQuery>,
    request: axum::extract::Request,
) -> DResult<StatusCode> {
    d.ensure_awake_for_use(&key).await?;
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
    let (_, body) = request.into_parts();
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    tokio::spawn(async move {
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) if !b.is_empty() => {
                    if tx.send(b).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });
    let _act = d.activity_guard(&row.info.id);
    let d2 = Arc::clone(&d);
    let row2 = row.clone();
    let path = q.path.clone();
    tokio::task::spawn_blocking(move || {
        let mut client = d2
            .connect_agent(&row2)
            .map_err(|e| std::io::Error::other(e.body.error))?;
        let mut reader = ChannelReader {
            rx,
            cur: None,
            pos: 0,
        };
        client.write_file_from(&path, Some(mode), true, &mut reader)
    })
    .await
    .map_err(|e| DaemonError::internal(format!("file task: {e}")))?
    .map_err(|e| {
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
    ApiJson(req): ApiJson<CreateSnapshotRequest>,
) -> DResult<Response> {
    reserved_label(&req.labels)?;
    let snap = d
        .snapshot_vm_with_fork_options(
            &key,
            req.name,
            req.labels,
            req.allow_secrets_in_snapshot,
            req.on_fork,
            req.env,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(snap)).into_response())
}

async fn list_snapshots(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<SnapshotList>> {
    let vm = q.iter().find(|(k, _)| k == "vm").map(|(_, v)| v.as_str());
    let labels = label_filters(&q);
    let mut snapshots = d.store.list_snapshots(vm)?;
    if !labels.is_empty() {
        snapshots.retain(|s| labels.iter().all(|(k, val)| s.labels.get(k) == Some(val)));
    }
    Ok(Json(SnapshotList { snapshots }))
}

async fn get_snapshot(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
) -> DResult<Json<SnapshotInfo>> {
    Ok(Json(d.resolve_snapshot(&key)?))
}

async fn delete_snapshot(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> DResult<StatusCode> {
    let force = matches!(q.force.as_deref(), Some("1" | "true" | "yes"));
    d.delete_snapshot(&key, force).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn prune_snapshots(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<PruneSnapshotsRequest>,
) -> DResult<Json<PruneSnapshotsResponse>> {
    let pruned = d.prune_snapshots(req.dry_run).await?;
    Ok(Json(PruneSnapshotsResponse { pruned }))
}

async fn fork_vm(
    State(d): State<Arc<Daemon>>,
    Path(key): Path<String>,
    ApiJson(req): ApiJson<ForkRequest>,
) -> DResult<Json<ForkResponse>> {
    reserved_label(&req.labels)?;
    reserved_name(req.name.as_deref())?;
    reserved_name(req.name_prefix.as_deref())?;
    Ok(Json(d.fork_snapshot(&key, req).await?))
}

// ---------------------------------------------------------------------------
// workspaces
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct WorkspaceListQuery {
    /// `1`/`true` includes allocated disk bytes per workspace.
    #[serde(default)]
    size: Option<String>,
}

async fn list_workspaces(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<WorkspaceListQuery>,
) -> DResult<Json<WorkspaceList>> {
    let size = matches!(q.size.as_deref(), Some("1" | "true" | "yes"));
    Ok(Json(WorkspaceList {
        workspaces: d.list_workspaces(size)?,
    }))
}

async fn gc_workspaces(State(d): State<Arc<Daemon>>) -> DResult<Json<WorkspaceGcResponse>> {
    Ok(Json(d.gc_workspaces().await?))
}

async fn get_workspace_secrets(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<Json<WorkspaceSecretsResponse>> {
    Ok(Json(d.workspace_secret_names(&name)?))
}

async fn update_workspace_secrets(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
    ApiJson(req): ApiJson<WorkspaceSecretsUpdate>,
) -> DResult<Json<WorkspaceSecretsResponse>> {
    Ok(Json(d.workspace_update_secrets(&name, req).await?))
}

async fn create_workspace(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<WorkspaceCreateRequest>,
) -> DResult<Json<WorkspaceInfo>> {
    reserved_name(Some(&req.name))?;
    Ok(Json(d.create_workspace(req).await?))
}

async fn get_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<Json<WorkspaceInfo>> {
    Ok(Json(d.inspect_workspace(&name)?))
}

async fn delete_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> DResult<StatusCode> {
    let force = matches!(q.force.as_deref(), Some("1" | "true" | "yes"));
    d.remove_workspace(&name, force).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<Json<WorkspaceInfo>> {
    Ok(Json(d.start_workspace(&name).await?))
}

async fn stop_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
    ApiJson(req): ApiJson<WorkspaceStopRequest>,
) -> DResult<Json<WorkspaceInfo>> {
    Ok(Json(
        d.stop_workspace_with_options(&name, req.cold, req.allow_secrets_in_snapshot)
            .await?,
    ))
}

async fn fork_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
    ApiJson(req): ApiJson<WorkspaceForkRequest>,
) -> DResult<Json<ForkResponse>> {
    reserved_name(req.name.as_deref())?;
    reserved_name(req.name_prefix.as_deref())?;
    Ok(Json(d.fork_workspace(&name, req).await?))
}

async fn diff_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
) -> DResult<Json<WorkspaceDiffResponse>> {
    Ok(Json(d.workspace_diff(&name).await?))
}

async fn pull_workspace(
    State(d): State<Arc<Daemon>>,
    Path(name): Path<String>,
    ApiJson(req): ApiJson<WorkspacePullRequest>,
) -> DResult<Json<WorkspacePullResponse>> {
    Ok(Json(d.workspace_pull(&name, req).await?))
}

// ---------------------------------------------------------------------------
// images
// ---------------------------------------------------------------------------

async fn list_images(State(d): State<Arc<Daemon>>) -> DResult<Json<ImageList>> {
    Ok(Json(ImageList {
        images: d.images.list().await?,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct PullQuery {
    #[serde(default)]
    stream: Option<String>,
}

async fn pull_image(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<PullQuery>,
    ApiJson(req): ApiJson<PullImageRequest>,
) -> DResult<Response> {
    let stream = matches!(q.stream.as_deref(), Some("1" | "true" | "yes"));
    if req.reference == "agent" {
        if !stream {
            let image = Arc::clone(&d).ensure_builtin_agent(None).await?;
            return Ok(Json(PullImageResponse {
                image,
                pulled: false,
            })
            .into_response());
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
        let progress_tx = tx.clone();
        let progress: BuildProgressFn = Arc::new(move |p: BuildProgress| {
            let ip = ImageProgress {
                phase: "build".into(),
                layer_index: p.step,
                layer_count: p.step_count,
                layer_done: 0,
                layer_total: 0,
                overall_done: p.step as u64,
                overall_total: p.step_count as u64,
                message: p.message.or(p.data),
            };
            if let Ok(line) = serde_json::to_string(&ip) {
                let _ = progress_tx.send(Ok(Bytes::from(format!("{line}\n"))));
            }
        });
        let d2 = Arc::clone(&d);
        tokio::spawn(async move {
            match d2.ensure_builtin_agent(Some(progress)).await {
                Ok(image) => {
                    let line = serde_json::json!({"image": image, "pulled": false}).to_string();
                    let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
                }
                Err(e) => {
                    let line =
                        serde_json::json!({"error": e.body.error, "hint": e.body.hint}).to_string();
                    let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
                }
            }
        });
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        return Ok(Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from_stream(stream))
            .unwrap());
    }
    if !stream {
        let resp = d.images.pull(&req.reference, None).await?;
        return Ok(Json(resp).into_response());
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
    let progress_tx = tx.clone();
    let progress: ProgressFn = Arc::new(move |p: ImageProgress| {
        if let Ok(line) = serde_json::to_string(&p) {
            let _ = progress_tx.send(Ok(Bytes::from(format!("{line}\n"))));
        }
    });
    let reference = req.reference.clone();
    let d2 = Arc::clone(&d);
    tokio::spawn(async move {
        match d2.images.pull(&reference, Some(progress)).await {
            Ok(resp) => {
                let line =
                    serde_json::json!({"image": resp.image, "pulled": resp.pulled}).to_string();
                let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
            }
            Err(e) => {
                let line =
                    serde_json::json!({"error": e.body.error, "hint": e.body.hint}).to_string();
                let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap())
}

async fn build_image(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<PullQuery>,
    ApiJson(req): ApiJson<BuildImageRequest>,
) -> DResult<Response> {
    let stream = matches!(q.stream.as_deref(), Some("1" | "true" | "yes"));
    if !stream {
        let resp = Arc::clone(&d).build_image(req, None).await?;
        return Ok(Json(resp).into_response());
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
    let progress_tx = tx.clone();
    let progress: BuildProgressFn = Arc::new(move |p: BuildProgress| {
        if let Ok(line) = serde_json::to_string(&p) {
            let _ = progress_tx.send(Ok(Bytes::from(format!("{line}\n"))));
        }
    });
    let d2 = Arc::clone(&d);
    tokio::spawn(async move {
        match d2.build_image(req, Some(progress)).await {
            Ok(resp) => {
                if let Ok(line) = serde_json::to_string(&resp) {
                    let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
                }
            }
            Err(e) => {
                let line =
                    serde_json::json!({"error": e.body.error, "hint": e.body.hint}).to_string();
                let _ = tx.send(Ok(Bytes::from(format!("{line}\n"))));
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap())
}

async fn import_image(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<ImportImageRequest>,
) -> DResult<Response> {
    reserved_label(&req.labels)?;
    reserved_name(Some(&req.name))?;
    let path = std::path::PathBuf::from(&req.path);
    let info = d
        .images
        .import_with_config(&req.name, &path, req.labels, req.config)
        .await?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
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

async fn events(
    State(d): State<Arc<Daemon>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = d.subscribe();
    let shutdown = d.shutdown_rx();
    let stream =
        futures_util::stream::unfold((rx, shutdown), move |(mut rx, mut shutdown)| async move {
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
        });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

// ---------------------------------------------------------------------------
// plugins (main socket only; see scoped.rs for the restricted listener)
// ---------------------------------------------------------------------------

no_nested_request_fields!(
    PluginSessionRequest,
    PluginImageRequest,
    PluginAdoptRequest,
    flint_api::VmImportRequest
);

async fn plugin_session(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<PluginSessionRequest>,
) -> DResult<Response> {
    let socket = crate::scoped::socket_path(&d.cfg.socket);
    let s = d.plugins.mint(req, &socket)?;
    Ok((StatusCode::CREATED, Json(s)).into_response())
}

async fn import_vms(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<flint_api::VmImportRequest>,
) -> DResult<Json<flint_api::VmImportResponse>> {
    Ok(Json(crate::import::import(&d, req).await?))
}

#[derive(Deserialize)]
struct SessionsQuery {
    installation: Option<String>,
}

async fn plugin_sessions(
    State(d): State<Arc<Daemon>>,
    Query(q): Query<SessionsQuery>,
) -> Json<flint_api::PluginSessionList> {
    Json(flint_api::PluginSessionList {
        sessions: d.plugins.list(q.installation.as_deref()),
    })
}

async fn plugin_revoke(
    State(d): State<Arc<Daemon>>,
    Path(installation): Path<String>,
) -> Json<serde_json::Value> {
    let n = d.plugins.revoke(&installation);
    Json(serde_json::json!({ "revoked": n }))
}

async fn plugin_image(
    State(d): State<Arc<Daemon>>,
    ApiJson(req): ApiJson<PluginImageRequest>,
) -> DResult<Response> {
    let info = crate::scoped::register_image(&d, req).await?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

async fn plugin_adopt(
    State(d): State<Arc<Daemon>>,
    Path(installation): Path<String>,
    ApiJson(req): ApiJson<PluginAdoptRequest>,
) -> DResult<Json<PluginAdoptResponse>> {
    Ok(Json(crate::scoped::adopt(&d, &installation, req)?))
}

async fn shutdown(State(d): State<Arc<Daemon>>) -> Json<serde_json::Value> {
    let d2 = Arc::clone(&d);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        d2.request_shutdown();
    });
    Json(serde_json::json!({"ok": true}))
}
