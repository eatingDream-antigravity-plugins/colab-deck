//! Split-point HTML template loader with `(mtime, len)` caching and safe inline-script escaping.
//!
//! Pre-locates the boot-script injection slot once when a template is loaded so warm
//! `resources/read` calls perform a single metadata stat (no template file re-read)
//! and escape dynamic boot JSON in a single `serde_json::ser::Formatter` pass.

use serde::Serialize;
use serde_json::{ser::Formatter, Serializer, Value};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

/// Maximum disk HTML template size accepted by [`HtmlLoader::load`] (10 MiB).
const MAX_TEMPLATE_BYTES: u64 = 10 * 1024 * 1024;

/// Sorted ES reserved keywords rejected as bare dot-access `window.<name>` identifiers.
const JS_RESERVED_KEYWORDS: &[&str] = &[
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// Pre-split HTML template ready for fast boot-script injection.
#[derive(Debug, Clone)]
pub struct CompiledTemplate {
    prefix: String,
    suffix: String,
    has_placeholder: bool,
}

impl CompiledTemplate {
    /// Splits `html` around the first occurrence of `placeholder`.
    pub fn from_html(html: &str, placeholder: &str) -> Self {
        if !placeholder.is_empty() {
            if let Some((prefix, suffix)) = html.split_once(placeholder) {
                return Self {
                    prefix: prefix.to_string(),
                    suffix: suffix.to_string(),
                    has_placeholder: true,
                };
            }
        }
        Self {
            prefix: html.to_string(),
            suffix: String::new(),
            has_placeholder: false,
        }
    }

    /// Returns `true` if the template contained the configured boot placeholder.
    pub fn has_placeholder(&self) -> bool {
        self.has_placeholder
    }

    /// Injects raw `boot_script` at the pre-located split point with a single allocation.
    pub fn render_with_boot(&self, boot_script: &str) -> String {
        if !self.has_placeholder {
            return self.prefix.clone();
        }
        let mut out =
            String::with_capacity(self.prefix.len() + boot_script.len() + self.suffix.len());
        out.push_str(&self.prefix);
        out.push_str(boot_script);
        out.push_str(&self.suffix);
        out
    }

    /// Safely serializes `data` as an inline `window.<global_var>=<json>;` (or bracket-escaped
    /// `window["..."]=<json>;`) statement and injects it at the split point.
    ///
    /// Rejects empty names or prototype-polluting keys (`__proto__`, `constructor`, `prototype`)
    /// via [`Self::try_render_with_global_json`], falling back to `/* invalid boot global */`.
    pub fn render_with_global_json(&self, global_var: &str, data: &Value) -> String {
        match self.try_render_with_global_json(global_var, data) {
            Ok(html) => html,
            Err(_) => self.render_with_boot("/* invalid boot global */"),
        }
    }

    /// Fallible variant of [`Self::render_with_global_json`] that rejects empty or
    /// prototype-polluting global property names and safely escapes non-identifier keys.
    pub fn try_render_with_global_json(
        &self,
        global_var: &str,
        data: &Value,
    ) -> Result<String, String> {
        if global_var.is_empty() || is_reserved_global_key(global_var) {
            return Err(format!("unsafe boot global name: {global_var:?}"));
        }
        if !self.has_placeholder {
            return Ok(self.prefix.clone());
        }
        let escaped = serialize_boot_json(data);
        if is_safe_js_identifier(global_var) {
            let mut out = String::with_capacity(
                self.prefix.len() + 9 + global_var.len() + escaped.len() + self.suffix.len(),
            );
            out.push_str(&self.prefix);
            out.push_str("window.");
            out.push_str(global_var);
            out.push('=');
            out.push_str(&escaped);
            out.push(';');
            out.push_str(&self.suffix);
            Ok(out)
        } else {
            let key_json = serialize_boot_json(&Value::String(global_var.to_string()));
            let mut out = String::with_capacity(
                self.prefix.len() + 10 + key_json.len() + escaped.len() + self.suffix.len(),
            );
            out.push_str(&self.prefix);
            out.push_str("window[");
            out.push_str(&key_json);
            out.push_str("]=");
            out.push_str(&escaped);
            out.push(';');
            out.push_str(&self.suffix);
            Ok(out)
        }
    }
}

fn is_reserved_global_key(name: &str) -> bool {
    matches!(name, "__proto__" | "constructor" | "prototype")
}

/// Returns `true` when `name` is a plain ASCII JS identifier safe for standalone or
/// `window.<name>` dot access (rejects prototype-polluting keys and ES reserved keywords).
pub fn is_safe_js_identifier(name: &str) -> bool {
    if name.is_empty()
        || is_reserved_global_key(name)
        || JS_RESERVED_KEYWORDS.binary_search(&name).is_ok()
    {
        return false;
    }
    let bytes = name.as_bytes();
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_' || bytes[0] == b'$')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

struct CachedHtml {
    path: PathBuf,
    mtime_ns: u128,
    size: u64,
    template: Arc<CompiledTemplate>,
}

/// Thread-safe HTML template loader backed by an embedded fallback and `(mtime, len)` disk cache.
pub struct HtmlLoader {
    placeholder: String,
    candidate_paths: Vec<PathBuf>,
    embedded: Arc<CompiledTemplate>,
    cache: Mutex<Option<CachedHtml>>,
}

impl HtmlLoader {
    /// Creates a loader with an embedded template, a boot placeholder, and ordered disk override paths.
    pub fn new(
        embedded_html: &str,
        placeholder: impl Into<String>,
        candidate_paths: Vec<PathBuf>,
    ) -> Self {
        let placeholder = placeholder.into();
        let embedded = Arc::new(CompiledTemplate::from_html(embedded_html, &placeholder));
        Self {
            placeholder,
            candidate_paths,
            embedded,
            cache: Mutex::new(None),
        }
    }

    /// Creates a loader checking `override_path`, an optional environment variable `env_var`,
    /// and `<exe_parent>/../<relative_segments...>` before falling back to `embedded_html`.
    pub fn with_env_and_exe_fallback(
        embedded_html: &str,
        placeholder: impl Into<String>,
        override_path: Option<PathBuf>,
        env_var: &str,
        relative_segments: &[&str],
    ) -> Self {
        let mut candidate_paths = Vec::with_capacity(3);
        if let Some(p) = override_path {
            candidate_paths.push(p);
        }
        if !env_var.is_empty() {
            if let Ok(env_p) = std::env::var(env_var) {
                let trimmed = env_p.trim();
                if !trimmed.is_empty() {
                    candidate_paths.push(PathBuf::from(trimmed));
                }
            }
        }
        if !relative_segments.is_empty() {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(plugin_root) = exe.parent().and_then(Path::parent) {
                    let mut p = plugin_root.to_path_buf();
                    p.extend(relative_segments);
                    candidate_paths.push(p);
                }
            }
        }
        Self::new(embedded_html, placeholder, candidate_paths)
    }

    /// Pre-warms the `(mtime, len)` cache from disk if an override exists.
    pub fn prewarm(&self) {
        let _ = self.load();
    }

    /// Returns the compiled template, serving from cache on `(path, mtime, len)` match,
    /// skipping unreadable/empty/oversized candidates, and falling back to embedded HTML.
    pub fn load(&self) -> Arc<CompiledTemplate> {
        for path in &self.candidate_paths {
            let Ok(file) = fs::File::open(path) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let size = meta.len();
            if !meta.is_file() || size == 0 || size > MAX_TEMPLATE_BYTES {
                continue;
            }
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());

            {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref c) = *cache {
                    if c.path == *path && c.mtime_ns == mtime_ns && c.size == size {
                        return Arc::clone(&c.template);
                    }
                }
            }

            let mut text = String::with_capacity(size as usize);
            let read_ok = file
                .take(MAX_TEMPLATE_BYTES + 1)
                .read_to_string(&mut text)
                .is_ok();
            if read_ok && !text.is_empty() && (text.len() as u64) == size {
                let template = Arc::new(CompiledTemplate::from_html(&text, &self.placeholder));
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                *cache = Some(CachedHtml {
                    path: path.clone(),
                    mtime_ns,
                    size,
                    template: Arc::clone(&template),
                });
                return template;
            }
        }
        Arc::clone(&self.embedded)
    }

    /// Convenience helper: loads the template and injects `window.<global_var>=<escaped_json>;`.
    pub fn render_boot(&self, global_var: &str, data: &Value) -> String {
        self.load().render_with_global_json(global_var, data)
    }
}

/// Fast byte-chunked escaper writing `raw` to `writer` while neutralizing `<`, `>`, `&`, `U+2028`, `U+2029`.
#[inline]
fn write_escaped_fragment<W: ?Sized + Write>(writer: &mut W, raw: &str) -> io::Result<()> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < len {
        let esc = match bytes[i] {
            b'<' => Some((b"\\u003c".as_slice(), 1usize)),
            b'>' => Some((b"\\u003e".as_slice(), 1usize)),
            b'&' => Some((b"\\u0026".as_slice(), 1usize)),
            0xE2 if i + 2 < len && bytes[i + 1] == 0x80 => match bytes[i + 2] {
                0xA8 => Some((b"\\u2028".as_slice(), 3usize)),
                0xA9 => Some((b"\\u2029".as_slice(), 3usize)),
                _ => None,
            },
            _ => None,
        };
        if let Some((rep, step)) = esc {
            if start < i {
                writer.write_all(&bytes[start..i])?;
            }
            writer.write_all(rep)?;
            i += step;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < len {
        writer.write_all(&bytes[start..len])?;
    }
    Ok(())
}

/// Single-pass `serde_json` formatter escaping inline-script hazards directly inside string fragments.
struct InlineScriptFormatter;

impl Formatter for InlineScriptFormatter {
    #[inline]
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        write_escaped_fragment(writer, fragment)
    }
}

/// Escapes raw JSON for safe embedding inside an HTML `<script>` element.
///
/// Neutralizes `</script>`, `<script>`, `<!--`, `-->`, HTML entity sequences (`&`),
/// and JavaScript line separators (`U+2028`, `U+2029`).
pub fn escape_json_for_inline_script(raw_json: &str) -> String {
    let mut buf = Vec::with_capacity(raw_json.len() + 32);
    let _ = write_escaped_fragment(&mut buf, raw_json);
    String::from_utf8(buf).unwrap_or_else(|_| "null".to_string())
}

/// Serializes a JSON value and escapes it for safe inline `<script>` injection in a single pass.
pub fn serialize_boot_json(val: &Value) -> String {
    let mut buf = Vec::with_capacity(256);
    let mut ser = Serializer::with_formatter(&mut buf, InlineScriptFormatter);
    if val.serialize(&mut ser).is_err() {
        return "null".to_string();
    }
    String::from_utf8(buf).unwrap_or_else(|_| "null".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn escapes_script_breakout_html_comments_and_line_separators() {
        let payload = json!({
            "xss": "</script><script>alert(1)</script>",
            "comment": "<!-- secret --> & stuff",
            "sep": "a\u{2028}b\u{2029}c"
        });
        let escaped = serialize_boot_json(&payload);
        assert!(!escaped.contains("</script>"));
        assert!(!escaped.contains("<!--"));
        assert!(!escaped.contains("-->"));
        assert!(!escaped.contains('&'));
        assert!(!escaped.contains('\u{2028}'));
        assert!(!escaped.contains('\u{2029}'));
        assert!(escaped.contains("\\u003c/script\\u003e"));
        assert!(escaped.contains("\\u003c!--"));
        assert!(escaped.contains("\\u2028"));
        assert!(escaped.contains("\\u2029"));

        let parsed: Value = serde_json::from_str(&escaped).expect("escaped output is valid JSON");
        assert_eq!(parsed, payload);
        assert_eq!(
            escaped,
            escape_json_for_inline_script(&serde_json::to_string(&payload).unwrap())
        );
    }

    #[test]
    fn caches_disk_template_by_mtime_and_size_and_reloads_on_change() {
        let tmp = std::env::temp_dir().join(format!(
            "agy-mcp-kit-html-boot-{}-{}.html",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let embedded = "<html><script>/*__BOOT__*/</script></html>";
        let loader = HtmlLoader::new(embedded, "/*__BOOT__*/", vec![tmp.clone()]);

        let rendered_embedded = loader.render_boot("__APP__", &json!({"v": 1}));
        assert_eq!(
            rendered_embedded,
            "<html><script>window.__APP__={\"v\":1};</script></html>"
        );

        fs::write(&tmp, "<!doctype html><script>/*__BOOT__*/</script>").unwrap();
        let t1 = loader.load();
        let t2 = loader.load();
        assert!(Arc::ptr_eq(&t1, &t2), "warm load should reuse Arc");

        let start = Instant::now();
        let warm_html = loader.render_boot("__APP__", &json!({"ok": true}));
        assert!(start.elapsed() < Duration::from_millis(50));
        assert_eq!(
            warm_html,
            "<!doctype html><script>window.__APP__={\"ok\":true};</script>"
        );

        fs::write(
            &tmp,
            "<!doctype html><!--v2--><script>/*__BOOT__*/</script>",
        )
        .unwrap();
        let t3 = loader.load();
        assert!(!Arc::ptr_eq(&t1, &t3), "changed file should reload");
        assert!(t3.render_with_boot("x").contains("<!--v2-->"));

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn template_without_placeholder_returns_verbatim() {
        let tpl = CompiledTemplate::from_html("<html><body>plain</body></html>", "/*__BOOT__*/");
        assert!(!tpl.has_placeholder());
        assert_eq!(
            tpl.render_with_boot("ignored"),
            "<html><body>plain</body></html>"
        );
    }

    #[test]
    fn guards_global_var_against_script_injection_and_falls_back_across_empty_candidate() {
        let tpl = CompiledTemplate::from_html("<script>/*__BOOT__*/</script>", "/*__BOOT__*/");
        assert!(tpl
            .try_render_with_global_json("__proto__", &json!({"a": 1}))
            .is_err());
        assert!(tpl
            .try_render_with_global_json("", &json!({"a": 1}))
            .is_err());

        let injected = tpl
            .try_render_with_global_json("x=1;alert(1)</script>//", &json!({"ok": true}))
            .unwrap();
        assert!(!injected.contains("window.x=1"));
        assert!(!injected.contains("</script>//"));
        assert!(injected.contains("window[\"x=1;alert(1)\\u003c/script\\u003e//\"]="));

        let ts = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p1 =
            std::env::temp_dir().join(format!("agy-kit-empty-{}-{ts}.html", std::process::id()));
        let p2 =
            std::env::temp_dir().join(format!("agy-kit-valid-{}-{ts}.html", std::process::id()));
        fs::write(&p1, "").unwrap();
        fs::write(&p2, "<p>second</p><script>/*__BOOT__*/</script>").unwrap();
        let loader = HtmlLoader::new(
            "<p>embedded</p>",
            "/*__BOOT__*/",
            vec![p1.clone(), p2.clone()],
        );
        assert!(loader.load().render_with_boot("").contains("<p>second</p>"));
        let _ = fs::remove_file(&p1);
        let _ = fs::remove_file(&p2);

        for kw in [
            "return", "class", "function", "var", "const", "let", "await",
        ] {
            assert!(
                !is_safe_js_identifier(kw),
                "ES reserved keyword must not be accepted as identifier: {kw}"
            );
            let rendered = tpl
                .try_render_with_global_json(kw, &json!({"ok": true}))
                .unwrap();
            assert!(rendered.contains(&format!("window[\"{kw}\"]=")));
        }
        assert!(is_safe_js_identifier("__APP_BOOT__"));

        let big_path = std::env::temp_dir().join(format!(
            "agy-kit-oversized-{}-{ts}.html",
            std::process::id()
        ));
        fs::write(&big_path, vec![b'a'; (MAX_TEMPLATE_BYTES as usize) + 16]).unwrap();
        let big_loader = HtmlLoader::new(
            "<p>embedded-fallback</p>",
            "/*__BOOT__*/",
            vec![big_path.clone()],
        );
        assert_eq!(
            big_loader.load().render_with_boot(""),
            "<p>embedded-fallback</p>"
        );
        let _ = fs::remove_file(&big_path);
    }
}
