//! Immutable panel snapshot representation, fast equality, and lazy private/public materialization.

use crate::util::{redact_json, value_contains_literal};
use serde_json::{json, Map, Value};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

pub(super) const USAGE_KEYS: &[&str] = &[
    "balance_cu",
    "projected_balance_cu",
    "rate_cu_per_hour",
    "assignments",
    "eta_secs",
    "fetched_at_secs",
    "sampled_at_epoch",
    "stale",
];
pub(super) const HISTORY_KEYS: &[&str] = &["at_secs", "balance_cu"];
pub(super) const HW_RATE_KEYS: &[&str] = &[
    "NONE",
    "T4",
    "L4",
    "G4",
    "A100",
    "H100",
    "V5E1",
    "V6E1",
    "cu_per_hour",
    "high_mem_cu_per_hour",
    "measured",
    "high_mem_measured",
    "tiers",
    "high_mem_tiers",
    "vram_gib",
    "high_mem",
    "source",
    "measured_at_epoch",
];

pub(super) const IDX_BACKEND_MODE: usize = 0;
pub(super) const IDX_ACTIVE_ACCOUNT: usize = 1;
pub(super) const IDX_USAGE: usize = 3;
pub(super) const IDX_SESSIONS: usize = 5;
pub(super) const IDX_TUNNELS: usize = 13;
pub(super) const IDX_SETTINGS: usize = 17;

pub(super) fn secrets_hit_keys(secrets: &[String], keys: &[&str]) -> bool {
    secrets.iter().flat_map(|s| s.lines()).any(|secret| {
        let trimmed = secret.trim();
        !trimmed.is_empty() && keys.iter().any(|k| k.contains(secret))
    })
}

pub(super) fn secret_has_mask_char(secrets: &[String]) -> bool {
    secrets.iter().any(|s| s.contains('*'))
}

#[derive(Clone)]
pub(super) struct SnapshotSections {
    pub(super) entries: [(&'static str, Arc<Value>); 32],
}

impl SnapshotSections {
    pub(super) fn eq_fast(&self, other: &Self) -> bool {
        self.entries
            .iter()
            .zip(&other.entries)
            .all(|((_, a), (_, b))| Arc::ptr_eq(a, b) || *a == *b)
    }

    pub(super) fn to_private_value(&self) -> Value {
        let mut map = Map::with_capacity(36);
        for (k, v) in &self.entries {
            map.insert((*k).to_owned(), (**v).clone());
        }
        Value::Object(map)
    }

    pub(super) fn to_public_value(&self, private_emails: &[String]) -> Value {
        let mut map = Map::with_capacity(36);
        let redact_usage = secrets_hit_keys(private_emails, USAGE_KEYS);
        let redact_hist = secrets_hit_keys(private_emails, HISTORY_KEYS);
        let redact_hw = secrets_hit_keys(private_emails, HW_RATE_KEYS);
        let has_mask = secret_has_mask_char(private_emails);
        let maybe_redact = |val: &mut Value| {
            if !private_emails.is_empty()
                && (has_mask || value_contains_literal(val, private_emails))
            {
                redact_json(val, private_emails);
            }
        };
        for (k, v) in &self.entries {
            let mut val = (**v).clone();
            match *k {
                "active_account" => {
                    make_account_public(&mut val, private_emails);
                    maybe_redact(&mut val);
                }
                "accounts" | "account_summaries" => {
                    if let Some(arr) = val.as_array_mut() {
                        for account in arr {
                            make_account_public(account, private_emails);
                        }
                    }
                    maybe_redact(&mut val);
                }
                "usage" => {
                    if redact_usage {
                        redact_json(&mut val, private_emails);
                    }
                }
                "balance_history" => {
                    if redact_hist {
                        redact_json(&mut val, private_emails);
                    }
                }
                "hardware_rates" => {
                    if redact_hw {
                        redact_json(&mut val, private_emails);
                    }
                }
                _ => maybe_redact(&mut val),
            }
            map.insert((*k).to_owned(), val);
        }
        Value::Object(map)
    }
}

pub struct PanelSnapshot {
    pub rev: u64,
    pub(super) sections: Option<SnapshotSections>,
    private_emails: Arc<Vec<String>>,
    payload: OnceLock<Value>,
    public_payload: OnceLock<Value>,
    pub summary: String,
}

impl PanelSnapshot {
    pub(super) fn empty() -> Self {
        let payload = OnceLock::new();
        let _ = payload.set(Value::Null);
        let public_payload = OnceLock::new();
        let _ = public_payload.set(Value::Null);
        Self {
            rev: 0,
            sections: None,
            private_emails: Arc::new(Vec::new()),
            payload,
            public_payload,
            summary: String::new(),
        }
    }

    pub(super) fn from_sections(
        rev: u64,
        sections: SnapshotSections,
        private_emails: Arc<Vec<String>>,
    ) -> Self {
        let summary = concise_summary_from_sections(&sections, &private_emails);
        Self {
            rev,
            sections: Some(sections),
            private_emails,
            payload: OnceLock::new(),
            public_payload: OnceLock::new(),
            summary,
        }
    }

    pub fn effective_ssr_theme(&self) -> &'static str {
        let settings = self
            .sections
            .as_ref()
            .and_then(|s| s.entries[IDX_SETTINGS].1.as_object())
            .or_else(|| {
                self.payload
                    .get()
                    .and_then(|p| p.get("settings"))
                    .and_then(Value::as_object)
            });
        let theme = settings
            .and_then(|s| s.get("theme"))
            .and_then(Value::as_str)
            .unwrap_or("system");
        let last_host = settings
            .and_then(|s| s.get("last_host_theme").or_else(|| s.get("lastHostTheme")))
            .and_then(Value::as_str)
            .unwrap_or("dark");
        let eff = if theme == "system" { last_host } else { theme };
        if eff == "light" {
            "light"
        } else {
            "dark"
        }
    }

    pub fn json(&self, since_rev: Option<u64>, entered: Instant) -> Value {
        if since_rev == Some(self.rev) {
            return json!({
                "unchanged": true,
                "rev": self.rev,
                "hash": self.rev.to_string(),
                "server_ms": entered.elapsed().as_millis() as u64
            });
        }
        let payload = self.payload.get_or_init(|| {
            self.sections
                .as_ref()
                .map_or(Value::Null, SnapshotSections::to_private_value)
        });
        Self::decorate(payload, self.rev, entered)
    }

    pub fn public_json(&self, entered: Instant) -> Value {
        let payload = self.public_payload.get_or_init(|| {
            self.sections
                .as_ref()
                .map_or(Value::Null, |s| s.to_public_value(&self.private_emails))
        });
        Self::decorate(payload, self.rev.saturating_sub(1), entered)
    }

    fn decorate(payload: &Value, rev: u64, entered: Instant) -> Value {
        let mut value = payload.clone();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("rev".into(), json!(rev));
            obj.insert("hash".into(), json!(rev.to_string()));
            obj.insert(
                "server_ms".into(),
                json!(entered.elapsed().as_millis() as u64),
            );
            obj.insert("unchanged".into(), json!(false));
        }
        value
    }
}

fn make_account_public(value: &mut Value, emails: &[String]) {
    if let Some(account) = value.as_object_mut() {
        account.remove("email");
        let label = account["label"].as_str().unwrap_or_default();
        if emails.iter().any(|email| {
            !email.is_empty()
                && label
                    .to_ascii_lowercase()
                    .contains(&email.to_ascii_lowercase())
        }) || label.split_whitespace().any(|word| {
            word.split_once('@')
                .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
        }) {
            account.insert("label".into(), account["id"].clone());
        }
    }
}

fn concise_summary_from_sections(sections: &SnapshotSections, private_emails: &[String]) -> String {
    let mode = sections.entries[IDX_BACKEND_MODE]
        .1
        .as_str()
        .unwrap_or("real");
    let mut public_active = (*sections.entries[IDX_ACTIVE_ACCOUNT].1).clone();
    make_account_public(&mut public_active, private_emails);
    if !private_emails.is_empty() && value_contains_literal(&public_active, private_emails) {
        redact_json(&mut public_active, private_emails);
    }
    let account = public_active["label"].as_str().unwrap_or("Local ADC");
    let usage = &sections.entries[IDX_USAGE].1;
    let balance = usage["balance_cu"]
        .as_f64()
        .map_or("unknown".into(), |b| format!("{b:.2} CU"));
    let rate = usage["rate_cu_per_hour"]
        .as_f64()
        .map_or("unknown".into(), |r| format!("{r:.2} CU/h"));
    let sessions = sections.entries[IDX_SESSIONS]
        .1
        .as_array()
        .map_or(0, Vec::len);
    let tunnels = sections.entries[IDX_TUNNELS].1.as_array().map_or(0, |all| {
        all.iter()
            .filter(|t| !matches!(t["state"]["state"].as_str(), Some("stopped" | "failed")))
            .count()
    });
    format!("Colab Deck ({mode}, {account}): balance {balance}, burn {rate}, {sessions} active runtime(s), {tunnels} active tunnel(s).")
}
