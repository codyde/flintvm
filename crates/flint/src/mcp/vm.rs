//! Standard VMs only. Never pass unfiltered MCP arguments into CreateVmRequest:
//! that API also accepts host paths, shared volumes and snapshot IDs.
use crate::Ctx;
use flint_api::{CreateVmRequest, ExecEvent, ExecRequest, UpdateVmRequest, VmInfo, parse_size_mib};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn tools() -> Vec<Value> {
    let name = json!({"type":"string","minLength":1,"description":"VM name or ID"});
    let strings = json!({"type":"object","additionalProperties":{"type":"string"}});
    let cpus = json!({"type":"integer","minimum":1,"maximum":8});
    let mem =
        json!({"type":"string","description":"Size such as 512M or 2G; use instead of mem_mib"});
    let mib = json!({"type":"integer","minimum":64,"maximum":65536});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name":name,"description":description,"inputSchema":{
                "type":"object","properties":properties,"required":required,"additionalProperties":false
            }
        })
    };
    let mut tools = vec![
        tool(
            "vm_create",
            "Create a standard VM, pulling missing images and starting by default.",
            json!({
                "name":{"type":"string","minLength":1},"image":{"type":"string"},"cpus":cpus,"mem":mem,"mem_mib":mib,
                "env":strings,"labels":strings,"start":{"type":"boolean"},"net":{"type":"string","enum":["user","none"]},
                "ports":{"type":"array","items":{"type":"string","description":"HOST:GUEST, e.g. 8080:80"}}
            }),
            &[],
        ),
        tool(
            "vm_list",
            "List standard VMs matching every supplied label.",
            json!({"labels":strings}),
            &[],
        ),
        tool(
            "vm_update",
            "Edit a stopped VM. Labels merge by key; null removes a label. Snapshot-backed VMs cannot be resized.",
            json!({
                "name":name,"cpus":cpus,"mem":mem,"mem_mib":mib,"labels":{"type":"object","additionalProperties":{"type":["string","null"]}}
            }),
            &["name"],
        ),
        tool(
            "vm_exec",
            "Run either command (sh -c) or argv in a running VM. Returns exit_code and up to 64 KiB per stream.",
            json!({
                "name":name,"command":{"type":"string"},"argv":{"type":"array","minItems":1,"items":{"type":"string"}},"cwd":{"type":"string"}
            }),
            &["name"],
        ),
        tool(
            "vm_rm",
            "Permanently delete a VM and its disk. Force also stops a running VM.",
            json!({"name":name,"force":{"type":"boolean","default":false}}),
            &["name"],
        ),
    ];
    for (key, description) in [
        ("vm_inspect", "Inspect one standard VM."),
        ("vm_start", "Start a stopped VM."),
        ("vm_stop", "Stop a VM without deleting it."),
        ("vm_pause", "Pause a running VM."),
        ("vm_resume", "Resume a paused VM."),
    ] {
        tools.push(tool(key, description, json!({"name":name}), &["name"]));
    }
    tools
}

#[derive(Deserialize)]
#[serde(
    tag = "tool",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Call {
    Create {
        name: Option<String>,
        image: Option<String>,
        cpus: Option<u32>,
        mem: Option<String>,
        mem_mib: Option<u64>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        labels: BTreeMap<String, String>,
        #[serde(default)]
        ports: Vec<String>,
        net: Option<String>,
        start: Option<bool>,
    },
    List {
        #[serde(default)]
        labels: BTreeMap<String, String>,
    },
    Inspect {
        name: String,
    },
    Start {
        name: String,
    },
    Stop {
        name: String,
    },
    Pause {
        name: String,
    },
    Resume {
        name: String,
    },
    Update {
        name: String,
        cpus: Option<u32>,
        mem: Option<String>,
        mem_mib: Option<u64>,
        #[serde(default)]
        labels: BTreeMap<String, Option<String>>,
    },
    Rm {
        name: String,
        #[serde(default)]
        force: bool,
    },
    Exec {
        name: String,
        command: Option<String>,
        argv: Option<Vec<String>>,
        cwd: Option<String>,
    },
}

fn memory(mem: Option<String>, mib: Option<u64>) -> Result<Option<u64>, String> {
    match (mem, mib) {
        (Some(_), Some(_)) => Err("use only one of mem or mem_mib".into()),
        (Some(s), None) => parse_size_mib(&s).map(Some),
        (None, n) => Ok(n),
    }
}

fn summary(vm: &VmInfo) -> Value {
    let labels: BTreeMap<_, _> = vm
        .labels
        .iter()
        .filter(|(k, _)| !k.starts_with("flint."))
        .collect();
    json!({"id":vm.id,"name":vm.name,"image":vm.image,"state":vm.state,"cpus":vm.cpus,
        "mem_mib":vm.mem_mib,"labels":labels,"ports":vm.ports,"net":vm.net,"agent":vm.agent,
        "parent":vm.parent,"created_at_ms":vm.created_at_ms})
}

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(super) fn call(ctx: &Ctx, tool: &str, args: Value) -> Result<Value, String> {
    let call: Call = serde_json::from_value(json!({"tool":tool,"args":args})).map_err(error)?;
    let client = &ctx.client;
    // Resolve once and dispatch by ID so a reused name cannot redirect a mutation.
    let target = |name: &str| -> Result<VmInfo, String> {
        if name.trim().is_empty() {
            return Err("expected a VM name or ID".into());
        }
        let vm = client.get_vm(name).map_err(error)?;
        if vm.has_workspace_origin() {
            return Err("workspace VM: use workspace tools instead".into());
        }
        Ok(vm)
    };
    let vm = match call {
        Call::List { labels } => {
            let vms = client.list_vms_with_labels(&labels).map_err(error)?;
            return Ok(
                json!({"vms": vms.iter().filter(|vm| !vm.has_workspace_origin()).map(summary).collect::<Vec<_>>()}),
            );
        }
        Call::Create {
            name,
            image,
            cpus,
            mem,
            mem_mib,
            env,
            labels,
            ports,
            net,
            start,
        } => {
            if labels
                .keys()
                .any(|k| k.is_empty() || k.starts_with("flint."))
            {
                return Err("empty and flint.* labels are reserved".into());
            }
            if cpus == Some(0) {
                return Err("cpus must be positive".into());
            }
            if !matches!(net.as_deref(), None | Some("user" | "none")) {
                return Err("net must be user or none".into());
            }
            // "user" says "with a network", not "with access to services on this Mac".
            let net = net.map(|n| match n.as_str() {
                "user" => flint_api::DEFAULT_NET.to_string(),
                _ => n,
            });
            let req = CreateVmRequest {
                name,
                image,
                cpus,
                mem_mib: memory(mem, mem_mib)?,
                env,
                labels,
                net,
                start,
                ports: ports
                    .iter()
                    .map(|p| p.parse())
                    .collect::<Result<_, String>>()?,
                ..Default::default()
            };
            if let Some(image) = &req.image {
                crate::cmd_build::ensure_agent_for_run(ctx, image).map_err(error)?;
            }
            match client.create_vm(&req) {
                Err(e) if e.status() == Some(404) => {
                    crate::cmd_system::pull_missing(ctx, req.image.as_deref()).map_err(error)?;
                    client.create_vm(&req)
                }
                result => result,
            }
        }
        Call::Inspect { name } => Ok(target(&name)?),
        Call::Start { name } => client.start_vm(&target(&name)?.id),
        Call::Stop { name } => client.stop_vm(&target(&name)?.id),
        Call::Pause { name } => client.pause_vm(&target(&name)?.id),
        Call::Resume { name } => client.resume_vm(&target(&name)?.id),
        Call::Update {
            name,
            cpus,
            mem,
            mem_mib,
            labels,
        } => client.update_vm(
            &target(&name)?.id,
            &UpdateVmRequest {
                cpus,
                mem_mib: memory(mem, mem_mib)?,
                labels,
            },
        ),
        Call::Rm { name, force } => {
            let vm = target(&name)?;
            client.remove_vm(&vm.id, force).map_err(error)?;
            return Ok(json!({"removed":true,"id":vm.id,"name":vm.name}));
        }
        Call::Exec {
            name,
            command,
            argv,
            cwd,
        } => {
            let argv = match (command, argv) {
                (Some(cmd), None) if !cmd.trim().is_empty() => vec!["sh".into(), "-c".into(), cmd],
                (None, Some(argv)) if argv.first().is_some_and(|s| !s.is_empty()) => argv,
                _ => return Err("provide exactly one nonempty command or argv".into()),
            };
            let req = ExecRequest {
                argv,
                cwd,
                ..Default::default()
            };
            let (mut stdout, mut stderr, mut truncated) = (Vec::new(), Vec::new(), false);
            let status = client
                .exec(&target(&name)?.id, &req, |ev| {
                    let (buf, data) = match ev {
                        ExecEvent::Stdout(d) => (&mut stdout, d),
                        ExecEvent::Stderr(d) => (&mut stderr, d),
                        _ => return,
                    };
                    let take = data.len().min(65536 - buf.len());
                    truncated |= data.len() > take;
                    buf.extend_from_slice(&data[..take]);
                })
                .map_err(error)?;
            return Ok(
                json!({"exit_code":status.code(),"stdout":String::from_utf8_lossy(&stdout),"stderr":String::from_utf8_lossy(&stderr),"truncated":truncated}),
            );
        }
    };
    Ok(summary(&vm.map_err(error)?))
}
