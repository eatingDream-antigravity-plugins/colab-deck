//! Static MCP tool schema registry, visibility gating, and argument validation.

use crate::accounts::validate_account_id;
use crate::cli::RESERVED_VM_PORT;
use crate::mcp::html::APP_URI;
use crate::settings::Accelerator;
use serde_json::{json, Value};
use std::sync::LazyLock;

fn build_tool_registry() -> Value {
    let panel_meta = json!({
        "ui": { "resourceUri": APP_URI },
        "com.google.antigravity/ui": {
            "entrypoints": [
                { "type": "aux_pane", "title": "Colab Deck" },
                { "type": "global", "title": "Colab Deck" }
            ]
        }
    });
    let app_only = json!({ "ui": { "visibility": ["app"] } });
    let mode_prop = json!({ "type": ["string", "null"], "enum": ["real", "mock", null] });
    let opt_str = json!({ "type": ["string", "null"] });

    json!({
        "tools": [
            // --- 5 Model-visible tools ---
            {
                "name": "colab_panel",
                "title": "Colab Deck",
                "description": "Open or refresh the interactive Google Colab control panel (balance, GPU sessions, cost guards, SSH port forwarding, GGUF deploy).",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "refresh": { "type": "boolean", "description": "Schedule a live CLI refresh in the background." }
                    }
                },
                "_meta": panel_meta
            },
            {
                "name": "colab_status",
                "title": "Colab Status",
                "description": "Return current Colab compute unit balance, burn rate, active runtimes (including [?] browser orphans), tunnels, and deployments.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "force": { "type": "boolean" } }
                }
            },
            {
                "name": "colab_session_action",
                "title": "Colab Session Action",
                "description": "Provision a GPU/TPU/CPU runtime (default G4 with VM watchdog, capacity wait, & optional min_vram_mib retry), stop/reap runtimes (including cross-account stop), restart kernel, get browser URL, or run detached Python/Bash code.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "expected_backend_mode": mode_prop,
                        "action": { "type": "string", "enum": ["provision", "cancel_provision", "stop", "reap_orphan", "restart_kernel", "url", "exec", "cancel_exec", "get_exec"] },
                        "session": { "type": "string" },
                        "name": opt_str,
                        "endpoint": opt_str,
                        "account_id": opt_str,
                        "cross_account": { "type": "boolean", "description": "Allow stopping or reaping a runtime on a non-active saved account specified by account_id without switching accounts." },
                        "preview": { "type": "boolean", "description": "Supported on provision, stop, reap_orphan, and exec. Return a non-mutating preview (resolved hardware, burn-rate tiers, target runtime) instead of executing." },
                        "job_id": { "type": "string" },
                        "accelerator": { "type": "string", "enum": ["NONE", "T4", "L4", "G4", "A100", "H100", "V5E1", "V6E1"] },
                        "high_mem": { "type": "boolean" },
                        "min_vram_mib": { "type": ["integer", "null"], "maximum": 4294967295_u64 },
                        "max_attempts": { "type": "integer", "minimum": 1, "maximum": 8 },
                        "wait_for_capacity_secs": { "type": ["integer", "null"], "minimum": 0, "maximum": 14400 },
                        "max_runtime_secs": { "type": ["integer", "null"], "minimum": 0 },
                        "idle_timeout_secs": { "type": ["integer", "null"], "minimum": 0 },
                        "max_spend_cu": { "type": ["number", "null"], "minimum": 0 },
                        "min_balance_cu": { "type": ["number", "null"], "minimum": 0 },
                        "language": { "type": "string", "enum": ["python", "bash"] },
                        "code": { "type": "string" },
                        "exec_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "colab_tunnel_action",
                "title": "Colab Port Forward",
                "description": "Manage local 127.0.0.1 SSH port forwards to Colab runtimes (port 8080 forbidden). Dismiss removes stopped or failed entries.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["open", "close", "dismiss", "list"] },
                        "expected_backend_mode": mode_prop,
                        "account_id": opt_str,
                        "endpoint": opt_str,
                        "session": { "type": "string" },
                        "local_port": { "type": "integer", "minimum": 1024, "maximum": 65535 },
                        "remote_port": { "type": "integer", "minimum": 1, "maximum": 65535, "not": { "const": RESERVED_VM_PORT } },
                        "health_path": opt_str,
                        "tunnel_id": { "type": "integer" }
                    }
                }
            },
            {
                "name": "colab_deploy_action",
                "title": "Colab Model & Plugin Deploy",
                "description": "Search Hugging Face GGUF models, estimate GPU VRAM quantisation fit, deploy/preview/cancel a declarative VM plugin (llama-cpp, notebook-job, or custom), or confirm Google Drive consent.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "expected_backend_mode": mode_prop,
                        "account_id": opt_str,
                        "endpoint": opt_str,
                        "action": { "type": "string", "enum": ["deploy", "cancel", "search_hf", "inspect_hf", "confirm_drive"] },
                        "plugin_id": { "type": "string" },
                        "session": opt_str,
                        "stop_on_failure": { "type": ["boolean", "null"], "description": "Stop a newly created runtime on deploy failure if no other active deploy uses it. Defaults to false." },
                        "preview": { "type": "boolean", "description": "Supported on deploy. Return a non-mutating deployment preview with resolved ports, Drive warning, and burn-rate estimates." },
                        "accelerator": { "type": "string" },
                        "inputs": { "type": "object" },
                        "query": { "type": "string" },
                        "repo": { "type": "string" },
                        "run_id": { "type": "string" }
                    }
                }
            },
            // --- 5 App-only tools (hidden from model) ---
            {
                "name": "colab_app_poll",
                "description": "App-only delta poll returning {unchanged:true} when state revision has not changed.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "since_rev": { "type": ["integer", "null"] },
                        "if_hash": opt_str,
                        "force": { "type": "boolean" }
                    }
                },
                "_meta": app_only
            },
            {
                "name": "colab_app_accounts",
                "description": "App-only account registry, switch impact preview, and in-memory HF token operations.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "preview_switch", "switch", "add", "remove", (["set", "hf", "token"].join("_"))] },
                        "account_id": { "type": "string" },
                        "label": { "type": "string" },
                        "email": opt_str,
                        "auth_mode": { "type": "string" },
                        "confirm": { "type": "boolean" },
                        "token": { "type": "string" }
                    }
                },
                "_meta": app_only
            },
            {
                "name": "colab_app_settings",
                "description": "App-only settings and environment diagnostics.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": ["get", "update", "doctor"] },
                        "patch": { "type": "object" }
                    }
                },
                "_meta": app_only
            },
            {
                "name": "colab_app_plugins",
                "description": "App-only plugin catalog, HF GGUF search/fit, install, hot-reload, deploy, Drive consent confirmation, and cancel.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
                        "expected_backend_mode": mode_prop,
                        "account_id": opt_str,
                        "endpoint": opt_str,
                        "action": { "type": "string", "enum": ["list", "search_hf", "inspect_hf", "install_dir", "install_git", "remove", "deploy", "cancel_run", "confirm_drive", "reload"] },
                        "plugin_id": { "type": "string" },
                        "session": opt_str,
                        "stop_on_failure": { "type": ["boolean", "null"], "description": "Stop a newly created runtime on deploy failure if no other active deploy uses it. Defaults to false." },
                        "preview": { "type": "boolean" },
                        "accelerator": { "type": "string" },
                        "inputs": { "type": "object" },
                        "query": { "type": "string" },
                        "repo": { "type": "string" },
                        "path": { "type": "string" },
                        "url": { "type": "string" },
                        "run_id": { "type": "string" }
                    }
                },
                "_meta": app_only
            },
            {
                "name": "colab_app_watchdog",
                "description": "App-only VM watchdog control (extend, cancel, arm).",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["session", "action"],
                    "properties": {
                        "expected_backend_mode": mode_prop,
                        "session": { "type": "string" },
                        "action": { "type": "string", "enum": ["extend", "cancel", "arm"] },
                        "endpoint": opt_str,
                        "account_id": opt_str,
                        "hours": { "type": "number", "minimum": 0.25, "maximum": 24 },
                        "enforce_due": { "type": "boolean" }
                    }
                },
                "_meta": app_only
            }
        ]
    })
}

static TOOL_REGISTRY: LazyLock<Value> = LazyLock::new(build_tool_registry);

fn registry() -> &'static [Value] {
    TOOL_REGISTRY["tools"].as_array().unwrap()
}

pub fn tool_allowed(name: &str, ui: bool) -> bool {
    registry().iter().any(|tool| {
        tool["name"] == name && (ui || !tool["name"].as_str().unwrap().starts_with("colab_app_"))
    })
}

pub fn list_tools_json(ui: bool) -> Value {
    let tools = registry()
        .iter()
        .filter(|tool| tool_allowed(tool["name"].as_str().unwrap(), ui))
        .cloned()
        .map(|mut tool| {
            if ui {
                if tool["_meta"].is_null() {
                    tool["_meta"] = json!({ "ui": { "visibility": ["model", "app"] } });
                }
            } else {
                tool.as_object_mut().unwrap().remove("_meta");
            }
            tool
        })
        .collect::<Vec<_>>();
    json!({ "tools": tools })
}

pub fn validate_arguments(name: &str, args: &Value) -> Result<(), String> {
    let def = registry()
        .iter()
        .find(|desc| desc["name"] == name)
        .ok_or("unknown tool")?;
    let args = args.as_object().ok_or("tool arguments must be an object")?;
    let schema = &def["inputSchema"];
    if let Some(required) = schema["required"].as_array() {
        for key in required {
            let key = key.as_str().unwrap();
            if !args.contains_key(key) {
                return Err(format!("missing {key}"));
            }
        }
    }
    for (key, value) in args {
        let field = schema["properties"]
            .get(key)
            .ok_or("unsupported tool argument")?;
        let matches_type = |kind: &str| match kind {
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_u64().is_some(),
            "number" => value.as_f64().is_some_and(f64::is_finite),
            "null" => value.is_null(),
            "object" => value.is_object(),
            _ => false,
        };
        let kind = &field["type"];
        if !kind.as_str().is_some_and(matches_type)
            && !kind
                .as_array()
                .is_some_and(|kinds| kinds.iter().filter_map(Value::as_str).any(matches_type))
        {
            return Err(format!("invalid type for {key}"));
        }
        if let Some(n) = value.as_f64() {
            if field["minimum"].as_f64().is_some_and(|min| n < min)
                || field["maximum"].as_f64().is_some_and(|max| n > max)
                || field["not"].get("const") == Some(value)
            {
                return Err(match key.as_str() {
                    "local_port" => "local_port must be in 1024..=65535".into(),
                    "remote_port" => "remote_port must be in 1..=65535, excluding 8080".into(),
                    _ => format!("{key} is out of range"),
                });
            }
        }
        if let Some(variants) = field["enum"].as_array() {
            if !variants.contains(value) {
                return Err(format!("unsupported {key}"));
            }
        }
    }
    if schema["properties"].get("expected_backend_mode").is_some() {
        if let Some(id) = args.get("account_id").and_then(Value::as_str) {
            validate_account_id(id).map_err(|_| "invalid account_id")?;
        }
    }
    if let Some(value) = args.get("accelerator") {
        if value.as_str().and_then(Accelerator::from_label).is_none() {
            return Err("unknown accelerator".into());
        }
    }
    Ok(())
}
