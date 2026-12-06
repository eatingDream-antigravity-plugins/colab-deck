//! [DP7.4] Detached remote Python/Bash code execution on an active Colab runtime.
//!
//! Runs user code as a detached process in `/content` outside the single Jupyter
//! kernel so long-running commands never block watchdogs, polls, or other `colab exec`
//! calls. Streams output incrementally with UTF-8 boundary preservation and stops
//! the full process group (`SIGTERM` -> 5 s grace -> `SIGKILL`).

use crate::cli::{ColabBackend, RESULT_MARKER};
use crate::error::{Error, ErrorKind, Result};
use crate::settings::AuthMode;
use crate::util::{b64_encode, redact_secrets, CancelToken};
use crate::watchdog::VM_BASE;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// Maximum accepted source code payload size (256 KiB).
pub const MAX_CODE_BYTES: usize = 256 * 1024;
/// Maximum concurrent detached code executions tracked by the coordinator.
pub const RUNNING_CODE_LIMIT: usize = 4;
/// Tail of stdout+stderr retained in memory per run (64 KiB; full log stays on VM).
pub const OUTPUT_KEPT: usize = 64 * 1024;
/// Default working directory on the Colab VM.
pub const CODE_WORKDIR: &str = "/content";
/// Output log filename inside the run directory on the VM.
pub const CODE_OUTPUT: &str = "output.log";

const CODE_CHUNK: u64 = 16 * 1024;
const CODE_BACKLOG: u64 = 4 * CODE_CHUNK;
pub const CODE_STOP_GRACE_SECS: u32 = 5;

const ENV_CODE_RUN_ID: &str = "CMCP_CODE_RUN_ID";
const ENV_CODE_OFFSET: &str = "CMCP_CODE_OFFSET";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeLanguage {
    Python,
    Bash,
}

impl CodeLanguage {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => Some(Self::Python),
            "bash" | "sh" | "shell" => Some(Self::Bash),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Bash => "bash",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeRunInfo {
    pub exec_id: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub language: CodeLanguage,
    pub code_bytes: usize,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    pub output: String,
    pub output_skipped_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub started_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeLaunch {
    pub dir: String,
    pub pid: u64,
    pub pgid: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodePoll {
    pub found: bool,
    pub missing: bool,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub offset: u64,
    pub size: u64,
    pub skipped: u64,
}

const PROC_HELPERS: &str = r#"def _cmcp_stat(pid):
    try:
        with open("/proc/%d/stat" % pid) as fh:
            return fh.read().rsplit(")", 1)[1].split()
    except Exception:
        return None
def _cmcp_meta(d):
    try:
        with open(d + "/meta.json") as fh:
            m = json.load(fh)
        pid = m.get("pid")
        pgid = m.get("pgid", pid)
        start = str(m.get("start") or "")
        return (int(pid) if pid is not None else None), (int(pgid) if pgid is not None else None), start, True
    except Exception:
        pass
    try:
        with open(d + "/pid") as fh:
            pid, start = (fh.read().split() + [""])[:2]
        p = int(pid)
        return p, p, start, False
    except Exception:
        return None, None, "", False
def _cmcp_group_active(pgid, pid=None, start=""):
    if pgid is None or pgid <= 1:
        return False
    if pid is not None and start:
        lf = _cmcp_stat(pid)
        if lf is not None and len(lf) >= 20 and lf[19] != start:
            return False
    pg = str(pgid)
    start_int = int(start) if start.isdecimal() else None
    for n in os.listdir("/proc"):
        if not n.isdecimal():
            continue
        f = _cmcp_stat(int(n))
        if f is None or len(f) < 20 or f[0] in ("Z", "X") or f[2] != pg:
            continue
        if start_int is not None and f[19].isdecimal() and int(f[19]) < start_int:
            continue
        return True
    return False
"#;

pub fn validate_exec_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Error::invalid("exec_id", "invalid code execution id"))
    }
}

pub fn validate_code_payload(code: &str) -> Result<()> {
    if code.trim().is_empty() {
        return Err(Error::invalid("code", "there is no code to run"));
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(Error::invalid(
            "code",
            format!(
                "code is {} bytes, exceeding the {MAX_CODE_BYTES}-byte limit",
                code.len()
            ),
        ));
    }
    Ok(())
}

pub fn code_launch_snippet(language: CodeLanguage, code: &[u8]) -> String {
    let b64 = b64_encode(code);
    let (file, command) = match language {
        CodeLanguage::Python => ("code.py", r#"[sys.executable, "-u", _path]"#),
        CodeLanguage::Bash => ("code.sh", r#"["bash", _path]"#),
    };
    format!(
        r#"import base64, json, os, shlex, subprocess, sys
os.umask(0o077)
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_CODE_RUN_ID}")
os.makedirs(_d, mode=0o700, exist_ok=True)
_path = _d + "/{file}"
with open(_path, "wb") as _fh:
    _fh.write(base64.b64decode("{b64}"))
_x = shlex.quote(_d + "/exit")
_wrap = '"$@"; echo $? > %s.tmp && mv %s.tmp %s' % (_x, _x, _x)
_env = {{k: v for k, v in os.environ.items() if not k.startswith("CMCP_") and not k.startswith("PLUGIN_")}}
_env["PYTHONUNBUFFERED"] = "1"
_cwd = "{CODE_WORKDIR}" if os.path.isdir("{CODE_WORKDIR}") else _d
with open(_d + "/{CODE_OUTPUT}", "ab") as _log:
    _p = subprocess.Popen(["/bin/sh", "-c", _wrap, "sh"] + {command}, cwd=_cwd, env=_env,
                          stdin=subprocess.DEVNULL, stdout=_log, stderr=subprocess.STDOUT,
                          start_new_session=True, close_fds=True)
del _env
try:
    _pgid = os.getpgid(_p.pid)
except Exception:
    _pgid = _p.pid
try:
    with open("/proc/%d/stat" % _p.pid) as _fh:
        _start = _fh.read().rsplit(")", 1)[1].split()[19]
except Exception:
    _start = ""
with open(_d + "/meta.json.tmp", "w") as _fh:
    json.dump({{"pid": _p.pid, "pgid": _pgid, "start": _start}}, _fh)
os.replace(_d + "/meta.json.tmp", _d + "/meta.json")
with open(_d + "/pid.tmp", "w") as _fh:
    _fh.write("%d %s" % (_p.pid, _start))
os.replace(_d + "/pid.tmp", _d + "/pid")
print("{RESULT_MARKER}" + json.dumps({{"dir": _d, "pid": _p.pid, "pgid": _pgid}}))
"#
    )
}

pub fn code_poll_snippet() -> String {
    format!(
        r#"import json, os
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_CODE_RUN_ID}")
_off = int(os.environ.pop("{ENV_CODE_OFFSET}", "0") or 0)
{PROC_HELPERS}
_found = os.path.isdir(_d)
_pid, _pgid, _start, _has_meta = _cmcp_meta(_d)
_missing = (not _found) or (not _has_meta and _pid is None)
_running = (not _missing) and _cmcp_group_active(_pgid, _pid, _start)
_code = None
if not _running:
    try:
        with open(_d + "/exit") as _fh:
            _code = int(_fh.read().strip())
    except Exception:
        _code = None
_out, _new, _size, _skip = "", _off, 0, 0
try:
    with open(_d + "/{CODE_OUTPUT}", "rb") as _fh:
        _size = os.fstat(_fh.fileno()).st_size
        if _off > _size:
            _off = 0
        if _size - _off > {CODE_BACKLOG}:
            _skip = _size - {CODE_BACKLOG} - _off
        _fh.seek(_off + _skip)
        _chunk = _fh.read({CODE_CHUNK})
        _size = max(_size, os.fstat(_fh.fileno()).st_size)
        _new = _off + _skip + len(_chunk)
        if _skip:
            _head = _chunk.find(b"\n") + 1
            if not _head:
                while _head < min(3, len(_chunk)) and _chunk[_head] & 0xC0 == 0x80:
                    _head += 1
            _skip += _head
            _chunk = _chunk[_head:]
        _tail = _chunk.rfind(b"\n") + 1
        if _new < _size and _tail:
            _new -= len(_chunk) - _tail
            _chunk = _chunk[:_tail]
        elif _new < _size or _running:
            _cut = len(_chunk)
            for _i in range(1, min(4, len(_chunk)) + 1):
                _b = _chunk[-_i]
                if _b & 0xC0 != 0x80:
                    if (1 if _b < 0x80 else 2 if _b < 0xE0 else 3 if _b < 0xF0 else 4) > _i:
                        _cut -= _i
                    break
            _new -= len(_chunk) - _cut
            _chunk = _chunk[:_cut]
        _out = _chunk.decode("utf-8", "replace")
except FileNotFoundError:
    pass
print("{RESULT_MARKER}" + json.dumps({{"found": _found, "missing": _missing, "running": _running, "exit_code": _code, "output": _out, "offset": _new, "size": _size, "skipped": _skip}}))
"#
    )
}

pub fn code_stop_snippet() -> String {
    format!(
        r#"import json, os, signal, time
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_CODE_RUN_ID}")
{PROC_HELPERS}
_signalled = False
_pid, _pgid, _start, _has_meta = _cmcp_meta(_d)
if _pgid is not None and _pgid > 1 and _cmcp_group_active(_pgid, _pid, _start):
    try:
        os.killpg(_pgid, signal.SIGTERM)
        _signalled = True
    except ProcessLookupError:
        pass
    if _signalled:
        _deadline = time.monotonic() + {CODE_STOP_GRACE_SECS}
        while time.monotonic() < _deadline and _cmcp_group_active(_pgid, _pid, _start):
            time.sleep(0.1)
        if _cmcp_group_active(_pgid, _pid, _start):
            try:
                os.killpg(_pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            _kill_deadline = time.monotonic() + 2.0
            while time.monotonic() < _kill_deadline and _cmcp_group_active(_pgid, _pid, _start):
                time.sleep(0.1)
_stopped = not _cmcp_group_active(_pgid, _pid, _start)
print("{RESULT_MARKER}" + json.dumps({{"signalled": _signalled, "stopped": _stopped}}))
"#
    )
}

#[allow(clippy::too_many_arguments)]
pub fn launch_code_detached(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    exec_id: &str,
    language: CodeLanguage,
    code: &str,
    cancel: &CancelToken,
) -> Result<CodeLaunch> {
    validate_exec_id(exec_id)?;
    validate_code_payload(code)?;
    let snippet = code_launch_snippet(language, code.as_bytes());
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &snippet,
        &[(ENV_CODE_RUN_ID.into(), exec_id.to_owned())],
        45,
        cancel,
    )?;
    let val = out
        .result
        .ok_or_else(|| Error::new(ErrorKind::Parse, "code launcher returned no JSON"))?;
    let dir = val
        .get("dir")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new(ErrorKind::Parse, "code launcher missing dir"))?
        .to_owned();
    let pid = val
        .get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::new(ErrorKind::Parse, "code launcher missing pid"))?;
    let pgid = val.get("pgid").and_then(Value::as_u64).unwrap_or(pid);
    Ok(CodeLaunch { dir, pid, pgid })
}

#[allow(clippy::too_many_arguments)]
pub fn poll_code_run(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    exec_id: &str,
    offset: u64,
    secrets: &[String],
    cancel: &CancelToken,
) -> Result<CodePoll> {
    validate_exec_id(exec_id)?;
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &code_poll_snippet(),
        &[
            (ENV_CODE_RUN_ID.into(), exec_id.to_owned()),
            (ENV_CODE_OFFSET.into(), offset.to_string()),
        ],
        30,
        cancel,
    )?;
    let val = out
        .result
        .ok_or_else(|| Error::new(ErrorKind::Parse, "code poll returned no JSON"))?;
    let raw_output = val
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let found = val.get("found").and_then(Value::as_bool).unwrap_or(false);
    let missing = val
        .get("missing")
        .and_then(Value::as_bool)
        .unwrap_or(!found);
    Ok(CodePoll {
        found,
        missing,
        running: val.get("running").and_then(Value::as_bool).unwrap_or(false),
        exit_code: val
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok()),
        output: redact_secrets(raw_output, secrets),
        offset: val.get("offset").and_then(Value::as_u64).unwrap_or(offset),
        size: val.get("size").and_then(Value::as_u64).unwrap_or(0),
        skipped: val.get("skipped").and_then(Value::as_u64).unwrap_or(0),
    })
}

pub fn cancel_code_run(
    backend: &dyn ColabBackend,
    account_id: &str,
    auth_mode: AuthMode,
    state_file: &Path,
    session: &str,
    exec_id: &str,
) -> Result<bool> {
    validate_exec_id(exec_id)?;
    let out = backend.exec_code(
        account_id,
        auth_mode,
        state_file,
        session,
        &code_stop_snippet(),
        &[(ENV_CODE_RUN_ID.into(), exec_id.to_owned())],
        20,
        &CancelToken::new(),
    )?;
    let val = out
        .result
        .ok_or_else(|| Error::new(ErrorKind::Parse, "code cancel returned no JSON"))?;
    let stopped = val.get("stopped").and_then(Value::as_bool).unwrap_or(false);
    let signalled = val
        .get("signalled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(stopped || signalled)
}

/// Append a poll chunk to a bounded `OUTPUT_KEPT` buffer, tracking skipped bytes accurately.
pub fn append_bounded_output(
    buf: &mut String,
    skipped_total: &mut u64,
    offset: &mut u64,
    poll: &CodePoll,
) {
    if poll.skipped > 0 {
        *skipped_total = *offset;
        buf.clear();
    }
    *offset = poll.offset;
    *skipped_total = skipped_total.saturating_add(poll.skipped);
    buf.push_str(&poll.output);
    if buf.len() > OUTPUT_KEPT {
        let mut cut = buf.len() - OUTPUT_KEPT;
        while !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
        *skipped_total = skipped_total.saturating_add(cut as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_language_id_and_payload_limits() {
        assert_eq!(CodeLanguage::parse("python"), Some(CodeLanguage::Python));
        assert_eq!(CodeLanguage::parse("bash"), Some(CodeLanguage::Bash));
        assert_eq!(CodeLanguage::parse("ruby"), None);
        assert!(validate_exec_id("exec-1-2").is_ok());
        assert!(validate_exec_id("../evil").is_err());
        assert!(validate_code_payload("   \n").is_err());
        assert!(validate_code_payload("print(1)").is_ok());
        assert!(validate_code_payload(&"x".repeat(MAX_CODE_BYTES + 1)).is_err());
    }

    #[test]
    fn bounded_output_trims_on_utf8_boundaries_and_tracks_skipped() {
        let mut buf = String::new();
        let mut skipped = 0u64;
        let mut offset = 0u64;
        let big = "你好".repeat(OUTPUT_KEPT / 2); // 3 * (OUTPUT_KEPT / 2) bytes > OUTPUT_KEPT
        let poll = CodePoll {
            found: true,
            missing: false,
            running: false,
            exit_code: Some(0),
            output: big.clone(),
            offset: big.len() as u64,
            size: big.len() as u64,
            skipped: 0,
        };
        append_bounded_output(&mut buf, &mut skipped, &mut offset, &poll);
        assert!(buf.len() <= OUTPUT_KEPT);
        assert!(skipped > 0);
        assert_eq!(buf.len() as u64 + skipped, big.len() as u64);
    }

    struct StubExecBackend {
        reply: Option<Value>,
    }

    impl ColabBackend for StubExecBackend {
        fn is_mock(&self) -> bool {
            false
        }
        fn check_env(&self, _: AuthMode) -> crate::cli::EnvironmentCheck {
            unimplemented!()
        }
        fn sessions(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &CancelToken,
        ) -> Result<Vec<crate::cli::ServerSession>> {
            unimplemented!()
        }
        fn usage(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &CancelToken,
        ) -> Result<crate::cli::UsageReading> {
            unimplemented!()
        }
        fn create_session(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: crate::settings::Accelerator,
            _: bool,
            _: &CancelToken,
        ) -> Result<String> {
            unimplemented!()
        }
        fn probe_hardware(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<crate::cli::HardwareProbe> {
            unimplemented!()
        }
        fn stop_session(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<crate::cli::StopOutcome> {
            unimplemented!()
        }
        fn reap_endpoint(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<bool> {
            unimplemented!()
        }
        fn restart_kernel(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<()> {
            unimplemented!()
        }
        fn session_url(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<String> {
            unimplemented!()
        }
        fn exec_code(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &str,
            _: &[(String, String)],
            _: u32,
            _: &CancelToken,
        ) -> Result<crate::cli::ExecOutput> {
            Ok(crate::cli::ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                result: self.reply.clone(),
            })
        }
        fn colab_binary(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    #[test]
    fn python_pgid_snippets_compile_and_contain_expected_guards() {
        let launch_py = code_launch_snippet(CodeLanguage::Python, b"print('hi')\n");
        let launch_sh = code_launch_snippet(CodeLanguage::Bash, b"sleep 1 &\n");
        let poll = code_poll_snippet();
        let stop = code_stop_snippet();

        for (label, script) in [
            ("launch_py", &launch_py),
            ("launch_sh", &launch_sh),
            ("poll", &poll),
            ("stop", &stop),
        ] {
            let mut child = std::process::Command::new("python3")
                .args(["-c", "import ast, sys; ast.parse(sys.stdin.read())"])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("python3 must be available to syntax-check snippets");
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{label} snippet failed Python AST parse: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        assert!(launch_sh.contains("start_new_session=True"));
        assert!(launch_sh.contains("meta.json"));
        assert!(launch_sh.contains("\"pgid\""));
        assert!(launch_sh.contains("/pid"));

        assert!(poll.contains("_cmcp_group_active"));
        assert!(poll.contains("(\"Z\", \"X\")"));
        assert!(poll.contains("\"missing\""));

        assert!(stop.contains("_cmcp_meta"));
        assert!(stop.contains("_cmcp_group_active"));
        assert!(stop.contains("os.killpg(_pgid, signal.SIGTERM)"));
        assert!(stop.contains("os.killpg(_pgid, signal.SIGKILL)"));
        assert!(stop.contains("\"stopped\""));
    }

    #[test]
    fn poll_and_cancel_parse_missing_pgid_and_stopped_fields() {
        let state = Path::new("/nonexistent");
        let cancel = CancelToken::new();

        let missing_backend = StubExecBackend {
            reply: Some(serde_json::json!({
                "found": false,
                "missing": true,
                "running": false,
                "exit_code": null,
                "output": "",
                "offset": 0,
                "size": 0,
                "skipped": 0
            })),
        };
        let poll = poll_code_run(
            &missing_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1",
            0,
            &[],
            &cancel,
        )
        .unwrap();
        assert!(!poll.found);
        assert!(poll.missing);
        assert!(!poll.running);

        // Run dir exists but meta.json missing => missing: true even when found: true
        let partial_dir_backend = StubExecBackend {
            reply: Some(serde_json::json!({
                "found": true,
                "missing": true,
                "running": false,
                "exit_code": null,
                "output": "",
                "offset": 0,
                "size": 0,
                "skipped": 0
            })),
        };
        let poll = poll_code_run(
            &partial_dir_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1",
            0,
            &[],
            &cancel,
        )
        .unwrap();
        assert!(poll.found);
        assert!(poll.missing);

        // Omitted missing field defaults to !found for compatibility
        let legacy_backend = StubExecBackend {
            reply: Some(serde_json::json!({
                "found": true,
                "running": true,
                "output": "hi\n",
                "offset": 3,
                "size": 3,
                "skipped": 0
            })),
        };
        let poll = poll_code_run(
            &legacy_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1",
            0,
            &[],
            &cancel,
        )
        .unwrap();
        assert!(poll.found);
        assert!(!poll.missing);
        assert!(poll.running);

        let stopped_backend = StubExecBackend {
            reply: Some(serde_json::json!({ "signalled": false, "stopped": true })),
        };
        assert!(cancel_code_run(
            &stopped_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1"
        )
        .unwrap());

        let still_alive_backend = StubExecBackend {
            reply: Some(serde_json::json!({ "signalled": false, "stopped": false })),
        };
        assert!(!cancel_code_run(
            &still_alive_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1"
        )
        .unwrap());

        let empty_backend = StubExecBackend { reply: None };
        assert_eq!(
            cancel_code_run(&empty_backend, "adc", AuthMode::Adc, state, "s1", "exec-1")
                .unwrap_err()
                .kind,
            ErrorKind::Parse
        );

        let launch_backend = StubExecBackend {
            reply: Some(serde_json::json!({ "dir": "/tmp/d", "pid": 42, "pgid": 42 })),
        };
        let launched = launch_code_detached(
            &launch_backend,
            "adc",
            AuthMode::Adc,
            state,
            "s1",
            "exec-1",
            CodeLanguage::Bash,
            "echo hi",
            &cancel,
        )
        .unwrap();
        assert_eq!(launched.pid, 42);
        assert_eq!(launched.pgid, 42);
    }
}
