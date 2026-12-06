//! [DP2.3] Typed `colab` CLI wrapper, output parsers, failure classifier, and Backend trait.
//!
//! Supports both `--auth=adc` and `--auth=oauth2` with isolated `--config` files,
//! intercepts unexpected interactive OAuth prompts on stderr, and classifies errors
//! reliably even when `colab stop` or `colab exec` exits 0 on errors.

use crate::error::{Error, ErrorKind, Result};
use crate::host::{ExecRequest, ExecResult, Host, LineAction};
use crate::settings::{Accelerator, AuthMode};
use crate::util::{
    ensure_private_dir, lock_file, read_private_bounded, redact_secrets, shell_quote, tail,
    write_atomic_private, CancelToken, PrivateDir, MAX_STATE_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod creds;
mod real;
pub(crate) use creds::VerifiedCredentials;
pub use real::RealCliBackend;

pub const RESULT_MARKER: &str = "__CMCP_RESULT__ ";
pub const EXEC_PREAMBLE: &str = "# colab-mcp\n";
pub const AUTH_PROMPT_MARKER: &str = "To authorize colab-cli";
pub const RESERVED_VM_PORT: u16 = 8080;

/// One parsed line of `colab sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSession {
    /// Local name; `None` means `[?]` unmanaged/browser orphan.
    pub name: Option<String>,
    pub endpoint: String,
    pub hardware: String,
    pub accelerator: Option<Accelerator>,
    pub shape: String,
    pub variant: String,
    pub status: Option<String>,
    /// Google Cloud region extracted passively from the runtime proxy URL, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl ServerSession {
    pub fn high_mem(&self) -> bool {
        self.shape.eq_ignore_ascii_case("High-RAM") || self.shape.eq_ignore_ascii_case("HIGH_RAM")
    }
}

/// Raw usage reading parsed from `colab usage`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UsageReading {
    pub balance_cu: f64,
    pub rate_cu_per_hour: f64,
    pub assignments: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Terminated,
    NotFound,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareProbe {
    pub gpu: Option<String>,
    pub vram_mib: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentCheck {
    pub colab_found: bool,
    pub colab_path: Option<String>,
    pub colab_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colab_version_ok: Option<bool>,
    pub ssh_key_ready: bool,
    pub adc_file_present: bool,
    pub auth_mode: AuthMode,
    pub backend: String,
    #[serde(default)]
    pub unadopted_cli_sessions: usize,
    #[serde(default)]
    pub install_hint: String,
    #[serde(default)]
    pub login_hint: String,
}

/// Check whether a `colab version` output is at least `0.8.0`.
pub fn parse_colab_version_ok(version_text: &str) -> Option<bool> {
    let ver = version_text
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|tok| tok.chars().filter(|&c| c == '.').count() >= 2)?;
    let mut parts = ver.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some(major > 0 || minor >= 8)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Sessions,
    Usage,
    Version,
    Whoami,
    Url {
        name: String,
    },
    RestartKernel {
        name: String,
    },
    New {
        name: String,
        accelerator: Accelerator,
        high_mem: bool,
    },
    Exec {
        name: String,
        timeout_secs: u32,
    },
    Stop {
        name: String,
    },
}

pub fn validate_session_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(
            "session",
            format!("invalid session name {name:?}"),
        ))
    }
}

pub(crate) fn valid_endpoint(endpoint: &str) -> bool {
    !endpoint.is_empty()
        && endpoint.len() <= 255
        && !endpoint
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Build `colab` argv with `--auth=<mode>` and optional `--config <state>` BEFORE the subcommand.
pub fn build_argv(
    auth_mode: AuthMode,
    state_file: Option<&Path>,
    cmd: &CliCommand,
) -> Result<Vec<String>> {
    let mut argv = Vec::new();
    if !matches!(cmd, CliCommand::Version) {
        argv.push(format!("--auth={}", auth_mode.cli_flag()));
    }
    if let Some(state) = state_file {
        if !matches!(cmd, CliCommand::Version) {
            argv.push("--config".into());
            argv.push(state.to_string_lossy().into_owned());
        }
    }
    match cmd {
        CliCommand::Sessions => argv.push("sessions".into()),
        CliCommand::Usage => argv.push("usage".into()),
        CliCommand::Version => argv.push("version".into()),
        CliCommand::Whoami => argv.push("whoami".into()),
        CliCommand::Url { name } => {
            validate_session_name(name)?;
            argv.extend(["url".into(), "-s".into(), name.clone()]);
        }
        CliCommand::RestartKernel { name } => {
            validate_session_name(name)?;
            argv.extend(["restart-kernel".into(), "-s".into(), name.clone()]);
        }
        CliCommand::New {
            name,
            accelerator,
            high_mem,
        } => {
            validate_session_name(name)?;
            argv.extend(["new".into(), "-s".into(), name.clone()]);
            argv.extend(accelerator.new_flags());
            if *high_mem && accelerator.supports_high_mem() {
                argv.push("--high-mem".into());
            }
        }
        CliCommand::Exec { name, timeout_secs } => {
            validate_session_name(name)?;
            argv.extend([
                "exec".into(),
                "-s".into(),
                name.clone(),
                "--timeout".into(),
                timeout_secs.to_string(),
            ]);
        }
        CliCommand::Stop { name } => {
            validate_session_name(name)?;
            argv.extend(["stop".into(), "-s".into(), name.clone()]);
        }
    }
    Ok(argv)
}

fn is_upgrade_header(diagnostic: &str) -> bool {
    diagnostic
        .strip_prefix("A new version of Colab CLI is available: ")
        .and_then(|text| text.strip_suffix(')'))
        .and_then(|text| text.split_once(" (current: "))
        .is_some_and(|(latest, current)| {
            [latest, current].into_iter().all(|v| {
                !v.is_empty()
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
            })
        })
}

fn is_sessions_preamble(line: &str, diagnostic: &str, saw_update_header: bool) -> bool {
    if matches!(
        diagnostic,
        "You can run 'colab update --install' to upgrade in place."
            | "Run 'colab update' to update."
            | "Run 'uv tool install -U google-colab-cli' to update."
            | "Run 'pip install --upgrade google-colab-cli' to update."
            | "To silence this check, set \"enable_update_check\": false in ~/.config/colab-cli/settings.json"
    ) {
        return true;
    }
    if saw_update_header
        && line.starts_with("[colab] ")
        && diagnostic
            .strip_prefix("Run '")
            .and_then(|text| text.strip_suffix("' to update."))
            .is_some_and(|cmd| {
                !cmd.trim().is_empty()
                    && !cmd.contains('\'')
                    && !cmd.contains('|')
                    && cmd.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            })
    {
        return true;
    }
    if line
        .strip_prefix("[colab] Notice: ")
        .is_some_and(|msg| !msg.trim().is_empty())
    {
        return true;
    }
    diagnostic
        .strip_prefix("Pruned ")
        .and_then(|text| text.strip_suffix(" stale local session(s)."))
        .is_some_and(|count| count.parse::<usize>().is_ok())
}

/// Parse `colab sessions` output lines.
pub fn parse_sessions(stdout: &str) -> Result<Vec<ServerSession>> {
    let mut list = Vec::new();
    let mut endpoints = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut empty = false;
    let mut saw_update_header = false;
    let unexpected = || {
        Error::new(
            ErrorKind::Parse,
            "unrecognized or ambiguous colab sessions output",
        )
    };
    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let diagnostic = line.strip_prefix("[colab] ").unwrap_or(line);
        if !empty && list.is_empty() {
            if is_upgrade_header(diagnostic) {
                saw_update_header = true;
                continue;
            }
            if is_sessions_preamble(line, diagnostic, saw_update_header) {
                continue;
            }
            if diagnostic == "No active sessions found on server." {
                empty = true;
                continue;
            }
        }
        let entry = parse_session_line(line).ok_or_else(unexpected)?;
        if empty
            || !endpoints.insert(entry.endpoint.clone())
            || entry
                .name
                .as_ref()
                .is_some_and(|name| !names.insert(name.clone()))
        {
            return Err(unexpected());
        }
        list.push(entry);
    }
    if !empty && list.is_empty() {
        return Err(unexpected());
    }
    Ok(list)
}

fn parse_session_line(line: &str) -> Option<ServerSession> {
    let line = line.trim();
    let rest = line.strip_prefix('[')?;
    let (name, rest) = rest.split_once("] ")?;
    let mut parts = rest.split(" | ");
    let endpoint = parts.next()?.trim();
    if !valid_endpoint(endpoint) || (name != "?" && validate_session_name(name).is_err()) {
        return None;
    }
    let mut s = ServerSession {
        name: if name == "?" {
            None
        } else {
            Some(name.to_owned())
        },
        endpoint: endpoint.to_owned(),
        hardware: String::new(),
        accelerator: None,
        shape: String::new(),
        variant: String::new(),
        status: None,
        region: None,
    };
    let mut saw_hw = false;
    for part in parts {
        let (k, v) = part.split_once(": ")?;
        let v = v.trim().to_owned();
        match k.trim() {
            "Hardware" => {
                saw_hw = true;
                s.accelerator = Accelerator::from_label(&v);
                s.hardware = v;
            }
            "Shape" => s.shape = v,
            "Variant" => s.variant = v,
            "Status" => s.status = Some(v),
            _ => return None,
        }
    }
    (saw_hw && !s.hardware.is_empty() && !s.shape.is_empty() && !s.variant.is_empty()).then_some(s)
}

/// Parse `colab usage` output.
pub fn parse_usage(stdout: &str) -> Result<UsageReading> {
    let mut balance = None;
    let mut rate = None;
    let mut count = None;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("Current balance:") {
            balance = v
                .trim()
                .trim_end_matches("compute units")
                .trim()
                .parse::<f64>()
                .ok();
        } else if let Some(v) = line.strip_prefix("Usage rate:") {
            rate = v.trim().trim_end_matches("/hr").trim().parse::<f64>().ok();
        } else if let Some(v) = line.strip_prefix("Active assignments:") {
            count = v.trim().parse::<u32>().ok();
        }
    }
    match (balance, rate, count) {
        (Some(b), Some(r), Some(c)) if b.is_finite() && r.is_finite() => Ok(UsageReading {
            balance_cu: b,
            rate_cu_per_hour: r,
            assignments: c,
        }),
        _ => Err(Error::new(
            ErrorKind::Parse,
            format!(
                "unexpected `colab usage` output: {}",
                tail(&redact_secrets(stdout, &[]), 300)
            ),
        )),
    }
}

pub fn find_result(stdout: &str) -> Option<Value> {
    stdout
        .lines()
        .rev()
        .find_map(|l| l.trim_start().strip_prefix(RESULT_MARKER))
        .and_then(|j| serde_json::from_str(j.trim()).ok())
}

pub fn classify_failure(out: &ExecResult) -> Error {
    let all = format!("{}\n{}", out.stdout, out.stderr);
    let has = |s: &str| all.contains(s);
    let kind = if matches!(out.code, Some(126) | Some(127))
        && (has("No such file")
            || has("not found")
            || has("Permission denied")
            || has("cannot execute"))
    {
        ErrorKind::NotInstalled
    } else if has("Could not read the OAuth token from the OS keyring") {
        ErrorKind::KeyringUnavailable
    } else if has(AUTH_PROMPT_MARKER)
        || has("Enter the authorization code")
        || has("Reauthentication is needed")
        || has("DefaultCredentialsError")
        || has("invalid_grant")
        || has("HTTP 401")
    {
        ErrorKind::AuthRequired
    } else if has("Backend rejected accelerator") || has("HTTP 400") {
        ErrorKind::NotEntitled
    } else if has("Allocation refused") || has("HTTP 412") || has("HTTP 503") {
        ErrorKind::CapacityRefused
    } else if all.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("ReadTimeout:")
            || l.starts_with("requests.exceptions.ReadTimeout:")
            || l.strip_prefix("[colab] Allocation request for ")
                .is_some_and(|rest| rest.contains(" timed out."))
    }) {
        ErrorKind::AllocationTimeout
    } else if has("(HTTP 429)") {
        ErrorKind::SshBusy
    } else if has("appears to be lost")
        || (has("ession '") && has("' not found"))
        || has("(HTTP 404)")
    {
        ErrorKind::SessionGone
    } else if has("Connection was lost") {
        ErrorKind::ConnectionLost
    } else if has("Timeout waiting for") {
        ErrorKind::ExecTimeout
    } else {
        ErrorKind::Other
    };
    let detail = if out.stderr.trim().is_empty() {
        &out.stdout
    } else {
        &out.stderr
    };
    let mut e = Error::new(kind, tail(&redact_secrets(detail, &[]), 600));
    if let Some(code) = out.code {
        e = e.with("exit_code", code);
    }
    e
}

/// Unified Backend trait shared by `RealCliBackend` and `MockBackend`.
pub trait ColabBackend: Send + Sync {
    fn is_mock(&self) -> bool;
    fn check_env(&self, auth_mode: AuthMode) -> EnvironmentCheck;
    fn sessions(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        cancel: &CancelToken,
    ) -> Result<Vec<ServerSession>>;
    fn usage(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        cancel: &CancelToken,
    ) -> Result<UsageReading>;
    #[allow(clippy::too_many_arguments)]
    fn create_session(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<String>;
    #[allow(clippy::too_many_arguments)]
    fn create_session_with_receipt(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        _receipt: &Path,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<String> {
        self.create_session(
            account_id,
            auth_mode,
            state_file,
            name,
            accelerator,
            high_mem,
            cancel,
        )
    }
    fn probe_hardware(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<HardwareProbe>;
    fn stop_session(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<StopOutcome>;
    fn reap_endpoint(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        scratch_state: &Path,
        endpoint: &str,
        cancel: &CancelToken,
    ) -> Result<bool>;
    fn restart_kernel(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<()>;
    fn session_url(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        state_file: &Path,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<String>;
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<ExecOutput>;
    fn colab_binary(&self) -> Option<PathBuf>;
}

/// OpenSSH expands percent tokens even inside shell quotes.
pub fn proxy_command(
    colab: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
) -> Result<String> {
    validate_session_name(session)?;
    let path = |s: &str| {
        if s.chars().any(char::is_control) {
            Err(Error::invalid(
                "path",
                "control characters are forbidden in SSH paths",
            ))
        } else {
            Ok(shell_quote(&s.replace('%', "%%")))
        }
    };
    Ok(format!(
        "{} --auth={} --config {} ssh --proxy-mode --colab-internal-mode cmd -s {}",
        path(colab)?,
        auth_mode.cli_flag(),
        path(&state_file.to_string_lossy())?,
        shell_quote(session),
    ))
}

pub(crate) fn pin_session(
    state_file: &Path,
    session: &str,
    endpoint: Option<&str>,
) -> Result<PrivateDir> {
    validate_session_name(session)?;
    let row = read_session(state_file, session)
        .filter(|row| {
            row["endpoint"]
                .as_str()
                .is_some_and(|ep| endpoint.is_none_or(|expected| ep == expected))
        })
        .ok_or_else(|| {
            Error::new(
                ErrorKind::SessionGone,
                "session endpoint is no longer recorded",
            )
        })?;
    let pinned = PrivateDir::new(&std::env::temp_dir(), "session")?;
    let data = serde_json::to_vec(&serde_json::json!({session: row}))?;
    write_atomic_private(&pinned.path().join("sessions.json"), &data)?;
    Ok(pinned)
}

pub(crate) fn read_session(state_file: &Path, session: &str) -> Option<serde_json::Value> {
    let raw = read_private_bounded(state_file, MAX_STATE_BYTES).ok()?;
    serde_json::from_slice::<serde_json::Value>(&raw)
        .ok()?
        .get(session)
        .cloned()
}

fn update_session_file(
    state_file: &Path,
    change: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<()>,
) -> Result<()> {
    let _lock = lock_file(&state_file.with_extension("lock"))?;
    let mut sessions = match read_private_bounded(state_file, MAX_STATE_BYTES) {
        Ok(raw) => serde_json::from_slice(&raw)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => return Err(error.into()),
    };
    change(&mut sessions)?;
    write_atomic_private(state_file, &serde_json::to_vec(&sessions)?)
}

/// Persist the new kernel metadata only if the name still refers to this endpoint.
pub(crate) fn merge_pinned_session(
    state_file: &Path,
    pinned: &Path,
    name: &str,
    endpoint: &str,
) -> Result<()> {
    let gone = || {
        Error::new(
            ErrorKind::SessionGone,
            "session changed before saving kernel state",
        )
    };
    let row = read_session(pinned, name)
        .filter(|row| row["endpoint"].as_str() == Some(endpoint))
        .ok_or_else(gone)?;
    update_session_file(state_file, |sessions| {
        if sessions.get(name).and_then(|row| row["endpoint"].as_str()) != Some(endpoint) {
            return Err(gone());
        }
        sessions.insert(name.to_owned(), row);
        Ok(())
    })
}

/// Ensure `~/.ssh/id_ed25519` or `~/.ssh/id_ecdsa` exists (Colab SSH rejects RSA).
pub(crate) fn ensure_ssh_key(host: &Host) -> Result<()> {
    host.require_external_io()?;
    static KEY_LOCK: Mutex<()> = Mutex::new(());
    let _guard = KEY_LOCK.lock().unwrap();
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(());
    };
    let ssh_dir = home.join(".ssh");
    if ssh_dir.join("id_ed25519.pub").is_file() || ssh_dir.join("id_ecdsa.pub").is_file() {
        return Ok(());
    }
    let key_path = ssh_dir.join("id_ed25519");
    if key_path.exists() {
        return Ok(());
    }
    ensure_private_dir(&ssh_dir)?;
    let req = ExecRequest::new(
        "ssh-keygen",
        [
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "colab-mcp",
            "-f",
            &key_path.to_string_lossy(),
        ]
        .map(str::to_owned)
        .to_vec(),
    );
    let status = host.run(req, &CancelToken::new(), &mut |_| LineAction::Continue)?;
    if status.code != Some(0) {
        return Err(Error::new(
            ErrorKind::Io,
            "failed to generate ed25519 SSH key for Colab port forwarding",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::creds::CredentialSource;
    use super::*;
    use crate::util::MAX_CREDENTIAL_BYTES;
    use std::fs;

    #[test]
    fn cli_failure_text_masks_authentication_fields() {
        let pem = ["-----BEGIN", " PRIVATE KEY-----"].concat();
        let trace = format!(
            r#"{pem}
synthetic-private-body
-----END PRIVATE KEY-----
Authorization: Bearer
synthetic-access
adc {{"refresh_token":
 "dummy-refresh", "credentials": {{
 "unlabelled": "synthetic-json-secret"
 }}}}
diagnostic remains visible"#
        );
        let mut redactor = crate::util::DiagnosticRedactor::new(&[]);
        let stderr = trace
            .split_inclusive('\n')
            .map(|line| redactor.line(line))
            .collect();
        let error = classify_failure(&ExecResult {
            stderr,
            ..Default::default()
        });
        let malformed_usage = format!("{pem}\n{}\n{trace}", "synthetic-private-body".repeat(30));
        for error in [error, parse_usage(&malformed_usage).unwrap_err()] {
            for secret in [
                "dummy-refresh",
                "synthetic-private-body",
                "synthetic-access",
                "synthetic-json-secret",
            ] {
                assert!(!error.message.contains(secret));
            }
            assert!(error.message.contains("***"));
            assert!(error.message.contains("diagnostic remains visible"));
        }
    }

    #[test]
    fn credential_cache_accepts_only_verified_identity_and_rechecks_changes() {
        let temp = PrivateDir::new(&std::env::temp_dir(), "verified-identity").unwrap();
        let backend = RealCliBackend::new(Host::denied(), temp.path());
        let identity = ["fixture", "@", "example.invalid"].concat();
        let other = ["different", "@", "example.invalid"].concat();
        let account = "oauth-fixture";
        backend
            .accounts
            .upsert(
                crate::accounts::AccountProfile {
                    id: account.into(),
                    label: "OAuth fixture".into(),
                    email: Some(identity.clone()),
                    auth_mode: AuthMode::OAuth2,
                    added_at: 0,
                },
                false,
            )
            .unwrap();
        let state = backend.accounts.cli_state_file(account);
        let source = state.with_file_name("credentials.json");
        let binding = state.with_file_name("credential-binding.json");
        let invoke = |email: &str| {
            backend.verified_env_with(account, AuthMode::OAuth2, |_| Ok(email.into()))
        };
        write_atomic_private(&source, br#"{"type":"authorized_user"}"#).unwrap();
        assert_eq!(invoke(&other).err().unwrap().kind, ErrorKind::AuthRequired);
        assert!(!binding.exists());

        let first = invoke(&identity).unwrap();
        let cached = backend
            .verified_env_with(account, AuthMode::OAuth2, |_| panic!("whoami was repeated"))
            .unwrap();
        assert_eq!(first.env(), cached.env());
        write_atomic_private(&source, br#"{"type":"authorized_user","fixture":2}"#).unwrap();
        assert_eq!(invoke(&other).err().unwrap().kind, ErrorKind::AuthRequired);
        assert_ne!(first.env(), invoke(&identity).unwrap().env());

        write_atomic_private(
            &binding,
            &serde_json::to_vec(&(AuthMode::OAuth2, &other)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            invoke(&identity).err().unwrap().kind,
            ErrorKind::AuthRequired
        );
        write_atomic_private(
            &binding,
            &serde_json::to_vec(&(AuthMode::OAuth2, &identity)).unwrap(),
        )
        .unwrap();
        let credentials = invoke(&identity).unwrap();
        credentials.invalidate();
        assert_ne!(credentials.env(), invoke(&identity).unwrap().env());
        backend.invalidate_credentials(Some(account));
        assert_eq!(invoke(&other).err().unwrap().kind, ErrorKind::AuthRequired);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
            let err = CredentialSource::read(source.clone()).err().unwrap();
            assert_eq!(err.kind, ErrorKind::AuthRequired);
            assert!(err.message.contains("chmod 0600"));

            let link = source.with_file_name("link-creds.json");
            std::os::unix::fs::symlink(&source, &link).unwrap();
            assert!(CredentialSource::read(link).is_err());

            fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(CredentialSource::read(source.clone()).is_ok());

            let big = source.with_file_name("big-creds.json");
            write_atomic_private(&big, &vec![b' '; (MAX_CREDENTIAL_BYTES as usize) + 1]).unwrap();
            assert!(CredentialSource::read(big).is_err());
        }
    }

    #[test]
    fn parser_requires_complete_recognized_session_output() {
        let empty = "[colab] A new version of Colab CLI is available: 1.2.3 (current: 1.2.2)\n[colab] Run 'uv tool install -U google-colab-cli' to update.\n[colab] Pruned 1 stale local session(s).\n[colab] No active sessions found on server.\n";
        assert!(parse_sessions(empty).unwrap().is_empty());

        // Cached upgrade banner emitted by google-colab-cli (`maybe_show_cached_banner`).
        let cached_banner_empty = "\n[colab] A new version of Colab CLI is available: 0.8.1 (current: 0.8.0)\n[colab] Run 'colab update' to update.\n[colab] To silence this check, set \"enable_update_check\": false in ~/.config/colab-cli/settings.json\n\n[colab] No active sessions found on server.\n";
        assert!(parse_sessions(cached_banner_empty).unwrap().is_empty());

        // Standalone notices + upgrade banner introduced in google-colab-cli 0.8.1.
        let notice_and_upgrade = "\n[colab] A new version of Colab CLI is available: 0.8.2 (current: 0.8.1)\n[colab] Run 'colab update' to update.\n\n[colab] Notice: Legacy tunnel API deprecation notice.\n[colab] Notice: Upgrade soon for public API support.\n[colab] To silence this check, set \"enable_update_check\": false in ~/.config/colab-cli/settings.json\n\n[test] endpoint-1 | Hardware: L4 | Shape: STANDARD | Variant: GPU\n";
        assert_eq!(parse_sessions(notice_and_upgrade).unwrap().len(), 1);

        // Standalone notice alone when CLI is already up to date.
        let notice_only_empty = "\n[colab] Notice: Temporary backend maintenance.\n[colab] To silence this check, set \"enable_update_check\": false in ~/.config/colab-cli/settings.json\n\n[colab] No active sessions found on server.\n";
        assert!(parse_sessions(notice_only_empty).unwrap().is_empty());

        // Future install command hint after recognized upgrade header.
        let future_hint = "[colab] A new version of Colab CLI is available: 0.9.0 (current: 0.8.1)\n[colab] Run 'pip install -U google-colab-cli' to update.\n[colab] No active sessions found on server.\n";
        assert!(parse_sessions(future_hint).unwrap().is_empty());

        let complete = "[test] endpoint-1 | Hardware: L4 | Shape: STANDARD | Variant: GPU";
        for bad in [
            "".into(),
            "No sessions".into(),
            "[colab] A new version of Colab CLI is available: 0.8.1 (current: 0.8.0)\n[colab] Run 'colab update' to update.\n".into(),
            "[colab] Notice: Standalone notice without session result.\n".into(),
            "Notice: Unprefixed notice.\n[colab] No active sessions found on server.\n".into(),
            "[colab] Notice:   \n[colab] No active sessions found on server.\n".into(),
            "[colab] Run 'unknown-cmd' to update.\n[colab] No active sessions found on server.\n".into(),
            "[colab] A new version of Colab CLI is available: 0.9.0 (current: 0.8.1)\n[colab] Run '   ' to update.\n[colab] No active sessions found on server.\n".into(),
            format!("{complete}\nunrecognized session output"),
            format!("{complete}\n{complete}"),
            format!("{complete}\n{empty}"),
            format!("{complete}\n[colab] Notice: Trailing notice after session."),
            "[colab] No active sessions found on server.\n[colab] Notice: Trailing notice.".into(),
        ] {
            assert_eq!(
                parse_sessions(&bad).unwrap_err().kind,
                ErrorKind::Parse,
                "expected Parse error for: {bad:?}"
            );
        }
    }

    #[test]
    fn classify_failure_recognizes_cli_081_allocation_timeout() {
        let err = classify_failure(&ExecResult {
            code: Some(1),
            stderr: "[colab] Allocation request for G4 timed out. Run `colab sessions` to check if an assignment succeeded on the server.\n".into(),
            ..Default::default()
        });
        assert_eq!(err.kind, ErrorKind::AllocationTimeout);
    }

    #[test]
    fn parse_sessions_handles_named_and_orphans() {
        let sample = "\
Pruned 1 stale local session(s).
[train-g4] m-s-abc123 | Hardware: G4 | Shape: Standard | Variant: GPU | Status: Connected
[?] m-s-browser9 | Hardware: A100 | Shape: High-RAM | Variant: GPU
[cpu-box] m-s-cpu1 | Hardware: CPU | Shape: Standard | Variant: DEFAULT
";
        let list = parse_sessions(sample).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].name.as_deref(), Some("train-g4"));
        assert_eq!(list[0].accelerator, Some(Accelerator::G4));
        assert!(!list[0].high_mem());
        assert_eq!(list[1].name, None);
        assert_eq!(list[1].endpoint, "m-s-browser9");
        assert_eq!(list[1].accelerator, Some(Accelerator::A100));
        assert!(list[1].high_mem());
        assert_eq!(list[2].accelerator, Some(Accelerator::None));
    }

    #[test]
    fn parse_usage_and_argv_order() {
        let sample = "\
Current balance: 482.50 compute units
Usage rate: 8.90/hr
Active assignments: 1
";
        let u = parse_usage(sample).unwrap();
        assert!((u.balance_cu - 482.5).abs() < 1e-6);
        assert!((u.rate_cu_per_hour - 8.9).abs() < 1e-6);
        assert_eq!(u.assignments, 1);

        // G4 only has one memory shape, so high_mem=true must NOT emit --high-mem.
        let argv_g4 = build_argv(
            AuthMode::Adc,
            Some(Path::new("/tmp/s.json")),
            &CliCommand::New {
                name: "s1".into(),
                accelerator: Accelerator::G4,
                high_mem: true,
            },
        )
        .unwrap();
        assert_eq!(
            argv_g4,
            vec![
                "--auth=adc",
                "--config",
                "/tmp/s.json",
                "new",
                "-s",
                "s1",
                "--gpu",
                "G4"
            ]
        );

        // T4 supports high_mem and must emit --high-mem.
        let argv_t4 = build_argv(
            AuthMode::Adc,
            Some(Path::new("/tmp/s.json")),
            &CliCommand::New {
                name: "s2".into(),
                accelerator: Accelerator::T4,
                high_mem: true,
            },
        )
        .unwrap();
        assert_eq!(
            argv_t4,
            vec![
                "--auth=adc",
                "--config",
                "/tmp/s.json",
                "new",
                "-s",
                "s2",
                "--gpu",
                "T4",
                "--high-mem"
            ]
        );
    }
}
