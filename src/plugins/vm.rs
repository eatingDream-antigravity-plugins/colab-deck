use super::{validate_plugin_id, InstalledPlugin, RunStatus};
use crate::cli::{ColabBackend, RESULT_MARKER};
use crate::error::{Error, ErrorKind, Result};
use crate::settings::AuthMode;
use crate::util::{b64_encode, redact_json, redact_secrets, CancelToken};
use crate::watchdog::{HEARTBEAT_PATH, VM_BASE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRunInfo {
    pub run_id: String,
    pub plugin_id: String,
    pub session: String,
    #[serde(default)]
    pub created: bool,
    #[serde(default)]
    pub endpoint: Option<String>,
    pub state: String,
    pub stage: Option<String>,
    pub progress: Option<f64>,
    pub message: String,
    pub outputs: BTreeMap<String, Value>,
    pub log_tail: Vec<String>,
    pub endpoints: Vec<RunEndpointInfo>,
    pub started_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_step: Option<crate::drive::DriveStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_consent_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunEndpointInfo {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub remote_port: u16,
    pub path: String,
    pub health: Option<String>,
    pub tunnel_id: Option<u64>,
    pub local_url: Option<String>,
}

/// Launch a plugin script detached on the VM, unset `PLUGIN_*` from kernel env,
/// and redact secrets from local CLI history immediately.
#[allow(clippy::too_many_arguments)]
pub fn launch_detached(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    plugin: &InstalledPlugin,
    run_id: &str,
    mut env: Vec<(String, String)>,
    secrets: &[String],
    cancel: &CancelToken,
) -> Result<()> {
    let header = run_header(run_id)?;
    let run_dir = format!("{VM_BASE}/runs/{run_id}");
    env.push(("PLUGIN_ID".into(), plugin.manifest.id.clone()));
    env.push(("PLUGIN_RUN_ID".into(), run_id.to_owned()));
    env.push(("PLUGIN_RUN_DIR".into(), run_dir.clone()));
    env.push((
        "PLUGIN_STATUS_FILE".into(),
        format!("{run_dir}/status.json"),
    ));
    env.push(("PLUGIN_HEARTBEAT".into(), HEARTBEAT_PATH.to_owned()));

    let script_b64 = b64_encode(plugin.script_content.as_bytes());
    let script_name = &plugin.manifest.run.script;
    let runner_cmd = if script_name.ends_with(".py") {
        format!("[sys.executable, '-u', '{run_dir}/{script_name}']")
    } else {
        format!("['bash', '{run_dir}/{script_name}']")
    };

    let code = format!(
        r#"{header}
import base64, subprocess, sys
if not os.path.exists(RD + "/cancelled"):
    with open(RD + "/{script_name}", "wb") as fh:
        fh.write(base64.b64decode("{script_b64}"))
    child_env = {{k: v for k, v in os.environ.items() if k.startswith("PLUGIN_")}}
    child_env.update(PATH=os.defpath + ":/usr/local/bin", LANG="C.UTF-8", HOME=RD)
    with open(RD + "/run.log", "ab") as log:
        p = subprocess.Popen({runner_cmd}, cwd=RD, env=child_env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True, close_fds=True)
        with open(RD + "/identity", "w") as fh:
            json.dump([p.pid, proc_stat(p.pid)[19]], fh)
    print("{RESULT_MARKER}" + json.dumps({{"pid": p.pid}}))
"#
    );
    let out = backend
        .exec_code(
            account_id, auth_mode, state_file, session, &code, &env, 45, cancel,
        )
        .map_err(|mut e| {
            e.message = redact_secrets(&e.message, secrets);
            e
        })?;
    if out
        .result
        .as_ref()
        .and_then(|v| v.get("pid"))
        .and_then(Value::as_u64)
        .is_none()
    {
        return Err(Error::new(
            ErrorKind::Other,
            "plugin launcher did not confirm the remote process",
        ));
    }
    Ok(())
}

fn run_header(run_id: &str) -> Result<String> {
    validate_plugin_id(run_id)?;
    Ok(format!(
        r#"import fcntl, json, os
RD = "{VM_BASE}/runs/{run_id}"
os.umask(0o077)
os.makedirs(RD, mode=0o700, exist_ok=True)
lock = open(RD + "/lock", "a")
fcntl.flock(lock, fcntl.LOCK_EX)
def proc_stat(pid):
    with open("/proc/%d/stat" % pid) as fh:
        return fh.read().rsplit(") ", 1)[1].split()
def process():
    try:
        pid, started = json.load(open(RD + "/identity"))
        stat = proc_stat(pid)
        if pid > 1 and stat[0] not in ("X", "Z") and stat[2] == str(pid) and stat[19] == started:
            marker = b"PLUGIN_RUN_ID={run_id}"
            if marker in open("/proc/%d/environ" % pid, "rb").read().split(b"\0"):
                return pid
    except (OSError, ValueError, IndexError):
        pass
    return None
"#
    ))
}

pub fn cancel_vm_run(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    run_id: &str,
) -> Result<()> {
    let header = run_header(run_id)?;
    let code = format!(
        r#"{header}
import signal, time
open(RD + "/cancelled", "a").close()
def marked_groups():
    groups = set()
    for entry in os.listdir("/proc"):
        if not entry.isdecimal():
            continue
        try:
            stat = proc_stat(int(entry))
            if stat[0] in ("Z", "X") or int(stat[2]) <= 1:
                continue
            with open("/proc/" + entry + "/environ", "rb") as fh:
                if b"PLUGIN_RUN_ID={run_id}" in fh.read(1048576).split(b"\0"):
                    groups.add(int(stat[2]))
        except (OSError, ValueError, IndexError):
            pass
    return groups
groups = marked_groups()
def members():
    active = set()
    for entry in os.listdir("/proc"):
        if not entry.isdecimal():
            continue
        try:
            stat = proc_stat(int(entry))
            group = int(stat[2])
            if group in groups and stat[0] not in ("Z", "X"):
                active.add(group)
        except (OSError, ValueError, IndexError):
            pass
    return active
for sig in (signal.SIGTERM, signal.SIGKILL):
    for group in members():
        try:
            os.killpg(group, sig)
        except ProcessLookupError:
            pass
    for _ in range(20):
        if not members():
            break
        time.sleep(0.1)
print("{RESULT_MARKER}" + json.dumps({{"stopped": not members()}}))
"#
    );
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &code,
        &[("PLUGIN_RUN_ID".into(), run_id.into())],
        15,
        &CancelToken::new(),
    )?;
    if out.result.and_then(|v| v["stopped"].as_bool()) != Some(true) {
        return Err(Error::new(
            ErrorKind::Other,
            "remote plugin process group termination was not confirmed",
        ));
    }
    Ok(())
}

pub(crate) fn vm_run_alive(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    run_id: &str,
    cancel: &CancelToken,
) -> Result<bool> {
    let header = run_header(run_id)?;
    let output = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &format!(
            r#"{header}
print("{RESULT_MARKER}" + json.dumps({{"alive": process() is not None}}))
"#
        ),
        &[("PLUGIN_RUN_ID".into(), run_id.into())],
        15,
        cancel,
    )?;
    output
        .result
        .and_then(|reply| reply["alive"].as_bool())
        .ok_or_else(|| Error::new(ErrorKind::Parse, "plugin liveness check returned no status"))
}

/// Poll `status.json`, liveness, and redacted tail of `run.log` on the VM.
#[allow(clippy::too_many_arguments)]
pub fn poll_vm_run(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    run_id: &str,
    secrets: &[String],
    cancel: &CancelToken,
) -> Result<RunStatus> {
    poll_vm_run_with_policy(
        backend, account_id, auth_mode, state_file, session, run_id, secrets, false, cancel,
    )
}

/// Poll `status.json` and `run.log`, withholding untrusted text if `withhold_unscrubbed` is set
/// (e.g. a post-restart recovered run whose original secret values are no longer in host memory).
#[allow(clippy::too_many_arguments)]
pub fn poll_vm_run_with_policy(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    run_id: &str,
    secrets: &[String],
    withhold_unscrubbed: bool,
    cancel: &CancelToken,
) -> Result<RunStatus> {
    let header = run_header(run_id)?;
    let code = format!(
        r#"{header}
st = None
try:
    with open(RD + "/status.json", "rb") as fh:
        st = json.loads(fh.read(65537))
except (OSError, ValueError):
    pass
alive = process() is not None
log = ""
log_omitted = False
try:
    with open(RD + "/run.log", "rb") as fh:
        # The host must see the entire log to redact multi-line credentials.
        # Suppress oversized logs instead of sending a suffix without context.
        data = fh.read(65537)
        log_omitted = len(data) > 65536
        if not log_omitted:
            log = data.decode("utf-8", "replace")
except OSError:
    pass
print("{RESULT_MARKER}" + json.dumps({{"status": st, "alive": alive, "log": log, "log_omitted": log_omitted}}))
"#
    );
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &code,
        &[("PLUGIN_RUN_ID".into(), run_id.into())],
        25,
        cancel,
    )?;
    let reply = out
        .result
        .ok_or_else(|| Error::new(ErrorKind::Parse, "plugin poll returned no JSON"))?;
    let mut parsed = parse_run_status(reply, secrets);
    if withhold_unscrubbed {
        apply_withhold_policy(&mut parsed);
    }
    Ok(parsed)
}

pub(super) fn apply_withhold_policy(parsed: &mut RunStatus) {
    parsed.stage = None;
    parsed.outputs.clear();
    parsed.log_tail = vec![
        "Recovered run output withheld after restart because its secret inputs are no longer in host memory."
            .into(),
    ];
    if parsed.state == "running" {
        parsed.message = "Running (recovered; secret-bearing log output withheld)".into();
    } else if parsed.state == "ready" {
        parsed.message = "Ready (recovered)".into();
    } else {
        parsed.message = "Failed (recovered; secret-bearing log output withheld)".into();
    }
}

pub(super) fn parse_run_status(mut v: Value, secrets: &[String]) -> RunStatus {
    let log = v.as_object_mut().and_then(|v| v.remove("log"));
    let lines = v.as_object_mut().and_then(|v| v.remove("lines"));
    let log = log
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            lines.as_ref()?.as_array().map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        });
    let lines = if v["log_omitted"] == true {
        vec!["VM log omitted because it exceeds the diagnostic size limit".into()]
    } else {
        let clean = redact_secrets(log.as_deref().unwrap_or_default(), secrets);
        let clean = crate::util::tail(&clean, 8192 - "…".len());
        let mut lines: Vec<_> = clean.lines().rev().take(40).map(str::to_owned).collect();
        lines.reverse();
        lines
    };
    redact_json(&mut v, secrets);
    let alive = v.get("alive").and_then(|x| x.as_bool()).unwrap_or(false);

    if let Some(st) = v.get("status").and_then(|x| x.as_object()) {
        let state = st
            .get("state")
            .and_then(|x| x.as_str())
            .unwrap_or("running")
            .to_owned();
        let stage = st
            .get("stage")
            .and_then(|x| x.as_str())
            .map(ToOwned::to_owned);
        let progress = st.get("progress").and_then(|x| x.as_f64());
        let msg = redact_secrets(
            st.get("message").and_then(|x| x.as_str()).unwrap_or(""),
            secrets,
        );
        let outputs: BTreeMap<String, Value> = st
            .get("outputs")
            .and_then(|x| x.as_object())
            .map(|m| m.iter().map(|(k, val)| (k.clone(), val.clone())).collect())
            .unwrap_or_default();
        if alive || state == "failed" {
            return RunStatus {
                state,
                stage,
                progress,
                message: msg,
                outputs,
                log_tail: lines,
            };
        }
    }

    RunStatus {
        state: if alive { "running" } else { "failed" }.into(),
        stage: None,
        progress: None,
        message: if alive {
            "Starting…"
        } else {
            "Plugin process exited before reporting ready"
        }
        .into(),
        outputs: BTreeMap::new(),
        log_tail: lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withhold_policy_clears_stage_outputs_message_and_log_tail() {
        let mut status = parse_run_status(
            serde_json::json!({
                "alive": true,
                "status": {
                    "state": "running",
                    "stage": "leaked-secret-stage",
                    "message": "secret token value",
                    "outputs": { "k": "secret" }
                },
                "log": "raw secret log"
            }),
            &[],
        );
        assert_eq!(status.stage.as_deref(), Some("leaked-secret-stage"));
        apply_withhold_policy(&mut status);
        assert_eq!(status.stage, None);
        assert!(status.outputs.is_empty());
        assert!(!status.message.contains("secret token"));
        assert!(!status.log_tail.join("\n").contains("raw secret log"));
    }
}
