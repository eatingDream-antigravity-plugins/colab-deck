//! Incremental per-section snapshot builder caching redacted JSON sections across publishes.

use super::coordinator::{AccountKey, ColabCoordinator, CoordinatorState, Versioned};
use super::snapshot::{
    secret_has_mask_char, secrets_hit_keys, PanelSnapshot, SnapshotSections, HISTORY_KEYS,
    HW_RATE_KEYS, USAGE_KEYS,
};
use crate::accounts::AccountRegistry;
use crate::error::{Error, ErrorKind};
use crate::location::country_of_region;
use crate::plugins::COMMUNITY_PLUGINS_URL;
use crate::sessions::{LedgerData, SpendMeterState, StartSource, StopReason};
use crate::settings::{Accelerator, BackendMode};
use crate::tunnel::TunnelState;
use crate::usage::{expected_rates_for, published_rate, session_estimated_rate, UsageSnapshot};
use crate::util::{display_path, now_secs, redact_json, value_contains_literal};
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

struct CachedSection<K: PartialEq> {
    key: Option<K>,
    val: Arc<Value>,
    had_literal: bool,
    secrets_ver: u64,
}

impl<K: PartialEq> CachedSection<K> {
    fn new() -> Self {
        Self {
            key: None,
            val: Arc::new(Value::Null),
            had_literal: false,
            secrets_ver: 0,
        }
    }

    fn get_or_build(
        &mut self,
        key: K,
        secrets: &[String],
        secrets_ver: u64,
        has_mask: bool,
        build: impl FnOnce() -> Value,
    ) -> Arc<Value> {
        if self.key.as_ref() == Some(&key) {
            if self.secrets_ver == secrets_ver {
                return self.val.clone();
            }
            if !self.had_literal && !has_mask && !value_contains_literal(&self.val, secrets) {
                self.secrets_ver = secrets_ver;
                return self.val.clone();
            }
        }
        let mut v = build();
        let hit = !secrets.is_empty() && value_contains_literal(&v, secrets);
        redact_json(&mut v, secrets);
        let arc = Arc::new(v);
        self.key = Some(key);
        self.val = arc.clone();
        self.had_literal = hit || has_mask;
        self.secrets_ver = secrets_ver;
        arc
    }

    fn get_or_build_numeric(
        &mut self,
        key: K,
        secrets: &[String],
        secrets_ver: u64,
        fixed_keys: &[&str],
        build: impl FnOnce() -> Value,
    ) -> Arc<Value> {
        let hit_keys = secrets_hit_keys(secrets, fixed_keys);
        if self.key.as_ref() == Some(&key) && !self.had_literal && !hit_keys {
            self.secrets_ver = secrets_ver;
            return self.val.clone();
        }
        let mut v = build();
        if hit_keys {
            redact_json(&mut v, secrets);
        }
        let arc = Arc::new(v);
        self.key = Some(key);
        self.val = arc.clone();
        self.had_literal = hit_keys;
        self.secrets_ver = secrets_ver;
        arc
    }
}

type LastErrorKey = (
    BackendMode,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

type AccountSummaryKey = (BackendMode, u64, u64, u64, Vec<(String, u64)>);

pub(super) struct SnapshotBuilder {
    active_account: CachedSection<(BackendMode, u64)>,
    accounts: CachedSection<(BackendMode, u64)>,
    private_emails_key: Option<(BackendMode, u64)>,
    private_emails: Arc<Vec<String>>,
    usage: CachedSection<(Option<UsageSnapshot>, u64)>,
    balance_history: CachedSection<(AccountKey, u64)>,
    sessions: CachedSection<(AccountKey, u64, u64, u64)>,
    hardware_rates: CachedSection<(BTreeMap<String, f64>, BTreeMap<String, u64>)>,
    ended_sessions: CachedSection<(AccountKey, u64)>,
    pending_stops: CachedSection<(AccountKey, u64)>,
    provision_jobs: CachedSection<(AccountKey, u64)>,
    tunnels: CachedSection<(AccountKey, u64)>,
    plugins: CachedSection<u64>,
    plugin_runs: CachedSection<(AccountKey, u64)>,
    code_runs: CachedSection<(AccountKey, u64)>,
    plugin_errors: CachedSection<u64>,
    plugins_dir: CachedSection<String>,
    account_summaries: CachedSection<AccountSummaryKey>,
    multi_account_totals: CachedSection<AccountSummaryKey>,
    settings: CachedSection<u64>,
    settings_path: CachedSection<String>,
    settings_error: CachedSection<Option<String>>,
    env: CachedSection<(AccountKey, Option<u64>)>,
    ledger_error: CachedSection<Option<String>>,
    accounts_error: CachedSection<Option<String>>,
    last_error: CachedSection<LastErrorKey>,
}

impl SnapshotBuilder {
    pub(super) fn new() -> Self {
        Self {
            active_account: CachedSection::new(),
            accounts: CachedSection::new(),
            private_emails_key: None,
            private_emails: Arc::new(Vec::new()),
            usage: CachedSection::new(),
            balance_history: CachedSection::new(),
            sessions: CachedSection::new(),
            hardware_rates: CachedSection::new(),
            ended_sessions: CachedSection::new(),
            pending_stops: CachedSection::new(),
            provision_jobs: CachedSection::new(),
            tunnels: CachedSection::new(),
            plugins: CachedSection::new(),
            plugin_runs: CachedSection::new(),
            code_runs: CachedSection::new(),
            plugin_errors: CachedSection::new(),
            plugins_dir: CachedSection::new(),
            account_summaries: CachedSection::new(),
            multi_account_totals: CachedSection::new(),
            settings: CachedSection::new(),
            settings_path: CachedSection::new(),
            settings_error: CachedSection::new(),
            env: CachedSection::new(),
            ledger_error: CachedSection::new(),
            accounts_error: CachedSection::new(),
            last_error: CachedSection::new(),
        }
    }
}

impl ColabCoordinator {
    pub(super) fn publish(&self) {
        let mut b = self.snapshot_write.lock().unwrap();
        let captured = capture_state(&self.state.lock().unwrap());
        let key = captured.key;
        let settings = captured.settings;
        let accounts = captured.accounts;
        let ledger = captured.ledger;
        let sample = captured.sample;
        let all_samples = captured.all_samples;
        let jobs = captured.jobs;
        let runs = captured.runs;
        let code_runs_ver = captured.code_runs;
        let plugins = captured.plugins;
        let plugin_errors_ver = captured.plugin_errors;
        let hf_token = captured.hf_token;
        let sver = captured.hf_token_ver;
        let ledger_error = captured.ledger_error;
        let accounts_error = captured.accounts_error;
        let accounts_error_kind = captured.accounts_error_kind;
        let settings_error = captured.settings_error;
        let secrets: Vec<String> = hf_token.into_iter().collect();
        let mask = secret_has_mask_char(&secrets);
        let tunnel_rev = self.tunnels.revision();
        let tunnels =
            b.tunnels
                .get_or_build((key.clone(), tunnel_rev), &secrets, sver, mask, || {
                    Value::Array(
                        self.tunnels
                            .list_for(&key.id, key.mode == BackendMode::Mock)
                            .into_iter()
                            .map(|t| {
                                let mut val = serde_json::to_value(&t).unwrap_or_default();
                                if let TunnelState::Failed { error } = &t.state {
                                    val["state"]["error"]["ui_kind"] = json!(error.ui_kind());
                                    val["state"]["error"]["localized"] = error.localized_json();
                                }
                                val
                            })
                            .collect(),
                    )
                });
        self.published_tunnels.store(tunnel_rev, Ordering::Relaxed);

        let now = now_secs();
        let sampled_at = sample.sampled_at.unwrap_or(now);

        let usage =
            b.usage
                .get_or_build_numeric((sample.usage, now), &secrets, sver, USAGE_KEYS, || {
                    match sample.usage {
                        Some(u) => json!({
                            "balance_cu": u.balance_cu,
                            "projected_balance_cu": u.projected_balance(now),
                            "rate_cu_per_hour": u.rate_cu_per_hour,
                            "assignments": u.assignments,
                            "eta_secs": u.eta_secs(now),
                            "fetched_at_secs": u.fetched_at_secs,
                            "sampled_at_epoch": u.fetched_at_secs,
                            "stale": u.stale,
                        }),
                        None => Value::Null,
                    }
                });
        let balance_history = b.balance_history.get_or_build_numeric(
            (key.clone(), sample.history.ver),
            &secrets,
            sver,
            HISTORY_KEYS,
            || json!(sample.history.as_slice()),
        );
        let sessions = b.sessions.get_or_build(
            (key.clone(), ledger.ver, sample.ver, sampled_at),
            &secrets,
            sver,
            mask,
            || project_sessions(&key, &ledger, &sample, sampled_at),
        );
        let pending_stops =
            b.pending_stops
                .get_or_build((key.clone(), ledger.ver), &secrets, sver, mask, || {
                    project_pending_stops(&key, &ledger)
                });
        let hardware_rates = b.hardware_rates.get_or_build_numeric(
            (
                ledger.hardware_rates.clone(),
                ledger.hardware_rate_recorded_at.clone(),
            ),
            &secrets,
            sver,
            HW_RATE_KEYS,
            || project_hardware_rates(&ledger),
        );
        let ended_sessions =
            b.ended_sessions
                .get_or_build((key.clone(), ledger.ver), &secrets, sver, mask, || {
                    project_ended_sessions(&key, &ledger)
                });
        let active_account =
            b.active_account
                .get_or_build((key.mode, accounts.ver), &secrets, sver, mask, || {
                    json!(accounts.active())
                });
        let accounts_val =
            b.accounts
                .get_or_build((key.mode, accounts.ver), &secrets, sver, mask, || {
                    json!(accounts.accounts)
                });
        if b.private_emails_key != Some((key.mode, accounts.ver)) {
            b.private_emails = Arc::new(
                accounts
                    .accounts
                    .iter()
                    .filter_map(|account| account.email.clone())
                    .collect(),
            );
            b.private_emails_key = Some((key.mode, accounts.ver));
        }
        let private_emails = b.private_emails.clone();

        let provision_jobs =
            b.provision_jobs
                .get_or_build((key.clone(), jobs.ver), &secrets, sver, mask, || {
                    Value::Array(
                        jobs.iter()
                            .filter(|j| j.account == key)
                            .map(|j| json!(j.view))
                            .collect(),
                    )
                });
        let plugin_runs =
            b.plugin_runs
                .get_or_build((key.clone(), runs.ver), &secrets, sver, mask, || {
                    Value::Array(
                        runs.iter()
                            .filter(|r| r.context.key == key)
                            .map(|r| json!(r.info))
                            .collect(),
                    )
                });
        let plugins_val = b
            .plugins
            .get_or_build(plugins.ver, &secrets, sver, mask, || {
                json!(plugins.data.as_ref())
            });
        let code_runs = b.code_runs.get_or_build(
            (key.clone(), code_runs_ver.ver),
            &secrets,
            sver,
            mask,
            || {
                Value::Array(
                    code_runs_ver
                        .iter()
                        .filter(|r| r.context.key == key)
                        .map(|r| json!(r.info))
                        .collect(),
                )
            },
        );
        let plugin_errors =
            b.plugin_errors
                .get_or_build(plugin_errors_ver.ver, &secrets, sver, mask, || {
                    json!(plugin_errors_ver.data.as_ref())
                });
        let plugins_dir_str = display_path(self.plugin_store.dir());
        let plugins_dir =
            b.plugins_dir
                .get_or_build(plugins_dir_str.clone(), &secrets, sver, mask, || {
                    Value::String(plugins_dir_str)
                });
        let summary_key: AccountSummaryKey = (
            key.mode,
            accounts.ver,
            ledger.ver,
            now / 15,
            all_samples
                .iter()
                .map(|(id, s)| (id.clone(), s.ver))
                .collect(),
        );
        let account_summaries =
            b.account_summaries
                .get_or_build(summary_key.clone(), &secrets, sver, mask, || {
                    project_account_summaries(&key, &accounts, &ledger, &all_samples, now)
                });
        let multi_account_totals =
            b.multi_account_totals
                .get_or_build(summary_key, &secrets, sver, mask, || {
                    project_multi_account_totals(&accounts, &all_samples, now)
                });
        let settings_val = b
            .settings
            .get_or_build(settings.ver, &secrets, sver, mask, || {
                json!(settings.data.as_ref())
            });
        let settings_path_str = display_path(self.settings_store.path());
        let settings_path =
            b.settings_path
                .get_or_build(settings_path_str.clone(), &secrets, sver, mask, || {
                    Value::String(settings_path_str)
                });
        let settings_error_val =
            b.settings_error
                .get_or_build(settings_error.clone(), &secrets, sver, mask, || {
                    json!(settings_error)
                });
        let env_val = b.env.get_or_build(
            (key.clone(), sample.env.as_ref().map(|e| e.ver)),
            &secrets,
            sver,
            mask,
            || {
                sample
                    .env
                    .as_ref()
                    .map_or(Value::Null, |e| json!(e.data.as_ref()))
            },
        );
        let ledger_error_val =
            b.ledger_error
                .get_or_build(ledger_error.clone(), &secrets, sver, mask, || {
                    json!(ledger_error)
                });
        let accounts_error_val =
            b.accounts_error
                .get_or_build(accounts_error.clone(), &secrets, sver, mask, || {
                    json!(accounts_error)
                });
        let last_err = b.last_error.get_or_build(
            (
                key.mode,
                accounts_error.clone(),
                accounts_error_kind.clone(),
                ledger_error.clone(),
                sample.error.clone(),
                sample.error_kind.clone(),
            ),
            &secrets,
            sver,
            mask,
            || {
                let (e, k, l) = compute_last_error(
                    key.mode,
                    accounts_error.as_deref(),
                    accounts_error_kind.as_deref(),
                    ledger_error.as_deref(),
                    sample.error.as_deref(),
                    sample.error_kind.as_deref(),
                );
                json!([e, k, l])
            },
        );
        let guard_paused = sample.guard_paused
            || sample.sampled_at.is_none()
            || ledger_error.is_some()
            || (key.mode == BackendMode::Real && accounts_error.is_some());

        let sections = SnapshotSections {
            entries: [
                ("backend_mode", Arc::new(json!(key.mode))),
                ("active_account", active_account),
                ("accounts", accounts_val),
                ("usage", usage),
                ("balance_history", balance_history),
                ("sessions", sessions),
                ("hardware_rates", hardware_rates),
                ("ended_sessions", ended_sessions),
                ("sampled_at_epoch", Arc::new(json!(sample.sampled_at))),
                (
                    "syncing",
                    Arc::new(Value::Bool(sample.sampled_at.is_none())),
                ),
                ("guard_paused", Arc::new(Value::Bool(guard_paused))),
                ("pending_stops", pending_stops),
                ("provision_jobs", provision_jobs),
                ("tunnels", tunnels),
                ("plugins", plugins_val),
                ("plugin_runs", plugin_runs),
                ("hf_token_set", Arc::new(Value::Bool(!secrets.is_empty()))),
                ("settings", settings_val),
                ("settings_path", settings_path),
                ("settings_error", settings_error_val),
                ("env", env_val),
                ("ledger_error", ledger_error_val),
                ("accounts_error", accounts_error_val),
                ("last_error", Arc::new(last_err[0].clone())),
                ("last_error_kind", Arc::new(last_err[1].clone())),
                ("last_error_localized", Arc::new(last_err[2].clone())),
                ("code_runs", code_runs),
                ("plugin_errors", plugin_errors),
                ("plugins_dir", plugins_dir),
                (
                    "community_plugins_url",
                    Arc::new(Value::String(COMMUNITY_PLUGINS_URL.into())),
                ),
                ("account_summaries", account_summaries),
                ("multi_account_totals", multi_account_totals),
            ],
        };

        let previous = self.cached_snapshot();
        if previous
            .sections
            .as_ref()
            .is_some_and(|prev| prev.eq_fast(&sections))
        {
            return;
        }
        // A public tool result must not satisfy an app poll's revision check.
        let rev = previous.rev + 2;
        *self.snapshot.write().unwrap() =
            Arc::new(PanelSnapshot::from_sections(rev, sections, private_emails));
    }
}

struct CapturedState {
    key: AccountKey,
    settings: Versioned<crate::settings::Settings>,
    accounts: Versioned<AccountRegistry>,
    ledger: Versioned<LedgerData>,
    sample: Versioned<super::state::AccountSample>,
    all_samples: Vec<(String, Versioned<super::state::AccountSample>)>,
    jobs: Versioned<Vec<super::state::ManagedJob>>,
    runs: Versioned<Vec<super::state::ManagedRun>>,
    code_runs: Versioned<Vec<super::state::ManagedCodeRun>>,
    plugins: Versioned<Vec<crate::plugins::InstalledPlugin>>,
    plugin_errors: Versioned<Vec<crate::plugins::PluginLoadError>>,
    hf_token: Option<String>,
    hf_token_ver: u64,
    ledger_error: Option<String>,
    accounts_error: Option<String>,
    accounts_error_kind: Option<String>,
    settings_error: Option<String>,
}

fn capture_state(state: &CoordinatorState) -> CapturedState {
    let key = state.active_key();
    let sample = state
        .samples
        .get(&key)
        .cloned()
        .unwrap_or_else(|| state.empty_sample.clone());
    let accounts = state.accounts_versioned(key.mode).clone();
    let all_samples = accounts
        .accounts
        .iter()
        .map(|acc| {
            let k = AccountKey {
                mode: key.mode,
                id: acc.id.clone(),
            };
            let s = state
                .samples
                .get(&k)
                .cloned()
                .unwrap_or_else(|| state.empty_sample.clone());
            (acc.id.clone(), s)
        })
        .collect();
    CapturedState {
        key: key.clone(),
        settings: state.settings.clone(),
        accounts,
        ledger: state.ledger_versioned(key.mode).clone(),
        sample,
        all_samples,
        jobs: state.jobs.clone(),
        runs: state.runs.clone(),
        code_runs: state.code_runs.clone(),
        plugins: state.plugins.clone(),
        plugin_errors: state.plugin_errors.clone(),
        hf_token: state.hf_token.clone(),
        hf_token_ver: state.hf_token_ver,
        ledger_error: (key.mode == BackendMode::Real)
            .then(|| state.real_ledger_error.clone())
            .flatten(),
        accounts_error: state
            .real_accounts_error
            .as_ref()
            .map(|error| error.message.clone()),
        accounts_error_kind: state
            .real_accounts_error
            .as_ref()
            .map(|error| error.ui_kind().to_owned()),
        settings_error: state.settings_error.clone(),
    }
}

fn project_sessions(
    key: &AccountKey,
    ledger: &LedgerData,
    sample: &super::state::AccountSample,
    sampled_at: u64,
) -> Value {
    let mut active_by_ep: HashMap<&str, &crate::sessions::TrackedSession> = HashMap::new();
    for row in &ledger.sessions {
        if row.account_id == key.id && row.is_active() {
            if let Some(ep) = row.endpoint.as_deref() {
                active_by_ep.entry(ep).or_insert(row);
            }
        }
    }
    Value::Array(
        sample
            .live
            .iter()
            .map(|s| {
                let row = active_by_ep.get(s.endpoint.as_str()).copied();
                let tracked = row.filter(|t| t.name != "[?]");
                let observed = ledger
                    .observed_for(&key.id, &s.endpoint)
                    .filter(|_| tracked.is_none());
                let display = s
                    .name
                    .as_deref()
                    .or_else(|| tracked.map(|t| t.name.as_str()));
                let rate = tracked
                    .map(|t| session_estimated_rate(t, &sample.rates, ledger))
                    .or_else(|| sample.rates.get(&s.endpoint).copied())
                    .or_else(|| {
                        observed
                            .and_then(|o| o.spend.last_share_cu_per_hour)
                            .map(|r| (r, false))
                    });
                let spend = tracked
                    .map(|t| &t.spend)
                    .or_else(|| observed.map(|o| &o.spend));
                let started_at = spend.map_or(sampled_at, |meter| meter.started_at_secs);
                let start_source = if tracked.is_some() {
                    StartSource::Tracked
                } else {
                    observed.map_or(StartSource::FirstSeen, |o| o.start_source)
                };
                let watchdog = tracked.and_then(|t| t.watchdog.as_ref()).map(|w| {
                    json!({
                        "armed": w.armed,
                        "cancelled": w.cancelled,
                        "deadline_secs": w.deadline_secs,
                        "deadline_epoch": w.deadline_secs,
                        "remaining_secs": w.enforced_deadline_secs().map(|d| d.saturating_sub(sampled_at)),
                        "idle_timeout_secs": w.idle_timeout_secs,
                    })
                });
                let region = s
                    .region
                    .as_deref()
                    .or_else(|| tracked.and_then(|t| t.region.as_deref()));
                let country = region.and_then(country_of_region);
                json!({
                    "display_name": display.unwrap_or("[?]"),
                    "is_orphan": display.is_none_or(|name| name == "[?]"),
                    "endpoint": s.endpoint,
                    "hardware": s.hardware,
                    "shape": s.shape,
                    "gpu": tracked.and_then(|t| t.gpu.as_deref()),
                    "vram_mib": tracked.and_then(|t| t.vram_mib),
                    "region": region,
                    "country": country,
                    "drive_connected_at_epoch": tracked.and_then(|t| t.drive_connected_at),
                    "started_at_epoch": started_at,
                    "uptime_secs": sampled_at.saturating_sub(started_at),
                    "start_source": start_source,
                    "external_name": observed.and_then(|o| o.external_name.as_deref()),
                    "rate_cu_per_hour": rate.map(|r| r.0),
                    "rate_measured": rate.is_some_and(|r| r.1),
                    "spend_cu": spend.and_then(SpendMeterState::spend),
                    "spend_estimated": spend.is_none_or(|meter| meter.estimated),
                    "watchdog": watchdog,
                    "guard_decision": sample.decisions.get(&s.endpoint),
                    "pending_stop": row.and_then(|t| t.pending_stop.as_ref()),
                })
            })
            .collect(),
    )
}

fn project_pending_stops(key: &AccountKey, ledger: &LedgerData) -> Value {
    Value::Array(
        ledger
            .sessions
            .iter()
            .filter(|s| s.account_id == key.id && s.is_active())
            .filter_map(|s| {
                s.pending_stop.as_ref().map(|stop| {
                    json!({
                        "session": s.name,
                        "endpoint": s.endpoint,
                        "status": stop,
                        "is_orphan": s.is_orphan || s.name == "[?]"
                    })
                })
            })
            .collect(),
    )
}

fn project_hardware_rates(ledger: &LedgerData) -> Value {
    let mut map = Map::with_capacity(Accelerator::ALL.len());
    for acc in Accelerator::ALL {
        let measured_std = ledger
            .hardware_rates
            .get(LedgerData::hw_key_str(acc, false))
            .copied();
        let measured_hi = ledger
            .hardware_rates
            .get(LedgerData::hw_key_str(acc, true))
            .copied();
        let measured = measured_std.or(measured_hi);
        let tiers = expected_rates_for(acc, false, None, ledger);
        let high_mem_tiers = if acc.supports_high_mem() {
            expected_rates_for(acc, true, None, ledger)
        } else {
            Vec::new()
        };
        map.insert(
            acc.as_str().to_owned(),
            json!({
                "cu_per_hour": measured.unwrap_or_else(|| published_rate(acc, false)),
                "high_mem_cu_per_hour": measured_hi.unwrap_or_else(|| published_rate(acc, true)),
                "measured": measured.is_some(),
                "high_mem_measured": measured_hi.is_some(),
                "tiers": tiers,
                "high_mem_tiers": high_mem_tiers,
            }),
        );
    }
    Value::Object(map)
}

fn project_account_summaries(
    active_key: &AccountKey,
    accounts: &AccountRegistry,
    ledger: &LedgerData,
    all_samples: &[(String, Versioned<super::state::AccountSample>)],
    now: u64,
) -> Value {
    let by_id: HashMap<&str, &super::state::AccountSample> = all_samples
        .iter()
        .map(|(id, sample)| (id.as_str(), sample.data.as_ref()))
        .collect();
    Value::Array(
        accounts
            .accounts
            .iter()
            .map(|profile| {
                let sample = by_id.get(profile.id.as_str()).copied();
                let usage = sample.and_then(|s| s.usage);
                let sessions: Vec<Value> = sample
                    .map(|s| {
                        s.live
                            .iter()
                            .map(|sess| {
                                let tracked = ledger
                                    .active_for_account(&profile.id)
                                    .into_iter()
                                    .find(|t| {
                                        t.endpoint.as_deref() == Some(sess.endpoint.as_str())
                                    });
                                let display = sess.name.as_deref().or_else(|| {
                                    tracked.filter(|t| t.name != "[?]").map(|t| t.name.as_str())
                                });
                                let region = sess
                                    .region
                                    .as_deref()
                                    .or_else(|| tracked.and_then(|t| t.region.as_deref()));
                                json!({
                                    "display_name": display.unwrap_or("[?]"),
                                    "is_orphan": display.is_none_or(|n| n == "[?]"),
                                    "endpoint": sess.endpoint,
                                    "hardware": sess.hardware,
                                    "region": region,
                                    "country": region.and_then(country_of_region),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json!({
                    "id": profile.id,
                    "label": profile.label,
                    "email": profile.email,
                    "auth_mode": profile.auth_mode,
                    "active": profile.id == active_key.id,
                    "balance_cu": usage.map(|u| u.balance_cu),
                    "projected_balance_cu": usage.map(|u| u.projected_balance(now)),
                    "rate_cu_per_hour": usage.map(|u| u.rate_cu_per_hour),
                    "stale": usage.is_none_or(|u| u.stale),
                    "sampled_at_epoch": sample.and_then(|s| s.sampled_at),
                    "session_count": sessions.len(),
                    "sessions": sessions,
                    "error": sample.and_then(|s| s.error.as_deref()),
                })
            })
            .collect(),
    )
}

fn project_multi_account_totals(
    accounts: &AccountRegistry,
    all_samples: &[(String, Versioned<super::state::AccountSample>)],
    now: u64,
) -> Value {
    let mut total_balance = 0.0_f64;
    let mut total_projected = 0.0_f64;
    let mut total_rate = 0.0_f64;
    let mut total_sessions = 0usize;
    let mut accounts_with_balance = 0usize;
    for (_, sample) in all_samples {
        total_sessions += sample.live.len();
        if let Some(u) = sample.usage {
            total_balance += u.balance_cu;
            total_projected += u.projected_balance(now);
            total_rate += u.rate_cu_per_hour;
            accounts_with_balance += 1;
        }
    }
    json!({
        "account_count": accounts.accounts.len(),
        "accounts_with_balance": accounts_with_balance,
        "total_balance_cu": (accounts_with_balance > 0).then_some(total_balance),
        "total_projected_balance_cu": (accounts_with_balance > 0).then_some(total_projected),
        "total_rate_cu_per_hour": (accounts_with_balance > 0).then_some(total_rate),
        "total_sessions": total_sessions,
    })
}

fn project_ended_sessions(key: &AccountKey, ledger: &LedgerData) -> Value {
    let mut ended: Vec<_> = ledger
        .sessions
        .iter()
        .rev()
        .filter(|row| row.account_id == key.id)
        .filter_map(|row| row.stopped.as_ref().map(|stop| (row, stop)))
        .collect();
    ended.sort_by_key(|(_, stop)| Reverse(stop.at_secs));
    Value::Array(
        ended
            .into_iter()
            .take(10)
            .map(|(row, stop)| {
                let reason = match &stop.reason {
                    StopReason::User => "user_stop",
                    StopReason::Guard { limit, .. } => match limit.to_ascii_lowercase().as_str() {
                        "spend" => "guard_spend",
                        "runtime" => "guard_runtime",
                        "balance" => "guard_balance",
                        "idle" => "watchdog_idle",
                        "deadline" => "watchdog_deadline",
                        _ => "guard_spend",
                    },
                    StopReason::Provision => "provision",
                    StopReason::Vanished => "vanished",
                };
                json!({
                    "name": row.name,
                    "hardware": row.hardware.as_deref().unwrap_or(row.accelerator.as_str()),
                    "started_at_epoch": row.spend.started_at_secs,
                    "ended_at_epoch": stop.at_secs,
                    "duration_secs": row.uptime_secs(stop.at_secs),
                    "spend_cu": row.spend.spend(),
                    "stop_reason": reason,
                })
            })
            .collect(),
    )
}

fn compute_last_error(
    mode: BackendMode,
    accounts_error: Option<&str>,
    accounts_error_kind: Option<&str>,
    ledger_error: Option<&str>,
    sample_error: Option<&str>,
    sample_error_kind: Option<&str>,
) -> (Option<String>, Option<String>, Option<Value>) {
    if mode == BackendMode::Real {
        if let Some(err) = accounts_error {
            let e = Error::new(ErrorKind::AuthRequired, err);
            let kind = accounts_error_kind
                .map(str::to_owned)
                .unwrap_or_else(|| e.ui_kind().to_owned());
            return (Some(err.to_owned()), Some(kind), Some(e.localized_json()));
        }
        if let Some(err) = ledger_error {
            let e = Error::new(ErrorKind::Io, err);
            return (
                Some(err.to_owned()),
                Some(e.ui_kind().to_owned()),
                Some(e.localized_json()),
            );
        }
        if let Some(err) = sample_error {
            let e = Error::new(ErrorKind::Other, err);
            let kind = sample_error_kind
                .map(str::to_owned)
                .unwrap_or_else(|| e.ui_kind().to_owned());
            let localized = Error::new(
                match kind.as_str() {
                    "cli_missing" => ErrorKind::NotInstalled,
                    "auth_expired" | "auth_mismatch" => ErrorKind::AuthRequired,
                    "quota" => ErrorKind::SessionLimitReached,
                    "no_gpu" => ErrorKind::CapacityRefused,
                    "not_found" => ErrorKind::SessionGone,
                    _ => ErrorKind::Other,
                },
                err,
            )
            .localized_json();
            return (Some(err.to_owned()), Some(kind), Some(localized));
        }
        return (None, None, None);
    }
    if let Some(err) = sample_error {
        let e = Error::new(ErrorKind::Other, err);
        let kind = sample_error_kind
            .map(str::to_owned)
            .unwrap_or_else(|| e.ui_kind().to_owned());
        (Some(err.to_owned()), Some(kind), Some(e.localized_json()))
    } else {
        (None, None, None)
    }
}
