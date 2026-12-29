//! `POST /v1/images/build`: execute a Flintfile in a throwaway microVM and
//! register the resulting disk as a flintvm image.
//!
//! The build VM boots from the FROM image with userspace networking, runs the
//! steps through flint-agent, writes the final `/etc/flint` config defaults,
//! stops, and imports the VM disk (not a copy of the base). Each build is a
//! normal VM, so snapshots/fork/restore and the usual networking all apply.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flint_agent_client::AgentClient;
use flint_api::{
    BuildImageRequest, BuildImageResponse, BuildProgress, CreateVmRequest, ImageConfigInfo,
    ImageInfo, b64_decode,
};
use flint_proto::{Event, ExecOptions};
use tar::{Builder, Header};

use crate::error::{DResult, DaemonError};
use crate::images::validate_import_name;
use crate::manager::Daemon;

pub type BuildProgressFn = Arc<dyn Fn(BuildProgress) + Send + Sync>;

const DEFAULT_BUILD_DISK_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const BUILTIN_AGENT: &str = "agent";
const AGENT_FLINTFILE: &str = include_str!("../../../images/agent/Flintfile");

/// The bundled `agent` Flintfile: prefer `<exe>/../share/flintvm/Flintfile`
/// (release tarball layout, `FLINTVM_ASSETS` or `~/.flintvm/assets`), falling back
/// to the copy compiled into the daemon.
fn agent_flintfile() -> String {
    flint_api::find_asset("Flintfile")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| AGENT_FLINTFILE.to_string())
}

impl Daemon {
    /// Build `req.tag` from `req.recipe`. Runs in the daemon so built-in images
    /// can be materialised lazily by any API caller (including the workspace
    /// lane), not only by the CLI.
    pub async fn build_image(
        self: &Arc<Self>,
        req: BuildImageRequest,
        progress: Option<BuildProgressFn>,
    ) -> DResult<BuildImageResponse> {
        let started = Instant::now();
        validate_import_name(&req.tag).map_err(DaemonError::bad_request)?;
        let recipe = flint_image::parse_recipe(&req.recipe)
            .map_err(|e| DaemonError::bad_request(format!("Flintfile: {e}")))?;
        if recipe.from == BUILTIN_AGENT && req.tag == BUILTIN_AGENT {
            return Err(DaemonError::bad_request(
                "the built-in agent Flintfile cannot FROM agent (recursive build)",
            ));
        }

        let recipe_hash = hash_recipe(&recipe, req.context_dir.as_deref())
            .map_err(|e| DaemonError::bad_request(format!("hashing build context: {e}")))?;

        if !req.no_cache
            && let Ok(images) = self.images.list().await
            && let Some(image) = images.iter().find(|i| {
                i.reference == req.tag && i.labels.get("flint.recipe") == Some(&recipe_hash)
            })
        {
            emit(
                &progress,
                "done",
                0,
                0,
                format!("cached {}", image.reference),
                None,
                None,
            );
            return Ok(BuildImageResponse {
                image: image.clone(),
                cached: true,
                build_ms: started.elapsed().as_millis() as u64,
                steps: recipe.steps.len(),
                recipe_hash,
            });
        }

        emit(
            &progress,
            "resolve",
            0,
            0,
            format!("FROM {}", recipe.from),
            None,
            None,
        );
        let base_ref = recipe.from.clone();
        if let Err(e) = self.images.resolve(&base_ref).await {
            if e.status != axum::http::StatusCode::NOT_FOUND {
                return Err(e);
            }
            emit(
                &progress,
                "pull",
                0,
                0,
                format!("pulling {base_ref}"),
                None,
                None,
            );
            let pull_progress = progress.as_ref().map(|cb| {
                let cb = Arc::clone(cb);
                Arc::new(move |p: flint_api::ImageProgress| {
                    cb(BuildProgress {
                        phase: "pull".into(),
                        step: 0,
                        step_count: 0,
                        message: p.message.clone().or(Some(p.phase.clone())),
                        stream: None,
                        data: None,
                    });
                }) as crate::images::ProgressFn
            });
            self.images.pull(&base_ref, pull_progress).await?;
        }

        let disk_bytes = req
            .disk_size_bytes
            .or(recipe.disk_size)
            .unwrap_or(DEFAULT_BUILD_DISK_BYTES);
        self.images.ensure_disk_size(&base_ref, disk_bytes).await?;
        let base = self.images.resolve(&base_ref).await?;

        let mut config = flint_image::ImageConfig {
            entrypoint: (!base.entrypoint.is_empty()).then(|| base.entrypoint.clone()),
            cmd: (!base.cmd.is_empty()).then(|| base.cmd.clone()),
            env: base.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            working_dir: base.workdir.clone(),
            user: base.user.clone(),
            stop_signal: base.stop_signal.clone(),
            exposed_ports: base.exposed_ports.clone(),
            ..flint_image::ImageConfig::default()
        };
        let mut env = base.env.clone();
        let mut workdir = config.working_dir.clone().unwrap_or_else(|| "/".into());
        if !workdir.starts_with('/') {
            workdir = format!("/{workdir}");
        }
        let mut user = config.user.clone();

        let build_name = format!(
            "build-{}-{}-{}",
            req.tag,
            std::process::id(),
            started.elapsed().as_nanos()
        );
        let mut labels = req.labels.clone();
        labels.insert("flint.build".into(), "1".into());
        labels.insert("flint.recipe".into(), recipe_hash.clone());
        labels.insert("flint.base".into(), base_ref.clone());
        emit(
            &progress,
            "resolve",
            0,
            0,
            format!("booting build VM from {base_ref}"),
            None,
            None,
        );
        let vm = self
            .create_vm(CreateVmRequest {
                image: Some(base_ref.clone()),
                name: Some(build_name),
                cpus: req.cpus.or(Some(2)),
                mem_mib: req.mem_mib.or(Some(2048)),
                labels: BTreeMap::from([("flint.build".into(), req.tag.clone())]),
                net: Some(flint_api::DEFAULT_NET.into()),
                start: Some(true),
                no_cmd: true,
                ..CreateVmRequest::default()
            })
            .await?;
        let vm_id = vm.id.clone();
        let row = match self.resolve_vm(&vm_id) {
            Ok(row) => row,
            Err(e) => {
                let _ = self.remove_vm(&vm_id, true).await;
                return Err(e);
            }
        };
        let vsock = self.spec_for(&row).map(|s| s.vsock_uds).map_err(|e| {
            DaemonError::internal(format!("build VM has no vsock socket: {}", e.body.error))
        });
        let vsock = match vsock {
            Ok(v) => v,
            Err(e) => {
                let _ = self.remove_vm(&vm_id, true).await;
                return Err(e);
            }
        };

        let result = self
            .run_build_steps(
                &vsock,
                &recipe,
                req.context_dir.as_deref(),
                &mut config,
                &mut env,
                &mut workdir,
                &mut user,
                progress.clone(),
            )
            .await;

        let result = match result {
            Ok(()) => {
                (|| async {
                    // The disk must contain exactly the config the agent will read.
                    let files = flint_image::config_files(&config);
                    emit(
                        &progress,
                        "step",
                        recipe.steps.len(),
                        recipe.steps.len(),
                        "writing /etc/flint defaults",
                        None,
                        None,
                    );
                    let _ = run_agent(
                        &vsock,
                        vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            "mkdir -p /etc/flint && rm -f /etc/flint/workdir /etc/flint/user"
                                .into(),
                        ],
                        root_opts("/".into(), BTreeMap::new()),
                        None,
                        None,
                        0,
                        0,
                    )
                    .await;
                    for (path, bytes) in files {
                        write_guest_file(&vsock, &format!("/{path}"), &bytes).await?;
                    }
                    run_agent(
                        &vsock,
                        vec!["/bin/sh".into(), "-c".into(), "sync".into()],
                        root_opts("/".into(), BTreeMap::new()),
                        None,
                        None,
                        0,
                        0,
                    )
                    .await?;
                    Ok::<(), DaemonError>(())
                })()
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            let _ = self.stop_vm(&vm_id).await;
            let _ = self.remove_vm(&vm_id, true).await;
            return Err(e);
        }

        let stopped = self.stop_vm(&vm_id).await;
        let stopped = match stopped {
            Ok(v) => v,
            Err(e) => {
                let _ = self.remove_vm(&vm_id, true).await;
                return Err(e);
            }
        };
        emit(
            &progress,
            "import",
            recipe.steps.len(),
            recipe.steps.len(),
            format!("registering {}", req.tag),
            None,
            None,
        );
        let config_info = ImageConfigInfo {
            entrypoint: config.entrypoint.clone().unwrap_or_default(),
            cmd: config.cmd.clone().unwrap_or_default(),
            env: config.env.clone(),
            working_dir: config.working_dir.clone(),
            user: config.user.clone(),
            labels: config.labels.clone(),
            stop_signal: config.stop_signal.clone(),
            exposed_ports: config.exposed_ports.clone(),
        };
        let imported = self
            .images
            .import_with_config(
                &req.tag,
                Path::new(&stopped.rootfs),
                labels,
                Some(config_info),
            )
            .await;
        let _ = self.remove_vm(&vm_id, true).await;
        let image = imported?;
        let build_ms = started.elapsed().as_millis() as u64;
        emit(
            &progress,
            "done",
            recipe.steps.len(),
            recipe.steps.len(),
            format!("built {}", image.reference),
            None,
            None,
        );
        Ok(BuildImageResponse {
            image,
            cached: false,
            build_ms,
            steps: recipe.steps.len(),
            recipe_hash,
        })
    }

    /// Ensure the bundled `agent` image exists, building it from the embedded
    /// Flintfile on first use. Serialised per daemon so concurrent creates do
    /// not build twice.
    pub async fn ensure_builtin_agent(
        self: &Arc<Self>,
        progress: Option<BuildProgressFn>,
    ) -> DResult<ImageInfo> {
        if let Ok(row) = self.images.resolve(BUILTIN_AGENT).await {
            return Ok(row.info);
        }
        let _guard = self.builtin_agent_lock.lock().await;
        if let Ok(row) = self.images.resolve(BUILTIN_AGENT).await {
            return Ok(row.info);
        }
        let resp = self
            .build_image(
                BuildImageRequest {
                    tag: BUILTIN_AGENT.into(),
                    recipe: agent_flintfile(),
                    mem_mib: Some(1024),
                    context_dir: None,
                    labels: BTreeMap::from([("flint.builtin".into(), BUILTIN_AGENT.into())]),
                    ..BuildImageRequest::default()
                },
                progress,
            )
            .await?;
        Ok(resp.image)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_build_steps(
        &self,
        vsock: &Path,
        recipe: &flint_image::Recipe,
        context_dir: Option<&str>,
        config: &mut flint_image::ImageConfig,
        env: &mut BTreeMap<String, String>,
        workdir: &mut String,
        user: &mut Option<String>,
        progress: Option<BuildProgressFn>,
    ) -> DResult<()> {
        let total = recipe.steps.len();
        for (index, step) in recipe.steps.iter().enumerate() {
            let n = index + 1;
            let desc = match step {
                flint_image::Step::Run(cmd) => format!("RUN {}", first_line(cmd)),
                flint_image::Step::Copy { src, dst } => format!("COPY {src} {dst}"),
                flint_image::Step::Env { key, value } => format!("ENV {key}={value}"),
                flint_image::Step::Workdir(dir) => format!("WORKDIR {dir}"),
                flint_image::Step::User(u) => format!("USER {u}"),
                flint_image::Step::Cmd(_) => "CMD".into(),
                flint_image::Step::Entrypoint(_) => "ENTRYPOINT".into(),
            };
            emit(&progress, "step", n, total, desc.clone(), None, None);
            match step {
                flint_image::Step::Run(command) => {
                    let argv = vec!["/bin/sh".into(), "-c".into(), format!("set -e\n{command}")];
                    let opts = ExecOptions {
                        env: env.clone(),
                        cwd: Some(workdir.clone()),
                        tty: false,
                        rows: None,
                        cols: None,
                        user: user.clone(),
                    };
                    run_agent(
                        vsock,
                        argv,
                        opts,
                        None,
                        Some((progress.clone(), n, total)),
                        n,
                        total,
                    )
                    .await
                    .map_err(|e| {
                        DaemonError::bad_request(format!(
                            "build step {n}/{total} ({desc}) failed: {e}"
                        ))
                    })?;
                }
                flint_image::Step::Copy { src, dst } => {
                    let (tar_bytes, target) = copy_tar(src, dst, context_dir, workdir)
                        .map_err(|e| DaemonError::bad_request(format!("COPY {src} {dst}: {e}")))?;
                    let target_parent = parent_of(&target);
                    let opts = root_opts("/".into(), BTreeMap::new());
                    run_agent(
                        vsock,
                        vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            format!("mkdir -p {} && tar -xf - -C /", shell_quote(&target_parent)),
                        ],
                        opts,
                        Some(tar_bytes),
                        None,
                        n,
                        total,
                    )
                    .await
                    .map_err(|e| {
                        DaemonError::bad_request(format!("COPY {src} {dst} failed: {e}"))
                    })?;
                }
                flint_image::Step::Env { key, value } => {
                    env.insert(key.clone(), value.clone());
                    set_env(config, key, value);
                }
                flint_image::Step::Workdir(dir) => {
                    *workdir = join_path(workdir, dir);
                    config.working_dir = Some(workdir.clone());
                    let _ = run_agent(
                        vsock,
                        vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            format!("mkdir -p {}", shell_quote(workdir)),
                        ],
                        root_opts("/".into(), BTreeMap::new()),
                        None,
                        None,
                        n,
                        total,
                    )
                    .await;
                }
                flint_image::Step::User(u) => {
                    *user = Some(u.clone());
                    config.user = Some(u.clone());
                }
                flint_image::Step::Cmd(argv) => config.cmd = Some(argv.clone()),
                flint_image::Step::Entrypoint(argv) => config.entrypoint = Some(argv.clone()),
            }
        }
        Ok(())
    }
}

fn emit(
    progress: &Option<BuildProgressFn>,
    phase: &str,
    step: usize,
    step_count: usize,
    message: impl Into<String>,
    stream: Option<&str>,
    data: Option<String>,
) {
    if let Some(cb) = progress {
        cb(BuildProgress {
            phase: phase.into(),
            step,
            step_count,
            message: Some(message.into()),
            stream: stream.map(str::to_string),
            data,
        });
    }
}

fn root_opts(cwd: String, env: BTreeMap<String, String>) -> ExecOptions {
    ExecOptions {
        env,
        cwd: Some(cwd),
        tty: false,
        rows: None,
        cols: None,
        user: None,
    }
}

type StreamProgress = (Option<BuildProgressFn>, usize, usize);

async fn run_agent(
    vsock: &Path,
    argv: Vec<String>,
    opts: ExecOptions,
    stdin: Option<Vec<u8>>,
    progress: Option<StreamProgress>,
    _step: usize,
    _total: usize,
) -> DResult<String> {
    let vsock = vsock.to_path_buf();
    let (code, stdout, stderr) =
        tokio::task::spawn_blocking(move || -> std::io::Result<(i32, Vec<u8>, Vec<u8>)> {
            let mut client = AgentClient::connect_timeout(&vsock, Duration::from_secs(5))?;
            let mut session = client.start_exec(argv, opts)?;
            if let Some(input) = stdin {
                for chunk in input.chunks(32 * 1024) {
                    session.write_stdin(chunk)?;
                }
                session.close_stdin()?;
            } else {
                // Close the child's stdin so commands that probe it (apt, dpkg,
                // interactive tools) see EOF instead of waiting forever.
                let _ = session.close_stdin();
            }
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut code = -1;
            while let Some(ev) = session.next_event()? {
                match ev {
                    Event::Stdout { data } => {
                        if let Ok(bytes) = b64_decode(&data) {
                            if let Some((Some(cb), step, total)) = &progress {
                                cb(BuildProgress {
                                    phase: "step".into(),
                                    step: *step,
                                    step_count: *total,
                                    message: None,
                                    stream: Some("stdout".into()),
                                    data: Some(String::from_utf8_lossy(&bytes).into_owned()),
                                });
                            }
                            out.extend_from_slice(&bytes);
                        }
                    }
                    Event::Stderr { data } => {
                        if let Ok(bytes) = b64_decode(&data) {
                            if let Some((Some(cb), step, total)) = &progress {
                                cb(BuildProgress {
                                    phase: "step".into(),
                                    step: *step,
                                    step_count: *total,
                                    message: None,
                                    stream: Some("stderr".into()),
                                    data: Some(String::from_utf8_lossy(&bytes).into_owned()),
                                });
                            }
                            err.extend_from_slice(&bytes);
                        }
                    }
                    Event::Exit { code: c, signal } => {
                        code = c.unwrap_or_else(|| 128 + signal.unwrap_or(0));
                        break;
                    }
                    Event::Error { message, .. } => {
                        return Err(std::io::Error::other(message));
                    }
                    _ => {}
                }
            }
            Ok((code, out, err))
        })
        .await
        .map_err(|e| DaemonError::internal(format!("build agent task: {e}")))?
        .map_err(|e| DaemonError::internal(format!("guest agent: {e}")))?;
    if code != 0 {
        let tail: String = String::from_utf8_lossy(&stderr)
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        return Err(
            DaemonError::bad_request(format!("command exited {code}")).with_hint(
                if tail.is_empty() {
                    String::from_utf8_lossy(&stdout)
                        .chars()
                        .rev()
                        .take(600)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect()
                } else {
                    tail
                },
            ),
        );
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

async fn write_guest_file(vsock: &Path, path: &str, bytes: &[u8]) -> DResult<()> {
    let vsock = vsock.to_path_buf();
    let guest_path = path.to_string();
    let display_path = guest_path.clone();
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut client = AgentClient::connect_timeout(&vsock, Duration::from_secs(5))?;
        client.write_file(&guest_path, Some(0o644), true, &bytes)?;
        Ok(())
    })
    .await
    .map_err(|e| DaemonError::internal(format!("build file task: {e}")))?
    .map_err(|e| DaemonError::internal(format!("writing {display_path}: {e}")))
}

fn set_env(config: &mut flint_image::ImageConfig, key: &str, value: &str) {
    let prefix = format!("{key}=");
    if let Some(slot) = config.env.iter_mut().find(|e| e.starts_with(&prefix)) {
        *slot = format!("{prefix}{value}");
    } else {
        config.env.push(format!("{prefix}{value}"));
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.len() > 72 {
        format!("{}…", &line[..72])
    } else {
        line.to_string()
    }
}

fn join_path(workdir: &str, path: &str) -> String {
    if path.starts_with('/') {
        normalize_path(workdir, path)
    } else {
        normalize_path(
            workdir,
            &format!("{}/{}", workdir.trim_end_matches('/'), path),
        )
    }
}

fn normalize_path(_base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

fn parent_of(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some((parent, _)) => {
            if parent.is_empty() {
                "/".into()
            } else {
                parent.into()
            }
        }
        None => "/".into(),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn hash_recipe(recipe: &flint_image::Recipe, context_dir: Option<&str>) -> std::io::Result<String> {
    let mut parts = vec![format!("FROM {}\nDISK {:?}", recipe.from, recipe.disk_size)];
    for step in &recipe.steps {
        match step {
            flint_image::Step::Run(cmd) => parts.push(format!("RUN {cmd}")),
            flint_image::Step::Env { key, value } => parts.push(format!("ENV {key}={value}")),
            flint_image::Step::Workdir(path) => parts.push(format!("WORKDIR {path}")),
            flint_image::Step::User(user) => parts.push(format!("USER {user}")),
            flint_image::Step::Cmd(argv) => parts.push(format!("CMD {argv:?}")),
            flint_image::Step::Entrypoint(argv) => parts.push(format!("ENTRYPOINT {argv:?}")),
            flint_image::Step::Copy { src, dst } => {
                let canonical = copy_source(src, context_dir)?;
                parts.push(format!(
                    "COPY {src} {dst} {} {:?}",
                    canonical.display(),
                    hash_tree(&canonical)?
                ));
            }
        }
    }
    Ok(flint_image::registry::sha256_prefixed(
        parts.join("\n").as_bytes(),
    ))
}

fn hash_tree(path: &Path) -> std::io::Result<String> {
    let mut lines = Vec::new();
    fn walk(path: &Path, lines: &mut Vec<String>) -> std::io::Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        let name = path.display().to_string();
        if meta.file_type().is_symlink() {
            lines.push(format!("{name} -> {}", std::fs::read_link(path)?.display()));
        } else if meta.is_dir() {
            lines.push(format!("{name}/"));
            let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<Result<_, _>>()?;
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                walk(&entry.path(), lines)?;
            }
        } else {
            lines.push(format!(
                "{name} {} {}",
                meta.len(),
                flint_image::registry::sha256_file(path).map_err(std::io::Error::other)?
            ));
        }
        Ok(())
    }
    walk(path, &mut lines)?;
    Ok(flint_image::registry::sha256_prefixed(
        lines.join("\n").as_bytes(),
    ))
}

/// The host file or directory a `COPY` reads. A Flintfile may come from someone else's
/// repository, so it can only name what is in the build directory, also through symlinks.
fn copy_source(src: &str, context_dir: Option<&str>) -> std::io::Result<PathBuf> {
    let context = std::fs::canonicalize(context_dir.unwrap_or("."))?;
    let host = std::fs::canonicalize(context.join(src))?;
    if !host.starts_with(&context) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "COPY {src}: outside the build directory {}; copy it there first",
                context.display()
            ),
        ));
    }
    Ok(host)
}

fn copy_tar(
    src: &str,
    dst: &str,
    context_dir: Option<&str>,
    workdir: &str,
) -> std::io::Result<(Vec<u8>, String)> {
    let host = copy_source(src, context_dir)?;
    let meta = std::fs::symlink_metadata(&host)?;
    let guest = if dst.starts_with('/') {
        dst.to_string()
    } else {
        format!("{}/{}", workdir.trim_end_matches('/'), dst)
    };
    let is_dir_dest = dst.ends_with('/');
    let mut builder = Builder::new(Vec::new());
    let target = if meta.is_dir() {
        let target = guest.trim_end_matches('/').to_string();
        if !target.is_empty() && target != "/" {
            append_dir(&mut builder, target.trim_start_matches('/'), &meta)?;
        }
        append_tree(&mut builder, &host, target.trim_start_matches('/'), &meta)?;
        target
    } else {
        let target = if is_dir_dest {
            format!(
                "{}/{}",
                guest.trim_end_matches('/'),
                host.file_name().unwrap_or_default().to_string_lossy()
            )
        } else {
            guest
        };
        append_tree(&mut builder, &host, target.trim_start_matches('/'), &meta)?;
        target
    };
    let bytes = builder.into_inner()?;
    Ok((bytes, target))
}

fn append_dir(
    builder: &mut Builder<Vec<u8>>,
    path: &str,
    meta: &std::fs::Metadata,
) -> std::io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_path(format!("{}/", path.trim_end_matches('/')))?;
    header.set_mode(meta.permissions().mode() & 0o7777);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(0);
    header.set_cksum();
    builder.append(&header, std::io::empty())
}

fn append_tree(
    builder: &mut Builder<Vec<u8>>,
    host: &Path,
    guest_root: &str,
    meta: &std::fs::Metadata,
) -> std::io::Result<()> {
    if meta.file_type().is_symlink() {
        let mut header = Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_path(guest_root)?;
        header.set_mode(0o777);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(0);
        header.set_link_name(std::fs::read_link(host)?)?;
        header.set_cksum();
        return builder.append(&header, std::io::empty());
    }
    if meta.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(host)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child = entry.path();
            let child_meta = std::fs::symlink_metadata(&child)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let guest = if guest_root.is_empty() {
                name
            } else {
                format!("{guest_root}/{name}")
            };
            if child_meta.is_dir() {
                append_dir(builder, &guest, &child_meta)?;
                append_tree(builder, &child, &guest, &child_meta)?;
            } else {
                append_tree(builder, &child, &guest, &child_meta)?;
            }
        }
        return Ok(());
    }
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_path(guest_root)?;
    header.set_mode(meta.permissions().mode() & 0o7777);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(meta.len());
    header.set_cksum();
    let mut file = std::fs::File::open(host)?;
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut data)?;
    builder.append(&header, data.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_normalise_and_join() {
        assert_eq!(join_path("/work", "sub"), "/work/sub");
        assert_eq!(join_path("/work", "/opt/x"), "/opt/x");
        assert_eq!(parent_of("/work/hello.txt"), "/work");
        assert_eq!(parent_of("file"), "/");
    }

    #[test]
    fn env_step_replaces_existing_key() {
        let mut config = flint_image::ImageConfig::default();
        set_env(&mut config, "A", "1");
        set_env(&mut config, "B", "2");
        set_env(&mut config, "A", "3");
        assert_eq!(config.env, vec!["A=3", "B=2"]);
    }

    #[test]
    fn copy_tar_builds_guest_paths() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::fs::write(tmp.path().join("dir/a.txt"), b"a").unwrap();
        let context = tmp.path().to_str().unwrap();

        let (bytes, target) = copy_tar("hello.txt", "/work/hello.txt", Some(context), "/").unwrap();
        assert_eq!(target, "/work/hello.txt");
        let mut names = Vec::new();
        let mut archive = tar::Archive::new(bytes.as_slice());
        for entry in archive.entries().unwrap() {
            names.push(
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        assert_eq!(names, vec!["work/hello.txt"]);

        let (bytes, target) = copy_tar("hello.txt", "/work/", Some(context), "/").unwrap();
        assert_eq!(target, "/work/hello.txt");
        assert!(!bytes.is_empty());

        let (bytes, target) = copy_tar("dir", "/opt/dir", Some(context), "/").unwrap();
        assert_eq!(target, "/opt/dir");
        let mut names = Vec::new();
        let mut archive = tar::Archive::new(bytes.as_slice());
        for entry in archive.entries().unwrap() {
            names.push(
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        assert!(names.iter().any(|n| n == "opt/dir/a.txt"), "{names:?}");
    }

    #[test]
    fn copy_stays_in_the_build_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let context = tmp.path().join("repo");
        std::fs::create_dir(&context).unwrap();
        std::fs::write(tmp.path().join("secret"), b"s").unwrap();
        std::fs::write(context.join("f"), b"f").unwrap();
        std::os::unix::fs::symlink("../secret", context.join("link")).unwrap();
        std::os::unix::fs::symlink("f", context.join("inside")).unwrap();
        let secret = tmp.path().join("secret");
        let dir = context.to_str().unwrap();
        for src in ["../secret", "link", "..", secret.to_str().unwrap()] {
            assert!(copy_tar(src, "/x", Some(dir), "/").is_err(), "{src}");
            let recipe =
                flint_image::parse_recipe(&format!("FROM alpine\nCOPY {src} /x\n")).unwrap();
            assert!(hash_recipe(&recipe, Some(dir)).is_err(), "{src}");
        }
        for src in [
            "f",
            "./f",
            "inside",
            ".",
            context.join("f").to_str().unwrap(),
        ] {
            assert!(copy_tar(src, "/x", Some(dir), "/").is_ok(), "{src}");
        }
    }

    #[test]
    fn recipe_hash_tracks_copy_contents() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"one").unwrap();
        let context = tmp.path().to_str().unwrap();
        let recipe = flint_image::parse_recipe("FROM alpine\nCOPY f.txt /f\n").unwrap();
        let h1 = hash_recipe(&recipe, Some(context)).unwrap();
        let h2 = hash_recipe(&recipe, Some(context)).unwrap();
        assert_eq!(h1, h2);
        std::fs::write(tmp.path().join("f.txt"), b"two").unwrap();
        let h3 = hash_recipe(&recipe, Some(context)).unwrap();
        assert_ne!(h1, h3);
    }
}
