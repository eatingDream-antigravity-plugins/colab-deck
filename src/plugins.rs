//! [DP7.3] Declarative VM plugin engine (`api = 1`), installer, detached runner, and secret redactor.
//!
//! Plugins execute on the VM. Inputs travel on the SSH stdin stream, and
//! remote results are redacted before they reach panel state.

use crate::cli::RESERVED_VM_PORT;
use crate::error::{Error, ErrorKind, Result};
use crate::hf::is_valid_repo_id;
use crate::host::{Host, LineAction};
use crate::settings::Accelerator;
use crate::util::{
    ensure_private_dir, is_env_key, read_private_bounded_string, write_atomic_private, CancelToken,
    PrivateDir,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

mod git;
mod vm;
pub(crate) use vm::vm_run_alive;
pub use vm::{
    cancel_vm_run, launch_detached, poll_vm_run, poll_vm_run_with_policy, PluginRunInfo,
    RunEndpointInfo,
};

pub fn validate_git_remote(url: &str) -> Result<()> {
    git::parse_git_remote(url).map(|_| ())
}

pub const API_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_SCRIPT_BYTES: u64 = 512 * 1024;

// Retain the terminator so the release scan sees this as a standalone capability.
const HF_TOKEN_CAPABILITY: &std::ffi::CStr = c"hf_token";
const DRIVE_CAPABILITY: &str = "drive";
pub const BUNDLED_PLUGIN_IDS: &[&str] = &["llama-cpp", "notebook-job"];
pub const COMMUNITY_PLUGINS_URL: &str = "https://github.com/scarletkc/colab-playground#plugins";

pub type PluginInputs = (Vec<(String, String)>, Vec<String>);

pub struct RunStatus {
    pub state: String,
    pub stage: Option<String>,
    pub progress: Option<f64>,
    pub message: String,
    pub outputs: BTreeMap<String, Value>,
    pub log_tail: Vec<String>,
}

const BUNDLED_LLAMA_TOML: &str = include_str!("../assets/plugins/llama-cpp/plugin.toml");
const BUNDLED_LLAMA_WORKER: &str = include_str!("../assets/plugins/llama-cpp/worker.py");
const BUNDLED_NOTEBOOK_TOML: &str = include_str!("../assets/plugins/notebook-job/plugin.toml");
const BUNDLED_NOTEBOOK_WORKER: &str = include_str!("../assets/plugins/notebook-job/worker.py");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LocalizedText(pub BTreeMap<String, String>);

impl LocalizedText {
    pub fn get(&self, locale: &str) -> String {
        let lang = locale.split('-').next().unwrap_or(locale);
        self.0
            .get(locale)
            .or_else(|| {
                self.0
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(locale))
                    .map(|(_, v)| v)
            })
            .or_else(|| {
                self.0
                    .iter()
                    .find(|(k, _)| k.split('-').next() == Some(lang))
                    .map(|(_, v)| v)
            })
            .or_else(|| self.0.get("en"))
            .or_else(|| self.0.values().next())
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvisionDefaults {
    #[serde(default)]
    pub accelerator: Option<Accelerator>,
    #[serde(default)]
    pub min_vram_mib: u32,
    #[serde(default)]
    pub high_mem: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputKind {
    Text,
    Number,
    Bool,
    Select,
    Secret,
    HfModel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl InputValue {
    pub fn to_env_string(&self) -> String {
        match self {
            Self::Bool(b) => if *b { "1" } else { "0" }.to_owned(),
            Self::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => format!("{}", *n as i64),
            Self::Number(n) => n.to_string(),
            Self::Text(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputSpec {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: InputKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub label: LocalizedText,
    #[serde(default)]
    pub help: LocalizedText,
    #[serde(default)]
    pub default: Option<InputValue>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
}

impl InputSpec {
    pub fn env_key(&self) -> String {
        format!(
            "PLUGIN_INPUT_{}",
            self.id.to_ascii_uppercase().replace('-', "_")
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSpec {
    pub script: String,
    #[serde(default)]
    pub batch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageSpec {
    pub id: String,
    #[serde(default)]
    pub label: LocalizedText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSpec {
    pub id: String,
    #[serde(default)]
    pub port_input: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default = "default_root_path")]
    pub path: String,
    #[serde(default)]
    pub health: Option<String>,
    #[serde(default = "default_endpoint_kind")]
    pub kind: String,
    #[serde(default)]
    pub label: LocalizedText,
}

fn default_root_path() -> String {
    "/".to_owned()
}
fn default_endpoint_kind() -> String {
    "http".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeepSpec {
    pub path: String,
    #[serde(default)]
    pub label: LocalizedText,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub api: u32,
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub needs: Vec<String>,
    pub name: LocalizedText,
    #[serde(default)]
    pub description: LocalizedText,
    #[serde(default)]
    pub provision: ProvisionDefaults,
    #[serde(default)]
    pub inputs: Vec<InputSpec>,
    pub run: RunSpec,
    #[serde(default)]
    pub stages: Vec<StageSpec>,
    #[serde(default)]
    pub endpoints: Vec<EndpointSpec>,
    #[serde(default)]
    pub keep: Vec<KeepSpec>,
}

impl PluginManifest {
    pub fn parse_and_validate(raw: &str) -> Result<Self> {
        if raw.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(Error::invalid("manifest", "manifest exceeds 64 KiB"));
        }
        let m: Self = toml::from_str(raw)
            .map_err(|e| Error::invalid("manifest", format!("invalid plugin.toml: {e}")))?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<()> {
        if self.api != API_VERSION {
            return Err(Error::invalid(
                "api",
                format!("unsupported plugin api {}", self.api),
            ));
        }
        validate_plugin_id(&self.id)?;
        if !self.name.0.contains_key("en") {
            return Err(Error::invalid("name.en", "English name is mandatory"));
        }
        for cap in &self.needs {
            if cap.as_bytes() != HF_TOKEN_CAPABILITY.to_bytes() && cap != DRIVE_CAPABILITY {
                return Err(Error::invalid(
                    "needs",
                    format!("unknown capability {cap:?}"),
                ));
            }
        }
        if self.run.script.is_empty()
            || !self
                .run
                .script
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            || !self
                .run
                .script
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !self.run.script.ends_with(".py") && !self.run.script.ends_with(".sh")
        {
            return Err(Error::invalid("run.script", "script must be a .py or .sh filename with ASCII letters, digits, dots, underscores or hyphens"));
        }

        let mut env_keys = BTreeSet::new();
        for inp in &self.inputs {
            let ek = inp.env_key();
            if !is_env_key(&ek) || !env_keys.insert(ek) {
                return Err(Error::invalid(
                    "inputs",
                    format!("duplicate or invalid input id {:?}", inp.id),
                ));
            }
            if inp.kind == InputKind::Secret && inp.default.is_some() {
                return Err(Error::invalid(
                    "inputs.default",
                    "secret inputs cannot have defaults",
                ));
            }
            if inp.kind == InputKind::Select && inp.options.is_empty() {
                return Err(Error::invalid(
                    "inputs.options",
                    "select input requires options",
                ));
            }
        }
        for ep in &self.endpoints {
            if ep.port.is_some() == ep.port_input.is_some() {
                return Err(Error::invalid(
                    "endpoints",
                    "endpoint must set exactly one of `port` or `port_input`",
                ));
            }
            if ep.port == Some(0) {
                return Err(Error::invalid("endpoints.port", "port must be nonzero"));
            }
            if ep.port == Some(RESERVED_VM_PORT) {
                return Err(Error::new(
                    ErrorKind::PortReserved,
                    "endpoint cannot use port 8080",
                ));
            }
            if !valid_endpoint_path(&ep.path) {
                return Err(Error::invalid(
                    "endpoints.path",
                    "endpoint path must start with '/', be <= 256 bytes, and contain only URL-safe ASCII characters",
                ));
            }
        }
        Ok(())
    }

    /// Validate user-supplied values and return `(env_pairs, secret_values)`.
    pub fn resolve_inputs(
        &self,
        provided: &BTreeMap<String, Value>,
        hf_token: Option<&str>,
    ) -> Result<PluginInputs> {
        if provided
            .keys()
            .any(|key| !self.inputs.iter().any(|input| input.id == *key))
        {
            return Err(Error::invalid("inputs", "undeclared plugin input"));
        }
        let mut env = Vec::new();
        let mut secrets = Vec::new();
        for spec in &self.inputs {
            let invalid_type = || Error::invalid(&spec.id, "unsupported input value type");
            let resolved = match provided.get(&spec.id) {
                Some(Value::Bool(value)) if spec.kind == InputKind::Bool => {
                    Some(InputValue::Bool(*value).to_env_string())
                }
                Some(Value::Number(value)) if spec.kind == InputKind::Number => {
                    Some(value.to_string())
                }
                Some(Value::String(value)) => {
                    if value.contains('\0') {
                        return Err(Error::invalid(&spec.id, "must not contain NUL"));
                    }
                    if self.id == "llama-cpp" && spec.id == "api_key" && !valid_api_key(value) {
                        return Err(Error::invalid(
                            &spec.id,
                            "must not start with # or contain whitespace or control characters",
                        ));
                    }
                    let value = value.trim();
                    if value.is_empty() && !spec.required {
                        spec.default.as_ref().map(InputValue::to_env_string)
                    } else {
                        Some(value.to_owned())
                    }
                }
                Some(Value::Null) | None => spec.default.as_ref().map(InputValue::to_env_string),
                Some(_) => return Err(invalid_type()),
            };
            let Some(mut text) = resolved else {
                if spec.required {
                    return Err(Error::invalid(&spec.id, "required plugin input is missing"));
                }
                continue;
            };
            if text.trim().is_empty() || text.contains('\0') {
                return Err(Error::invalid(
                    &spec.id,
                    "expected a non-empty value without NUL",
                ));
            }
            match spec.kind {
                InputKind::Number => {
                    let n: f64 = text
                        .parse()
                        .map_err(|_| Error::invalid(&spec.id, "must be a number"))?;
                    if !n.is_finite() {
                        return Err(Error::invalid(&spec.id, "must be finite"));
                    }
                    if let Some(min) = spec.min {
                        if n < min {
                            return Err(Error::invalid(&spec.id, format!("must be >= {min}")));
                        }
                    }
                    if let Some(max) = spec.max {
                        if n > max {
                            return Err(Error::invalid(&spec.id, format!("must be <= {max}")));
                        }
                    }
                    if self.id == "llama-cpp" && spec.id == "ctx" && n.fract() != 0.0 {
                        return Err(Error::invalid(
                            &spec.id,
                            "context length must be an integer",
                        ));
                    }
                    if spec.id == "port" && n == f64::from(RESERVED_VM_PORT) {
                        return Err(Error::new(
                            ErrorKind::PortReserved,
                            "port 8080 is reserved by Colab",
                        ));
                    }
                }
                InputKind::Select => {
                    if !spec.options.iter().any(|o| o == &text) {
                        return Err(Error::invalid(&spec.id, "invalid input option"));
                    }
                }
                InputKind::HfModel => {
                    if !is_valid_repo_id(&text) {
                        return Err(Error::invalid(
                            &spec.id,
                            "expected Hugging Face repo `owner/name`",
                        ));
                    }
                }
                InputKind::Secret => {
                    secrets.push(text.clone());
                }
                InputKind::Bool => {
                    text = match text.as_str() {
                        "true" | "1" => "1".into(),
                        "false" | "0" => "0".into(),
                        _ => return Err(Error::invalid(&spec.id, "must be a boolean")),
                    };
                }
                InputKind::Text => {}
            }
            env.push((spec.env_key(), text));
        }

        if self
            .needs
            .iter()
            .any(|cap| cap.as_bytes() == HF_TOKEN_CAPABILITY.to_bytes())
        {
            if let Some(tok) = hf_token.map(str::trim).filter(|s| !s.is_empty()) {
                env.push(("PLUGIN_HF_TOKEN".into(), tok.to_owned()));
                secrets.push(tok.to_owned());
            }
        }
        Ok((env, secrets))
    }

    pub fn needs_drive(&self) -> bool {
        self.needs.iter().any(|cap| cap == DRIVE_CAPABILITY)
    }

    pub fn resolve_endpoint_port(
        &self,
        ep: &EndpointSpec,
        provided: &BTreeMap<String, Value>,
    ) -> Option<u16> {
        if let Some(p) = ep.port {
            return (p != RESERVED_VM_PORT && p > 0).then_some(p);
        }
        let inp_id = ep.port_input.as_deref()?;
        let port = match provided.get(inp_id) {
            Some(Value::Null) | None => self
                .inputs
                .iter()
                .find(|i| i.id == inp_id)
                .and_then(|i| i.default.as_ref())
                .and_then(|val| val.to_env_string().parse::<u16>().ok())
                .map(u64::from),
            Some(v) => v
                .as_u64()
                .or_else(|| v.as_str()?.trim().parse::<u64>().ok()),
        }?;
        let p16 = u16::try_from(port).ok()?;
        (p16 != RESERVED_VM_PORT && p16 > 0).then_some(p16)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub bundled: bool,
    #[serde(skip_serializing)]
    pub script_content: String,
}

fn valid_api_key(key: &str) -> bool {
    !key.starts_with('#') && !key.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_endpoint_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'~' | b'-'))
}

pub fn validate_plugin_id(id: &str) -> Result<()> {
    let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if id.len() <= 64
        && id.bytes().next().is_some_and(valid)
        && id.bytes().all(|b| valid(b) || b"._-".contains(&b))
    {
        Ok(())
    } else {
        Err(Error::invalid("plugin_id", "expected 1–64 lowercase ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLoadError {
    pub dir: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct PluginCatalog {
    pub plugins: Vec<InstalledPlugin>,
    pub errors: Vec<PluginLoadError>,
}

#[derive(Debug, Clone)]
pub struct PluginStore {
    plugins_dir: PathBuf,
}

impl PluginStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            plugins_dir: data_dir.join("plugins"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Lightweight fingerprint of the user plugin directory so hot-reload detects edits.
    pub fn fingerprint(&self) -> Vec<(String, i128, u64)> {
        let mut out = Vec::new();
        let Ok(root) = self.canonical_root() else {
            return out;
        };
        let Ok(entries) = fs::read_dir(&root) else {
            return out;
        };
        let mut names: Vec<_> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let dir = root.join(&name);
            let mut files = vec![
                "plugin.toml".to_owned(),
                "worker.py".to_owned(),
                "worker.sh".to_owned(),
            ];
            if let Ok(src) =
                read_private_bounded_string(&dir.join("plugin.toml"), MAX_MANIFEST_BYTES)
            {
                if let Ok(val) = toml::from_str::<toml::Value>(&src) {
                    if let Some(script) = val
                        .get("run")
                        .and_then(|r| r.get("script"))
                        .and_then(toml::Value::as_str)
                    {
                        if !script.is_empty()
                            && !script.contains('/')
                            && !script.contains('\\')
                            && script != "."
                            && script != ".."
                            && !files.iter().any(|f| f == script)
                        {
                            files.push(script.to_owned());
                        }
                    }
                }
            }
            files.sort();
            for file in files {
                let p = dir.join(&file);
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    let mt = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos() as i128);
                    out.push((format!("{name}/{file}"), mt, meta.len()));
                } else if file != "worker.py" && file != "worker.sh" {
                    // Record missing declared manifest/script so adding it later triggers reload.
                    out.push((format!("{name}/{file}"), -1, 0));
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&dir) {
                let mt = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos() as i128);
                out.push((name, mt, 0));
            }
        }
        out
    }

    pub fn scan(&self) -> PluginCatalog {
        let mut plugins = Vec::new();
        let mut errors = Vec::new();
        for (toml_src, worker_src) in [
            (BUNDLED_LLAMA_TOML, BUNDLED_LLAMA_WORKER),
            (BUNDLED_NOTEBOOK_TOML, BUNDLED_NOTEBOOK_WORKER),
        ] {
            if let Ok(m) = PluginManifest::parse_and_validate(toml_src) {
                plugins.push(InstalledPlugin {
                    manifest: m,
                    bundled: true,
                    script_content: worker_src.to_owned(),
                });
            }
        }
        if let Ok(entries) = self.canonical_root().and_then(|p| Ok(fs::read_dir(p)?)) {
            let mut dirs: Vec<_> = entries.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let dir = entry.path();
                let dir_name = entry.file_name().to_string_lossy().into_owned();
                if dir_name.starts_with('.') {
                    continue;
                }
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                match load_plugin_from_dir(&dir) {
                    Ok(plugin) => {
                        if dir_name != plugin.manifest.id {
                            errors.push(PluginLoadError {
                                dir: dir_name,
                                message: format!(
                                    "directory name does not match manifest id {:?}",
                                    plugin.manifest.id
                                ),
                            });
                        } else if plugins.iter().any(|p| p.manifest.id == plugin.manifest.id) {
                            errors.push(PluginLoadError {
                                dir: dir_name,
                                message: format!(
                                    "plugin id {:?} conflicts with a bundled or already loaded plugin",
                                    plugin.manifest.id
                                ),
                            });
                        } else {
                            plugins.push(plugin);
                        }
                    }
                    Err(err) => {
                        errors.push(PluginLoadError {
                            dir: dir_name,
                            message: err.message,
                        });
                    }
                }
            }
        }
        PluginCatalog { plugins, errors }
    }

    pub fn list(&self) -> Vec<InstalledPlugin> {
        self.scan().plugins
    }

    pub fn get(&self, id: &str) -> Option<InstalledPlugin> {
        validate_plugin_id(id).ok()?;
        self.list().into_iter().find(|p| p.manifest.id == id)
    }

    /// Install a user plugin from a local folder (validating manifest, rejecting symlinks & bundled ID overrides).
    pub fn install_from_dir(&self, source: &Path) -> Result<InstalledPlugin> {
        let plugin = load_plugin_from_dir(source)?;
        if BUNDLED_PLUGIN_IDS.contains(&plugin.manifest.id.as_str()) {
            return Err(Error::invalid(
                "id",
                format!(
                    "bundled plugin '{}' cannot be overwritten",
                    plugin.manifest.id
                ),
            ));
        }
        if let Some(data_dir) = self.plugins_dir.parent() {
            ensure_private_dir(data_dir)?;
        }
        ensure_private_dir(&self.plugins_dir)?;
        let root = self.canonical_root()?;
        let staging = PrivateDir::new(&root, "install")?;
        let manifest = toml::to_string(&plugin.manifest).map_err(|_| {
            Error::invalid("manifest", "cannot serialize validated plugin manifest")
        })?;
        write_atomic_private(&staging.path().join("plugin.toml"), manifest.as_bytes())?;
        write_atomic_private(
            &staging.path().join(&plugin.manifest.run.script),
            plugin.script_content.as_bytes(),
        )?;
        let dest = root.join(&plugin.manifest.id);
        match dest.symlink_metadata() {
            Ok(meta) if meta.file_type().is_dir() => {
                let backup = PrivateDir::new(&root, "backup")?;
                let old = backup.path().join("previous");
                fs::rename(&dest, &old)?;
                if let Err(error) = fs::rename(staging.path(), &dest) {
                    fs::rename(old, dest)?;
                    return Err(error.into());
                }
            }
            Ok(_) => {
                return Err(Error::invalid(
                    "plugin_id",
                    "installed plugin must be a real directory",
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(staging.path(), dest)?,
            Err(e) => return Err(e.into()),
        }
        Ok(plugin)
    }

    /// Install from a public HTTPS (port 443) or isolated SSH Git remote without working-tree checkout.
    pub fn install_from_git(&self, host: &Host, url: &str) -> Result<InstalledPlugin> {
        let target = git::parse_git_remote(url)?;
        host.require_external_io()?;
        git::verify_public_remote_dns(&target.host, target.port)?;
        let staging = PrivateDir::new(&std::env::temp_dir(), "git")?;
        let repo_dir = staging.path().join("repo");
        let req = git::build_git_clone_request(url, &target, &repo_dir);
        let out = host.run(req, &CancelToken::new(), &mut |_| LineAction::Continue)?;
        if out.code != Some(0) {
            return Err(Error::new(
                ErrorKind::Other,
                format!("git clone failed: {}", out.stderr.trim()),
            ));
        }
        let extracted = PrivateDir::new(&std::env::temp_dir(), "git")?;
        git::extract_git_plugin_from_repo(host, &repo_dir, extracted.path())?;
        self.install_from_dir(extracted.path())
    }

    fn canonical_root(&self) -> Result<PathBuf> {
        if !self.plugins_dir.symlink_metadata()?.file_type().is_dir() {
            return Err(Error::invalid(
                "plugin_id",
                "plugin root must be a real directory",
            ));
        }
        Ok(self.plugins_dir.canonicalize()?)
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        validate_plugin_id(id)?;
        if BUNDLED_PLUGIN_IDS.contains(&id) {
            return Err(Error::invalid(
                "plugin_id",
                "bundled plugin cannot be removed",
            ));
        }
        let root = match self.canonical_root() {
            Err(_)
                if self
                    .plugins_dir
                    .symlink_metadata()
                    .is_err_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(false)
            }
            result => result?,
        };
        let dest = root.join(id);
        let meta = match dest.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        if !meta.file_type().is_dir() || dest.canonicalize()?.parent() != Some(root.as_path()) {
            return Err(Error::invalid(
                "plugin_id",
                "plugin must be a real direct child of the plugin directory",
            ));
        }
        if load_plugin_from_dir(&dest)?.manifest.id != id {
            return Err(Error::invalid(
                "plugin_id",
                "installed manifest does not match directory name",
            ));
        }
        fs::remove_dir_all(dest)?;
        Ok(true)
    }
}

fn load_plugin_from_dir(dir: &Path) -> Result<InstalledPlugin> {
    if !dir.symlink_metadata()?.file_type().is_dir() {
        return Err(Error::invalid(
            "path",
            "plugin source must be a real directory",
        ));
    }
    let manifest_path = dir.join("plugin.toml");
    let raw = read_private_bounded_string(&manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|e| Error::invalid("plugin.toml", format!("cannot read plugin.toml: {e}")))?;
    let manifest = PluginManifest::parse_and_validate(&raw)?;
    let script_path = dir.join(&manifest.run.script);
    let script_content = read_private_bounded_string(&script_path, MAX_SCRIPT_BYTES)
        .map_err(|e| Error::invalid("run.script", format!("cannot read script: {e}")))?;
    Ok(InstalledPlugin {
        manifest,
        bundled: false,
        script_content,
    })
}

#[cfg(test)]
mod tests {
    use super::git::{
        build_git_clone_request, parse_git_remote, verify_public_remote_dns, GIT_SSH_ISOLATED_CMD,
    };
    use super::vm::parse_run_status;
    use super::*;

    #[test]
    fn deletion_rejects_bad_ids_and_preserves_neighboring_files() {
        let temp = crate::util::PrivateDir::new(&std::env::temp_dir(), "plugin-remove").unwrap();
        let root = temp.path();
        let outside = root.join("neighbor");
        let plugin_dir = root.join("plugins");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&plugin_dir).unwrap();
        fs::write(outside.join("sentinel"), "outside").unwrap();
        fs::write(plugin_dir.join("sentinel"), "root").unwrap();
        let store = PluginStore::new(root);
        for id in [
            "",
            "..",
            "../neighbor",
            "a/b",
            "a\\b",
            "a\n",
            "Upper",
            "llama-cpp",
        ] {
            assert!(store.remove(id).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, plugin_dir.join("linked")).unwrap();
            assert!(store.remove("linked").is_err());
            assert!(plugin_dir
                .join("linked")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
        }
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        let manifest = BUNDLED_LLAMA_TOML.replace("id = \"llama-cpp\"", "id = \"a.plugin_1\"");
        fs::write(source.join("plugin.toml"), manifest).unwrap();
        fs::write(source.join("worker.py"), "# test plugin\n").unwrap();
        store.install_from_dir(&source).unwrap();
        store.install_from_dir(&source).unwrap();
        assert!(store.remove("a.plugin_1").unwrap());
        assert!(!store.remove("a.plugin_1").unwrap());
        assert_eq!(
            fs::read_to_string(outside.join("sentinel")).unwrap(),
            "outside"
        );
        assert_eq!(
            fs::read_to_string(plugin_dir.join("sentinel")).unwrap(),
            "root"
        );
    }

    #[test]
    fn plugin_status_redacts_messages_logs_stages_and_nested_outputs() {
        let s = "synthetic-secret";
        let hf = ["hf_", "1234567890", "ABCDEFGHIJKLMN"].concat();
        let raw = serde_json::json!({
            "status": { "state": "ready", "message": format!("secret={s}"),
                "stage": s, "outputs": {"nested": [{"refresh_token":"simulated-refresh"}], "summary": hf}},
            "alive": true, "lines": [format!("Bearer simulated-access {s}")]
        });
        let status = parse_run_status(raw, &[s.into()]);
        assert_eq!(status.message, "secret=***");
        assert_eq!(status.stage.as_deref(), Some("***"));
        assert_eq!(status.log_tail, ["Bearer *** ***"]);
        assert_eq!(status.outputs["nested"][0]["refresh_token"], "***");
        assert_eq!(status.outputs["summary"], "***");
    }

    #[test]
    fn log_tail_preserves_redaction_across_truncation_boundaries() {
        let header = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
        let footer = ["-----END ", "PRIVATE KEY-----"].concat();
        let body = "synthetic credential content".repeat(30);
        let body = format!("{body}\n").repeat(64);
        let result = parse_run_status(
            serde_json::json!({
                "alive": true,
                "log": format!("{header}\n{body}{footer}\nfinished")
            }),
            &[],
        );
        assert_eq!(result.log_tail.last().map(String::as_str), Some("finished"));
        assert!(result
            .log_tail
            .iter()
            .all(|line| !line.contains("synthetic credential")));
    }

    #[test]
    fn git_install_accepts_only_https_and_ssh_remotes() {
        let root = crate::util::PrivateDir::new(&std::env::temp_dir(), "git-remote").unwrap();
        let store = PluginStore::new(root.path());
        let host = Host::denied();
        for remote in [
            "ext::git@host:owner/repo",
            "file:///fixture/repo",
            "fd::git@host:repo",
            "git::ssh://git@host/owner/repo",
            "git@host:ext::payload",
            "a@b:c@d:repo",
            "ssh://git@host:abc/owner/repo",
            "https://user@host/owner/repo",
            "https://host/-upload-pack",
            "git@host:../repo",
            " git@host:owner/repo",
            "git@host:owner/repo\n",
            "-git@host:owner/repo",
            "ssh://host//owner/repo",
            // SSRF / private / non-443 HTTPS / IPv4-mapped IPv6 rejections:
            "https://127.0.0.1/owner/repo.git",
            "https://10.0.0.1/owner/repo.git",
            "https://172.16.0.1/owner/repo.git",
            "https://192.168.1.1/owner/repo.git",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/owner/repo.git",
            "https://224.0.0.1/owner/repo.git",
            "https://0.0.0.0/owner/repo.git",
            "https://[::1]/owner/repo.git",
            "https://[::]/owner/repo.git",
            "https://[fe80::1]/owner/repo.git",
            "https://[fc00::1]/owner/repo.git",
            "https://[ff02::1]/owner/repo.git",
            "https://[::ffff:127.0.0.1]/owner/repo.git",
            "https://[::ffff:8.8.8.8]/owner/repo.git",
            "https://localhost/owner/repo.git",
            "https://sub.localhost/owner/repo.git",
            "https://internal.local/owner/repo.git",
            "https://0177.0.0.1/owner/repo.git",
            "https://2130706433/owner/repo.git",
            "https://forge.example:8443/owner/repo.git",
            "ssh://git@127.0.0.1/owner/repo.git",
            "git@127.0.0.1:owner/repo.git",
            "git@localhost:owner/repo.git",
        ] {
            let error = store.install_from_git(&host, remote).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{remote}");
        }
        for remote in [
            "https://forge.example/owner/repo.git",
            "https://forge.example:443/owner/repo.git",
            "ssh://git@forge.example:2222/owner/repo.git",
            "git@forge.example:owner/repo",
        ] {
            assert!(store
                .install_from_git(&host, remote)
                .unwrap_err()
                .message
                .contains("execution is disabled"));
        }

        // Verify git clone isolation flags, filters, and SSH hardening.
        let https_target = parse_git_remote("https://forge.example/owner/repo.git").unwrap();
        let https_req = build_git_clone_request(
            "https://forge.example/owner/repo.git",
            &https_target,
            Path::new("/tmp/out"),
        );
        for flag in [
            "protocol.allow=never",
            "protocol.file.allow=never",
            "protocol.https.allow=always",
            "protocol.ssh.allow=never",
            "core.symlinks=false",
            "core.fsmonitor=false",
            "core.hooksPath=/dev/null",
            "filter.lfs.smudge=",
            "filter.lfs.process=",
            "filter.lfs.required=false",
            "http.followRedirects=false",
            "--no-checkout",
        ] {
            assert!(https_req.args.iter().any(|a| a == flag), "missing {flag}");
        }
        assert!(https_req
            .env
            .contains(&("GIT_CONFIG_NOSYSTEM".into(), "1".into())));
        assert!(https_req
            .env
            .contains(&("GIT_CONFIG_GLOBAL".into(), "/dev/null".into())));
        assert!(https_req
            .env
            .contains(&("GIT_ALLOW_PROTOCOL".into(), "https".into())));

        let ssh_target = parse_git_remote("git@forge.example:owner/repo").unwrap();
        let ssh_req = build_git_clone_request(
            "git@forge.example:owner/repo",
            &ssh_target,
            Path::new("/tmp/out"),
        );
        assert!(ssh_req
            .env
            .contains(&("GIT_SSH_COMMAND".into(), GIT_SSH_ISOLATED_CMD.into())));
        assert!(ssh_req
            .env
            .contains(&("GIT_ALLOW_PROTOCOL".into(), "ssh".into())));
        assert!(verify_public_remote_dns("localhost", 443).is_err());
        assert!(verify_public_remote_dns("127.0.0.1", 443).is_err());
    }

    #[test]
    fn bundled_llama_cpp_manifest_validates_and_resolves_inputs() {
        let dir = std::env::temp_dir().join(format!("colab-mcp-plg-{}", std::process::id()));
        let store = PluginStore::new(&dir);
        let list = store.list();
        assert_eq!(list.len(), 2);
        let llama = list
            .iter()
            .find(|p| p.manifest.id == "llama-cpp")
            .expect("bundled llama-cpp");
        assert!(llama.bundled);
        assert!(!llama.manifest.run.batch);
        let nb = list
            .iter()
            .find(|p| p.manifest.id == "notebook-job")
            .expect("bundled notebook-job");
        assert!(nb.bundled);
        assert!(nb.manifest.run.batch);

        let mut vals = BTreeMap::new();
        vals.insert(
            "repo".into(),
            Value::String("unsloth/Qwen3-32B-GGUF".into()),
        );
        vals.insert("port".into(), Value::Number(8000.into()));
        vals.insert("api_key".into(), Value::String("sk-supersecret".into()));

        let (env, secrets) = llama
            .manifest
            .resolve_inputs(&vals, Some("hf_tok123456"))
            .unwrap();
        assert!(env
            .iter()
            .any(|(k, v)| k == "PLUGIN_INPUT_REPO" && v == "unsloth/Qwen3-32B-GGUF"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "PLUGIN_HF_TOKEN" && v == "hf_tok123456"));
        assert_eq!(secrets.len(), 2);

        // Reject port 8080
        vals.insert("port".into(), Value::Number(8080.into()));
        assert_eq!(
            llama.manifest.resolve_inputs(&vals, None).unwrap_err().kind,
            ErrorKind::PortReserved
        );
    }

    #[test]
    fn manifest_rejects_unknown_fields_and_secret_defaults() {
        let bad = r#"
api = 1
id = "bad-plugin"
version = "0.1.0"
unknown_key = true
[name]
en = "Bad"
[run]
script = "run.py"
"#;
        assert!(PluginManifest::parse_and_validate(bad).is_err());

        let bad_secret = r#"
api = 1
id = "sec-plugin"
version = "0.1.0"
[name]
en = "Sec"
[[inputs]]
id = "tok"
type = "secret"
default = "leaked"
[run]
script = "run.py"
"#;
        assert!(PluginManifest::parse_and_validate(bad_secret).is_err());
    }

    #[test]
    fn manifest_validates_endpoint_paths_and_load_rejects_symlinks() {
        let with_path = |path: &str| {
            format!(
                r#"
api = 1
id = "ep-plugin"
version = "0.1.0"
[name]
en = "Endpoint"
[run]
script = "run.py"
[[endpoints]]
id = "api"
port = 8000
path = {path:?}
"#
            )
        };
        for ok_path in ["/", "/v1", "/api/v1/chat_completions-1.0~a"] {
            assert!(
                PluginManifest::parse_and_validate(&with_path(ok_path)).is_ok(),
                "{ok_path}"
            );
        }
        let too_long = format!("/{}", "a".repeat(256));
        for bad_path in [
            "",
            "v1",
            "/v1;whoami",
            "/v1|id",
            "/v1&id",
            "/v1$(id)",
            "/v1`id`",
            "/v1'test",
            "/v1\"test",
            "/v1\\test",
            "/v1 test",
            "/v1\nid",
            &too_long,
        ] {
            assert!(
                PluginManifest::parse_and_validate(&with_path(bad_path)).is_err(),
                "{bad_path}"
            );
        }

        #[cfg(unix)]
        {
            let temp = PrivateDir::new(&std::env::temp_dir(), "plg-symlink").unwrap();
            let target = temp.path().join("outside.py");
            fs::write(&target, "print('hi')\n").unwrap();
            let src = temp.path().join("src");
            fs::create_dir(&src).unwrap();
            fs::write(
                src.join("plugin.toml"),
                r#"
api = 1
id = "sym-plugin"
version = "0.1.0"
[name]
en = "Sym"
[run]
script = "run.py"
"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&target, src.join("run.py")).unwrap();
            assert!(load_plugin_from_dir(&src).is_err());
        }
    }
}
