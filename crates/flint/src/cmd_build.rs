//! `flint build`: execute a Flintfile in a throwaway VM and register the disk.

use std::io::Write;

use flint_api::{BuildImageRequest, BuildImageResponse, BuildProgress, ImageInfo};

use crate::Ctx;
use crate::error::CliError;

pub fn build(ctx: &Ctx, args: crate::BuildArgs) -> Result<i32, CliError> {
    let file = args.file.canonicalize().map_err(|e| {
        CliError::new(format!("cannot read {}: {e}", args.file.display()))
            .hint("pass the Flintfile with -f PATH")
    })?;
    let recipe = std::fs::read_to_string(&file).map_err(|e| {
        CliError::new(format!("cannot read {}: {e}", file.display()))
            .hint("Flintfile instructions: FROM, RUN, COPY, ENV, WORKDIR, USER, CMD, ENTRYPOINT")
    })?;
    let context = file
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| ".".into());
    let mem_mib = args
        .mem
        .as_deref()
        .map(flint_api::parse_size_mib)
        .transpose()
        .map_err(|e| CliError::new(e).hint("examples: 1g, 2048m"))?;
    let disk_size_bytes = args
        .disk
        .as_deref()
        .map(parse_size_bytes)
        .transpose()
        .map_err(|e| CliError::new(e).hint("examples: 8G, 12G, 512M"))?;
    let req = BuildImageRequest {
        tag: args.tag.clone(),
        recipe,
        context_dir: Some(context),
        labels: crate::parse_kv(&args.labels)?,
        no_cache: args.no_cache,
        cpus: args.cpus,
        mem_mib,
        disk_size_bytes,
    };
    let resp = submit(ctx, &req)?;
    if ctx.json {
        return ctx.by_json(&resp);
    }
    if !ctx.quiet {
        let what = if resp.cached { "cached" } else { "built" };
        ctx.ui.say(&format!(
            "{} {}  {} · {} · {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&resp.image.reference),
            ctx.ui.dim(what),
            crate::cmd_exec::human_bytes(resp.image.size_bytes),
            ctx.ui.cyan(&format!("{} ms", resp.build_ms))
        ));
        ctx.ui.status(
            &ctx.ui
                .dim(&format!("run it with `flint run {}`", resp.image.reference)),
        );
    }
    Ok(0)
}

/// The bundled agent Flintfile: prefer the copy next to the binary
/// (`<exe>/../share/flint/Flintfile`), fall back to the embedded one.
fn bundled_agent_recipe() -> String {
    flint_api::find_asset("Flintfile")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| include_str!("../../../images/agent/Flintfile").to_string())
}

/// Build the bundled `agent` image if it is not already registered.
pub fn build_agent(ctx: &Ctx) -> Result<ImageInfo, CliError> {
    if let Ok(images) = ctx.client.list_images()
        && let Some(image) = images.into_iter().find(|i| i.reference == "agent")
    {
        return Ok(image);
    }
    let req = BuildImageRequest {
        tag: "agent".into(),
        recipe: bundled_agent_recipe(),
        context_dir: None,
        labels: std::collections::BTreeMap::from([("flint.builtin".into(), "agent".into())]),
        no_cache: false,
        cpus: None,
        mem_mib: None,
        disk_size_bytes: None,
    };
    let resp = submit(ctx, &req)?;
    Ok(resp.image)
}

fn submit(ctx: &Ctx, req: &BuildImageRequest) -> Result<BuildImageResponse, CliError> {
    let mut last_step = (0usize, String::new());
    let resp = ctx
        .client
        .build_image_stream(req, |p: BuildProgress| {
            if ctx.json || ctx.quiet {
                return;
            }
            match (p.stream.as_deref(), p.phase.as_str()) {
                (Some("stdout"), _) => {
                    if let Some(data) = &p.data {
                        print!("{data}");
                        let _ = std::io::stdout().flush();
                    }
                }
                (Some("stderr"), _) => {
                    if let Some(data) = &p.data {
                        eprint!("{data}");
                        let _ = std::io::stderr().flush();
                    }
                }
                (_, "step") => {
                    if let Some(message) = &p.message
                        && (p.step, message.clone()) != last_step
                    {
                        last_step = (p.step, message.clone());
                        eprintln!(
                            "{} {}",
                            ctx.ui.cyan(&format!("[{}/{}]", p.step, p.step_count)),
                            message
                        );
                    }
                }
                (_, "resolve" | "pull" | "import") => {
                    if let Some(message) = &p.message {
                        eprintln!("{} {}", ctx.ui.dim(&p.phase), message);
                    }
                }
                _ => {}
            }
        })
        .map_err(CliError::from_client)?;
    Ok(resp)
}

fn parse_size_bytes(value: &str) -> Result<u64, String> {
    let text = value.trim().to_ascii_lowercase();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let mult: u64 = match suffix {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024u64.pow(4),
        other => return Err(format!("unknown size suffix {other:?}")),
    };
    let number: f64 = number
        .parse()
        .map_err(|_| format!("invalid size {value:?}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err(format!("invalid size {value:?}"));
    }
    Ok((number * mult as f64).round() as u64)
}

/// Used by `flint run agent` to show first-use build progress before creating
/// the VM. The daemon also materialises `agent` lazily for other API clients.
pub fn ensure_agent_for_run(ctx: &Ctx, image: &str) -> Result<(), CliError> {
    if image != "agent" {
        return Ok(());
    }
    if let Ok(images) = ctx.client.list_images()
        && images.iter().any(|i| i.reference == "agent")
    {
        return Ok(());
    }
    if !ctx.quiet {
        ctx.ui
            .status(&ctx.ui.dim("agent image is not built yet; building it now"));
    }
    build_agent(ctx)?;
    Ok(())
}
