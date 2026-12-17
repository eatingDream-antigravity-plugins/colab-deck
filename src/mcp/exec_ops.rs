//! Detached remote code execution lifecycle, durable ledger recovery, polling, cancellation, and preview.

use super::coordinator::{
    pinned_file, verify_backend_mode, verify_target_account, wait_for, AccountContext, AccountKey,
    ColabCoordinator, CoordinatorState, ManagedCodeRun,
};
use crate::cli::{valid_endpoint, validate_session_name};
use crate::code_exec::{
    append_bounded_output, cancel_code_run, launch_code_detached, poll_code_run,
    validate_code_payload, validate_exec_id, CodeLanguage, CodePoll, CodeRunInfo, CODE_OUTPUT,
    CODE_WORKDIR, RUNNING_CODE_LIMIT,
};
use crate::error::{Error, ErrorKind, Result};
use crate::sessions::{CodeRunLease, PersistedCodeRun};
use crate::settings::BackendMode;
use crate::util::{now_millis, now_secs, redact_secrets, CancelToken};
use crate::watchdog::VM_BASE;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(test))]
const CODE_POLL_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CODE_POLL_WAIT: Duration = Duration::from_millis(10);
#[cfg(not(test))]
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(test)]
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const READS_AT_ONCE: u32 = 8;
const FAILED_ASKS: u32 = 5;
const MAX_WAIT_RECOVERIES: u32 = 2;

enum LeaseClaim {
    Acquired(Option<CodeRunLease>),
    Busy,
}

struct CodeRunReservation<'a> {
    coord: &'a ColabCoordinator,
    key: AccountKey,
    active: bool,
}

impl<'a> CodeRunReservation<'a> {
    fn acquire(coord: &'a ColabCoordinator, key: AccountKey) -> Result<Self> {
        let mut state = coord.state.lock().unwrap();
        let running = state
            .code_runs
            .iter()
            .filter(|r| r.context.key == key && r.info.state == "running")
            .count();
        let reserved = state.code_run_reservations.get(&key).copied().unwrap_or(0);
        if running + reserved >= RUNNING_CODE_LIMIT {
            return Err(Error::new(
                ErrorKind::CodeLimitReached,
                format!(
                    "{RUNNING_CODE_LIMIT} code runs are already active; wait for one to finish or cancel one"
                ),
            ));
        }
        *state.code_run_reservations.entry(key.clone()).or_default() += 1;
        Ok(Self {
            coord,
            key,
            active: true,
        })
    }

    fn release_locked(&mut self, state: &mut CoordinatorState) {
        if self.active {
            self.active = false;
            if let Some(count) = state.code_run_reservations.get_mut(&self.key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.code_run_reservations.remove(&self.key);
                }
            }
        }
    }
}

impl Drop for CodeRunReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.coord.state.lock().unwrap();
            self.release_locked(&mut state);
        }
    }
}

fn passes_transient(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionLost
            | ErrorKind::ExecTimeout
            | ErrorKind::Parse
            | ErrorKind::Http
            | ErrorKind::Io
            | ErrorKind::SshBusy
    )
}

fn default_output_file(exec_id: &str) -> String {
    format!("{VM_BASE}/code/{exec_id}/{CODE_OUTPUT}")
}

impl ColabCoordinator {
    pub(super) fn restore_code_runs(&self) {
        let mut state = self.state.lock().unwrap();
        let restored = state
            .real_ledger
            .code_runs
            .iter()
            .filter_map(|persisted| {
                if !valid_endpoint(&persisted.endpoint)
                    || validate_exec_id(&persisted.exec_id).is_err()
                    || validate_session_name(&persisted.session).is_err()
                    || state
                        .code_runs
                        .iter()
                        .any(|run| run.info.exec_id == persisted.exec_id)
                {
                    return None;
                }
                let language = CodeLanguage::parse(&persisted.language)?;
                let key = AccountKey {
                    mode: BackendMode::Real,
                    id: persisted.account_id.clone(),
                };
                let context = self.context(&state, key)?;
                let cancel = CancelToken::new();
                if persisted.cancel_requested {
                    cancel.cancel();
                }
                let hint = if persisted.cancel_requested {
                    "Cancellation pending after restart; reattaching to stop remote process…"
                } else {
                    "Reattaching to remote code run…"
                };
                Some(ManagedCodeRun {
                    context,
                    info: CodeRunInfo {
                        exec_id: persisted.exec_id.clone(),
                        session: persisted.session.clone(),
                        endpoint: Some(persisted.endpoint.clone()),
                        language,
                        code_bytes: persisted.code_bytes,
                        state: "running".into(),
                        output_file: persisted.output_file.clone(),
                        output: String::new(),
                        output_skipped_bytes: 0,
                        exit_code: None,
                        started_at_secs: persisted.started_at_secs,
                        ended_at_secs: None,
                        error: Some(hint.into()),
                    },
                    cancel,
                    worker_active: false,
                    needs_recovery_check: true,
                    output_offset: 0,
                })
            })
            .collect::<Vec<_>>();
        if !restored.is_empty() {
            state.code_runs.make_mut().extend(restored);
        }
    }

    pub(super) fn check_recovered_code_runs(
        self: &Arc<Self>,
        ctx: &AccountContext,
        negative_eligible: &BTreeSet<String>,
    ) {
        let candidates = {
            let state = self.state.lock().unwrap();
            let Some(sample) = state.samples.get(&ctx.key) else {
                return;
            };
            state
                .code_runs
                .iter()
                .filter(|run| {
                    run.context.key == ctx.key
                        && run.needs_recovery_check
                        && !run.worker_active
                        && run.info.state == "running"
                })
                .map(|run| {
                    let live = run
                        .info
                        .endpoint
                        .as_ref()
                        .is_some_and(|ep| sample.live.iter().any(|row| &row.endpoint == ep));
                    (run.info.exec_id.clone(), live)
                })
                .collect::<Vec<_>>()
        };

        for (exec_id, endpoint_live) in candidates {
            if self.shutdown.is_cancelled() {
                break;
            }
            if !endpoint_live {
                // Never delete a run using a negative sample taken before that run existed.
                if !negative_eligible.contains(&exec_id) {
                    continue;
                }
                let lease = match self.try_claim_code_run_lease(ctx.key.mode, &exec_id) {
                    Ok(LeaseClaim::Acquired(lease)) => lease,
                    Ok(LeaseClaim::Busy) | Err(_) => continue,
                };
                let claimed = {
                    let mut state = self.state.lock().unwrap();
                    state
                        .code_runs
                        .make_mut()
                        .iter_mut()
                        .find(|r| {
                            r.info.exec_id == exec_id
                                && r.info.state == "running"
                                && !r.worker_active
                                && r.needs_recovery_check
                        })
                        .map(|r| {
                            r.worker_active = true;
                            r.needs_recovery_check = false;
                            r.cancel.is_cancelled()
                        })
                };
                if let Some(was_cancelled) = claimed {
                    let final_state = if was_cancelled { "cancelled" } else { "failed" };
                    self.finish_code_run(
                        ctx.key.mode,
                        &exec_id,
                        final_state,
                        None,
                        Some("Runtime is no longer active".into()),
                        lease,
                    );
                }
                continue;
            }

            let lease = match self.try_claim_code_run_lease(ctx.key.mode, &exec_id) {
                Ok(LeaseClaim::Acquired(lease)) => lease,
                Ok(LeaseClaim::Busy) | Err(_) => continue,
            };
            let claimed = {
                let mut state = self.state.lock().unwrap();
                state
                    .code_runs
                    .make_mut()
                    .iter_mut()
                    .find(|r| {
                        r.info.exec_id == exec_id
                            && r.info.state == "running"
                            && !r.worker_active
                            && r.needs_recovery_check
                    })
                    .map(|r| {
                        r.worker_active = true;
                        r.needs_recovery_check = false;
                        (
                            r.context.clone(),
                            r.info.session.clone(),
                            r.info.endpoint.clone(),
                            r.cancel.clone(),
                        )
                    })
            };
            let Some((run_ctx, session, endpoint, cancel)) = claimed else {
                continue;
            };
            let coord = self.clone();
            let id = exec_id.clone();
            let spawn_res = thread::Builder::new()
                .name(format!("colab-recover-{id}"))
                .spawn(move || {
                    coord.follow_code_worker(run_ctx, session, endpoint, id, cancel, lease);
                });
            if let Err(err) = spawn_res {
                self.suspend_code_run(
                    &exec_id,
                    format!(
                        "Recovery worker could not start ({err}); will retry on next refresh or cancel_exec."
                    ),
                    None,
                );
            }
        }
    }

    fn recover_suspended_code_run(self: &Arc<Self>, ctx: &AccountContext, exec_id: &str) -> bool {
        let endpoint = {
            let state = self.state.lock().unwrap();
            let Some(run) = state.code_runs.iter().find(|r| r.info.exec_id == exec_id) else {
                return false;
            };
            if run.info.state != "running" || run.worker_active {
                return true;
            }
            run.info.endpoint.clone()
        };
        let Ok(live) = ctx
            .backend
            .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &self.shutdown)
        else {
            return false;
        };
        let endpoint_live = endpoint
            .as_ref()
            .is_some_and(|ep| live.iter().any(|row| &row.endpoint == ep));
        let lease = match self.try_claim_code_run_lease(ctx.key.mode, exec_id) {
            Ok(LeaseClaim::Acquired(lease)) => lease,
            Ok(LeaseClaim::Busy) | Err(_) => return false,
        };
        if !endpoint_live {
            let claimed = {
                let mut state = self.state.lock().unwrap();
                state
                    .code_runs
                    .make_mut()
                    .iter_mut()
                    .find(|r| {
                        r.info.exec_id == exec_id && r.info.state == "running" && !r.worker_active
                    })
                    .map(|r| {
                        r.worker_active = true;
                        r.needs_recovery_check = false;
                        r.cancel.is_cancelled()
                    })
            };
            if let Some(was_cancelled) = claimed {
                let final_state = if was_cancelled { "cancelled" } else { "failed" };
                self.finish_code_run(
                    ctx.key.mode,
                    exec_id,
                    final_state,
                    None,
                    Some("Runtime is no longer active".into()),
                    lease,
                );
                return true;
            }
            return false;
        }
        let claimed = {
            let mut state = self.state.lock().unwrap();
            state
                .code_runs
                .make_mut()
                .iter_mut()
                .find(|r| {
                    r.info.exec_id == exec_id && r.info.state == "running" && !r.worker_active
                })
                .map(|r| {
                    r.worker_active = true;
                    r.needs_recovery_check = false;
                    (
                        r.context.clone(),
                        r.info.session.clone(),
                        r.info.endpoint.clone(),
                        r.cancel.clone(),
                    )
                })
        };
        let Some((run_ctx, session, endpoint, cancel)) = claimed else {
            return false;
        };
        let coord = self.clone();
        let id = exec_id.to_owned();
        let spawn_res = thread::Builder::new()
            .name(format!("colab-recover-{id}"))
            .spawn(move || {
                coord.follow_code_worker(run_ctx, session, endpoint, id, cancel, lease);
            });
        if let Err(err) = spawn_res {
            self.suspend_code_run(
                exec_id,
                format!(
                    "Recovery worker could not start ({err}); will retry on next refresh or cancel_exec."
                ),
                None,
            );
            return false;
        }
        true
    }

    /// Wait for a detached code run to reach a terminal state, performing bounded
    /// recovery without relaunching the payload if the monitoring worker suspends.
    pub fn wait_for_code_exec(
        self: &Arc<Self>,
        exec_id: &str,
        timeout: Duration,
    ) -> Result<CodeRunInfo> {
        let deadline = Instant::now() + timeout;
        let mut recovery_attempts = 0u32;
        loop {
            if self.shutdown.is_cancelled() {
                return Err(Error::new(
                    ErrorKind::Cancelled,
                    format!("cancelled waiting for detached code run {exec_id}"),
                ));
            }
            let snapshot = {
                let state = self.state.lock().unwrap();
                state
                    .code_runs
                    .iter()
                    .find(|r| r.info.exec_id == exec_id)
                    .map(|r| (r.context.clone(), r.info.clone(), r.worker_active))
            };
            let Some((run_ctx, info, worker_active)) = snapshot else {
                return Err(Error::invalid(
                    "exec_id",
                    format!("code run {exec_id} not found"),
                ));
            };
            if info.state != "running" {
                if info.state == "succeeded" {
                    return Ok(info);
                }
                return Err(Error::new(
                    ErrorKind::CodeFailed,
                    info.error.unwrap_or_else(|| {
                        format!("code run {exec_id} ended with state {}", info.state)
                    }),
                ));
            }
            if !worker_active {
                if recovery_attempts >= MAX_WAIT_RECOVERIES {
                    let detail = info
                        .error
                        .as_deref()
                        .unwrap_or("monitoring worker suspended");
                    return Err(Error::new(
                        ErrorKind::ConnectionLost,
                        format!(
                            "detached code run {exec_id} is still tracked as running on the VM, but monitoring suspended after {MAX_WAIT_RECOVERIES} recovery attempt(s) ({detail}); check status with get_exec or stop it with cancel_exec"
                        ),
                    ));
                }
                recovery_attempts += 1;
                if !self.recover_suspended_code_run(&run_ctx, exec_id) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(Error::new(
                            ErrorKind::ExecTimeout,
                            format!("timed out waiting for detached code run {exec_id}"),
                        ));
                    }
                    let _ = wait_for(&self.shutdown, CODE_POLL_WAIT.min(remaining));
                }
                continue;
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::ExecTimeout,
                    format!("timed out waiting for detached code run {exec_id}"),
                ));
            }
            thread::sleep(WAIT_POLL_INTERVAL);
        }
    }

    pub(crate) fn preview_code_exec_in(
        &self,
        ctx: &AccountContext,
        session: &str,
        language: CodeLanguage,
        code: &str,
    ) -> Result<Value> {
        validate_code_payload(code)?;
        let live = self.live_named_session(ctx, session, &self.shutdown)?;
        Ok(json!({
            "preview": true,
            "action": "exec",
            "account_id": ctx.key.id,
            "session": session,
            "endpoint": live.endpoint,
            "hardware": live.hardware,
            "region": live.region,
            "language": language,
            "code_bytes": code.len(),
            "working_dir": CODE_WORKDIR,
        }))
    }

    pub fn list_code_execs(&self) -> Vec<CodeRunInfo> {
        let state = self.state.lock().unwrap();
        let key = state.active_key();
        state
            .code_runs
            .iter()
            .filter(|r| r.context.key == key)
            .map(|r| r.info.clone())
            .collect()
    }

    pub fn get_code_exec(&self, exec_id: &str) -> Option<CodeRunInfo> {
        let state = self.state.lock().unwrap();
        let key = state.active_key();
        state
            .code_runs
            .iter()
            .find(|r| r.context.key == key && r.info.exec_id == exec_id)
            .map(|r| r.info.clone())
    }

    pub(crate) fn start_code_exec_in(
        self: &Arc<Self>,
        ctx: AccountContext,
        session: &str,
        language: CodeLanguage,
        code: String,
    ) -> Result<CodeRunInfo> {
        validate_code_payload(&code)?;
        {
            let state = self.state.lock().unwrap();
            let running_count = state
                .code_runs
                .iter()
                .filter(|r| r.context.key == ctx.key && r.info.state == "running")
                .count();
            let reserved_count = state
                .code_run_reservations
                .get(&ctx.key)
                .copied()
                .unwrap_or(0);
            if running_count + reserved_count >= RUNNING_CODE_LIMIT {
                return Err(Error::new(
                    ErrorKind::CodeLimitReached,
                    format!(
                        "{RUNNING_CODE_LIMIT} code runs are already active; wait for one to finish or cancel one"
                    ),
                ));
            }
        }
        let live = self.live_named_session(&ctx, session, &self.shutdown)?;
        let mut reservation = CodeRunReservation::acquire(self, ctx.key.clone())?;
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let exec_id = format!("exec-{}-{}-{seq}", std::process::id(), now_millis());
        let info = CodeRunInfo {
            exec_id: exec_id.clone(),
            session: session.to_owned(),
            endpoint: Some(live.endpoint.clone()),
            language,
            code_bytes: code.len(),
            state: "running".into(),
            output_file: None,
            output: String::new(),
            output_skipped_bytes: 0,
            exit_code: None,
            started_at_secs: now_secs(),
            ended_at_secs: None,
            error: None,
        };
        let cancel = CancelToken::new();
        let managed = ManagedCodeRun {
            context: ctx.clone(),
            info: info.clone(),
            cancel: cancel.clone(),
            worker_active: true,
            needs_recovery_check: false,
            output_offset: 0,
        };
        let lease = match self.try_claim_code_run_lease(ctx.key.mode, &exec_id)? {
            LeaseClaim::Acquired(lease) => lease,
            LeaseClaim::Busy => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("code execution lease for {exec_id} is already held"),
                ));
            }
        };
        if let Err(err) = self.record_code_run_ledger(&ctx, &info, &live.endpoint) {
            drop(lease);
            if ctx.key.mode == BackendMode::Real {
                let _ = self.ledger_store.prune_code_run_claims();
            }
            return Err(err);
        }
        {
            let mut state = self.state.lock().unwrap();
            reservation.release_locked(&mut state);
            let list = state.code_runs.make_mut();
            list.retain(|r| r.context.key != ctx.key || r.info.state == "running");
            while list.len() >= 20 {
                if let Some(pos) = list.iter().position(|r| r.info.state != "running") {
                    list.remove(pos);
                } else {
                    break;
                }
            }
            list.push(managed);
        }
        self.publish();

        let coord = self.clone();
        let endpoint = live.endpoint;
        let session_owned = session.to_owned();
        let id = exec_id.clone();
        let mode = ctx.key.mode;
        let spawn = thread::Builder::new()
            .name(format!("colab-{exec_id}"))
            .spawn(move || {
                coord.run_code_worker(
                    ctx,
                    session_owned,
                    endpoint,
                    id,
                    language,
                    code,
                    cancel,
                    lease,
                );
            });
        if let Err(err) = spawn {
            self.finish_code_run(
                mode,
                &exec_id,
                "failed",
                None,
                Some(format!("Code execution worker could not start: {err}")),
                None,
            );
            return Err(err.into());
        }
        Ok(info)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_code_worker(
        self: &Arc<Self>,
        ctx: AccountContext,
        session: String,
        endpoint: String,
        exec_id: String,
        language: CodeLanguage,
        code: String,
        cancel: CancelToken,
        lease: Option<CodeRunLease>,
    ) {
        let secrets = self.code_exec_secrets();

        if ctx.backend.is_mock() {
            let output_file = default_output_file(&exec_id);
            self.update_code_run(&exec_id, |r| {
                r.info.output_file = Some(output_file.clone());
            });
            if wait_for(&cancel, Duration::from_millis(80)).is_err() {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "cancelled",
                    None,
                    Some("Cancelled".into()),
                    lease,
                );
                return;
            }
            let simulated = format!(
                "[demo {}] executed {} bytes in {CODE_WORKDIR} on {session}\n",
                language.as_str(),
                code.len()
            );
            let exit_code = if code.contains("exit 1") || code.contains("sys.exit(1)") {
                1
            } else {
                0
            };
            self.update_code_run(&exec_id, |r| {
                r.info.output = redact_secrets(&simulated, &secrets);
                r.info.exit_code = Some(exit_code);
            });
            if exit_code == 0 {
                self.finish_code_run(ctx.key.mode, &exec_id, "succeeded", Some(0), None, lease);
            } else {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "failed",
                    Some(exit_code),
                    Some(format!("Process exited with code {exit_code}")),
                    lease,
                );
            }
            return;
        }

        let pin = match self.pin_named_state(&ctx, &session, &endpoint) {
            Ok(p) => p,
            Err(err) => {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "failed",
                    None,
                    Some(err.message),
                    lease,
                );
                return;
            }
        };
        let state_file = pinned_file(&ctx, pin.as_ref());
        let initial_poll = match launch_code_detached(
            ctx.backend.as_ref(),
            &ctx.key.id,
            ctx.auth,
            &state_file,
            &session,
            &exec_id,
            language,
            &code,
            &cancel,
        ) {
            Ok(launch) => {
                let output_file = format!("{}/{CODE_OUTPUT}", launch.dir);
                self.record_code_run_output_file(ctx.key.mode, &exec_id, &output_file);
                None
            }
            Err(err)
                if err.kind == ErrorKind::InvalidInput || err.kind == ErrorKind::SessionGone =>
            {
                let st = if err.kind == ErrorKind::SessionGone && cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                self.finish_code_run(ctx.key.mode, &exec_id, st, None, Some(err.message), lease);
                return;
            }
            Err(err) => {
                if self.shutdown.is_cancelled() {
                    self.suspend_code_run(
                        &exec_id,
                        "Coordinator shutting down; launch status unconfirmed and tracked in ledger."
                            .into(),
                        lease,
                    );
                    return;
                }
                match poll_code_run(
                    ctx.backend.as_ref(),
                    &ctx.key.id,
                    ctx.auth,
                    &state_file,
                    &session,
                    &exec_id,
                    0,
                    &secrets,
                    &self.shutdown,
                ) {
                    Ok(poll) if poll.missing => {
                        let (st, msg) = if cancel.is_cancelled() && err.kind == ErrorKind::Cancelled
                        {
                            ("cancelled", "Cancelled before remote launch".to_owned())
                        } else {
                            ("failed", err.message)
                        };
                        self.finish_code_run(ctx.key.mode, &exec_id, st, None, Some(msg), lease);
                        return;
                    }
                    Ok(poll) => {
                        let output_file = default_output_file(&exec_id);
                        self.record_code_run_output_file(ctx.key.mode, &exec_id, &output_file);
                        Some(poll)
                    }
                    Err(probe_err) if probe_err.kind == ErrorKind::SessionGone => {
                        let st = if cancel.is_cancelled() {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        self.finish_code_run(
                            ctx.key.mode,
                            &exec_id,
                            st,
                            None,
                            Some("Runtime stopped".into()),
                            lease,
                        );
                        return;
                    }
                    Err(probe_err) => {
                        self.suspend_code_run(
                            &exec_id,
                            format!(
                                "Launch status unconfirmed ({}; probe: {}); run remains active — refresh to reconcile or call cancel_exec to stop any remote process.",
                                err.message, probe_err.message
                            ),
                            lease,
                        );
                        return;
                    }
                }
            }
        };

        self.poll_code_loop(
            &ctx,
            &session,
            &state_file,
            &exec_id,
            &cancel,
            &secrets,
            initial_poll,
            lease,
        );
    }

    fn follow_code_worker(
        self: &Arc<Self>,
        ctx: AccountContext,
        session: String,
        endpoint: Option<String>,
        exec_id: String,
        cancel: CancelToken,
        lease: Option<CodeRunLease>,
    ) {
        if ctx.backend.is_mock() {
            if cancel.is_cancelled() {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "cancelled",
                    None,
                    Some("Cancelled by user".into()),
                    lease,
                );
            } else {
                self.finish_code_run(ctx.key.mode, &exec_id, "succeeded", Some(0), None, lease);
            }
            return;
        }

        let Some(endpoint) = endpoint else {
            let st = if cancel.is_cancelled() {
                "cancelled"
            } else {
                "failed"
            };
            self.finish_code_run(
                ctx.key.mode,
                &exec_id,
                st,
                None,
                Some("Code run endpoint is unknown".into()),
                lease,
            );
            return;
        };

        let pin = match self.pin_named_state(&ctx, &session, &endpoint) {
            Ok(p) => p,
            Err(err) => {
                let confirmed_gone = ctx
                    .backend
                    .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &self.shutdown)
                    .is_ok_and(|live| live.iter().all(|s| s.endpoint != endpoint));
                if confirmed_gone {
                    let st = if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    self.finish_code_run(
                        ctx.key.mode,
                        &exec_id,
                        st,
                        None,
                        Some("Runtime stopped".into()),
                        lease,
                    );
                } else {
                    self.suspend_code_run(
                        &exec_id,
                        format!(
                            "Could not reattach to runtime ({}); run remains active — refresh to reconnect or call cancel_exec again.",
                            err.message
                        ),
                        lease,
                    );
                }
                return;
            }
        };
        let state_file = pinned_file(&ctx, pin.as_ref());
        let secrets = self.code_exec_secrets();
        self.poll_code_loop(
            &ctx,
            &session,
            &state_file,
            &exec_id,
            &cancel,
            &secrets,
            None,
            lease,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_code_loop(
        &self,
        ctx: &AccountContext,
        session: &str,
        state_file: &Path,
        exec_id: &str,
        cancel: &CancelToken,
        secrets: &[String],
        initial_poll: Option<CodePoll>,
        lease: Option<CodeRunLease>,
    ) {
        let (mut output_buf, mut skipped_total, mut offset, mut has_output_file) = {
            let state = self.state.lock().unwrap();
            state
                .code_runs
                .iter()
                .find(|r| r.info.exec_id == exec_id)
                .map(|r| {
                    (
                        r.info.output.clone(),
                        r.info.output_skipped_bytes,
                        r.output_offset,
                        r.info.output_file.is_some(),
                    )
                })
                .unwrap_or_else(|| (String::new(), 0, 0, false))
        };
        let mut failed_asks = 0u32;
        let mut reads_at_once = 0u32;
        let mut stop_sent = false;
        let mut stop_attempts = 0u32;
        let mut stop_signalled = false;
        let mut pending_poll = initial_poll;

        loop {
            if self.shutdown.is_cancelled() {
                self.suspend_code_run(
                    exec_id,
                    "Coordinator shutting down; remote run remains tracked in ledger.".into(),
                    lease,
                );
                return;
            }

            let mut stop_exhausted_msg: Option<String> = None;
            if cancel.is_cancelled()
                && !stop_sent
                && reads_at_once == 0
                && pending_poll.as_ref().is_none_or(|p| p.running)
            {
                match cancel_code_run(
                    ctx.backend.as_ref(),
                    &ctx.key.id,
                    ctx.auth,
                    state_file,
                    session,
                    exec_id,
                ) {
                    Ok(true) => {
                        stop_sent = true;
                        stop_signalled = true;
                        stop_attempts = 0;
                        pending_poll = None;
                    }
                    Ok(false) => {
                        stop_attempts += 1;
                        pending_poll = None;
                        if stop_attempts >= FAILED_ASKS {
                            stop_exhausted_msg = Some(
                                "Remote process group did not stop after cancellation; refresh to reconnect or call cancel_exec again."
                                    .into(),
                            );
                        }
                    }
                    Err(err) if err.kind == ErrorKind::SessionGone => {
                        self.finish_code_run(
                            ctx.key.mode,
                            exec_id,
                            "cancelled",
                            None,
                            Some("Runtime stopped".into()),
                            lease,
                        );
                        return;
                    }
                    Err(err) => {
                        if self.shutdown.is_cancelled() {
                            self.suspend_code_run(
                                exec_id,
                                "Coordinator shutting down; remote run remains tracked in ledger."
                                    .into(),
                                lease,
                            );
                            return;
                        }
                        stop_attempts += 1;
                        pending_poll = None;
                        let msg = format!(
                            "Could not confirm remote cancellation ({}); run remains active — refresh to reconnect or call cancel_exec again.",
                            err.message
                        );
                        if passes_transient(err.kind) {
                            if stop_attempts >= FAILED_ASKS {
                                stop_exhausted_msg = Some(msg);
                            }
                            // Fall through to poll_code_run so a process that already exited
                            // while cancel timed out is finalized immediately.
                        } else {
                            self.suspend_code_run(exec_id, msg, lease);
                            return;
                        }
                    }
                }
            }

            let poll: CodePoll = if let Some(poll) = pending_poll.take() {
                failed_asks = 0;
                poll
            } else {
                let poll_res = poll_code_run(
                    ctx.backend.as_ref(),
                    &ctx.key.id,
                    ctx.auth,
                    state_file,
                    session,
                    exec_id,
                    offset,
                    secrets,
                    &self.shutdown,
                );
                match poll_res {
                    Ok(p) => {
                        failed_asks = 0;
                        p
                    }
                    Err(err) => {
                        if self.shutdown.is_cancelled() {
                            self.suspend_code_run(
                                exec_id,
                                "Coordinator shutting down; remote run remains tracked in ledger."
                                    .into(),
                                lease,
                            );
                            return;
                        }
                        if err.kind == ErrorKind::SessionGone {
                            let st = if cancel.is_cancelled() {
                                "cancelled"
                            } else {
                                "failed"
                            };
                            self.finish_code_run(
                                ctx.key.mode,
                                exec_id,
                                st,
                                None,
                                Some("Runtime stopped".into()),
                                lease,
                            );
                            return;
                        }
                        if let Some(msg) = stop_exhausted_msg {
                            self.suspend_code_run(exec_id, msg, lease);
                            return;
                        }
                        failed_asks += 1;
                        if passes_transient(err.kind) && failed_asks < FAILED_ASKS {
                            let wait_token = if cancel.is_cancelled() {
                                &self.shutdown
                            } else {
                                cancel
                            };
                            let _ = wait_for(wait_token, CODE_POLL_WAIT);
                            continue;
                        }
                        self.suspend_code_run(
                            exec_id,
                            format!(
                                "Status poll lost contact ({}); run remains active — refresh to reconnect or call cancel_exec to stop the remote process.",
                                err.message
                            ),
                            lease,
                        );
                        return;
                    }
                }
            };

            if poll.missing {
                let (st, msg) = if cancel.is_cancelled() || stop_signalled {
                    ("cancelled", "Remote code run not found on VM")
                } else {
                    ("failed", "Remote code run metadata is missing on the VM")
                };
                self.finish_code_run(ctx.key.mode, exec_id, st, None, Some(msg.into()), lease);
                return;
            }

            if !has_output_file {
                let output_file = default_output_file(exec_id);
                self.record_code_run_output_file(ctx.key.mode, exec_id, &output_file);
                has_output_file = true;
            }

            append_bounded_output(&mut output_buf, &mut skipped_total, &mut offset, &poll);
            self.update_code_run(exec_id, |r| {
                r.info.output = output_buf.clone();
                r.info.output_skipped_bytes = skipped_total;
                r.output_offset = offset;
                r.info.exit_code = poll.exit_code;
                if r.info.state == "running" {
                    r.info.error = None;
                }
            });

            if poll.running {
                if let Some(msg) = stop_exhausted_msg {
                    self.suspend_code_run(exec_id, msg, lease);
                    return;
                }
                let more = poll.offset < poll.size && reads_at_once < READS_AT_ONCE;
                if more {
                    reads_at_once += 1;
                    continue;
                }
                reads_at_once = 0;
                if !cancel.is_cancelled() {
                    let _ = wait_for(cancel, CODE_POLL_WAIT);
                } else if wait_for(&self.shutdown, CODE_POLL_WAIT).is_err() {
                    self.suspend_code_run(
                        exec_id,
                        "Coordinator shutting down; remote run remains tracked in ledger.".into(),
                        lease,
                    );
                    return;
                }
                continue;
            }

            let more = poll.offset < poll.size && reads_at_once < READS_AT_ONCE;
            if more {
                reads_at_once += 1;
                continue;
            }

            if stop_signalled || cancel.is_cancelled() {
                self.finish_code_run(
                    ctx.key.mode,
                    exec_id,
                    "cancelled",
                    poll.exit_code,
                    Some("Cancelled by user".into()),
                    lease,
                );
            } else {
                match poll.exit_code {
                    Some(0) => self.finish_code_run(
                        ctx.key.mode,
                        exec_id,
                        "succeeded",
                        Some(0),
                        None,
                        lease,
                    ),
                    Some(code) => self.finish_code_run(
                        ctx.key.mode,
                        exec_id,
                        "failed",
                        Some(code),
                        Some(format!("Process exited with code {code}")),
                        lease,
                    ),
                    None => self.finish_code_run(
                        ctx.key.mode,
                        exec_id,
                        "failed",
                        None,
                        Some("Process ended without writing an exit code".into()),
                        lease,
                    ),
                }
            }
            return;
        }
    }

    pub fn cancel_code_exec_checked(
        self: &Arc<Self>,
        exec_id: &str,
        mode: Option<BackendMode>,
        account: Option<&str>,
    ) -> Result<bool> {
        validate_exec_id(exec_id)?;
        let run_mode = {
            let state = self.state.lock().unwrap();
            let active = state.active_key();
            verify_backend_mode(mode, active.mode)?;
            let expected_mode = Some(mode.unwrap_or(active.mode));
            let expected_account = Some(account.unwrap_or(&active.id));
            let found = state
                .code_runs
                .iter()
                .find(|r| r.info.exec_id == exec_id)
                .map(|r| (r.context.key.clone(), r.info.state.clone()));
            let Some((run_key, run_state)) = found else {
                return Ok(false);
            };
            verify_target_account(expected_mode, expected_account, &run_key)?;
            if run_state != "running" {
                return Ok(false);
            }
            run_key.mode
        };
        // Persist durable cancellation intent BEFORE mutating in-memory cancel state
        // or acknowledging cancellation so ledger failures remain cleanly retryable.
        let persisted = self.update_code_run_ledger(run_mode, exec_id, |entry| {
            entry.cancel_requested = true;
        })?;
        if !persisted {
            return Ok(false);
        }
        let need_worker = {
            let mut state = self.state.lock().unwrap();
            let Some(run) = state
                .code_runs
                .make_mut()
                .iter_mut()
                .find(|r| r.info.exec_id == exec_id)
            else {
                return Ok(false);
            };
            if run.info.state != "running" {
                return Ok(false);
            }
            run.cancel.cancel();
            (!run.worker_active).then(|| run.context.clone())
        };
        if let Some(run_ctx) = need_worker {
            match self.try_claim_code_run_lease(run_ctx.key.mode, exec_id) {
                Ok(LeaseClaim::Acquired(lease)) => {
                    let claimed = {
                        let mut state = self.state.lock().unwrap();
                        state
                            .code_runs
                            .make_mut()
                            .iter_mut()
                            .find(|r| {
                                r.info.exec_id == exec_id
                                    && r.info.state == "running"
                                    && !r.worker_active
                            })
                            .map(|run| {
                                run.worker_active = true;
                                run.needs_recovery_check = false;
                                run.info.error = Some("Stopping remote process…".into());
                                (
                                    run.context.clone(),
                                    run.info.session.clone(),
                                    run.info.endpoint.clone(),
                                    run.cancel.clone(),
                                )
                            })
                    };
                    self.publish();
                    if let Some((ctx, session, endpoint, cancel)) = claimed {
                        let coord = self.clone();
                        let id = exec_id.to_owned();
                        let spawn_res = thread::Builder::new()
                            .name(format!("colab-cancel-{id}"))
                            .spawn(move || {
                                coord.follow_code_worker(ctx, session, endpoint, id, cancel, lease);
                            });
                        if let Err(err) = spawn_res {
                            self.suspend_code_run(
                                exec_id,
                                format!(
                                    "Cancel worker could not start ({err}); retry cancel_exec or refresh."
                                ),
                                None,
                            );
                        }
                    }
                }
                Ok(LeaseClaim::Busy) => {
                    self.update_code_run(exec_id, |r| {
                        if r.info.state == "running" {
                            r.needs_recovery_check = true;
                            r.info.error = Some(
                                "Cancellation persisted; another active owner holds this run's lease."
                                    .into(),
                            );
                        }
                    });
                }
                Err(err) => {
                    self.update_code_run(exec_id, |r| {
                        if r.info.state == "running" {
                            r.needs_recovery_check = true;
                            r.info.error = Some(format!(
                                "Cancellation persisted; could not acquire run lease ({err})."
                            ));
                        }
                    });
                }
            }
        } else {
            self.publish();
        }
        Ok(true)
    }

    fn try_claim_code_run_lease(&self, mode: BackendMode, exec_id: &str) -> Result<LeaseClaim> {
        if mode != BackendMode::Real {
            return Ok(LeaseClaim::Acquired(None));
        }
        match self.ledger_store.try_claim_code_run(exec_id)? {
            Some(lease) => Ok(LeaseClaim::Acquired(Some(lease))),
            None => Ok(LeaseClaim::Busy),
        }
    }

    fn code_exec_secrets(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .hf_token
            .clone()
            .into_iter()
            .collect()
    }

    fn record_code_run_ledger(
        &self,
        ctx: &AccountContext,
        info: &CodeRunInfo,
        endpoint: &str,
    ) -> Result<()> {
        if ctx.key.mode != BackendMode::Real {
            return Ok(());
        }
        let persisted = PersistedCodeRun {
            exec_id: info.exec_id.clone(),
            account_id: ctx.key.id.clone(),
            session: info.session.clone(),
            endpoint: endpoint.to_owned(),
            language: info.language.as_str().to_owned(),
            code_bytes: info.code_bytes,
            started_at_secs: info.started_at_secs,
            output_file: info.output_file.clone(),
            cancel_requested: false,
        };
        self.update_ledger(ctx.key.mode, |ledger| {
            ledger.code_runs.retain(|r| r.exec_id != persisted.exec_id);
            ledger.code_runs.push(persisted);
            Ok(())
        })
    }

    fn update_code_run_ledger(
        &self,
        mode: BackendMode,
        exec_id: &str,
        f: impl FnOnce(&mut PersistedCodeRun),
    ) -> Result<bool> {
        if mode != BackendMode::Real {
            return Ok(true);
        }
        self.update_ledger(mode, |ledger| {
            if let Some(entry) = ledger.code_runs.iter_mut().find(|r| r.exec_id == exec_id) {
                f(entry);
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    fn remove_code_run_ledger(&self, mode: BackendMode, exec_id: &str) {
        if mode != BackendMode::Real {
            return;
        }
        let _ = self.update_ledger(mode, |ledger| {
            ledger.code_runs.retain(|r| r.exec_id != exec_id);
            Ok(())
        });
    }

    fn record_code_run_output_file(&self, mode: BackendMode, exec_id: &str, output_file: &str) {
        let _ = self.update_code_run_ledger(mode, exec_id, |entry| {
            entry.output_file = Some(output_file.to_owned());
        });
        self.update_code_run(exec_id, |r| {
            r.info.output_file = Some(output_file.to_owned());
        });
    }

    fn suspend_code_run(&self, exec_id: &str, hint: String, lease: Option<CodeRunLease>) {
        // Release the cross-process lease before marking `worker_active = false`,
        // so any concurrent recovery or cancel caller that observes `!worker_active`
        // can immediately claim the lease without racing the exiting worker thread.
        drop(lease);
        self.update_code_run(exec_id, |r| {
            r.worker_active = false;
            if r.info.state == "running" {
                r.needs_recovery_check = true;
                r.info.error = Some(hint);
            }
        });
    }

    fn update_code_run(&self, exec_id: &str, f: impl FnOnce(&mut ManagedCodeRun)) {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(run) = state
                .code_runs
                .make_mut()
                .iter_mut()
                .find(|r| r.info.exec_id == exec_id)
            {
                f(run);
            }
        }
        self.publish();
    }

    fn finish_code_run(
        &self,
        mode: BackendMode,
        exec_id: &str,
        final_state: &str,
        exit_code: Option<i32>,
        error: Option<String>,
        lease: Option<CodeRunLease>,
    ) {
        self.remove_code_run_ledger(mode, exec_id);
        self.update_code_run(exec_id, |r| {
            r.worker_active = false;
            r.needs_recovery_check = false;
            r.info.state = final_state.into();
            if exit_code.is_some() {
                r.info.exit_code = exit_code;
            }
            r.info.ended_at_secs = Some(now_secs());
            r.info.error = error;
        });
        drop(lease);
        if mode == BackendMode::Real {
            let _ = self.ledger_store.prune_code_run_claims();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::ADC_ACCOUNT_ID;
    use crate::cli::{
        ColabBackend, EnvironmentCheck, ExecOutput, HardwareProbe, ServerSession, StopOutcome,
        UsageReading,
    };
    use crate::host::Host;
    use crate::settings::{Accelerator, AuthMode};
    use crate::util::{write_atomic_private, PrivateDir};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ExecCallKind {
        Launch,
        Poll,
        Cancel,
    }

    type SessionsHook = Box<dyn FnMut() + Send>;

    struct ScriptedBackend {
        live: Mutex<Vec<ServerSession>>,
        replies: Mutex<VecDeque<Result<ExecOutput>>>,
        calls: Mutex<Vec<ExecCallKind>>,
        on_sessions: Mutex<Option<SessionsHook>>,
    }

    impl ScriptedBackend {
        fn new(live: Vec<ServerSession>, replies: Vec<Result<ExecOutput>>) -> Arc<Self> {
            Arc::new(Self {
                live: Mutex::new(live),
                replies: Mutex::new(replies.into()),
                calls: Mutex::new(Vec::new()),
                on_sessions: Mutex::new(None),
            })
        }

        fn set_on_sessions(&self, hook: impl FnMut() + Send + 'static) {
            *self.on_sessions.lock().unwrap() = Some(Box::new(hook));
        }

        fn push_reply(&self, reply: Result<ExecOutput>) {
            self.replies.lock().unwrap().push_back(reply);
        }

        fn calls(&self) -> Vec<ExecCallKind> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ColabBackend for ScriptedBackend {
        fn is_mock(&self) -> bool {
            false
        }
        fn check_env(&self, auth: AuthMode) -> EnvironmentCheck {
            EnvironmentCheck {
                colab_found: true,
                colab_path: Some("colab".into()),
                colab_version: Some("0.8.0".into()),
                colab_version_ok: Some(true),
                ssh_key_ready: true,
                adc_file_present: true,
                auth_mode: auth,
                backend: "real".into(),
                unadopted_cli_sessions: 0,
                install_hint: String::new(),
                login_hint: String::new(),
            }
        }
        fn sessions(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &CancelToken,
        ) -> Result<Vec<ServerSession>> {
            if let Some(hook) = self.on_sessions.lock().unwrap().as_mut() {
                hook();
            }
            Ok(self.live.lock().unwrap().clone())
        }
        fn usage(&self, _: &str, _: AuthMode, _: &Path, _: &CancelToken) -> Result<UsageReading> {
            Ok(UsageReading {
                balance_cu: 100.0,
                rate_cu_per_hour: 1.0,
                assignments: 1,
            })
        }
        fn create_session(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: Accelerator,
            _: bool,
            _: &CancelToken,
        ) -> Result<String> {
            unimplemented!()
        }
        fn probe_hardware(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<HardwareProbe> {
            unimplemented!()
        }
        fn stop_session(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<StopOutcome> {
            unimplemented!()
        }
        fn reap_endpoint(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<bool> {
            unimplemented!()
        }
        fn restart_kernel(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<()> {
            unimplemented!()
        }
        fn session_url(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            _: &CancelToken,
        ) -> Result<String> {
            unimplemented!()
        }
        fn exec_code(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &str,
            code: &str,
            _: &[(String, String)],
            _: u32,
            _: &CancelToken,
        ) -> Result<ExecOutput> {
            let kind = if code.contains("start_new_session=True") {
                ExecCallKind::Launch
            } else if code.contains("os.killpg") {
                ExecCallKind::Cancel
            } else {
                ExecCallKind::Poll
            };
            self.calls.lock().unwrap().push(kind);
            self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err(Error::new(
                    ErrorKind::ConnectionLost,
                    "scripted backend exhausted",
                ))
            })
        }
        fn colab_binary(&self) -> Option<PathBuf> {
            None
        }
    }

    fn json_ok(val: Value) -> Result<ExecOutput> {
        Ok(ExecOutput {
            stdout: String::new(),
            stderr: String::new(),
            result: Some(val),
        })
    }

    fn real_ctx(
        coord: &Arc<ColabCoordinator>,
        backend: Arc<dyn ColabBackend>,
        session: &str,
        endpoint: &str,
    ) -> AccountContext {
        let state_file = coord.account_store.cli_state_file(ADC_ACCOUNT_ID);
        write_atomic_private(
            &state_file,
            &serde_json::to_vec(&json!({ session: { "endpoint": endpoint } })).unwrap(),
        )
        .unwrap();
        AccountContext {
            key: AccountKey {
                mode: BackendMode::Real,
                id: ADC_ACCOUNT_ID.into(),
            },
            backend,
            auth: AuthMode::Adc,
            state_file,
            endpoint_hint: None,
            pending_stop: None,
            explicit_endpoint: false,
        }
    }

    fn live_session(name: &str, endpoint: &str) -> ServerSession {
        ServerSession {
            name: Some(name.into()),
            endpoint: endpoint.into(),
            hardware: "G4".into(),
            accelerator: Some(Accelerator::G4),
            shape: "standard".into(),
            variant: "GPU".into(),
            status: Some("RUNNING".into()),
            region: None,
        }
    }

    fn wait_until(cond: impl Fn() -> bool, msg: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cond() {
            assert!(Instant::now() < deadline, "{msg}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn unconfirmed_launch_attaches_without_relaunch_when_vm_has_meta() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-attach").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(
            vec![live_session("c-g4-1", "m-s-ep1")],
            vec![
                Err(Error::new(ErrorKind::ConnectionLost, "drop during launch")),
                json_ok(json!({
                    "found": true,
                    "missing": false,
                    "running": true,
                    "exit_code": null,
                    "output": "step 1\n",
                    "offset": 7,
                    "size": 7,
                    "skipped": 0
                })),
                json_ok(json!({
                    "found": true,
                    "missing": false,
                    "running": false,
                    "exit_code": 0,
                    "output": "done\n",
                    "offset": 12,
                    "size": 12,
                    "skipped": 0
                })),
            ],
        );
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
        let run = coord
            .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Bash, "echo hi".into())
            .unwrap();

        wait_until(
            || {
                coord
                    .get_code_exec(&run.exec_id)
                    .is_some_and(|r| r.state == "succeeded")
            },
            "reconciled run did not succeed",
        );
        let final_run = coord.get_code_exec(&run.exec_id).unwrap();
        assert_eq!(final_run.output, "step 1\ndone\n");
        assert_eq!(final_run.exit_code, Some(0));
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        assert_eq!(
            backend.calls(),
            vec![ExecCallKind::Launch, ExecCallKind::Poll, ExecCallKind::Poll],
            "must never launch a second copy"
        );
        coord.shutdown();
    }

    #[test]
    fn unconfirmed_launch_finalizes_failed_only_when_probe_confirms_missing() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-missing").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(
            vec![live_session("c-g4-1", "m-s-ep1")],
            vec![
                Err(Error::new(ErrorKind::ConnectionLost, "dropped")),
                json_ok(json!({
                    "found": false,
                    "missing": true,
                    "running": false,
                    "exit_code": null,
                    "output": "",
                    "offset": 0,
                    "size": 0,
                    "skipped": 0
                })),
            ],
        );
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
        let run = coord
            .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Python, "print(1)".into())
            .unwrap();

        wait_until(
            || {
                coord
                    .get_code_exec(&run.exec_id)
                    .is_some_and(|r| r.state == "failed")
            },
            "missing launch was not finalized as failed",
        );
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        assert_eq!(
            backend.calls(),
            vec![ExecCallKind::Launch, ExecCallKind::Poll]
        );
        coord.shutdown();
    }

    #[test]
    fn transient_launch_and_poll_loss_keeps_run_recoverable_counted_and_cancellable() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-transient").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        // 1 launch failure + 1 probe failure => suspended running
        let backend = ScriptedBackend::new(
            vec![live_session("c-g4-1", "m-s-ep1")],
            vec![
                Err(Error::new(ErrorKind::ConnectionLost, "launch dropped")),
                Err(Error::new(ErrorKind::ConnectionLost, "probe dropped")),
            ],
        );
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
        let run = coord
            .start_code_exec_in(
                ctx.clone(),
                "c-g4-1",
                CodeLanguage::Bash,
                "sleep 30 &".into(),
            )
            .unwrap();

        wait_until(
            || {
                let state = coord.state.lock().unwrap();
                state
                    .code_runs
                    .iter()
                    .find(|r| r.info.exec_id == run.exec_id)
                    .is_some_and(|r| !r.worker_active && r.needs_recovery_check)
            },
            "unconfirmed run did not transition to recoverable suspended state",
        );
        let info = coord.get_code_exec(&run.exec_id).unwrap();
        assert_eq!(info.state, "running");
        assert!(info.error.as_deref().unwrap_or("").contains("unconfirmed"));
        assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);

        // Now enqueue cancel + poll-after-cancel replies and cancel the workerless run.
        backend.push_reply(json_ok(json!({ "signalled": true, "stopped": true })));
        backend.push_reply(json_ok(json!({
            "found": true,
            "missing": false,
            "running": false,
            "exit_code": 143,
            "output": "",
            "offset": 0,
            "size": 0,
            "skipped": 0
        })));
        assert!(coord
            .cancel_code_exec_checked(&run.exec_id, Some(BackendMode::Real), Some(ADC_ACCOUNT_ID))
            .unwrap());

        wait_until(
            || {
                coord
                    .get_code_exec(&run.exec_id)
                    .is_some_and(|r| r.state == "cancelled")
            },
            "workerless cancel did not terminate and finalize remote run",
        );
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        assert_eq!(
            backend.calls(),
            vec![
                ExecCallKind::Launch,
                ExecCallKind::Poll,
                ExecCallKind::Cancel,
                ExecCallKind::Poll
            ]
        );
        coord.shutdown();
    }

    #[test]
    fn poll_hitting_failed_asks_suspends_instead_of_dropping_ledger_or_limit() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-poll-suspend").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let mut replies = vec![json_ok(json!({
            "dir": "/root/.colab-mcp/code/e1",
            "pid": 100,
            "pgid": 100
        }))];
        for _ in 0..FAILED_ASKS {
            replies.push(Err(Error::new(ErrorKind::ExecTimeout, "poll timeout")));
        }
        let backend = ScriptedBackend::new(vec![live_session("c-g4-1", "m-s-ep1")], replies);
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
        let run = coord
            .start_code_exec_in(
                ctx.clone(),
                "c-g4-1",
                CodeLanguage::Python,
                "import time; time.sleep(60)".into(),
            )
            .unwrap();

        wait_until(
            || {
                let state = coord.state.lock().unwrap();
                state
                    .code_runs
                    .iter()
                    .find(|r| r.info.exec_id == run.exec_id)
                    .is_some_and(|r| !r.worker_active && r.needs_recovery_check)
            },
            "poll timeout exhaustion did not suspend run",
        );
        let info = coord.get_code_exec(&run.exec_id).unwrap();
        assert_eq!(info.state, "running");
        assert!(info.error.as_deref().unwrap_or("").contains("cancel_exec"));
        assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);

        // Simulate refresh finding the endpoint gone => marks failed and clears ledger.
        {
            let mut state = coord.state.lock().unwrap();
            let sample = state.samples.entry(ctx.key.clone()).or_default().make_mut();
            sample.live.clear();
        }
        let eligible = BTreeSet::from([run.exec_id.clone()]);
        coord.check_recovered_code_runs(&ctx, &eligible);
        let gone = coord.get_code_exec(&run.exec_id).unwrap();
        assert_eq!(gone.state, "failed");
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        coord.shutdown();
    }

    #[test]
    fn negative_refresh_sample_before_run_existed_does_not_delete_newly_restored_run() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-neg-sample").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(vec![], vec![]);
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-new");

        // Simulate a concurrent process inserting a brand-new code run AFTER refresh started
        // sampling (while sessions() returns the stale empty snapshot).
        let ledger_store = coord.ledger_store.clone();
        let inserted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inserted_flag = inserted.clone();
        backend.set_on_sessions(move || {
            if !inserted_flag.swap(true, Ordering::SeqCst) {
                ledger_store
                    .update(|ledger| {
                        ledger.code_runs.push(PersistedCodeRun {
                            exec_id: "exec-new-1".into(),
                            account_id: ADC_ACCOUNT_ID.into(),
                            session: "c-g4-1".into(),
                            endpoint: "m-s-new".into(),
                            language: "python".into(),
                            code_bytes: 8,
                            started_at_secs: now_secs(),
                            output_file: None,
                            cancel_requested: false,
                        });
                        Ok(())
                    })
                    .unwrap();
            }
        });

        let epoch = coord.state.lock().unwrap().epoch;
        coord.refresh_account(&ctx, epoch).unwrap();

        // First refresh must restore the run without deleting it using the pre-existing negative sample.
        let run = coord
            .get_code_exec("exec-new-1")
            .expect("newly restored run must be present");
        assert_eq!(run.state, "running");
        assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);

        // Second refresh observes a fresh negative sample after the run existed -> now finalizes it.
        coord.refresh_account(&ctx, epoch).unwrap();
        let finalized = coord.get_code_exec("exec-new-1").unwrap();
        assert_eq!(finalized.state, "failed");
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        coord.shutdown();
    }

    #[test]
    fn recovery_skips_code_run_while_lease_is_held() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-lease-skip").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(vec![live_session("c-g4-1", "m-s-ep1")], vec![]);
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");

        coord
            .update_ledger(BackendMode::Real, |ledger| {
                ledger.code_runs.push(PersistedCodeRun {
                    exec_id: "exec-leased-1".into(),
                    account_id: ADC_ACCOUNT_ID.into(),
                    session: "c-g4-1".into(),
                    endpoint: "m-s-ep1".into(),
                    language: "bash".into(),
                    code_bytes: 10,
                    started_at_secs: now_secs(),
                    output_file: None,
                    cancel_requested: false,
                });
                Ok(())
            })
            .unwrap();
        coord.restore_code_runs();
        {
            let mut state = coord.state.lock().unwrap();
            let sample = state.samples.entry(ctx.key.clone()).or_default().make_mut();
            sample.live = vec![live_session("c-g4-1", "m-s-ep1")];
        }

        // Hold cross-process lease (simulating another active coordinator owning this run).
        let lease = coord
            .ledger_store
            .try_claim_code_run("exec-leased-1")
            .unwrap()
            .expect("lease must be acquired");
        let eligible = BTreeSet::from(["exec-leased-1".to_owned()]);

        // Live endpoint: recovery must NOT probe or spawn a worker while lease is held.
        coord.check_recovered_code_runs(&ctx, &eligible);
        assert!(backend.calls().is_empty());
        assert_eq!(
            coord.get_code_exec("exec-leased-1").unwrap().state,
            "running"
        );

        // Absent endpoint: recovery must NOT delete/finalize while lease is held.
        {
            let mut state = coord.state.lock().unwrap();
            state
                .samples
                .entry(ctx.key.clone())
                .or_default()
                .make_mut()
                .live
                .clear();
        }
        coord.check_recovered_code_runs(&ctx, &eligible);
        assert_eq!(
            coord.get_code_exec("exec-leased-1").unwrap().state,
            "running"
        );
        assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);

        // Once lease is released, recovery finalizes and prunes the claim file.
        drop(lease);
        coord.check_recovered_code_runs(&ctx, &eligible);
        assert_eq!(
            coord.get_code_exec("exec-leased-1").unwrap().state,
            "failed"
        );
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        assert!(!dir
            .path()
            .join("code_exec_claims")
            .join("exec-leased-1.lock")
            .exists());
        coord.shutdown();
    }

    #[test]
    fn start_code_exec_hides_uncommitted_run_until_ledger_succeeds_and_releases_reservation() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-reserve").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(
            vec![live_session("c-g4-1", "m-s-ep1")],
            vec![
                json_ok(json!({ "dir": "/root/.colab-mcp/code/ok", "pid": 11, "pgid": 11 })),
                json_ok(json!({
                    "found": true,
                    "missing": false,
                    "running": false,
                    "exit_code": 0,
                    "output": "ok\n",
                    "offset": 3,
                    "size": 3,
                    "skipped": 0
                })),
            ],
        );
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");

        // Block ledger writes by holding ledger.lock before starting a run.
        let ledger_lock = crate::util::lock_file(&dir.path().join("ledger.lock")).unwrap();
        let coord_bg = coord.clone();
        let ctx_bg = ctx.clone();
        let handle = thread::spawn(move || {
            coord_bg.start_code_exec_in(ctx_bg, "c-g4-1", CodeLanguage::Python, "print(1)".into())
        });

        // Wait until the private capacity reservation is held while blocked on ledger.lock.
        wait_until(
            || {
                coord
                    .state
                    .lock()
                    .unwrap()
                    .code_run_reservations
                    .get(&ctx.key)
                    .copied()
                    .unwrap_or(0)
                    == 1
            },
            "start_code_exec_in did not acquire private capacity reservation",
        );

        // Run MUST NOT be visible in state.code_runs while ledger commit is pending.
        assert!(coord.list_code_execs().is_empty());

        // Corrupt ledger.json so record_code_run_ledger fails once we release ledger.lock.
        write_atomic_private(&dir.path().join("ledger.json"), b"{invalid-json").unwrap();
        drop(ledger_lock);

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Parse);
        assert!(coord.list_code_execs().is_empty());
        assert!(coord.state.lock().unwrap().code_run_reservations.is_empty());

        // After fixing ledger, reservation was properly released and a new run succeeds.
        std::fs::remove_file(dir.path().join("ledger.json")).unwrap();
        let run = coord
            .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Python, "print(1)".into())
            .unwrap();
        wait_until(
            || {
                coord
                    .get_code_exec(&run.exec_id)
                    .is_some_and(|r| r.state == "succeeded")
            },
            "subsequent run after released reservation did not succeed",
        );
        coord.shutdown();
    }

    #[test]
    fn retryable_cancel_error_polls_and_finalizes_exited_run_or_enforces_stop_budget() {
        // Case A: cancel times out transiently, but process already exited -> poll finalizes immediately.
        {
            let dir = PrivateDir::new(&std::env::temp_dir(), "exec-cancel-fallthrough").unwrap();
            let coord =
                ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
            let backend = ScriptedBackend::new(
                vec![live_session("c-g4-1", "m-s-ep1")],
                vec![
                    Err(Error::new(ErrorKind::ConnectionLost, "launch drop")),
                    Err(Error::new(ErrorKind::ConnectionLost, "probe drop")),
                ],
            );
            let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
            let run = coord
                .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Bash, "sleep 1".into())
                .unwrap();
            wait_until(
                || {
                    coord
                        .state
                        .lock()
                        .unwrap()
                        .code_runs
                        .iter()
                        .find(|r| r.info.exec_id == run.exec_id)
                        .is_some_and(|r| !r.worker_active)
                },
                "run did not suspend",
            );

            backend.push_reply(Err(Error::new(ErrorKind::ExecTimeout, "cancel timed out")));
            backend.push_reply(json_ok(json!({
                "found": true,
                "missing": false,
                "running": false,
                "exit_code": 0,
                "output": "finished\n",
                "offset": 9,
                "size": 9,
                "skipped": 0
            })));
            assert!(coord
                .cancel_code_exec_checked(
                    &run.exec_id,
                    Some(BackendMode::Real),
                    Some(ADC_ACCOUNT_ID)
                )
                .unwrap());
            wait_until(
                || {
                    coord
                        .get_code_exec(&run.exec_id)
                        .is_some_and(|r| r.state == "cancelled")
                },
                "exited run was not finalized immediately after retryable cancel error",
            );
            assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
            assert_eq!(
                backend.calls(),
                vec![
                    ExecCallKind::Launch,
                    ExecCallKind::Poll,
                    ExecCallKind::Cancel,
                    ExecCallKind::Poll,
                ]
            );
            coord.shutdown();
        }

        // Case B: cancel keeps timing out while poll still shows running -> enforces FAILED_ASKS budget.
        {
            let dir = PrivateDir::new(&std::env::temp_dir(), "exec-cancel-budget").unwrap();
            let coord =
                ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
            let backend = ScriptedBackend::new(
                vec![live_session("c-g4-1", "m-s-ep1")],
                vec![
                    Err(Error::new(ErrorKind::ConnectionLost, "launch drop")),
                    Err(Error::new(ErrorKind::ConnectionLost, "probe drop")),
                ],
            );
            let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
            let run = coord
                .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Bash, "sleep 60".into())
                .unwrap();
            wait_until(
                || {
                    coord
                        .state
                        .lock()
                        .unwrap()
                        .code_runs
                        .iter()
                        .find(|r| r.info.exec_id == run.exec_id)
                        .is_some_and(|r| !r.worker_active)
                },
                "run did not suspend",
            );

            for _ in 0..FAILED_ASKS {
                backend.push_reply(Err(Error::new(ErrorKind::ExecTimeout, "cancel timeout")));
                backend.push_reply(json_ok(json!({
                    "found": true,
                    "missing": false,
                    "running": true,
                    "exit_code": null,
                    "output": "",
                    "offset": 0,
                    "size": 0,
                    "skipped": 0
                })));
            }
            assert!(coord
                .cancel_code_exec_checked(
                    &run.exec_id,
                    Some(BackendMode::Real),
                    Some(ADC_ACCOUNT_ID)
                )
                .unwrap());
            wait_until(
                || {
                    coord
                        .state
                        .lock()
                        .unwrap()
                        .code_runs
                        .iter()
                        .find(|r| r.info.exec_id == run.exec_id)
                        .is_some_and(|r| {
                            !r.worker_active
                                && r.needs_recovery_check
                                && r.info
                                    .error
                                    .as_deref()
                                    .unwrap_or("")
                                    .contains("Could not confirm remote cancellation")
                        })
                },
                "stop retry budget did not suspend after FAILED_ASKS attempts",
            );
            let cancel_calls = backend
                .calls()
                .into_iter()
                .filter(|c| *c == ExecCallKind::Cancel)
                .count();
            assert_eq!(cancel_calls, FAILED_ASKS as usize);
            assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);
            coord.shutdown();
        }
    }

    #[test]
    fn wait_for_code_exec_recovers_suspended_worker_without_relaunch_and_bounds_failures() {
        // Case A: worker suspends, wait_for_code_exec recovers via follow_code_worker (no relaunch).
        {
            let dir = PrivateDir::new(&std::env::temp_dir(), "exec-wait-recover").unwrap();
            let coord =
                ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
            let backend = ScriptedBackend::new(
                vec![live_session("c-g4-1", "m-s-ep1")],
                vec![
                    Err(Error::new(ErrorKind::ConnectionLost, "launch drop")),
                    Err(Error::new(ErrorKind::ConnectionLost, "probe drop")),
                ],
            );
            let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
            let run = coord
                .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Python, "print('ok')".into())
                .unwrap();
            wait_until(
                || {
                    coord
                        .state
                        .lock()
                        .unwrap()
                        .code_runs
                        .iter()
                        .find(|r| r.info.exec_id == run.exec_id)
                        .is_some_and(|r| !r.worker_active)
                },
                "run did not suspend",
            );
            assert!(
                coord
                    .ledger_store
                    .try_claim_code_run(&run.exec_id)
                    .unwrap()
                    .is_some(),
                "suspended worker must release lease before clearing worker_active"
            );

            backend.push_reply(json_ok(json!({
                "found": true,
                "missing": false,
                "running": false,
                "exit_code": 0,
                "output": "recovered\n",
                "offset": 10,
                "size": 10,
                "skipped": 0
            })));
            let done = coord
                .wait_for_code_exec(&run.exec_id, Duration::from_secs(5))
                .unwrap();
            assert_eq!(done.state, "succeeded");
            assert_eq!(done.output, "recovered\n");
            let launches = backend
                .calls()
                .into_iter()
                .filter(|c| *c == ExecCallKind::Launch)
                .count();
            assert_eq!(launches, 1, "wait recovery must never relaunch payload");
            coord.shutdown();
        }

        // Case B: persistent poll failure exhausts bounded wait recovery instead of hanging.
        {
            let dir = PrivateDir::new(&std::env::temp_dir(), "exec-wait-bound").unwrap();
            let coord =
                ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
            let backend = ScriptedBackend::new(vec![live_session("c-g4-1", "m-s-ep1")], vec![]);
            let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
            let run = coord
                .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Python, "print(1)".into())
                .unwrap();

            let started = Instant::now();
            let err = coord
                .wait_for_code_exec(&run.exec_id, Duration::from_secs(60))
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "wait_for_code_exec must return promptly instead of hanging until timeout"
            );
            assert!(
                err.message.contains(&run.exec_id),
                "recoverable wait error must include exec_id: {}",
                err.message
            );
            let launches = backend
                .calls()
                .into_iter()
                .filter(|c| *c == ExecCallKind::Launch)
                .count();
            assert_eq!(launches, 1, "bounded wait recovery must never relaunch");
            assert_eq!(coord.ledger_store.load().unwrap().code_runs.len(), 1);
            coord.shutdown();
        }
    }

    #[test]
    fn cancel_code_exec_propagates_ledger_failure_and_remains_retryable() {
        let dir = PrivateDir::new(&std::env::temp_dir(), "exec-cancel-ledger-err").unwrap();
        let coord = ColabCoordinator::with_host(dir.path().to_owned(), Some(false), Host::denied());
        let backend = ScriptedBackend::new(
            vec![live_session("c-g4-1", "m-s-ep1")],
            vec![
                Err(Error::new(ErrorKind::ConnectionLost, "launch drop")),
                Err(Error::new(ErrorKind::ConnectionLost, "probe drop")),
            ],
        );
        let ctx = real_ctx(&coord, backend.clone(), "c-g4-1", "m-s-ep1");
        let run = coord
            .start_code_exec_in(ctx, "c-g4-1", CodeLanguage::Bash, "sleep 30".into())
            .unwrap();
        wait_until(
            || {
                coord
                    .state
                    .lock()
                    .unwrap()
                    .code_runs
                    .iter()
                    .find(|r| r.info.exec_id == run.exec_id)
                    .is_some_and(|r| !r.worker_active)
            },
            "run did not suspend",
        );

        let saved_ledger = std::fs::read(dir.path().join("ledger.json")).unwrap();
        write_atomic_private(&dir.path().join("ledger.json"), b"{corrupt").unwrap();

        // Persistence failure must propagate and NOT acknowledge or flip cancel token.
        let err = coord
            .cancel_code_exec_checked(&run.exec_id, Some(BackendMode::Real), Some(ADC_ACCOUNT_ID))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Parse);
        {
            let state = coord.state.lock().unwrap();
            let managed = state
                .code_runs
                .iter()
                .find(|r| r.info.exec_id == run.exec_id)
                .unwrap();
            assert!(!managed.cancel.is_cancelled());
            assert!(!managed.worker_active);
            assert_eq!(managed.info.state, "running");
        }

        // Restore valid ledger and retry cancellation -> succeeds and finalizes.
        write_atomic_private(&dir.path().join("ledger.json"), &saved_ledger).unwrap();
        backend.push_reply(json_ok(json!({ "signalled": true, "stopped": true })));
        backend.push_reply(json_ok(json!({
            "found": true,
            "missing": false,
            "running": false,
            "exit_code": 143,
            "output": "",
            "offset": 0,
            "size": 0,
            "skipped": 0
        })));
        assert!(coord
            .cancel_code_exec_checked(&run.exec_id, Some(BackendMode::Real), Some(ADC_ACCOUNT_ID))
            .unwrap());
        wait_until(
            || {
                coord
                    .get_code_exec(&run.exec_id)
                    .is_some_and(|r| r.state == "cancelled")
            },
            "retried cancel did not finalize run",
        );

        // Confirmed terminal run returns Ok(false) even if ledger is unreadable.
        write_atomic_private(&dir.path().join("ledger.json"), b"{corrupt").unwrap();
        assert!(!coord
            .cancel_code_exec_checked(&run.exec_id, Some(BackendMode::Real), Some(ADC_ACCOUNT_ID))
            .unwrap());
        coord.shutdown();
    }
}
