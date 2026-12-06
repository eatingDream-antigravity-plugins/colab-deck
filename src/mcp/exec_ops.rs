//! Detached remote code execution lifecycle, polling, cancellation, and preview.

use super::coordinator::{
    pinned_file, verify_backend_mode, verify_target_account, wait_for, AccountContext,
    ColabCoordinator, ManagedCodeRun,
};
use crate::code_exec::{
    append_bounded_output, cancel_code_run, launch_code_detached, poll_code_run,
    validate_code_payload, validate_exec_id, CodeLanguage, CodePoll, CodeRunInfo, CODE_OUTPUT,
    CODE_WORKDIR, RUNNING_CODE_LIMIT,
};
use crate::error::{Error, ErrorKind, Result};
use crate::settings::BackendMode;
use crate::util::{now_millis, now_secs, redact_secrets, CancelToken};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CODE_POLL_SECS: u64 = 5;
const READS_AT_ONCE: u32 = 8;
const FAILED_ASKS: u32 = 5;

fn passes_transient(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionLost | ErrorKind::ExecTimeout | ErrorKind::Parse
    )
}

impl ColabCoordinator {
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
        let live = self.live_named_session(&ctx, session, &self.shutdown)?;
        let running_count = {
            let state = self.state.lock().unwrap();
            state
                .code_runs
                .iter()
                .filter(|r| r.context.key == ctx.key && r.info.state == "running")
                .count()
        };
        if running_count >= RUNNING_CODE_LIMIT {
            return Err(Error::new(
                ErrorKind::CodeLimitReached,
                format!(
                    "{RUNNING_CODE_LIMIT} code runs are already active; wait for one to finish or cancel one"
                ),
            ));
        }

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
        };
        {
            let mut state = self.state.lock().unwrap();
            let list = state.code_runs.make_mut();
            list.retain(|r| r.context.key != ctx.key || r.info.state == "running");
            if list.len() > 20 {
                let excess = list.len() - 20;
                list.drain(..excess);
            }
            list.push(managed);
        }
        self.publish();

        let coord = self.clone();
        let endpoint = live.endpoint;
        let session_owned = session.to_owned();
        let id = exec_id.clone();
        let spawn = thread::Builder::new()
            .name(format!("colab-{exec_id}"))
            .spawn(move || {
                coord.run_code_worker(ctx, session_owned, endpoint, id, language, code, cancel);
            });
        if let Err(err) = spawn {
            self.update_code_run(&exec_id, |r| {
                r.worker_active = false;
                r.info.state = "failed".into();
                r.info.ended_at_secs = Some(now_secs());
                r.info.error = Some(format!("Code execution worker could not start: {err}"));
            });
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
        let secrets: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .hf_token
            .clone()
            .into_iter()
            .collect();

        if ctx.backend.is_mock() {
            let output_file = format!("/root/.colab-mcp/code/{exec_id}/{CODE_OUTPUT}");
            self.update_code_run(&exec_id, |r| {
                r.info.output_file = Some(output_file.clone());
            });
            if wait_for(&cancel, Duration::from_millis(80)).is_err() {
                self.finish_code_run(&exec_id, "cancelled", None, Some("Cancelled".into()));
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
                self.finish_code_run(&exec_id, "succeeded", Some(0), None);
            } else {
                self.finish_code_run(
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
                self.finish_code_run(&exec_id, "failed", None, Some(err.message));
                return;
            }
        };
        let state_file = pinned_file(&ctx, pin.as_ref());
        let launch = match launch_code_detached(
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
            Ok(l) => l,
            Err(err) => {
                let st = if err.kind == ErrorKind::Cancelled {
                    "cancelled"
                } else {
                    "failed"
                };
                self.finish_code_run(&exec_id, st, None, Some(err.message));
                return;
            }
        };
        let output_file = format!("{}/{CODE_OUTPUT}", launch.dir);
        self.update_code_run(&exec_id, |r| {
            r.info.output_file = Some(output_file);
        });

        let mut offset = 0u64;
        let mut skipped_total = 0u64;
        let mut output_buf = String::new();
        let mut failed_asks = 0u32;
        let mut reads_at_once = 0u32;
        let mut stop_sent = false;
        let mut stop_signalled = false;

        loop {
            if cancel.is_cancelled() && !stop_sent {
                stop_sent = true;
                match cancel_code_run(
                    ctx.backend.as_ref(),
                    &ctx.key.id,
                    ctx.auth,
                    &state_file,
                    &session,
                    &exec_id,
                ) {
                    Ok(sig) => stop_signalled = sig,
                    Err(err) if err.kind == ErrorKind::SessionGone => {
                        self.finish_code_run(
                            &exec_id,
                            "cancelled",
                            None,
                            Some("Runtime stopped".into()),
                        );
                        return;
                    }
                    Err(_) => {}
                }
            }

            let poll_res = poll_code_run(
                ctx.backend.as_ref(),
                &ctx.key.id,
                ctx.auth,
                &state_file,
                &session,
                &exec_id,
                offset,
                &secrets,
                &CancelToken::new(),
            );
            let poll: CodePoll = match poll_res {
                Ok(p) => {
                    failed_asks = 0;
                    p
                }
                Err(err) => {
                    failed_asks += 1;
                    if passes_transient(err.kind) && failed_asks < FAILED_ASKS {
                        let _ = wait_for(&cancel, Duration::from_secs(CODE_POLL_SECS));
                        continue;
                    }
                    self.finish_code_run(&exec_id, "failed", None, Some(err.message));
                    return;
                }
            };

            append_bounded_output(&mut output_buf, &mut skipped_total, &mut offset, &poll);
            self.update_code_run(&exec_id, |r| {
                r.info.output = output_buf.clone();
                r.info.output_skipped_bytes = skipped_total;
                r.info.exit_code = poll.exit_code;
            });

            let more = poll.offset < poll.size && reads_at_once < READS_AT_ONCE;
            if more {
                reads_at_once += 1;
                continue;
            }
            reads_at_once = 0;

            if poll.running {
                if !cancel.is_cancelled() {
                    let _ = wait_for(&cancel, Duration::from_secs(CODE_POLL_SECS));
                }
                continue;
            }

            if stop_signalled || cancel.is_cancelled() {
                self.finish_code_run(
                    &exec_id,
                    "cancelled",
                    poll.exit_code,
                    Some("Cancelled by user".into()),
                );
            } else {
                match poll.exit_code {
                    Some(0) => self.finish_code_run(&exec_id, "succeeded", Some(0), None),
                    Some(code) => self.finish_code_run(
                        &exec_id,
                        "failed",
                        Some(code),
                        Some(format!("Process exited with code {code}")),
                    ),
                    None => self.finish_code_run(
                        &exec_id,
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
        &self,
        exec_id: &str,
        mode: Option<BackendMode>,
        account: Option<&str>,
    ) -> Result<bool> {
        validate_exec_id(exec_id)?;
        let state = self.state.lock().unwrap();
        verify_backend_mode(mode, state.settings.backend_mode)?;
        if let Some(run) = state.code_runs.iter().find(|r| r.info.exec_id == exec_id) {
            verify_target_account(mode, account, &run.context.key)?;
            if run.info.state == "running" {
                run.cancel.cancel();
                return Ok(true);
            }
        }
        Ok(false)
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
        exec_id: &str,
        final_state: &str,
        exit_code: Option<i32>,
        error: Option<String>,
    ) {
        self.update_code_run(exec_id, |r| {
            r.worker_active = false;
            r.info.state = final_state.into();
            if exit_code.is_some() {
                r.info.exit_code = exit_code;
            }
            r.info.ended_at_secs = Some(now_secs());
            r.info.error = error;
        });
    }
}
