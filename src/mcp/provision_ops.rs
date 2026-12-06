//! Runtime provisioning, quota reservation claims, hardware retry tracking, and watchdog arming.

use super::coordinator::{
    allocation_stopped, pinned_file, session_quota, verify_backend_mode, verify_target_account,
    AccountContext, ColabCoordinator, ManagedJob, ProvisionJobView, ProvisionRequest, Reservation,
};
use super::session_ops::sync_watchdog_policy;
use crate::accounts::ADC_ACCOUNT_ID;
use crate::cli::{read_session, HardwareProbe, ServerSession};
use crate::error::{Error, ErrorKind, Result};
use crate::provision::{
    provision_with_tracking, AllocationUpdate, OnExhausted, ProvisionEvent, ProvisionSpec,
    SessionLimit,
};
use crate::sessions::{
    AllocationIntent, PendingStop, SessionClaim, SessionLease, SpendMeterState, StopReason,
    StopRecord, TrackedSession,
};
use crate::settings::{Accelerator, AuthMode, BackendMode, Defaults, GuardPolicy};
use crate::util::{generate_session_name, now_secs, CancelToken};
use crate::watchdog::start_watchdog;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

impl ColabCoordinator {
    pub(super) fn reserve(
        self: &Arc<Self>,
        context: &AccountContext,
        name: &str,
        max: u32,
    ) -> Result<Reservation> {
        let key = &context.key;
        let cancel = &self.shutdown;
        let lease = if key.mode == BackendMode::Real {
            // Check both the server's assignments and local claims. The network
            // requests finish before taking the ledger lock.
            self.ledger_store.load()?;
            let identity = self
                .real_backend
                .verified_env(&key.id, context.auth, cancel)?
                .identity;
            let sessions =
                context
                    .backend
                    .sessions(&key.id, context.auth, &context.state_file, cancel)?;
            Some(self.claim_real(context, name, identity, &sessions)?)
        } else {
            let live =
                context
                    .backend
                    .sessions(&key.id, context.auth, &context.state_file, cancel)?;
            let mut state = self.state.lock().unwrap();
            if state.mock_accounts.get(&key.id).is_none() {
                return Err(Error::invalid(
                    "account_id",
                    "account mismatch; refresh panel",
                ));
            }
            if state
                .mock_ledger
                .active_for_account(&key.id)
                .iter()
                .any(|row| row.name == name)
                || live.iter().any(|s| s.name.as_deref() == Some(name))
            {
                return Err(Error::invalid(
                    "name",
                    "session is already active or tracked",
                ));
            }
            let mut endpoints: BTreeSet<_> = live.iter().map(|row| row.endpoint.as_str()).collect();
            let mut occupied_names: BTreeSet<_> =
                live.iter().filter_map(|s| s.name.as_deref()).collect();
            let mut unknown = 0;
            for row in state.mock_ledger.active_for_account(&key.id) {
                occupied_names.insert(&row.name);
                if let Some(endpoint) = &row.endpoint {
                    endpoints.insert(endpoint);
                } else {
                    unknown += 1;
                }
            }
            let mut occupied = endpoints.len() + unknown;
            if let Some(names) = state.reservations.get(key) {
                occupied += names
                    .iter()
                    .filter(|name| !occupied_names.contains(name.as_str()))
                    .count();
            }
            if occupied >= max as usize {
                return Err(session_quota());
            }
            let names = state.reservations.entry(key.clone()).or_default();
            if !names.insert(name.to_owned()) {
                return Err(Error::invalid("name", "session name is already reserved"));
            }
            None
        };
        if lease.is_some() {
            self.state
                .lock()
                .unwrap()
                .reservations
                .entry(key.clone())
                .or_default()
                .insert(name.to_owned());
        }
        Ok(Reservation {
            coordinator: self.clone(),
            account: key.clone(),
            name: name.to_owned(),
            _lease: lease,
        })
    }

    pub(super) fn claim_real(
        &self,
        context: &AccountContext,
        name: &str,
        identity: String,
        sessions: &[ServerSession],
    ) -> Result<SessionLease> {
        let key = &context.key;
        let mut endpoints: BTreeSet<_> = sessions.iter().map(|s| s.endpoint.clone()).collect();
        if sessions.iter().any(|s| s.name.as_deref() == Some(name)) {
            return Err(Error::invalid("name", "session is already active"));
        }
        self.update_ledger(key.mode, |ledger| {
            let persisted = self.settings_store.load_current()?;
            if self.force_mock != Some(false) {
                verify_backend_mode(Some(key.mode), persisted.backend_mode)?;
            }
            let max = persisted.defaults.max_concurrent_sessions;
            let registry = self.account_store.load()?;
            if registry.get(&key.id).is_none()
                || (context.auth == AuthMode::OAuth2 && registry.active_id != key.id)
                || (key.id == ADC_ACCOUNT_ID && context.auth != persisted.auth_mode)
            {
                return Err(Error::invalid(
                    "account_id",
                    "account mismatch; refresh panel",
                ));
            }
            let mut accounted = BTreeSet::new();
            let mut unknown = 0;
            for row in ledger.sessions.iter().filter(|row| row.is_active()) {
                if row.account_id != key.id
                    && self
                        .real_backend
                        .binding_identity(&row.account_id)?
                        .as_deref()
                        != Some(&identity)
                {
                    continue;
                }
                if row.name == name {
                    return Err(Error::invalid("name", "session is already tracked"));
                }
                accounted.insert((row.account_id.as_str(), row.name.as_str()));
                if let Some(endpoint) = &row.endpoint {
                    endpoints.insert(endpoint.clone());
                } else {
                    unknown += 1;
                }
            }
            let claims = self.ledger_store.active_claims()?;
            let mut outstanding = 0;
            for claim in claims.iter().filter(|claim| claim.identity == identity) {
                if claim.name == name {
                    return Err(Error::invalid("name", "session name is already reserved"));
                }
                if !accounted.contains(&(claim.account_id.as_str(), claim.name.as_str())) {
                    outstanding += 1;
                }
            }
            if endpoints.len() + unknown + outstanding >= max as usize {
                return Err(session_quota());
            }
            self.ledger_store.claim(&SessionClaim {
                account_id: key.id.clone(),
                identity,
                name: name.to_owned(),
            })
        })
    }

    pub(super) fn session_name(
        &self,
        context: &AccountContext,
        accelerator: Accelerator,
    ) -> String {
        let state = self.state.lock().unwrap();
        let mut used = state
            .samples
            .get(&context.key)
            .into_iter()
            .flat_map(|s| &s.live)
            .filter_map(|s| s.name.clone())
            .collect::<Vec<_>>();
        used.extend(
            state
                .reservations
                .get(&context.key)
                .into_iter()
                .flatten()
                .cloned(),
        );
        generate_session_name(accelerator.as_str(), &used)
    }

    pub(super) fn allocate(
        &self,
        context: &AccountContext,
        spec: &ProvisionSpec,
        policy: GuardPolicy,
        defaults: &Defaults,
        cancel: &CancelToken,
        on_event: &mut dyn FnMut(ProvisionEvent),
    ) -> Result<String> {
        let key = &context.key;
        let mut registration = None;
        let outcome = provision_with_tracking(
            context.backend.as_ref(),
            &key.id,
            context.auth,
            &context.state_file,
            &self.data_dir,
            spec,
            SessionLimit {
                max_concurrent: defaults.max_concurrent_sessions,
                reserved: 0,
            },
            cancel,
            &mut |update| {
                registration = self.update_ledger(key.mode, |ledger| {
                    if let AllocationUpdate::Started {
                        started_at_secs,
                        receipt,
                        prior,
                    } = update
                    {
                        if key.mode == BackendMode::Real {
                            let current = self.settings_store.load_current()?;
                            if self.force_mock != Some(false) {
                                verify_backend_mode(Some(key.mode), current.backend_mode)?;
                            }
                            if prior.len() >= current.defaults.max_concurrent_sessions as usize {
                                return Err(session_quota());
                            }
                        }
                        let mut row = tracked_session(
                            context,
                            spec,
                            policy.clone(),
                            None,
                            HardwareProbe::default(),
                            started_at_secs,
                        );
                        row.allocation = Some(AllocationIntent {
                            receipt: receipt.map(str::to_owned),
                            prior_endpoints: prior
                                .iter()
                                .map(|session| session.endpoint.clone())
                                .collect(),
                        });
                        return Ok(Some(ledger.record_session(row).generation));
                    }

                    let Some(index) = ledger.sessions.iter().position(|row| {
                        row.account_id == key.id && Some(row.generation) == registration
                    }) else {
                        return Err(allocation_stopped());
                    };
                    match update {
                        AllocationUpdate::Assigned(endpoint) => {
                            if !ledger.sessions[index].is_active()
                                || ledger.sessions.iter().any(|row| {
                                    row.account_id == key.id
                                        && row.endpoint.as_deref() == Some(endpoint)
                                })
                            {
                                return Err(allocation_stopped());
                            }
                            let generation = ledger.next_generation();
                            let row = &mut ledger.sessions[index];
                            row.endpoint = Some(endpoint.to_owned());
                            row.generation = generation;
                            Ok(Some(generation))
                        }
                        AllocationUpdate::Unassigned => {
                            ledger.sessions.remove(index);
                            Ok(None)
                        }
                        AllocationUpdate::Released => {
                            let row = &mut ledger.sessions[index];
                            row.allocation = None;
                            row.pending_stop = None;
                            row.stopped.get_or_insert(StopRecord {
                                at_secs: now_secs(),
                                reason: StopReason::Provision,
                            });
                            Ok(None)
                        }
                        AllocationUpdate::Pending => {
                            let row = &mut ledger.sessions[index];
                            if row.is_active() {
                                let pending = row
                                    .pending_stop
                                    .get_or_insert_with(|| PendingStop::new(StopReason::Provision));
                                if row.endpoint.is_none() {
                                    pending.last_error = Some(
                                        "allocation endpoint is unconfirmed; inspect the account before retrying"
                                            .into(),
                                    );
                                } else {
                                    row.allocation = None;
                                }
                            }
                            Ok(registration)
                        }
                        AllocationUpdate::Started { .. } => unreachable!(),
                    }
                })?;
                Ok(())
            },
            &mut |event| {
                if !matches!(event, ProvisionEvent::Ready { .. }) {
                    on_event(event);
                }
            },
        )?;
        let endpoint = outcome.endpoint.ok_or_else(|| {
            Error::new(
                ErrorKind::OrphanSuspected,
                "no attributable runtime endpoint",
            )
        })?;
        let region = if context.backend.is_mock() {
            Some("us-central1".to_owned())
        } else {
            read_session(&context.state_file, &spec.name)
                .and_then(|row| row.get("url")?.as_str().map(str::to_owned))
                .and_then(|url| crate::location::region_of_url(&url))
        };
        self.with_endpoint(key, &endpoint, || {
            self.update_ledger(key.mode, |ledger| {
                let row = ledger
                    .target_mut(&key.id, &spec.name, Some(&endpoint))
                    .filter(|row| {
                        Some(row.generation) == registration && row.pending_stop.is_none()
                    })
                    .ok_or_else(allocation_stopped)?;
                row.gpu = outcome.hardware.gpu;
                row.vram_mib = outcome.hardware.vram_mib;
                row.region = region.clone();
                row.below_spec = outcome.below_spec;
                Ok(())
            })?;
            {
                let mut state = self.state.lock().unwrap();
                let sample = state.samples.entry(key.clone()).or_default().make_mut();
                if !sample.live.iter().any(|s| s.endpoint == endpoint) {
                    sample.live.push(ServerSession {
                        name: Some(spec.name.clone()),
                        endpoint: endpoint.clone(),
                        hardware: spec.accelerator.as_str().into(),
                        accelerator: Some(spec.accelerator),
                        shape: if spec.high_mem && spec.accelerator.supports_high_mem() {
                            "High-RAM"
                        } else {
                            "Standard"
                        }
                        .into(),
                        variant: String::new(),
                        status: None,
                        region: region.clone(),
                    });
                }
            }
            let armed = (|| -> Result<()> {
                cancel.check()?;
                let watchdog = if policy.needs_watchdog() {
                    let mut remaining = policy;
                    let now = now_secs();
                    remaining.max_runtime_secs = remaining.max_runtime_secs.map(|limit| {
                        limit.saturating_sub(now.saturating_sub(outcome.started_at_secs))
                    });
                    let pin = self.pin_named_state(context, &spec.name, &endpoint)?;
                    let file = pinned_file(context, pin.as_ref());
                    Some(start_watchdog(
                        context.backend.as_ref(),
                        &key.id,
                        context.auth,
                        &file,
                        &spec.name,
                        &remaining,
                        defaults.watchdog_grace_secs,
                        cancel,
                    )?)
                } else {
                    None
                };
                cancel.check()?;
                self.update_ledger(key.mode, |ledger| {
                    let row = ledger
                        .target_mut(&key.id, &spec.name, Some(&endpoint))
                        .filter(|row| {
                            Some(row.generation) == registration && row.pending_stop.is_none()
                        })
                        .ok_or_else(allocation_stopped)?;
                    if let Some(watchdog) = &watchdog {
                        sync_watchdog_policy(row, watchdog);
                    }
                    row.allocation = None;
                    Ok(())
                })
            })();
            if let Err(error) = armed {
                let _ = self.attempt_stop(context, &spec.name, &endpoint, StopReason::Provision);
                return Err(error);
            }
            Ok(())
        })?;
        Ok(endpoint)
    }

    pub(crate) fn preview_provision_in(
        &self,
        context: &AccountContext,
        req: ProvisionRequest,
    ) -> Result<serde_json::Value> {
        let (defaults, ledger) = {
            let state = self.state.lock().unwrap();
            (
                state.settings_for(context.key.mode).defaults.clone(),
                state.ledger(context.key.mode).clone(),
            )
        };
        let accelerator = req.accelerator.unwrap_or(defaults.accelerator);
        let name = req
            .name
            .unwrap_or_else(|| self.session_name(context, accelerator));
        let high_mem = req.high_mem.unwrap_or(defaults.high_mem);
        let min_vram_mib = req
            .min_vram_mib
            .unwrap_or(defaults.min_vram_mib)
            .filter(|&m| m > 0 && accelerator.is_gpu());
        let spec = ProvisionSpec {
            name,
            accelerator,
            high_mem,
            min_vram_mib,
            max_attempts: req.max_attempts.unwrap_or(defaults.max_attempts),
            retry_delay_secs: defaults.retry_delay_secs,
            wait_for_capacity_secs: req
                .wait_for_capacity_secs
                .unwrap_or(defaults.wait_for_capacity_secs)
                .min(14_400),
            on_exhausted: OnExhausted::StopAndFail,
        };
        spec.validate()?;
        let policy = GuardPolicy {
            max_runtime_secs: req
                .max_runtime_secs
                .unwrap_or(defaults.guard.max_runtime_secs)
                .filter(|&secs| secs != 0),
            idle_timeout_secs: req
                .idle_timeout_secs
                .unwrap_or(defaults.guard.idle_timeout_secs)
                .filter(|&secs| secs != 0),
            max_spend_cu: req
                .max_spend_cu
                .unwrap_or(defaults.guard.max_spend_cu)
                .filter(|&cu| cu != 0.0),
            min_balance_cu: req.min_balance_cu.unwrap_or(defaults.guard.min_balance_cu),
        };
        policy.validate()?;
        let rates = crate::usage::expected_rates_for(
            spec.accelerator,
            spec.high_mem && spec.accelerator.supports_high_mem(),
            spec.min_vram_mib,
            &ledger,
        );
        Ok(serde_json::json!({
            "preview": true,
            "action": "provision",
            "account_id": context.key.id,
            "name": spec.name,
            "accelerator": spec.accelerator,
            "high_mem": spec.high_mem && spec.accelerator.supports_high_mem(),
            "min_vram_mib": spec.min_vram_mib,
            "max_attempts": spec.max_attempts,
            "wait_for_capacity_secs": spec.wait_for_capacity_secs,
            "guard": policy,
            "expected_rates": rates,
        }))
    }

    pub fn start_provision(self: &Arc<Self>, req: ProvisionRequest) -> Result<ProvisionJobView> {
        self.start_provision_in(self.active_context()?, req)
    }

    pub(crate) fn start_provision_in(
        self: &Arc<Self>,
        context: AccountContext,
        req: ProvisionRequest,
    ) -> Result<ProvisionJobView> {
        let defaults = self
            .state
            .lock()
            .unwrap()
            .settings_for(context.key.mode)
            .defaults
            .clone();
        let accelerator = req.accelerator.unwrap_or(defaults.accelerator);
        let name = req
            .name
            .unwrap_or_else(|| self.session_name(&context, accelerator));
        let spec = ProvisionSpec {
            name,
            accelerator,
            high_mem: req.high_mem.unwrap_or(defaults.high_mem),
            min_vram_mib: req
                .min_vram_mib
                .unwrap_or(defaults.min_vram_mib)
                .filter(|&m| m > 0 && accelerator.is_gpu()),
            max_attempts: req.max_attempts.unwrap_or(defaults.max_attempts),
            retry_delay_secs: defaults.retry_delay_secs,
            wait_for_capacity_secs: req
                .wait_for_capacity_secs
                .unwrap_or(defaults.wait_for_capacity_secs)
                .min(14_400),
            on_exhausted: OnExhausted::StopAndFail,
        };
        spec.validate()?;
        let policy = GuardPolicy {
            max_runtime_secs: req
                .max_runtime_secs
                .unwrap_or(defaults.guard.max_runtime_secs)
                .filter(|&secs| secs != 0),
            idle_timeout_secs: req
                .idle_timeout_secs
                .unwrap_or(defaults.guard.idle_timeout_secs)
                .filter(|&secs| secs != 0),
            max_spend_cu: req
                .max_spend_cu
                .unwrap_or(defaults.guard.max_spend_cu)
                .filter(|&cu| cu != 0.0),
            min_balance_cu: req.min_balance_cu.unwrap_or(defaults.guard.min_balance_cu),
        };
        policy.validate()?;
        let reserve = self.reserve(&context, &spec.name, defaults.max_concurrent_sessions)?;
        let is_zh = self
            .state
            .lock()
            .unwrap()
            .settings_for(context.key.mode)
            .locale
            == "zh-CN";
        let view = ProvisionJobView {
            job_id: format!("prov-{}", self.next_seq.fetch_add(1, Ordering::Relaxed)),
            name: spec.name.clone(),
            accelerator,
            done: false,
            last_status: if is_zh {
                "正在启动…"
            } else {
                "Starting…"
            }
            .into(),
            error: None,
        };
        let cancel = CancelToken::new();
        {
            let mut state = self.state.lock().unwrap();
            let jobs = state.jobs.make_mut();
            jobs.retain(|j| !j.view.done || j.account != context.key);
            jobs.push(ManagedJob {
                account: context.key.clone(),
                view: view.clone(),
                cancel: cancel.clone(),
            });
        }
        self.publish();
        let coord = self.clone();
        let id = view.job_id.clone();
        let spawn = thread::Builder::new()
            .name(format!("colab-{id}"))
            .spawn(move || {
                let _reservation = reserve;
                let result =
                    coord.allocate(&context, &spec, policy, &defaults, &cancel, &mut |event| {
                        coord.job_update(&id, format_prov_event(&event, is_zh), None, false);
                    });
                match result {
                    Ok(_) => coord.job_update(
                        &id,
                        if is_zh { "就绪" } else { "Ready" }.into(),
                        None,
                        true,
                    ),
                    Err(e) => coord.job_update(
                        &id,
                        if is_zh {
                            e.localized().1
                        } else {
                            e.localized().0
                        },
                        Some(e.message),
                        true,
                    ),
                }
                coord.schedule_locked(coord.state.lock().unwrap(), context.key, true);
            });
        if let Err(e) = spawn {
            self.job_update(
                &view.job_id,
                "Allocation worker could not start".into(),
                Some(e.to_string()),
                true,
            );
            return Err(e.into());
        }
        Ok(view)
    }

    fn job_update(&self, id: &str, status: String, error: Option<String>, done: bool) {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(job) = state
                .jobs
                .make_mut()
                .iter_mut()
                .find(|j| j.view.job_id == id)
            {
                job.view.last_status = status;
                job.view.error = error;
                job.view.done = done;
            }
        }
        self.publish();
    }

    pub fn cancel_provision(&self, job_id: &str) -> bool {
        self.cancel_provision_checked(job_id, None, None)
            .unwrap_or(false)
    }

    pub(crate) fn cancel_provision_checked(
        &self,
        job_id: &str,
        mode: Option<BackendMode>,
        account: Option<&str>,
    ) -> Result<bool> {
        let state = self.state.lock().unwrap();
        verify_backend_mode(mode, state.settings.backend_mode)?;
        if let Some(job) = state.jobs.iter().find(|job| job.view.job_id == job_id) {
            verify_target_account(mode, account, &job.account)?;
            if !job.view.done {
                job.cancel.cancel();
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(super) fn tracked_session(
    ctx: &AccountContext,
    spec: &ProvisionSpec,
    policy: GuardPolicy,
    endpoint: Option<String>,
    hw: HardwareProbe,
    started_at: u64,
) -> TrackedSession {
    TrackedSession {
        name: spec.name.clone(),
        account_id: ctx.key.id.clone(),
        endpoint,
        generation: 0,
        allocation: None,
        is_orphan: spec.name == "[?]",
        hardware: None,
        accelerator: spec.accelerator,
        high_mem: spec.high_mem,
        gpu: hw.gpu,
        vram_mib: hw.vram_mib,
        region: None,
        drive_connected_at: None,
        policy,
        spend: SpendMeterState::new(started_at),
        watchdog: None,
        stopped: None,
        pending_stop: None,
        measured_rate_cu_per_hour: None,
        below_spec: false,
    }
}

pub(super) fn format_prov_event(ev: &ProvisionEvent, zh: bool) -> String {
    match ev {
        ProvisionEvent::EndpointRecorded { .. } | ProvisionEvent::Allocated { .. } => if zh {
            "正在检查 GPU…"
        } else {
            "Checking the GPU…"
        }
        .into(),
        ProvisionEvent::Allocating {
            attempt,
            max_attempts,
        } => {
            if zh {
                format!("正在申请 GPU（第 {attempt}/{max_attempts} 次）…")
            } else {
                format!("Requesting a GPU (try {attempt}/{max_attempts})…")
            }
        }
        ProvisionEvent::AllocationFailed { attempt, message } => {
            if zh {
                format!("第 {attempt} 次申请失败")
            } else {
                format!("Try {attempt} failed: {message}")
            }
        }
        ProvisionEvent::WaitingForCapacity {
            accelerator,
            refused,
            waited_secs,
            max_wait_secs,
            ..
        } => {
            let acc = accelerator.as_str();
            if zh {
                format!(
                    "暂无空闲 {acc}（第 {refused} 次等待，已等 {waited_secs}/{max_wait_secs} 秒）…"
                )
            } else {
                format!(
                    "Waiting for free {acc} (attempt {refused}, {waited_secs}/{max_wait_secs}s)…"
                )
            }
        }
        ProvisionEvent::Probed { gpu, vram_mib, .. } => format!(
            "{} {} ({} MiB)",
            if zh { "已检测" } else { "Checked" },
            gpu.as_deref().unwrap_or("CPU/TPU"),
            vram_mib.unwrap_or(0)
        ),
        ProvisionEvent::Rejected {
            vram_mib,
            min_vram_mib,
            ..
        } => {
            let got = vram_mib.unwrap_or(0);
            if zh {
                format!("显存 {got} MiB，不够 {min_vram_mib} MiB，正在重试…")
            } else {
                format!("Got {got} MiB, need {min_vram_mib} MiB. Trying again…")
            }
        }
        ProvisionEvent::Releasing { .. } => if zh {
            "正在释放…"
        } else {
            "Releasing…"
        }
        .into(),
        ProvisionEvent::Reconciling { .. } => if zh {
            "正在检查外部会话…"
        } else {
            "Checking external sessions…"
        }
        .into(),
        ProvisionEvent::CleanupPending { .. } => if zh { "正在停止…" } else { "Stopping…" }.into(),
        ProvisionEvent::Retrying { delay_secs, .. } => {
            if zh {
                format!("{delay_secs} 秒后重试…")
            } else {
                format!("Retrying in {delay_secs}s…")
            }
        }
        ProvisionEvent::Ready { .. } => if zh { "就绪" } else { "Ready" }.into(),
        ProvisionEvent::Failed { message } => {
            if zh {
                "启动失败".into()
            } else {
                format!("Failed: {message}")
            }
        }
    }
}
