//! Canonical MCP protocol negotiation, strict SEP-1865 Apps UI extension checks,
//! shared tool visibility enforcement, bounded stdio framing, and JSON-RPC 2.0 dispatch.

use serde_json::{json, Map, Value};
use std::io::{self, BufRead, Write};

/// Supported MCP protocol versions in descending preference order.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Latest MCP protocol version supported by this kit.
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// SEP-1865 MCP Apps UI extension identifier.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";

/// Canonical MIME type required by SEP-1865 for MCP App HTML resources.
pub const APP_MIME: &str = "text/html;profile=mcp-app";

/// JSON-RPC 2.0 Parse Error code.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC 2.0 Invalid Request code.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC 2.0 Method Not Found code.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 2.0 Invalid Params code.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC 2.0 Internal Error code.
pub const INTERNAL_ERROR: i64 = -32603;

/// Result of reading a single newline-delimited frame with a caller-enforced byte cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedFrame {
    /// A complete UTF-8 line (without trailing `\n` or `\r\n`) within `max_bytes`.
    Line(String),
    /// A line exceeded `max_bytes`; excess bytes up to the terminating newline were drained.
    TooLarge,
    /// Clean EOF with zero unread bytes.
    Eof,
}

/// Reads one newline-delimited UTF-8 frame up to `max_bytes`, draining oversized frames
/// up to `\n` without allocating beyond `max_bytes`.
///
/// Consumers choose their own frame cap (e.g. `1 MiB`, `4 MiB`, `16 MiB`) while sharing
/// consistent `EINTR`, CRLF-boundary, and UTF-8 handling.
pub fn read_bounded_frame<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    scratch: &mut Vec<u8>,
) -> io::Result<BoundedFrame> {
    scratch.clear();
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            if scratch.is_empty() {
                return Ok(BoundedFrame::Eof);
            }
            if scratch.last() == Some(&b'\r') {
                scratch.pop();
            }
            break;
        }
        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            let line_end = if nl_pos > 0 && buf[nl_pos - 1] == b'\r' {
                nl_pos - 1
            } else {
                nl_pos
            };
            let trailing_cr = nl_pos == 0 && scratch.last() == Some(&b'\r');
            let effective_len = scratch
                .len()
                .saturating_sub(usize::from(trailing_cr))
                .saturating_add(line_end);
            if effective_len > max_bytes {
                reader.consume(nl_pos + 1);
                scratch.clear();
                return Ok(BoundedFrame::TooLarge);
            }
            if trailing_cr {
                scratch.pop();
            }
            scratch.extend_from_slice(&buf[..line_end]);
            reader.consume(nl_pos + 1);
            break;
        }

        if scratch.len() > max_bytes {
            // Only a trailing `\r` at `max_bytes + 1` can survive to here; since `buf` is
            // non-empty and contains no `\n`, the frame is strictly larger than `max_bytes`.
            drain_to_newline(reader)?;
            scratch.clear();
            return Ok(BoundedFrame::TooLarge);
        }

        let remaining_allow = max_bytes.saturating_add(1).saturating_sub(scratch.len());
        let take = buf.len().min(remaining_allow);
        scratch.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if scratch.len() > max_bytes {
            if scratch.len() == max_bytes.saturating_add(1) && scratch.last() == Some(&b'\r') {
                // Defer TooLarge until the next chunk reveals whether `\n` immediately follows.
                continue;
            }
            drain_to_newline(reader)?;
            scratch.clear();
            return Ok(BoundedFrame::TooLarge);
        }
    }

    let raw = std::mem::take(scratch);
    match String::from_utf8(raw) {
        Ok(line) => Ok(BoundedFrame::Line(line)),
        Err(err) => {
            *scratch = err.into_bytes();
            scratch.clear();
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UTF-8 in JSON-RPC frame",
            ))
        }
    }
}

fn drain_to_newline<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let buf = match reader.fill_buf() {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(pos) = buf.iter().position(|&c| c == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let n = buf.len();
        reader.consume(n);
    }
}

/// Serializes a JSON-RPC message directly as one newline-delimited frame and flushes `writer`.
pub fn write_jsonrpc_frame<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Negotiated per-connection MCP session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpSession {
    pub protocol_version: &'static str,
    pub apps_capable: bool,
    pub initialized: bool,
}

impl Default for McpSession {
    fn default() -> Self {
        Self {
            protocol_version: LATEST_PROTOCOL_VERSION,
            apps_capable: false,
            initialized: false,
        }
    }
}

impl McpSession {
    /// Negotiates protocol version and SEP-1865 MCP Apps capability from `initialize` params.
    ///
    /// If the session is already initialized, returns the frozen negotiated state without mutation.
    pub fn negotiate(&mut self, init_params: &Value) -> (&'static str, bool) {
        if self.initialized {
            return (self.protocol_version, self.apps_capable);
        }
        let requested = init_params.get("protocolVersion").and_then(Value::as_str);
        self.protocol_version = negotiate_protocol_version(requested);
        self.apps_capable = client_supports_mcp_apps(init_params);
        self.initialized = true;
        (self.protocol_version, self.apps_capable)
    }

    /// Strict MCP `initialize` validation and negotiation.
    ///
    /// Rejects duplicate `initialize` calls (`self.initialized == true`), non-object params,
    /// or missing/invalid `protocolVersion`, `capabilities`, or `clientInfo.name` without mutation.
    pub fn try_negotiate(
        &mut self,
        init_params: &Value,
    ) -> Result<(&'static str, bool), &'static str> {
        if self.initialized {
            return Err("session is already initialized");
        }
        let Some(obj) = init_params.as_object() else {
            return Err("initialize params must be an object");
        };
        let requested = obj
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("initialize params missing string protocolVersion")?;
        if !obj.get("capabilities").is_some_and(Value::is_object) {
            return Err("initialize params missing object capabilities");
        }
        let client_name_ok = obj
            .get("clientInfo")
            .and_then(Value::as_object)
            .and_then(|ci| ci.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !client_name_ok {
            return Err("initialize params missing clientInfo.name");
        }
        self.protocol_version = negotiate_protocol_version(Some(requested));
        self.apps_capable = client_supports_mcp_apps(init_params);
        self.initialized = true;
        Ok((self.protocol_version, self.apps_capable))
    }

    /// Returns `true` if the negotiated MCP protocol version permits JSON-RPC batch arrays.
    ///
    /// MCP removed JSON-RPC batching starting in `2025-06-18`.
    pub fn supports_jsonrpc_batch(&self) -> bool {
        matches!(self.protocol_version, "2025-03-26" | "2024-11-05")
    }
}

/// Trusted origin of a `tools/call` invocation for caller-aware authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCaller {
    /// Invoked by the host model/agent session.
    Model,
    /// Invoked by an embedded SEP-1865 MCP App view over the host bridge.
    App,
}

/// Tool visibility class for shared `tools/list` and `tools/call` enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolVisibility {
    /// Available to both model clients and MCP Apps views.
    ModelAndApp,
    /// Model-only tool (`_meta.ui.visibility: ["model"]`); hidden from app-only callers.
    ModelOnly,
    /// App-only tool (`_meta.ui.visibility: ["app"]`); requires SEP-1865 `apps_capable`.
    AppOnly,
    /// Fail-closed visibility when `_meta.ui.visibility` is present but malformed (non-array)
    /// or contains neither `"model"` nor `"app"`.
    Hidden,
}

impl ToolVisibility {
    /// Returns `true` if a tool with this visibility may be exposed in `tools/list`.
    pub fn is_allowed(self, apps_capable: bool) -> bool {
        match self {
            Self::ModelAndApp | Self::ModelOnly => true,
            Self::AppOnly => apps_capable,
            Self::Hidden => false,
        }
    }

    /// Caller-aware authorization check distinguishing model calls from embedded MCP App calls.
    pub fn is_callable_by(self, caller: ToolCaller, apps_capable: bool) -> bool {
        match (self, caller) {
            (Self::ModelAndApp | Self::ModelOnly, ToolCaller::Model) => true,
            (Self::ModelAndApp | Self::AppOnly, ToolCaller::App) => apps_capable,
            _ => false,
        }
    }

    /// Infers tool visibility from a serialized MCP tool definition's `_meta.ui.visibility`.
    pub fn from_tool_json(tool: &Value) -> Self {
        let vis = tool
            .get("_meta")
            .and_then(|m| m.get("ui"))
            .and_then(|u| u.get("visibility"));
        match vis {
            None => Self::ModelAndApp,
            Some(Value::Array(arr)) => {
                let mut has_app = false;
                let mut has_model = false;
                for v in arr {
                    match v.as_str() {
                        Some("app") => has_app = true,
                        Some("model") => has_model = true,
                        _ => {}
                    }
                }
                match (has_model, has_app) {
                    (true, true) => Self::ModelAndApp,
                    (false, true) => Self::AppOnly,
                    (true, false) => Self::ModelOnly,
                    (false, false) => Self::Hidden,
                }
            }
            Some(_) => Self::Hidden,
        }
    }
}

/// Negotiates an MCP protocol version against [`SUPPORTED_PROTOCOL_VERSIONS`].
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &supported in SUPPORTED_PROTOCOL_VERSIONS {
            if supported == req {
                return supported;
            }
        }
    }
    LATEST_PROTOCOL_VERSION
}

/// Strict SEP-1865 negotiation check requiring `mimeTypes` array containing [`APP_MIME`].
pub fn client_supports_mcp_apps(init_params: &Value) -> bool {
    init_params
        .get("capabilities")
        .and_then(|c| c.get("extensions"))
        .and_then(|e| e.get(UI_EXTENSION))
        .and_then(Value::as_object)
        .and_then(|ui| ui.get("mimeTypes"))
        .and_then(Value::as_array)
        .is_some_and(|types| types.iter().any(|v| v.as_str() == Some(APP_MIME)))
}

/// Builds a standards-compliant MCP `initialize` result payload.
pub fn build_initialize_result(
    server_name: &str,
    server_version: &str,
    protocol_version: &str,
    apps_capable: bool,
    extra_capabilities: Option<Value>,
) -> Value {
    let mut cap_obj = Map::new();
    cap_obj.insert("tools".into(), json!({}));
    cap_obj.insert("resources".into(), json!({}));

    let mut ext_obj = Map::new();
    if let Some(Value::Object(extra)) = extra_capabilities {
        for (k, v) in extra {
            if k == "extensions" {
                if let Value::Object(ext_map) = v {
                    ext_obj.extend(ext_map);
                }
            } else {
                cap_obj.insert(k, v);
            }
        }
    }
    if apps_capable {
        ext_obj.insert(UI_EXTENSION.into(), json!({ "mimeTypes": [APP_MIME] }));
    } else {
        ext_obj.remove(UI_EXTENSION);
    }
    if !ext_obj.is_empty() {
        cap_obj.insert("extensions".into(), Value::Object(ext_obj));
    }

    json!({
        "protocolVersion": protocol_version,
        "capabilities": Value::Object(cap_obj),
        "serverInfo": {
            "name": server_name,
            "version": server_version
        }
    })
}

/// Filters a serialized tool catalog for `tools/list` using [`ToolVisibility::from_tool_json`].
pub fn filter_tools_for_session(tools: &[Value], apps_capable: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if ToolVisibility::from_tool_json(tool).is_allowed(apps_capable) {
            out.push(tool.clone());
        }
    }
    out
}

/// Session-level capability gate for `tools/call` against the same tool catalog used by `tools/list`.
pub fn is_tool_allowed_in_catalog(tool_name: &str, tools: &[Value], apps_capable: bool) -> bool {
    tools.iter().any(|tool| {
        tool.get("name").and_then(Value::as_str) == Some(tool_name)
            && ToolVisibility::from_tool_json(tool).is_allowed(apps_capable)
    })
}

/// Caller-aware authorization check for `tools/call` enforcing SEP-1865 `model` vs `app` visibility.
pub fn is_tool_callable_by_in_catalog(
    tool_name: &str,
    tools: &[Value],
    caller: ToolCaller,
    apps_capable: bool,
) -> bool {
    tools.iter().any(|tool| {
        tool.get("name").and_then(Value::as_str) == Some(tool_name)
            && ToolVisibility::from_tool_json(tool).is_callable_by(caller, apps_capable)
    })
}

/// Builds a JSON-RPC 2.0 success response object.
pub fn jsonrpc_ok(id: Value, result: Value) -> Value {
    let mut m = Map::with_capacity(3);
    m.insert("jsonrpc".into(), Value::String("2.0".into()));
    m.insert("id".into(), id);
    m.insert("result".into(), result);
    Value::Object(m)
}

/// Builds a JSON-RPC 2.0 error response object.
pub fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    let mut err = Map::with_capacity(2);
    err.insert("code".into(), Value::Number(code.into()));
    err.insert("message".into(), Value::String(message.into()));
    let mut m = Map::with_capacity(3);
    m.insert("jsonrpc".into(), Value::String("2.0".into()));
    m.insert("id".into(), id);
    m.insert("error".into(), Value::Object(err));
    Value::Object(m)
}

/// Builds a JSON-RPC 2.0 `-32600` Invalid Request response with `id: null`.
pub fn invalid_request_error(message: impl Into<String>) -> Value {
    jsonrpc_error(Value::Null, INVALID_REQUEST, message)
}

/// Builds a JSON-RPC 2.0 `-32700` Parse Error response with `id: null`.
pub fn parse_error(message: impl Into<String>) -> Value {
    jsonrpc_error(Value::Null, PARSE_ERROR, message)
}

fn is_valid_jsonrpc_id(val: &Value) -> bool {
    matches!(val, Value::String(_) | Value::Number(_) | Value::Null)
}

fn is_valid_mcp_id(val: &Value) -> bool {
    match val {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

fn is_valid_jsonrpc_params(val: &Value) -> bool {
    matches!(val, Value::Object(_) | Value::Array(_))
}

fn dispatch_single_item<F>(
    item: &Value,
    mcp_session: Option<McpSession>,
    handler: &mut F,
) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    let Some(obj) = item.as_object() else {
        return Some(invalid_request_error("Invalid Request"));
    };

    let raw_id = obj.get("id");
    let id_valid = match raw_id {
        None => true,
        Some(v) if mcp_session.is_some() => is_valid_mcp_id(v),
        Some(v) => is_valid_jsonrpc_id(v),
    };
    let valid_version = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    let method_str = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    let valid_params = obj.get("params").map_or(true, is_valid_jsonrpc_params);

    if !id_valid || !valid_version || method_str.is_none() || !valid_params {
        let err_id = match raw_id {
            Some(v) if id_valid && is_valid_jsonrpc_id(v) => v.clone(),
            _ => Value::Null,
        };
        return Some(jsonrpc_error(err_id, INVALID_REQUEST, "Invalid Request"));
    }

    if let (Some(snap), Some(method)) = (mcp_session, method_str) {
        if method == "initialize" {
            let Some(req_id) = raw_id else {
                return Some(invalid_request_error(
                    "Invalid Request: initialize must be a request with an id",
                ));
            };
            if snap.initialized {
                return Some(jsonrpc_error(
                    req_id.clone(),
                    INVALID_REQUEST,
                    "Invalid Request: session is already initialized",
                ));
            }
        } else if !snap.initialized && method != "ping" {
            return raw_id.map(|req_id| {
                jsonrpc_error(
                    req_id.clone(),
                    INVALID_REQUEST,
                    "Invalid Request: session not initialized",
                )
            });
        }
    }

    let resp = handler(item);
    raw_id.map(|req_id| {
        resp.unwrap_or_else(|| {
            jsonrpc_error(
                req_id.clone(),
                INTERNAL_ERROR,
                "Internal error: handler returned no response for request",
            )
        })
    })
}

fn dispatch_value<F>(msg: &Value, mcp_session: Option<McpSession>, handler: &mut F) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    let Some(batch) = msg.as_array() else {
        return dispatch_single_item(msg, mcp_session, handler);
    };
    if batch.is_empty() {
        return Some(invalid_request_error("Invalid Request: empty batch"));
    }
    if let Some(snap) = mcp_session {
        let contains_initialize = batch.iter().any(|item| {
            item.as_object()
                .and_then(|o| o.get("method"))
                .and_then(Value::as_str)
                == Some("initialize")
        });
        if contains_initialize {
            return Some(invalid_request_error(
                "Invalid Request: initialize cannot be sent in a JSON-RPC batch",
            ));
        }
        if !snap.supports_jsonrpc_batch() {
            return Some(invalid_request_error(format!(
                "Invalid Request: JSON-RPC batching is not supported in MCP {}",
                snap.protocol_version
            )));
        }
    }
    let mut responses = Vec::with_capacity(batch.len());
    for item in batch {
        if let Some(resp) = dispatch_single_item(item, mcp_session, handler) {
            responses.push(resp);
        }
    }
    if responses.is_empty() {
        None
    } else {
        Some(Value::Array(responses))
    }
}

/// Dispatches either a single JSON-RPC 2.0 message or a batch array `[...]`.
pub fn dispatch_jsonrpc<F>(msg: &Value, mut handler: F) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    dispatch_value(msg, None, &mut handler)
}

/// MCP-aware JSON-RPC 2.0 dispatcher enforcing protocol lifecycle and batching rules.
pub fn dispatch_mcp_jsonrpc<F>(session: McpSession, msg: &Value, mut handler: F) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    dispatch_value(msg, Some(session), &mut handler)
}

/// Parses a raw JSON-RPC 2.0 text frame and dispatches it via [`dispatch_jsonrpc`].
pub fn dispatch_jsonrpc_str<F>(raw: &str, handler: F) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    match serde_json::from_str::<Value>(raw) {
        Ok(val) => dispatch_jsonrpc(&val, handler),
        Err(e) => Some(parse_error(format!("Parse error: {e}"))),
    }
}

/// Parses a raw JSON-RPC 2.0 text frame and dispatches it via [`dispatch_mcp_jsonrpc`].
pub fn dispatch_mcp_jsonrpc_str<F>(session: McpSession, raw: &str, handler: F) -> Option<Value>
where
    F: FnMut(&Value) -> Option<Value>,
{
    match serde_json::from_str::<Value>(raw) {
        Ok(val) => dispatch_mcp_jsonrpc(session, &val, handler),
        Err(e) => Some(parse_error(format!("Parse error: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_catalog() -> Vec<Value> {
        vec![
            json!({
                "name": "status_get",
                "description": "Public status tool"
            }),
            json!({
                "name": "panel_poll",
                "description": "App-only polling tool",
                "_meta": { "ui": { "visibility": ["app"] } }
            }),
            json!({
                "name": "panel_shared",
                "description": "Visible to both model and app",
                "_meta": { "ui": { "visibility": ["model", "app"] } }
            }),
        ]
    }

    #[test]
    fn negotiates_supported_versions_and_falls_back_to_latest() {
        for &v in SUPPORTED_PROTOCOL_VERSIONS {
            assert_eq!(negotiate_protocol_version(Some(v)), v);
        }
        assert_eq!(
            negotiate_protocol_version(Some("2099-01-01")),
            LATEST_PROTOCOL_VERSION
        );
        assert_eq!(negotiate_protocol_version(None), LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn enforces_strict_sep1865_mimetypes_negotiation() {
        let ok_params = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {
                "extensions": {
                    "io.modelcontextprotocol/ui": {
                        "mimeTypes": ["text/plain", "text/html;profile=mcp-app"]
                    }
                }
            }
        });
        assert!(client_supports_mcp_apps(&ok_params));

        let invalid_cases = [
            json!({}),
            json!({"capabilities": {}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": true}}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": {}}}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": "text/html;profile=mcp-app"}}}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": []}}}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html"]}}}}),
            json!({"capabilities": {"extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app;charset=utf-8"]}}}}),
        ];
        for case in &invalid_cases {
            assert!(
                !client_supports_mcp_apps(case),
                "should reject non-compliant SEP-1865 params: {case}"
            );
        }

        let res_no_apps = build_initialize_result("demo", "0.1.0", "2025-11-25", false, None);
        assert!(res_no_apps["capabilities"].get("extensions").is_none());

        let res_apps = build_initialize_result("demo", "0.1.0", "2025-11-25", true, None);
        assert_eq!(
            res_apps["capabilities"]["extensions"][UI_EXTENSION]["mimeTypes"],
            json!([APP_MIME])
        );
    }

    #[test]
    fn enforces_shared_tool_visibility_across_list_and_call() {
        let catalog = sample_catalog();
        let listed_plain = filter_tools_for_session(&catalog, false);
        let names_plain: Vec<&str> = listed_plain
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names_plain, vec!["status_get", "panel_shared"]);
        assert!(is_tool_allowed_in_catalog("status_get", &catalog, false));
        assert!(is_tool_allowed_in_catalog("panel_shared", &catalog, false));
        assert!(!is_tool_allowed_in_catalog("panel_poll", &catalog, false));
        assert!(!is_tool_allowed_in_catalog("unknown_tool", &catalog, false));

        let listed_apps = filter_tools_for_session(&catalog, true);
        assert_eq!(listed_apps.len(), 3);
        assert!(is_tool_allowed_in_catalog("panel_poll", &catalog, true));
    }

    #[test]
    fn dispatches_single_and_batch_jsonrpc_with_spec_semantics() {
        let catalog = sample_catalog();
        let mut session = McpSession::default();

        let mut handle = |req: &Value| -> Option<Value> {
            let id = req.get("id")?.clone();
            let method = req["method"].as_str().unwrap_or("");
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            match method {
                "initialize" => {
                    let (ver, apps) = session.negotiate(&params);
                    Some(jsonrpc_ok(
                        id,
                        build_initialize_result("kit-test", "0.1.0", ver, apps, None),
                    ))
                }
                "ping" => Some(jsonrpc_ok(id, json!({}))),
                "tools/call" => {
                    let name = params["name"].as_str().unwrap_or("");
                    if !is_tool_allowed_in_catalog(name, &catalog, session.apps_capable) {
                        return Some(jsonrpc_error(
                            id,
                            INVALID_PARAMS,
                            format!("Tool not available in this session: {name}"),
                        ));
                    }
                    Some(jsonrpc_ok(id, json!({"called": name})))
                }
                other => Some(jsonrpc_error(
                    id,
                    METHOD_NOT_FOUND,
                    format!("Not found: {other}"),
                )),
            }
        };

        let empty = dispatch_jsonrpc(&json!([]), &mut handle).expect("empty batch returns error");
        assert_eq!(empty["error"]["code"], INVALID_REQUEST);
        assert_eq!(empty["id"], Value::Null);

        let notif_only = dispatch_jsonrpc(
            &json!([
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "method": "notifications/cancelled"}
            ]),
            &mut handle,
        );
        assert!(notif_only.is_none());

        let mixed = dispatch_jsonrpc(
            &json!([
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "panel_poll"}},
                42,
                {"jsonrpc": "2.0", "id": 3, "method": "ping"}
            ]),
            &mut handle,
        )
        .expect("mixed batch returns array");

        let arr = mixed.as_array().expect("batch response is array");
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0]["id"], 1);
        assert_eq!(arr[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(arr[1]["id"], 2);
        assert_eq!(arr[1]["error"]["code"], INVALID_PARAMS);
        assert_eq!(arr[2]["id"], Value::Null);
        assert_eq!(arr[2]["error"]["code"], INVALID_REQUEST);
        assert_eq!(arr[3]["id"], 3);
        assert_eq!(arr[3]["result"], json!({}));

        let bad_json = dispatch_jsonrpc_str("{not-json", &mut handle).expect("parse error");
        assert_eq!(bad_json["error"]["code"], PARSE_ERROR);
    }

    #[test]
    fn enforces_mcp_batch_rules_strict_ids_extensions_merge_and_caller_visibility() {
        let extra = json!({
            "extensions": {
                "com.example/telemetry": { "enabled": true },
                "io.modelcontextprotocol/ui": { "mimeTypes": ["text/html;profile=mcp-app"] }
            }
        });
        let no_apps =
            build_initialize_result("demo", "0.1.0", "2025-11-25", false, Some(extra.clone()));
        assert_eq!(
            no_apps["capabilities"]["extensions"]["com.example/telemetry"]["enabled"],
            true
        );
        assert!(no_apps["capabilities"]["extensions"]
            .get(UI_EXTENSION)
            .is_none());

        let with_apps = build_initialize_result("demo", "0.1.0", "2025-11-25", true, Some(extra));
        assert_eq!(
            with_apps["capabilities"]["extensions"]["com.example/telemetry"]["enabled"],
            true
        );
        assert_eq!(
            with_apps["capabilities"]["extensions"][UI_EXTENSION]["mimeTypes"],
            json!([APP_MIME])
        );

        let catalog = vec![
            json!({"name": "model_only", "_meta": {"ui": {"visibility": ["model"]}}}),
            json!({"name": "app_only", "_meta": {"ui": {"visibility": ["app"]}}}),
            json!({"name": "both", "_meta": {"ui": {"visibility": ["model", "app"]}}}),
        ];
        assert!(is_tool_callable_by_in_catalog(
            "model_only",
            &catalog,
            ToolCaller::Model,
            true
        ));
        assert!(!is_tool_callable_by_in_catalog(
            "model_only",
            &catalog,
            ToolCaller::App,
            true
        ));
        assert!(!is_tool_callable_by_in_catalog(
            "app_only",
            &catalog,
            ToolCaller::Model,
            true
        ));
        assert!(is_tool_callable_by_in_catalog(
            "app_only",
            &catalog,
            ToolCaller::App,
            true
        ));
        assert!(!is_tool_callable_by_in_catalog(
            "app_only",
            &catalog,
            ToolCaller::App,
            false
        ));

        let mut session = McpSession::default();
        assert!(session.try_negotiate(&json!({})).is_err());
        assert!(!session.initialized);
        let (ver, apps) = session
            .try_negotiate(&json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }))
            .unwrap();
        assert_eq!(ver, "2025-11-25");
        assert!(!apps);
        assert!(session.initialized);
        assert!(!session.supports_jsonrpc_batch());

        let batch_err = dispatch_mcp_jsonrpc(
            session,
            &json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
            |_| Some(jsonrpc_ok(json!(1), json!({}))),
        )
        .unwrap();
        assert_eq!(batch_err["error"]["code"], INVALID_REQUEST);

        let null_id_err = dispatch_mcp_jsonrpc(
            session,
            &json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            |_| Some(jsonrpc_ok(Value::Null, json!({}))),
        )
        .unwrap();
        assert_eq!(null_id_err["error"]["code"], INVALID_REQUEST);

        let bad_params_err = dispatch_jsonrpc(
            &json!({"jsonrpc": "2.0", "id": [1], "method": "ping", "params": 123}),
            |_| Some(jsonrpc_ok(json!(1), json!({}))),
        )
        .unwrap();
        assert_eq!(bad_params_err["id"], Value::Null);
        assert_eq!(bad_params_err["error"]["code"], INVALID_REQUEST);

        let missing_resp_err = dispatch_mcp_jsonrpc(
            session,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}),
            |_| None,
        )
        .unwrap();
        assert_eq!(missing_resp_err["id"], 7);
        assert_eq!(missing_resp_err["error"]["code"], INTERNAL_ERROR);

        let mut legacy = McpSession::default();
        legacy.negotiate(&json!({"protocolVersion": "2025-03-26"}));
        assert!(legacy.supports_jsonrpc_batch());
        let batched_init = dispatch_mcp_jsonrpc(
            legacy,
            &json!([{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}]),
            |_| Some(jsonrpc_ok(json!(1), json!({}))),
        )
        .unwrap();
        assert_eq!(batched_init["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn fails_closed_on_malformed_or_empty_tool_visibility() {
        let hidden_cases = [
            json!({"name": "t1", "_meta": {"ui": {"visibility": "app"}}}),
            json!({"name": "t2", "_meta": {"ui": {"visibility": null}}}),
            json!({"name": "t3", "_meta": {"ui": {"visibility": []}}}),
            json!({"name": "t4", "_meta": {"ui": {"visibility": ["internal"]}}}),
            json!({"name": "t5", "_meta": {"ui": {"visibility": 42}}}),
        ];
        for tool in &hidden_cases {
            let vis = ToolVisibility::from_tool_json(tool);
            assert_eq!(vis, ToolVisibility::Hidden, "expected Hidden for {tool}");
            assert!(!vis.is_allowed(false));
            assert!(!vis.is_allowed(true));
            assert!(!vis.is_callable_by(ToolCaller::Model, false));
            assert!(!vis.is_callable_by(ToolCaller::Model, true));
            assert!(!vis.is_callable_by(ToolCaller::App, false));
            assert!(!vis.is_callable_by(ToolCaller::App, true));
        }

        let absent = json!({"name": "open", "_meta": {"ui": {}}});
        assert_eq!(
            ToolVisibility::from_tool_json(&absent),
            ToolVisibility::ModelAndApp
        );
        assert!(filter_tools_for_session(&hidden_cases, true).is_empty());
        assert!(!is_tool_allowed_in_catalog("t1", &hidden_cases, true));
        assert!(!is_tool_callable_by_in_catalog(
            "t3",
            &hidden_cases,
            ToolCaller::App,
            true
        ));
    }

    #[test]
    fn enforces_session_lifecycle_blocks_pre_init_and_duplicate_initialize_without_borrow_conflict()
    {
        let mut session = McpSession::default();
        let mut handler_calls = 0usize;

        let pre_err = dispatch_mcp_jsonrpc(
            session,
            &json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "x"}}),
            |_| {
                handler_calls += 1;
                Some(jsonrpc_ok(json!(10), json!({})))
            },
        )
        .unwrap();
        assert_eq!(pre_err["id"], 10);
        assert_eq!(pre_err["error"]["code"], INVALID_REQUEST);
        assert_eq!(handler_calls, 0);

        let pre_notif = dispatch_mcp_jsonrpc(
            session,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            |_| {
                handler_calls += 1;
                None
            },
        );
        assert!(pre_notif.is_none());
        assert_eq!(handler_calls, 0);

        let pre_ping = dispatch_mcp_jsonrpc(
            session,
            &json!({"jsonrpc": "2.0", "id": 11, "method": "ping"}),
            |req| Some(jsonrpc_ok(req["id"].clone(), json!({}))),
        )
        .unwrap();
        assert_eq!(pre_ping["id"], 11);
        assert_eq!(pre_ping["result"], json!({}));

        let init_ok = dispatch_mcp_jsonrpc(
            session,
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {
                        "extensions": {
                            "io.modelcontextprotocol/ui": {
                                "mimeTypes": ["text/html;profile=mcp-app"]
                            }
                        }
                    },
                    "clientInfo": { "name": "kit-test" }
                }
            }),
            |req| {
                let (ver, apps) = session.try_negotiate(&req["params"]).unwrap();
                Some(jsonrpc_ok(
                    req["id"].clone(),
                    build_initialize_result("kit", "0.2.1", ver, apps, None),
                ))
            },
        )
        .unwrap();
        assert_eq!(init_ok["id"], 12);
        assert!(session.initialized);
        assert!(session.apps_capable);
        assert_eq!(session.protocol_version, "2025-11-25");

        assert!(session
            .try_negotiate(&json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "downgrade" }
            }))
            .is_err());
        let dup_init = dispatch_mcp_jsonrpc(
            session,
            &json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "downgrade" } }
            }),
            |_| {
                handler_calls += 1;
                Some(jsonrpc_ok(json!(13), json!({})))
            },
        )
        .unwrap();
        assert_eq!(dup_init["id"], 13);
        assert_eq!(dup_init["error"]["code"], INVALID_REQUEST);
        assert_eq!(handler_calls, 0);

        assert_eq!(session.protocol_version, "2025-11-25");
        assert!(session.apps_capable);
        assert!(!session.supports_jsonrpc_batch());
        let (ver_after, apps_after) = session.negotiate(&json!({"protocolVersion": "2025-03-26"}));
        assert_eq!(ver_after, "2025-11-25");
        assert!(apps_after);
    }

    #[test]
    fn bounded_frame_reads_crlf_drains_oversized_and_writes_ndjson() {
        let mut cursor = io::BufReader::with_capacity(
            4,
            io::Cursor::new(b"{\"a\":1}\r\n01234567890123456789\nok\n".as_slice()),
        );
        let mut scratch = Vec::new();
        assert_eq!(
            read_bounded_frame(&mut cursor, 10, &mut scratch).unwrap(),
            BoundedFrame::Line("{\"a\":1}".to_string())
        );
        assert_eq!(
            read_bounded_frame(&mut cursor, 10, &mut scratch).unwrap(),
            BoundedFrame::TooLarge
        );
        assert_eq!(
            read_bounded_frame(&mut cursor, 10, &mut scratch).unwrap(),
            BoundedFrame::Line("ok".to_string())
        );
        assert_eq!(
            read_bounded_frame(&mut cursor, 10, &mut scratch).unwrap(),
            BoundedFrame::Eof
        );

        let mut wire = Vec::new();
        write_jsonrpc_frame(&mut wire, &jsonrpc_ok(json!(1), json!({"ok": true}))).unwrap();
        assert!(wire.ends_with(b"\n"));
        let parsed: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(parsed["result"]["ok"], true);
    }
}
