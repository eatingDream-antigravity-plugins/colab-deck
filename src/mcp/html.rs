//! MCP Apps static HTML template loader, byte-0 SSR theme rewrite, and boot JSON builder.

use crate::kit::html_boot;
use crate::mcp::coordinator::{ColabCoordinator, PanelSnapshot};
use crate::util::{display_path, now_millis, FileStamp};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const APP_URI: &str = "ui://colab-mcp/panel";
pub const APP_MIME: &str = crate::kit::mcp_protocol::APP_MIME;
pub const MAX_SSR_HTML_BYTES: usize = 10 * 1024 * 1024;
const BOOT_PLACEHOLDER: &str = "/*__COLAB_MCP_BOOT__*/";
const MAX_HTML_BYTES: u64 = 10 * 1024 * 1024;

const EMBEDDED_PANEL_HTML: &str = include_str!("../../panel/dist/panel.html");

pub struct CompiledTemplate {
    prefix: String,
    prefix_light: String,
    suffix: String,
    has_placeholder: bool,
}

impl CompiledTemplate {
    pub fn from_html(html: &str) -> Self {
        if let Some((prefix, suffix)) = html.split_once(BOOT_PLACEHOLDER) {
            Self {
                prefix_light: apply_ssr_theme(prefix, "light"),
                prefix: prefix.to_owned(),
                suffix: suffix.to_owned(),
                has_placeholder: true,
            }
        } else {
            Self {
                prefix_light: apply_ssr_theme(html, "light"),
                prefix: html.to_owned(),
                suffix: String::new(),
                has_placeholder: false,
            }
        }
    }

    pub fn base_html_len(&self) -> usize {
        self.prefix.len().max(self.prefix_light.len()) + self.suffix.len()
    }

    pub fn render_with_boot(&self, boot_json: &str) -> String {
        self.render_with_boot_themed(boot_json, "dark")
    }

    pub fn render_with_boot_themed(&self, boot_json: &str, eff_theme: &str) -> String {
        let head = if eff_theme == "light" {
            &self.prefix_light
        } else {
            &self.prefix
        };
        if !self.has_placeholder {
            return head.clone();
        }
        let mut out = String::with_capacity(head.len() + boot_json.len() + self.suffix.len());
        out.push_str(head);
        out.push_str(boot_json);
        out.push_str(&self.suffix);
        out
    }
}

struct SsrCacheEntry {
    template: Arc<CompiledTemplate>,
    snap: Arc<PanelSnapshot>,
    ui: bool,
    eff_theme: &'static str,
    budget: usize,
    cached_at: Instant,
    html: String,
}

pub struct HtmlLoader {
    path: Option<PathBuf>,
    embedded: Arc<CompiledTemplate>,
    cache: Mutex<Option<(FileStamp, Arc<CompiledTemplate>)>>,
    ssr_cache: Mutex<Option<SsrCacheEntry>>,
}

impl HtmlLoader {
    pub fn new(override_path: Option<PathBuf>) -> Self {
        Self {
            path: override_path.or_else(|| {
                std::env::var_os("COLAB_MCP_PANEL_HTML")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            }),
            embedded: Arc::new(CompiledTemplate::from_html(EMBEDDED_PANEL_HTML)),
            cache: Mutex::new(None),
            ssr_cache: Mutex::new(None),
        }
    }

    pub fn is_embedded(&self) -> bool {
        self.path.is_none()
    }

    pub fn load(&self) -> Result<Arc<CompiledTemplate>, String> {
        let Some(path) = &self.path else {
            return Ok(self.embedded.clone());
        };
        let fail = |detail: &str| format!("Panel HTML override {}: {detail}", display_path(path));
        let stamp =
            |meta: &fs::Metadata| FileStamp::from_meta(meta).map_err(|e| fail(&e.to_string()));
        let meta =
            fs::metadata(path).map_err(|e| fail(&format!("cannot read file metadata: {e}")))?;
        if !meta.is_file() {
            return Err(fail("expected a regular HTML file"));
        }
        let observed = stamp(&meta)?;
        let previous = {
            let cache = self.cache.lock().unwrap();
            if let Some((key, template)) = cache.as_ref() {
                if *key == observed {
                    return Ok(template.clone());
                }
            }
            cache.as_ref().map(|(key, _)| *key)
        };
        if observed.len > MAX_HTML_BYTES {
            return Err(fail("exceeds the 10 MiB limit"));
        }
        let file = File::open(path).map_err(|e| fail(&format!("cannot open file: {e}")))?;
        let from_open = stamp(&file.metadata().map_err(|e| fail(&e.to_string()))?)?;
        if from_open != observed {
            return Err(fail("file changed while opening; read the resource again"));
        }
        let mut html = String::new();
        file.take(MAX_HTML_BYTES + 1)
            .read_to_string(&mut html)
            .map_err(|e| fail(&format!("cannot read UTF-8 HTML: {e}")))?;
        if html.len() as u64 > MAX_HTML_BYTES {
            return Err(fail("exceeds the 10 MiB limit"));
        }
        if html.trim().is_empty() {
            return Err(fail("file is empty"));
        }
        if !html.contains(BOOT_PLACEHOLDER) {
            return Err(fail("add the /*__COLAB_MCP_BOOT__*/ placeholder"));
        }
        let after = fs::metadata(path).map_err(|e| fail(&e.to_string()))?;
        if stamp(&after)? != observed {
            return Err(fail("file changed while reading; read the resource again"));
        }
        let template = Arc::new(CompiledTemplate::from_html(&html));
        let mut cache = self.cache.lock().unwrap();
        if cache.as_ref().map(|(key, _)| *key) == previous {
            *cache = Some((observed, template.clone()));
        }
        Ok(template)
    }
}

pub fn list_resources_json() -> Value {
    json!({
        "resources": [
            {
                "uri": APP_URI,
                "name": "Colab Deck",
                "title": "Colab Deck",
                "description": "Interactive Google Colab control panel: compute units, GPU sessions with VRAM retry, dual-layer cost guards, SSH port forwarding, and declarative VM plugins.",
                "mimeType": APP_MIME,
                "_meta": {
                    "ui": { "prefersBorder": false }
                }
            }
        ]
    })
}

pub fn serialize_boot_json(value: &Value) -> Result<String, String> {
    Ok(html_boot::serialize_boot_json(value))
}

fn build_ssr_boot_json(
    snap_ref: &PanelSnapshot,
    entered: Instant,
    max_boot_bytes: usize,
) -> Result<String, String> {
    let mut snap = snap_ref.json(None, entered);
    if let Some(obj) = snap.as_object_mut() {
        let hf_key = ["hf", "token"].join("_");
        obj.remove(&hf_key);
        obj.insert("bootTs".into(), json!(now_millis()));
    }
    let mut trimmed = false;
    let mut encoded = serialize_boot_json(&snap)?;
    for keep in [64usize, 16, 0] {
        if encoded.len() <= max_boot_bytes {
            break;
        }
        if let Some(arr) = snap
            .get_mut("balance_history")
            .and_then(Value::as_array_mut)
        {
            if arr.len() > keep {
                let drop_n = arr.len() - keep;
                arr.drain(..drop_n);
                trimmed = true;
                if let Some(obj) = snap.as_object_mut() {
                    obj.insert("partial".into(), json!(true));
                }
                encoded = serialize_boot_json(&snap)?;
            }
        }
    }
    if encoded.len() > max_boot_bytes {
        let mut changed = false;
        if let Some(runs) = snap.get_mut("plugin_runs").and_then(Value::as_array_mut) {
            for run in runs {
                if let Some(obj) = run.as_object_mut() {
                    if obj
                        .get("log_tail")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        obj.insert("log_tail".into(), json!([]));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            trimmed = true;
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("partial".into(), json!(true));
            }
            encoded = serialize_boot_json(&snap)?;
        }
    }
    for key in ["ended_sessions", "plugins", "hardware_rates"] {
        if encoded.len() <= max_boot_bytes {
            break;
        }
        if let Some(obj) = snap.as_object_mut() {
            let non_empty = match obj.get(key) {
                Some(Value::Array(a)) => !a.is_empty(),
                Some(Value::Object(m)) => !m.is_empty(),
                _ => false,
            };
            if non_empty {
                obj.insert(
                    key.into(),
                    if key == "hardware_rates" {
                        json!({})
                    } else {
                        json!([])
                    },
                );
                trimmed = true;
                obj.insert("partial".into(), json!(true));
                encoded = serialize_boot_json(&snap)?;
            }
        }
    }
    if trimmed && encoded.len() > max_boot_bytes {
        if let Some(arr) = snap
            .get_mut("balance_history")
            .and_then(Value::as_array_mut)
        {
            arr.clear();
            encoded = serialize_boot_json(&snap)?;
        }
    }
    if encoded.len() > max_boot_bytes {
        encoded = "null".to_owned();
    }
    Ok(encoded)
}

fn apply_ssr_theme(html: &str, eff_theme: &str) -> String {
    if eff_theme != "light" {
        return html.to_owned();
    }
    let mut out = match html
        .find("<html")
        .and_then(|s| html[s..].find('>').map(|r| (s, s + r)))
    {
        Some((html_start, tag_end)) => {
            let mut tag = html[html_start..tag_end]
                .replacen("data-theme=\"dark\"", "data-theme=\"light\"", 1)
                .replacen("data-theme='dark'", "data-theme=\"light\"", 1);
            if !tag.contains("data-theme=\"light\"") && !tag.contains("data-theme='light'") {
                let with_attr = tag.replacen(
                    "style=\"background:#0B0D12;color-scheme:dark\"",
                    "data-theme=\"light\" style=\"background:#F8FAFD;color-scheme:light\"",
                    1,
                );
                tag = if with_attr == tag {
                    tag.replacen("<html", "<html data-theme=\"light\"", 1)
                } else {
                    with_attr
                };
            } else {
                tag = tag.replacen(
                    "style=\"background:#0B0D12;color-scheme:dark\"",
                    "style=\"background:#F8FAFD;color-scheme:light\"",
                    1,
                );
            }
            let mut s = String::with_capacity(html.len() + 32);
            s.push_str(&html[..html_start]);
            s.push_str(&tag);
            s.push_str(&html[tag_end..]);
            s
        }
        None => html.to_owned(),
    };
    out = out
        .replacen(
            "<meta name=\"color-scheme\" content=\"dark\">",
            "<meta name=\"color-scheme\" content=\"light\">",
            1,
        )
        .replacen(
            "<body style=\"background:#0B0D12\">",
            "<body style=\"background:#F8FAFD\">",
            1,
        );
    out
}

pub fn read_resource_json(
    uri: &str,
    html_loader: &HtmlLoader,
    coord: &ColabCoordinator,
    ui: bool,
    entered: Instant,
) -> Result<Value, String> {
    if uri != APP_URI {
        return Err(format!("unknown resource URI: {uri}"));
    }
    let template = html_loader.load()?;
    let snap = coord.cached_snapshot();
    let eff_theme = snap.effective_ssr_theme();
    let budget = MAX_SSR_HTML_BYTES
        .saturating_sub(template.base_html_len())
        .saturating_sub(32);
    let html = {
        let guard = html_loader.ssr_cache.lock().unwrap();
        guard.as_ref().and_then(|entry| {
            (Arc::ptr_eq(&entry.template, &template)
                && Arc::ptr_eq(&entry.snap, &snap)
                && entry.ui == ui
                && entry.eff_theme == eff_theme
                && entry.budget == budget
                && entry.cached_at.elapsed().as_millis() < 200)
                .then(|| entry.html.clone())
        })
    };
    let html = match html {
        Some(cached) => cached,
        None => {
            let boot = if ui {
                build_ssr_boot_json(&snap, entered, budget)?
            } else {
                "null".to_owned()
            };
            let rendered = template.render_with_boot_themed(&boot, eff_theme);
            let mut guard = html_loader.ssr_cache.lock().unwrap();
            *guard = Some(SsrCacheEntry {
                template,
                snap,
                ui,
                eff_theme,
                budget,
                cached_at: Instant::now(),
                html: rendered.clone(),
            });
            rendered
        }
    };
    let mut result = json!({
        "contents": [{
            "uri": APP_URI,
            "mimeType": APP_MIME,
            "_meta": { "ui": { "prefersBorder": false } }
        }]
    });
    result["contents"][0]["text"] = Value::String(html);
    Ok(result)
}
