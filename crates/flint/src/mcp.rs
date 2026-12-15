//! `flintvm mcp`: a stdio Model Context Protocol server for VMs and workspaces.
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout (the MCP stdio
//! transport). Nothing else is printed to stdout.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};

use flint_api::{
    ExecRequest, WorkspaceCreateRequest, WorkspaceForkRequest, WorkspaceMount,
    WorkspacePullRequest, parse_size_mib,
};
use serde_json::{Value, json};

use crate::Ctx;
use crate::error::CliError;

const SERVER_NAME: &str = "flintvm";
const PROTOCOL_VERSION: &str = "2024-11-05";

mod vm;

fn tool_defs() -> Value {
    let mut tools = json!([
        {
            "name": "workspace_create",
            "description": "Create and start a persistent agent workspace (named VM with a repo in /work). Returns workspace state and id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Workspace name (lowercase letters, digits, . _ -)"},
                    "image": {"type": "string", "description": "Guest image, e.g. 'agent' or 'ubuntu:24.04'"},
                    "repo": {"type": "string", "description": "Host git repo path to copy into /work, or git URL to clone inside the guest"},
                    "cpus": {"type": "integer", "minimum": 1, "maximum": 4},
                    "mem": {"type": "string", "description": "Memory size, e.g. '512m' or '2g'"},
                    "mem_mib": {"type": "integer"},
                    "mounts": {"type": "array", "items": {"type": "string"}, "description": "HOST:GUEST[:ro] virtio-fs mounts (live host directories)"},
                    "ports": {"type": "array", "items": {"type": "string"}, "description": "HOST:GUEST forwards tied to the workspace lifecycle"},
                    "net": {"type": "string", "description": "full, none, or allow:domain1,domain2"},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}},
                    "secrets": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Secret values (or @file / env:VAR); stored 0600 by flintvmd, never on disk"},
                    "host_repo": {"type": "string"},
                    "idle_secs": {"type": "integer"}
                },
                "required": ["name"]
            }
        },
        {
            "name": "workspace_exec",
            "description": "Run a shell command (or argv) in a running workspace. Resumes a stopped or paused workspace first. Returns output and exit code.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "command": {"type": "string", "description": "Shell command to run via /bin/sh -c"},
                    "argv": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"}
                },
                "required": ["name"]
            }
        },
        {
            "name": "workspace_read_file",
            "description": "Read a file from a workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}, "path": {"type": "string"}},
                "required": ["name", "path"]
            }
        },
        {
            "name": "workspace_write_file",
            "description": "Write a text file in a workspace (creates parent directories).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                    "mode": {"type": "integer", "description": "Permission bits (default 420 = 0644)"}
                },
                "required": ["name", "path", "content"]
            }
        },
        {
            "name": "workspace_fork",
            "description": "Fork N clones from a workspace's current state (secrets are cleared by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "count": {"type": "integer", "minimum": 1, "maximum": 32},
                    "name_prefix": {"type": "string"},
                    "clone_name": {"type": "string"},
                    "keep_secrets": {"type": "boolean"},
                    "allow_shared_writes": {"type": "boolean"},
                    "allow_secrets_in_snapshot": {"type": "boolean"},
                    "idle_secs": {"type": "integer"},
                    "ports": {"type": "array", "items": {"type": "string"}, "description": "Per-clone publishes: [ADDR:]HOST:GUEST or HOST+:GUEST"},
                    "start": {"type": "boolean"}
                },
                "required": ["name"]
            }
        },
        {
            "name": "workspace_diff",
            "description": "Show the git diff inside the workspace (or fork) against the workspace base commit.",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }
        },
        {
            "name": "workspace_pull",
            "description": "Pull a workspace's (or fork's) changes back as a new git branch in the host repo without touching the working tree.",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}, "branch": {"type": "string"}},
                "required": ["name"]
            }
        },
        {
            "name": "workspace_rm",
            "description": "Remove a workspace (stops its VM, deletes its snapshots and stored secrets).",
            "inputSchema": {
                "type": "object",
                "properties": {"name": {"type": "string"}, "force": {"type": "boolean"}},
                "required": ["name"]
            }
        }
    ]);
    tools.as_array_mut().unwrap().extend(vm::tools());
    tools
}

fn resolve_secret(v: &str) -> Result<String, String> {
    if let Some(path) = v.strip_prefix('@') {
        let mut s = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        while s.ends_with('\n') || s.ends_with('\r') {
            s.pop();
        }
        Ok(s)
    } else if let Some(var) = v.strip_prefix("env:") {
        std::env::var(var).map_err(|_| format!("environment variable {var} is not set"))
    } else {
        Ok(v.to_string())
    }
}

/// Wake a workspace, fork or plain VM for an MCP tool call: paused VMs resume
/// transparently; stopped workspaces warm-start, other stopped VMs start.
fn wake_for_tool(ctx: &Ctx, name: &str) -> Result<(), String> {
    let vm = ctx.client.get_vm(name).map_err(|e| e.to_string())?;
    match vm.state {
        flint_api::VmState::Running => Ok(()),
        flint_api::VmState::Paused => {
            ctx.client.resume_vm(name).map_err(|e| e.to_string())?;
            Ok(())
        }
        flint_api::VmState::Stopped => match ctx.client.start_workspace(name) {
            Ok(_) => Ok(()),
            Err(e) if matches!(e.status(), Some(404) | Some(400)) => {
                ctx.client.start_vm(name).map_err(|e| e.to_string())?;
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        },
        other => Err(format!("VM {name} is {other}")),
    }
}

fn call_tool(ctx: &Ctx, name: &str, args: &Value) -> Result<String, String> {
    let s =
        |k: &str| -> Option<String> { args.get(k).and_then(|v| v.as_str()).map(str::to_string) };
    match name {
        "workspace_create" => {
            let name = s("name").ok_or("missing 'name'")?;
            let env: BTreeMap<String, String> = args
                .get("env")
                .and_then(|v| v.as_object())
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let mut secrets = BTreeMap::new();
            if let Some(o) = args.get("secrets").and_then(|v| v.as_object()) {
                for (k, v) in o {
                    let raw = v.as_str().ok_or("secret values must be strings")?;
                    secrets.insert(k.clone(), resolve_secret(raw)?);
                }
            }
            let ports = args
                .get("ports")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .filter_map(|p| p.parse::<flint_api::PortMapping>().ok())
                        .collect()
                })
                .unwrap_or_default();
            let mounts = args
                .get("mounts")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .filter_map(|m| {
                            let (rest, read_only) = match m.strip_suffix(":ro") {
                                Some(r) => (r, true),
                                None => (m, false),
                            };
                            rest.rsplit_once(':').map(|(h, g)| WorkspaceMount {
                                host: h.to_string(),
                                guest: g.to_string(),
                                read_only,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mem_mib = match args.get("mem_mib").and_then(|v| v.as_u64()) {
                Some(m) => Some(m),
                None => match s("mem") {
                    Some(m) => Some(parse_size_mib(&m).map_err(|e| e.to_string())?),
                    None => None,
                },
            };
            let req = WorkspaceCreateRequest {
                disk_gib: None,
                name,
                image: s("image"),
                repo: s("repo"),
                cpus: args.get("cpus").and_then(|v| v.as_u64()).map(|v| v as u32),
                mem_mib,
                mounts,
                ports,
                net: s("net"),
                network: s("network"),
                aliases: args
                    .get("aliases")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                env,
                secrets,
                host_repo: s("host_repo"),
                idle_secs: args.get("idle_secs").and_then(|v| v.as_u64()),
            };
            let ws = ctx
                .client
                .create_workspace(&req)
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&ws).map_err(|e| e.to_string())
        }
        "workspace_exec" => {
            let name = s("name").ok_or("missing 'name'")?;
            wake_for_tool(ctx, &name)?;
            let argv: Vec<String> = if let Some(a) = args.get("argv").and_then(|v| v.as_array()) {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_string)
                    .collect()
            } else if let Some(cmd) = s("command") {
                vec!["sh".into(), "-c".into(), cmd]
            } else {
                return Err("provide 'command' or 'argv'".into());
            };
            let req = ExecRequest {
                argv,
                cwd: s("cwd"),
                ..Default::default()
            };
            let mut out = Vec::new();
            let status = ctx
                .client
                .exec(&name, &req, |ev| {
                    if let flint_api::ExecEvent::Stdout(d) | flint_api::ExecEvent::Stderr(d) = ev {
                        out.extend_from_slice(&d);
                    }
                })
                .map_err(|e| e.to_string())?;
            let mut text = String::from_utf8_lossy(&out).to_string();
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("[exit {}]", status.code()));
            Ok(text)
        }
        "workspace_read_file" => {
            let name = s("name").ok_or("missing 'name'")?;
            let path = s("path").ok_or("missing 'path'")?;
            wake_for_tool(ctx, &name)?;
            let data = ctx
                .client
                .download(&name, &path)
                .map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&data).to_string())
        }
        "workspace_write_file" => {
            let name = s("name").ok_or("missing 'name'")?;
            let path = s("path").ok_or("missing 'path'")?;
            let content = s("content").ok_or("missing 'content'")?;
            let mode = args.get("mode").and_then(|v| v.as_u64()).unwrap_or(0o644) as u32;
            wake_for_tool(ctx, &name)?;
            ctx.client
                .upload(&name, &path, mode, content.as_bytes())
                .map_err(|e| e.to_string())?;
            Ok(format!("wrote {} bytes to {path}", content.len()))
        }
        "workspace_fork" => {
            let name = s("name").ok_or("missing 'name'")?;
            let count = args.get("count").and_then(|v| v.as_u64()).map(|v| v as u32);
            let port_specs: Vec<String> = args
                .get("ports")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let ports = crate::publish::parse_for_fork(&port_specs, count.unwrap_or(1))
                .map_err(|e| e.message)?;
            let req = WorkspaceForkRequest {
                count,
                name: s("clone_name"),
                name_prefix: s("name_prefix"),
                keep_secrets: args
                    .get("keep_secrets")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                allow_shared_writes: args
                    .get("allow_shared_writes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                allow_secrets_in_snapshot: args
                    .get("allow_secrets_in_snapshot")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                idle_secs: args.get("idle_secs").and_then(|v| v.as_u64()),
                ports,
                start: args.get("start").and_then(|v| v.as_bool()),
                on_fork: s("on_fork"),
                env: args
                    .get("env")
                    .and_then(|v| v.as_object())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
                network: s("network"),
                aliases: args
                    .get("aliases")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            let resp = ctx
                .client
                .fork_workspace(&name, &req)
                .map_err(|e| e.to_string())?;
            let names: Vec<String> = resp.vms.iter().map(|v| v.name.clone()).collect();
            Ok(format!("forked {}: {}", resp.vms.len(), names.join(", ")))
        }
        "workspace_diff" => {
            let name = s("name").ok_or("missing 'name'")?;
            let resp = ctx
                .client
                .workspace_diff(&name)
                .map_err(|e| e.to_string())?;
            Ok(resp.diff)
        }
        "workspace_pull" => {
            let name = s("name").ok_or("missing 'name'")?;
            let resp = ctx
                .client
                .workspace_pull(
                    &name,
                    &WorkspacePullRequest {
                        branch: s("branch"),
                    },
                )
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "pulled {name} into branch {} ({}) in {}",
                resp.branch, resp.commit, resp.host_repo
            ))
        }
        "workspace_rm" => {
            let name = s("name").ok_or("missing 'name'")?;
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            ctx.client
                .delete_workspace(&name, force)
                .map_err(|e| e.to_string())?;
            Ok(format!("removed workspace {name}"))
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

pub fn run(ctx: &Ctx) -> Result<i32, CliError> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    let mut reader = stdin.lock();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| CliError::new(format!("mcp stdin: {e}")))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let out = error(Value::Null, -32700, &format!("parse error: {e}"));
                writeln!(stdout, "{out}").ok();
                stdout.flush().ok();
                continue;
            }
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        // Notifications have no id and never get a response.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let out = match method {
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(PROTOCOL_VERSION);
                response(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
                    }),
                )
            }
            "ping" => response(id, json!({})),
            "tools/list" => response(id, json!({"tools": tool_defs()})),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let result = if let Some(tool) = name.strip_prefix("vm_") {
                    vm::call(ctx, tool, args).map(|data| {
                        json!({
                            "content": [{"type":"text", "text":data.to_string()}],
                            "structuredContent":data, "isError":false
                        })
                    })
                } else {
                    call_tool(ctx, name, &args).map(|text| {
                        json!({
                            "content": [{"type":"text", "text":text}], "isError":false
                        })
                    })
                };
                response(
                    id,
                    result.unwrap_or_else(|e| {
                        json!({
                            "content": [{"type":"text", "text":e}], "isError":true
                        })
                    }),
                )
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        };
        writeln!(stdout, "{out}").ok();
        stdout.flush().ok();
    }
    Ok(0)
}
