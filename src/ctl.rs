//! CLI controller (`colab-mcp ctl ...`) for direct terminal & agent-script automation.
//!
//! Mutating commands (`start`, `stop`, `exec`, `deploy`, `confirm-drive`, `extend`) follow a
//! two-step preview-before-act safety model: omitting `--yes` returns a structured JSON preview
//! with expected hardware burn rates, target runtime/account, and security notices (such as
//! Google Drive consent) without making any changes.

use crate::code_exec::CodeLanguage;
use crate::error::{Error, ErrorKind, Result};
use crate::mcp::coordinator::{ColabCoordinator, ProvisionRequest};
use crate::settings::Accelerator;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Help text for `colab-mcp ctl`.
pub const CTL_USAGE: &str = "\
colab-mcp ctl <command> [options]

Global flags (before or after <command>):
  --data-dir DIR             State directory (default: ~/.local/share/colab-mcp)
  --mock | --real            Override backend mode

Commands:
  status                     Full public snapshot (including multi-account totals)
  sessions                   Active runtimes and multi-account summary
  doctor                     Environment and google-colab-cli diagnostics
  plugins [--reload]         List plugins, load errors, and plugins directory
  start [opts]               Provision a runtime (preview unless --yes)
    --name NAME
    --accelerator NONE|T4|L4|G4|A100|H100|V5E1|V6E1
    --high-mem
    --min-vram-mib N
    --max-attempts N
    --max-wait-secs N        Wait for capacity up to N seconds (0..=14400)
    --max-runtime-secs N
    --idle-timeout-secs N
    --max-spend-cu F
    --min-balance-cu F
    --yes                    Execute allocation (otherwise prints preview)
    --wait                   Wait until provisioning finishes
  stop <target> [opts]       Stop a named session or orphan endpoint (preview unless --yes)
    --account ID             Target a specific saved account (supports cross-account stop)
    --orphan                 Treat <target> as an orphan endpoint ID
    --yes
  exec <session> [opts]      Run detached Python/Bash code in /content (preview unless --yes)
    --python | --bash
    --code TEXT | --file PATH
    --yes
    --wait                   Wait until detached run finishes
  deploy <plugin-id> [opts]  Deploy a VM plugin (preview unless --yes)
    --session NAME
    --accelerator ACC
    --input KEY=VALUE        Repeatable; JSON values auto-parsed for numbers/bools
    --stop-on-failure
    --yes
    --wait                   Wait until ready/terminal (or Drive consent URL)
  confirm-drive <session>    Confirm explicit Google Drive consent (--yes required)
  extend <session> [opts]    Extend VM watchdog timer (preview unless --yes)
    --hours H                Hours to add (0.25..=24, default 2)
    --force                  Override extension_not_due guard
    --yes
";

/// Global flags extracted from a `colab-mcp ctl ...` argument vector.
#[derive(Debug, Default)]
pub struct CtlGlobalArgs {
    pub data_dir: Option<PathBuf>,
    pub force_mock: Option<bool>,
    pub rest: Vec<String>,
}

fn is_subcommand_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--name"
            | "--accelerator"
            | "--gpu"
            | "--min-vram-mib"
            | "--max-attempts"
            | "--max-wait-secs"
            | "--wait-for-capacity-secs"
            | "--max-runtime-secs"
            | "--idle-timeout-secs"
            | "--max-spend-cu"
            | "--min-balance-cu"
            | "--account"
            | "--code"
            | "--file"
            | "--session"
            | "--input"
            | "--hours"
    )
}

/// Extract `--data-dir`, `--mock`, `--real` outside option values, leaving the remaining tokens intact.
pub fn split_global_flags(args: &[String]) -> Result<CtlGlobalArgs> {
    let mut out = CtlGlobalArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                out.rest.extend(args[i..].iter().cloned());
                break;
            }
            "--data-dir" => {
                let val = args
                    .get(i + 1)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| Error::invalid("--data-dir", "missing directory path"))?;
                out.data_dir = Some(PathBuf::from(val));
                i += 2;
            }
            "--mock" => {
                out.force_mock = Some(true);
                i += 1;
            }
            "--real" => {
                out.force_mock = Some(false);
                i += 1;
            }
            flag if is_subcommand_value_flag(flag) => {
                out.rest.push(args[i].clone());
                if let Some(val) = args.get(i + 1) {
                    out.rest.push(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                out.rest.push(args[i].clone());
                i += 1;
            }
        }
    }
    Ok(out)
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str> {
    let val = args
        .get(*i + 1)
        .ok_or_else(|| Error::invalid(flag, format!("missing value for {flag}")))?;
    *i += 2;
    Ok(val.as_str())
}

fn parse_u64_arg(flag: &str, raw: &str) -> Result<u64> {
    raw.parse::<u64>()
        .map_err(|_| Error::invalid(flag, format!("expected non-negative integer for {flag}")))
}

fn parse_u32_arg(flag: &str, raw: &str) -> Result<u32> {
    raw.parse::<u32>()
        .map_err(|_| Error::invalid(flag, format!("expected non-negative integer for {flag}")))
}

fn parse_f64_arg(flag: &str, raw: &str) -> Result<f64> {
    let v = raw
        .parse::<f64>()
        .map_err(|_| Error::invalid(flag, format!("expected finite number for {flag}")))?;
    if !v.is_finite() {
        return Err(Error::invalid(
            flag,
            format!("expected finite number for {flag}"),
        ));
    }
    Ok(v)
}

fn parse_input_kv(raw: &str) -> Result<(String, Value)> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(Error::invalid("--input", "expected KEY=VALUE"));
    };
    let key = k.trim();
    if key.is_empty() {
        return Err(Error::invalid("--input", "input key cannot be empty"));
    }
    let parsed = match v {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => {
            if let Ok(n) = v.parse::<i64>() {
                json!(n)
            } else if let Ok(f) = v.parse::<f64>() {
                if f.is_finite() && (v.contains('.') || v.contains('e') || v.contains('E')) {
                    json!(f)
                } else {
                    Value::String(v.to_owned())
                }
            } else {
                Value::String(v.to_owned())
            }
        }
    };
    Ok((key.to_owned(), parsed))
}

/// Execute a `colab-mcp ctl` subcommand against an initialized coordinator and return JSON output.
pub fn run_ctl_with_coordinator(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let Some((sub, tail)) = args.split_first() else {
        return Err(Error::invalid("ctl", CTL_USAGE));
    };
    match sub.as_str() {
        "help" | "--help" | "-h" => Ok(json!({ "usage": CTL_USAGE })),
        "status" => {
            let _ = coord.refresh(true);
            Ok(coord.cached_snapshot().public_json(Instant::now()))
        }
        "sessions" => {
            let _ = coord.refresh(true);
            let snap = coord.cached_snapshot().public_json(Instant::now());
            Ok(json!({
                "backend_mode": snap["backend_mode"],
                "active_account": snap["active_account"],
                "sessions": snap["sessions"],
                "pending_stops": snap["pending_stops"],
                "account_summaries": snap["account_summaries"],
                "multi_account_totals": snap["multi_account_totals"],
            }))
        }
        "doctor" => {
            let env = coord.refresh_env()?;
            Ok(serde_json::to_value(env).unwrap_or(Value::Null))
        }
        "plugins" => {
            let reload = tail.iter().any(|a| a == "--reload");
            for arg in tail {
                if arg != "--reload" {
                    return Err(Error::invalid("plugins", format!("unknown flag {arg}")));
                }
            }
            if reload {
                coord.reload_plugins();
            }
            let snap = coord.cached_snapshot().public_json(Instant::now());
            Ok(json!({
                "plugins": snap["plugins"],
                "plugin_errors": snap["plugin_errors"],
                "plugins_dir": snap["plugins_dir"],
                "community_plugins_url": snap["community_plugins_url"],
            }))
        }
        "start" => cmd_start(tail, coord),
        "stop" => cmd_stop(tail, coord),
        "exec" => cmd_exec(tail, coord),
        "deploy" => cmd_deploy(tail, coord),
        "confirm-drive" => cmd_confirm_drive(tail, coord),
        "extend" => cmd_extend(tail, coord),
        other => Err(Error::invalid(
            "ctl",
            format!("unknown ctl subcommand {other:?}"),
        )),
    }
}

fn cmd_start(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut req = ProvisionRequest {
        name: None,
        accelerator: None,
        high_mem: None,
        min_vram_mib: None,
        max_attempts: None,
        wait_for_capacity_secs: None,
        max_runtime_secs: None,
        idle_timeout_secs: None,
        max_spend_cu: None,
        min_balance_cu: None,
    };
    let mut yes = false;
    let mut wait = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => req.name = Some(next_val(args, &mut i, "--name")?.to_owned()),
            "--accelerator" | "--gpu" => {
                let raw = next_val(args, &mut i, "--accelerator")?;
                let acc = Accelerator::from_label(raw).ok_or_else(|| {
                    Error::invalid("--accelerator", format!("unknown accelerator {raw}"))
                })?;
                req.accelerator = Some(acc);
            }
            "--high-mem" => {
                req.high_mem = Some(true);
                i += 1;
            }
            "--min-vram-mib" => {
                let v = parse_u32_arg("--min-vram-mib", next_val(args, &mut i, "--min-vram-mib")?)?;
                req.min_vram_mib = Some(Some(v));
            }
            "--max-attempts" => {
                req.max_attempts = Some(parse_u32_arg(
                    "--max-attempts",
                    next_val(args, &mut i, "--max-attempts")?,
                )?);
            }
            "--max-wait-secs" | "--wait-for-capacity-secs" => {
                req.wait_for_capacity_secs = Some(parse_u64_arg(
                    "--max-wait-secs",
                    next_val(args, &mut i, "--max-wait-secs")?,
                )?);
            }
            "--max-runtime-secs" => {
                let v = parse_u64_arg(
                    "--max-runtime-secs",
                    next_val(args, &mut i, "--max-runtime-secs")?,
                )?;
                req.max_runtime_secs = Some(Some(v));
            }
            "--idle-timeout-secs" => {
                let v = parse_u64_arg(
                    "--idle-timeout-secs",
                    next_val(args, &mut i, "--idle-timeout-secs")?,
                )?;
                req.idle_timeout_secs = Some(Some(v));
            }
            "--max-spend-cu" => {
                let v = parse_f64_arg("--max-spend-cu", next_val(args, &mut i, "--max-spend-cu")?)?;
                req.max_spend_cu = Some(Some(v));
            }
            "--min-balance-cu" => {
                let v = parse_f64_arg(
                    "--min-balance-cu",
                    next_val(args, &mut i, "--min-balance-cu")?,
                )?;
                req.min_balance_cu = Some(Some(v));
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            "--wait" => {
                wait = true;
                i += 1;
            }
            other => return Err(Error::invalid("start", format!("unknown flag {other}"))),
        }
    }
    let ctx = coord.pin_action_context(None, None, None, None, false)?;
    if !yes {
        let mut preview = coord.preview_provision_in(&ctx, req)?;
        if let Some(obj) = preview.as_object_mut() {
            obj.insert(
                "hint".into(),
                Value::String("Re-run with --yes to allocate this runtime.".into()),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let job = coord.start_provision_in(ctx, req)?;
    if !wait {
        return Ok(json!({ "started": true, "job": job }));
    }
    let deadline = Instant::now() + Duration::from_secs(14_460);
    loop {
        let snap = coord.cached_snapshot().public_json(Instant::now());
        if let Some(current) = snap["provision_jobs"]
            .as_array()
            .and_then(|jobs| jobs.iter().find(|j| j["job_id"] == job.job_id))
        {
            if current["done"].as_bool() == Some(true) {
                if let Some(err) = current["error"].as_str() {
                    return Err(Error::new(ErrorKind::Other, err));
                }
                let _ = coord.refresh(true);
                let final_snap = coord.cached_snapshot().public_json(Instant::now());
                return Ok(json!({
                    "job": current,
                    "sessions": final_snap["sessions"],
                }));
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorKind::ExecTimeout,
                "timed out waiting for provisioning job to finish",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn cmd_stop(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut target: Option<String> = None;
    let mut account_id: Option<String> = None;
    let mut orphan = false;
    let mut yes = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--account" => account_id = Some(next_val(args, &mut i, "--account")?.to_owned()),
            "--orphan" => {
                orphan = true;
                i += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            s if s.starts_with('-') => {
                return Err(Error::invalid("stop", format!("unknown flag {s}")))
            }
            s => {
                if target.is_some() {
                    return Err(Error::invalid(
                        "stop",
                        "only one session/endpoint target is allowed",
                    ));
                }
                target = Some(s.to_owned());
                i += 1;
            }
        }
    }
    let target =
        target.ok_or_else(|| Error::invalid("stop", "missing session name or endpoint"))?;
    let cross = account_id.is_some();
    if !yes {
        let ctx = coord.pin_action_context_with_cross(
            (!orphan).then_some(target.as_str()),
            orphan.then_some(target.as_str()),
            account_id.as_deref(),
            None,
            true,
            cross,
        )?;
        let mut preview = if orphan {
            coord.preview_reap_orphan_in(&ctx, None, &target)?
        } else {
            coord.preview_stop_in(&ctx, &target)?
        };
        if let Some(obj) = preview.as_object_mut() {
            obj.insert("target".into(), Value::String(target));
            obj.insert("orphan".into(), Value::Bool(orphan));
            obj.insert(
                "hint".into(),
                Value::String("Re-run with --yes to stop this runtime.".into()),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context_with_cross(
        (!orphan).then_some(target.as_str()),
        orphan.then_some(target.as_str()),
        account_id.as_deref(),
        None,
        true,
        cross,
    )?;
    let res = if orphan {
        coord.reap_orphan_in(ctx, None, &target)?
    } else {
        coord.stop_session_in(ctx, &target)?
    };
    Ok(json!({
        "confirmed": res.confirmed,
        "ledger_warning": res.ledger_warning,
        "target": target,
        "orphan": orphan,
    }))
}

fn cmd_exec(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut session: Option<String> = None;
    let mut language = CodeLanguage::Python;
    let mut code: Option<String> = None;
    let mut file: Option<PathBuf> = None;
    let mut yes = false;
    let mut wait = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--python" => {
                language = CodeLanguage::Python;
                i += 1;
            }
            "--bash" => {
                language = CodeLanguage::Bash;
                i += 1;
            }
            "--code" => code = Some(next_val(args, &mut i, "--code")?.to_owned()),
            "--file" => file = Some(PathBuf::from(next_val(args, &mut i, "--file")?)),
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            "--wait" => {
                wait = true;
                i += 1;
            }
            s if s.starts_with('-') => {
                return Err(Error::invalid("exec", format!("unknown flag {s}")))
            }
            s => {
                if session.is_some() {
                    return Err(Error::invalid(
                        "exec",
                        "only one session argument is allowed",
                    ));
                }
                session = Some(s.to_owned());
                i += 1;
            }
        }
    }
    let session = session.ok_or_else(|| Error::invalid("exec", "missing session name"))?;
    let payload = match (code, file) {
        (Some(_), Some(_)) => {
            return Err(Error::invalid(
                "exec",
                "pass either --code or --file, not both",
            ))
        }
        (Some(c), None) => c,
        (None, Some(path)) => fs::read_to_string(&path).map_err(|e| {
            Error::new(
                ErrorKind::Io,
                format!("cannot read {}: {e}", path.display()),
            )
        })?,
        (None, None) => return Err(Error::invalid("exec", "pass --code TEXT or --file PATH")),
    };
    if !yes {
        let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
        let mut preview = coord.preview_code_exec_in(&ctx, &session, language, &payload)?;
        if let Some(obj) = preview.as_object_mut() {
            obj.insert(
                "hint".into(),
                Value::String("Re-run with --yes to run this code on the runtime.".into()),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
    let run = coord.start_code_exec_in(ctx, &session, language, payload)?;
    if !wait {
        return Ok(json!({ "started": true, "exec": run }));
    }
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        if let Some(current) = coord.get_code_exec(&run.exec_id) {
            if current.state != "running" {
                if current.state == "succeeded" {
                    return Ok(json!({ "exec": current }));
                }
                return Err(Error::new(
                    ErrorKind::CodeFailed,
                    current
                        .error
                        .unwrap_or_else(|| format!("code run ended with state {}", current.state)),
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorKind::ExecTimeout,
                "timed out waiting for detached code run",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn cmd_deploy(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut plugin_id: Option<String> = None;
    let mut session: Option<String> = None;
    let mut accelerator: Option<Accelerator> = None;
    let mut inputs: BTreeMap<String, Value> = BTreeMap::new();
    let mut stop_on_failure = false;
    let mut yes = false;
    let mut wait = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => session = Some(next_val(args, &mut i, "--session")?.to_owned()),
            "--accelerator" | "--gpu" => {
                let raw = next_val(args, &mut i, "--accelerator")?;
                let acc = Accelerator::from_label(raw).ok_or_else(|| {
                    Error::invalid("--accelerator", format!("unknown accelerator {raw}"))
                })?;
                accelerator = Some(acc);
            }
            "--input" => {
                let (k, v) = parse_input_kv(next_val(args, &mut i, "--input")?)?;
                inputs.insert(k, v);
            }
            "--stop-on-failure" => {
                stop_on_failure = true;
                i += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            "--wait" => {
                wait = true;
                i += 1;
            }
            s if s.starts_with('-') => {
                return Err(Error::invalid("deploy", format!("unknown flag {s}")))
            }
            s => {
                if plugin_id.is_some() {
                    return Err(Error::invalid(
                        "deploy",
                        "only one plugin_id argument is allowed",
                    ));
                }
                plugin_id = Some(s.to_owned());
                i += 1;
            }
        }
    }
    let plugin_id = plugin_id.ok_or_else(|| Error::invalid("deploy", "missing plugin_id"))?;
    if !yes {
        let ctx = coord.pin_action_context(session.as_deref(), None, None, None, false)?;
        let mut preview = coord.preview_deploy_in(
            &ctx,
            &plugin_id,
            session,
            accelerator,
            inputs,
            stop_on_failure,
        )?;
        if let Some(obj) = preview.as_object_mut() {
            obj.insert(
                "hint".into(),
                Value::String("Re-run with --yes to start this deployment.".into()),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context(session.as_deref(), None, None, None, false)?;
    let run = coord.deploy_plugin_in(
        ctx,
        &plugin_id,
        session,
        accelerator,
        inputs,
        stop_on_failure,
    )?;
    if !wait {
        return Ok(json!({ "started": true, "run": run }));
    }
    let deadline = Instant::now() + Duration::from_secs(3600);
    loop {
        let snap = coord.cached_snapshot().public_json(Instant::now());
        if let Some(current) = snap["plugin_runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|r| r["run_id"] == run.run_id))
        {
            if current["drive_consent_url"].as_str().is_some() {
                return Ok(json!({
                    "awaiting_drive_consent": true,
                    "run": current,
                    "hint": format!("Open drive_consent_url in your browser, allow access, then run: colab-mcp ctl confirm-drive {} --yes", run.session),
                }));
            }
            let st = current["state"].as_str().unwrap_or("");
            if matches!(st, "ready" | "succeeded") {
                return Ok(json!({ "run": current }));
            }
            if matches!(st, "failed" | "stopped" | "cancelled") {
                return Err(Error::new(
                    ErrorKind::Other,
                    current["message"]
                        .as_str()
                        .unwrap_or("plugin deployment did not succeed"),
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorKind::ExecTimeout,
                "timed out waiting for plugin deployment",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn cmd_confirm_drive(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut session: Option<String> = None;
    let mut yes = false;
    for arg in args {
        match arg.as_str() {
            "--yes" | "-y" => yes = true,
            s if s.starts_with('-') => {
                return Err(Error::invalid("confirm-drive", format!("unknown flag {s}")))
            }
            s => {
                if session.is_some() {
                    return Err(Error::invalid(
                        "confirm-drive",
                        "only one session argument is allowed",
                    ));
                }
                session = Some(s.to_owned());
            }
        }
    }
    let session = session.ok_or_else(|| Error::invalid("confirm-drive", "missing session name"))?;
    let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
    if !yes {
        return Ok(json!({
            "preview": true,
            "action": "confirm_drive",
            "session": session,
            "warning": "Everything running in this Colab runtime will be able to read and modify your Google Drive while mounted.",
            "hint": "Re-run with --yes after completing consent in your browser.",
        }));
    }
    coord.confirm_drive_access_in(&ctx, &session)?;
    Ok(json!({ "confirmed": true, "session": session }))
}

fn cmd_extend(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut session: Option<String> = None;
    let mut hours: Option<f64> = None;
    let mut force = false;
    let mut yes = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hours" => {
                hours = Some(parse_f64_arg(
                    "--hours",
                    next_val(args, &mut i, "--hours")?,
                )?)
            }
            "--force" => {
                force = true;
                i += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            s if s.starts_with('-') => {
                return Err(Error::invalid("extend", format!("unknown flag {s}")))
            }
            s => {
                if session.is_some() {
                    return Err(Error::invalid(
                        "extend",
                        "only one session argument is allowed",
                    ));
                }
                session = Some(s.to_owned());
                i += 1;
            }
        }
    }
    let session = session.ok_or_else(|| Error::invalid("extend", "missing session name"))?;
    if !yes {
        let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
        let mut preview = coord.preview_extend_in(&ctx, &session, hours, !force)?;
        if let Some(obj) = preview.as_object_mut() {
            obj.insert(
                "hint".into(),
                Value::String("Re-run with --yes to extend the VM watchdog.".into()),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
    let wd = coord.watchdog_action_checked(ctx, &session, "extend", hours, !force)?;
    Ok(json!({ "watchdog": wd, "session": session }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Host;
    use crate::util::PrivateDir;

    #[test]
    fn split_global_flags_extracts_mode_and_data_dir() {
        let raw: Vec<String> = [
            "start",
            "--mock",
            "--data-dir",
            "/tmp/test-colab",
            "--accelerator",
            "G4",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = split_global_flags(&raw).unwrap();
        assert_eq!(parsed.force_mock, Some(true));
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/tmp/test-colab")));
        assert_eq!(parsed.rest, vec!["start", "--accelerator", "G4"]);

        // Values of subcommand flags like --code or --file must NOT be misinterpreted as global flags.
        let code_args: Vec<String> = ["--mock", "exec", "s1", "--code", "--real"]
            .into_iter()
            .map(String::from)
            .collect();
        let parsed_code = split_global_flags(&code_args).unwrap();
        assert_eq!(parsed_code.force_mock, Some(true));
        assert_eq!(parsed_code.rest, vec!["exec", "s1", "--code", "--real"]);
    }

    #[test]
    fn ctl_preview_and_exec_work_in_mock_mode() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-test").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        let start_preview = run_ctl_with_coordinator(
            &args(&["start", "--accelerator", "A100", "--max-wait-secs", "900"]),
            &coord,
        )
        .unwrap();
        assert_eq!(start_preview["preview"], true);
        assert_eq!(start_preview["accelerator"], "A100");
        assert_eq!(start_preview["wait_for_capacity_secs"], 900);
        assert_eq!(start_preview["expected_rates"].as_array().unwrap().len(), 2);

        let exec_preview = run_ctl_with_coordinator(
            &args(&["exec", "c-g4-train", "--python", "--code", "print(42)"]),
            &coord,
        )
        .unwrap();
        assert_eq!(exec_preview["preview"], true);
        assert_eq!(exec_preview["language"], "python");

        let exec_done = run_ctl_with_coordinator(
            &args(&[
                "exec",
                "c-g4-train",
                "--python",
                "--code",
                "print(42)",
                "--yes",
                "--wait",
            ]),
            &coord,
        )
        .unwrap();
        assert_eq!(exec_done["exec"]["state"], "succeeded");
        assert_eq!(exec_done["exec"]["exit_code"], 0);

        let deploy_preview = run_ctl_with_coordinator(
            &args(&[
                "deploy",
                "notebook-job",
                "--input",
                "notebook=https://example.com/nb.ipynb",
            ]),
            &coord,
        )
        .unwrap();
        assert_eq!(deploy_preview["preview"], true);
        assert_eq!(deploy_preview["plugin_id"], "notebook-job");

        let stop_preview =
            run_ctl_with_coordinator(&args(&["stop", "c-g4-train"]), &coord).unwrap();
        assert_eq!(stop_preview["preview"], true);
        assert_eq!(stop_preview["account_id"], "adc-default");
        assert!(stop_preview["endpoint"].as_str().is_some());
        assert!(run_ctl_with_coordinator(&args(&["stop", "does-not-exist"]), &coord).is_err());

        let extend_err = run_ctl_with_coordinator(
            &args(&["extend", "c-g4-train", "--hours", "1", "--yes"]),
            &coord,
        )
        .unwrap_err();
        assert_eq!(extend_err.kind, ErrorKind::ExtensionNotDue);

        let extend_forced = run_ctl_with_coordinator(
            &args(&["extend", "c-g4-train", "--hours", "1", "--force", "--yes"]),
            &coord,
        )
        .unwrap();
        assert_eq!(extend_forced["watchdog"]["armed"], true);

        coord.shutdown();
    }
}
