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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodePoll {
    pub found: bool,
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
def _cmcp_alive(pid, start):
    f = _cmcp_stat(pid)
    return f is not None and f[0] not in ("Z", "X") and (not start or f[19] == start)
def _cmcp_pid(d):
    try:
        with open(d + "/pid") as fh:
            pid, start = (fh.read().split() + [""])[:2]
        return int(pid), start
    except Exception:
        return None, ""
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
    with open("/proc/%d/stat" % _p.pid) as _fh:
        _start = _fh.read().rsplit(")", 1)[1].split()[19]
except Exception:
    _start = ""
with open(_d + "/pid", "w") as _fh:
    _fh.write("%d %s" % (_p.pid, _start))
print("{RESULT_MARKER}" + json.dumps({{"dir": _d, "pid": _p.pid}}))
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
_pid, _start = _cmcp_pid(_d)
_running = _pid is not None and _cmcp_alive(_pid, _start)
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
print("{RESULT_MARKER}" + json.dumps({{"found": _found, "running": _running, "exit_code": _code, "output": _out, "offset": _new, "size": _size, "skipped": _skip}}))
"#
    )
}

pub fn code_stop_snippet() -> String {
    format!(
        r#"import json, os, signal, time
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_CODE_RUN_ID}")
{PROC_HELPERS}
def _cmcp_group_left(pgid):
    for n in os.listdir("/proc"):
        f = _cmcp_stat(int(n)) if n.isdigit() else None
        if f is not None and f[2] == str(pgid) and f[0] not in ("Z", "X"):
            return True
    return False
_signalled = False
_pid, _start = _cmcp_pid(_d)
if _pid is not None and _cmcp_alive(_pid, _start):
    try:
        os.killpg(_pid, signal.SIGTERM)
        _signalled = True
    except ProcessLookupError:
        pass
    if _signalled:
        _deadline = time.monotonic() + {CODE_STOP_GRACE_SECS}
        while time.monotonic() < _deadline and _cmcp_group_left(_pid):
            time.sleep(0.1)
        if _cmcp_group_left(_pid):
            try:
                os.killpg(_pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
print("{RESULT_MARKER}" + json.dumps({{"signalled": _signalled}}))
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
    Ok(CodeLaunch { dir, pid })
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
    Ok(CodePoll {
        found: val.get("found").and_then(Value::as_bool).unwrap_or(false),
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
    Ok(out
        .result
        .and_then(|v| v.get("signalled").and_then(Value::as_bool))
        .unwrap_or(false))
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
}
