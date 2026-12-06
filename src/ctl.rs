//! CLI controller (`colab-mcp ctl ...`) for direct terminal & agent-script automation.
//!
//! Mutating commands (`start`, `stop`, `exec`, `deploy`, `confirm-drive`, `extend`) follow a
//! two-step preview-before-act safety model: omitting `--yes` returns a strictly read-only JSON
//! preview (with expected hardware burn rates, target runtime/account, and security notices such
//! as Google Drive consent) without running background startup hooks or making any changes.
//! Passing `--yes` to `start`, `exec`, or `deploy` executes in the foreground until completion
//! (including in-process Google Drive consent prompting for `deploy`).

use crate::code_exec::CodeLanguage;
use crate::drive::CONSENT_WAIT;
use crate::error::{Error, ErrorKind, Result};
use crate::mcp::coordinator::{ColabCoordinator, ProvisionRequest};
use crate::settings::Accelerator;
use crate::util::shell_quote;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

/// Help text for `colab-mcp ctl`.
pub const CTL_USAGE: &str = "\
colab-mcp ctl <command> [options]

Global flags (before or after <command>):
  --data-dir DIR             State directory (default: ~/.local/share/colab-mcp)
  --mock | --real            Override backend mode

Execution model:
  Mutating commands default to a strictly read-only JSON preview.
  Passing --yes to start, exec, or deploy runs in the foreground until completion
  (long-lived background management belongs to `colab-mcp serve` / Colab Deck).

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
    --yes                    Execute in the foreground until provisioning finishes
    --wait                   Backward-compatible alias (foreground wait is default with --yes)
  stop <target> [opts]       Stop a named session or orphan endpoint (preview unless --yes)
    --account ID             Pin target account (supports cross-account stop)
    --endpoint EP            Pin resolved runtime endpoint (rejects if runtime changed)
    --orphan                 Treat <target> as an orphan endpoint ID
    --yes
  exec <session> [opts]      Run detached Python/Bash code in /content (preview unless --yes)
    --python | --bash
    --code TEXT | --file PATH
    --yes                    Execute in the foreground until the code run finishes
    --wait                   Backward-compatible alias (foreground wait is default with --yes)
  deploy <plugin-id> [opts]  Deploy a VM plugin (preview unless --yes)
    --session NAME
    --accelerator ACC
    --input KEY=VALUE        Repeatable; JSON values auto-parsed for numbers/bools
    --stop-on-failure
    --confirm-drive-stdin    Acknowledge reading Drive consent confirmation from stdin
    --yes                    Execute in the foreground until ready/terminal (prompts in-process for Drive consent)
    --wait                   Backward-compatible alias (foreground wait is default with --yes)
  confirm-drive <session>    Programmatic Drive consent helper (ctl deploy --yes confirms Drive in-process)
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
            | "--endpoint"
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

fn has_yes_flag(tail: &[String]) -> bool {
    let mut i = 0;
    while i < tail.len() {
        match tail[i].as_str() {
            "--" => break,
            "--yes" | "-y" => return true,
            flag if is_subcommand_value_flag(flag) => {
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    false
}

/// Returns `false` for `help` and strictly read-only preview calls (mutating subcommands without
/// `--yes`/`-y`), so the CLI can build a passive coordinator without startup `guard_tick()` or
/// background refresh side effects.
pub fn needs_active_coordinator(args: &[String]) -> bool {
    let rest = match split_global_flags(args) {
        Ok(parsed) => parsed.rest,
        Err(_) => return false,
    };
    let Some((sub, tail)) = rest.split_first() else {
        return false;
    };
    match sub.as_str() {
        "help" | "--help" | "-h" => false,
        "start" | "stop" | "exec" | "deploy" | "extend" | "confirm-drive" => has_yes_flag(tail),
        "status" | "sessions" | "doctor" | "plugins" => true,
        _ => false,
    }
}

/// Execute a `colab-mcp ctl` subcommand against an initialized coordinator and return JSON output.
pub fn run_ctl_with_coordinator(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut stderr = io::stderr();
    run_ctl_with_io(
        args,
        coord,
        Box::new(BufReader::new(io::stdin())),
        &mut stderr,
    )
}

/// Execute a `colab-mcp ctl` subcommand with injected stdin/prompt writers (for testing Drive consent).
pub fn run_ctl_with_io(
    args: &[String],
    coord: &Arc<ColabCoordinator>,
    input: Box<dyn BufRead + Send>,
    prompt_out: &mut dyn Write,
) -> Result<Value> {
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
        "deploy" => cmd_deploy(tail, coord, input, prompt_out),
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
                // Backward-compatible flag: --yes always waits in the foreground.
                i += 1;
            }
            "--no-wait" => {
                return Err(Error::invalid(
                    "--no-wait",
                    "ctl start --yes always waits in the foreground; use `colab-mcp serve` / Colab Deck for long-lived background management",
                ));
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
                Value::String(
                    "Re-run with --yes to allocate this runtime (runs in the foreground until completion)."
                        .into(),
                ),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let job = coord.start_provision_in(ctx, req)?;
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

fn home_default_data_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|home| PathBuf::from(home).join(".local/share/colab-mcp"))
}

fn env_default_data_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("COLAB_MCP_DATA_DIR") {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    home_default_data_dir()
}

fn effective_custom_data_dir(coord: &ColabCoordinator) -> Option<&Path> {
    let dir = coord.data_dir();
    let matches_home = home_default_data_dir().as_deref() == Some(dir);
    let matches_env = env_default_data_dir().as_deref() == Some(dir);
    (!(matches_home && matches_env)).then_some(dir)
}

fn format_stop_confirm_cmd(
    data_dir: Option<&Path>,
    backend_flag: Option<&str>,
    target: &str,
    orphan: bool,
    account: Option<&str>,
    endpoint: Option<&str>,
) -> String {
    let mut confirm_cmd = String::from("colab-mcp ctl");
    if let Some(dir) = data_dir {
        confirm_cmd.push_str(" --data-dir ");
        confirm_cmd.push_str(&shell_quote(&dir.to_string_lossy()));
    }
    if let Some(flag) = backend_flag {
        confirm_cmd.push(' ');
        confirm_cmd.push_str(flag);
    }
    confirm_cmd.push_str(" stop ");
    confirm_cmd.push_str(&shell_quote(target));
    if orphan {
        confirm_cmd.push_str(" --orphan");
    }
    if let Some(acc) = account {
        confirm_cmd.push_str(" --account ");
        confirm_cmd.push_str(&shell_quote(acc));
    }
    if let Some(ep) = endpoint {
        confirm_cmd.push_str(" --endpoint ");
        confirm_cmd.push_str(&shell_quote(ep));
    }
    confirm_cmd.push_str(" --yes");
    confirm_cmd
}

fn cmd_stop(args: &[String], coord: &Arc<ColabCoordinator>) -> Result<Value> {
    let mut target: Option<String> = None;
    let mut account_id: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut orphan = false;
    let mut yes = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--account" => account_id = Some(next_val(args, &mut i, "--account")?.to_owned()),
            "--endpoint" => endpoint = Some(next_val(args, &mut i, "--endpoint")?.to_owned()),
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
    if orphan {
        if let Some(ref ep) = endpoint {
            if ep != &target {
                return Err(Error::invalid(
                    "--endpoint",
                    format!("--endpoint {ep:?} does not match orphan target {target:?}"),
                ));
            }
        }
    }
    let resolved_endpoint = if orphan {
        Some(target.as_str())
    } else {
        endpoint.as_deref()
    };
    let cross = account_id.is_some();
    if !yes {
        let ctx = coord.pin_action_context_with_cross(
            (!orphan).then_some(target.as_str()),
            resolved_endpoint,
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
        let resolved_account = preview["account_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| account_id.clone());
        let resolved_ep = preview["endpoint"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| endpoint.clone())
            .or_else(|| orphan.then(|| target.clone()));
        let backend_flag =
            match coord.cached_snapshot().public_json(Instant::now())["backend_mode"].as_str() {
                Some("mock") => Some("--mock"),
                Some("real") => Some("--real"),
                _ => None,
            };
        let confirm_cmd = format_stop_confirm_cmd(
            effective_custom_data_dir(coord),
            backend_flag,
            &target,
            orphan,
            resolved_account.as_deref(),
            resolved_ep.as_deref(),
        );
        if let Some(obj) = preview.as_object_mut() {
            obj.insert("target".into(), Value::String(target));
            obj.insert("orphan".into(), Value::Bool(orphan));
            if let Some(acc) = resolved_account {
                obj.insert("account_id".into(), Value::String(acc));
            }
            if let Some(ep) = resolved_ep {
                obj.insert("endpoint".into(), Value::String(ep));
            }
            obj.insert(
                "hint".into(),
                Value::String(format!("Re-run with: {confirm_cmd}")),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context_with_cross(
        (!orphan).then_some(target.as_str()),
        resolved_endpoint,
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
                // Backward-compatible flag: --yes always waits in the foreground.
                i += 1;
            }
            "--no-wait" => {
                return Err(Error::invalid(
                    "--no-wait",
                    "ctl exec --yes always waits in the foreground; use `colab-mcp serve` / Colab Deck for long-lived background management",
                ));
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
                Value::String(
                    "Re-run with --yes to run this code on the runtime (runs in the foreground until completion)."
                        .into(),
                ),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context(Some(&session), None, None, None, false)?;
    let run = coord.start_code_exec_in(ctx, &session, language, payload)?;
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

const RUN_CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const DEPLOY_WAIT_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CancelRunStatus {
    state: String,
    message: Option<String>,
}

fn is_cancel_terminal_state(state: &str) -> bool {
    matches!(
        state,
        "cancelled" | "stopped" | "completed" | "succeeded" | "failed" | "cancel_failed"
    )
}

fn lookup_plugin_run_state(
    coord: &Arc<ColabCoordinator>,
    run_id: &str,
) -> Option<(String, Option<String>)> {
    let snap = coord.cached_snapshot().public_json(Instant::now());
    snap["plugin_runs"]
        .as_array()
        .and_then(|runs| runs.iter().find(|r| r["run_id"] == run_id))
        .map(|current| {
            let state = current["state"].as_str().unwrap_or("").to_owned();
            let message = current["message"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned);
            (state, message)
        })
}

fn format_wait_duration(d: Duration) -> String {
    if d >= Duration::from_secs(1) {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

fn wait_for_run_cancel_with<F>(
    run_id: &str,
    timeout: Duration,
    poll_interval: Duration,
    mut poll_state: F,
) -> Result<CancelRunStatus>
where
    F: FnMut() -> Option<(String, Option<String>)>,
{
    let deadline = Instant::now() + timeout;
    let mut last_state = String::from("unknown");
    loop {
        match poll_state() {
            Some((state, message)) => {
                if is_cancel_terminal_state(&state) {
                    return Ok(CancelRunStatus { state, message });
                }
                if !state.is_empty() {
                    last_state = state;
                }
            }
            None => {
                return Ok(CancelRunStatus {
                    state: "cancelled".to_owned(),
                    message: None,
                });
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(Error::new(
                ErrorKind::ExecTimeout,
                format!(
                    "cancellation of deployment run {run_id} did not reach a terminal state within {} (last state: {last_state}); stop is incomplete and the remote runtime may still be running",
                    format_wait_duration(timeout)
                ),
            ));
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        if !sleep_for.is_zero() {
            thread::sleep(sleep_for);
        }
    }
}

fn wait_for_run_cancel(coord: &Arc<ColabCoordinator>, run_id: &str) -> Result<CancelRunStatus> {
    wait_for_run_cancel_with(
        run_id,
        RUN_CANCEL_WAIT_TIMEOUT,
        Duration::from_millis(25),
        || lookup_plugin_run_state(coord, run_id),
    )
}

fn map_cancel_outcome(run_id: &str, status: CancelRunStatus, base_error: Error) -> Error {
    if status.state == "cancel_failed" {
        let detail = status
            .message
            .as_deref()
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        return Error::new(
            ErrorKind::Other,
            format!(
                "deployment cleanup failed for run {run_id} (state=cancel_failed{detail}); the remote runtime may still be running (trigger: {})",
                base_error.message
            ),
        );
    }
    base_error
}

fn cancel_run_and_finalize(
    coord: &Arc<ColabCoordinator>,
    run_id: &str,
    base_error: Error,
) -> Error {
    let _ = coord.cancel_run(run_id);
    match wait_for_run_cancel(coord, run_id) {
        Ok(status) => map_cancel_outcome(run_id, status, base_error),
        Err(incomplete_err) => incomplete_err,
    }
}

enum LineEvent {
    Line(String),
    Eof,
    Error(io::Error),
}

fn spawn_line_reader(mut input: Box<dyn BufRead + Send>) -> mpsc::Receiver<LineEvent> {
    let (tx, rx) = mpsc::channel();
    let tx_err = tx.clone();
    if let Err(err) = thread::Builder::new()
        .name("colab-ctl-stdin".into())
        .spawn(move || loop {
            let mut line = String::new();
            match input.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(LineEvent::Eof);
                    break;
                }
                Ok(_) => {
                    if tx.send(LineEvent::Line(line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(LineEvent::Error(err));
                    break;
                }
            }
        })
    {
        let _ = tx_err.send(LineEvent::Error(err));
    }
    rx
}

fn cmd_deploy(
    args: &[String],
    coord: &Arc<ColabCoordinator>,
    input: Box<dyn BufRead + Send>,
    prompt_out: &mut dyn Write,
) -> Result<Value> {
    cmd_deploy_with_timeouts(
        args,
        coord,
        input,
        prompt_out,
        DEPLOY_WAIT_TIMEOUT,
        CONSENT_WAIT,
    )
}

fn cmd_deploy_with_timeouts(
    args: &[String],
    coord: &Arc<ColabCoordinator>,
    input: Box<dyn BufRead + Send>,
    prompt_out: &mut dyn Write,
    deploy_timeout: Duration,
    consent_timeout: Duration,
) -> Result<Value> {
    let mut plugin_id: Option<String> = None;
    let mut session: Option<String> = None;
    let mut accelerator: Option<Accelerator> = None;
    let mut inputs: BTreeMap<String, Value> = BTreeMap::new();
    let mut stop_on_failure = false;
    let mut yes = false;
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
            "--confirm-drive-stdin" => {
                // Explicit opt-in flag acknowledging stdin Drive consent confirmation.
                i += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            "--wait" => {
                // Backward-compatible flag: --yes always waits in the foreground.
                i += 1;
            }
            "--no-wait" => {
                return Err(Error::invalid(
                    "--no-wait",
                    "ctl deploy --yes always waits in the foreground; use `colab-mcp serve` / Colab Deck for long-lived background management",
                ));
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
                Value::String(
                    "Re-run with --yes to run this deployment in the foreground until ready/terminal."
                        .into(),
                ),
            );
        }
        return Ok(preview);
    }
    let _ = coord.refresh(true);
    let ctx = coord.pin_action_context(session.as_deref(), None, None, None, false)?;
    let confirm_ctx = ctx.clone();
    let run = coord.deploy_plugin_in(
        ctx,
        &plugin_id,
        session,
        accelerator,
        inputs,
        stop_on_failure,
    )?;
    let mut input_opt = Some(input);
    let mut line_reader: Option<mpsc::Receiver<LineEvent>> = None;
    let mut last_confirmed_consent_url: Option<String> = None;
    let deploy_deadline = Instant::now() + deploy_timeout;
    loop {
        let snap = coord.cached_snapshot().public_json(Instant::now());
        if let Some(current) = snap["plugin_runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|r| r["run_id"] == run.run_id))
        {
            let st = current["state"].as_str().unwrap_or("");
            if matches!(st, "ready" | "succeeded" | "completed") {
                return Ok(json!({ "run": current }));
            }
            if st == "cancel_failed" {
                let detail = current["message"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default();
                return Err(Error::new(
                    ErrorKind::Other,
                    format!(
                        "deployment cleanup failed for run {} (state=cancel_failed{detail}); the remote runtime may still be running",
                        run.run_id
                    ),
                ));
            }
            if matches!(st, "failed" | "stopped" | "cancelled") {
                return Err(Error::new(
                    ErrorKind::Other,
                    current["message"]
                        .as_str()
                        .unwrap_or("plugin deployment did not succeed"),
                ));
            }
            if st == "running" {
                if let Some(url) = current["drive_consent_url"].as_str() {
                    if last_confirmed_consent_url.as_deref() != Some(url) {
                        let _ = writeln!(
                            prompt_out,
                            "Google Drive consent required for session {}.\nWarning: Everything running in this Colab runtime will be able to read and modify your Google Drive while mounted.\nOpen this URL in your browser and approve access:\n  {url}\nType 'yes' after completing consent (or 'no' to cancel; stdin also supported via --confirm-drive-stdin):",
                            run.session
                        );
                        let _ = prompt_out.flush();
                        let rx = line_reader.get_or_insert_with(|| {
                            spawn_line_reader(
                                input_opt
                                    .take()
                                    .expect("stdin reader initialized at most once"),
                            )
                        });
                        let consent_deadline =
                            (Instant::now() + consent_timeout).min(deploy_deadline);
                        loop {
                            let latest_snap = coord.cached_snapshot().public_json(Instant::now());
                            match latest_snap["plugin_runs"]
                                .as_array()
                                .and_then(|runs| runs.iter().find(|r| r["run_id"] == run.run_id))
                            {
                                Some(latest) => {
                                    let latest_state = latest["state"].as_str().unwrap_or("");
                                    if latest_state != "running"
                                        || latest["drive_consent_url"].as_str() != Some(url)
                                    {
                                        break;
                                    }
                                }
                                None => break,
                            }
                            let now = Instant::now();
                            if now >= consent_deadline {
                                let msg = if consent_deadline >= deploy_deadline {
                                    "timed out waiting for plugin deployment"
                                } else {
                                    "timed out waiting for Google Drive consent confirmation"
                                };
                                return Err(cancel_run_and_finalize(
                                    coord,
                                    &run.run_id,
                                    Error::new(ErrorKind::ExecTimeout, msg),
                                ));
                            }
                            let wait = Duration::from_millis(100)
                                .min(consent_deadline.saturating_duration_since(now));
                            match rx.recv_timeout(wait) {
                                Ok(LineEvent::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    return Err(cancel_run_and_finalize(
                                        coord,
                                        &run.run_id,
                                        Error::new(
                                            ErrorKind::Cancelled,
                                            "Google Drive consent prompt reached EOF; deployment cancelled",
                                        ),
                                    ));
                                }
                                Ok(LineEvent::Line(line)) => {
                                    let answer = line.trim().to_ascii_lowercase();
                                    if matches!(answer.as_str(), "yes" | "y") {
                                        if let Err(err) = coord
                                            .confirm_drive_access_in(&confirm_ctx, &run.session)
                                        {
                                            return Err(cancel_run_and_finalize(
                                                coord,
                                                &run.run_id,
                                                err,
                                            ));
                                        }
                                        last_confirmed_consent_url = Some(url.to_owned());
                                        break;
                                    }
                                    if matches!(answer.as_str(), "no" | "n" | "cancel") {
                                        return Err(cancel_run_and_finalize(
                                            coord,
                                            &run.run_id,
                                            Error::new(
                                                ErrorKind::Cancelled,
                                                "Google Drive consent declined; deployment cancelled",
                                            ),
                                        ));
                                    }
                                    let _ = writeln!(
                                        prompt_out,
                                        "Please enter 'yes' to confirm Google Drive consent or 'no' to cancel:"
                                    );
                                    let _ = prompt_out.flush();
                                }
                                Ok(LineEvent::Error(err)) => {
                                    return Err(cancel_run_and_finalize(
                                        coord,
                                        &run.run_id,
                                        Error::new(
                                            ErrorKind::Io,
                                            format!(
                                                "failed reading Google Drive consent confirmation: {err}"
                                            ),
                                        ),
                                    ));
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                            }
                        }
                        continue;
                    }
                } else {
                    last_confirmed_consent_url = None;
                }
            }
        }
        if Instant::now() >= deploy_deadline {
            return Err(cancel_run_and_finalize(
                coord,
                &run.run_id,
                Error::new(
                    ErrorKind::ExecTimeout,
                    "timed out waiting for plugin deployment",
                ),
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
            "hint": "Google Drive consent is confirmed interactively in-process during `colab-mcp ctl deploy --yes`. Standalone `ctl confirm-drive --yes` only applies to an active in-process coordinator.",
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
    use crate::accounts::ADC_ACCOUNT_ID;
    use crate::host::Host;
    use crate::sessions::{
        LedgerData, PendingStop, SessionLedger, SpendMeterState, StopReason, TrackedSession,
    };
    use crate::settings::{GuardPolicy, SettingsPatch};
    use crate::util::PrivateDir;
    use std::io::{Cursor, Read};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn str_args(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn split_global_flags_extracts_mode_and_data_dir() {
        let raw = str_args(&[
            "start",
            "--mock",
            "--data-dir",
            "/tmp/test-colab",
            "--accelerator",
            "G4",
        ]);
        let parsed = split_global_flags(&raw).unwrap();
        assert_eq!(parsed.force_mock, Some(true));
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/tmp/test-colab")));
        assert_eq!(parsed.rest, vec!["start", "--accelerator", "G4"]);

        // Values of subcommand flags like --code, --file, or --endpoint must NOT be misinterpreted as global flags.
        let code_args = str_args(&["--mock", "exec", "s1", "--code", "--real"]);
        let parsed_code = split_global_flags(&code_args).unwrap();
        assert_eq!(parsed_code.force_mock, Some(true));
        assert_eq!(parsed_code.rest, vec!["exec", "s1", "--code", "--real"]);

        let ep_args = str_args(&["stop", "s1", "--endpoint", "--mock", "--real"]);
        let parsed_ep = split_global_flags(&ep_args).unwrap();
        assert_eq!(parsed_ep.force_mock, Some(false));
        assert_eq!(parsed_ep.rest, vec!["stop", "s1", "--endpoint", "--mock"]);
    }

    #[test]
    fn needs_active_coordinator_classifies_previews_help_and_active_commands() {
        // Help & empty args: passive
        assert!(!needs_active_coordinator(&str_args(&[])));
        assert!(!needs_active_coordinator(&str_args(&["help"])));
        assert!(!needs_active_coordinator(&str_args(&["--help"])));
        assert!(!needs_active_coordinator(&str_args(&["-h"])));
        assert!(!needs_active_coordinator(&str_args(&["--mock", "help"])));

        // All mutating previews without --yes/-y: passive
        assert!(!needs_active_coordinator(&str_args(&["start"])));
        assert!(!needs_active_coordinator(&str_args(&[
            "start",
            "--accelerator",
            "G4"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "start", "--name", "--yes"
        ])));
        assert!(!needs_active_coordinator(&str_args(&["stop", "s1"])));
        assert!(!needs_active_coordinator(&str_args(&[
            "stop",
            "s1",
            "--account",
            "adc-default",
            "--endpoint",
            "m-ep-1"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "exec", "s1", "--code", "print(1)"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "exec", "s1", "--code", "--yes"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "deploy",
            "notebook-job"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "extend", "s1", "--hours", "1"
        ])));
        assert!(!needs_active_coordinator(&str_args(&[
            "confirm-drive",
            "s1"
        ])));

        // Mutating commands with --yes / -y: active
        assert!(needs_active_coordinator(&str_args(&["start", "--yes"])));
        assert!(needs_active_coordinator(&str_args(&["start", "-y"])));
        assert!(needs_active_coordinator(&str_args(&[
            "stop", "s1", "--yes"
        ])));
        assert!(needs_active_coordinator(&str_args(&[
            "exec", "s1", "--code", "print(1)", "--yes"
        ])));
        assert!(needs_active_coordinator(&str_args(&[
            "deploy",
            "notebook-job",
            "-y"
        ])));
        assert!(needs_active_coordinator(&str_args(&[
            "extend", "s1", "--yes"
        ])));
        assert!(needs_active_coordinator(&str_args(&[
            "confirm-drive",
            "s1",
            "--yes"
        ])));

        // Live inspection commands: active
        assert!(needs_active_coordinator(&str_args(&["status"])));
        assert!(needs_active_coordinator(&str_args(&["sessions"])));
        assert!(needs_active_coordinator(&str_args(&["doctor"])));
        assert!(needs_active_coordinator(&str_args(&["plugins"])));
        assert!(needs_active_coordinator(&str_args(&[
            "plugins", "--reload"
        ])));
    }

    #[test]
    fn passive_coordinator_does_not_fire_guard_tick_on_startup() {
        // 1. Mock mode passive coordinator does not launch startup refresh / guard_tick
        let mock_tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-passive-mock").unwrap();
        let passive_mock = ColabCoordinator::with_host_options(
            mock_tmp.path().to_owned(),
            Some(true),
            Host::denied(),
            None,
            false,
        );
        thread::sleep(Duration::from_millis(80));
        let snap = passive_mock.cached_snapshot().public_json(Instant::now());
        assert_eq!(snap["sessions"].as_array().unwrap().len(), 0);
        // Preview still succeeds cleanly on passive coordinator
        let preview =
            run_ctl_with_coordinator(&str_args(&["start", "--accelerator", "G4"]), &passive_mock)
                .unwrap();
        assert_eq!(preview["preview"], true);
        passive_mock.shutdown();

        // 2. Real mode passive coordinator with a due PendingStop in ledger.json does NOT retry or touch ledger
        let real_tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-passive-real").unwrap();
        let ledger_store = SessionLedger::new(real_tmp.path());
        let mut ledger = LedgerData::default();
        ledger.sessions.push(TrackedSession {
            name: "s-pending".into(),
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: Some("m-pending-ep".into()),
            generation: 1,
            allocation: None,
            is_orphan: false,
            hardware: Some("G4".into()),
            accelerator: Accelerator::G4,
            high_mem: false,
            gpu: None,
            vram_mib: None,
            region: None,
            drive_connected_at: None,
            policy: GuardPolicy::default(),
            spend: SpendMeterState::new(100),
            watchdog: None,
            stopped: None,
            pending_stop: Some(PendingStop {
                reason: StopReason::User,
                attempts: 0,
                retry_at_epoch: 1,
                last_error: None,
            }),
            measured_rate_cu_per_hour: None,
            below_spec: false,
        });
        ledger_store.save(&ledger).unwrap();

        let passive_real = ColabCoordinator::with_host_options(
            real_tmp.path().to_owned(),
            Some(false),
            Host::denied(),
            None,
            false,
        );
        thread::sleep(Duration::from_millis(80));
        let reloaded = ledger_store.load().unwrap();
        let pending = reloaded.sessions[0].pending_stop.as_ref().unwrap();
        assert_eq!(pending.attempts, 0);
        assert!(pending.last_error.is_none());
        let real_snap = passive_real.cached_snapshot().public_json(Instant::now());
        assert!(real_snap["last_error"].is_null());
        passive_real.shutdown();
    }

    #[test]
    fn ctl_start_and_exec_yes_wait_in_foreground_without_wait_flag() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-fg-test").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord
            .update_settings(SettingsPatch {
                max_concurrent_sessions: Some(4),
                ..SettingsPatch::default()
            })
            .unwrap();

        // --no-wait is explicitly rejected on start, exec, and deploy
        for bad in [
            &["start", "--yes", "--no-wait"][..],
            &[
                "exec",
                "c-g4-train",
                "--code",
                "print(1)",
                "--yes",
                "--no-wait",
            ][..],
            &["deploy", "notebook-job", "--yes", "--no-wait"][..],
        ] {
            let err = run_ctl_with_coordinator(&str_args(bad), &coord).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput);
            assert!(err.message.contains("foreground"));
        }

        // ctl start --yes waits automatically without --wait and returns terminal job + sessions
        let started = run_ctl_with_coordinator(
            &str_args(&[
                "start",
                "--name",
                "c-fg-new",
                "--accelerator",
                "T4",
                "--yes",
            ]),
            &coord,
        )
        .unwrap();
        assert!(started.get("started").is_none());
        assert_eq!(started["job"]["done"], true);
        assert!(started["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["display_name"] == "c-fg-new"));

        // ctl exec --yes waits automatically without --wait and returns terminal result
        let exec_done = run_ctl_with_coordinator(
            &str_args(&[
                "exec",
                "c-g4-train",
                "--python",
                "--code",
                "print(42)",
                "--yes",
            ]),
            &coord,
        )
        .unwrap();
        assert!(exec_done.get("started").is_none());
        assert_eq!(exec_done["exec"]["state"], "succeeded");
        assert_eq!(exec_done["exec"]["exit_code"], 0);

        coord.shutdown();
    }

    #[test]
    fn ctl_stop_pins_account_and_endpoint() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-stop-pin").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());

        let preview = run_ctl_with_coordinator(&str_args(&["stop", "c-g4-train"]), &coord).unwrap();
        assert_eq!(preview["preview"], true);
        let account = preview["account_id"].as_str().unwrap().to_owned();
        let endpoint = preview["endpoint"].as_str().unwrap().to_owned();
        assert_eq!(account, ADC_ACCOUNT_ID);
        let hint = preview["hint"].as_str().unwrap();
        assert!(hint.contains(&format!("--account {account}")));
        assert!(hint.contains(&format!("--endpoint {endpoint}")));
        assert!(hint.contains("--yes"));

        // Mismatched endpoint MUST be rejected on confirmed stop
        let wrong_err = run_ctl_with_coordinator(
            &str_args(&[
                "stop",
                "c-g4-train",
                "--account",
                &account,
                "--endpoint",
                "m-wrong-endpoint-id",
                "--yes",
            ]),
            &coord,
        )
        .unwrap_err();
        assert_eq!(wrong_err.kind, ErrorKind::SessionGone);

        // Matching account + endpoint succeeds
        let stopped = run_ctl_with_coordinator(
            &str_args(&[
                "stop",
                "c-g4-train",
                "--account",
                &account,
                "--endpoint",
                &endpoint,
                "--yes",
            ]),
            &coord,
        )
        .unwrap();
        assert_eq!(stopped["confirmed"], true);

        coord.shutdown();
    }

    #[test]
    fn ctl_deploy_yes_handles_in_process_drive_consent_and_cancels_on_eof() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-drive-deploy").unwrap();
        let plugin_dir = tmp.path().join("plugins").join("drive-demo");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("plugin.toml"),
            r#"
api = 1
id = "drive-demo"
version = "1.0.0"
needs = ["drive"]

[name]
en = "Drive Demo"

[provision]
accelerator = "G4"

[run]
script = "worker.py"
"#,
        )
        .unwrap();
        fs::write(plugin_dir.join("worker.py"), "print('ok')\n").unwrap();

        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();

        // 1. In-process confirmation via stdin "yes\n" reaches ready
        let mut prompt_buf = Vec::new();
        let res = run_ctl_with_io(
            &str_args(&["deploy", "drive-demo", "--session", "c-g4-train", "--yes"]),
            &coord,
            Box::new(Cursor::new(b"yes\n".to_vec())),
            &mut prompt_buf,
        )
        .unwrap();
        assert_eq!(res["run"]["state"], "ready");
        let prompt_text = String::from_utf8(prompt_buf).unwrap();
        assert!(prompt_text.contains("mock-colab-drive-consent"));
        assert!(prompt_text.contains("Google Drive"));

        // Cancel the ready run so we can deploy again cleanly on the same session
        let run_id = res["run"]["run_id"].as_str().unwrap();
        assert!(coord.cancel_run(run_id));
        let cancel_status = wait_for_run_cancel(&coord, run_id).unwrap();
        assert_eq!(cancel_status.state, "cancelled");

        // 2. EOF on stdin fails loudly and cancels the deployment cleanly
        let mut prompt_eof = Vec::new();
        let err_eof = run_ctl_with_io(
            &str_args(&["deploy", "drive-demo", "--session", "c-g4-train", "--yes"]),
            &coord,
            Box::new(Cursor::new(Vec::<u8>::new())),
            &mut prompt_eof,
        )
        .unwrap_err();
        assert_eq!(err_eof.kind, ErrorKind::Cancelled);
        assert!(err_eof.message.contains("EOF"));
        let snap = coord.cached_snapshot().public_json(Instant::now());
        let runs = snap["plugin_runs"].as_array().unwrap();
        assert!(runs
            .iter()
            .all(|r| r["state"] != "running" && r["state"] != "ready"));

        // 3. Explicit "no\n" decline also fails loudly and cancels cleanly
        let mut prompt_no = Vec::new();
        let err_no = run_ctl_with_io(
            &str_args(&["deploy", "drive-demo", "--session", "c-g4-train", "--yes"]),
            &coord,
            Box::new(Cursor::new(b"no\n".to_vec())),
            &mut prompt_no,
        )
        .unwrap_err();
        assert_eq!(err_no.kind, ErrorKind::Cancelled);
        assert!(err_no.message.contains("declined"));

        coord.shutdown();
    }

    #[test]
    fn ctl_stop_hint_preserves_custom_data_dir_quoting_and_backend_mode() {
        // Direct POSIX shell quoting checks
        assert_eq!(shell_quote("c-g4-train"), "c-g4-train");
        assert_eq!(shell_quote("/tmp/colab-state"), "/tmp/colab-state");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("/tmp/my dir"), "'/tmp/my dir'");
        assert_eq!(shell_quote("/tmp/it's a dir"), "'/tmp/it'\"'\"'s a dir'");
        assert_eq!(shell_quote("$(whoami)"), "'$(whoami)'");
        assert_eq!(shell_quote("[?]"), "'[?]'");
        assert_eq!(shell_quote("~root"), "'~root'");

        // Helper formatting checks
        let cmd_default = format_stop_confirm_cmd(
            None,
            Some("--real"),
            "s1",
            false,
            Some("adc-default"),
            Some("ep-1"),
        );
        assert_eq!(
            cmd_default,
            "colab-mcp ctl --real stop s1 --account adc-default --endpoint ep-1 --yes"
        );
        let cmd_quoted = format_stop_confirm_cmd(
            Some(Path::new("/tmp/my 'quoted' dir")),
            Some("--mock"),
            "[?]",
            true,
            Some("acct '1'"),
            Some("ep $(bad)"),
        );
        assert_eq!(
            cmd_quoted,
            "colab-mcp ctl --data-dir '/tmp/my '\"'\"'quoted'\"'\"' dir' --mock stop '[?]' --orphan --account 'acct '\"'\"'1'\"'\"'' --endpoint 'ep $(bad)' --yes"
        );

        // End-to-end mock mode preview with custom data_dir containing spaces & single quotes
        let tmp_root = PrivateDir::new(&std::env::temp_dir(), "ctl-stop-quote").unwrap();
        let mock_dir = tmp_root.path().join("mock 'quoted' dir");
        fs::create_dir_all(&mock_dir).unwrap();
        let mock_coord = ColabCoordinator::with_host_options(
            mock_dir.clone(),
            Some(true),
            Host::denied(),
            None,
            false,
        );
        let mock_preview =
            run_ctl_with_coordinator(&str_args(&["stop", "c-g4-train"]), &mock_coord).unwrap();
        let mock_hint = mock_preview["hint"].as_str().unwrap();
        let expected_mock_dir = shell_quote(&mock_dir.to_string_lossy());
        assert!(
            mock_hint.contains(&format!("--data-dir {expected_mock_dir}")),
            "mock hint missing quoted --data-dir: {mock_hint}"
        );
        assert!(
            mock_hint.contains(" --mock stop c-g4-train "),
            "mock hint missing --mock override: {mock_hint}"
        );
        assert!(mock_hint.contains("--yes"));
        mock_coord.shutdown();

        // End-to-end real mode preview (via passive PendingStop in ledger.json) preserves --real and quoted --data-dir
        let real_dir = tmp_root.path().join("real 'quoted' dir");
        fs::create_dir_all(&real_dir).unwrap();
        let ledger_store = SessionLedger::new(&real_dir);
        let mut ledger = LedgerData::default();
        ledger.sessions.push(TrackedSession {
            name: "s-pending".into(),
            account_id: ADC_ACCOUNT_ID.into(),
            endpoint: Some("m-pending-ep".into()),
            generation: 1,
            allocation: None,
            is_orphan: false,
            hardware: Some("G4".into()),
            accelerator: Accelerator::G4,
            high_mem: false,
            gpu: None,
            vram_mib: None,
            region: None,
            drive_connected_at: None,
            policy: GuardPolicy::default(),
            spend: SpendMeterState::new(100),
            watchdog: None,
            stopped: None,
            pending_stop: Some(PendingStop {
                reason: StopReason::User,
                attempts: 0,
                retry_at_epoch: 1,
                last_error: None,
            }),
            measured_rate_cu_per_hour: None,
            below_spec: false,
        });
        ledger_store.save(&ledger).unwrap();
        let real_coord = ColabCoordinator::with_host_options(
            real_dir.clone(),
            Some(false),
            Host::denied(),
            None,
            false,
        );
        let real_preview =
            run_ctl_with_coordinator(&str_args(&["stop", "s-pending"]), &real_coord).unwrap();
        let real_hint = real_preview["hint"].as_str().unwrap();
        let expected_real_dir = shell_quote(&real_dir.to_string_lossy());
        assert!(
            real_hint.contains(&format!("--data-dir {expected_real_dir}")),
            "real hint missing quoted --data-dir: {real_hint}"
        );
        assert!(
            real_hint.contains(" --real stop s-pending "),
            "real hint missing --real override: {real_hint}"
        );
        assert!(real_hint.contains("--account adc-default"));
        assert!(real_hint.contains("--endpoint m-pending-ep"));
        assert!(real_hint.contains("--yes"));
        real_coord.shutdown();
    }

    #[test]
    fn wait_for_run_cancel_handles_slow_cleanup_cancel_failed_and_incomplete() {
        // 1. Slow cleanup: stays in "cancelling" across multiple polls before reaching "cancelled"
        let mut polls = 0usize;
        let status = wait_for_run_cancel_with(
            "run-slow",
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                polls += 1;
                if polls < 5 {
                    Some(("cancelling".to_owned(), Some("Stopping…".to_owned())))
                } else {
                    Some(("cancelled".to_owned(), Some("Cancelled".to_owned())))
                }
            },
        )
        .unwrap();
        assert_eq!(polls, 5);
        assert_eq!(status.state, "cancelled");
        let base_err = Error::new(
            ErrorKind::Cancelled,
            "Google Drive consent declined; deployment cancelled",
        );
        let mapped_ok = map_cancel_outcome("run-slow", status, base_err.clone());
        assert_eq!(mapped_ok, base_err);

        // 2. Terminal "completed" and "failed" states return promptly
        for terminal in ["completed", "failed"] {
            let st = wait_for_run_cancel_with(
                "run-term",
                Duration::from_millis(100),
                Duration::from_millis(5),
                || Some((terminal.to_owned(), None)),
            )
            .unwrap();
            assert_eq!(st.state, terminal);
        }

        // 3. "cancel_failed" surfaces a clear cleanup-failure error instead of generic cancelled
        let mut cf_polls = 0usize;
        let cf_status = wait_for_run_cancel_with(
            "run-cf",
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                cf_polls += 1;
                if cf_polls < 3 {
                    Some(("cancelling".to_owned(), None))
                } else {
                    Some((
                        "cancel_failed".to_owned(),
                        Some("remote stop failed: ssh timeout".to_owned()),
                    ))
                }
            },
        )
        .unwrap();
        assert_eq!(cf_status.state, "cancel_failed");
        let cf_err = map_cancel_outcome("run-cf", cf_status, base_err);
        assert_ne!(cf_err.kind, ErrorKind::Cancelled);
        assert!(cf_err.message.contains("run-cf"));
        assert!(cf_err.message.contains("cancel_failed"));
        assert!(cf_err.message.contains("remote stop failed: ssh timeout"));
        assert!(cf_err.message.contains("still be running"));

        // 4. Incomplete stop: never reaches a terminal state before upper bound -> explicit error with run_id
        let inc_err = wait_for_run_cancel_with(
            "run-stuck",
            Duration::from_millis(40),
            Duration::from_millis(10),
            || Some(("cancelling".to_owned(), Some("Stopping…".to_owned()))),
        )
        .unwrap_err();
        assert_eq!(inc_err.kind, ErrorKind::ExecTimeout);
        assert!(inc_err.message.contains("run-stuck"));
        assert!(inc_err.message.contains("cancelling"));
        assert!(inc_err.message.contains("incomplete"));
        assert!(inc_err.message.contains("still be running"));
    }

    struct BlockingPipeReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl BlockingPipeReader {
        fn pair() -> (mpsc::Sender<Vec<u8>>, Self) {
            let (tx, rx) = mpsc::channel();
            (
                tx,
                Self {
                    rx,
                    buf: Vec::new(),
                    pos: 0,
                },
            )
        }
    }

    impl Read for BlockingPipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for BlockingPipeReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            while self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(&[]),
                }
            }
            Ok(&self.buf[self.pos..])
        }

        fn consume(&mut self, amt: usize) {
            self.pos = (self.pos + amt).min(self.buf.len());
        }
    }

    struct PromptSignalWriter {
        buf: Vec<u8>,
        prompted: Arc<AtomicBool>,
    }

    impl Write for PromptSignalWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.prompted.store(true, Ordering::Release);
            Ok(())
        }
    }

    fn write_drive_demo_plugin(root: &Path) {
        let plugin_dir = root.join("plugins").join("drive-demo");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("plugin.toml"),
            r#"
api = 1
id = "drive-demo"
version = "1.0.0"
needs = ["drive"]

[name]
en = "Drive Demo"

[provision]
accelerator = "G4"

[run]
script = "worker.py"
"#,
        )
        .unwrap();
        fs::write(plugin_dir.join("worker.py"), "print('ok')\n").unwrap();
    }

    #[test]
    fn ctl_deploy_drive_consent_does_not_hang_on_silent_open_stdin() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-drive-nonblock").unwrap();
        write_drive_demo_plugin(tmp.path());
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();

        // 1. Open stdin pipe never sends input; external confirmation finishes the run promptly
        {
            let (_keep_stdin_open, reader) = BlockingPipeReader::pair();
            let prompted = Arc::new(AtomicBool::new(false));
            let mut prompt_out = PromptSignalWriter {
                buf: Vec::new(),
                prompted: prompted.clone(),
            };
            let coord_bg = coord.clone();
            let prompted_bg = prompted.clone();
            let helper = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !prompted_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    prompted_bg.load(Ordering::Acquire),
                    "expected consent prompt to be written"
                );
                thread::sleep(Duration::from_millis(30));
                let ctx = coord_bg
                    .pin_action_context(Some("c-g4-train"), None, None, None, false)
                    .unwrap();
                coord_bg
                    .confirm_drive_access_in(&ctx, "c-g4-train")
                    .unwrap();
            });
            let started = Instant::now();
            let res = cmd_deploy_with_timeouts(
                &str_args(&["drive-demo", "--session", "c-g4-train", "--yes"]),
                &coord,
                Box::new(reader),
                &mut prompt_out,
                Duration::from_secs(10),
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "deploy hung despite external Drive confirmation"
            );
            assert_eq!(res["run"]["state"], "ready");
            helper.join().unwrap();
            let run_id = res["run"]["run_id"].as_str().unwrap();
            assert!(coord.cancel_run(run_id));
            assert_eq!(
                wait_for_run_cancel(&coord, run_id).unwrap().state,
                "cancelled"
            );
        }

        // 2. Open stdin pipe never sends input; external run cancellation exits promptly
        {
            let (_keep_stdin_open, reader) = BlockingPipeReader::pair();
            let prompted = Arc::new(AtomicBool::new(false));
            let mut prompt_out = PromptSignalWriter {
                buf: Vec::new(),
                prompted: prompted.clone(),
            };
            let coord_bg = coord.clone();
            let prompted_bg = prompted.clone();
            let helper = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !prompted_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    prompted_bg.load(Ordering::Acquire),
                    "expected consent prompt to be written"
                );
                thread::sleep(Duration::from_millis(30));
                let snap = coord_bg.cached_snapshot().public_json(Instant::now());
                let active_id = snap["plugin_runs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["state"] == "running")
                    .and_then(|r| r["run_id"].as_str())
                    .unwrap()
                    .to_owned();
                assert!(coord_bg.cancel_run(&active_id));
            });
            let started = Instant::now();
            let err = cmd_deploy_with_timeouts(
                &str_args(&["drive-demo", "--session", "c-g4-train", "--yes"]),
                &coord,
                Box::new(reader),
                &mut prompt_out,
                Duration::from_secs(10),
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "deploy hung despite external cancellation"
            );
            assert_eq!(err.kind, ErrorKind::Other);
            helper.join().unwrap();
        }

        // 3. Open stdin pipe never sends input; consent deadline expires, cancels run, and waits for terminal cleanup
        {
            let (_keep_stdin_open, reader) = BlockingPipeReader::pair();
            let mut prompt_buf = Vec::new();
            let started = Instant::now();
            let err = cmd_deploy_with_timeouts(
                &str_args(&["drive-demo", "--session", "c-g4-train", "--yes"]),
                &coord,
                Box::new(reader),
                &mut prompt_buf,
                Duration::from_secs(10),
                Duration::from_millis(250),
            )
            .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "deploy hung past consent deadline"
            );
            assert_eq!(err.kind, ErrorKind::ExecTimeout);
            assert!(err.message.contains("Drive consent"));
            let snap = coord.cached_snapshot().public_json(Instant::now());
            let runs = snap["plugin_runs"].as_array().unwrap();
            assert!(runs.iter().all(|r| !matches!(
                r["state"].as_str().unwrap_or(""),
                "running" | "cancelling" | "ready"
            )));
        }

        coord.shutdown();
    }

    #[test]
    fn ctl_preview_and_exec_work_in_mock_mode() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "ctl-test").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());

        let start_preview = run_ctl_with_coordinator(
            &str_args(&["start", "--accelerator", "A100", "--max-wait-secs", "900"]),
            &coord,
        )
        .unwrap();
        assert_eq!(start_preview["preview"], true);
        assert_eq!(start_preview["accelerator"], "A100");
        assert_eq!(start_preview["wait_for_capacity_secs"], 900);
        assert_eq!(start_preview["expected_rates"].as_array().unwrap().len(), 2);

        let exec_preview = run_ctl_with_coordinator(
            &str_args(&["exec", "c-g4-train", "--python", "--code", "print(42)"]),
            &coord,
        )
        .unwrap();
        assert_eq!(exec_preview["preview"], true);
        assert_eq!(exec_preview["language"], "python");

        let exec_done = run_ctl_with_coordinator(
            &str_args(&[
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
            &str_args(&[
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
            run_ctl_with_coordinator(&str_args(&["stop", "c-g4-train"]), &coord).unwrap();
        assert_eq!(stop_preview["preview"], true);
        assert_eq!(stop_preview["account_id"], "adc-default");
        assert!(stop_preview["endpoint"].as_str().is_some());
        assert!(run_ctl_with_coordinator(&str_args(&["stop", "does-not-exist"]), &coord).is_err());

        let extend_err = run_ctl_with_coordinator(
            &str_args(&["extend", "c-g4-train", "--hours", "1", "--yes"]),
            &coord,
        )
        .unwrap_err();
        assert_eq!(extend_err.kind, ErrorKind::ExtensionNotDue);

        let extend_forced = run_ctl_with_coordinator(
            &str_args(&["extend", "c-g4-train", "--hours", "1", "--force", "--yes"]),
            &coord,
        )
        .unwrap();
        assert_eq!(extend_forced["watchdog"]["armed"], true);

        coord.shutdown();
    }
}
