//! Detached remote code execution lifecycle, durable ledger recovery, polling, cancellation, and preview.

use super::coordinator::{
    pinned_file, verify_backend_mode, verify_target_account, wait_for, AccountContext, AccountKey,
    ColabCoordinator, ManagedCodeRun,
};
use crate::cli::{valid_endpoint, validate_session_name};
use crate::code_exec::{
    append_bounded_output, cancel_code_run, launch_code_detached, poll_code_run,
    validate_code_payload, validate_exec_id, CodeLanguage, CodePoll, CodeRunInfo, CODE_OUTPUT,
    CODE_WORKDIR, RUNNING_CODE_LIMIT,
};
use crate::error::{Error, ErrorKind, Result};
use crate::sessions::PersistedCodeRun;
use crate::settings::BackendMode;
use crate::util::{now_millis, now_secs, redact_secrets, CancelToken};
use crate::watchdog::VM_BASE;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(not(test))]
const CODE_POLL_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const CODE_POLL_WAIT: Duration = Duration::from_millis(10);
const READS_AT_ONCE: u32 = 8;
const FAILED_ASKS: u32 = 5;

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

    pub(super) fn check_recovered_code_runs(self: &Arc<Self>, ctx: &AccountContext) {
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
                    );
                }
                continue;
            }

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
                    coord.follow_code_worker(run_ctx, session, endpoint, id, cancel);
                });
            if let Err(err) = spawn_res {
                self.suspend_code_run(
                    &exec_id,
                    format!(
                        "Recovery worker could not start ({err}); will retry on next refresh or cancel_exec."
                    ),
                );
            }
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
            if running_count >= RUNNING_CODE_LIMIT {
                return Err(Error::new(
                    ErrorKind::CodeLimitReached,
                    format!(
                        "{RUNNING_CODE_LIMIT} code runs are already active; wait for one to finish or cancel one"
                    ),
                ));
            }
        }
        let live = self.live_named_session(&ctx, session, &self.shutdown)?;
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
        {
            let mut state = self.state.lock().unwrap();
            let running_count = state
                .code_runs
                .iter()
                .filter(|r| r.context.key == ctx.key && r.info.state == "running")
                .count();
            if running_count >= RUNNING_CODE_LIMIT {
                return Err(Error::new(
                    ErrorKind::CodeLimitReached,
                    format!(
                        "{RUNNING_CODE_LIMIT} code runs are already active; wait for one to finish or cancel one"
                    ),
                ));
            }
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
        if let Err(err) = self.record_code_run_ledger(&ctx, &info, &live.endpoint) {
            {
                let mut state = self.state.lock().unwrap();
                state
                    .code_runs
                    .make_mut()
                    .retain(|r| r.info.exec_id != exec_id);
            }
            self.publish();
            return Err(err);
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
                coord.run_code_worker(ctx, session_owned, endpoint, id, language, code, cancel);
            });
        if let Err(err) = spawn {
            self.finish_code_run(
                mode,
                &exec_id,
                "failed",
                None,
                Some(format!("Code execution worker could not start: {err}")),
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
                self.finish_code_run(ctx.key.mode, &exec_id, "succeeded", Some(0), None);
            } else {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "failed",
                    Some(exit_code),
                    Some(format!("Process exited with code {exit_code}")),
                );
            }
            return;
        }

        let pin = match self.pin_named_state(&ctx, &session, &endpoint) {
            Ok(p) => p,
            Err(err) => {
                self.finish_code_run(ctx.key.mode, &exec_id, "failed", None, Some(err.message));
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
                self.finish_code_run(ctx.key.mode, &exec_id, st, None, Some(err.message));
                return;
            }
            Err(err) => {
                if self.shutdown.is_cancelled() {
                    self.suspend_code_run(
                        &exec_id,
                        "Coordinator shutting down; launch status unconfirmed and tracked in ledger."
                            .into(),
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
                        self.finish_code_run(ctx.key.mode, &exec_id, st, None, Some(msg));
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
        );
    }

    fn follow_code_worker(
        self: &Arc<Self>,
        ctx: AccountContext,
        session: String,
        endpoint: Option<String>,
        exec_id: String,
        cancel: CancelToken,
    ) {
        if ctx.backend.is_mock() {
            if cancel.is_cancelled() {
                self.finish_code_run(
                    ctx.key.mode,
                    &exec_id,
                    "cancelled",
                    None,
                    Some("Cancelled by user".into()),
                );
            } else {
                self.finish_code_run(ctx.key.mode, &exec_id, "succeeded", Some(0), None);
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
                    );
                } else {
                    self.suspend_code_run(
                        &exec_id,
                        format!(
                            "Could not reattach to runtime ({}); run remains active — refresh to reconnect or call cancel_exec again.",
                            err.message
                        ),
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
                );
                return;
            }

            if cancel.is_cancelled()
                && !stop_sent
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
                            self.suspend_code_run(
                                exec_id,
                                "Remote process group did not stop after cancellation; refresh to reconnect or call cancel_exec again."
                                    .into(),
                            );
                            return;
                        }
                        let _ = wait_for(&self.shutdown, CODE_POLL_WAIT);
                        continue;
                    }
                    Err(err) if err.kind == ErrorKind::SessionGone => {
                        self.finish_code_run(
                            ctx.key.mode,
                            exec_id,
                            "cancelled",
                            None,
                            Some("Runtime stopped".into()),
                        );
                        return;
                    }
                    Err(err) => {
                        if self.shutdown.is_cancelled() {
                            self.suspend_code_run(
                                exec_id,
                                "Coordinator shutting down; remote run remains tracked in ledger."
                                    .into(),
                            );
                            return;
                        }
                        stop_attempts += 1;
                        if passes_transient(err.kind) && stop_attempts < FAILED_ASKS {
                            let _ = wait_for(&self.shutdown, CODE_POLL_WAIT);
                            continue;
                        }
                        self.suspend_code_run(
                            exec_id,
                            format!(
                                "Could not confirm remote cancellation ({}); run remains active — refresh to reconnect or call cancel_exec again.",
                                err.message
                            ),
                        );
                        return;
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
                            );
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
                self.finish_code_run(ctx.key.mode, exec_id, st, None, Some(msg.into()));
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

            let more = poll.offset < poll.size && reads_at_once < READS_AT_ONCE;
            if more {
                reads_at_once += 1;
                continue;
            }
            reads_at_once = 0;

            if poll.running {
                if !cancel.is_cancelled() {
                    let _ = wait_for(cancel, CODE_POLL_WAIT);
                } else if wait_for(&self.shutdown, CODE_POLL_WAIT).is_err() {
                    self.suspend_code_run(
                        exec_id,
                        "Coordinator shutting down; remote run remains tracked in ledger.".into(),
                    );
                    return;
                }
                continue;
            }

            if stop_signalled || cancel.is_cancelled() {
                self.finish_code_run(
                    ctx.key.mode,
                    exec_id,
                    "cancelled",
                    poll.exit_code,
                    Some("Cancelled by user".into()),
                );
            } else {
                match poll.exit_code {
                    Some(0) => {
                        self.finish_code_run(ctx.key.mode, exec_id, "succeeded", Some(0), None)
                    }
                    Some(code) => self.finish_code_run(
                        ctx.key.mode,
                        exec_id,
                        "failed",
                        Some(code),
                        Some(format!("Process exited with code {code}")),
                    ),
                    None => self.finish_code_run(
                        ctx.key.mode,
                        exec_id,
                        "failed",
                        None,
                        Some("Process ended without writing an exit code".into()),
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
        let claimed = {
            let mut state = self.state.lock().unwrap();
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
            let run = state
                .code_runs
                .make_mut()
                .iter_mut()
                .find(|r| r.info.exec_id == exec_id)
                .unwrap();
            run.cancel.cancel();
            let spawn_worker = !run.worker_active;
            if spawn_worker {
                run.worker_active = true;
                run.needs_recovery_check = false;
                run.info.error = Some("Stopping remote process…".into());
            }
            (
                run.context.clone(),
                run.info.session.clone(),
                run.info.endpoint.clone(),
                run.cancel.clone(),
                spawn_worker,
            )
        };
        let (run_ctx, session, endpoint, cancel, spawn_worker) = claimed;
        self.update_code_run_ledger(run_ctx.key.mode, exec_id, |entry| {
            entry.cancel_requested = true;
        });
        self.publish();
        if spawn_worker {
            let coord = self.clone();
            let id = exec_id.to_owned();
            let spawn_res = thread::Builder::new()
                .name(format!("colab-cancel-{id}"))
                .spawn(move || {
                    coord.follow_code_worker(run_ctx, session, endpoint, id, cancel);
                });
            if let Err(err) = spawn_res {
                self.suspend_code_run(
                    exec_id,
                    format!("Cancel worker could not start ({err}); retry cancel_exec or refresh."),
                );
            }
        }
        Ok(true)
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
    ) {
        if mode != BackendMode::Real {
            return;
        }
        let _ = self.update_ledger(mode, |ledger| {
            if let Some(entry) = ledger.code_runs.iter_mut().find(|r| r.exec_id == exec_id) {
                f(entry);
            }
            Ok(())
        });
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
        self.update_code_run_ledger(mode, exec_id, |entry| {
            entry.output_file = Some(output_file.to_owned());
        });
        self.update_code_run(exec_id, |r| {
            r.info.output_file = Some(output_file.to_owned());
        });
    }

    fn suspend_code_run(&self, exec_id: &str, hint: String) {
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

    struct ScriptedBackend {
        live: Mutex<Vec<ServerSession>>,
        replies: Mutex<VecDeque<Result<ExecOutput>>>,
        calls: Mutex<Vec<ExecCallKind>>,
    }

    impl ScriptedBackend {
        fn new(live: Vec<ServerSession>, replies: Vec<Result<ExecOutput>>) -> Arc<Self> {
            Arc::new(Self {
                live: Mutex::new(live),
                replies: Mutex::new(replies.into()),
                calls: Mutex::new(Vec::new()),
            })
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
        fn check_env(&self, _: AuthMode) -> EnvironmentCheck {
            unimplemented!()
        }
        fn sessions(
            &self,
            _: &str,
            _: AuthMode,
            _: &Path,
            _: &CancelToken,
        ) -> Result<Vec<ServerSession>> {
            Ok(self.live.lock().unwrap().clone())
        }
        fn usage(&self, _: &str, _: AuthMode, _: &Path, _: &CancelToken) -> Result<UsageReading> {
            unimplemented!()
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
        coord.check_recovered_code_runs(&ctx);
        let gone = coord.get_code_exec(&run.exec_id).unwrap();
        assert_eq!(gone.state, "failed");
        assert!(coord.ledger_store.load().unwrap().code_runs.is_empty());
        coord.shutdown();
    }
}
