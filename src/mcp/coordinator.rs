//! Coordinates account-scoped operations and publishes immutable panel snapshots.

use super::session_ops::find_pending_stop;
pub use super::snapshot::PanelSnapshot;
use super::snapshot_builder::SnapshotBuilder;
pub(super) use super::state::{
    account_mismatch, allocation_stopped, next_version, oauth_in_use, pinned_file,
    require_same_endpoint, session_not_found, session_quota, verify_backend_mode,
    verify_target_account, wait_for, AccountKey, AccountSample, CoordinatorState, Flight,
    ManagedCodeRun, ManagedJob, ManagedRun, PendingTarget, Reservation, StopRequest, Versioned,
};
pub(crate) use super::state::{AccountContext, StopResult};
pub use super::state::{ProvisionJobView, ProvisionRequest};
use crate::accounts::{AccountRegistry, AccountStore, ADC_ACCOUNT_ID};
use crate::cli::{valid_endpoint, ColabBackend, RealCliBackend};
use crate::drive::DriveConsents;
use crate::error::{Error, Result};
use crate::host::Host;
use crate::mock::MockBackend;
use crate::plugins::PluginStore;
use crate::sessions::{LedgerData, SessionLedger, TrackedSession};
use crate::settings::{BackendMode, Settings, SettingsStore};
use crate::tunnel::TunnelManager;
use crate::usage::{BalanceHistory, BalanceHistoryStore};
use crate::util::{ensure_private_dir, now_secs, redact_json, CancelToken, DiskStamp};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

pub struct ColabCoordinator {
    pub(super) data_dir: PathBuf,
    pub(super) history_dir: Option<PathBuf>,
    pub(super) settings_store: SettingsStore,
    pub(super) account_store: AccountStore,
    pub(super) ledger_store: SessionLedger,
    pub(super) history_store: BalanceHistoryStore,
    pub(super) plugin_store: PluginStore,
    pub(super) host: Host,
    pub(super) real_backend: Arc<RealCliBackend>,
    pub(super) mock_backend: Arc<MockBackend>,
    pub(super) tunnels: TunnelManager,
    pub(super) drive_consents: Arc<DriveConsents>,
    pub(super) force_mock: Option<bool>,
    pub(super) next_seq: AtomicU64,
    pub(super) state: Mutex<CoordinatorState>,
    pub(super) config_write: Mutex<()>,
    pub(super) ledger_write: Mutex<()>,
    pub(super) deploy_registration: Mutex<()>,
    pub(super) snapshot_write: Mutex<SnapshotBuilder>,
    pub(super) snapshot: RwLock<Arc<PanelSnapshot>>,
    pub(super) refresh_signal: mpsc::SyncSender<()>,
    pub(super) force_refresh: AtomicBool,
    pub(super) published_tunnels: AtomicU64,
    pub(super) shutdown: CancelToken,
}

fn harden_existing_data_dirs(data_dir: &Path) {
    if !data_dir
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_dir())
    {
        return;
    }
    let _ = ensure_private_dir(data_dir);
    for sub in ["accounts", "plugins", "reservations", "endpoints"] {
        let dir = data_dir.join(sub);
        if dir.symlink_metadata().is_ok_and(|m| m.file_type().is_dir()) {
            let _ = ensure_private_dir(&dir);
        }
    }
    let accounts_dir = data_dir.join("accounts");
    if let Ok(entries) = std::fs::read_dir(&accounts_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.symlink_metadata().is_ok_and(|m| m.file_type().is_dir()) {
                let _ = ensure_private_dir(&p);
            }
        }
    }
}

impl ColabCoordinator {
    pub fn new(data_dir: PathBuf, force_mock: Option<bool>) -> Arc<Self> {
        Self::with_host(data_dir, force_mock, Host::new())
    }

    pub fn new_passive(data_dir: PathBuf, force_mock: Option<bool>) -> Arc<Self> {
        Self::with_host_options(data_dir, force_mock, Host::new(), None, false)
    }

    pub fn with_host(data_dir: PathBuf, force_mock: Option<bool>, host: Host) -> Arc<Self> {
        Self::with_history_dir(data_dir, force_mock, host, None)
    }

    pub fn with_history_dir(
        data_dir: PathBuf,
        force_mock: Option<bool>,
        host: Host,
        history_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::with_host_options(data_dir, force_mock, host, history_dir, true)
    }

    pub fn with_host_options(
        data_dir: PathBuf,
        force_mock: Option<bool>,
        host: Host,
        history_dir: Option<PathBuf>,
        start_background: bool,
    ) -> Arc<Self> {
        crate::util::sweep_stale_temp_dirs();
        harden_existing_data_dirs(&data_dir);
        let settings_store = SettingsStore::new(&data_dir);
        let account_store = AccountStore::new(&data_dir);
        let ledger_store = SessionLedger::new(&data_dir);
        let history_store = BalanceHistoryStore::new(&data_dir);
        let plugin_store = PluginStore::new(&data_dir);
        let (real_settings, settings_stamp, settings_error) = if force_mock == Some(true) {
            match settings_store.load_current_stamped() {
                Ok((s, stamp)) => (s, stamp, None),
                Err(_) => (Settings::default(), settings_store.disk_stamp(), None),
            }
        } else {
            match settings_store.load_current_stamped() {
                Ok((settings, stamp)) => (settings, stamp, None),
                Err(error) => (
                    Settings::default(),
                    settings_store.disk_stamp(),
                    Some(error.message),
                ),
            }
        };
        let mut settings = real_settings.clone();
        if let Some(mock) = force_mock {
            settings.backend_mode = if mock {
                BackendMode::Mock
            } else {
                BackendMode::Real
            };
        }
        let (accounts, accounts_stamp, real_accounts_error) = match account_store.load_stamped() {
            Ok((accounts, stamp)) => (accounts, stamp, None),
            Err(error) => (
                AccountRegistry::default(),
                account_store.stamp(),
                Some(error),
            ),
        };
        let (real_ledger, ledger_stamp, real_ledger_error) = if force_mock != Some(true) {
            match ledger_store.load_stamped() {
                Ok((ledger, stamp)) => (ledger, stamp, None),
                Err(e) => (LedgerData::default(), ledger_store.stamp(), Some(e.message)),
            }
        } else {
            (LedgerData::default(), DiskStamp::Missing, None)
        };
        let real_guard_enabled = settings.backend_mode == BackendMode::Real
            || real_ledger_error.is_some()
            || real_ledger.sessions.iter().any(TrackedSession::is_active)
            || !real_ledger.deployments.is_empty()
            || !real_ledger.code_runs.is_empty();
        let mock_accounts = if accounts.active().is_some() {
            accounts.clone()
        } else {
            AccountRegistry::default_with_adc()
        };
        let mut samples = BTreeMap::new();
        if force_mock != Some(true) {
            for (account_id, history) in history_store.load() {
                samples.insert(
                    AccountKey {
                        mode: BackendMode::Real,
                        id: account_id,
                    },
                    Versioned::new(AccountSample {
                        history: Versioned::new(history),
                        ..AccountSample::default()
                    }),
                );
            }
        }
        samples.insert(
            AccountKey {
                mode: BackendMode::Mock,
                id: ADC_ACCOUNT_ID.to_owned(),
            },
            Versioned::new(AccountSample {
                history: Versioned::new(BalanceHistory::seed_demo(now_secs(), 486.40)),
                ..AccountSample::default()
            }),
        );
        let fp_before = plugin_store.fingerprint();
        let catalog = plugin_store.scan();
        let fp_after = plugin_store.fingerprint();
        let plugins_fingerprint = (fp_after == fp_before).then_some(fp_after);
        let plugins = Versioned::new(catalog.plugins);
        let plugin_errors = Versioned::new(catalog.errors);
        let (refresh_signal, refresh_requests) = mpsc::sync_channel(1);
        let coord = Arc::new(Self {
            real_backend: Arc::new(RealCliBackend::new(host.clone(), &data_dir)),
            mock_backend: Arc::new(MockBackend::demo()),
            tunnels: TunnelManager::with_host(host.clone()),
            drive_consents: Arc::new(DriveConsents::default()),
            data_dir,
            history_dir,
            settings_store,
            account_store,
            ledger_store,
            history_store,
            plugin_store,
            host,
            force_mock,
            next_seq: AtomicU64::new(1),
            state: Mutex::new(CoordinatorState {
                settings: Versioned::new(settings),
                real_settings,
                settings_stamp,
                settings_error,
                mock_accounts: Versioned::new(mock_accounts),
                real_accounts: Versioned::new(accounts),
                real_accounts_error,
                accounts_stamp,
                epoch: 0,
                real_ledger: Versioned::new(real_ledger),
                ledger_stamp,
                mock_ledger: Versioned::default(),
                real_guard_enabled,
                real_ledger_error,
                samples,
                empty_sample: Versioned::default(),
                flights: BTreeMap::new(),
                mock_endpoint_gates: BTreeMap::new(),
                reservations: BTreeMap::new(),
                code_run_reservations: BTreeMap::new(),
                jobs: Versioned::default(),
                runs: Versioned::default(),
                code_runs: Versioned::default(),
                hf_token: None,
                hf_token_ver: next_version(),
                plugins,
                plugin_errors,
                plugins_fingerprint,
                last_panel_touch: None,
            }),
            config_write: Mutex::new(()),
            ledger_write: Mutex::new(()),
            deploy_registration: Mutex::new(()),
            snapshot_write: Mutex::new(SnapshotBuilder::new()),
            refresh_signal,
            force_refresh: AtomicBool::new(false),
            published_tunnels: AtomicU64::new(0),
            snapshot: RwLock::new(Arc::new(PanelSnapshot::empty())),
            shutdown: CancelToken::new(),
        });
        coord.restore_deploys();
        coord.restore_code_runs();
        coord.publish();
        if start_background {
            coord.schedule_active(false);
            coord.guard_tick();
            let weak = Arc::downgrade(&coord);
            thread::spawn(move || {
                while refresh_requests.recv().is_ok() {
                    let Some(coord) = weak.upgrade() else { break };
                    let force = coord.force_refresh.swap(false, Ordering::AcqRel);
                    coord.schedule_active(force);
                }
            });
        }
        coord
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.tunnels.close_all();
        self.real_backend.invalidate_credentials(None);
        let state = self.state.lock().unwrap();
        for job in state.jobs.iter() {
            job.cancel.cancel();
        }
        for run in state.runs.iter() {
            run.cancel.cancel();
        }
        for run in state.code_runs.iter() {
            run.cancel.cancel();
        }
    }

    pub(super) fn context(
        &self,
        state: &CoordinatorState,
        key: AccountKey,
    ) -> Option<AccountContext> {
        if key.mode == BackendMode::Real && state.real_accounts_error.is_some() {
            return None;
        }
        let profile = state.accounts(key.mode).get(&key.id)?;
        let auth = if profile.id == ADC_ACCOUNT_ID {
            state.settings_for(key.mode).auth_mode
        } else {
            profile.auth_mode
        };
        let backend: Arc<dyn ColabBackend> = match key.mode {
            BackendMode::Mock => self.mock_backend.clone(),
            BackendMode::Real => self.real_backend.clone(),
        };
        Some(AccountContext {
            state_file: self.account_store.cli_state_file(&key.id),
            endpoint_hint: None,
            pending_stop: None,
            explicit_endpoint: false,
            key,
            backend,
            auth,
        })
    }

    pub(super) fn active_context(&self) -> Result<AccountContext> {
        self.pin_context(None)
    }

    pub(super) fn pin_context(&self, session: Option<&str>) -> Result<AccountContext> {
        self.pin_action_context(session, None, None, None, false)
    }

    pub(crate) fn pin_action_context(
        &self,
        session: Option<&str>,
        endpoint: Option<&str>,
        account_id: Option<&str>,
        expected_mode: Option<BackendMode>,
        stopping: bool,
    ) -> Result<AccountContext> {
        self.pin_action_context_with_cross(
            session,
            endpoint,
            account_id,
            expected_mode,
            stopping,
            false,
        )
    }

    pub(crate) fn pin_action_context_with_cross(
        &self,
        session: Option<&str>,
        endpoint: Option<&str>,
        account_id: Option<&str>,
        expected_mode: Option<BackendMode>,
        stopping: bool,
        allow_cross_account: bool,
    ) -> Result<AccountContext> {
        let state = self.state.lock().unwrap();
        let active_key = state.active_key();
        verify_backend_mode(expected_mode, active_key.mode)?;
        if active_key.mode == BackendMode::Real {
            if let Some(error) = &state.real_accounts_error {
                return Err(error.clone());
            }
        }
        let key = match account_id {
            Some(account) if account != active_key.id => {
                if allow_cross_account
                    && stopping
                    && state.accounts(active_key.mode).get(account).is_some()
                {
                    AccountKey {
                        mode: active_key.mode,
                        id: account.to_owned(),
                    }
                } else {
                    return Err(account_mismatch());
                }
            }
            _ => active_key,
        };
        if endpoint.is_some_and(|endpoint| !valid_endpoint(endpoint)) {
            return Err(Error::invalid("endpoint", "invalid endpoint"));
        }
        let endpoint_hint = session.and_then(|name| {
            endpoint
                .map(str::to_owned)
                .or_else(|| {
                    state
                        .samples
                        .get(&key)
                        .into_iter()
                        .flat_map(|sample| &sample.live)
                        .find(|s| s.name.as_deref() == Some(name))
                        .map(|s| s.endpoint.clone())
                })
                .or_else(|| {
                    state
                        .ledger(key.mode)
                        .active_for_account(&key.id)
                        .into_iter()
                        .find(|s| s.name == name && s.endpoint.is_some())
                        .and_then(|row| row.endpoint.clone())
                })
                .map(|endpoint| (name.to_owned(), endpoint))
        });
        let pending_stop = if stopping {
            find_pending_stop(state.ledger(key.mode), &key.id, session, endpoint)?
        } else {
            None
        };
        let mut context = self.context(&state, key).ok_or_else(account_mismatch)?;
        context.endpoint_hint = endpoint_hint;
        context.pending_stop = pending_stop;
        context.explicit_endpoint = endpoint.is_some();
        Ok(context)
    }

    pub(crate) fn verify_action_context(
        &self,
        ctx: &AccountContext,
        expected: Option<BackendMode>,
        account: Option<&str>,
    ) -> Result<()> {
        let state = self.state.lock().unwrap();
        verify_backend_mode(expected, state.settings.backend_mode)?;
        verify_backend_mode(expected, ctx.key.mode)?;
        if account.is_some_and(|id| id != ctx.key.id) {
            return Err(account_mismatch());
        }
        if ctx.key.mode == BackendMode::Real {
            if let Some(error) = &state.real_accounts_error {
                return Err(error.clone());
            }
        }
        Ok(())
    }

    pub(super) fn update_ledger<T>(
        &self,
        mode: BackendMode,
        change: impl FnOnce(&mut LedgerData) -> Result<T>,
    ) -> Result<T> {
        if mode == BackendMode::Mock {
            return change(self.state.lock().unwrap().mock_ledger.make_mut());
        }
        let _writer = self.ledger_write.lock().unwrap();
        let (result, data, stamp) = self.ledger_store.update(change)?;
        let mut state = self.state.lock().unwrap();
        state.real_ledger.set(data);
        state.ledger_stamp = stamp;
        state.real_ledger_error = None;
        Ok(result)
    }

    pub(super) fn reload_real_ledger(&self) -> bool {
        let disk_ledger = self.ledger_store.stamp();
        let disk_accounts = self.account_store.stamp();
        {
            let state = self.state.lock().unwrap();
            if disk_ledger != DiskStamp::Irregular
                && disk_accounts != DiskStamp::Irregular
                && state.ledger_stamp == disk_ledger
                && state.accounts_stamp == disk_accounts
                && state.real_ledger_error.is_none()
                && state.real_accounts_error.is_none()
            {
                return false;
            }
        }
        let _writer = self.ledger_write.lock().unwrap();
        let (need_ledger, need_accounts) = {
            let state = self.state.lock().unwrap();
            let cur_ledger = self.ledger_store.stamp();
            let cur_accounts = self.account_store.stamp();
            (
                cur_ledger == DiskStamp::Irregular
                    || state.ledger_stamp != cur_ledger
                    || state.real_ledger_error.is_some(),
                cur_accounts == DiskStamp::Irregular
                    || state.accounts_stamp != cur_accounts
                    || state.real_accounts_error.is_some(),
            )
        };
        if !need_ledger && !need_accounts {
            return false;
        }
        let loaded = need_ledger.then(|| self.ledger_store.load_stamped());
        let accounts = need_accounts.then(|| self.account_store.load_stamped());
        let mut state = self.state.lock().unwrap();
        let previous_error = state.real_ledger_error.clone();
        let previous_accounts_error = state.real_accounts_error.clone();
        let mut accounts_changed = false;
        let mut ledger_changed = false;
        if let Some(accounts_res) = accounts {
            match accounts_res {
                Ok((registry, stamp)) => {
                    state.accounts_stamp = stamp;
                    if *state.real_accounts != registry
                        && (self.account_store.exists()
                            || state.real_accounts.get(ADC_ACCOUNT_ID).is_none()
                            || state.real_accounts.accounts.len() != 1)
                    {
                        state.real_accounts.set(registry);
                        accounts_changed = true;
                    }
                    state.real_accounts_error = None;
                }
                Err(error) => {
                    state.accounts_stamp = self.account_store.stamp();
                    state.real_accounts_error = Some(error);
                }
            }
            if accounts_changed || previous_accounts_error != state.real_accounts_error {
                state.config_changed();
            }
        }
        if let Some(loaded_res) = loaded {
            match loaded_res {
                Ok((ledger, stamp)) => {
                    state.ledger_stamp = stamp;
                    if *state.real_ledger != ledger {
                        state.real_ledger.set(ledger);
                        ledger_changed = true;
                    }
                    state.real_ledger_error = None;
                }
                Err(error) => {
                    state.ledger_stamp = self.ledger_store.stamp();
                    state.real_ledger_error = Some(error.message);
                }
            }
        }
        accounts_changed
            || ledger_changed
            || previous_accounts_error != state.real_accounts_error
            || previous_error != state.real_ledger_error
    }

    pub(super) fn with_endpoint<T>(
        &self,
        key: &AccountKey,
        endpoint: &str,
        op: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if key.mode == BackendMode::Real {
            let _lock = self.ledger_store.lock_endpoint(endpoint)?;
            op()
        } else {
            let lock = self
                .state
                .lock()
                .unwrap()
                .mock_endpoint_gates
                .entry(endpoint.to_owned())
                .or_default()
                .clone();
            let _guard = lock.lock().unwrap();
            op()
        }
    }

    pub fn reload_settings_if_changed(&self) -> bool {
        if self.force_mock == Some(true) {
            return false;
        }
        let disk_stamp = self.settings_store.disk_stamp();
        {
            let state = self.state.lock().unwrap();
            if state.settings_stamp == disk_stamp
                && (disk_stamp != DiskStamp::Irregular || state.settings_error.is_some())
            {
                return false;
            }
        }
        let _write = self.config_write.lock().unwrap();
        let mut tracked = self.state.lock().unwrap().settings_stamp;
        let outcome = self.settings_store.reload_if_changed_stamped(&mut tracked);
        let mut state = self.state.lock().unwrap();
        state.settings_stamp = tracked;
        match outcome {
            Ok(Some(mut loaded)) => {
                if let Some(mock) = self.force_mock {
                    loaded.backend_mode = if mock {
                        BackendMode::Mock
                    } else {
                        BackendMode::Real
                    };
                }
                let prev_active = (*state.settings).clone();
                if loaded.auth_mode != state.real_settings.auth_mode {
                    self.real_backend
                        .invalidate_credentials(Some(ADC_ACCOUNT_ID));
                }
                state.real_settings = loaded.clone();
                if state.settings.backend_mode == BackendMode::Real
                    || loaded.backend_mode == BackendMode::Mock
                {
                    state.settings.set(loaded);
                } else {
                    let s = state.settings.make_mut();
                    s.locale = loaded.locale;
                    s.defaults = loaded.defaults;
                }
                let changed = *state.settings != prev_active || state.settings_error.is_some();
                state.settings_error = None;
                if changed {
                    state.config_changed();
                }
                changed
            }
            Ok(None) => false,
            Err(error) => {
                let msg = Some(error.message);
                let changed = state.settings_error != msg;
                state.settings_error = msg;
                changed
            }
        }
    }

    pub(crate) fn redact_result(&self, result: &mut Value, public: bool) {
        let mut secrets = Vec::new();
        {
            let state = self.state.lock().unwrap();
            secrets.extend(state.hf_token.clone());
            if public {
                secrets.extend(
                    state
                        .real_accounts
                        .accounts
                        .iter()
                        .chain(&state.mock_accounts.accounts)
                        .filter_map(|account| account.email.clone()),
                );
            }
        }
        redact_json(result, &secrets);
    }

    pub fn panel_snapshot(self: &Arc<Self>) -> Arc<PanelSnapshot> {
        self.panel_snapshot_with_force(false)
    }

    pub fn panel_snapshot_fresh(self: &Arc<Self>) -> Arc<PanelSnapshot> {
        self.panel_snapshot_with_force(true)
    }

    fn panel_snapshot_with_force(self: &Arc<Self>, force: bool) -> Arc<PanelSnapshot> {
        let mut changed = self.reload_settings_if_changed();
        if self.reload_plugins_if_changed() {
            changed = true;
        }
        let real_guard_enabled = {
            let mut state = self.state.lock().unwrap();
            state.last_panel_touch = Some(Instant::now());
            state.real_guard_enabled
        };
        if real_guard_enabled && self.reload_real_ledger() {
            changed = true;
        }
        if changed {
            self.publish();
        }
        self.request_refresh(force);
        self.cached_snapshot()
    }

    pub fn keep_fresh_tick(self: &Arc<Self>, max_age: Duration) {
        const PANEL_ACTIVE_WINDOW: Duration = Duration::from_secs(120);
        let state = self.state.lock().unwrap();
        let key = state.active_key();
        let panel_active = state
            .last_panel_touch
            .is_some_and(|at| at.elapsed() < PANEL_ACTIVE_WINDOW);
        let effective_max_age = if panel_active || state.is_account_active(&key) {
            max_age
        } else {
            state.refresh_interval(&key)
        };
        let stale = state
            .samples
            .get(&key)
            .and_then(|sample| sample.attempted)
            .is_none_or(|at| at.elapsed() >= effective_max_age);
        if stale {
            self.schedule_locked(state, key, true);
        }
    }

    pub(crate) fn request_refresh(&self, force: bool) {
        if force {
            self.force_refresh.store(true, Ordering::Release);
        }
        let _ = self.refresh_signal.try_send(());
    }

    pub fn cached_snapshot(&self) -> Arc<PanelSnapshot> {
        self.snapshot.read().unwrap().clone()
    }

    pub fn snapshot_json(&self, since_rev: Option<u64>) -> Value {
        let entered = Instant::now();
        self.cached_snapshot().json(since_rev, entered)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

#[cfg(test)]
mod tests {
    use super::super::provision_ops::tracked_session;
    use super::*;
    use crate::accounts::AccountProfile;
    use crate::cli::{HardwareProbe, StopOutcome};
    use crate::error::ErrorKind;
    use crate::guard::{evaluate as eval_guard, Decision};
    use crate::mcp::tools::call_tool_json;
    use crate::mock::DEMO_MANAGED_ENDPOINT;
    use crate::plugins::PluginRunInfo;
    use crate::provision::ProvisionSpec;
    use crate::sessions::{AllocationIntent, PendingStop, StopReason};
    use crate::settings::{Accelerator, AuthMode, Defaults, GuardPolicy, SettingsPatch};
    use crate::util::PrivateDir;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::time::Duration;

    #[test]
    fn failed_stop_stays_pending_until_an_inactive_account_confirms_release() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "guard-test").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        let name = "c-g4-train";
        for fault in [StopOutcome::Terminated, StopOutcome::NotFound] {
            *coord.mock_backend.stop_fault.lock().unwrap() = Some(fault);
            let result = coord.stop_session(name);
            if fault == StopOutcome::Terminated {
                assert!(!result.unwrap());
            } else {
                assert_eq!(result.unwrap_err().kind, ErrorKind::ConnectionLost);
            }
            let row = coord.snapshot_json(None);
            assert_eq!(row["pending_stops"][0]["session"], name);
            assert!(
                row["pending_stops"][0]["status"]["retry_at_epoch"]
                    .as_u64()
                    .unwrap()
                    > now_secs()
            );
        }

        coord
            .add_account(AccountProfile {
                id: "other".into(),
                label: "Other demo account".into(),
                email: None,
                auth_mode: AuthMode::Adc,
                added_at: now_secs(),
            })
            .unwrap();
        coord.switch_account("other").unwrap();
        *coord.mock_backend.stop_fault.lock().unwrap() = None;
        coord
            .mock_backend
            .fail_sessions
            .store(true, Ordering::Relaxed);
        let context = {
            let mut state = coord.state.lock().unwrap();
            let row = state
                .mock_ledger
                .make_mut()
                .find_active_mut(ADC_ACCOUNT_ID, name)
                .unwrap();
            row.pending_stop.as_mut().unwrap().retry_at_epoch = 0;
            coord
                .context(
                    &state,
                    AccountKey {
                        mode: BackendMode::Mock,
                        id: ADC_ACCOUNT_ID.into(),
                    },
                )
                .unwrap()
        };
        let await_guard = || {
            coord.guard_tick();
            let flight = {
                let state = coord.state.lock().unwrap();
                state
                    .flights
                    .get(&(context.key.clone(), state.epoch))
                    .cloned()
            };
            if let Some(flight) = flight {
                let _ = flight.wait();
            }
        };
        await_guard();
        {
            let mut state = coord.state.lock().unwrap();
            let row = state
                .mock_ledger
                .make_mut()
                .find_active_mut(ADC_ACCOUNT_ID, name)
                .unwrap();
            assert!(row.pending_stop.as_ref().unwrap().attempts >= 3);
            row.pending_stop.as_mut().unwrap().retry_at_epoch = 0;
        }
        coord
            .mock_backend
            .fail_sessions
            .store(false, Ordering::Relaxed);
        await_guard();
        let state = coord.state.lock().unwrap();
        let row = state
            .mock_ledger
            .sessions
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        assert_eq!(row.stopped.as_ref().unwrap().reason, StopReason::User);
        assert!(row.pending_stop.is_none());
        drop(state);
        coord.shutdown();
    }

    #[test]
    fn watchdog_updates_the_host_deadline_and_only_rearms_with_confirmation() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "watchdog-policy").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        let row = || {
            coord
                .state
                .lock()
                .unwrap()
                .mock_ledger
                .active_for_account(ADC_ACCOUNT_ID)
                .into_iter()
                .find(|row| row.name == "c-g4-train")
                .unwrap()
                .clone()
        };
        let old = row();
        let extended = coord
            .watchdog_action("c-g4-train", "extend", Some(0.25))
            .unwrap();
        let current = row();
        assert_eq!(
            current.spend.started_at_secs + current.policy.max_runtime_secs.unwrap(),
            extended.deadline_secs.unwrap()
        );
        assert!(current.policy.max_runtime_secs > old.policy.max_runtime_secs);
        assert!(!matches!(
            eval_guard(
                &current.policy,
                old.spend.started_at_secs + old.policy.max_runtime_secs.unwrap(),
                None,
                &current.spend
            ),
            Decision::Stop(_)
        ));

        coord
            .mock_backend
            .fail_watchdog_start
            .store(true, Ordering::Relaxed);
        assert!(coord
            .watchdog_action("c-g4-train", "arm", Some(0.25))
            .is_err());
        assert!(row().watchdog.unwrap().armed);
        assert_eq!(
            row().policy.max_runtime_secs,
            current.policy.max_runtime_secs
        );

        let cancelled = coord.watchdog_action("c-g4-train", "cancel", None).unwrap();
        assert!(cancelled.cancelled && !cancelled.armed);
        assert!(cancelled.deadline_secs.is_some());
        let impact = coord.preview_account_switch();
        assert_eq!(impact["watched_sessions"], json!([]));
        assert_eq!(impact["unwatched_sessions"][0]["name"], "c-g4-train");
        let cleared = row();
        assert_eq!(cleared.policy.max_runtime_secs, None);
        assert_eq!(cleared.policy.idle_timeout_secs, None);
        assert_eq!(cleared.policy.max_spend_cu, current.policy.max_spend_cu);
        assert!(coord
            .watchdog_action("c-g4-train", "extend", Some(0.25))
            .is_err());
        assert!(!row().watchdog.unwrap().armed);

        coord
            .mock_backend
            .fail_watchdog_start
            .store(false, Ordering::Relaxed);
        let rearmed = coord
            .watchdog_action("c-g4-train", "extend", Some(0.25))
            .unwrap();
        assert!(rearmed.armed && !rearmed.cancelled);
        assert_eq!(row().policy.idle_timeout_secs, None);
        coord.shutdown();
    }

    #[test]
    fn failed_deploy_stays_pending_when_the_new_runtime_is_still_listed() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "deploy-release-pending").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        assert!(coord.reap_orphan("m-s-demo-web9").unwrap());
        // The forward fails, then the stop reports success while leaving the runtime live.
        coord.open_tunnel("c-g4-train", 8209, 8209, None).unwrap();
        *coord.mock_backend.stop_fault.lock().unwrap() = Some(StopOutcome::Terminated);
        let run = coord
            .deploy_plugin_in(
                coord.active_context().unwrap(),
                "llama-cpp",
                None,
                None,
                BTreeMap::from([
                    ("repo".into(), json!("fixture/repo")),
                    ("port".into(), json!(8209)),
                ]),
                true,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let snapshot = coord.snapshot_json(None);
            if snapshot["plugin_runs"][0]["state"] == "cancel_failed" {
                let pending = &snapshot["pending_stops"][0];
                assert_eq!(pending["session"], run.session);
                assert_eq!(pending["status"]["reason"]["kind"], "provision");
                assert_eq!(pending["status"]["attempts"], 1);
                assert!(snapshot["sessions"].as_array().unwrap().iter().any(|row| {
                    row["endpoint"] == pending["endpoint"] && row["display_name"] == run.session
                }));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deployment cleanup did not finish"
            );
            thread::sleep(Duration::from_millis(20));
        }
        coord.shutdown();
    }

    #[test]
    fn duplicate_resolved_deploy_ports_are_rejected_before_reservation() {
        let root = PrivateDir::new(&std::env::temp_dir(), "duplicate-deploy-ports").unwrap();
        let coord = ColabCoordinator::with_host(root.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        let mut plugin = coord
            .list_plugins()
            .iter()
            .find(|plugin| plugin.bundled)
            .unwrap()
            .clone();
        plugin.bundled = false;
        plugin.manifest.id = "fixture-plugin".into();
        let mut duplicate = plugin.manifest.endpoints[0].clone();
        duplicate.id = "duplicate".into();
        duplicate.port = Some(8209);
        duplicate.port_input = None;
        plugin.manifest.endpoints.push(duplicate);
        coord
            .state
            .lock()
            .unwrap()
            .plugins
            .set_arc(Arc::new(vec![plugin]));
        let error = coord
            .deploy_plugin(
                "fixture-plugin",
                None,
                None,
                BTreeMap::from([
                    ("repo".into(), json!("fixture/repo")),
                    ("port".into(), json!(8209)),
                ]),
            )
            .unwrap_err();
        assert!(error.message.contains("duplicate VM ports"));
        assert!(coord.snapshot_json(None)["plugin_runs"]
            .as_array()
            .unwrap()
            .is_empty());
        coord.shutdown();
    }

    #[test]
    fn orphan_reap_keeps_pending_row_and_unknown_stop_is_rejected() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "orphan-confirm").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        *coord.mock_backend.stop_fault.lock().unwrap() = Some(StopOutcome::Terminated);
        let orphan = "m-s-demo-web9";
        let reply = call_tool_json(
            "colab_session_action",
            &json!({"action":"reap_orphan","endpoint":orphan}),
            &coord,
            Instant::now(),
            None,
        );
        assert_eq!(reply["structuredContent"]["released"], false);
        assert!(reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Stop pending confirmation"));
        let snapshot = &reply["structuredContent"]["snapshot"];
        assert!(snapshot["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["endpoint"] == orphan && row["is_orphan"] == true));
        assert_eq!(snapshot["pending_stops"][0]["endpoint"], orphan);
        assert_eq!(snapshot["pending_stops"][0]["is_orphan"], true);

        let unknown = call_tool_json(
            "colab_session_action",
            &json!({"action":"stop","session":"unknown"}),
            &coord,
            Instant::now(),
            None,
        );
        assert_eq!(unknown["isError"], true);
        assert!(unknown["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("not found"));
        assert!(!coord.snapshot_json(None)["pending_stops"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["session"] == "unknown"));
        *coord.mock_backend.stop_fault.lock().unwrap() = None;
        let retry = call_tool_json(
            "colab_session_action",
            &json!({"action":"stop","session":"[?]","endpoint":orphan}),
            &coord,
            Instant::now(),
            None,
        );
        assert_eq!(retry["structuredContent"]["stopped"], true);
        let observation = snapshot["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["endpoint"] == orphan)
            .unwrap();
        let ended = &coord.snapshot_json(None)["ended_sessions"][0];
        assert_eq!(ended["hardware"], "T4");
        assert_eq!(ended["started_at_epoch"], observation["started_at_epoch"]);
        assert!(ended["spend_cu"].is_number());
        assert!(coord.snapshot_json(None)["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["endpoint"] != orphan));
        coord.shutdown();
    }

    #[test]
    fn pending_stop_retries_never_follow_a_reused_name() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "retry-target").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        let ctx = coord.active_context().unwrap();
        let name = "c-g4-train";
        *coord.mock_backend.stop_fault.lock().unwrap() = Some(StopOutcome::Terminated);
        assert!(!coord.stop_session(name).unwrap());
        *coord.mock_backend.stop_fault.lock().unwrap() = None;
        let backend = ctx.backend.as_ref();
        assert!(backend
            .reap_endpoint(
                &ctx.key.id,
                ctx.auth,
                tmp.path(),
                DEMO_MANAGED_ENDPOINT,
                &CancelToken::new()
            )
            .unwrap());
        let replacement = backend
            .create_session(
                &ctx.key.id,
                ctx.auth,
                &ctx.state_file,
                name,
                Accelerator::L4,
                false,
                &CancelToken::new(),
            )
            .unwrap();

        assert!(coord.stop_session(name).unwrap());
        coord.refresh(true).unwrap();
        assert!(coord.preview_account_switch()["orphan_sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["endpoint"] == replacement && row["external_name"] == name));

        coord
            .update_ledger(ctx.key.mode, |ledger| {
                let spec = ProvisionSpec::from_defaults(name, &Defaults::default());
                let mut pending = tracked_session(
                    &ctx,
                    &spec,
                    GuardPolicy::unlimited(),
                    None,
                    HardwareProbe::default(),
                    now_secs(),
                );
                pending.pending_stop = Some(PendingStop::new(StopReason::Provision));
                ledger.record_session(pending);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            coord.stop_session(name).unwrap_err().kind,
            ErrorKind::OrphanSuspected
        );
        assert!(backend
            .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &CancelToken::new())
            .unwrap()
            .iter()
            .any(|row| row.endpoint == replacement));
        // A stale manual retry for a different generation/endpoint with the same session name
        // must fail closed with SessionGone rather than matching another pending row by name.
        let stale_target = PendingTarget {
            generation: u64::MAX,
            name: name.to_owned(),
            endpoint: Some(DEMO_MANAGED_ENDPOINT.to_owned()),
        };
        assert_eq!(
            coord
                .stop_endpoint(
                    &ctx,
                    name,
                    DEMO_MANAGED_ENDPOINT,
                    StopRequest::Retry(&stale_target, true),
                    None,
                )
                .err()
                .expect("stale retry must fail closed")
                .kind,
            ErrorKind::SessionGone
        );
        coord.shutdown();
    }

    #[test]
    fn emergency_stop_and_reap_work_with_an_unreadable_ledger() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "damaged-ledger-stop").unwrap();
        let path = tmp.path().join("ledger.json");
        std::fs::write(&path, b"{incomplete").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(false), Host::denied());
        let mut ctx = coord.active_context().unwrap();
        ctx.backend = coord.mock_backend.clone();
        let call = |args| {
            call_tool_json(
                "colab_session_action",
                &args,
                &coord,
                Instant::now(),
                Some(ctx.clone()),
            )
        };

        *coord.mock_backend.stop_fault.lock().unwrap() = Some(StopOutcome::Terminated);
        let args = json!({"action":"stop","session":"c-g4-train","expected_backend_mode":"real","account_id":ADC_ACCOUNT_ID});
        let unconfirmed = call(args.clone());
        assert_eq!(unconfirmed["structuredContent"]["stopped"], false);
        assert!(unconfirmed["structuredContent"]["ledger_warning"].is_string());

        *coord.mock_backend.stop_fault.lock().unwrap() = None;
        let stopped = call(args);
        assert_eq!(stopped["structuredContent"]["stopped"], true);
        assert!(stopped["structuredContent"]["ledger_warning"].is_string());
        let reaped = call(json!({"action":"reap_orphan","endpoint":"m-s-demo-web9"}));
        assert_eq!(reaped["structuredContent"]["released"], true);
        assert!(reaped["structuredContent"]["ledger_warning"].is_string());
        assert_eq!(std::fs::read(path).unwrap(), b"{incomplete");
        coord.shutdown();
    }

    #[test]
    fn an_allocation_waiting_for_hardware_does_not_block_emergency_stop() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "slow-probe").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        coord
            .update_settings(SettingsPatch {
                max_concurrent_sessions: Some(3),
                ..Default::default()
            })
            .unwrap();
        let probe = coord.mock_backend.probe_gate.lock().unwrap();
        let req = serde_json::from_value(json!({"name":"slow-probe", "accelerator":"G4"})).unwrap();
        coord.start_provision(req).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !coord.snapshot_json(None)["provision_jobs"][0]["last_status"]
            .as_str()
            .is_some_and(|status| {
                status.contains("Checking the GPU") || status.contains("正在检查 GPU")
            })
        {
            assert!(
                Instant::now() < deadline,
                "allocation did not reach its hardware probe"
            );
            thread::sleep(Duration::from_millis(10));
        }
        {
            let state = coord.state.lock().unwrap();
            let allocated = state
                .mock_ledger
                .active_for_account(ADC_ACCOUNT_ID)
                .into_iter()
                .find(|row| row.name == "slow-probe")
                .unwrap();
            assert!(allocated.allocation.is_some());
            assert!(allocated.endpoint.is_some());
            assert!(allocated.vram_mib.is_none());
        }
        let (stopped, stop) = mpsc::channel();
        let worker = coord.clone();
        let thread = thread::spawn(move || {
            let _ = stopped.send(worker.stop_session("c-g4-train"));
        });
        let result = stop.recv_timeout(Duration::from_secs(2));
        drop(probe);
        thread.join().unwrap();
        assert!(result
            .expect("emergency stop waited for the unrelated hardware probe")
            .unwrap());
        coord.shutdown();
    }

    #[test]
    fn billing_identity_quota_uses_the_same_lease_across_coordinators() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "billing-lease").unwrap();
        AccountStore::new(tmp.path())
            .upsert(
                AccountProfile {
                    id: "alias".into(),
                    label: "Alias".into(),
                    email: None,
                    auth_mode: AuthMode::Adc,
                    added_at: 0,
                },
                false,
            )
            .unwrap();
        let first = ColabCoordinator::with_host(tmp.path().to_owned(), Some(false), Host::denied());
        let second =
            ColabCoordinator::with_host(tmp.path().to_owned(), Some(false), Host::denied());
        let first_ctx = first.active_context().unwrap();
        let key = AccountKey {
            mode: BackendMode::Real,
            id: "alias".into(),
        };
        let second_ctx = second.context(&second.state.lock().unwrap(), key).unwrap();
        let identity = "same-fixture-identity";
        let lease = first
            .claim_real(&first_ctx, "first", identity.into(), &[])
            .unwrap();
        first
            .update_settings(SettingsPatch {
                max_concurrent_sessions: Some(1),
                ..SettingsPatch::default()
            })
            .unwrap();
        let denied = second
            .claim_real(&second_ctx, "second", identity.into(), &[])
            .err()
            .unwrap();
        assert_eq!(denied.kind, ErrorKind::SessionLimitReached);
        drop(lease);
        assert!(second
            .claim_real(&second_ctx, "second", identity.into(), &[])
            .is_ok());
        first.shutdown();
        second.shutdown();
    }

    #[test]
    fn mock_guard_settings_stay_in_memory_and_real_pending_stops_protect_startup_mode() {
        let root = PrivateDir::new(&std::env::temp_dir(), "mock-settings").unwrap();
        let coord = ColabCoordinator::with_host(root.path().to_owned(), None, Host::denied());
        let patch = |value| serde_json::from_value::<SettingsPatch>(value).unwrap();
        coord
            .update_settings(patch(json!({"max_spend_cu":7})))
            .unwrap();
        let mock = coord
            .update_settings(patch(json!({"backend_mode":"mock", "max_spend_cu":null})))
            .unwrap();
        assert_eq!(mock.defaults.guard.max_spend_cu, None);
        let real_defaults = coord.settings_store.load_current().unwrap().defaults;
        assert_eq!(real_defaults.guard.max_spend_cu, Some(7.0));
        let saved = std::fs::read(coord.settings_store.path()).unwrap();
        coord
            .update_settings(patch(json!({"max_runtime_secs":null})))
            .unwrap();
        assert_eq!(std::fs::read(coord.settings_store.path()).unwrap(), saved);

        let restored = coord
            .update_settings(patch(json!({"backend_mode":"real"})))
            .unwrap();
        assert_eq!(restored.defaults, real_defaults);
        let ctx = coord.active_context().unwrap();
        coord
            .update_ledger(BackendMode::Real, |ledger| {
                let spec = ProvisionSpec::from_defaults("pending", &real_defaults);
                let mut row = tracked_session(
                    &ctx,
                    &spec,
                    GuardPolicy::unlimited(),
                    None,
                    HardwareProbe::default(),
                    now_secs(),
                );
                row.pending_stop = Some(PendingStop::new(StopReason::Provision));
                ledger.record_session(row);
                Ok(())
            })
            .unwrap();
        assert!(coord
            .update_settings(patch(json!({"backend_mode":"mock"})))
            .is_err());
        assert_eq!(
            coord.settings_store.load_current().unwrap().backend_mode,
            BackendMode::Real
        );
        coord.shutdown();
    }

    #[test]
    fn degraded_accounts_registry_is_visible_and_preserved() {
        let root = PrivateDir::new(&std::env::temp_dir(), "accounts-recovery").unwrap();
        let path = root.path().join("accounts.json");
        std::fs::write(&path, b"{incomplete").unwrap();
        let coord =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        assert_eq!(
            coord.snapshot_json(None)["accounts_error"],
            "accounts registry degraded; cannot read accounts.json"
        );
        assert_eq!(
            coord
                .add_account(AccountProfile {
                    id: "fixture".into(),
                    label: "Fixture".into(),
                    email: None,
                    auth_mode: AuthMode::Adc,
                    added_at: 0,
                })
                .unwrap_err()
                .kind,
            ErrorKind::Parse
        );
        let store = AccountStore::new(root.path());
        assert!(store.save(&AccountRegistry::default_with_adc()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"{incomplete");
        coord.shutdown();
    }

    #[test]
    fn corrupt_settings_on_startup_stays_intact_and_surfaces_settings_error() {
        let root = PrivateDir::new(&std::env::temp_dir(), "settings-startup-corrupt").unwrap();
        let path = root.path().join("settings.json");
        std::fs::write(&path, b"{not-valid-json").unwrap();
        let coord =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let snap = coord.snapshot_json(None);
        assert_eq!(snap["settings_error"], "cannot parse settings.json");
        assert_eq!(snap["settings"]["defaults"]["accelerator"], "G4");
        assert_eq!(std::fs::read(&path).unwrap(), b"{not-valid-json");
        assert!(!path.with_extension("json.corrupt").exists());
        assert!(coord
            .update_settings(serde_json::from_value(json!({"locale":"en"})).unwrap())
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not-valid-json");
        coord.shutdown();
    }

    #[test]
    fn allocation_receipt_recovers_the_original_endpoint_after_a_crash() {
        let root = PrivateDir::new(&std::env::temp_dir(), "recover-allocation").unwrap();
        let receipt = PrivateDir::new(root.path(), "allocation").unwrap();
        let coord =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let _ = coord.refresh(true);
        let mut ctx = coord.active_context().unwrap();
        ctx.backend = Arc::new(MockBackend::empty());
        let backend = ctx.backend.as_ref();
        let spec = ProvisionSpec::from_defaults("reserved", &Defaults::default());
        let create = |name| {
            backend
                .create_session(
                    &ctx.key.id,
                    ctx.auth,
                    &ctx.state_file,
                    name,
                    Accelerator::T4,
                    false,
                    &CancelToken::new(),
                )
                .unwrap()
        };
        let replacement = create(&spec.name);
        let allocated = create("original");
        std::fs::write(
            receipt.path().join("sessions.json"),
            json!({"reserved":{"endpoint":allocated}}).to_string(),
        )
        .unwrap();
        coord
            .update_ledger(BackendMode::Real, |ledger| {
                let mut row = tracked_session(
                    &ctx,
                    &spec,
                    GuardPolicy::unlimited(),
                    None,
                    HardwareProbe::default(),
                    now_secs(),
                );
                row.allocation = Some(AllocationIntent {
                    receipt: Some(
                        receipt
                            .path()
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    prior_endpoints: BTreeSet::new(),
                });
                ledger.record_session(row);
                Ok(())
            })
            .unwrap();
        let epoch = coord.state.lock().unwrap().epoch;
        coord.refresh_account(&ctx, epoch).unwrap();
        let ledger = coord.ledger_store.load().unwrap();
        assert_eq!(
            ledger.sessions[0].endpoint.as_deref(),
            Some(allocated.as_str())
        );
        assert!(ledger.sessions[0].stopped.is_some());
        assert!(!receipt.path().exists());
        let live = backend
            .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &CancelToken::new())
            .unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].endpoint, replacement);
        coord.shutdown();
    }

    #[test]
    fn restarted_coordinator_can_cancel_a_persisted_deployment() {
        let root = PrivateDir::new(&std::env::temp_dir(), "recover-deployment").unwrap();
        let first =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let ctx = first.active_context().unwrap();
        let run: PluginRunInfo = serde_json::from_value(json!({
            "run_id":"run-recovery","plugin_id":"llama-cpp","session":"c-g4-train","created":true,
            "endpoint":DEMO_MANAGED_ENDPOINT,"state":"running","message":"fixture",
            "outputs":{}, "log_tail":[], "started_at_secs":now_secs(),
            "endpoints":[{"id":"api","label":"API","kind":"api","remote_port":8209,"path":"/"}],
        }))
        .unwrap();
        first
            .register_deploy(&ctx, &run, DEMO_MANAGED_ENDPOINT, true, false)
            .unwrap();
        first.shutdown();
        let second =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let restored = &second.snapshot_json(None)["plugin_runs"][0];
        assert_eq!(restored["plugin_id"], run.plugin_id);
        assert_eq!(restored["created"], true);
        assert_eq!(restored["endpoint"], DEMO_MANAGED_ENDPOINT);
        assert_eq!(
            second.ledger_store.load().unwrap().deployments[DEMO_MANAGED_ENDPOINT].runs
                [&run.run_id]
                .ports,
            BTreeSet::from([8209])
        );
        second.state.lock().unwrap().runs.make_mut()[0]
            .context
            .backend = second.mock_backend.clone();
        assert!(second.cancel_run(&run.run_id));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if second.snapshot_json(None)["plugin_runs"][0]["state"] == "cancelled" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "recovered deployment did not stop"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(second.ledger_store.load().unwrap().deployments.is_empty());
        assert!(second
            .mock_backend
            .sessions(
                ADC_ACCOUNT_ID,
                AuthMode::Adc,
                &ctx.state_file,
                &CancelToken::new()
            )
            .unwrap()
            .iter()
            .all(|row| row.endpoint != DEMO_MANAGED_ENDPOINT));
        second.shutdown();
    }

    #[test]
    fn cached_reads_do_not_wait_for_refresh_and_coalesce_by_epoch() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "single-flight").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        let lock = coord.mock_backend.sessions_gate.lock().unwrap();
        let before = coord.cached_snapshot();
        let panel = crate::mcp::tools::call_tool_json(
            "colab_panel",
            &json!({"refresh": true}),
            &coord,
            Instant::now(),
            None,
        );
        assert_eq!(panel["structuredContent"]["rev"], before.rev - 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let flight = loop {
            let running = coord.state.lock().unwrap().flights.values().next().cloned();
            if let Some(flight) = running {
                break flight;
            }
            assert!(
                Instant::now() < deadline,
                "forced panel refresh did not start"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(Arc::ptr_eq(&flight, &coord.schedule_active(true).unwrap()));
        for _ in 0..32 {
            assert!(Arc::ptr_eq(&before, &coord.panel_snapshot()));
        }
        assert!(before.json(Some(before.rev), Instant::now())["unchanged"] == true);
        coord
            .update_settings(SettingsPatch {
                locale: Some("en".into()),
                ..Default::default()
            })
            .unwrap();
        let new_flight = coord.schedule_active(true).unwrap();
        assert!(!Arc::ptr_eq(&flight, &new_flight));
        drop(lock);
        assert!(flight.wait().is_err());
        new_flight.wait().unwrap();
        assert_eq!(coord.snapshot_json(None)["settings"]["locale"], "en");
        coord.shutdown();
    }

    #[test]
    fn published_balance_includes_elapsed_burn() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "projected-balance").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        {
            let mut state = coord.state.lock().unwrap();
            let key = state.active_key();
            let sample = state.samples.get_mut(&key).unwrap().make_mut();
            let usage = sample.usage.as_mut().unwrap();
            usage.balance_cu = 4.0;
            usage.rate_cu_per_hour = 8.0;
            usage.fetched_at_secs = now_secs() - 3600;
        }
        coord.publish();
        let snapshot = coord.snapshot_json(None);
        assert_eq!(snapshot["usage"]["balance_cu"], 4.0);
        assert_eq!(snapshot["usage"]["projected_balance_cu"], 0.0);
        coord.shutdown();
    }

    #[test]
    fn switching_back_preserves_target_account_deploy_tunnel() {
        let tmp = PrivateDir::new(&std::env::temp_dir(), "switch-back-tunnel").unwrap();
        let coord = ColabCoordinator::with_host(tmp.path().to_owned(), Some(true), Host::denied());
        coord.refresh(true).unwrap();
        coord.reap_orphan("m-s-demo-web9").unwrap();
        coord
            .add_account(AccountProfile {
                id: "other".into(),
                label: "Other".into(),
                email: None,
                auth_mode: AuthMode::Adc,
                added_at: now_secs(),
            })
            .unwrap();

        // Hold probe_hardware so switching away to "other" is guaranteed to happen
        // strictly before the deploy worker can open its ADC tunnel.
        let gate = coord.mock_backend.probe_gate.lock().unwrap();
        let run = coord
            .deploy_plugin(
                "llama-cpp",
                None,
                Some(Accelerator::G4),
                BTreeMap::from([
                    ("repo".into(), json!("unsloth/Qwen3-32B-GGUF")),
                    ("port".into(), json!(18092)),
                ]),
            )
            .unwrap();
        coord.switch_account("other").unwrap();
        drop(gate);

        // Wait until the deploy worker has created the target-account tunnel while "other" is active.
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if coord
                .tunnels
                .list_for(ADC_ACCOUNT_ID, true)
                .iter()
                .any(|tunnel| tunnel.spec.remote_port == 18092)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deploy tunnel was not opened for original account"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // Switching back to ADC_ACCOUNT_ID must keep its own tunnel up and let the deploy succeed.
        coord.switch_account(ADC_ACCOUNT_ID).unwrap();
        let ready_deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let snap = coord.snapshot_json(None);
            if let Some(entry) = snap["plugin_runs"]
                .as_array()
                .and_then(|runs| runs.iter().find(|r| r["run_id"] == run.run_id))
            {
                if entry["state"] != "running" {
                    assert_eq!(
                        entry["state"], "ready",
                        "unexpected deploy state: {entry:?}"
                    );
                    break;
                }
            }
            assert!(
                Instant::now() < ready_deadline,
                "deploy did not reach ready state"
            );
            thread::sleep(Duration::from_millis(15));
        }

        let snap = coord.snapshot_json(None);
        let tunnel = snap["tunnels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["spec"]["remote_port"] == 18092)
            .expect("target-account tunnel missing");
        assert_eq!(tunnel["spec"]["account_id"], ADC_ACCOUNT_ID);
        assert_eq!(tunnel["state"]["state"], "up");
        coord.shutdown();
    }

    #[test]
    fn keep_fresh_tick_respects_idle_poll_interval_when_panel_unvisited() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "keep-fresh-idle").unwrap();
        let coord = ColabCoordinator::with_host_options(
            dir.path().to_owned(),
            Some(true),
            Host::denied(),
            None,
            false,
        );
        coord.refresh(true).unwrap();

        // Simulate idle state: no active sessions, panel untouched, sample attempted 60s ago (< 300s poll_idle_secs).
        let key = {
            let mut state = coord.state.lock().unwrap();
            let key = state.active_key();
            state.last_panel_touch = None;
            state.mock_ledger.make_mut().sessions.clear();
            let sample = state.samples.get_mut(&key).unwrap().make_mut();
            sample.live.clear();
            sample.attempted = Instant::now().checked_sub(Duration::from_secs(60));
            key
        };
        let before = coord
            .state
            .lock()
            .unwrap()
            .samples
            .get(&key)
            .unwrap()
            .attempted;
        coord.keep_fresh_tick(Duration::from_secs(45));
        assert!(
            coord.state.lock().unwrap().flights.is_empty(),
            "idle unvisited account should not force-refresh at 45s before poll_idle_secs"
        );
        assert_eq!(
            coord
                .state
                .lock()
                .unwrap()
                .samples
                .get(&key)
                .unwrap()
                .attempted,
            before
        );

        // Once panel is touched, keep_fresh_tick(45s) schedules refresh immediately for a 60s-old sample.
        coord.state.lock().unwrap().last_panel_touch = Some(Instant::now());
        coord.keep_fresh_tick(Duration::from_secs(45));
        let flight = {
            let state = coord.state.lock().unwrap();
            state.flights.values().next().cloned()
        };
        assert!(
            flight.is_some(),
            "recently touched panel should force-refresh stale 60s sample under 45s SWR window"
        );
        if let Some(f) = flight {
            let _ = f.wait();
        }
        coord.shutdown();
    }
}
