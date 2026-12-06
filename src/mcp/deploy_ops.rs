//! Plugin catalog management, deployment lease recovery, and deployment initiation.

use super::coordinator::{
    allocation_stopped, pinned_file, AccountContext, AccountKey, ColabCoordinator,
    CoordinatorState, ManagedRun,
};
use crate::cli::{valid_endpoint, validate_session_name};
use crate::error::{Error, ErrorKind, Result};
use crate::plugins::{
    cancel_vm_run, validate_plugin_id, vm_run_alive, InstalledPlugin, PluginLoadError,
    PluginRunInfo, RunEndpointInfo,
};
use crate::provision::{OnExhausted, ProvisionSpec};
use crate::sessions::{DeployRunLease, DeployRunMetadata, LedgerData, PersistedRunEndpoint};
use crate::settings::{Accelerator, BackendMode};
use crate::tunnel::TunnelSpec;
use crate::util::{now_millis, now_secs, redact_secrets, CancelToken};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

impl ColabCoordinator {
    pub fn list_plugins(&self) -> Arc<Vec<InstalledPlugin>> {
        self.state.lock().unwrap().plugins.data.clone()
    }

    pub fn list_plugin_errors(&self) -> Arc<Vec<PluginLoadError>> {
        self.state.lock().unwrap().plugin_errors.data.clone()
    }

    pub fn reload_plugins(&self) -> Arc<Vec<InstalledPlugin>> {
        let fp_before = self.plugin_store.fingerprint();
        let catalog = self.plugin_store.scan();
        let fp_after = self.plugin_store.fingerprint();
        let fp = (fp_after == fp_before).then_some(fp_after);
        let plugins = Arc::new(catalog.plugins);
        let errors = Arc::new(catalog.errors);
        {
            let mut state = self.state.lock().unwrap();
            state.plugins.set_arc(plugins.clone());
            state.plugin_errors.set_arc(errors);
            state.plugins_fingerprint = fp;
        }
        self.publish();
        plugins
    }

    pub(super) fn reload_plugins_if_changed(&self) -> bool {
        let fp_before = self.plugin_store.fingerprint();
        {
            let state = self.state.lock().unwrap();
            if state.plugins_fingerprint.as_ref() == Some(&fp_before) {
                return false;
            }
        }
        let catalog = self.plugin_store.scan();
        let fp_after = self.plugin_store.fingerprint();
        let fp = (fp_after == fp_before).then_some(fp_after);
        let mut state = self.state.lock().unwrap();
        state.plugins.set(catalog.plugins);
        state.plugin_errors.set(catalog.errors);
        state.plugins_fingerprint = fp;
        true
    }

    pub(crate) fn confirm_drive_access_in(
        &self,
        ctx: &AccountContext,
        session: &str,
    ) -> Result<()> {
        validate_session_name(session)?;
        self.drive_consents.confirm(&ctx.key.id, session)
    }

    pub fn install_plugin_dir(&self, path: &Path) -> Result<InstalledPlugin> {
        let _write = self.config_write.lock().unwrap();
        let installed = self.plugin_store.install_from_dir(path)?;
        self.reload_plugins();
        Ok(installed)
    }

    pub fn install_plugin_git(&self, url: &str) -> Result<InstalledPlugin> {
        let _write = self.config_write.lock().unwrap();
        if self.state.lock().unwrap().settings.backend_mode == BackendMode::Mock {
            return Err(Error::invalid(
                "action",
                "Git installation requires real backend mode",
            ));
        }
        let installed = self.plugin_store.install_from_git(&self.host, url)?;
        self.reload_plugins();
        Ok(installed)
    }

    pub fn remove_plugin(&self, id: &str) -> Result<bool> {
        let _write = self.config_write.lock().unwrap();
        let removed = self.plugin_store.remove(id)?;
        if removed {
            self.reload_plugins();
        }
        Ok(removed)
    }

    pub(super) fn restore_deploys(&self) {
        let _registration = self.deploy_registration.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let restored = state
            .real_ledger
            .deployments
            .iter()
            .flat_map(|(endpoint, deployment)| {
                deployment
                    .runs
                    .iter()
                    .filter_map(|(id, lease)| {
                        let meta = lease.metadata.as_ref()?;
                        if !valid_endpoint(endpoint)
                            || validate_plugin_id(id).is_err()
                            || validate_session_name(&meta.session).is_err()
                            || state.runs.iter().any(|run| run.info.run_id == *id)
                        {
                            return None;
                        }
                        let key = AccountKey {
                            mode: BackendMode::Real,
                            id: lease.account_id.clone(),
                        };
                        let context = self.context(&state, key)?;
                        let endpoints = meta
                            .endpoints
                            .iter()
                            .map(|ep| RunEndpointInfo {
                                id: ep.id.clone(),
                                label: ep.label.clone(),
                                kind: ep.kind.clone(),
                                remote_port: ep.remote_port,
                                path: ep.path.clone(),
                                health: ep.health.clone(),
                                tunnel_id: None,
                                local_url: None,
                            })
                            .collect();
                        let batch = meta.batch.unwrap_or_else(|| {
                            state
                                .plugins
                                .iter()
                                .find(|p| p.manifest.id == meta.plugin_id)
                                .is_some_and(|p| p.manifest.run.batch)
                        });
                        Some(ManagedRun {
                            context,
                            info: PluginRunInfo {
                                run_id: id.clone(),
                                plugin_id: meta.plugin_id.clone(),
                                session: meta.session.clone(),
                                created: meta.created,
                                endpoint: Some(endpoint.clone()),
                                state: "running".into(),
                                stage: None,
                                progress: None,
                                message: "Reattaching to remote deployment…".into(),
                                outputs: BTreeMap::new(),
                                log_tail: Vec::new(),
                                endpoints,
                                started_at_secs: meta.started_at_secs,
                                drive_step: None,
                                drive_consent_url: None,
                            },
                            cancel: CancelToken::new(),
                            pinned: None,
                            worker_active: false,
                            needs_recovery_check: true,
                            had_secrets: meta.had_secrets,
                            batch,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        if !restored.is_empty() {
            state.runs.make_mut().extend(restored);
        }
    }

    pub(super) fn sync_completed_leases(&self) {
        let mut state = self.state.lock().unwrap();
        let CoordinatorState {
            real_ledger,
            mock_ledger,
            runs,
            ..
        } = &mut *state;
        let has_stale = runs.iter().any(|run| {
            if !run.active() || run.worker_active {
                return false;
            }
            let Some(endpoint) = &run.info.endpoint else {
                return false;
            };
            let ledger: &LedgerData = match run.context.key.mode {
                BackendMode::Mock => mock_ledger,
                BackendMode::Real => real_ledger,
            };
            ledger
                .deployments
                .get(endpoint)
                .is_none_or(|deployment| !deployment.runs.contains_key(&run.info.run_id))
        });
        if !has_stale {
            return;
        }
        for run in runs
            .make_mut()
            .iter_mut()
            .filter(|run| run.active() && !run.worker_active)
        {
            let Some(endpoint) = &run.info.endpoint else {
                continue;
            };
            let ledger: &LedgerData = match run.context.key.mode {
                BackendMode::Mock => mock_ledger,
                BackendMode::Real => real_ledger,
            };
            if ledger
                .deployments
                .get(endpoint)
                .is_none_or(|deployment| !deployment.runs.contains_key(&run.info.run_id))
            {
                run.info.state = "stopped".into();
                run.info.message = "Session ended.".into();
                run.cancel.cancel();
                run.pinned = None;
            }
        }
    }

    pub(super) fn check_recovered_deploys(self: &Arc<Self>, ctx: &AccountContext, now: u64) {
        let runs = {
            let state = self.state.lock().unwrap();
            let Some(sample) = state.samples.get(&ctx.key) else {
                return;
            };
            state
                .runs
                .iter()
                .filter(|run| {
                    run.context.key == ctx.key
                        && run.needs_recovery_check
                        && !run.worker_active
                        && run.info.state == "running"
                        && run.info.endpoint.as_ref().is_some_and(|ep| {
                            sample.live.iter().any(|row| &row.endpoint == ep)
                                && state
                                    .real_ledger
                                    .deployments
                                    .get(ep)
                                    .and_then(|deployment| deployment.runs.get(&run.info.run_id))
                                    .is_some_and(|lease| {
                                        now.saturating_sub(lease.registered_at_secs) >= 15
                                    })
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        for mut run in runs {
            let Some(endpoint) = run.info.endpoint.clone() else {
                continue;
            };
            let run_id = run.info.run_id.clone();
            let result = self.with_endpoint(&ctx.key, &endpoint, || {
                if run.cancel.is_cancelled() {
                    return Ok(false);
                }
                self.require_deploy_lease(ctx.key.mode, &endpoint, &run_id)?;
                let pin = self.pin_named_state(ctx, &run.info.session, &endpoint)?;
                let file = pinned_file(ctx, pin.as_ref());
                let backend = ctx.backend.as_ref();
                if vm_run_alive(
                    backend,
                    &ctx.key.id,
                    ctx.auth,
                    &file,
                    &run.info.session,
                    &run_id,
                    &self.shutdown,
                )? {
                    let pin_arc = pin.map(Arc::new);
                    run.pinned = pin_arc.clone();
                    self.update_run(&run_id, |entry| {
                        entry.needs_recovery_check = false;
                        entry.worker_active = true;
                        entry.pinned = pin_arc;
                    });
                    return Ok(true);
                }
                cancel_vm_run(
                    backend,
                    &ctx.key.id,
                    ctx.auth,
                    &file,
                    &run.info.session,
                    &run_id,
                )?;
                self.release_deploy_lease(ctx.key.mode, &endpoint, &run_id)?;
                self.update_run(&run_id, |entry| {
                    if entry.info.state == "running" {
                        entry.info.state = "failed".into();
                        entry.info.message =
                            "Recovered deployment worker is no longer active".into();
                    }
                    entry.needs_recovery_check = false;
                });
                Ok(false)
            });
            match result {
                Ok(true) => {
                    let coord = self.clone();
                    let spawn_res = thread::Builder::new()
                        .name(format!("colab-recover-{run_id}"))
                        .spawn(move || {
                            coord.follow_recovered_deploy(&mut run);
                        });
                    if spawn_res.is_err() {
                        self.update_run(&run_id, |entry| {
                            entry.worker_active = false;
                            if entry.info.state == "running" {
                                entry.needs_recovery_check = true;
                                entry.info.message =
                                    "Recovered — retrying status check on next refresh.".into();
                            }
                        });
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    self.record_sample_error(ctx, &error);
                }
            }
        }
    }

    pub(super) fn release_deploy_lease(
        &self,
        mode: BackendMode,
        endpoint: &str,
        run_id: &str,
    ) -> Result<()> {
        self.update_ledger(mode, |ledger| {
            if let Some(deployment) = ledger.deployments.get_mut(endpoint) {
                deployment.runs.remove(run_id);
                if deployment.runs.is_empty() {
                    ledger.deployments.remove(endpoint);
                }
            }
            Ok(())
        })
    }

    pub(super) fn require_deploy_lease(
        &self,
        mode: BackendMode,
        endpoint: &str,
        run_id: &str,
    ) -> Result<()> {
        let has_lease = |ledger: &LedgerData| {
            ledger
                .deployments
                .get(endpoint)
                .is_some_and(|deployment| deployment.runs.contains_key(run_id))
        };
        let active = match mode {
            BackendMode::Real => has_lease(&self.ledger_store.load()?),
            BackendMode::Mock => has_lease(&self.state.lock().unwrap().mock_ledger),
        };
        active.then_some(()).ok_or_else(allocation_stopped)
    }

    pub(crate) fn preview_deploy_in(
        &self,
        ctx: &AccountContext,
        plugin_id: &str,
        session: Option<String>,
        accelerator: Option<Accelerator>,
        inputs: BTreeMap<String, Value>,
        stop_on_failure: bool,
    ) -> Result<Value> {
        validate_plugin_id(plugin_id)?;
        let plugin = self
            .list_plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .cloned()
            .ok_or_else(|| Error::invalid("plugin_id", "plugin is not installed"))?;
        let (settings, token, ledger) = {
            let state = self.state.lock().unwrap();
            (
                state.settings_for(ctx.key.mode).clone(),
                state.hf_token.clone(),
                state.ledger(ctx.key.mode).clone(),
            )
        };
        if settings.disabled_plugins.iter().any(|id| id == plugin_id) {
            return Err(Error::invalid(
                "plugin_id",
                format!("plugin '{plugin_id}' is disabled in settings"),
            ));
        }
        let (_env, secrets) = plugin.manifest.resolve_inputs(&inputs, token.as_deref())?;
        let mut seen_ports = BTreeSet::new();
        let endpoints = plugin
            .manifest
            .endpoints
            .iter()
            .map(|ep| {
                let port = plugin
                    .manifest
                    .resolve_endpoint_port(ep, &inputs)
                    .ok_or_else(|| {
                        Error::invalid("port", "plugin endpoint requires a valid non-reserved port")
                    })?;
                if !seen_ports.insert(port) {
                    return Err(Error::invalid(
                        "port",
                        "plugin endpoints resolve to duplicate VM ports",
                    ));
                }
                Ok(serde_json::json!({
                    "id": ep.id,
                    "label": ep.label.get(&settings.locale),
                    "kind": ep.kind,
                    "remote_port": port,
                    "path": ep.path,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        let accelerator = accelerator
            .or(plugin.manifest.provision.accelerator)
            .unwrap_or(Accelerator::G4);
        let needs_gpu = plugin.bundled && plugin_id == "llama-cpp";
        if needs_gpu && !accelerator.is_gpu() {
            return Err(Error::invalid(
                "accelerator",
                "llama-cpp requires a GPU accelerator",
            ));
        }
        let created = session.is_none();
        let name = session.unwrap_or_else(|| self.session_name(ctx, accelerator));
        validate_session_name(&name)?;
        let min_vram_mib = (plugin.manifest.provision.min_vram_mib > 0)
            .then_some(plugin.manifest.provision.min_vram_mib);
        let high_mem = plugin.manifest.provision.high_mem && accelerator.supports_high_mem();
        let rates = crate::usage::expected_rates_for(accelerator, high_mem, min_vram_mib, &ledger);
        let needs_drive = plugin.manifest.needs_drive();
        let redacted_inputs: BTreeMap<String, Value> = inputs
            .into_iter()
            .map(|(k, v)| {
                let is_secret = plugin
                    .manifest
                    .inputs
                    .iter()
                    .any(|f| f.id == k && matches!(f.kind, crate::plugins::InputKind::Secret));
                if is_secret {
                    (k, Value::String("[redacted]".into()))
                } else {
                    (k, v)
                }
            })
            .collect();
        Ok(serde_json::json!({
            "preview": true,
            "action": "deploy",
            "account_id": ctx.key.id,
            "plugin_id": plugin_id,
            "session": name,
            "creates_runtime": created,
            "accelerator": accelerator,
            "high_mem": high_mem,
            "min_vram_mib": min_vram_mib,
            "stop_on_failure": stop_on_failure,
            "endpoints": endpoints,
            "inputs": redacted_inputs,
            "uses_secrets": !secrets.is_empty(),
            "needs_drive": needs_drive,
            "drive_warning": needs_drive.then_some("This plugin requests Google Drive access. Everything running in the runtime will be able to read and modify your Google Drive while mounted."),
            "expected_rates": rates,
        }))
    }

    pub fn deploy_plugin(
        self: &Arc<Self>,
        plugin_id: &str,
        session: Option<String>,
        accelerator: Option<Accelerator>,
        inputs: BTreeMap<String, Value>,
    ) -> Result<PluginRunInfo> {
        self.deploy_plugin_in(
            self.pin_context(session.as_deref())?,
            plugin_id,
            session,
            accelerator,
            inputs,
            false,
        )
    }

    pub(crate) fn deploy_plugin_in(
        self: &Arc<Self>,
        ctx: AccountContext,
        plugin_id: &str,
        session: Option<String>,
        accelerator: Option<Accelerator>,
        inputs: BTreeMap<String, Value>,
        stop_on_failure: bool,
    ) -> Result<PluginRunInfo> {
        validate_plugin_id(plugin_id)?;
        let plugin = self
            .list_plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .cloned()
            .ok_or_else(|| Error::invalid("plugin_id", "plugin is not installed"))?;
        let (settings, token) = {
            let state = self.state.lock().unwrap();
            (
                state.settings_for(ctx.key.mode).clone(),
                state.hf_token.clone(),
            )
        };
        if settings.disabled_plugins.iter().any(|id| id == plugin_id) {
            return Err(Error::invalid(
                "plugin_id",
                format!("plugin '{plugin_id}' is disabled in settings"),
            ));
        }
        let (env, secrets) = plugin.manifest.resolve_inputs(&inputs, token.as_deref())?;
        let had_secrets = !secrets.is_empty();
        let endpoints = plugin
            .manifest
            .endpoints
            .iter()
            .map(|ep| {
                let port = plugin
                    .manifest
                    .resolve_endpoint_port(ep, &inputs)
                    .ok_or_else(|| {
                        Error::invalid("port", "plugin endpoint requires a valid non-reserved port")
                    })?;
                let spec = TunnelSpec {
                    account_id: ctx.key.id.clone(),
                    auth_mode: ctx.auth,
                    endpoint: None,
                    session: session.clone().unwrap_or_else(|| "provision".into()),
                    local_port: port,
                    remote_port: port,
                    health_path: ep.health.clone(),
                };
                spec.validate()?;
                Ok(RunEndpointInfo {
                    id: ep.id.clone(),
                    label: ep.label.get(&settings.locale),
                    kind: ep.kind.clone(),
                    remote_port: port,
                    path: ep.path.clone(),
                    health: ep.health.clone(),
                    tunnel_id: None,
                    local_url: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let accelerator = accelerator
            .or(plugin.manifest.provision.accelerator)
            .unwrap_or(Accelerator::G4);
        if endpoints
            .iter()
            .map(|ep| ep.remote_port)
            .collect::<BTreeSet<_>>()
            .len()
            != endpoints.len()
        {
            return Err(Error::invalid(
                "port",
                "plugin endpoints resolve to duplicate VM ports",
            ));
        }
        let needs_gpu = plugin.bundled && plugin_id == "llama-cpp";
        if needs_gpu && !accelerator.is_gpu() {
            return Err(Error::invalid(
                "accelerator",
                "llama-cpp requires a GPU accelerator",
            ));
        }
        let created = session.is_none();
        let name = session.unwrap_or_else(|| self.session_name(&ctx, accelerator));
        validate_session_name(&name)?;
        let spec = ProvisionSpec {
            name: name.clone(),
            accelerator,
            high_mem: plugin.manifest.provision.high_mem,
            min_vram_mib: (plugin.manifest.provision.min_vram_mib > 0)
                .then_some(plugin.manifest.provision.min_vram_mib),
            max_attempts: settings.defaults.max_attempts,
            retry_delay_secs: settings.defaults.retry_delay_secs,
            wait_for_capacity_secs: settings.defaults.wait_for_capacity_secs,
            on_exhausted: OnExhausted::StopAndFail,
        };
        let reserve = if created {
            spec.validate()?;
            Some(self.reserve(&ctx, &name, settings.defaults.max_concurrent_sessions)?)
        } else {
            None
        };
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let run_id = format!("run-{}-{}-{seq}", std::process::id(), now_millis());
        let mut info = PluginRunInfo {
            run_id: run_id.clone(),
            plugin_id: plugin_id.into(),
            session: name,
            created,
            endpoint: None,
            state: "running".into(),
            stage: Some("detect".into()),
            progress: Some(0.0),
            message: "Preparing…".into(),
            outputs: BTreeMap::new(),
            log_tail: Vec::new(),
            endpoints,
            started_at_secs: now_secs(),
            drive_step: None,
            drive_consent_url: None,
        };
        let cancel = CancelToken::new();
        let target = if created {
            None
        } else {
            let live = self.live_named_session(&ctx, &info.session, &self.shutdown)?;
            if needs_gpu
                && live
                    .accelerator
                    .is_some_and(|accelerator| !accelerator.is_gpu())
            {
                return Err(Error::invalid(
                    "accelerator",
                    "llama-cpp requires a GPU runtime",
                ));
            }
            Some(live.endpoint)
        };
        let batch = plugin.manifest.run.batch;
        let registration = self.deploy_registration.lock().unwrap();
        let pinned = if let Some(endpoint) = target {
            info.endpoint = Some(endpoint.clone());
            self.with_endpoint(&ctx.key, &endpoint, || {
                let pin = self.pin_named_state(&ctx, &info.session, &endpoint)?;
                self.register_deploy_with_batch(&ctx, &info, &endpoint, false, had_secrets, batch)?;
                Ok(pin.map(Arc::new))
            })?
        } else {
            None
        };
        let run = ManagedRun {
            context: ctx,
            info: info.clone(),
            cancel,
            pinned,
            worker_active: true,
            needs_recovery_check: false,
            had_secrets,
            batch,
        };
        {
            let mut state = self.state.lock().unwrap();
            let runs = state.runs.make_mut();
            runs.retain(|r| r.worker_active || r.active() || r.context.key != run.context.key);
            runs.push(run.clone());
        }
        drop(registration);
        self.publish();
        let coord = self.clone();
        let mut worker_run = run.clone();
        let spawn = thread::Builder::new()
            .name(format!("colab-{run_id}"))
            .spawn(move || {
                let run = &mut worker_run;
                let result = coord.run_deploy(
                    run,
                    &plugin,
                    spec,
                    settings.defaults,
                    reserve,
                    env,
                    &secrets,
                );
                if let Err(error) = result {
                    let mut cancelled = run.cancel.is_cancelled();
                    coord.update_run(&run.info.run_id, |entry| {
                        cancelled = entry.cancel.is_cancelled();
                        if entry.info.state == "running" {
                            entry.info.state = "cancelling".into();
                            entry.info.message = "Cleaning up…".into();
                        }
                    });
                    let cleanup = coord.cleanup_run(run, run.info.created && stop_on_failure);
                    coord.update_run(&run.info.run_id, |entry| {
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
                        entry.info.message = redact_secrets(
                            &cleanup.err().map_or(error.message.clone(), |e| {
                                format!("{}. Cleanup: {}", error.message, e.message)
                            }),
                            &secrets,
                        );
                        if entry.info.state != "cancel_failed" {
                            entry.pinned = None;
                        }
                    });
                }
            });
        if let Err(e) = spawn {
            let cleanup = self.cleanup_run(&run, false);
            self.update_run(&run_id, |run| {
                run.worker_active = false;
                if run.info.state == "stopped" {
                    return;
                }
                run.info.state = if cleanup.is_ok() {
                    "failed"
                } else {
                    "cancel_failed"
                }
                .into();
                run.info.message = cleanup.err().map_or_else(
                    || "Deployment worker could not start".into(),
                    |error| {
                        format!(
                            "Deployment worker could not start. Cleanup: {}",
                            error.message
                        )
                    },
                );
            });
            return Err(e.into());
        }
        Ok(info)
    }

    // Register before launching anything on the endpoint. The lease survives a
    // coordinator crash because the detached VM worker may still be active.
    #[cfg(test)]
    pub(super) fn register_deploy(
        &self,
        ctx: &AccountContext,
        run: &PluginRunInfo,
        endpoint: &str,
        created: bool,
        had_secrets: bool,
    ) -> Result<()> {
        self.register_deploy_with_batch(ctx, run, endpoint, created, had_secrets, false)
    }

    pub(super) fn register_deploy_with_batch(
        &self,
        ctx: &AccountContext,
        run: &PluginRunInfo,
        endpoint: &str,
        created: bool,
        had_secrets: bool,
        batch: bool,
    ) -> Result<()> {
        let key = &ctx.key;
        if key.mode == BackendMode::Mock
            && !created
            && self
                .state
                .lock()
                .unwrap()
                .reservations
                .get(key)
                .is_some_and(|names| names.contains(&run.session))
        {
            return Err(Error::invalid("session", "runtime is still provisioning"));
        }
        self.update_ledger(key.mode, |ledger| {
            let tracked = ledger
                .sessions
                .iter()
                .filter(|row| row.endpoint.as_deref() == Some(endpoint))
                .collect::<Vec<_>>();
            if tracked
                .iter()
                .any(|row| row.stopped.is_some() || row.pending_stop.is_some())
            {
                return Err(Error::new(
                    ErrorKind::SessionGone,
                    "runtime is stopped or pending stop",
                ));
            }
            if key.mode == BackendMode::Real {
                if self.account_store.load()?.get(&key.id).is_none() {
                    return Err(Error::invalid(
                        "account_id",
                        "account mismatch; refresh panel",
                    ));
                }
                if !created
                    && self.ledger_store.active_claims()?.iter().any(|claim| {
                        (claim.account_id == key.id && claim.name == run.session)
                            || tracked.iter().any(|row| {
                                row.account_id == claim.account_id && row.name == claim.name
                            })
                    })
                {
                    return Err(Error::invalid("session", "runtime is still provisioning"));
                }
            }
            let ports = run
                .endpoints
                .iter()
                .map(|endpoint| endpoint.remote_port)
                .collect::<BTreeSet<_>>();
            if ports.len() != run.endpoints.len()
                || ledger.deployments.get(endpoint).is_some_and(|deployment| {
                    deployment
                        .runs
                        .values()
                        .any(|existing| !existing.ports.is_disjoint(&ports))
                })
            {
                return Err(Error::invalid(
                    "port",
                    "a deployment already uses this VM port",
                ));
            }
            let generation = ledger.next_generation();
            let deployment = ledger.deployments.entry(endpoint.to_owned()).or_default();
            deployment.owned |= created;
            deployment.runs.insert(
                run.run_id.clone(),
                DeployRunLease {
                    account_id: key.id.clone(),
                    ports,
                    generation,
                    registered_at_secs: now_secs(),
                    metadata: Some(DeployRunMetadata {
                        session: run.session.clone(),
                        plugin_id: run.plugin_id.clone(),
                        created,
                        started_at_secs: run.started_at_secs,
                        endpoints: run
                            .endpoints
                            .iter()
                            .map(|ep| PersistedRunEndpoint {
                                id: ep.id.clone(),
                                label: ep.label.clone(),
                                kind: ep.kind.clone(),
                                remote_port: ep.remote_port,
                                path: ep.path.clone(),
                                health: ep.health.clone(),
                            })
                            .collect(),
                        had_secrets,
                        batch: Some(batch),
                    }),
                },
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Host;
    use crate::util::PrivateDir;

    #[test]
    fn restore_deploys_respects_authoritative_batch_and_falls_back_for_legacy_none() {
        let root = PrivateDir::new(&std::env::temp_dir(), "restore-batch-option").unwrap();
        let coord =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let ctx = coord.active_context().unwrap();

        // Confirm bundled manifests: notebook-job has batch = true, llama-cpp has batch = false.
        let plugins = coord.list_plugins();
        assert!(
            plugins
                .iter()
                .find(|p| p.manifest.id == "notebook-job")
                .expect("bundled notebook-job")
                .manifest
                .run
                .batch
        );
        assert!(
            !plugins
                .iter()
                .find(|p| p.manifest.id == "llama-cpp")
                .expect("bundled llama-cpp")
                .manifest
                .run
                .batch
        );

        let now = now_secs();
        coord
            .update_ledger(ctx.key.mode, |ledger| {
                let mut insert_lease =
                    |endpoint: &str, run_id: &str, plugin_id: &str, batch: Option<bool>| {
                        let generation = ledger.next_generation();
                        ledger
                            .deployments
                            .entry(endpoint.to_owned())
                            .or_default()
                            .runs
                            .insert(
                                run_id.to_owned(),
                                DeployRunLease {
                                    account_id: ctx.key.id.clone(),
                                    ports: BTreeSet::new(),
                                    generation,
                                    registered_at_secs: now,
                                    metadata: Some(DeployRunMetadata {
                                        session: "c-t4-restore".into(),
                                        plugin_id: plugin_id.into(),
                                        created: false,
                                        started_at_secs: now,
                                        endpoints: Vec::new(),
                                        had_secrets: false,
                                        batch,
                                    }),
                                },
                            );
                    };
                // Persisted Some(false) must stay false even though notebook-job manifest is batch = true.
                insert_lease(
                    "ep-explicit-false",
                    "run-explicit-false",
                    "notebook-job",
                    Some(false),
                );
                // Persisted None (legacy metadata) must fall back to the installed manifest (batch = true).
                insert_lease("ep-legacy-none", "run-legacy-none", "notebook-job", None);
                // Persisted Some(true) must stay true even though llama-cpp manifest is batch = false.
                insert_lease(
                    "ep-explicit-true",
                    "run-explicit-true",
                    "llama-cpp",
                    Some(true),
                );
                // Persisted None for non-batch manifest falls back to false.
                insert_lease("ep-legacy-service", "run-legacy-service", "llama-cpp", None);
                Ok(())
            })
            .unwrap();
        coord.shutdown();

        let restarted =
            ColabCoordinator::with_host(root.path().to_owned(), Some(false), Host::denied());
        let batch_for = |run_id: &str| {
            restarted
                .state
                .lock()
                .unwrap()
                .runs
                .iter()
                .find(|r| r.info.run_id == run_id)
                .map(|r| r.batch)
                .unwrap_or_else(|| panic!("missing restored run {run_id}"))
        };
        assert!(!batch_for("run-explicit-false"));
        assert!(batch_for("run-legacy-none"));
        assert!(batch_for("run-explicit-true"));
        assert!(!batch_for("run-legacy-service"));
        restarted.shutdown();
    }
}
