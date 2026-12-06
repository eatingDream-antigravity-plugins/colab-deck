//! Session stop/reap confirmation, pending_stop retries, corrupt-ledger emergency stops, kernel/url, and watchdog actions.

use super::coordinator::{
    pinned_file, require_same_endpoint, session_not_found, AccountContext, ColabCoordinator,
    PendingTarget, StopRequest, StopResult,
};
use super::provision_ops::tracked_session;
use crate::cli::{
    merge_pinned_session, pin_session, read_session, valid_endpoint, validate_session_name,
    HardwareProbe, ServerSession,
};
use crate::error::{Error, ErrorKind, Result};
use crate::provision::{stop_and_confirm, ProvisionSpec};
use crate::sessions::{
    LedgerData, PendingStop, StopReason, StopRecord, TrackedSession, WatchdogState,
};
use crate::settings::{Accelerator, BackendMode, Defaults, GuardPolicy};
use crate::util::{now_secs, redact_secrets, CancelToken, PrivateDir};
use crate::watchdog::{cancel_watchdog, extend_watchdog, start_watchdog, watchdog_status};
use serde_json::{json, Value};
use std::sync::Arc;

impl ColabCoordinator {
    // The caller holds the endpoint lock across the stop and its verification.
    pub(super) fn stop_endpoint(
        &self,
        context: &AccountContext,
        name: &str,
        endpoint: &str,
        request: StopRequest<'_>,
        live: Option<&ServerSession>,
    ) -> Result<StopResult> {
        let key = &context.key;
        let registered = self.update_ledger(key.mode, |ledger| match &request {
            StopRequest::Retry(target, manual) => Ok(ledger
                .sessions
                .iter()
                .find(|row| {
                    row.account_id == key.id
                        && row.is_active()
                        && row.generation == target.generation
                        && row.name == target.name
                        && row.endpoint.as_deref() == Some(endpoint)
                        && row
                            .pending_stop
                            .as_ref()
                            .is_some_and(|p| *manual || p.retry_at_epoch <= now_secs())
                })
                .map(|row| row.generation)),
            StopRequest::Start(reason, _) => {
                let observed = ledger.observed_for(&key.id, endpoint).cloned();
                let row = if let Some(row) = ledger.target_mut(&key.id, name, Some(endpoint)) {
                    row
                } else {
                    let spec = ProvisionSpec::from_defaults(name, &Defaults::default());
                    let mut row = tracked_session(
                        context,
                        &spec,
                        GuardPolicy::unlimited(),
                        Some(endpoint.to_owned()),
                        HardwareProbe::default(),
                        now_secs(),
                    );
                    if let Some(live) = live {
                        row.hardware = Some(live.hardware.clone());
                        row.accelerator = live.accelerator.unwrap_or(Accelerator::None);
                        row.high_mem = live.high_mem();
                    }
                    if let Some(observed) = observed {
                        row.hardware = observed.hardware.or(row.hardware);
                        row.spend = observed.spend;
                    }
                    ledger.record_session(row)
                };
                let user_requested = *reason == StopReason::User;
                let pending = row
                    .pending_stop
                    .get_or_insert_with(|| PendingStop::new(reason.clone()));
                if user_requested {
                    pending.reason = StopReason::User;
                }
                Ok(Some(row.generation))
            }
        });
        let (generation, mut warning) = match registered {
            Ok(Some(generation)) => (Some(generation), None),
            Ok(None) if request.manual_retry() => {
                return Err(Error::new(
                    ErrorKind::SessionGone,
                    "the original pending stop is no longer active; refresh panel",
                ));
            }
            Ok(None) => {
                return Ok(StopResult {
                    confirmed: false,
                    ledger_warning: None,
                })
            }
            Err(error) if request.is_manual() && live.is_some() => {
                (None, Some(self.note_ledger_warning(context, error)))
            }
            Err(error) => return Err(error),
        };

        self.tunnels
            .close_for_session(&key.id, name, Some(endpoint), context.backend.is_mock());
        let result = stop_and_confirm(
            context.backend.as_ref(),
            &key.id,
            context.auth,
            &context.state_file,
            &self.data_dir,
            Some(endpoint),
            &CancelToken::new(),
        );
        let confirmed = matches!(result, Ok(true));
        if let Err(error) = self.update_ledger(key.mode, |ledger| {
            let now = now_secs();
            let observed = confirmed
                .then(|| ledger.observed_for(&key.id, endpoint).cloned())
                .flatten();
            if let Some(row) = ledger.sessions.iter_mut().find(|row| {
                row.account_id == key.id
                    && row.is_active()
                    && generation == Some(row.generation)
                    && row.endpoint.as_deref() == Some(endpoint)
            }) {
                if let Some(mut pending) = row.pending_stop.take() {
                    if confirmed {
                        if let Some(observed) =
                            observed.filter(|_| row.is_orphan || row.name == "[?]")
                        {
                            row.hardware = observed.hardware.or(row.hardware.take());
                            row.spend = observed.spend;
                        }
                        row.stopped = Some(StopRecord {
                            at_secs: now,
                            reason: pending.reason,
                        });
                        row.allocation = None;
                    } else {
                        let message = result
                            .as_ref()
                            .err()
                            .map_or("runtime still listed after stop", |error| {
                                error.message.as_str()
                            });
                        pending.retry(now, redact_secrets(message, &[]));
                        row.pending_stop = Some(pending);
                    }
                }
            }
            if confirmed {
                ledger.deployments.remove(endpoint);
            }
            Ok(())
        }) {
            warning = Some(self.note_ledger_warning(context, error));
        }
        if confirmed {
            let mut state = self.state.lock().unwrap();
            let mut touched_runs = false;
            for run in state.runs.iter() {
                if run.context.key.mode == key.mode
                    && run.info.endpoint.as_deref() == Some(endpoint)
                    && run.active()
                    && !matches!(request, StopRequest::Start(_, Some(id)) if id == run.info.run_id)
                {
                    touched_runs = true;
                    break;
                }
            }
            if touched_runs {
                for run in state.runs.make_mut() {
                    if run.context.key.mode == key.mode
                        && run.info.endpoint.as_deref() == Some(endpoint)
                        && run.active()
                        && !matches!(request, StopRequest::Start(_, Some(id)) if id == run.info.run_id)
                    {
                        run.cancel.cancel();
                        run.info.state = "stopped".into();
                        run.info.message = "Runtime released".into();
                        run.pinned = None;
                    }
                }
            }
            for (sample_key, sample) in &mut state.samples {
                if sample_key.mode == key.mode
                    && sample
                        .live
                        .iter()
                        .any(|session| session.endpoint == endpoint)
                {
                    sample
                        .make_mut()
                        .live
                        .retain(|session| session.endpoint != endpoint);
                }
            }
        }
        self.publish();
        let ledger_warning = warning;
        match result {
            Ok(_) => Ok(StopResult {
                confirmed,
                ledger_warning,
            }),
            Err(error) => match ledger_warning {
                Some(warning) => Err(error.with("ledger_warning", warning)),
                None => Err(error.with("pending_stop", true)),
            },
        }
    }

    fn note_ledger_warning(&self, context: &AccountContext, error: Error) -> String {
        let message = redact_secrets(&error.message, &[]);
        if context.key.mode == BackendMode::Real {
            self.state.lock().unwrap().real_ledger_error = Some(message.clone());
        }
        message
    }

    pub(super) fn attempt_stop(
        &self,
        ctx: &AccountContext,
        name: &str,
        endpoint: &str,
        reason: StopReason,
    ) -> Result<bool> {
        self.stop_endpoint(ctx, name, endpoint, StopRequest::Start(reason, None), None)
            .map(|stop| stop.confirmed)
    }

    pub(super) fn retry_pending(
        &self,
        ctx: &AccountContext,
        target: &PendingTarget,
        manual: bool,
    ) -> Result<StopResult> {
        let endpoint = target.endpoint.as_deref().ok_or_else(|| {
            Error::new(
                ErrorKind::OrphanSuspected,
                "the original pending stop has no verified endpoint; inspect the account before retrying",
            )
        })?;
        self.with_endpoint(&ctx.key, endpoint, || {
            let live = if manual && ctx.key.mode == BackendMode::Real {
                ctx.backend
                    .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &self.shutdown)
                    .ok()
                    .and_then(|sessions| sessions.into_iter().find(|row| row.endpoint == endpoint))
            } else {
                None
            };
            self.stop_endpoint(
                ctx,
                &target.name,
                endpoint,
                StopRequest::Retry(target, manual),
                live.as_ref(),
            )
        })
    }

    fn pending_target(
        &self,
        ctx: &AccountContext,
        session: Option<&str>,
        endpoint: Option<&str>,
    ) -> Result<Option<PendingTarget>> {
        if let Some(target) = &ctx.pending_stop {
            return Ok(Some(target.clone()));
        }
        if ctx.key.mode == BackendMode::Real {
            // If the ledger is unreadable, a fresh live match can still authorize
            // emergency stop of an explicit endpoint.
            if let Ok(ledger) = self.ledger_store.load() {
                return find_pending_stop(&ledger, &ctx.key.id, session, endpoint);
            }
        }
        let state = self.state.lock().unwrap();
        find_pending_stop(state.ledger(ctx.key.mode), &ctx.key.id, session, endpoint)
    }

    pub(crate) fn preview_stop_in(&self, context: &AccountContext, name: &str) -> Result<Value> {
        let hinted = context.hinted_endpoint(name);
        let explicit = hinted.filter(|_| context.explicit_endpoint);
        if let Some(target) = self.pending_target(context, Some(name), explicit)? {
            return Ok(json!({
                "preview": true,
                "action": "stop",
                "account_id": context.key.id,
                "session": target.name,
                "endpoint": target.endpoint,
                "pending_stop": true,
            }));
        }
        if name == "[?]" {
            let endpoint = explicit.ok_or_else(|| {
                Error::invalid("endpoint", "an orphan stop requires a verified endpoint")
            })?;
            let mut val = self.preview_reap_orphan_in(context, Some(name), endpoint)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("action".into(), Value::String("stop".into()));
                obj.insert("orphan".into(), Value::Bool(true));
            }
            return Ok(val);
        }
        validate_session_name(name)?;
        let live = self.live_named_session(context, name, &self.shutdown)?;
        Ok(json!({
            "preview": true,
            "action": "stop",
            "account_id": context.key.id,
            "session": name,
            "endpoint": live.endpoint,
            "hardware": live.hardware,
            "region": live.region,
        }))
    }

    pub(crate) fn preview_reap_orphan_in(
        &self,
        context: &AccountContext,
        name: Option<&str>,
        endpoint: &str,
    ) -> Result<Value> {
        if !valid_endpoint(endpoint) {
            return Err(Error::invalid("endpoint", "invalid endpoint"));
        }
        if let Some(target) = self.pending_target(context, name, Some(endpoint))? {
            return Ok(json!({
                "preview": true,
                "action": "reap_orphan",
                "account_id": context.key.id,
                "session": target.name,
                "endpoint": endpoint,
                "pending_stop": true,
            }));
        }
        let live = context.backend.sessions(
            &context.key.id,
            context.auth,
            &context.state_file,
            &self.shutdown,
        )?;
        if let Some(named) =
            name.and_then(|name| live.iter().find(|s| s.name.as_deref() == Some(name)))
        {
            require_same_endpoint(endpoint, &named.endpoint)?;
        }
        let orphan = live
            .iter()
            .find(|s| s.name.is_none() && s.endpoint == endpoint)
            .ok_or_else(|| {
                Error::invalid(
                    "endpoint",
                    "endpoint is not an unmanaged runtime for this account",
                )
            })?;
        Ok(json!({
            "preview": true,
            "action": "reap_orphan",
            "account_id": context.key.id,
            "session": name,
            "endpoint": endpoint,
            "hardware": orphan.hardware,
            "region": orphan.region,
        }))
    }

    pub(crate) fn preview_extend_in(
        &self,
        ctx: &AccountContext,
        name: &str,
        hours: Option<f64>,
        enforce_due: bool,
    ) -> Result<Value> {
        if hours.is_some_and(|h| !h.is_finite() || !(0.25..=24.0).contains(&h)) {
            return Err(Error::invalid("hours", "expected 0.25–24 hours"));
        }
        let live = self.live_named_session(ctx, name, &self.shutdown)?;
        Ok(json!({
            "preview": true,
            "action": "extend",
            "account_id": ctx.key.id,
            "session": name,
            "endpoint": live.endpoint,
            "hours": hours.unwrap_or(2.0),
            "enforce_due": enforce_due,
        }))
    }

    pub fn stop_session(self: &Arc<Self>, name: &str) -> Result<bool> {
        let context = self.pin_action_context(Some(name), None, None, None, true)?;
        self.stop_session_in(context, name)
            .map(|result| result.confirmed)
    }

    pub(crate) fn stop_session_in(
        self: &Arc<Self>,
        context: AccountContext,
        name: &str,
    ) -> Result<StopResult> {
        let key = &context.key;
        let hinted = context.hinted_endpoint(name);
        let explicit = hinted.filter(|_| context.explicit_endpoint);
        let result = if let Some(target) = self.pending_target(&context, Some(name), explicit)? {
            self.retry_pending(&context, &target, true)
        } else if name == "[?]" {
            let endpoint = explicit
                .ok_or_else(|| {
                    Error::invalid("endpoint", "an orphan stop requires a verified endpoint")
                })?
                .to_owned();
            return self.reap_orphan_in(context, Some(name), &endpoint);
        } else {
            validate_session_name(name)?;
            let live = context.backend.sessions(
                &key.id,
                context.auth,
                &context.state_file,
                &self.shutdown,
            );
            let known = |endpoint| self.known_endpoint(&context, name, endpoint);
            let (endpoint, verified) = match live {
                Ok(live) => {
                    let named = live.iter().find(|s| s.name.as_deref() == Some(name));
                    let endpoint = match (hinted, named) {
                        (Some(expected), Some(named)) => {
                            require_same_endpoint(expected, &named.endpoint)?;
                            expected
                        }
                        (None, Some(named)) => &named.endpoint,
                        (Some(expected), None)
                            if known(expected)
                                && live
                                    .iter()
                                    .all(|row| row.endpoint != expected || row.name.is_none()) =>
                        {
                            expected
                        }
                        _ => return Err(session_not_found()),
                    };
                    let verified = live.iter().find(|row| row.endpoint == endpoint).cloned();
                    (endpoint.to_owned(), verified)
                }
                Err(error) => match hinted {
                    Some(endpoint) if known(endpoint) => (endpoint.to_owned(), None),
                    _ => return Err(error),
                },
            };
            self.with_endpoint(key, &endpoint, || {
                if !context.explicit_endpoint && context.pending_stop.is_none() {
                    if let Some(target) = self.pending_target(&context, Some(name), None)? {
                        if target.endpoint.as_deref() != Some(&endpoint) {
                            return Err(Error::new(
                                ErrorKind::SessionGone,
                                "a pending stop refers to a different or unknown endpoint; refresh panel",
                            ));
                        }
                        return self.stop_endpoint(
                            &context,
                            &target.name,
                            &endpoint,
                            StopRequest::Retry(&target, true),
                            verified.as_ref(),
                        );
                    }
                }
                self.stop_endpoint(
                    &context,
                    name,
                    &endpoint,
                    StopRequest::Start(StopReason::User, None),
                    verified.as_ref(),
                )
            })
        };
        self.schedule_locked(self.state.lock().unwrap(), key.clone(), true);
        result
    }

    pub fn reap_orphan(self: &Arc<Self>, endpoint: &str) -> Result<bool> {
        self.reap_orphan_in(self.active_context()?, None, endpoint)
            .map(|result| result.confirmed)
    }

    pub(crate) fn reap_orphan_in(
        self: &Arc<Self>,
        context: AccountContext,
        name: Option<&str>,
        endpoint: &str,
    ) -> Result<StopResult> {
        if !valid_endpoint(endpoint) {
            return Err(Error::invalid("endpoint", "invalid endpoint"));
        }
        let key = &context.key;
        let result = if let Some(target) = self.pending_target(&context, name, Some(endpoint))? {
            self.retry_pending(&context, &target, true)
        } else {
            self.with_endpoint(key, endpoint, || {
                let live = context.backend.sessions(
                    &key.id,
                    context.auth,
                    &context.state_file,
                    &self.shutdown,
                )?;
                if let Some(named) =
                    name.and_then(|name| live.iter().find(|s| s.name.as_deref() == Some(name)))
                {
                    require_same_endpoint(endpoint, &named.endpoint)?;
                }
                let orphan = live
                    .iter()
                    .find(|s| s.name.is_none() && s.endpoint == endpoint)
                    .ok_or_else(|| {
                        Error::invalid(
                            "endpoint",
                            "endpoint is not an unmanaged runtime for this account",
                        )
                    })?;
                self.stop_endpoint(
                    &context,
                    "[?]",
                    endpoint,
                    StopRequest::Start(StopReason::User, None),
                    Some(orphan),
                )
            })
        };
        self.schedule_locked(self.state.lock().unwrap(), key.clone(), true);
        result
    }

    fn known_endpoint(&self, ctx: &AccountContext, name: &str, endpoint: &str) -> bool {
        let key = &ctx.key;
        let state = self.state.lock().unwrap();
        state.samples.get(key).is_some_and(|sample| {
            sample
                .live
                .iter()
                .any(|s| s.endpoint == endpoint && s.name.as_deref() == Some(name))
        }) || state.ledger(key.mode).sessions.iter().any(|row| {
            row.account_id == key.id
                && row.name == name
                && row.endpoint.as_deref() == Some(endpoint)
        }) || (!ctx.backend.is_mock()
            && read_session(&ctx.state_file, name)
                .is_some_and(|row| row["endpoint"].as_str() == Some(endpoint)))
    }

    pub(super) fn pin_named_state(
        &self,
        ctx: &AccountContext,
        name: &str,
        endpoint: &str,
    ) -> Result<Option<PrivateDir>> {
        if ctx.backend.is_mock() {
            let current = self.live_endpoint(ctx, name, &self.shutdown)?;
            require_same_endpoint(endpoint, &current)?;
            Ok(None)
        } else {
            pin_session(&ctx.state_file, name, Some(endpoint)).map(Some)
        }
    }

    pub fn restart_kernel(&self, name: &str) -> Result<()> {
        self.restart_kernel_in(self.pin_context(Some(name))?, name)
    }

    pub(crate) fn restart_kernel_in(&self, ctx: AccountContext, name: &str) -> Result<()> {
        let cancel = &self.shutdown;
        let endpoint = self.live_endpoint(&ctx, name, cancel)?;
        self.with_endpoint(&ctx.key, &endpoint, || {
            let pin = self.pin_named_state(&ctx, name, &endpoint)?;
            let file = pinned_file(&ctx, pin.as_ref());
            ctx.backend
                .restart_kernel(&ctx.key.id, ctx.auth, &file, name, cancel)?;
            if pin.is_some() {
                merge_pinned_session(&ctx.state_file, &file, name, &endpoint)?;
            }
            Ok(())
        })
    }

    pub fn session_url(&self, name: &str) -> Result<String> {
        self.session_url_in(self.pin_context(Some(name))?, name)
    }

    pub(crate) fn session_url_in(&self, ctx: AccountContext, name: &str) -> Result<String> {
        let cancel = &self.shutdown;
        let endpoint = self.live_endpoint(&ctx, name, cancel)?;
        self.with_endpoint(&ctx.key, &endpoint, || {
            let pin = self.pin_named_state(&ctx, name, &endpoint)?;
            ctx.backend.session_url(
                &ctx.key.id,
                ctx.auth,
                &pinned_file(&ctx, pin.as_ref()),
                name,
                cancel,
            )
        })
    }

    pub fn watchdog_action(
        &self,
        name: &str,
        action: &str,
        hours: Option<f64>,
    ) -> Result<WatchdogState> {
        self.watchdog_action_in(self.pin_context(Some(name))?, name, action, hours)
    }

    pub(crate) fn watchdog_action_in(
        &self,
        ctx: AccountContext,
        name: &str,
        action: &str,
        hours: Option<f64>,
    ) -> Result<WatchdogState> {
        self.watchdog_action_checked(ctx, name, action, hours, false)
    }

    pub(crate) fn watchdog_action_checked(
        &self,
        ctx: AccountContext,
        name: &str,
        action: &str,
        hours: Option<f64>,
        enforce_due: bool,
    ) -> Result<WatchdogState> {
        if !matches!(action, "extend" | "cancel" | "arm") {
            return Err(Error::invalid("action", "unknown watchdog action"));
        }
        if hours.is_some_and(|h| !h.is_finite() || !(0.25..=24.0).contains(&h)) {
            return Err(Error::invalid("hours", "expected 0.25–24 hours"));
        }
        let cancel = &self.shutdown;
        let endpoint = self.live_endpoint(&ctx, name, cancel)?;
        let defaults = self
            .state
            .lock()
            .unwrap()
            .settings_for(ctx.key.mode)
            .defaults
            .clone();
        self.with_endpoint(&ctx.key, &endpoint, || {
            let pin = self.pin_named_state(&ctx, name, &endpoint)?;
            let file = &pinned_file(&ctx, pin.as_ref());
            let backend = ctx.backend.as_ref();
            let account = &ctx.key.id;
            let (previous, idle_timeout_secs) = self.update_ledger(ctx.key.mode, |ledger| {
                let row = ledger.target_mut(account, name, Some(&endpoint));
                if let Some(row) = row {
                    if action == "extend" && enforce_due {
                        let add_secs = (hours.unwrap_or(2.0) * 3600.0) as u64;
                        let current_remaining = row
                            .watchdog
                            .as_ref()
                            .filter(|w| w.armed && !w.cancelled)
                            .and_then(WatchdogState::enforced_deadline_secs)
                            .map(|deadline| deadline.saturating_sub(now_secs()));
                        if let Some(remaining) = current_remaining {
                            if remaining > add_secs {
                                return Err(Error::new(
                                    ErrorKind::ExtensionNotDue,
                                    format!(
                                        "watchdog still has {}m remaining (longer than the {}m extension); pass force/enforce_due=false to override",
                                        remaining / 60,
                                        add_secs / 60
                                    ),
                                ));
                            }
                        }
                    }
                    let previous = row.watchdog.clone();
                    if let Some(watchdog) = &mut row.watchdog {
                        // A process exit during a remote update must not leave a stale armed flag.
                        watchdog.armed = false;
                    }
                    Ok((previous, row.policy.idle_timeout_secs))
                } else {
                    Ok((None, None))
                }
            })?;
            let start = |policy: &GuardPolicy| {
                start_watchdog(
                    backend,
                    account,
                    ctx.auth,
                    file,
                    name,
                    policy,
                    defaults.watchdog_grace_secs,
                    cancel,
                )
            };
            let result = match action {
                "extend" => {
                    let remaining = previous
                        .as_ref()
                        .and_then(WatchdogState::enforced_deadline_secs)
                        .map_or(0, |deadline| deadline.saturating_sub(now_secs()))
                        .saturating_add((hours.unwrap_or(2.0) * 3600.0) as u64);
                    extend_watchdog(backend, account, ctx.auth, file, name, remaining, cancel)
                        .and_then(|watchdog| {
                            if watchdog.armed {
                                Ok(watchdog)
                            } else {
                                start(&GuardPolicy {
                                    max_runtime_secs: Some(remaining),
                                    idle_timeout_secs,
                                    ..GuardPolicy::unlimited()
                                })
                            }
                        })
                }
                "cancel" => cancel_watchdog(backend, account, ctx.auth, file, name, cancel),
                "arm" => {
                    let mut policy = defaults.guard;
                    if let Some(hours) = hours {
                        policy.max_runtime_secs = Some((hours * 3600.0) as u64);
                    }
                    start(&policy)
                }
                _ => unreachable!(),
            }
            .and_then(|watchdog| {
                if action != "cancel" && !watchdog.armed {
                    return Err(Error::new(
                        ErrorKind::Other,
                        "watchdog did not confirm that it is armed",
                    ));
                }
                Ok(watchdog)
            });
            let observed = match &result {
                Ok(watchdog) => Some(watchdog.clone()),
                Err(_) => watchdog_status(backend, account, ctx.auth, file, name, cancel)
                    .ok()
                    .or_else(|| {
                        previous.map(|mut watchdog| {
                            watchdog.armed = false;
                            watchdog
                        })
                    }),
            };
            self.update_ledger(ctx.key.mode, |ledger| {
                let row = match ledger.target_mut(account, name, Some(&endpoint)) {
                    Some(row) => row,
                    None if result.is_ok() => {
                        let spec = ProvisionSpec::from_defaults(name, &Defaults::default());
                        ledger.record_session(tracked_session(
                            &ctx,
                            &spec,
                            GuardPolicy::unlimited(),
                            Some(endpoint.clone()),
                            HardwareProbe::default(),
                            now_secs(),
                        ));
                        ledger.sessions.last_mut().unwrap()
                    }
                    None => return Ok(()),
                };
                if let Some(watchdog) = &observed {
                    if result.is_ok() || watchdog.armed || watchdog.cancelled {
                        sync_watchdog_policy(row, watchdog);
                    } else {
                        row.watchdog = Some(watchdog.clone());
                    }
                }
                Ok(())
            })?;
            self.publish();
            result
        })
    }
}

pub(super) fn find_pending_stop(
    ledger: &LedgerData,
    account: &str,
    session: Option<&str>,
    endpoint: Option<&str>,
) -> Result<Option<PendingTarget>> {
    let mut pending = ledger.sessions.iter().filter(|row| {
        row.account_id == account
            && row.is_active()
            && row.pending_stop.is_some()
            && match endpoint {
                Some(endpoint) => {
                    row.endpoint.as_deref() == Some(endpoint)
                        && session
                            .is_none_or(|name| name == row.name || name == "[?]" || row.is_orphan)
                }
                None => session == Some(row.name.as_str()),
            }
    });
    let target = pending.next().map(PendingTarget::from);
    if pending.next().is_some() {
        return Err(Error::invalid(
            "endpoint",
            "multiple pending stops match; select the original endpoint",
        ));
    }
    Ok(target)
}

pub(super) fn sync_watchdog_policy(row: &mut TrackedSession, watchdog: &WatchdogState) {
    row.watchdog = Some(watchdog.clone());
    row.policy.max_runtime_secs = watchdog
        .enforced_deadline_secs()
        .map(|deadline| deadline.saturating_sub(row.spend.started_at_secs).max(1));
    row.policy.idle_timeout_secs = watchdog.enforced_idle_timeout_secs();
    if watchdog
        .enforced_deadline_secs()
        .is_none_or(|deadline| deadline > now_secs())
        && row.pending_stop.as_ref().is_some_and(|stop| {
            matches!(&stop.reason, StopReason::Guard { limit, .. } if limit == "Runtime" || limit == "Idle")
        })
    {
        row.pending_stop = None;
    }
}
