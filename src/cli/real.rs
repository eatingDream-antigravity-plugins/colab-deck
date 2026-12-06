use super::{
    build_argv, classify_failure, ensure_ssh_key, find_result, parse_sessions, parse_usage,
    pin_session, proxy_command, read_session, update_session_file, valid_endpoint, CliCommand,
    ColabBackend, EnvironmentCheck, ExecOutput, HardwareProbe, ServerSession, StopOutcome,
    UsageReading, VerifiedCredentials, AUTH_PROMPT_MARKER, EXEC_PREAMBLE,
};
use crate::accounts::AccountStore;
use crate::error::{Error, ErrorKind, Result};
use crate::host::{ExecRequest, ExecResult, Host, LineAction, Stream};
use crate::settings::{Accelerator, AuthMode};
use crate::util::{
    b64_encode, display_path, ensure_private_dir, is_env_key, read_private_bounded, redact_json,
    redact_secrets, write_atomic_private, CancelToken, PrivateDir, MAX_STATE_BYTES,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type CredentialSlot = Arc<Mutex<Option<VerifiedCredentials>>>;

/// Real `colab` CLI backend routed through `Host`.
pub struct RealCliBackend {
    pub(super) host: Host,
    colab: Option<PathBuf>,
    pub(super) accounts: AccountStore,
    pub(super) credentials: Mutex<BTreeMap<String, CredentialSlot>>,
}

const PROBE_HARDWARE_SNIPPET: &str = r#"import json, subprocess
gpu = None
vram = None
try:
    out = subprocess.check_output(
        ["nvidia-smi", "--query-gpu=name,memory.total", "--format=csv,noheader,nounits"],
        text=True, timeout=15
    ).strip()
    if out:
        parts = [p.strip() for p in out.splitlines()[0].split(",")]
        if parts:
            gpu = parts[0] or None
        if len(parts) > 1:
            vram = int(float(parts[1]))
except Exception:
    pass
print("__CMCP_RESULT__ " + json.dumps({"gpu": gpu, "vram_mib": vram}))
"#;

impl RealCliBackend {
    pub fn new(host: Host, data_dir: &Path) -> Self {
        Self {
            colab: host.discover_colab(),
            host,
            accounts: AccountStore::new(data_dir),
            credentials: Mutex::new(BTreeMap::new()),
        }
    }

    fn resolve_colab(&self) -> Result<String> {
        self.colab
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotInstalled,
                    "colab CLI not found; install google-colab-cli or set COLAB_MCP_COLAB_BIN to its executable",
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_cli(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        cmd: &CliCommand,
        stdin: Option<Vec<u8>>,
        timeout_secs: u64,
        cancel: &CancelToken,
    ) -> Result<ExecResult> {
        let credentials = self
            .verified_env(account_id, auth_mode, cancel)
            .map_err(|error| {
                if matches!(cmd, CliCommand::New { .. }) {
                    error.with("allocation_not_started", true)
                } else {
                    error
                }
            })?;
        let mut env = credentials.env();
        if matches!(cmd, CliCommand::New { .. }) {
            // Let colab-mcp own capacity waiting & cancellation instead of the CLI's
            // internal silent retry loop (google-colab-cli >= 0.8.0).
            env.push(("COLAB_CLI_ASSIGN_RETRIES".into(), "0".into()));
        }
        let result = self
            .run_command(
                AuthMode::Adc,
                Some(state_file),
                cmd,
                stdin,
                timeout_secs,
                cancel,
                env,
            )
            .and_then(|out| {
                if out.code != Some(0) || !out.stderr.is_empty() {
                    let error = classify_failure(&out);
                    if error.kind == ErrorKind::AuthRequired {
                        return Err(error);
                    }
                }
                Ok(out)
            });
        if result
            .as_ref()
            .is_err_and(|e| e.kind == ErrorKind::AuthRequired)
        {
            credentials.invalidate();
            self.invalidate_credentials(Some(account_id));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_command(
        &self,
        auth_mode: AuthMode,
        state_file: Option<&Path>,
        cmd: &CliCommand,
        stdin: Option<Vec<u8>>,
        timeout_secs: u64,
        cancel: &CancelToken,
        env: Vec<(String, String)>,
    ) -> Result<ExecResult> {
        let colab = self.resolve_colab()?;
        if let Some(parent) = state_file.and_then(|p| p.parent()) {
            if let Some(accounts_dir) = parent
                .parent()
                .filter(|g| g.file_name().is_some_and(|n| n == "accounts"))
            {
                if let Some(data_dir) = accounts_dir.parent() {
                    let _ = ensure_private_dir(data_dir);
                }
                let _ = ensure_private_dir(accounts_dir);
            }
            let _ = ensure_private_dir(parent);
        }
        let argv = build_argv(auth_mode, state_file, cmd)?;
        let mut req = ExecRequest::new(colab, argv);
        req.stdin = stdin;
        req.timeout = Some(Duration::from_secs(timeout_secs));
        req.env = env;
        let out = self.host.run(req, cancel, &mut |line| {
            if line.stream == Stream::Stderr && line.text.contains(AUTH_PROMPT_MARKER) {
                LineAction::Kill
            } else {
                LineAction::Continue
            }
        })?;
        if out.killed {
            let mut e = classify_failure(&out);
            if e.kind != ErrorKind::KeyringUnavailable {
                e = e.with_kind(ErrorKind::AuthRequired);
            }
            return Err(e);
        }
        Ok(out)
    }
}

impl ColabBackend for RealCliBackend {
    fn is_mock(&self) -> bool {
        false
    }

    fn colab_binary(&self) -> Option<PathBuf> {
        self.colab.clone()
    }

    fn check_env(&self, auth_mode: AuthMode) -> EnvironmentCheck {
        let bin = self.colab_binary();
        let colab_version = bin.as_ref().and_then(|p| {
            let mut req = ExecRequest::new(p.to_string_lossy(), vec!["version".into()]);
            req.timeout = Some(Duration::from_secs(5));
            self.host
                .run(req, &CancelToken::new(), &mut |_| LineAction::Continue)
                .ok()
                .filter(|r| r.code == Some(0))
                .map(|r| redact_secrets(r.stdout.trim(), &[]))
        });
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let ssh_key_ready = home.as_ref().is_some_and(|h| {
            h.join(".ssh/id_ed25519.pub").is_file() || h.join(".ssh/id_ecdsa.pub").is_file()
        });
        let adc_file_present = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
            .map(PathBuf::from)
            .is_some_and(|p| p.is_file())
            || home.as_ref().is_some_and(|h| {
                h.join(".config/gcloud/application_default_credentials.json")
                    .is_file()
            });
        let colab_version_ok = colab_version
            .as_deref()
            .and_then(super::parse_colab_version_ok);
        let unadopted_cli_sessions = if self.host.permits_external_io() {
            home.as_ref()
                .map(|h| h.join(".config/colab-cli/sessions.json"))
                .and_then(|p| read_private_bounded(&p, MAX_STATE_BYTES).ok())
                .and_then(|raw| {
                    serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&raw).ok()
                })
                .map_or(0, |m| m.len())
        } else {
            0
        };
        EnvironmentCheck {
            colab_found: bin.is_some(),
            colab_path: bin.as_deref().map(display_path),
            colab_version,
            colab_version_ok,
            ssh_key_ready,
            adc_file_present,
            auth_mode,
            backend: "real".into(),
            unadopted_cli_sessions,
            install_hint: "uv tool install google-colab-cli".into(),
            login_hint: "gcloud auth application-default login".into(),
        }
    }

    fn sessions(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        cancel: &CancelToken,
    ) -> Result<Vec<ServerSession>> {
        // `colab sessions` refreshes and prunes its state. Give each invocation
        // a snapshot so it cannot overwrite concurrent allocations.
        let snapshot = PrivateDir::new(&std::env::temp_dir(), "list")?;
        let snapshot_file = snapshot.path().join("sessions.json");
        match read_private_bounded(state_file, MAX_STATE_BYTES) {
            Ok(raw) => write_atomic_private(&snapshot_file, &raw)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let out = self.run_cli(
            account_id,
            auth_mode,
            &snapshot_file,
            &CliCommand::Sessions,
            None,
            35,
            cancel,
        )?;
        if out.code != Some(0) || !out.stderr.trim().is_empty() {
            return Err(classify_failure(&out));
        }
        let mut parsed = parse_sessions(&out.stdout)?;
        // Passively enrich GCP region from the saved runtime proxy URL in sessions.json.
        for s in &mut parsed {
            if let Some(name) = s.name.as_deref() {
                if let Some(url) = read_session(state_file, name)
                    .or_else(|| read_session(&snapshot_file, name))
                    .and_then(|row| row.get("url")?.as_str().map(str::to_owned))
                {
                    s.region = crate::location::region_of_url(&url);
                }
            }
        }
        Ok(parsed)
    }

    fn usage(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        cancel: &CancelToken,
    ) -> Result<UsageReading> {
        let out = self.run_cli(
            account_id,
            auth_mode,
            state_file,
            &CliCommand::Usage,
            None,
            35,
            cancel,
        )?;
        if out.code != Some(0) {
            return Err(classify_failure(&out));
        }
        parse_usage(&out.stdout)
    }

    fn create_session(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<String> {
        let staging = PrivateDir::new(state_file.parent().unwrap_or(Path::new(".")), "new")?;
        self.create_session_with_receipt(
            account_id,
            auth_mode,
            state_file,
            &staging.path().join("sessions.json"),
            name,
            accelerator,
            high_mem,
            cancel,
        )
    }

    fn create_session_with_receipt(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        operation_file: &Path,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<String> {
        let cmd = CliCommand::New {
            name: name.to_owned(),
            accelerator,
            high_mem,
        };
        let previous = read_session(state_file, name);
        let result = self.run_cli(
            account_id,
            auth_mode,
            operation_file,
            &cmd,
            None,
            95,
            cancel,
        );
        let row = read_session(operation_file, name);
        let endpoint = row
            .as_ref()
            .and_then(|row| row["endpoint"].as_str())
            .filter(|ep| valid_endpoint(ep));
        let result = result.and_then(|out| {
            if out.code == Some(0) {
                Ok(())
            } else {
                let mut error = classify_failure(&out);
                // Only the CLI's assignment rejection is proof. A generic HTTP
                // status can also come from a request made after assignment.
                let is_503 = out.stderr.lines().chain(out.stdout.lines()).any(|line| {
                    let t = line.trim_start();
                    t.starts_with("[colab] Backend returned HTTP 503 while allocating ")
                        || t.contains("503 Server Error")
                });
                let is_412_or_400 = out.stderr.lines().chain(out.stdout.lines()).any(|line| {
                    let t = line.trim_start();
                    t.starts_with("[colab] Allocation refused (precondition failed).")
                        || t.starts_with("[colab] Backend rejected accelerator ")
                });
                if is_503 {
                    error = error
                        .with("allocation_rejected", true)
                        .with("capacity_unavailable", true);
                } else if is_412_or_400 {
                    error = error.with("allocation_rejected", true);
                }
                Err(error)
            }
        });
        if let Err(error) = result {
            return Err(match endpoint {
                Some(endpoint) => error.with("provisioned_endpoint", endpoint),
                None => error,
            });
        }
        let endpoint = endpoint
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::OrphanSuspected,
                    "allocation returned no endpoint in its private state",
                )
            })?
            .to_owned();
        let import = update_session_file(state_file, |sessions| {
            if sessions.get(name) != previous.as_ref() {
                return Err(Error::invalid(
                    "session",
                    "session state changed during allocation",
                ));
            }
            sessions.insert(
                name.to_owned(),
                row.expect("the endpoint came from this row"),
            );
            Ok(())
        });
        import.map_err(|error| error.with("provisioned_endpoint", endpoint.clone()))?;
        Ok(endpoint)
    }

    fn probe_hardware(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<HardwareProbe> {
        let out = self.exec_code(
            account_id,
            auth_mode,
            state_file,
            name,
            PROBE_HARDWARE_SNIPPET,
            &[],
            30,
            cancel,
        )?;
        let Some(v) = out.result else {
            return Ok(HardwareProbe::default());
        };
        Ok(HardwareProbe {
            gpu: v.get("gpu").and_then(|x| x.as_str()).map(ToOwned::to_owned),
            vram_mib: v.get("vram_mib").and_then(|x| x.as_u64()).map(|n| n as u32),
        })
    }

    fn stop_session(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<StopOutcome> {
        let cmd = CliCommand::Stop {
            name: name.to_owned(),
        };
        let out = self.run_cli(account_id, auth_mode, state_file, &cmd, None, 45, cancel)?;
        if out.code != Some(0) {
            return Err(classify_failure(&out));
        }
        if out.stdout.to_ascii_lowercase().contains("not found") {
            Ok(StopOutcome::NotFound)
        } else {
            Ok(StopOutcome::Terminated)
        }
    }

    /// Release an unnamed `[?]` orphan runtime by writing a throw-away state record
    /// mapping a placeholder session name to `endpoint` and invoking `colab stop`.
    fn reap_endpoint(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        scratch_state: &Path,
        endpoint: &str,
        cancel: &CancelToken,
    ) -> Result<bool> {
        if !valid_endpoint(endpoint) {
            return Err(Error::invalid("endpoint", "invalid endpoint"));
        }
        let temp = PrivateDir::new(scratch_state, "reap")?;
        let scratch_state = &temp.path().join("sessions.json");
        let placeholder = "orphan-reap";
        let payload = serde_json::json!({
            placeholder: {
                "endpoint": endpoint,
                "name": placeholder,
                "url": "",
                "token": ""
            }
        });
        write_atomic_private(scratch_state, payload.to_string().as_bytes())?;
        let res = self.stop_session(account_id, auth_mode, scratch_state, placeholder, cancel);
        match res {
            Ok(StopOutcome::Terminated) => Ok(true),
            Ok(StopOutcome::NotFound) => Ok(false),
            Err(e) if e.kind == ErrorKind::SessionGone => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn restart_kernel(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<()> {
        let cmd = CliCommand::RestartKernel {
            name: name.to_owned(),
        };
        let out = self.run_cli(account_id, auth_mode, state_file, &cmd, None, 40, cancel)?;
        if out.code != Some(0) {
            return Err(classify_failure(&out));
        }
        Ok(())
    }

    fn session_url(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<String> {
        let cmd = CliCommand::Url {
            name: name.to_owned(),
        };
        let out = self.run_cli(account_id, auth_mode, state_file, &cmd, None, 25, cancel)?;
        if out.code != Some(0) {
            return Err(classify_failure(&out));
        }
        let url = out
            .stdout
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("https://"))
            .ok_or_else(|| Error::new(ErrorKind::Parse, "no URL printed by `colab url`"))?;
        Ok(url.to_owned())
    }

    fn exec_code(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        code: &str,
        env: &[(String, String)],
        timeout_secs: u32,
        cancel: &CancelToken,
    ) -> Result<ExecOutput> {
        let cmd = CliCommand::Exec {
            name: name.to_owned(),
            timeout_secs,
        };
        let mut payload = String::from(EXEC_PREAMBLE);
        let mut secrets = Vec::new();
        if !env.is_empty() {
            for (key, value) in env {
                if !is_env_key(key) || value.contains('\0') {
                    return Err(Error::invalid("env", "invalid environment entry"));
                }
            }
            let encoded = b64_encode(&serde_json::to_vec(&env)?);
            if env.iter().any(|(key, _)| !key.starts_with("CMCP_WD_")) {
                secrets.push(encoded.clone());
            }
            payload.push_str(&format!(
                "import base64, json, os\nos.environ.update(json.loads(base64.b64decode('{encoded}')))\n"
            ));
        }
        payload.push_str(code);
        let wait = if timeout_secs == 0 {
            120
        } else {
            u64::from(timeout_secs) + 20
        };
        let private = env.iter().any(|(key, _)| !key.starts_with("CMCP_WD_"));
        let mut out = if !private {
            self.run_cli(
                account_id,
                auth_mode,
                state_file,
                &cmd,
                Some(payload.into_bytes()),
                wait,
                cancel,
            )?
        } else {
            // The CLI's exec command records submitted input in history. SSH command
            // mode carries the private payload on stdin and can only connect to an existing assignment.
            let credentials = self.verified_env(account_id, auth_mode, cancel)?;
            let pinned = pin_session(state_file, name, None)?;
            let state = pinned.path().join("sessions.json");
            ensure_ssh_key(&self.host)?;
            let proxy = proxy_command(&self.resolve_colab()?, AuthMode::Adc, &state, name)?;
            let args = vec![
                "-T".into(),
                "-F".into(),
                "/dev/null".into(),
                "-o".into(),
                "BatchMode=yes".into(),
                "-o".into(),
                "StrictHostKeyChecking=no".into(),
                "-o".into(),
                "UserKnownHostsFile=/dev/null".into(),
                "-o".into(),
                format!("ProxyCommand={proxy}"),
                "root@colab-runtime".into(),
                "cd /content && exec python3 -".into(),
            ];
            let mut req = ExecRequest::new("ssh", args);
            req.stdin = Some(payload.into_bytes());
            req.redact.clone_from(&secrets);
            req.env = credentials.env();
            req.timeout = Some(Duration::from_secs(wait));
            self.host
                .run(req, cancel, &mut |_| LineAction::Continue)
                .map_err(|mut e| {
                    e.message = redact_secrets(&e.message, &secrets);
                    e
                })?
        };
        let mut result = find_result(&out.stdout);
        out.stdout = redact_secrets(&out.stdout, &secrets);
        out.stderr = redact_secrets(&out.stderr, &secrets);
        if out.code != Some(0) {
            let error = classify_failure(&out);
            if error.kind == ErrorKind::AuthRequired {
                self.invalidate_credentials(Some(account_id));
            }
            return Err(error);
        }
        if let Some(result) = &mut result {
            redact_json(result, &secrets);
        }
        Ok(ExecOutput {
            stdout: out.stdout,
            stderr: out.stderr,
            result,
        })
    }
}
