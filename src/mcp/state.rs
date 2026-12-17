//! Shared coordinator state structs, versioned copy-on-write wrappers, and common error helpers.

use super::coordinator::ColabCoordinator;
use crate::accounts::AccountRegistry;
use crate::cli::{ColabBackend, EnvironmentCheck, ServerSession};
use crate::code_exec::CodeRunInfo;
use crate::error::{Error, ErrorKind, Result};
use crate::guard::Decision;
use crate::plugins::{InstalledPlugin, PluginLoadError, PluginRunInfo};
use crate::sessions::{LedgerData, SessionLease, StopReason, TrackedSession};
use crate::settings::{present_nullable, Accelerator, AuthMode, BackendMode, Settings};
use crate::usage::{BalanceHistory, UsageSnapshot};
use crate::util::{CancelToken, DiskStamp, PrivateDir};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_VERSION: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_version() -> u64 {
    NEXT_VERSION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub(super) struct Versioned<T> {
    pub(super) ver: u64,
    pub(super) data: Arc<T>,
}

impl<T: Default> Default for Versioned<T> {
    fn default() -> Self {
        Self {
            ver: next_version(),
            data: Arc::new(T::default()),
        }
    }
}

impl<T> Versioned<T> {
    pub(super) fn new(val: T) -> Self {
        Self {
            ver: next_version(),
            data: Arc::new(val),
        }
    }

    pub(super) fn set(&mut self, val: T) {
        self.ver = next_version();
        self.data = Arc::new(val);
    }

    pub(super) fn set_arc(&mut self, data: Arc<T>) {
        self.ver = next_version();
        self.data = data;
    }
}

impl<T: Clone> Versioned<T> {
    pub(super) fn make_mut(&mut self) -> &mut T {
        self.ver = next_version();
        Arc::make_mut(&mut self.data)
    }
}

impl<T> Deref for Versioned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.data
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionJobView {
    pub job_id: String,
    pub name: String,
    pub accelerator: Accelerator,
    pub done: bool,
    pub last_status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvisionRequest {
    pub name: Option<String>,
    pub accelerator: Option<Accelerator>,
    pub high_mem: Option<bool>,
    #[serde(default, deserialize_with = "present_nullable")]
    pub min_vram_mib: Option<Option<u32>>,
    pub max_attempts: Option<u32>,
    pub wait_for_capacity_secs: Option<u64>,
    #[serde(default, deserialize_with = "present_nullable")]
    pub max_runtime_secs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present_nullable")]
    pub idle_timeout_secs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present_nullable")]
    pub max_spend_cu: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present_nullable")]
    pub min_balance_cu: Option<Option<f64>>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AccountKey {
    pub(super) mode: BackendMode,
    pub(super) id: String,
}

#[derive(Clone)]
pub(crate) struct AccountContext {
    pub(super) key: AccountKey,
    pub(super) backend: Arc<dyn ColabBackend>,
    pub(super) auth: AuthMode,
    pub(super) state_file: PathBuf,
    pub(super) endpoint_hint: Option<(String, String)>,
    pub(super) pending_stop: Option<PendingTarget>,
    pub(super) explicit_endpoint: bool,
}

impl AccountContext {
    pub(super) fn hinted_endpoint(&self, name: &str) -> Option<&str> {
        self.endpoint_hint
            .as_ref()
            .filter(|(session, _)| session == name)
            .map(|(_, endpoint)| endpoint.as_str())
    }
}

#[derive(Clone)]
pub(super) struct PendingTarget {
    pub(super) name: String,
    pub(super) endpoint: Option<String>,
    pub(super) generation: u64,
}

impl From<&TrackedSession> for PendingTarget {
    fn from(row: &TrackedSession) -> Self {
        Self {
            name: row.name.clone(),
            endpoint: row.endpoint.clone(),
            generation: row.generation,
        }
    }
}

pub(crate) struct StopResult {
    pub(crate) confirmed: bool,
    pub(crate) ledger_warning: Option<String>,
}

pub(super) enum StopRequest<'a> {
    Start(StopReason, Option<&'a str>),
    Retry(&'a PendingTarget, bool),
}

impl StopRequest<'_> {
    pub(super) fn manual_retry(&self) -> bool {
        matches!(self, Self::Retry(_, true))
    }

    pub(super) fn is_manual(&self) -> bool {
        self.manual_retry() || matches!(self, Self::Start(StopReason::User, _))
    }
}

#[derive(Clone)]
pub(super) struct ManagedJob {
    pub(super) account: AccountKey,
    pub(super) view: ProvisionJobView,
    pub(super) cancel: CancelToken,
}

#[derive(Clone)]
pub(super) struct ManagedRun {
    pub(super) context: AccountContext,
    pub(super) info: PluginRunInfo,
    pub(super) cancel: CancelToken,
    pub(super) pinned: Option<Arc<PrivateDir>>,
    pub(super) worker_active: bool,
    pub(super) needs_recovery_check: bool,
    pub(super) had_secrets: bool,
    pub(super) batch: bool,
}

#[derive(Clone)]
pub(super) struct ManagedCodeRun {
    pub(super) context: AccountContext,
    pub(super) info: CodeRunInfo,
    pub(super) cancel: CancelToken,
    pub(super) worker_active: bool,
    pub(super) needs_recovery_check: bool,
    pub(super) output_offset: u64,
}

impl ManagedRun {
    pub(super) fn active(&self) -> bool {
        matches!(
            self.info.state.as_str(),
            "running" | "ready" | "cancelling" | "cancel_failed"
        )
    }
}

#[derive(Clone, Default)]
pub(super) struct AccountSample {
    pub(super) usage: Option<UsageSnapshot>,
    pub(super) history: Versioned<BalanceHistory>,
    pub(super) live: Vec<ServerSession>,
    pub(super) rates: BTreeMap<String, (f64, bool)>,
    pub(super) decisions: BTreeMap<String, Decision>,
    pub(super) env: Option<Versioned<EnvironmentCheck>>,
    pub(super) error: Option<String>,
    pub(super) error_kind: Option<String>,
    pub(super) attempted: Option<Instant>,
    pub(super) sampled_at: Option<u64>,
    pub(super) guard_paused: bool,
}

pub(super) type RefreshKey = (AccountKey, u64);

#[derive(Default)]
pub(super) struct Flight {
    done: Mutex<Option<Result<()>>>,
    signal: Condvar,
}

impl Flight {
    pub(super) fn finish(&self, result: Result<()>) {
        *self.done.lock().unwrap() = Some(result);
        self.signal.notify_all();
    }

    pub(super) fn wait(&self) -> Result<()> {
        self.signal
            .wait_while(self.done.lock().unwrap(), |done| done.is_none())
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    }
}

pub(super) struct CoordinatorState {
    pub(super) settings: Versioned<Settings>,
    pub(super) real_settings: Settings,
    pub(super) settings_stamp: DiskStamp,
    pub(super) settings_error: Option<String>,
    pub(super) real_accounts: Versioned<AccountRegistry>,
    pub(super) real_accounts_error: Option<Error>,
    pub(super) accounts_stamp: DiskStamp,
    pub(super) mock_accounts: Versioned<AccountRegistry>,
    pub(super) epoch: u64,
    pub(super) real_ledger: Versioned<LedgerData>,
    pub(super) ledger_stamp: DiskStamp,
    pub(super) mock_ledger: Versioned<LedgerData>,
    pub(super) real_guard_enabled: bool,
    pub(super) real_ledger_error: Option<String>,
    pub(super) samples: BTreeMap<AccountKey, Versioned<AccountSample>>,
    pub(super) empty_sample: Versioned<AccountSample>,
    pub(super) flights: BTreeMap<RefreshKey, Arc<Flight>>,
    // Mock endpoints exist only inside this process.
    pub(super) mock_endpoint_gates: BTreeMap<String, Arc<Mutex<()>>>,
    pub(super) reservations: BTreeMap<AccountKey, BTreeSet<String>>,
    pub(super) code_run_reservations: BTreeMap<AccountKey, usize>,
    pub(super) jobs: Versioned<Vec<ManagedJob>>,
    pub(super) runs: Versioned<Vec<ManagedRun>>,
    pub(super) code_runs: Versioned<Vec<ManagedCodeRun>>,
    pub(super) hf_token: Option<String>,
    pub(super) hf_token_ver: u64,
    pub(super) plugins: Versioned<Vec<InstalledPlugin>>,
    pub(super) plugin_errors: Versioned<Vec<PluginLoadError>>,
    pub(super) plugins_fingerprint: Option<Vec<(String, i128, u64)>>,
    pub(super) last_panel_touch: Option<Instant>,
}

impl CoordinatorState {
    pub(super) fn settings_for(&self, mode: BackendMode) -> &Settings {
        if mode == BackendMode::Real {
            &self.real_settings
        } else {
            &self.settings
        }
    }

    pub(super) fn active_key(&self) -> AccountKey {
        AccountKey {
            mode: self.settings.backend_mode,
            id: self.accounts(self.settings.backend_mode).active_id.clone(),
        }
    }

    pub(super) fn accounts(&self, mode: BackendMode) -> &AccountRegistry {
        match mode {
            BackendMode::Mock => &self.mock_accounts,
            BackendMode::Real => &self.real_accounts,
        }
    }

    pub(super) fn accounts_versioned(&self, mode: BackendMode) -> &Versioned<AccountRegistry> {
        match mode {
            BackendMode::Mock => &self.mock_accounts,
            BackendMode::Real => &self.real_accounts,
        }
    }

    pub(super) fn ledger(&self, mode: BackendMode) -> &LedgerData {
        match mode {
            BackendMode::Mock => &self.mock_ledger,
            BackendMode::Real => &self.real_ledger,
        }
    }

    pub(super) fn ledger_versioned(&self, mode: BackendMode) -> &Versioned<LedgerData> {
        match mode {
            BackendMode::Mock => &self.mock_ledger,
            BackendMode::Real => &self.real_ledger,
        }
    }

    pub(super) fn config_changed(&mut self) {
        self.epoch += 1;
        for sample in self.samples.values_mut() {
            let s = sample.make_mut();
            s.attempted = None;
            s.env = None;
        }
    }

    pub(super) fn is_account_active(&self, key: &AccountKey) -> bool {
        self.samples.get(key).is_some_and(|s| !s.live.is_empty())
            || !self.ledger(key.mode).active_for_account(&key.id).is_empty()
            || self.reservations.get(key).is_some_and(|r| !r.is_empty())
    }

    pub(super) fn refresh_interval(&self, key: &AccountKey) -> Duration {
        let active = self.is_account_active(key);
        self.settings_for(key.mode)
            .defaults
            .usage_poll_interval(active)
            .max(Duration::from_secs(if active { 15 } else { 30 }))
    }
}

pub(super) struct Reservation {
    pub(super) coordinator: Arc<ColabCoordinator>,
    pub(super) account: AccountKey,
    pub(super) name: String,
    pub(super) _lease: Option<SessionLease>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(names) = self
            .coordinator
            .state
            .lock()
            .unwrap()
            .reservations
            .get_mut(&self.account)
        {
            names.remove(&self.name);
        }
    }
}

pub(super) fn pinned_file(context: &AccountContext, pin: Option<&PrivateDir>) -> PathBuf {
    pin.map_or_else(
        || context.state_file.clone(),
        |dir| dir.path().join("sessions.json"),
    )
}

pub(super) fn require_same_endpoint(expected: &str, actual: &str) -> Result<()> {
    if expected != actual {
        return Err(Error::new(
            ErrorKind::SessionGone,
            "the selected session was replaced; refresh panel",
        ));
    }
    Ok(())
}

pub(super) fn verify_backend_mode(
    expected: Option<BackendMode>,
    actual: BackendMode,
) -> Result<()> {
    if expected.is_some_and(|mode| mode != actual) {
        return Err(Error::invalid(
            "expected_backend_mode",
            "backend mode changed; refresh panel",
        ));
    }
    Ok(())
}

pub(super) fn account_mismatch() -> Error {
    Error::invalid("account_id", "account mismatch; refresh panel")
}

pub(super) fn oauth_in_use() -> Error {
    Error::invalid(
        "account_id",
        "stop active OAuth2 runtimes before leaving this account",
    )
}

pub(super) fn verify_target_account(
    mode: Option<BackendMode>,
    account: Option<&str>,
    actual: &AccountKey,
) -> Result<()> {
    verify_backend_mode(mode, actual.mode)?;
    if account.is_some_and(|account| account != actual.id) {
        return Err(account_mismatch());
    }
    Ok(())
}

pub(super) fn session_not_found() -> Error {
    Error::new(
        ErrorKind::SessionGone,
        "session not found on the selected account",
    )
}

pub(super) fn allocation_stopped() -> Error {
    Error::new(
        ErrorKind::SessionGone,
        "runtime stopped or pending stop during allocation",
    )
}

pub(super) fn session_quota() -> Error {
    Error::new(
        ErrorKind::SessionLimitReached,
        "concurrent session quota is reserved or in use",
    )
}

pub(super) fn wait_for(cancel: &CancelToken, duration: Duration) -> Result<()> {
    let until = Instant::now() + duration;
    loop {
        cancel.check()?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(100)));
    }
}
