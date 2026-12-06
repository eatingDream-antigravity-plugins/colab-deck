//! Active deployment worker loop, tunnel readiness waits, cleanup, and cancellation.

use super::coordinator::{
    allocation_stopped, verify_backend_mode, verify_target_account, wait_for, ColabCoordinator,
    ManagedRun, PanelSnapshot, Reservation, StopRequest,
};
use super::provision_ops::format_prov_event;
use crate::drive::{connect_drive, DriveStep};
use crate::error::{Error, ErrorKind, Result};
use crate::plugins::{cancel_vm_run, launch_detached, poll_vm_run_with_policy, InstalledPlugin};
use crate::provision::{ProvisionEvent, ProvisionSpec};
use crate::sessions::StopReason;
use crate::settings::{BackendMode, Defaults};
use crate::tunnel::{TunnelInfo, TunnelSpec, TunnelState};
use crate::util::now_secs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const SERVICE_STARTUP_TIMEOUT_SECS: u64 = 3600;
const BATCH_UNLIMITED_POLL_TIMEOUT_SECS: u64 = 86_400;
const BATCH_POLL_BUFFER_SECS: u64 = 300;

/// Compute the poll deadline for a plugin run:
/// - Non-batch services keep a fixed 1h startup timeout.
/// - Batch jobs coordinate with the active runtime's finite `max_runtime_secs` (+ 5m buffer),
///   falling back to a 24h safety cap only when unlimited or untracked.
pub(super) fn batch_poll_timeout(batch: bool, max_runtime_secs: Option<u64>) -> Duration {
    if !batch {
        return Duration::from_secs(SERVICE_STARTUP_TIMEOUT_SECS);
    }
    let secs = match max_runtime_secs.filter(|&s| s > 0) {
        Some(limit) => limit.saturating_add(BATCH_POLL_BUFFER_SECS),
        None => BATCH_UNLIMITED_POLL_TIMEOUT_SECS,
    };
    Duration::from_secs(secs)
}

impl ColabCoordinator {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_deploy(
        self: &Arc<Self>,
        run: &mut ManagedRun,
        plugin: &InstalledPlugin,
        spec: ProvisionSpec,
        defaults: Defaults,
        reservation: Option<Reservation>,
        mut env: Vec<(String, String)>,
        secrets: &[String],
    ) -> Result<()> {
        let ctx = &run.context;
        let cancel = &run.cancel;
        let name = &run.info.session;
        let rid = &run.info.run_id;
        let backend = ctx.backend.as_ref();
        let account = &ctx.key.id;
        if run.info.created {
            let endpoint = self.allocate(
                ctx,
                &spec,
                defaults.guard.clone(),
                &defaults,
                cancel,
                &mut |event| {
                    let zh = self.state.lock().unwrap().settings.locale == "zh-CN";
                    self.update_run(rid, |r| {
                        if r.info.state == "stopped" {
                            return;
                        }
                        if let ProvisionEvent::EndpointRecorded { endpoint } = &event {
                            r.info.endpoint = Some(endpoint.clone());
                        }
                        if r.info.state == "running" {
                            r.info.message = format_prov_event(&event, zh);
                        }
                    })
                },
            )?;
            run.info.endpoint = Some(endpoint.clone());
            self.with_endpoint(&ctx.key, &endpoint, || {
                cancel.check()?;
                let pin = self.pin_named_state(ctx, name, &endpoint)?.map(Arc::new);
                self.register_deploy_with_batch(
                    ctx,
                    &run.info,
                    &endpoint,
                    true,
                    run.had_secrets,
                    run.batch,
                )?;
                run.pinned = pin.clone();
                self.update_run(rid, |r| r.pinned = pin);
                Ok(())
            })?;
        }
        drop(reservation);
        let endpoint = run
            .info
            .endpoint
            .as_deref()
            .ok_or_else(allocation_stopped)?
            .to_owned();
        cancel.check()?;
        if plugin.manifest.needs_drive() {
            let cred_env = if backend.is_mock() {
                Vec::new()
            } else {
                self.real_backend
                    .verified_env(account, ctx.auth, cancel)?
                    .env()
            };
            let drive_state_file = run
                .pinned
                .as_ref()
                .map(|p| p.path().join("sessions.json"))
                .unwrap_or_else(|| ctx.state_file.clone());
            let record_drive = || {
                let ts = now_secs();
                let _ = self.update_ledger(ctx.key.mode, |ledger| {
                    if let Some(row) = ledger.target_mut(account, name, Some(&endpoint)) {
                        row.drive_connected_at.get_or_insert(ts);
                    }
                    Ok(())
                });
            };
            let on_step = |step: DriveStep| {
                let (msg, consent_url) = match &step {
                    DriveStep::Connecting => ("Connecting Google Drive…".into(), None),
                    DriveStep::Consent { url } => (
                        "Open the Google Drive consent link, approve access, then click Confirm."
                            .into(),
                        Some(url.clone()),
                    ),
                    DriveStep::Missed => (
                        "Colab did not receive Drive consent yet; requesting a new consent link…"
                            .into(),
                        None,
                    ),
                    DriveStep::Connected { folder } => {
                        (format!("Google Drive mounted at {folder}"), None)
                    }
                };
                self.update_running_run(rid, |r| {
                    r.info.stage = Some("drive".into());
                    r.info.message = msg;
                    r.info.drive_step = Some(step.clone());
                    r.info.drive_consent_url = consent_url;
                });
            };
            let folder = connect_drive(
                &self.host,
                backend,
                account,
                ctx.auth,
                &drive_state_file,
                name,
                &cred_env,
                &self.drive_consents,
                &on_step,
                &|| {},
                cancel,
            )?;
            record_drive();
            env.push(("PLUGIN_DRIVE_DIR".into(), folder));
        }
        if backend.is_mock() {
            let stages: &[(&str, f64)] = if plugin.manifest.id == "notebook-job" {
                &[("fetch", 0.25), ("run", 0.65), ("results", 1.0)]
            } else {
                &[
                    ("detect", 0.2),
                    ("plan", 0.4),
                    ("download", 0.65),
                    ("server", 0.85),
                    ("warmup", 1.0),
                ]
            };
            for &(stage, progress) in stages {
                cancel.check()?;
                self.update_running_run(rid, |r| {
                    r.info.stage = Some(stage.into());
                    r.info.progress = Some(progress);
                    r.info.message = format!("Demo deployment: {stage}");
                });
                thread::sleep(Duration::from_millis(90));
            }
        } else {
            let pinned = run
                .pinned
                .as_ref()
                .ok_or_else(allocation_stopped)?
                .path()
                .join("sessions.json");
            self.with_endpoint(&ctx.key, &endpoint, || {
                cancel.check()?;
                self.require_deploy_lease(ctx.key.mode, &endpoint, rid)?;
                launch_detached(
                    backend, account, ctx.auth, &pinned, name, plugin, rid, env, secrets, cancel,
                )
            })?;
            self.poll_deploy_until_ready(run, &pinned, secrets, false)?;
        }
        self.finalize_deploy_endpoints(run, &endpoint)
    }

    pub(super) fn follow_recovered_deploy(self: &Arc<Self>, run: &mut ManagedRun) {
        let Some(endpoint) = run.info.endpoint.clone() else {
            return;
        };
        let Some(pin) = run.pinned.clone() else {
            return;
        };
        let pinned = pin.path().join("sessions.json");
        let rid = run.info.run_id.clone();
        let poll_res = self.poll_deploy_until_ready(run, &pinned, &[], run.had_secrets);
        let poll_succeeded = poll_res.is_ok();
        let result = poll_res.and_then(|_| self.finalize_deploy_endpoints(run, &endpoint));
        if let Err(error) = result {
            for ep in &mut run.info.endpoints {
                if let Some(id) = ep.tunnel_id.take() {
                    self.tunnels.close(id);
                }
                ep.local_url = None;
            }
            let is_deploy_deadline = error
                .context
                .get("deploy_deadline")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let is_transient_poll = !poll_succeeded
                && !is_deploy_deadline
                && matches!(
                    error.kind,
                    ErrorKind::ConnectionLost
                        | ErrorKind::ExecTimeout
                        | ErrorKind::Http
                        | ErrorKind::Io
                        | ErrorKind::SshBusy
                );
            let mut cancelled = {
                let mut state = self.state.lock().unwrap();
                let cancel_claimed = run.cancel.is_cancelled()
                    || state
                        .runs
                        .iter()
                        .find(|e| e.info.run_id == rid)
                        .is_some_and(|e| e.info.state == "cancelling");
                if !cancel_claimed && is_transient_poll {
                    if let Some(entry) = state
                        .runs
                        .make_mut()
                        .iter_mut()
                        .find(|e| e.info.run_id == rid)
                    {
                        entry.worker_active = false;
                        if entry.info.state == "running" {
                            entry.needs_recovery_check = true;
                            entry.info.message = format!(
                                "Recovered deployment poll interrupted ({}); will retry on next refresh.",
                                error.message
                            );
                        }
                    }
                    drop(state);
                    self.publish();
                    return;
                }
                cancel_claimed
            };
            if !cancelled {
                let lease_res = self.release_deploy_lease(run.context.key.mode, &endpoint, &rid);
                let mut state = self.state.lock().unwrap();
                let cancel_claimed = run.cancel.is_cancelled()
                    || state
                        .runs
                        .iter()
                        .find(|e| e.info.run_id == rid)
                        .is_some_and(|e| e.info.state == "cancelling");
                if cancel_claimed {
                    cancelled = true;
                } else {
                    if let Some(entry) = state
                        .runs
                        .make_mut()
                        .iter_mut()
                        .find(|e| e.info.run_id == rid)
                    {
                        entry.worker_active = false;
                        if entry.info.state != "stopped" {
                            entry.info.state = if lease_res.is_err() {
                                "cancel_failed"
                            } else {
                                "failed"
                            }
                            .into();
                            entry.info.message = error.message;
                            if entry.info.state != "cancel_failed" {
                                entry.pinned = None;
                            }
                        }
                    }
                    drop(state);
                    self.publish();
                    return;
                }
            }
            let cleanup = self.cleanup_run(run, false);
            self.update_run(&rid, |entry| {
                entry.worker_active = false;
                if entry.info.state == "stopped" {
                    return;
                }
                entry.info.state = if cleanup.is_err() {
                    "cancel_failed"
                } else if cancelled {
                    "cancelled"
                } else {
                    "failed"
                }
                .into();
                entry.info.message = match cleanup {
                    Ok(()) => "Cancelled".into(),
                    Err(err) => err.message,
                };
                if entry.info.state != "cancel_failed" {
                    entry.pinned = None;
                }
            });
        }
    }

    fn active_runtime_max_secs(&self, run: &ManagedRun) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let ledger = state.ledger(run.context.key.mode);
        let account = &run.context.key.id;
        let endpoint = run.info.endpoint.as_deref();
        ledger
            .sessions
            .iter()
            .find(|s| {
                s.account_id == *account
                    && s.is_active()
                    && match endpoint {
                        Some(ep) => s.endpoint.as_deref() == Some(ep),
                        None => s.name == run.info.session,
                    }
            })
            .and_then(|s| s.policy.max_runtime_secs)
    }

    fn poll_deploy_until_ready(
        &self,
        run: &ManagedRun,
        pinned: &std::path::Path,
        secrets: &[String],
        withhold_unscrubbed: bool,
    ) -> Result<()> {
        let ctx = &run.context;
        let cancel = &run.cancel;
        let backend = ctx.backend.as_ref();
        let account = &ctx.key.id;
        let name = &run.info.session;
        let rid = &run.info.run_id;
        let mut failures = 0;
        let started = Instant::now();
        loop {
            wait_for(cancel, Duration::from_secs(3))?;
            let timeout = batch_poll_timeout(
                run.batch,
                run.batch
                    .then(|| self.active_runtime_max_secs(run))
                    .flatten(),
            );
            if started.elapsed() >= timeout {
                return Err(Error::new(
                    ErrorKind::ExecTimeout,
                    if run.batch {
                        "batch plugin job timed out"
                    } else {
                        "plugin deployment timed out"
                    },
                )
                .with("deploy_deadline", true));
            }
            cancel.check()?;
            let reply = poll_vm_run_with_policy(
                backend,
                account,
                ctx.auth,
                pinned,
                name,
                rid,
                secrets,
                withhold_unscrubbed,
                cancel,
            );
            let status = match reply {
                Ok(reply) => {
                    failures = 0;
                    reply
                }
                Err(_) if failures < 2 => {
                    failures += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            self.update_running_run(rid, |r| {
                r.info.stage = status.stage;
                r.info.progress = status.progress;
                r.info.message = status.message.clone();
                r.info.outputs = status.outputs;
                r.info.log_tail = status.log_tail;
            });
            match status.state.as_str() {
                "ready" => return Ok(()),
                "failed" => return Err(Error::new(ErrorKind::Other, status.message)),
                "running" => {}
                _ => {
                    return Err(Error::new(
                        ErrorKind::Parse,
                        "unrecognized plugin run state",
                    ))
                }
            }
        }
    }

    fn finalize_deploy_endpoints(&self, run: &mut ManagedRun, endpoint: &str) -> Result<()> {
        let ctx = &run.context;
        let cancel = &run.cancel;
        let account = &ctx.key.id;
        let name = &run.info.session;
        let rid = &run.info.run_id;
        cancel.check()?;
        if !run.info.endpoints.is_empty() {
            self.update_running_run(rid, |r| {
                r.info.stage = Some("tunnel".into());
                r.info.message = "Waiting for the port…".into();
            });
        }
        self.with_endpoint(&ctx.key, endpoint, || {
            self.require_deploy_lease(ctx.key.mode, endpoint, rid)?;
            for ep in &mut run.info.endpoints {
                cancel.check()?;
                let tunnel = self
                    .open_pinned_tunnel(
                        ctx,
                        TunnelSpec {
                            account_id: account.clone(),
                            auth_mode: ctx.auth,
                            session: name.clone(),
                            endpoint: Some(endpoint.to_owned()),
                            local_port: ep.remote_port,
                            remote_port: ep.remote_port,
                            health_path: ep.health.clone(),
                        },
                    )
                    .map_err(|mut error| {
                        error.message = format!(
                            "Cannot open required tunnel for VM port {}. {}",
                            ep.remote_port, error.message
                        );
                        error
                    })?;
                ep.tunnel_id = Some(tunnel.id);
                ep.local_url = Some(tunnel.local_url);
            }
            Ok(())
        })?;
        let deadline = Instant::now() + Duration::from_secs(80);
        loop {
            cancel.check()?;
            let mut ready = true;
            for ep in &run.info.endpoints {
                match ep.tunnel_id.and_then(|id| self.tunnels.get(id)) {
                    Some(tunnel)
                        if tunnel.state == TunnelState::Up
                            && (ep.health.is_none() || tunnel.healthy == Some(true)) => {}
                    Some(TunnelInfo {
                        state: TunnelState::Failed { error },
                        ..
                    }) => return Err(error),
                    Some(TunnelInfo {
                        state: TunnelState::Stopped,
                        ..
                    })
                    | None => {
                        return Err(Error::new(
                            ErrorKind::ConnectionLost,
                            "required deploy tunnel was closed",
                        ));
                    }
                    _ => ready = false,
                }
            }
            if ready {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::ExecTimeout,
                    "required deploy tunnel or service did not become healthy",
                ));
            }
            wait_for(cancel, Duration::from_millis(150))?;
        }
        let accepted = self.with_endpoint(&ctx.key, endpoint, || {
            cancel.check()?;
            self.require_deploy_lease(ctx.key.mode, endpoint, rid)?;
            let mut state = self.state.lock().unwrap();
            let can_accept = state
                .runs
                .iter()
                .find(|entry| entry.info.run_id == *rid)
                .is_some_and(|entry| !cancel.is_cancelled() && entry.info.state == "running");
            if !can_accept {
                return Ok(false);
            }
            Ok(state
                .runs
                .make_mut()
                .iter_mut()
                .find(|entry| entry.info.run_id == *rid)
                .is_some_and(|entry| {
                    entry.info.endpoints = run.info.endpoints.clone();
                    entry.info.state = "ready".into();
                    entry.info.message = "Ready".into();
                    entry.info.progress = Some(1.0);
                    entry.worker_active = false;
                    true
                }))
        })?;
        self.publish();
        if accepted {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::Cancelled, "deployment cancelled"))
        }
    }

    pub(super) fn update_run(&self, run_id: &str, update: impl FnOnce(&mut ManagedRun)) {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(run) = state
                .runs
                .make_mut()
                .iter_mut()
                .find(|r| r.info.run_id == run_id)
            {
                update(run);
            }
        }
        self.publish();
    }

    fn update_running_run(&self, run_id: &str, update: impl FnOnce(&mut ManagedRun)) {
        self.update_run(run_id, |run| {
            if run.info.state == "running" {
                update(run);
            }
        });
    }

    pub(super) fn cleanup_run(&self, run: &ManagedRun, release_on_failure: bool) -> Result<()> {
        for id in run.info.endpoints.iter().filter_map(|ep| ep.tunnel_id) {
            self.tunnels.close(id);
        }
        let ctx = &run.context;
        let Some(endpoint) = run.info.endpoint.as_deref() else {
            return Ok(());
        };
        self.with_endpoint(&ctx.key, endpoint, || {
            let release_runtime = release_on_failure || run.cancel.is_cancelled();
            let (already_released, release, leased) =
                self.update_ledger(ctx.key.mode, |ledger| {
                    if ledger.released_since(&ctx.key.id, endpoint, 0) {
                        return Ok((true, false, false));
                    }
                    let Some(deployment) = ledger.deployments.get(endpoint) else {
                        return Ok((false, release_runtime && run.info.created, false));
                    };
                    let only_user = deployment.runs.keys().all(|id| id == &run.info.run_id);
                    let release =
                        release_runtime && (deployment.owned || run.info.created) && only_user;
                    Ok((
                        false,
                        release,
                        deployment.runs.contains_key(&run.info.run_id),
                    ))
                })?;
            if already_released {
                return Ok(());
            }
            if release {
                if self
                    .stop_endpoint(
                        ctx,
                        &run.info.session,
                        endpoint,
                        StopRequest::Start(StopReason::Provision, Some(&run.info.run_id)),
                        None,
                    )?
                    .confirmed
                {
                    return Ok(());
                }
                return Err(Error::new(
                    ErrorKind::OrphanSuspected,
                    "runtime cleanup is pending confirmation",
                ));
            }

            if leased && !ctx.backend.is_mock() {
                let remote = (|| {
                    let pin = match &run.pinned {
                        Some(pin) => pin.clone(),
                        None => Arc::new(
                            self.pin_named_state(ctx, &run.info.session, endpoint)?
                                .ok_or_else(allocation_stopped)?,
                        ),
                    };
                    cancel_vm_run(
                        ctx.backend.as_ref(),
                        &ctx.key.id,
                        ctx.auth,
                        &pin.path().join("sessions.json"),
                        &run.info.session,
                        &run.info.run_id,
                    )
                })();
                if let Err(error) = remote {
                    // A changed name or CLI state is not proof that the original
                    // endpoint has stopped. Keep the lease if it is still live.
                    let gone = ctx
                        .backend
                        .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, &self.shutdown)
                        .is_ok_and(|live| live.iter().all(|s| s.endpoint != endpoint));
                    if !gone {
                        return Err(error);
                    }
                }
            }
            self.release_deploy_lease(ctx.key.mode, endpoint, &run.info.run_id)
        })
    }

    pub fn cancel_run(self: &Arc<Self>, id: &str) -> bool {
        self.cancel_run_snapshot(id, None, None)
            .is_ok_and(|(cancelled, _)| cancelled)
    }

    pub(crate) fn cancel_run_snapshot(
        self: &Arc<Self>,
        id: &str,
        mode: Option<BackendMode>,
        account: Option<&str>,
    ) -> Result<(bool, Arc<PanelSnapshot>)> {
        let cleanup = {
            let mut state = self.state.lock().unwrap();
            verify_backend_mode(mode, state.settings.backend_mode)?;
            let found = state
                .runs
                .iter()
                .find(|run| run.info.run_id == id)
                .map(|r| (r.context.key.clone(), r.info.state.clone()));
            let Some((run_key, run_state)) = found else {
                return Ok((false, self.cached_snapshot()));
            };
            verify_target_account(mode, account, &run_key)?;
            if !matches!(run_state.as_str(), "running" | "ready" | "cancel_failed") {
                return Ok((false, self.cached_snapshot()));
            }
            let run = state
                .runs
                .make_mut()
                .iter_mut()
                .find(|run| run.info.run_id == id)
                .unwrap();
            run.info.state = "cancelling".into();
            run.info.message = "Stopping…".into();
            run.cancel.cancel();
            let start_cleanup = !run.worker_active;
            run.worker_active = true;
            start_cleanup.then(|| run.clone())
        };
        self.publish();
        let snapshot = self.cached_snapshot();
        if let Some(run) = cleanup {
            let coord = self.clone();
            if let Err(error) = thread::Builder::new()
                .name("colab-cancel-run".into())
                .spawn(move || {
                    let result = coord.cleanup_run(&run, true);
                    coord.update_run(&run.info.run_id, |entry| {
                        entry.worker_active = false;
                        if entry.info.state == "stopped" {
                            return;
                        }
                        match result {
                            Ok(()) => {
                                entry.info.state = "cancelled".into();
                                entry.info.message = "Cancelled".into();
                                entry.pinned = None;
                            }
                            Err(error) => {
                                entry.info.state = "cancel_failed".into();
                                entry.info.message = error.message;
                            }
                        }
                    });
                })
            {
                self.update_run(id, |entry| {
                    entry.worker_active = false;
                    if entry.info.state != "stopped" {
                        entry.info.state = "cancel_failed".into();
                        entry.info.message = format!("Cleanup worker could not start. {error}");
                    }
                });
                return Ok((true, self.cached_snapshot()));
            }
        }
        Ok((true, snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Host;
    use crate::plugins::PluginRunInfo;
    use crate::sessions::{SpendMeterState, TrackedSession};
    use crate::settings::{Accelerator, GuardPolicy};
    use crate::util::{CancelToken, PrivateDir};
    use std::collections::BTreeMap;

    #[test]
    fn batch_poll_timeout_keeps_service_1h_and_scales_batch_with_runtime_limit() {
        // Non-batch services always stay capped at the 1h startup timeout.
        assert_eq!(batch_poll_timeout(false, None), Duration::from_secs(3600));
        assert_eq!(
            batch_poll_timeout(false, Some(28_800)),
            Duration::from_secs(3600)
        );

        // Batch jobs exceed 1h when runtime allows (default 2h -> 2h + 5m buffer).
        assert_eq!(
            batch_poll_timeout(true, Some(7200)),
            Duration::from_secs(7500)
        );
        assert!(batch_poll_timeout(true, Some(7200)) > Duration::from_secs(3600));

        // Unlimited / untracked batch jobs fall back to 24h safety cap.
        assert_eq!(batch_poll_timeout(true, None), Duration::from_secs(86_400));
        assert_eq!(
            batch_poll_timeout(true, Some(0)),
            Duration::from_secs(86_400)
        );

        // Shorter bounded runtimes still get the small buffer.
        assert_eq!(
            batch_poll_timeout(true, Some(1800)),
            Duration::from_secs(2100)
        );

        // Finite limits exceeding 24h are NOT truncated to the 24h unlimited fallback.
        assert_eq!(
            batch_poll_timeout(true, Some(100_000)),
            Duration::from_secs(100_300)
        );

        // Extremely large runtime limits saturate cleanly without overflow.
        assert_eq!(
            batch_poll_timeout(true, Some(u64::MAX)),
            Duration::from_secs(u64::MAX)
        );
    }

    #[test]
    fn batch_run_reads_active_runtime_max_secs_from_ledger_and_persists_batch_flag() {
        let root = PrivateDir::new(&std::env::temp_dir(), "batch-deploy-timeout").unwrap();
        let coord =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let ctx = coord.active_context().unwrap();
        let endpoint = "ep-batch-timeout";
        coord
            .update_ledger(ctx.key.mode, |ledger| {
                ledger.record_session(TrackedSession {
                    name: "c-t4-batch".into(),
                    account_id: ctx.key.id.clone(),
                    endpoint: Some(endpoint.into()),
                    generation: 0,
                    allocation: None,
                    is_orphan: false,
                    hardware: Some("T4".into()),
                    accelerator: Accelerator::T4,
                    high_mem: false,
                    gpu: None,
                    vram_mib: None,
                    region: None,
                    drive_connected_at: None,
                    policy: GuardPolicy {
                        max_runtime_secs: Some(14_400),
                        ..GuardPolicy::unlimited()
                    },
                    spend: SpendMeterState::new(now_secs()),
                    watchdog: None,
                    stopped: None,
                    pending_stop: None,
                    measured_rate_cu_per_hour: None,
                    below_spec: false,
                });
                Ok(())
            })
            .unwrap();
        let info = PluginRunInfo {
            run_id: "run-batch-1".into(),
            plugin_id: "notebook-job".into(),
            session: "c-t4-batch".into(),
            created: true,
            endpoint: Some(endpoint.into()),
            state: "running".into(),
            stage: Some("run".into()),
            progress: Some(0.5),
            message: "running".into(),
            outputs: BTreeMap::new(),
            log_tail: Vec::new(),
            endpoints: Vec::new(),
            started_at_secs: now_secs(),
            drive_step: None,
            drive_consent_url: None,
        };
        coord
            .register_deploy_with_batch(&ctx, &info, endpoint, true, false, true)
            .unwrap();
        let run = ManagedRun {
            context: ctx,
            info,
            cancel: CancelToken::new(),
            pinned: None,
            worker_active: true,
            needs_recovery_check: false,
            had_secrets: false,
            batch: true,
        };
        assert_eq!(coord.active_runtime_max_secs(&run), Some(14_400));
        assert_eq!(
            batch_poll_timeout(run.batch, coord.active_runtime_max_secs(&run)),
            Duration::from_secs(14_700)
        );
        coord.shutdown();

        // Recovery preserves batch = true from persisted DeployRunMetadata.
        let restarted =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let restored = restarted
            .state
            .lock()
            .unwrap()
            .runs
            .iter()
            .find(|r| r.info.run_id == "run-batch-1")
            .cloned()
            .expect("restored batch run");
        assert!(restored.batch);
        restarted.shutdown();
    }
}
