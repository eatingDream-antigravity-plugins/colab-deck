//! Background refresh scheduling, usage/session sampling, guard tick, and crash-receipt reconciliation.

use super::coordinator::{
    account_mismatch, AccountContext, AccountKey, ColabCoordinator, CoordinatorState, Flight,
    PendingTarget, Versioned,
};
use super::provision_ops::tracked_session;
use crate::cli::{read_session, valid_endpoint, EnvironmentCheck, ServerSession};
use crate::error::{Error, ErrorKind, Result};
use crate::guard::{evaluate as eval_guard, Concern, Decision};
use crate::mock::DEMO_MANAGED_ENDPOINT;
use crate::provision::{OnExhausted, ProvisionSpec};
use crate::sessions::{LedgerData, PendingStop, StopReason, TrackedSession, WatchdogState};
use crate::settings::{Accelerator, BackendMode};
use crate::usage::{attribute_rates_with_history, UsageSnapshot};
use crate::util::now_secs;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

impl ColabCoordinator {
    pub(super) fn schedule_active(self: &Arc<Self>, force: bool) -> Option<Arc<Flight>> {
        let state = if force {
            self.state.lock().ok()?
        } else {
            self.state.try_lock().ok()?
        };
        let key = state.active_key();
        self.schedule_locked(state, key, force)
    }

    pub(super) fn schedule_locked(
        self: &Arc<Self>,
        mut state: std::sync::MutexGuard<'_, CoordinatorState>,
        key: AccountKey,
        force: bool,
    ) -> Option<Arc<Flight>> {
        if self.shutdown.is_cancelled() {
            return None;
        }
        let id = (key.clone(), state.epoch);
        if let Some(existing) = state.flights.get(&id) {
            return Some(existing.clone());
        }
        let attempted = state.samples.get(&key).and_then(|sample| sample.attempted);
        if !force && attempted.is_some_and(|at| at.elapsed() < state.refresh_interval(&key)) {
            return None;
        }
        let context = self.context(&state, key)?;
        let flight = Arc::new(Flight::default());
        state.flights.insert(id.clone(), flight.clone());
        drop(state);
        let coord = self.clone();
        let done = flight.clone();
        let task_id = id.clone();
        let spawn = thread::Builder::new()
            .name("colab-refresh".into())
            .spawn(move || {
                let result = coord.refresh_account(&context, task_id.1);
                let mut state = coord.state.lock().unwrap();
                state.flights.remove(&task_id);
                done.finish(result);
            });
        if let Err(error) = spawn {
            flight.finish(Err(error.into()));
            self.state.lock().unwrap().flights.remove(&id);
        }
        Some(flight)
    }

    pub fn refresh(self: &Arc<Self>, force: bool) -> Result<()> {
        if force {
            self.active_context()?;
        }
        let other_keys = {
            let state = self.state.lock().unwrap();
            let active = state.active_key();
            state
                .accounts(active.mode)
                .accounts
                .iter()
                .filter(|a| a.id != active.id)
                .map(|a| AccountKey {
                    mode: active.mode,
                    id: a.id.clone(),
                })
                .collect::<Vec<_>>()
        };
        for key in other_keys {
            self.schedule_locked(self.state.lock().unwrap(), key, false);
        }
        if let Some(flight) = self.schedule_active(force).filter(|_| force) {
            return flight.wait();
        }
        self.shutdown.check()
    }

    pub fn guard_tick(self: &Arc<Self>) {
        let mut changed = self.reload_settings_if_changed();
        if self.reload_plugins_if_changed() {
            changed = true;
        }
        let real_guard_enabled = self.state.lock().unwrap().real_guard_enabled;
        if real_guard_enabled && self.reload_real_ledger() {
            changed = true;
        }
        if changed {
            self.publish();
        }
        let keys = {
            let state = self.state.lock().unwrap();
            let current = state.active_key();
            let now = now_secs();
            let mut keys = BTreeMap::from([(current.clone(), false)]);
            for account in &state.accounts(current.mode).accounts {
                keys.entry(AccountKey {
                    mode: current.mode,
                    id: account.id.clone(),
                })
                .or_default();
            }
            for mode in [BackendMode::Real, BackendMode::Mock] {
                if mode == BackendMode::Real && !state.real_guard_enabled {
                    continue;
                }
                for session in state.ledger(mode).sessions.iter().filter(|s| s.is_active()) {
                    let key = AccountKey {
                        mode,
                        id: session.account_id.clone(),
                    };
                    let due = session
                        .pending_stop
                        .as_ref()
                        .is_some_and(|p| session.endpoint.is_some() && p.retry_at_epoch <= now);
                    keys.entry(key)
                        .and_modify(|value| *value |= due)
                        .or_insert(due);
                }
                for deployment in state.ledger(mode).deployments.values() {
                    for run in deployment.runs.values() {
                        keys.entry(AccountKey {
                            mode,
                            id: run.account_id.clone(),
                        })
                        .or_default();
                    }
                }
                for run in &state.ledger(mode).code_runs {
                    keys.entry(AccountKey {
                        mode,
                        id: run.account_id.clone(),
                    })
                    .or_default();
                }
            }
            keys
        };
        for (key, due) in keys {
            self.schedule_locked(self.state.lock().unwrap(), key, due);
        }
        if self.published_tunnels.load(Ordering::Relaxed) != self.tunnels.revision() {
            self.publish();
        }
    }

    pub(super) fn refresh_account(
        self: &Arc<Self>,
        context: &AccountContext,
        epoch: u64,
    ) -> Result<()> {
        let key = &context.key;
        let superseded = || Error::new(ErrorKind::Cancelled, "account refresh was superseded");
        let (need_env, known, cached_generation, eligible_code_runs) = {
            let state = self.state.lock().unwrap();
            if state.epoch != epoch || self.shutdown.is_cancelled() {
                return Err(superseded());
            }
            let need_env = state.samples.get(key).is_none_or(|s| s.env.is_none());
            let known = state
                .ledger(key.mode)
                .active_for_account(&key.id)
                .iter()
                .filter_map(|s| s.endpoint.clone())
                .collect::<BTreeSet<_>>();
            let eligible_code_runs = state
                .code_runs
                .iter()
                .filter(|run| {
                    run.context.key == *key
                        && run.needs_recovery_check
                        && !run.worker_active
                        && run.info.state == "running"
                })
                .map(|run| run.info.exec_id.clone())
                .collect::<BTreeSet<_>>();
            (
                need_env,
                known,
                state.ledger(key.mode).generation,
                eligible_code_runs,
            )
        };
        // Capture the committed generation before sampling, including writes by
        // another coordinator. If the ledger is unreadable, skip reconciliation.
        let generation = if key.mode == BackendMode::Real {
            self.ledger_store
                .load()
                .ok()
                .map(|ledger| ledger.generation)
        } else {
            Some(cached_generation)
        };
        let requested_at = now_secs();
        let (sessions, reading, env) = thread::scope(|scope| {
            let usage = scope.spawn(|| {
                context
                    .backend
                    .usage(&key.id, context.auth, &context.state_file, &self.shutdown)
            });
            let env = need_env.then(|| scope.spawn(|| context.backend.check_env(context.auth)));
            let sessions = context.backend.sessions(
                &key.id,
                context.auth,
                &context.state_file,
                &self.shutdown,
            );
            (
                sessions,
                usage.join().unwrap(),
                env.map(|worker| worker.join().unwrap()),
            )
        });
        let now = now_secs();
        let mut demo = Vec::new();
        if context.backend.is_mock() {
            if let Ok(live) = &sessions {
                for s in live {
                    if let Some(name) = s.name.as_ref().filter(|_| {
                        s.endpoint == DEMO_MANAGED_ENDPOINT && !known.contains(&s.endpoint)
                    }) {
                        let hw = context
                            .backend
                            .probe_hardware(
                                &key.id,
                                context.auth,
                                &context.state_file,
                                name,
                                &self.shutdown,
                            )
                            .unwrap_or_default();
                        demo.push((s.clone(), hw));
                    }
                }
            }
        }
        let (mut sample, policy) = {
            let state = self.state.lock().unwrap();
            if state.epoch != epoch || self.shutdown.is_cancelled() {
                return Err(superseded());
            }
            (
                state
                    .samples
                    .get(key)
                    .map(|s| (**s).clone())
                    .unwrap_or_default(),
                state.settings_for(key.mode).defaults.guard.clone(),
            )
        };
        sample.attempted = Some(Instant::now());
        sample.error = None;
        sample.error_kind = None;
        if let Some(env) = env {
            sample.env = Some(Versioned::new(env));
        }
        let refresh_error = sessions
            .as_ref()
            .err()
            .or_else(|| reading.as_ref().err())
            .cloned();
        let sessions_ok = sessions.is_ok();
        let emergency_live = sessions.as_ref().ok().cloned();
        let usage_ok = reading.is_ok();
        match reading {
            Ok(reading) => {
                sample.history.make_mut().push(now, reading.balance_cu);
                if key.mode == BackendMode::Real {
                    self.history_store.save_account(&key.id, &sample.history);
                }
                sample.usage = Some(UsageSnapshot::from_reading(reading, now));
            }
            Err(_) => {
                if let Some(old) = &mut sample.usage {
                    old.stale = true;
                }
            }
        }
        if let Some(error) = &refresh_error {
            sample.error = Some(error.message.clone());
            sample.error_kind = Some(error.ui_kind().to_owned());
        }
        let default_history = if self.history_dir.is_none()
            && key.mode == BackendMode::Real
            && self.host.permits_external_io()
        {
            std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).join(".config/colab-cli/history"))
        } else {
            None
        };
        let history_dir = self.history_dir.as_deref().or(default_history.as_deref());
        let updates = self.update_ledger(key.mode, |ledger| {
            let mut receipts = Vec::new();
            if let Ok(mut live) = sessions {
                if let Some(generation) = generation {
                    ledger.reconcile_sample(&key.id, &live, requested_at, generation);
                    if key.mode == BackendMode::Real {
                        receipts = self.reconcile_allocations(key, ledger, &live, generation)?;
                    }
                }
                for (s, hw) in demo {
                    let name = s.name.unwrap();
                    if ledger.sessions.iter().any(|row| {
                        row.account_id == key.id && row.endpoint.as_ref() == Some(&s.endpoint)
                    }) {
                        continue;
                    }
                    let spec = ProvisionSpec {
                        name,
                        accelerator: s.accelerator.unwrap_or(Accelerator::G4),
                        high_mem: s.shape.eq_ignore_ascii_case("high-ram"),
                        min_vram_mib: None,
                        max_attempts: 1,
                        retry_delay_secs: 0,
                        wait_for_capacity_secs: 0,
                        on_exhausted: OnExhausted::StopAndFail,
                    };
                    let mut row = tracked_session(
                        context,
                        &spec,
                        policy.clone(),
                        Some(s.endpoint),
                        hw,
                        now.saturating_sub(1800),
                    );
                    row.watchdog = Some(WatchdogState {
                        deadline_secs: Some(now + 5400),
                        idle_timeout_secs: Some(1800),
                        cancelled: false,
                        armed: true,
                    });
                    ledger.record_session(row);
                }
                live.retain(|s| !ledger.released_since(&key.id, &s.endpoint, requested_at));
                sample.live = live;
                sample.sampled_at = Some(now);
            }
            sample.rates = attribute_rates_with_history(
                sample.usage.as_ref(),
                sessions_ok.then_some(sample.live.as_slice()),
                ledger,
                &key.id,
                now,
                history_dir,
            );
            sample.decisions.clear();
            sample.guard_paused = !sessions_ok || !usage_ok;
            let mut stops = Vec::new();
            for row in ledger
                .sessions
                .iter_mut()
                .filter(|s| s.account_id == key.id && s.is_active() && s.endpoint.is_some())
            {
                let decision = eval_guard(&row.policy, now, sample.usage.as_ref(), &row.spend);
                if let Decision::Stop(concern) = &decision {
                    row.pending_stop
                        .get_or_insert_with(|| PendingStop::new(guard_reason(concern)));
                }
                sample.decisions.insert(
                    row.endpoint.clone().unwrap_or_else(|| row.name.clone()),
                    decision,
                );
                if row
                    .pending_stop
                    .as_ref()
                    .is_some_and(|p| p.retry_at_epoch <= now)
                {
                    stops.push(PendingTarget::from(&*row));
                }
            }
            Ok((stops, receipts))
        });
        let (stops, receipts) = match updates {
            Ok(updates) => updates,
            Err(error) => {
                sample.guard_paused = true;
                sample.error = Some(error.message.clone());
                if let Some(live) = emergency_live {
                    sample.live = live;
                    sample.sampled_at = Some(now);
                }
                let mut state = self.state.lock().unwrap();
                if state.epoch == epoch {
                    state.samples.insert(key.clone(), Versioned::new(sample));
                }
                drop(state);
                self.publish();
                return Err(error);
            }
        };
        for receipt in receipts {
            let _ = std::fs::remove_dir_all(receipt);
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.epoch != epoch || self.shutdown.is_cancelled() {
                return Err(superseded());
            }
            // A stop or allocation may finish between sampling and publishing.
            sample.live.retain(|s| {
                !state
                    .ledger(key.mode)
                    .released_since(&key.id, &s.endpoint, requested_at)
            });
            if let (Some(gen_cap), Some(prev)) = (generation, state.samples.get(key)) {
                let ledger = state.ledger(key.mode);
                for existing in &prev.live {
                    if sample.live.iter().any(|s| s.endpoint == existing.endpoint) {
                        continue;
                    }
                    let newly_allocated = ledger.sessions.iter().any(|row| {
                        row.account_id == key.id
                            && row.is_active()
                            && row.generation > gen_cap
                            && row.endpoint.as_deref() == Some(existing.endpoint.as_str())
                    });
                    if newly_allocated {
                        sample.live.push(existing.clone());
                    }
                }
            }
            state.samples.insert(key.clone(), Versioned::new(sample));
        }
        self.restore_deploys();
        self.restore_code_runs();
        self.sync_completed_leases();
        self.publish();
        for target in stops {
            if self.shutdown.is_cancelled() {
                break;
            }
            let result = self.retry_pending(context, &target, false);
            if let Err(error) = result {
                self.record_sample_error(context, &error);
            }
        }
        if sessions_ok && key.mode == BackendMode::Real {
            self.check_recovered_deploys(context, now);
            self.check_recovered_code_runs(context, &eligible_code_runs);
        }
        refresh_error.map_or(Ok(()), Err)
    }

    fn reconcile_allocations(
        &self,
        key: &AccountKey,
        ledger: &mut LedgerData,
        live: &[ServerSession],
        generation: u64,
    ) -> Result<Vec<PathBuf>> {
        let stale = |row: &TrackedSession| {
            row.account_id == key.id
                && row.is_active()
                && row.generation <= generation
                && row.allocation.is_some()
        };
        if !ledger.sessions.iter().any(stale) {
            return Ok(Vec::new());
        }
        let claims = self.ledger_store.active_claims()?;
        let mut consumed = Vec::new();
        for row in ledger.sessions.iter_mut().filter(|row| stale(row)) {
            if claims
                .iter()
                .any(|claim| claim.account_id == key.id && claim.name == row.name)
            {
                continue;
            }
            let Some(intent) = &row.allocation else {
                continue;
            };
            let receipt = intent
                .receipt
                .as_deref()
                .filter(|name| {
                    name.strip_prefix(".cmcp-allocation-")
                        .is_some_and(|suffix| {
                            !suffix.is_empty()
                                && suffix.bytes().all(|c| c.is_ascii_digit() || c == b'-')
                        })
                })
                .map(|name| self.data_dir.join(name));
            let recovered = row.endpoint.clone().or_else(|| {
                let directory = receipt.as_ref()?;
                if !directory.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    return None;
                }
                let file = directory.join("sessions.json");
                if !file.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                    return None;
                }
                let state = read_session(&file, &row.name)?;
                let endpoint = state["endpoint"].as_str()?;
                (valid_endpoint(endpoint) && !intent.prior_endpoints.contains(endpoint))
                    .then(|| endpoint.to_owned())
            });
            let pending = row
                .pending_stop
                .get_or_insert_with(|| PendingStop::new(StopReason::Provision));
            if let Some(endpoint) = recovered {
                if row.endpoint.is_none() {
                    ledger.generation += 1;
                    row.generation = ledger.generation;
                }
                row.endpoint = Some(endpoint);
                row.allocation = None;
                pending.retry_at_epoch = 0;
                if let Some(receipt) = receipt {
                    consumed.push(receipt);
                }
            } else {
                let unverified_live = live
                    .iter()
                    .any(|s| !intent.prior_endpoints.contains(&s.endpoint));
                pending.last_error = Some(
                    if unverified_live {
                        "allocation may still be live; inspect the account and verify the original endpoint"
                    } else {
                        "allocation endpoint is unconfirmed; inspect the account before retrying"
                    }
                    .into(),
                );
            }
        }
        Ok(consumed)
    }

    pub fn refresh_env(&self) -> Result<EnvironmentCheck> {
        let (context, epoch) = {
            let state = self.state.lock().unwrap();
            let key = state.active_key();
            let context = self.context(&state, key).ok_or_else(|| {
                state
                    .real_accounts_error
                    .clone()
                    .unwrap_or_else(account_mismatch)
            })?;
            (context, state.epoch)
        };
        let env = context.backend.check_env(context.auth);
        let mut state = self.state.lock().unwrap();
        if state.epoch == epoch {
            state.samples.entry(context.key).or_default().make_mut().env =
                Some(Versioned::new(env.clone()));
        }
        drop(state);
        self.publish();
        Ok(env)
    }

    pub(super) fn record_sample_error(&self, ctx: &AccountContext, error: &Error) {
        let mut state = self.state.lock().unwrap();
        let entry = state.samples.entry(ctx.key.clone()).or_default().make_mut();
        entry.error = Some(error.message.clone());
        entry.error_kind = Some(error.ui_kind().to_owned());
        drop(state);
        self.publish();
    }
}

fn guard_reason(concern: &Concern) -> StopReason {
    let (limit, detail) = match concern {
        Concern::Limit {
            limit,
            current,
            threshold,
            ..
        } => (
            format!("{limit:?}"),
            format!("{current:.2} / {threshold:.2}"),
        ),
        Concern::UsageUnknown { limit } => (format!("{limit:?}"), "usage unknown".into()),
    };
    StopReason::Guard { limit, detail }
}
