//! [DP3.1] Session ledger and tracked runtime state.
//!
//! Strictly Layer 3: depends ONLY on DP1 (`settings`) and DP2 (`cli`),
//! never on usage attribution (DP4) or guard/watchdog logic (DP5).

use crate::cli::ServerSession;
use crate::error::{Error, ErrorKind, Result};
use crate::settings::{Accelerator, GuardPolicy};
use crate::util::{
    ensure_private_dir, fnv1a_64, lock_file, read_private_bounded, read_private_bounded_stamped,
    write_atomic_private, DiskStamp, PrivateDir, MAX_STATE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

mod history;
pub(crate) use history::recover_cli_history;

/// What the host knows about a session's VM-side watchdog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogState {
    /// Absolute local Unix timestamp when the VM watchdog will release the runtime.
    pub deadline_secs: Option<u64>,
    pub idle_timeout_secs: Option<u64>,
    pub cancelled: bool,
    /// True only when the VM confirmed the watchdog process is alive and can unassign.
    pub armed: bool,
}

impl WatchdogState {
    pub fn enforced_deadline_secs(&self) -> Option<u64> {
        self.deadline_secs.filter(|_| self.armed && !self.cancelled)
    }

    pub(crate) fn enforced_idle_timeout_secs(&self) -> Option<u64> {
        self.idle_timeout_secs
            .filter(|&secs| secs > 0 && self.armed && !self.cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    User,
    Guard { limit: String, detail: String },
    Provision,
    Vanished,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopRecord {
    pub at_secs: u64,
    pub reason: StopReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingStop {
    pub reason: StopReason,
    pub attempts: u32,
    pub retry_at_epoch: u64,
    pub last_error: Option<String>,
}

impl PendingStop {
    pub fn new(reason: StopReason) -> Self {
        Self {
            reason,
            attempts: 0,
            retry_at_epoch: 0,
            last_error: None,
        }
    }

    pub fn retry(&mut self, now: u64, error: String) {
        self.attempts = self.attempts.saturating_add(1);
        self.retry_at_epoch = now.saturating_add((5_u64 << self.attempts.min(6)).min(300));
        self.last_error = Some(error);
    }
}

/// Spend meter persisted per tracked session (integrated by DP4 `usage.rs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendMeterState {
    pub started_at_secs: u64,
    pub spend_cu: f64,
    pub rate_known: bool,
    pub estimated: bool,
    pub integrated_to_secs: u64,
    pub last_share_cu_per_hour: Option<f64>,
    pub last_observed_secs: Option<u64>,
}

impl SpendMeterState {
    pub fn new(started_at_secs: u64) -> Self {
        Self {
            started_at_secs,
            spend_cu: 0.0,
            rate_known: false,
            estimated: false,
            integrated_to_secs: started_at_secs,
            last_share_cu_per_hour: None,
            last_observed_secs: None,
        }
    }

    pub fn spend(&self) -> Option<f64> {
        self.rate_known.then_some(self.spend_cu)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartSource {
    Tracked,
    CliHistory,
    FirstSeen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedUnmanaged {
    pub account_id: String,
    pub endpoint: String,
    #[serde(default)]
    pub external_name: Option<String>,
    #[serde(default)]
    pub hardware: Option<String>,
    pub start_source: StartSource,
    pub spend: SpendMeterState,
    pub last_seen_secs: u64,
}

/// Account rate evidence is shared by polling processes and survives restarts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateAttribution {
    #[serde(default)]
    pub(crate) saw_concurrent: bool,
    #[serde(default)]
    pub(crate) concurrent_baseline_unknown: bool,
    pub(crate) combined_rate: Option<f64>,
    pub(crate) sole: Option<SoleRate>,
    pub(crate) observed_at_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SoleRate {
    pub(crate) endpoint: String,
    pub(crate) cu_per_hour: f64,
    pub(crate) stable_since_secs: u64,
}

/// A session created or managed by `colab-mcp`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackedSession {
    pub name: String,
    pub account_id: String,
    pub endpoint: Option<String>,
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation: Option<AllocationIntent>,
    #[serde(default)]
    pub is_orphan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
    pub accelerator: Accelerator,
    pub high_mem: bool,
    pub gpu: Option<String>,
    pub vram_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_connected_at: Option<u64>,
    pub policy: GuardPolicy,
    pub spend: SpendMeterState,
    pub watchdog: Option<WatchdogState>,
    pub stopped: Option<StopRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_stop: Option<PendingStop>,
    pub measured_rate_cu_per_hour: Option<f64>,
    pub below_spec: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllocationIntent {
    /// Name of a private per-invocation CLI state directory, with no parent path.
    pub(crate) receipt: Option<String>,
    pub(crate) prior_endpoints: BTreeSet<String>,
}

impl TrackedSession {
    pub fn is_active(&self) -> bool {
        self.stopped.is_none()
    }

    pub fn uptime_secs(&self, now: u64) -> u64 {
        let end = self.stopped.as_ref().map(|s| s.at_secs).unwrap_or(now);
        end.saturating_sub(self.spend.started_at_secs)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LedgerData {
    pub sessions: Vec<TrackedSession>,
    /// Last measured hardware burn rate keyed by `<ACC>:<high_mem>` (or `<ACC>:<high_mem>:<vram_gib>`).
    pub hardware_rates: BTreeMap<String, f64>,
    /// Unix timestamp when each key in `hardware_rates` was last measured.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hardware_rate_recorded_at: BTreeMap<String, u64>,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub observed_unmanaged: BTreeMap<String, ObservedUnmanaged>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rate_attribution: BTreeMap<String, RateAttribution>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deployments: BTreeMap<String, DeployEndpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub code_runs: Vec<PersistedCodeRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCodeRun {
    pub exec_id: String,
    pub account_id: String,
    pub session: String,
    pub endpoint: String,
    pub language: String,
    pub code_bytes: usize,
    pub started_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    #[serde(default)]
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeployEndpoint {
    pub(crate) owned: bool,
    pub(crate) runs: BTreeMap<String, DeployRunLease>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct DeployRunLease {
    pub(crate) account_id: String,
    pub(crate) ports: BTreeSet<u16>,
    #[serde(default)]
    pub(crate) generation: u64,
    #[serde(default)]
    pub(crate) registered_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<DeployRunMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedRunEndpoint {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) kind: String,
    pub(crate) remote_port: u16,
    pub(crate) path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) health: Option<String>,
}

fn default_had_secrets() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct DeployRunMetadata {
    pub(crate) session: String,
    pub(crate) plugin_id: String,
    pub(crate) created: bool,
    pub(crate) started_at_secs: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) endpoints: Vec<PersistedRunEndpoint>,
    #[serde(default = "default_had_secrets")]
    pub(crate) had_secrets: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) batch: Option<bool>,
}

impl LedgerData {
    pub(crate) fn hw_key_str(acc: Accelerator, high_mem: bool) -> &'static str {
        let hm = high_mem && acc.supports_high_mem();
        match (acc, hm) {
            (Accelerator::None, false) => "NONE:std",
            (Accelerator::None, true) => "NONE:hi",
            (Accelerator::T4, false) => "T4:std",
            (Accelerator::T4, true) => "T4:hi",
            (Accelerator::L4, _) => "L4:std",
            (Accelerator::G4, _) => "G4:std",
            (Accelerator::A100, false) => "A100:std",
            (Accelerator::A100, true) => "A100:hi",
            (Accelerator::H100, _) => "H100:std",
            (Accelerator::TpuV5e1, _) => "V5E1:std",
            (Accelerator::TpuV6e1, _) => "V6E1:std",
        }
    }

    pub fn hw_key(acc: Accelerator, high_mem: bool) -> String {
        Self::hw_key_str(acc, high_mem).to_owned()
    }

    /// Bucket a probed GPU VRAM MiB value to the nearest advertised tier for multi-size GPUs (e.g. A100 40/80 GB).
    pub fn vram_gib_bucket(acc: Accelerator, vram_mib: Option<u32>) -> Option<u32> {
        let choices = acc.vram_choices_gib();
        if choices.len() < 2 {
            return None;
        }
        let mib = vram_mib?;
        let gib = (mib as f64 / 1024.0).round() as u32;
        choices
            .iter()
            .copied()
            .min_by_key(|&tier| tier.abs_diff(gib))
            .filter(|&tier| tier.abs_diff(gib) <= 12)
    }

    pub fn hw_key_with_vram(acc: Accelerator, high_mem: bool, vram_gib: Option<u32>) -> String {
        let base = Self::hw_key_str(acc, high_mem);
        match vram_gib {
            Some(gib) if acc.vram_choices_gib().len() >= 2 => format!("{base}:{gib}"),
            _ => base.to_owned(),
        }
    }

    pub fn active_for_account(&self, account_id: &str) -> Vec<&TrackedSession> {
        self.sessions
            .iter()
            .filter(|s| s.account_id == account_id && s.is_active())
            .collect()
    }

    pub(crate) fn observed_for(
        &self,
        account_id: &str,
        endpoint: &str,
    ) -> Option<&ObservedUnmanaged> {
        self.observed_unmanaged
            .get(endpoint)
            .filter(|row| row.account_id == account_id)
    }

    pub(crate) fn released_since(&self, account: &str, endpoint: &str, since: u64) -> bool {
        self.sessions.iter().any(|row| {
            row.account_id == account
                && row.endpoint.as_deref() == Some(endpoint)
                && row.stopped.as_ref().is_some_and(|stop| {
                    stop.at_secs >= since && stop.reason != StopReason::Vanished
                })
        })
    }

    pub fn find_active_mut(&mut self, account_id: &str, name: &str) -> Option<&mut TrackedSession> {
        self.sessions
            .iter_mut()
            .find(|s| s.account_id == account_id && s.name == name && s.is_active())
    }

    pub fn find_live_mut(
        &mut self,
        account_id: &str,
        live: &ServerSession,
    ) -> Option<&mut TrackedSession> {
        let active = |row: &&TrackedSession| row.account_id == account_id && row.is_active();
        let exact = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, row)| active(row))
            .find(|(_, row)| row.endpoint.as_ref() == Some(&live.endpoint));
        let index = exact.map(|(i, _)| i).or_else(|| {
            self.sessions
                .iter()
                .enumerate()
                .filter(|(_, row)| active(row))
                .find(|(_, row)| {
                    row.endpoint.is_none()
                        && row.pending_stop.is_none()
                        && row.allocation.is_none()
                        && live.name.as_ref() == Some(&row.name)
                })
                .map(|(i, _)| i)
        })?;
        self.sessions.get_mut(index)
    }

    pub(crate) fn target_mut(
        &mut self,
        account_id: &str,
        name: &str,
        endpoint: Option<&str>,
    ) -> Option<&mut TrackedSession> {
        self.sessions.iter_mut().find(|s| {
            s.account_id == account_id
                && s.is_active()
                && match endpoint {
                    Some(endpoint) => s.endpoint.as_deref() == Some(endpoint),
                    None => s.endpoint.is_none() && s.name == name,
                }
        })
    }

    pub(crate) fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    pub fn record_session(&mut self, mut session: TrackedSession) -> &mut TrackedSession {
        session.generation = self.next_generation();
        self.sessions.push(session);
        while self.sessions.len() > 100 {
            let Some(index) = self.sessions[..self.sessions.len() - 1]
                .iter()
                .position(|s| !s.is_active())
            else {
                break;
            };
            self.sessions.remove(index);
        }
        let index = self.sessions.len() - 1;
        &mut self.sessions[index]
    }

    /// Reconcile live `colab sessions` output against tracked active sessions:
    /// attach discovered endpoints and mark vanished sessions as stopped.
    pub fn reconcile(&mut self, account_id: &str, live: &[ServerSession], now: u64) {
        self.reconcile_sample(account_id, live, now, self.generation);
    }

    pub(crate) fn reconcile_sample(
        &mut self,
        account_id: &str,
        live: &[ServerSession],
        now: u64,
        generation: u64,
    ) {
        let mut by_endpoint: HashMap<&str, &ServerSession> = HashMap::with_capacity(live.len());
        let mut by_name: HashMap<&str, &ServerSession> = HashMap::with_capacity(live.len());
        for row in live {
            by_endpoint.insert(row.endpoint.as_str(), row);
            if let Some(name) = row.name.as_deref() {
                by_name.insert(name, row);
            }
        }
        for s in &mut self.sessions {
            if s.account_id != account_id
                || !s.is_active()
                || s.generation > generation
                || s.allocation.is_some()
                || s.endpoint.as_ref().is_some_and(|endpoint| {
                    self.deployments.get(endpoint).is_some_and(|deployment| {
                        deployment
                            .runs
                            .values()
                            .any(|run| run.generation > generation)
                    })
                })
            {
                continue;
            }
            if s.endpoint.is_none() && s.pending_stop.is_some() {
                continue;
            }
            let found = match &s.endpoint {
                Some(endpoint) => by_endpoint.get(endpoint.as_str()).copied(),
                None => by_name.get(s.name.as_str()).copied(),
            };
            if let Some(found) = found {
                if s.endpoint.is_none() {
                    self.generation += 1;
                    s.generation = self.generation;
                    s.endpoint = Some(found.endpoint.clone());
                }
                if s.region.is_none() && found.region.is_some() {
                    s.region = found.region.clone();
                }
            } else if s.pending_stop.is_none()
                && s.endpoint.is_some()
                && now.saturating_sub(s.spend.started_at_secs) >= 15
            {
                s.stopped = Some(StopRecord {
                    at_secs: now,
                    reason: StopReason::Vanished,
                });
            }
        }
        self.deployments.retain(|endpoint, deployment| {
            if by_endpoint.contains_key(endpoint.as_str()) {
                return true;
            }
            deployment.runs.retain(|_, run| {
                run.account_id != account_id
                    || run.generation > generation
                    || now.saturating_sub(run.registered_at_secs) < 15
                    || self.sessions.iter().any(|row| {
                        row.is_active()
                            && row.account_id == account_id
                            && row.endpoint.as_ref() == Some(endpoint)
                    })
            });
            !deployment.runs.is_empty()
        });
        // Older ledgers recorded the endpoint, run ID and ports but omitted
        // the session name. Recover it only from that exact live endpoint.
        for (endpoint, deployment) in &mut self.deployments {
            let Some(name) = by_endpoint
                .get(endpoint.as_str())
                .and_then(|row| row.name.as_ref())
            else {
                continue;
            };
            for lease in deployment.runs.values_mut().filter(|run| {
                run.account_id == account_id
                    && run.generation <= generation
                    && run.metadata.is_none()
            }) {
                lease.metadata = Some(DeployRunMetadata {
                    session: name.clone(),
                    plugin_id: "unknown".into(),
                    created: false,
                    started_at_secs: lease.registered_at_secs,
                    endpoints: Vec::new(),
                    had_secrets: false,
                    batch: None,
                });
            }
        }
    }

    pub fn mark_stopped(&mut self, account_id: &str, name: &str, reason: StopReason, now: u64) {
        if let Some(s) = self.find_active_mut(account_id, name) {
            s.pending_stop = None;
            s.stopped = Some(StopRecord {
                at_secs: now,
                reason,
            });
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionLedger {
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SessionClaim {
    pub account_id: String,
    pub identity: String,
    pub name: String,
}

pub(crate) struct SessionLease {
    _directory: PrivateDir,
    _lock: File,
}

/// Cross-process per-run advisory lease (`<data_dir>/code_exec_claims/<exec_id>.lock`).
/// Released automatically on drop or process crash.
pub(crate) struct CodeRunLease {
    _lock: File,
}

fn valid_code_claim_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

impl SessionLedger {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("ledger.json"),
        }
    }

    pub(crate) fn stamp(&self) -> DiskStamp {
        DiskStamp::of_path(&self.path)
    }

    fn load_with_raw(&self) -> Result<(LedgerData, Option<Vec<u8>>, DiskStamp)> {
        let recovery = |kind, detail: &dyn std::fmt::Display| {
            Error::new(
                kind,
                format!("cost guard ledger recovery required: cannot read ledger.json ({detail})"),
            )
        };
        match read_private_bounded_stamped(&self.path, MAX_STATE_BYTES) {
            Ok((raw, stamp)) => {
                let data =
                    serde_json::from_slice(&raw).map_err(|e| recovery(ErrorKind::Parse, &e))?;
                Ok((data, Some(raw), stamp))
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&self.path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok((LedgerData::default(), None, DiskStamp::Missing))
            }
            Err(e) => Err(recovery(ErrorKind::Io, &e)),
        }
    }

    pub fn load(&self) -> Result<LedgerData> {
        self.load_with_raw().map(|(data, _, _)| data)
    }

    pub(crate) fn load_stamped(&self) -> Result<(LedgerData, DiskStamp)> {
        self.load_with_raw().map(|(data, _, stamp)| (data, stamp))
    }

    pub fn save(&self, data: &LedgerData) -> Result<()> {
        #[derive(Serialize)]
        struct MergedLedger<'a> {
            sessions: &'a [TrackedSession],
            hardware_rates: &'a BTreeMap<String, f64>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            hardware_rate_recorded_at: &'a BTreeMap<String, u64>,
            generation: u64,
            observed_unmanaged: BTreeMap<&'a str, &'a ObservedUnmanaged>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            rate_attribution: BTreeMap<&'a str, &'a RateAttribution>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            deployments: &'a BTreeMap<String, DeployEndpoint>,
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            code_runs: &'a [PersistedCodeRun],
        }

        let _lock = lock_file(&self.path.with_extension("lock"))?;
        let (current, raw, _) = self.load_with_raw()?;
        if raw.is_none() && *data == LedgerData::default() {
            return Ok(());
        }
        let mut observed: BTreeMap<&str, &ObservedUnmanaged> = data
            .observed_unmanaged
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        for (endpoint, obs) in &current.observed_unmanaged {
            if observed
                .get(endpoint.as_str())
                .is_none_or(|row| row.last_seen_secs <= obs.last_seen_secs)
            {
                observed.insert(endpoint.as_str(), obs);
            }
        }
        let mut attribution: BTreeMap<&str, &RateAttribution> = data
            .rate_attribution
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        for (account, attr) in &current.rate_attribution {
            if attribution
                .get(account.as_str())
                .is_none_or(|row| row.observed_at_secs <= attr.observed_at_secs)
            {
                attribution.insert(account.as_str(), attr);
            }
        }
        let merged = MergedLedger {
            sessions: &data.sessions,
            hardware_rates: &data.hardware_rates,
            hardware_rate_recorded_at: &data.hardware_rate_recorded_at,
            generation: data.generation.max(current.generation),
            observed_unmanaged: observed,
            rate_attribution: attribution,
            deployments: &data.deployments,
            code_runs: &data.code_runs,
        };
        let encoded = serde_json::to_vec(&merged)?;
        if raw.as_deref() != Some(encoded.as_slice()) {
            write_atomic_private(&self.path, &encoded)?;
        }
        Ok(())
    }

    pub(crate) fn update<T>(
        &self,
        change: impl FnOnce(&mut LedgerData) -> Result<T>,
    ) -> Result<(T, LedgerData, DiskStamp)> {
        let _lock = lock_file(&self.path.with_extension("lock"))?;
        let (mut data, raw, initial_stamp) = self.load_with_raw()?;
        let before_compact = match &raw {
            Some(bytes) if !bytes.contains(&b'\n') => None,
            Some(_) => Some(serde_json::to_vec(&data)?),
            None => Some(serde_json::to_vec(&data)?),
        };
        let result = change(&mut data)?;
        let encoded = serde_json::to_vec(&data)?;
        let unchanged = match (&raw, &before_compact) {
            (Some(r), None) => r.as_slice() == encoded.as_slice(),
            (_, Some(before)) => before.as_slice() == encoded.as_slice(),
            _ => false,
        };
        let stamp = if !unchanged {
            write_atomic_private(&self.path, &encoded)?;
            self.stamp()
        } else {
            initial_stamp
        };
        Ok((result, data, stamp))
    }

    pub(crate) fn lock_endpoint(&self, endpoint: &str) -> Result<File> {
        let key = fnv1a_64(endpoint.as_bytes());
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
            ensure_private_dir(&parent.join("endpoints"))?;
        }
        lock_file(
            &self
                .path
                .with_file_name("endpoints")
                .join(format!("{key:016x}.lock")),
        )
    }

    /// Call under the ledger lock. A crashed provisioner releases its lease automatically.
    pub(crate) fn active_claims(&self) -> Result<Vec<SessionClaim>> {
        let root = self.path.with_file_name("reservations");
        let dirs = match fs::read_dir(root) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut claims = Vec::new();
        for dir in dirs {
            let dir = dir?;
            if !dir.file_type()?.is_dir()
                || !dir
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cmcp-provision-")
            {
                continue;
            }
            let lock = match File::open(dir.path().join("claim.lock")) {
                Ok(lock) => lock,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            match lock.try_lock_shared() {
                Ok(()) => match fs::remove_dir_all(dir.path()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                },
                Err(TryLockError::WouldBlock) => {
                    match read_private_bounded(&dir.path().join("claim.json"), MAX_STATE_BYTES) {
                        Ok(raw) => claims.push(serde_json::from_slice(&raw)?),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        Ok(claims)
    }

    /// The caller holds the ledger lock from the quota check through lease creation.
    pub(crate) fn claim(&self, claim: &SessionClaim) -> Result<SessionLease> {
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        let reservations = self.path.with_file_name("reservations");
        ensure_private_dir(&reservations)?;
        let directory = PrivateDir::new(&reservations, "provision")?;
        let lock = lock_file(&directory.path().join("claim.lock"))?;
        write_atomic_private(
            &directory.path().join("claim.json"),
            &serde_json::to_vec(claim)?,
        )?;
        Ok(SessionLease {
            _directory: directory,
            _lock: lock,
        })
    }

    fn code_exec_claims_dir(&self) -> PathBuf {
        self.path.with_file_name("code_exec_claims")
    }

    /// Try to acquire an exclusive cross-process lease for `exec_id`.
    /// Returns `Ok(None)` when another active worker/process already holds the lease.
    pub(crate) fn try_claim_code_run(&self, exec_id: &str) -> Result<Option<CodeRunLease>> {
        if !valid_code_claim_id(exec_id) {
            return Err(Error::invalid("exec_id", "invalid code execution id"));
        }
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent)?;
        }
        let claims_dir = self.code_exec_claims_dir();
        ensure_private_dir(&claims_dir)?;
        let path = claims_dir.join(format!("{exec_id}.lock"));
        for _ in 0..3 {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
                #[cfg(target_os = "linux")]
                options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
                #[cfg(target_os = "macos")]
                options.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
            }
            let file = options.open(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(Error::invalid("lock", "lock target must be a regular file"));
            }
            match file.try_lock() {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let same_inode = fs::symlink_metadata(&path).is_ok_and(|cur| {
                            cur.is_file() && cur.dev() == meta.dev() && cur.ino() == meta.ino()
                        });
                        if !same_inode {
                            continue;
                        }
                    }
                    return Ok(Some(CodeRunLease { _lock: file }));
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    /// Prune unlocked claim files for runs that are no longer present in the ledger.
    pub(crate) fn prune_code_run_claims(&self) -> Result<()> {
        let claims_dir = self.code_exec_claims_dir();
        let entries = match fs::read_dir(&claims_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let active: BTreeSet<String> = self
            .load()?
            .code_runs
            .into_iter()
            .map(|r| r.exec_id)
            .collect();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(exec_id) = name_str.strip_suffix(".lock") else {
                continue;
            };
            if active.contains(exec_id) {
                continue;
            }
            let path = entry.path();
            let mut options = OpenOptions::new();
            options.read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                #[cfg(target_os = "linux")]
                options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
                #[cfg(target_os = "macos")]
                options.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                continue;
            }
            if file.try_lock().is_ok() {
                let _ = fs::remove_file(&path);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::history::{CLI_HISTORY_FILES, CLI_HISTORY_TAIL_BYTES};
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::time::{Duration, SystemTime};

    #[test]
    fn session_reconciliation_keeps_a_newer_registration_and_its_lease() {
        use serde_json::json;

        let root = PrivateDir::new(&std::env::temp_dir(), "stale-session-sample").unwrap();
        let sampler = SessionLedger::new(root.path());
        let generation = sampler.load().unwrap().generation;
        let endpoint = "runtime-late";
        SessionLedger::new(root.path())
            .update(|ledger| {
                let row = serde_json::from_value(json!({
                    "name": "late", "account_id": "fixture", "endpoint": endpoint,
                    "accelerator": "G4", "high_mem": false, "policy": GuardPolicy::unlimited(),
                    "spend": SpendMeterState::new(100), "below_spec": false
                }))?;
                ledger.record_session(row);
                let lease_generation = ledger.next_generation();
                ledger
                    .deployments
                    .entry(endpoint.into())
                    .or_default()
                    .runs
                    .insert(
                        "run-late".into(),
                        DeployRunLease {
                            account_id: "fixture".into(),
                            ports: BTreeSet::from([8000]),
                            generation: lease_generation,
                            registered_at_secs: 100,
                            metadata: None,
                        },
                    );
                Ok(())
            })
            .unwrap();
        let (_, preserved, _) = sampler
            .update(|ledger| {
                ledger.reconcile_sample("fixture", &[], 200, generation);
                Ok(())
            })
            .unwrap();
        assert!(preserved.sessions[0].is_active());
        assert!(preserved.deployments[endpoint]
            .runs
            .contains_key("run-late"));

        let (_, reconciled, _) = sampler
            .update(|ledger| {
                ledger.reconcile_sample("fixture", &[], 201, preserved.generation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            reconciled.sessions[0].stopped.as_ref().unwrap().reason,
            StopReason::Vanished
        );
        assert!(!reconciled.deployments.contains_key(endpoint));
    }

    #[test]
    fn cli_history_endpointless_prune_ends_earlier_creations_in_its_file() {
        let root = PrivateDir::new(&std::env::temp_dir(), "cli-prune").unwrap();
        fs::write(root.path().join("runtime.jsonl"), concat!(
            "{\"timestamp\":\"1970-01-01T01:00:00Z\",\"event_type\":\"session_created\",\"endpoint\":\"runtime-before\"}\n",
            "{\"timestamp\":\"1970-01-01T01:00:10Z\",\"event_type\":\"session_terminated\",\"reason\":\"prune\"}\n",
            "{\"timestamp\":\"1970-01-01T01:00:20Z\",\"event_type\":\"session_created\",\"endpoint\":\"runtime-after\"}\n",
        )).unwrap();
        let history = recover_cli_history(
            root.path(),
            &BTreeSet::from(["runtime-before", "runtime-after"]),
            7200,
        );
        assert!(!history.contains_key("runtime-before"));
        assert_eq!(history["runtime-after"].started_at_secs, 3620);
    }

    #[test]
    fn unreadable_ledger_is_preserved_and_concurrent_updates_merge() {
        let root = PrivateDir::new(&std::env::temp_dir(), "ledger-transaction").unwrap();
        let path = root.path().join("ledger.json");
        let store = SessionLedger::new(root.path());
        assert!(store.load().unwrap().sessions.is_empty());
        fs::write(&path, b"{incomplete").unwrap();
        let result = store.save(&LedgerData::default()).unwrap_err();
        assert_eq!(result.kind, ErrorKind::Parse);
        assert!(result.message.contains("recovery required"));
        assert_eq!(fs::read(&path).unwrap(), b"{incomplete");

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(
            store.save(&LedgerData::default()).unwrap_err().kind,
            ErrorKind::Io
        );
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        fs::write(&path, br#"{"sessions":[],"hardware_rates":{}}"#).unwrap();
        let stale = store.load().unwrap();
        assert!(stale.observed_unmanaged.is_empty());

        // Independent handles exercise the OS lock used by separate processes.
        std::thread::scope(|scope| {
            for index in 0..12 {
                let writer = SessionLedger::new(root.path());
                scope.spawn(move || {
                    writer
                        .update(|ledger| {
                            ledger
                                .hardware_rates
                                .insert(format!("fixture-{index}"), f64::from(index));
                            let endpoint = format!("runtime-{index}");
                            ledger.observed_unmanaged.insert(
                                endpoint.clone(),
                                ObservedUnmanaged {
                                    account_id: "fixture".into(),
                                    endpoint,
                                    external_name: None,
                                    hardware: None,
                                    start_source: StartSource::FirstSeen,
                                    spend: SpendMeterState::new(1000),
                                    last_seen_secs: 1000,
                                },
                            );
                            Ok(())
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(store.load().unwrap().hardware_rates.len(), 12);
        store.save(&stale).unwrap();
        assert_eq!(store.load().unwrap().observed_unmanaged.len(), 12);
    }

    #[test]
    fn cli_history_scan_limits_files_and_reads_only_their_tails() {
        use std::io::Write;

        let root = PrivateDir::new(&std::env::temp_dir(), "history-limits").unwrap();
        let write_event = |file: &mut File, endpoint: &str| {
            writeln!(file, r#"{{"timestamp":"1970-01-01T00:00:30Z","event_type":"session_created","endpoint":"{endpoint}"}}"#).unwrap();
        };
        let older = root.path().join("older.jsonl");
        let mut older = File::create(older).unwrap();
        write_event(&mut older, "older-endpoint");
        older
            .set_modified(SystemTime::now() - Duration::from_secs(49 * 3600))
            .unwrap();
        for index in 0..(CLI_HISTORY_FILES - 1) {
            File::create(root.path().join(format!("fixture-{index}.jsonl"))).unwrap();
        }
        let name = "x".repeat(40);
        let mut large = File::create(root.path().join(format!("{name}.jsonl"))).unwrap();
        write_event(&mut large, "head-endpoint");
        large
            .seek(SeekFrom::Current(CLI_HISTORY_TAIL_BYTES as i64))
            .unwrap();
        large.write_all(b"\n").unwrap();
        write_event(&mut large, "tail-endpoint");

        let endpoints = BTreeSet::from(["older-endpoint", "head-endpoint", "tail-endpoint"]);
        let recovered = recover_cli_history(root.path(), &endpoints, 90);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered["tail-endpoint"].started_at_secs, 30);
        assert_eq!(
            recovered["tail-endpoint"].external_name.as_deref(),
            Some(&name[..32])
        );
    }

    #[test]
    fn legacy_deploy_metadata_without_had_secrets_defaults_fail_closed() {
        let legacy = serde_json::json!({
            "plugin_id": "llama-cpp",
            "session": "c-g4-test",
            "created": false,
            "started_at_secs": 1700000000_u64,
            "endpoints": []
        });
        let meta: DeployRunMetadata = serde_json::from_value(legacy).unwrap();
        assert!(
            meta.had_secrets,
            "legacy persisted deploy metadata without had_secrets must default to true (CWE-532)"
        );
        assert_eq!(
            meta.batch, None,
            "legacy persisted deploy metadata without batch must deserialize as None"
        );
        let serialized_legacy = serde_json::to_value(&meta).unwrap();
        assert!(
            serialized_legacy.get("batch").is_none(),
            "batch: None should be omitted when serializing"
        );

        let explicit_false: DeployRunMetadata = serde_json::from_value(serde_json::json!({
            "plugin_id": "notebook-job",
            "session": "c-g4-test",
            "created": false,
            "started_at_secs": 1700000000_u64,
            "batch": false
        }))
        .unwrap();
        assert_eq!(explicit_false.batch, Some(false));

        let explicit_true: DeployRunMetadata = serde_json::from_value(serde_json::json!({
            "plugin_id": "notebook-job",
            "session": "c-g4-test",
            "created": false,
            "started_at_secs": 1700000000_u64,
            "batch": true
        }))
        .unwrap();
        assert_eq!(explicit_true.batch, Some(true));
    }

    #[test]
    fn persisted_code_runs_serde_roundtrip_is_backward_compatible() {
        // Legacy ledger without `code_runs` deserializes cleanly.
        let legacy: LedgerData =
            serde_json::from_str(r#"{"sessions":[],"hardware_rates":{}}"#).unwrap();
        assert!(legacy.code_runs.is_empty());
        let encoded_empty = serde_json::to_string(&legacy).unwrap();
        assert!(
            !encoded_empty.contains("code_runs"),
            "empty code_runs must be omitted from serialized ledger"
        );

        // Legacy entry without optional `output_file` / `cancel_requested` defaults safely.
        let minimal: PersistedCodeRun = serde_json::from_value(serde_json::json!({
            "exec_id": "exec-1-2",
            "account_id": "adc",
            "session": "c-g4-train",
            "endpoint": "m-s-demo",
            "language": "bash",
            "code_bytes": 18,
            "started_at_secs": 1700000100_u64
        }))
        .unwrap();
        assert_eq!(minimal.output_file, None);
        assert!(!minimal.cancel_requested);

        // Full roundtrip through SessionLedger::save + load preserves code_runs.
        let root = PrivateDir::new(&std::env::temp_dir(), "ledger-code-runs").unwrap();
        let store = SessionLedger::new(root.path());
        let mut ledger = LedgerData::default();
        let full = PersistedCodeRun {
            exec_id: "exec-9-1".into(),
            account_id: "adc".into(),
            session: "c-g4-train".into(),
            endpoint: "m-s-ep1".into(),
            language: "python".into(),
            code_bytes: 42,
            started_at_secs: 1700000200,
            output_file: Some("/root/.colab-mcp/code/exec-9-1/output.log".into()),
            cancel_requested: true,
        };
        ledger.code_runs.push(minimal.clone());
        ledger.code_runs.push(full.clone());
        store.save(&ledger).unwrap();

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.code_runs, vec![minimal, full]);
    }

    #[test]
    fn code_run_lease_blocks_competing_claims_and_prunes_unlocked_terminal_files() {
        let root = PrivateDir::new(&std::env::temp_dir(), "code-run-lease").unwrap();
        let store = SessionLedger::new(root.path());

        let lease_a = store
            .try_claim_code_run("exec-a")
            .unwrap()
            .expect("first claim must succeed");
        assert!(
            store.try_claim_code_run("exec-a").unwrap().is_none(),
            "competing claim must return None while lease is held"
        );

        let lease_b = store
            .try_claim_code_run("exec-b")
            .unwrap()
            .expect("independent run claim must succeed");
        drop(lease_b);

        // Neither exec-a nor exec-b is in ledger: prune must keep locked exec-a and delete unlocked exec-b.
        store.prune_code_run_claims().unwrap();
        let claims_dir = root.path().join("code_exec_claims");
        assert!(claims_dir.join("exec-a.lock").exists());
        assert!(!claims_dir.join("exec-b.lock").exists());

        drop(lease_a);
        store.prune_code_run_claims().unwrap();
        assert!(!claims_dir.join("exec-a.lock").exists());
    }
}
