//! [DP6.2] Explicit user-consent Google Drive mount flow (`needs = ["drive"]`).
//!
//! Invokes the official `colab drivemount` command under `assets/drive_mount.py`
//! using `colab`'s own Python interpreter, surfacing Google's consent URL cleanly
//! to the panel/MCP client and waiting for explicit user confirmation before
//! propagating credentials to the runtime.

use crate::cli::{validate_session_name, ColabBackend, RESULT_MARKER};
use crate::error::{Error, ErrorKind, Result};
use crate::host::{kill_process_group, Host};
use crate::settings::AuthMode;
use crate::util::{b64_encode, tail, CancelToken};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Fixed mount path on the Colab runtime.
pub const MOUNT_POINT: &str = "/content/drive";
const FOLDERS: [&str; 2] = ["MyDrive", "My Drive"];
const DRIVE_MOUNT_PY: &str = include_str!("../assets/drive_mount.py");
const PYTHON_LOADER: &str = "import base64,sys;s=base64.b64decode(sys.argv.pop(1)).decode();exec(compile(s,'drive_mount.py','exec'),{'__name__':'__main__'})";

const CONSENT: &str = "[colab-mcp] drive consent:";
const REQUESTED: &str = "[colab-mcp] drive consent requested";
const HANDED_OVER: &str = "[colab-mcp] drive consent handed over";
const NOT_HANDED_OVER: &str = "[colab-mcp] drive consent not handed over";
const CANCELLED: &str = "[colab-mcp] drive mount cancelled";
const FAILED: &str = "[colab-mcp] drive consent failed:";
const UNSUPPORTED: &str = "[colab-mcp] unsupported colab CLI";

pub const CONSENT_WAIT: Duration = Duration::from_secs(9 * 60);
const ATTEMPT_LIMIT: Duration = Duration::from_secs(12 * 60);
const MAX_MISSES: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum DriveStep {
    Connecting,
    Consent { url: String },
    Missed,
    Connected { folder: String },
}

/// Pending Google Drive consent confirmations keyed by `(account_id, session)`.
#[derive(Debug, Default)]
pub struct DriveConsents(Mutex<HashMap<(String, String), Sender<()>>>);

impl DriveConsents {
    pub fn confirm(&self, account_id: &str, session: &str) -> Result<()> {
        let tx = self
            .lock()
            .get(&(account_id.to_owned(), session.to_owned()))
            .cloned();
        match tx {
            Some(tx) if tx.send(()).is_ok() => Ok(()),
            _ => Err(Error::invalid(
                "session",
                format!("no Google Drive connection is waiting for confirmation on {session:?}"),
            )),
        }
    }

    pub fn has_pending(&self, account_id: &str, session: &str) -> bool {
        self.lock()
            .contains_key(&(account_id.to_owned(), session.to_owned()))
    }

    fn wait(&self, account_id: &str, session: &str) -> WaitingConsent<'_> {
        let (tx, rx) = mpsc::channel();
        let key = (account_id.to_owned(), session.to_owned());
        self.lock().insert(key.clone(), tx);
        WaitingConsent {
            consents: self,
            key,
            rx,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<(String, String), Sender<()>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct WaitingConsent<'a> {
    consents: &'a DriveConsents,
    key: (String, String),
    rx: Receiver<()>,
}

impl WaitingConsent<'_> {
    fn confirmed(&self) -> bool {
        self.rx.try_recv().is_ok()
    }
}

impl Drop for WaitingConsent<'_> {
    fn drop(&mut self) {
        self.consents.lock().remove(&self.key);
    }
}

pub fn check_snippet() -> String {
    let folders = FOLDERS
        .iter()
        .map(|f| format!("{f:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"import json, os
_root = "{MOUNT_POINT}"
_mounted = False
_mounts = []
try:
    with open("/proc/mounts") as _fh:
        for _line in _fh:
            _f = _line.split()
            if "drive" in _line:
                _mounts.append(_line.strip())
            if len(_f) > 2 and _f[1] == _root and _f[2] == "fuse.drive":
                _mounted = True
except OSError as _e:
    _mounts.append(type(_e).__name__)
try:
    _entries = sorted(os.listdir(_root))[:20]
except OSError as _e:
    _entries = [type(_e).__name__]
_folder = None
for _name in ({folders}, ):
    if _mounted and os.path.isdir(os.path.join(_root, _name)):
        _folder = os.path.join(_root, _name)
        break
print("{RESULT_MARKER}" + json.dumps({{"mounted": _mounted, "folder": _folder, "mounts": _mounts[:5], "entries": _entries}}))
"#
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCheck {
    pub folder: Option<String>,
    pub seen: String,
}

pub fn parse_check(v: &Value) -> Result<DriveCheck> {
    let mounted = v.get("mounted").and_then(Value::as_bool);
    let folder = v.get("folder").and_then(Value::as_str);
    let has_drive_mount = v
        .get("mounts")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let seen = format!(
        "mount_entry={}, expected_folder={}",
        if has_drive_mount { "present" } else { "absent" },
        if folder.is_some() {
            "present"
        } else {
            "missing"
        }
    );
    match (mounted, folder) {
        (Some(true), Some(folder)) => Ok(DriveCheck {
            folder: Some(folder.to_owned()),
            seen,
        }),
        (Some(true), None) => Err(Error::new(
            ErrorKind::DriveNotConnected,
            format!(
                "Drive is mounted at {MOUNT_POINT}, but none of {} exists ({seen})",
                FOLDERS.join(", ")
            ),
        )),
        (Some(false), _) => Ok(DriveCheck { folder: None, seen }),
        (None, _) => Err(Error::new(
            ErrorKind::Parse,
            format!("unexpected Drive check output: {v}"),
        )),
    }
}

pub fn check_drive(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    cancel: &CancelToken,
) -> Result<DriveCheck> {
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &check_snippet(),
        &[],
        60,
        cancel,
    )?;
    let val = out
        .result
        .ok_or_else(|| Error::new(ErrorKind::Parse, "Drive check returned no JSON"))?;
    parse_check(&val)
}

/// Resolve the Python interpreter from the `colab` script's `#!` shebang.
pub fn resolve_colab_python(colab_bin: &Path) -> Result<String> {
    let first_line = std::fs::read_to_string(colab_bin)
        .ok()
        .and_then(|s| s.lines().next().map(str::to_owned))
        .unwrap_or_default();
    if let Some(shebang) = first_line.strip_prefix("#!") {
        let mut parts = shebang.split_whitespace();
        if let Some(first) = parts.next() {
            if first.ends_with("/env") {
                if let Some(prog) = parts.next() {
                    return Ok(prog.to_owned());
                }
            } else {
                return Ok(first.to_owned());
            }
        }
    }
    Err(Error::new(
        ErrorKind::NotInstalled,
        "could not resolve Python interpreter from the colab CLI entrypoint",
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn connect_drive(
    host: &Host,
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    cred_env: &[(String, String)],
    consents: &DriveConsents,
    on_step: &dyn Fn(DriveStep),
    on_handed_over: &dyn Fn(),
    cancel: &CancelToken,
) -> Result<String> {
    validate_session_name(session)?;
    on_step(DriveStep::Connecting);
    if let Some(folder) =
        check_drive(backend, account_id, auth_mode, state_file, session, cancel)?.folder
    {
        on_handed_over();
        on_step(DriveStep::Connected {
            folder: folder.clone(),
        });
        return Ok(folder);
    }
    if backend.is_mock() {
        let waiting = consents.wait(account_id, session);
        on_step(DriveStep::Consent {
            url: "https://accounts.google.com/o/oauth2/mock-colab-drive-consent".into(),
        });
        let started = Instant::now();
        while started.elapsed() < CONSENT_WAIT {
            cancel.check()?;
            if waiting.confirmed() {
                on_handed_over();
                let folder = format!("{MOUNT_POINT}/MyDrive");
                on_step(DriveStep::Connected {
                    folder: folder.clone(),
                });
                return Ok(folder);
            }
            thread::sleep(Duration::from_millis(50));
        }
        return Err(Error::new(
            ErrorKind::DriveNotConnected,
            "timed out waiting for Google Drive consent confirmation",
        ));
    }

    let colab_bin = backend.colab_binary().ok_or_else(|| {
        Error::new(
            ErrorKind::NotInstalled,
            "colab CLI not found; install google-colab-cli",
        )
    })?;
    let python = resolve_colab_python(&colab_bin)?;

    let mut misses = 0u32;
    let mut tried_again = false;
    loop {
        cancel.check()?;
        let args = vec![
            "-P".into(),
            "-c".into(),
            PYTHON_LOADER.into(),
            b64_encode(DRIVE_MOUNT_PY.as_bytes()),
            "--auth=adc".into(),
            "--config".into(),
            state_file.to_string_lossy().into_owned(),
            "drivemount".into(),
            "-s".into(),
            session.to_owned(),
        ];
        let mut child = host.spawn_interactive(&python, &args, cred_env)?;
        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = mpsc::channel::<(bool, String)>();
        if let Some(out) = stdout {
            let tx_out = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(out)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    if tx_out.send((true, line)).is_err() {
                        break;
                    }
                }
            });
        }
        if let Some(err) = stderr {
            let tx_err = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(err)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    if tx_err.send((false, line)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let started = Instant::now();
        let mut waiting: Option<(WaitingConsent<'_>, Instant)> = None;
        let mut consented = false;
        let mut missed = false;
        let mut failed_msg: Option<String> = None;
        let mut unsupported_msg: Option<String> = None;
        let mut diag_lines: Vec<String> = Vec::new();
        let mut sent_cancel = false;
        let mut readers_open = true;

        let kill_and_reap = |mut child: std::process::Child| {
            kill_process_group(&mut child);
            let _ = thread::Builder::new()
                .name("colab-drive-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        };

        let exit_status = loop {
            if cancel.is_cancelled() && !sent_cancel {
                sent_cancel = true;
                if let Some(mut s) = stdin.take() {
                    let _ = writeln!(s, "cancel");
                    let _ = s.flush();
                }
            }
            if let Some((ref w, since)) = waiting {
                if w.confirmed() {
                    consented = true;
                    on_handed_over();
                    if let Some(mut s) = stdin.take() {
                        let _ = writeln!(s, "continue");
                        let _ = s.flush();
                    }
                    waiting = None;
                } else if since.elapsed() >= CONSENT_WAIT {
                    if let Some(mut s) = stdin.take() {
                        let _ = writeln!(s, "cancel");
                        let _ = s.flush();
                    }
                    kill_and_reap(child);
                    return Err(Error::new(
                        ErrorKind::DriveNotConnected,
                        "timed out waiting for Google Drive consent confirmation",
                    ));
                }
            }
            if started.elapsed() >= ATTEMPT_LIMIT {
                kill_and_reap(child);
                return Err(Error::new(
                    ErrorKind::DriveNotConnected,
                    "colab drivemount timed out",
                ));
            }
            if readers_open {
                match rx.recv_timeout(Duration::from_millis(80)) {
                    Ok((is_stdout, line)) => {
                        let trimmed = line.trim();
                        if is_stdout {
                            if let Some(url) = trimmed.strip_prefix(CONSENT).map(str::trim) {
                                if !url.is_empty() {
                                    waiting =
                                        Some((consents.wait(account_id, session), Instant::now()));
                                    on_step(DriveStep::Consent {
                                        url: url.to_owned(),
                                    });
                                }
                                continue;
                            }
                            if trimmed.starts_with(REQUESTED) || trimmed.starts_with(HANDED_OVER) {
                                on_handed_over();
                                continue;
                            }
                            if trimmed.starts_with(NOT_HANDED_OVER) {
                                missed = true;
                                continue;
                            }
                            if trimmed.starts_with(CANCELLED) {
                                kill_and_reap(child);
                                return Err(Error::new(
                                    ErrorKind::Cancelled,
                                    "Google Drive connection cancelled",
                                ));
                            }
                            if let Some(why) = trimmed.strip_prefix(FAILED) {
                                failed_msg = Some(why.trim().to_owned());
                                continue;
                            }
                            if trimmed.starts_with(UNSUPPORTED) {
                                unsupported_msg = Some(trimmed.to_owned());
                                continue;
                            }
                        }
                        if !trimmed.is_empty() {
                            diag_lines.push(trimmed.to_owned());
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(Some(st)) = child.try_wait() {
                            break st;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        readers_open = false;
                        if let Ok(Some(st)) = child.try_wait() {
                            break st;
                        }
                    }
                }
            } else {
                if let Ok(Some(st)) = child.try_wait() {
                    break st;
                }
                if cancel.is_cancelled() {
                    kill_and_reap(child);
                    return Err(Error::new(
                        ErrorKind::Cancelled,
                        "Google Drive connection cancelled",
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
        };
        let status = exit_status.code();
        if cancel.is_cancelled() {
            return Err(Error::new(
                ErrorKind::Cancelled,
                "Google Drive connection cancelled",
            ));
        }
        if let Some(msg) = unsupported_msg {
            return Err(Error::new(ErrorKind::DriveNotConnected, msg));
        }
        if missed {
            misses += 1;
            if misses >= MAX_MISSES {
                return Err(Error::new(
                    ErrorKind::DriveNotConnected,
                    format!("Colab did not receive Drive consent after {misses} attempts"),
                ));
            }
            on_step(DriveStep::Missed);
            on_step(DriveStep::Connecting);
            continue;
        }
        if let Some(msg) = failed_msg {
            return Err(Error::new(ErrorKind::DriveNotConnected, msg));
        }
        if status != Some(0) {
            return Err(Error::new(
                ErrorKind::DriveNotConnected,
                format!(
                    "colab drivemount failed: {}",
                    tail(&diag_lines.join("\n"), 500)
                ),
            ));
        }
        let check = check_drive(backend, account_id, auth_mode, state_file, session, cancel)?;
        if let Some(folder) = check.folder {
            on_handed_over();
            on_step(DriveStep::Connected {
                folder: folder.clone(),
            });
            return Ok(folder);
        }
        if consented && !tried_again {
            tried_again = true;
            on_step(DriveStep::Connecting);
            continue;
        }
        return Err(Error::new(
            ErrorKind::DriveNotConnected,
            format!(
                "Drive is not mounted at {MOUNT_POINT} ({}); {}",
                check.seen,
                tail(&diag_lines.join("\n"), 400)
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::ADC_ACCOUNT_ID;
    use crate::mock::MockBackend;
    use std::sync::Arc;

    #[test]
    fn parse_check_handles_mounted_unmounted_and_missing_mydrive() {
        let ok = parse_check(&serde_json::json!({
            "mounted": true,
            "folder": "/content/drive/MyDrive",
            "mounts": ["drive /content/drive fuse.drive rw 0 0"],
            "entries": ["MyDrive"]
        }))
        .unwrap();
        assert_eq!(ok.folder.as_deref(), Some("/content/drive/MyDrive"));

        let unmounted = parse_check(&serde_json::json!({
            "mounted": false,
            "folder": null,
            "mounts": [],
            "entries": []
        }))
        .unwrap();
        assert_eq!(unmounted.folder, None);

        let broken = parse_check(&serde_json::json!({
            "mounted": true,
            "folder": null,
            "mounts": ["drive /content/drive fuse.drive rw 0 0"],
            "entries": ["PrivateClientFolder", "SecretTaxDocs"]
        }))
        .unwrap_err();
        assert_eq!(broken.kind, ErrorKind::DriveNotConnected);
        assert!(
            !broken.message.contains("PrivateClientFolder")
                && !broken.message.contains("SecretTaxDocs"),
            "CWE-209: Drive check error must not leak unrelated directory names: {}",
            broken.message
        );
    }

    #[test]
    fn mock_drive_consent_flow_waits_for_confirmation() {
        let mock = MockBackend::demo();
        let consents = Arc::new(DriveConsents::default());
        let consents_confirm = consents.clone();
        let steps = Arc::new(Mutex::new(Vec::new()));
        let steps_rec = steps.clone();
        let handed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handed_rec = handed.clone();

        let folder = connect_drive(
            &Host::denied(),
            &mock,
            ADC_ACCOUNT_ID,
            AuthMode::Adc,
            Path::new("mock.json"),
            "c-g4-train",
            &[],
            &consents,
            &|step| {
                if matches!(step, DriveStep::Consent { .. }) {
                    consents_confirm
                        .confirm(ADC_ACCOUNT_ID, "c-g4-train")
                        .unwrap();
                }
                steps_rec.lock().unwrap().push(step);
            },
            &|| handed_rec.store(true, std::sync::atomic::Ordering::SeqCst),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(folder, "/content/drive/MyDrive");
        assert!(handed.load(std::sync::atomic::Ordering::SeqCst));
        let recorded = steps.lock().unwrap();
        assert!(recorded
            .iter()
            .any(|s| matches!(s, DriveStep::Consent { .. })));
        assert!(recorded
            .iter()
            .any(|s| matches!(s, DriveStep::Connected { .. })));
    }
}
