//! MCP Apps static resource loader and model/app tool registry.
//!
//! Model-visible tools stay lean and semantic; high-frequency polling, account, settings,
//! watchdog, and plugin management tools are strictly hidden from the model with
//! `_meta.ui.visibility: ["app"]`.

use crate::accounts::AccountProfile;
use crate::code_exec::CodeLanguage;
use crate::error::{Error, Result as ColabResult};
use crate::mcp::coordinator::{AccountContext, ColabCoordinator, ProvisionRequest, StopResult};
pub use crate::mcp::html::{
    list_resources_json, read_resource_json, serialize_boot_json, CompiledTemplate, HtmlLoader,
    APP_MIME, APP_URI, MAX_SSR_HTML_BYTES,
};
pub use crate::mcp::schemas::{list_tools_json, tool_allowed, validate_arguments};
use crate::settings::{Accelerator, AuthMode, BackendMode, SettingsPatch};
use crate::util::now_secs;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub const SERVER_NAME: &str = "colab-mcp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn ok_result(text: String, structured: Value) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    });
    result["structuredContent"] = structured;
    result
}

pub(crate) fn err_result(msg: impl Into<String>) -> Value {
    let err = Error::new(crate::error::ErrorKind::Other, msg.into());
    err_from(&err)
}

pub(crate) fn err_from(error: &Error) -> Value {
    let m = error.message.clone();
    json!({
        "content": [{ "type": "text", "text": m }],
        "structuredContent": {
            "error": m,
            "kind": error.ui_kind(),
            "localized": error.localized_json(),
        },
        "isError": true
    })
}

fn parse_acc(v: Option<&Value>) -> Option<Accelerator> {
    v.and_then(|x| x.as_str()).and_then(Accelerator::from_label)
}

fn stop_result(
    result: ColabResult<StopResult>,
    verb: &str,
    target: &str,
    field: &str,
    snapshot: impl FnOnce() -> Value,
) -> Value {
    let pending = || format!("Stop pending confirmation for {target}.");
    let (mut text, confirmed, ledger_warning) = match result {
        Ok(StopResult {
            confirmed: true,
            ledger_warning,
        }) => (format!("{verb} {target}"), true, ledger_warning),
        Ok(StopResult {
            confirmed: false,
            ledger_warning,
        }) => (pending(), false, ledger_warning),
        Err(error) if error.context.get("pending_stop").and_then(Value::as_bool) == Some(true) => {
            (format!("{} {}", pending(), error.message), false, None)
        }
        Err(error) => {
            let mut output = err_from(&error);
            if let Some(warning) = error.context.get("ledger_warning") {
                output["structuredContent"]["ledger_warning"] = warning.clone();
            }
            return output;
        }
    };
    if let Some(warning) = &ledger_warning {
        text.push_str(&format!(" Ledger persistence warning: {warning}"));
    } else if !confirmed {
        text.push_str(" PendingStop retry scheduled.");
    }
    let mut output = json!({ "snapshot": snapshot() });
    output[field] = json!(confirmed);
    if let Some(warning) = ledger_warning {
        output["ledger_warning"] = json!(warning);
    }
    ok_result(text, output)
}

fn expected_mode(args: &Value) -> Option<BackendMode> {
    match args["expected_backend_mode"].as_str() {
        Some("real") => Some(BackendMode::Real),
        Some("mock") => Some(BackendMode::Mock),
        _ => None,
    }
}

pub(crate) fn pin_tool_context(
    name: &str,
    args: &Value,
    coord: &ColabCoordinator,
) -> Option<ColabResult<AccountContext>> {
    let action = args["action"].as_str().unwrap_or_default();
    let needs_account = matches!(
        (name, action),
        ("colab_session_action" | "colab_app_watchdog", _)
            | ("colab_tunnel_action", "open")
            | (
                "colab_deploy_action" | "colab_app_plugins",
                "deploy" | "cancel" | "cancel_run" | "confirm_drive"
            )
    );
    needs_account.then(|| {
        let session = if action == "provision" {
            None
        } else {
            args["session"].as_str().or_else(|| args["name"].as_str())
        };
        let stopping = name == "colab_session_action" && matches!(action, "stop" | "reap_orphan");
        let cross_account = stopping && args["cross_account"].as_bool().unwrap_or(false);
        coord.pin_action_context_with_cross(
            session,
            args["endpoint"].as_str(),
            args["account_id"].as_str(),
            expected_mode(args),
            stopping,
            cross_account,
        )
    })
}

pub(crate) fn call_tool_json(
    name: &str,
    args: &Value,
    coord: &Arc<ColabCoordinator>,
    entered: Instant,
    context: Option<AccountContext>,
) -> Value {
    if let Err(error) = validate_arguments(name, args) {
        return err_result(error);
    }
    let context = if let Some(context) = context {
        Some(context)
    } else {
        match pin_tool_context(name, args, coord).transpose() {
            Ok(context) => context,
            Err(error) => return err_from(&error),
        }
    };
    if let Some(context) = &context {
        if let Err(error) =
            coord.verify_action_context(context, expected_mode(args), args["account_id"].as_str())
        {
            return err_from(&error);
        }
    }
    let account = || {
        context
            .clone()
            .ok_or_else(|| Error::invalid("account_id", "account context is unavailable"))
    };
    let snapshot_json = |snapshot: &crate::mcp::coordinator::PanelSnapshot| {
        if name.starts_with("colab_app_") {
            snapshot.json(None, entered)
        } else {
            snapshot.public_json(entered)
        }
    };
    let snapshot = || snapshot_json(&coord.cached_snapshot());
    let session = || {
        args["session"]
            .as_str()
            .or_else(|| args["name"].as_str())
            .unwrap_or_default()
    };
    match name {
        "colab_panel" | "colab_status" | "colab_app_poll" => {
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            if force {
                if let Err(error) = coord.refresh(true) {
                    return err_from(&error);
                }
            }
            let snapshot = if name == "colab_panel" {
                coord.panel_snapshot_fresh()
            } else {
                coord.panel_snapshot()
            };
            let since = if !force && name == "colab_app_poll" {
                args.get("since_rev").and_then(Value::as_u64).or_else(|| {
                    args.get("if_hash")
                        .and_then(Value::as_str)
                        .and_then(|hash| hash.parse::<u64>().ok())
                })
            } else {
                None
            };
            ok_result(
                if name == "colab_app_poll" {
                    "ok".into()
                } else {
                    snapshot.summary.clone()
                },
                if name == "colab_app_poll" {
                    snapshot.json(since, entered)
                } else {
                    snapshot.public_json(entered)
                },
            )
        }
        "colab_session_action" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            let preview = args["preview"].as_bool().unwrap_or(false);
            match action {
                "provision" => {
                    let mut fields = args.clone();
                    let fields_map = fields.as_object_mut().unwrap();
                    fields_map.remove("action");
                    fields_map.remove("account_id");
                    fields_map.remove("expected_backend_mode");
                    fields_map.remove("endpoint");
                    fields_map.remove("preview");
                    fields_map.remove("cross_account");
                    let req: ProvisionRequest = match serde_json::from_value(fields) {
                        Ok(req) => req,
                        Err(_) => return err_result("invalid provision fields or numbers"),
                    };
                    if preview {
                        return match account().and_then(|ctx| coord.preview_provision_in(&ctx, req))
                        {
                            Ok(val) => ok_result(
                                format!(
                                    "Preview provision {} ({})",
                                    val["name"].as_str().unwrap_or(""),
                                    val["accelerator"].as_str().unwrap_or("")
                                ),
                                val,
                            ),
                            Err(e) => err_from(&e),
                        };
                    }
                    match account().and_then(|ctx| coord.start_provision_in(ctx, req)) {
                        Ok(job) => ok_result(
                            format!("Provisioning {} ({:?})", job.name, job.accelerator),
                            json!({ "job": job, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "cancel_provision" => {
                    let jid = args.get("job_id").and_then(|x| x.as_str()).unwrap_or("");
                    let cancelled = match coord.cancel_provision_checked(
                        jid,
                        expected_mode(args),
                        args["account_id"].as_str(),
                    ) {
                        Ok(cancelled) => cancelled,
                        Err(error) => return err_from(&error),
                    };
                    ok_result(
                        format!("cancel_provision({jid}) = {cancelled}"),
                        json!({ "cancelled": cancelled, "snapshot": snapshot() }),
                    )
                }
                "stop" => {
                    if preview {
                        let sess = session();
                        return match account().and_then(|ctx| {
                            let live = coord.live_named_session(&ctx, sess, &coord.shutdown)?;
                            Ok(json!({
                                "preview": true,
                                "action": "stop",
                                "account_id": ctx.key.id,
                                "session": sess,
                                "endpoint": live.endpoint,
                                "hardware": live.hardware,
                                "region": live.region,
                            }))
                        }) {
                            Ok(val) => ok_result(format!("Preview stop {sess}"), val),
                            Err(e) => err_from(&e),
                        };
                    }
                    stop_result(
                        account().and_then(|ctx| coord.stop_session_in(ctx, session())),
                        "Stopped session",
                        session(),
                        "stopped",
                        snapshot,
                    )
                }
                "reap_orphan" => {
                    let endpoint = args["endpoint"].as_str().unwrap_or_default();
                    let name = Some(session()).filter(|name| !name.is_empty());
                    if preview {
                        return match account() {
                            Ok(ctx) => ok_result(
                                format!("Preview reap orphan {endpoint}"),
                                json!({
                                    "preview": true,
                                    "action": "reap_orphan",
                                    "account_id": ctx.key.id,
                                    "endpoint": endpoint,
                                    "session": name,
                                }),
                            ),
                            Err(e) => err_from(&e),
                        };
                    }
                    stop_result(
                        account().and_then(|ctx| coord.reap_orphan_in(ctx, name, endpoint)),
                        "Reaped orphan",
                        endpoint,
                        "released",
                        snapshot,
                    )
                }
                "restart_kernel" => {
                    let sess = session();
                    match account().and_then(|ctx| coord.restart_kernel_in(ctx, sess)) {
                        Ok(()) => ok_result(
                            format!("Restarted kernel on {sess}"),
                            json!({ "ok": true, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "url" => {
                    let sess = session();
                    match account().and_then(|ctx| coord.session_url_in(ctx, sess)) {
                        Ok(url) => ok_result(url.clone(), json!({ "url": url })),
                        Err(e) => err_from(&e),
                    }
                }
                "exec" => {
                    let sess = session();
                    let language = match args.get("language").and_then(Value::as_str) {
                        Some("bash") => CodeLanguage::Bash,
                        Some("python") | None => CodeLanguage::Python,
                        _ => return err_result("unsupported language; expected python or bash"),
                    };
                    let code = args.get("code").and_then(Value::as_str).unwrap_or("");
                    if preview {
                        return match account()
                            .and_then(|ctx| coord.preview_code_exec_in(&ctx, sess, language, code))
                        {
                            Ok(val) => ok_result(
                                format!(
                                    "Preview {} exec on {sess} ({} bytes)",
                                    language.as_str(),
                                    code.len()
                                ),
                                val,
                            ),
                            Err(e) => err_from(&e),
                        };
                    }
                    match account().and_then(|ctx| {
                        coord.start_code_exec_in(ctx, sess, language, code.to_owned())
                    }) {
                        Ok(run) => ok_result(
                            format!(
                                "Started {} run {} on {sess}",
                                language.as_str(),
                                run.exec_id
                            ),
                            json!({ "exec": run, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "cancel_exec" => {
                    let eid = args.get("exec_id").and_then(Value::as_str).unwrap_or("");
                    let cancelled = match coord.cancel_code_exec_checked(
                        eid,
                        expected_mode(args),
                        args["account_id"].as_str(),
                    ) {
                        Ok(cancelled) => cancelled,
                        Err(e) => return err_from(&e),
                    };
                    ok_result(
                        format!("cancel_exec({eid}) = {cancelled}"),
                        json!({ "cancelled": cancelled, "snapshot": snapshot() }),
                    )
                }
                "get_exec" => {
                    if let Some(eid) = args
                        .get("exec_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        match coord.get_code_exec(eid) {
                            Some(run) => ok_result(
                                format!("exec {} ({})", run.exec_id, run.state),
                                json!({ "exec": run }),
                            ),
                            None => err_result(format!("code run {eid} not found")),
                        }
                    } else {
                        let runs = coord.list_code_execs();
                        ok_result(
                            format!("{} code run(s)", runs.len()),
                            json!({ "code_runs": runs }),
                        )
                    }
                }
                _ => err_result(format!("unknown session action {action:?}")),
            }
        }
        "colab_tunnel_action" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            match action {
                "open" => {
                    let sess = args.get("session").and_then(|x| x.as_str()).unwrap_or("");
                    let lp = args
                        .get("local_port")
                        .and_then(Value::as_u64)
                        .and_then(|p| u16::try_from(p).ok())
                        .unwrap_or(8000);
                    let rp = args
                        .get("remote_port")
                        .and_then(Value::as_u64)
                        .and_then(|p| u16::try_from(p).ok())
                        .unwrap_or(lp);
                    let hp = args
                        .get("health_path")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    match account().and_then(|ctx| coord.open_tunnel_in(ctx, sess, lp, rp, hp)) {
                        Ok(info) => ok_result(
                            format!(
                                "Tunnel {} -> {}:{} ({:?})",
                                info.local_url, sess, rp, info.state
                            ),
                            json!({ "tunnel": info, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "close" => {
                    let tid = args.get("tunnel_id").and_then(|x| x.as_u64()).unwrap_or(0);
                    let closed = coord.close_tunnel(tid);
                    ok_result(
                        format!("Closed tunnel {tid} (ok={closed}). Note: VM billing continues until stopped."),
                        json!({ "closed": closed, "snapshot": snapshot() }),
                    )
                }
                "dismiss" => {
                    let Some(id) = args["tunnel_id"].as_u64() else {
                        return err_result("missing tunnel_id");
                    };
                    let dismissed = coord.dismiss_tunnel(id);
                    ok_result(
                        format!("Tunnel {id} dismissed={dismissed}"),
                        json!({ "dismissed": dismissed, "snapshot": snapshot() }),
                    )
                }
                "list" => {
                    let list = coord.list_tunnels();
                    ok_result(
                        format!("{} tunnel(s)", list.len()),
                        json!({ "tunnels": list }),
                    )
                }
                _ => err_result(format!("unknown tunnel action {action:?}")),
            }
        }
        "colab_app_watchdog" => {
            let sess = args.get("session").and_then(|x| x.as_str()).unwrap_or("");
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            let hours = args.get("hours").and_then(|x| x.as_f64());
            let enforce_due = args["enforce_due"].as_bool().unwrap_or(false);
            match account().and_then(|ctx| {
                coord.watchdog_action_checked(ctx, sess, action, hours, enforce_due)
            }) {
                Ok(wd) => ok_result(
                    format!("Watchdog {action} on {sess}: armed={}", wd.armed),
                    json!({ "watchdog": wd, "snapshot": snapshot() }),
                ),
                Err(e) => err_from(&e),
            }
        }
        "colab_app_accounts" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            match action {
                "list" => ok_result("ok".into(), snapshot()),
                "preview_switch" => ok_result("ok".into(), coord.preview_account_switch()),
                "switch" => {
                    if args["confirm"] != true {
                        return err_result("account switch requires confirm: true");
                    }
                    let id = args
                        .get("account_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    match coord.switch_account(id) {
                        Ok(reg) => ok_result(
                            format!("Switched to {}", reg.active_id),
                            json!({ "accounts": reg, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "add" => {
                    let id = args
                        .get("account_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let label = args
                        .get("label")
                        .and_then(|x| x.as_str())
                        .unwrap_or(&id)
                        .to_owned();
                    let email = args
                        .get("email")
                        .and_then(|x| x.as_str())
                        .map(ToOwned::to_owned);
                    let auth_mode = match args.get("auth_mode").and_then(|x| x.as_str()) {
                        Some("adc") => AuthMode::Adc,
                        Some("oauth2") | None => AuthMode::OAuth2,
                        _ => return err_result("invalid authentication mode"),
                    };
                    match coord.add_account(AccountProfile {
                        id,
                        label,
                        email,
                        auth_mode,
                        added_at: now_secs(),
                    }) {
                        Ok(reg) => ok_result(
                            "Account saved".into(),
                            json!({ "accounts": reg, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "remove" => {
                    let id = args
                        .get("account_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    match coord.remove_account(id) {
                        Ok(reg) => ok_result(
                            format!("Removed {id}"),
                            json!({ "accounts": reg, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                action if action == ["set", "hf", "token"].join("_") => {
                    let tok = args
                        .get("token")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_owned();
                    coord.set_hf_token(tok);
                    ok_result(
                        "HF token updated in memory".into(),
                        json!({ "snapshot": snapshot() }),
                    )
                }
                _ => err_result(format!("unknown account action {action:?}")),
            }
        }
        "colab_app_settings" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("get");
            match action {
                "get" => ok_result("ok".into(), snapshot()),
                "doctor" => match coord.refresh_env() {
                    Ok(env) => {
                        ok_result("ok".into(), json!({ "env": env, "snapshot": snapshot() }))
                    }
                    Err(error) => err_from(&error),
                },
                "update" => {
                    let patch_val = args.get("patch").cloned().unwrap_or_else(|| json!({}));
                    match serde_json::from_value::<SettingsPatch>(patch_val) {
                        Ok(patch) => match coord.update_settings(patch) {
                            Ok(s) => ok_result(
                                "Settings saved".into(),
                                json!({ "settings": s, "snapshot": snapshot() }),
                            ),
                            Err(e) => err_from(&e),
                        },
                        Err(e) => err_result(format!("invalid settings patch: {e}")),
                    }
                }
                _ => err_result(format!("unknown settings action {action:?}")),
            }
        }
        "colab_app_plugins" | "colab_deploy_action" => {
            let action = args.get("action").and_then(|x| x.as_str()).unwrap_or("");
            match action {
                "list" => ok_result(
                    "ok".into(),
                    json!({ "plugins": coord.list_plugins().as_ref() }),
                ),
                "search_hf" => {
                    let q = args.get("query").and_then(|x| x.as_str()).unwrap_or("");
                    match coord.search_hf(q) {
                        Ok(models) => ok_result(
                            format!("Found {} GGUF repo(s)", models.len()),
                            json!({ "models": models }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "inspect_hf" => {
                    let repo = args.get("repo").and_then(|x| x.as_str()).unwrap_or("");
                    let acc = parse_acc(args.get("accelerator")).unwrap_or(Accelerator::G4);
                    match coord.inspect_hf(repo, acc) {
                        Ok((fits, listing)) => ok_result(
                            format!("VRAM fit computed for {repo}"),
                            json!({ "repo": repo, "accelerator": acc, "fits": fits, "listing": listing }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "install_dir" => {
                    let p = args.get("path").and_then(|x| x.as_str()).unwrap_or("");
                    match coord.install_plugin_dir(Path::new(p)) {
                        Ok(plg) => ok_result(
                            format!("Installed plugin {}", plg.manifest.id),
                            json!({ "plugin": plg, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "install_git" => {
                    let u = args.get("url").and_then(|x| x.as_str()).unwrap_or("");
                    match coord.install_plugin_git(u) {
                        Ok(plg) => ok_result(
                            format!("Installed plugin {} from git", plg.manifest.id),
                            json!({ "plugin": plg, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "remove" => {
                    let id = args.get("plugin_id").and_then(|x| x.as_str()).unwrap_or("");
                    match coord.remove_plugin(id) {
                        Ok(rm) => ok_result(
                            format!("Removed {id} ({rm})"),
                            json!({ "removed": rm, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "deploy" => {
                    let pid = args
                        .get("plugin_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or("llama-cpp");
                    let sess = args
                        .get("session")
                        .and_then(|x| x.as_str())
                        .map(ToOwned::to_owned);
                    let acc = parse_acc(args.get("accelerator"));
                    let inputs: BTreeMap<String, Value> = args
                        .get("inputs")
                        .and_then(|x| x.as_object())
                        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                        .unwrap_or_default();
                    let stop_on_failure = args["stop_on_failure"].as_bool().unwrap_or(false);
                    if args["preview"].as_bool().unwrap_or(false) {
                        return match account().and_then(|ctx| {
                            coord.preview_deploy_in(&ctx, pid, sess, acc, inputs, stop_on_failure)
                        }) {
                            Ok(val) => ok_result(format!("Preview deploy {pid}"), val),
                            Err(e) => err_from(&e),
                        };
                    }
                    match account().and_then(|ctx| {
                        coord.deploy_plugin_in(ctx, pid, sess, acc, inputs, stop_on_failure)
                    }) {
                        Ok(run) => ok_result(
                            format!(
                                "Started plugin {pid} (run {}) on {}",
                                run.run_id, run.session
                            ),
                            json!({ "run": run, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "confirm_drive" => {
                    let sess = session();
                    match account().and_then(|ctx| coord.confirm_drive_access_in(&ctx, sess)) {
                        Ok(()) => ok_result(
                            format!("Confirmed Google Drive access for {sess}"),
                            json!({ "confirmed": true, "session": sess, "snapshot": snapshot() }),
                        ),
                        Err(e) => err_from(&e),
                    }
                }
                "reload" => {
                    let plugins = coord.reload_plugins();
                    let errors = coord.list_plugin_errors();
                    ok_result(
                        format!(
                            "Reloaded {} plugin(s) ({} load error(s))",
                            plugins.len(),
                            errors.len()
                        ),
                        json!({
                            "plugins": plugins.as_ref(),
                            "plugin_errors": errors.as_ref(),
                            "snapshot": snapshot(),
                        }),
                    )
                }
                "cancel_run" | "cancel" => {
                    let rid = args.get("run_id").and_then(|x| x.as_str()).unwrap_or("");
                    let (ok, updated) = match coord.cancel_run_snapshot(
                        rid,
                        expected_mode(args),
                        args["account_id"].as_str(),
                    ) {
                        Ok(result) => result,
                        Err(error) => return err_from(&error),
                    };
                    ok_result(
                        if ok {
                            format!("Cancellation requested for run {rid}")
                        } else {
                            format!("Run {rid} cannot be cancelled")
                        },
                        json!({ "cancelled": ok, "snapshot": snapshot_json(&updated) }),
                    )
                }
                _ => err_result(format!("unknown plugin action {action:?}")),
            }
        }
        _ => err_result(format!("unknown tool: {name}")),
    }
}
