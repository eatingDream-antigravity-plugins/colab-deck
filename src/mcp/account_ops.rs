//! Settings updates, account registry & OAuth2 departure guard, tunnels, and Hugging Face search/inspect.

use super::coordinator::{
    account_mismatch, next_version, oauth_in_use, require_same_endpoint, session_not_found,
    AccountContext, AccountKey, ColabCoordinator,
};
use crate::accounts::{AccountProfile, AccountRegistry, ADC_ACCOUNT_ID};
use crate::cli::{validate_session_name, ColabBackend, ServerSession};
use crate::error::{Error, Result};
use crate::hf::{list_gguf_files, search_gguf_models, HfModel};
use crate::quant::{preview_for_accelerator, FitChoice};
use crate::sessions::{LedgerData, TrackedSession, WatchdogState};
use crate::settings::{Accelerator, AuthMode, BackendMode, Settings, SettingsPatch};
use crate::tunnel::{TunnelInfo, TunnelSpec};
use crate::util::{now_secs, CancelToken, DiskStamp};
use serde_json::{json, Value};
use std::sync::Arc;

impl ColabCoordinator {
    pub(super) fn live_endpoint(
        &self,
        ctx: &AccountContext,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<String> {
        self.live_named_session(ctx, name, cancel)
            .map(|session| session.endpoint)
    }

    pub(super) fn live_named_session(
        &self,
        ctx: &AccountContext,
        name: &str,
        cancel: &CancelToken,
    ) -> Result<ServerSession> {
        validate_session_name(name)?;
        let session = ctx
            .backend
            .sessions(&ctx.key.id, ctx.auth, &ctx.state_file, cancel)?
            .into_iter()
            .find(|s| s.name.as_deref() == Some(name))
            .ok_or_else(session_not_found)?;
        if let Some(expected) = ctx.hinted_endpoint(name) {
            require_same_endpoint(expected, &session.endpoint)?;
        }
        Ok(session)
    }

    pub(super) fn open_pinned_tunnel(
        &self,
        ctx: &AccountContext,
        spec: TunnelSpec,
    ) -> Result<TunnelInfo> {
        let bin = ctx
            .backend
            .colab_binary()
            .map(|p| p.to_string_lossy().into_owned());
        let credentials = if ctx.backend.is_mock() {
            None
        } else {
            Some(
                self.real_backend
                    .verified_env(&ctx.key.id, ctx.auth, &self.shutdown)?,
            )
        };
        let result = self.tunnels.open_with_env(
            spec,
            ctx.backend.is_mock(),
            bin,
            ctx.state_file.clone(),
            credentials,
        );
        self.publish();
        result
    }

    pub fn open_tunnel(
        &self,
        session: &str,
        local_port: u16,
        remote_port: u16,
        health_path: Option<String>,
    ) -> Result<TunnelInfo> {
        self.open_tunnel_in(
            self.pin_context(Some(session))?,
            session,
            local_port,
            remote_port,
            health_path,
        )
    }

    pub(crate) fn open_tunnel_in(
        &self,
        ctx: AccountContext,
        session: &str,
        local_port: u16,
        remote_port: u16,
        health_path: Option<String>,
    ) -> Result<TunnelInfo> {
        let mut spec = TunnelSpec {
            account_id: ctx.key.id.clone(),
            auth_mode: ctx.auth,
            session: session.to_owned(),
            endpoint: None,
            local_port,
            remote_port,
            health_path,
        };
        spec.validate()?;
        let endpoint = self.live_endpoint(&ctx, session, &self.shutdown)?;
        spec.endpoint = Some(endpoint.clone());
        self.with_endpoint(&ctx.key, &endpoint, || self.open_pinned_tunnel(&ctx, spec))
    }

    pub fn close_tunnel(&self, id: u64) -> bool {
        let closed = self.tunnels.close(id);
        self.publish();
        closed
    }

    pub fn dismiss_tunnel(&self, id: u64) -> bool {
        let dismissed = self.tunnels.dismiss(id);
        if dismissed {
            self.publish();
        }
        dismissed
    }

    pub fn list_tunnels(&self) -> Vec<TunnelInfo> {
        let key = self.state.lock().unwrap().active_key();
        self.tunnels
            .list_for(&key.id, key.mode == BackendMode::Mock)
    }

    pub fn update_settings(self: &Arc<Self>, mut patch: SettingsPatch) -> Result<Settings> {
        let _write = self.config_write.lock().unwrap();
        let previous = (*self.state.lock().unwrap().settings).clone();
        if let Some(mock) = self.force_mock {
            let forced = if mock {
                BackendMode::Mock
            } else {
                BackendMode::Real
            };
            if patch.backend_mode.is_some_and(|mode| mode != forced) {
                return Err(Error::invalid(
                    "backend_mode",
                    "backend mode was fixed at startup",
                ));
            }
            patch.backend_mode = None;
        }
        let mode = patch.backend_mode.unwrap_or(previous.backend_mode);
        let (updated, real_settings, accounts) = if previous.backend_mode == BackendMode::Mock
            && mode == BackendMode::Mock
        {
            (previous.clone().patched(patch)?, None, None)
        } else {
            let (updated, real, settings_stamp, accounts) =
                self.update_ledger(BackendMode::Real, |ledger| {
                    let persisted = self.settings_store.load_current()?;
                    if mode == BackendMode::Mock {
                        if ledger.sessions.iter().any(TrackedSession::is_active)
                            || !ledger.deployments.is_empty()
                            || !self.ledger_store.active_claims()?.is_empty()
                        {
                            return Err(Error::invalid(
                                "backend_mode",
                                "stop real runtimes and finish pending allocations before saving mock mode",
                            ));
                        }
                        let mock = persisted.clone().patched(patch)?;
                        let durable = Settings {
                            backend_mode: BackendMode::Mock,
                            ..persisted
                        };
                        let stamp = self.settings_store.save_stamped(&durable)?;
                        Ok((mock, durable, stamp, None))
                    } else {
                        let next = if previous.backend_mode == BackendMode::Mock {
                            // A switch out of mock restores the real defaults from disk.
                            Settings {
                                backend_mode: BackendMode::Real,
                                ..persisted.clone()
                            }
                        } else {
                            persisted.clone().patched(patch)?
                        };
                        if next.auth_mode != persisted.auth_mode
                            && (!ledger.active_for_account(ADC_ACCOUNT_ID).is_empty()
                                || self
                                    .ledger_store
                                    .active_claims()?
                                    .iter()
                                    .any(|claim| claim.account_id == ADC_ACCOUNT_ID))
                        {
                            return Err(Error::invalid(
                                "auth_mode",
                                "stop tracked ADC-profile runtimes before changing their authentication mode",
                            ));
                        }
                        let accounts = if previous.backend_mode == BackendMode::Mock {
                            Some(self.account_store.load_stamped()?)
                        } else {
                            None
                        };
                        let stamp = self.settings_store.save_stamped(&next)?;
                        let visible = Settings {
                            backend_mode: mode,
                            ..next.clone()
                        };
                        Ok((visible, next, stamp, accounts))
                    }
                })?;
            (updated, Some((real, settings_stamp)), accounts)
        };
        if updated.backend_mode != previous.backend_mode {
            self.tunnels.close_all();
        }
        let mut changed_real_auth = None;
        {
            let mut state = self.state.lock().unwrap();
            if let Some((real, settings_stamp)) = real_settings {
                if real.auth_mode != state.real_settings.auth_mode {
                    self.real_backend
                        .invalidate_credentials(Some(ADC_ACCOUNT_ID));
                    changed_real_auth = Some(real.auth_mode);
                }
                state.real_settings = real;
                state.settings_stamp = settings_stamp;
                state.settings_error = None;
            }
            if let Some((accounts, accounts_stamp)) = accounts {
                state.real_accounts.set(accounts);
                state.accounts_stamp = accounts_stamp;
                state.real_accounts_error = None;
                state.real_guard_enabled = true;
            }
            state.settings.set(updated.clone());
            state.config_changed();
        }
        if let Some(next_auth) = changed_real_auth {
            self.tunnels
                .close_mismatched_auth(ADC_ACCOUNT_ID, next_auth, false);
        }
        self.restore_deploys();
        self.publish();
        self.schedule_active(false);
        Ok(updated)
    }

    pub fn preview_account_switch(&self) -> Value {
        let state = self.state.lock().unwrap();
        let key = state.active_key();
        let live = state
            .samples
            .get(&key)
            .map_or(&[][..], |sample| sample.live.as_slice());
        let ledger = state.ledger(key.mode);
        let managed = ledger.active_for_account(&key.id);
        let now = now_secs();
        let mut watched = Vec::new();
        let mut unwatched = Vec::new();
        for row in managed.iter().filter(|row| row.name != "[?]") {
            let mut entry = json!({
                "name": row.name,
                "hardware": row.accelerator.as_str(),
                "endpoint": row.endpoint,
            });
            let deadline = row
                .watchdog
                .as_ref()
                .and_then(WatchdogState::enforced_deadline_secs);
            let idle = row
                .watchdog
                .as_ref()
                .and_then(WatchdogState::enforced_idle_timeout_secs);
            if deadline.is_some() || idle.is_some() {
                entry["remaining_secs"] = json!(deadline.map(|at| at.saturating_sub(now)));
                watched.push(entry);
            } else {
                unwatched.push(entry);
            }
        }
        let orphans: Vec<_> = live
            .iter()
            .filter(|session| {
                !managed.iter().any(|row| {
                    row.name != "[?]" && row.endpoint.as_deref() == Some(session.endpoint.as_str())
                })
            })
            .map(|session| {
                json!({
                    "endpoint": session.endpoint,
                    "hardware": session.hardware,
                    "external_name": session.name.as_deref().or_else(|| {
                        ledger
                            .observed_for(&key.id, &session.endpoint)
                            .and_then(|o| o.external_name.as_deref())
                    }),
                })
            })
            .collect();
        let closing: Vec<_> = self
            .tunnels
            .list()
            .into_iter()
            .filter(|tunnel| !tunnel.state.is_terminal())
            .map(|tunnel| {
                json!({
                    "id": tunnel.id,
                    "local_url": tunnel.local_url,
                    "session": tunnel.spec.session,
                    "remote_port": tunnel.spec.remote_port,
                })
            })
            .collect();
        json!({
            "open_tunnels": closing.len(),
            "active_sessions": live.len(),
            "closing_tunnels": closing,
            "watched_sessions": watched,
            "unwatched_sessions": unwatched,
            "orphan_sessions": orphans,
        })
    }

    pub fn switch_account(self: &Arc<Self>, account_id: &str) -> Result<AccountRegistry> {
        let _config = self.config_write.lock().unwrap();
        let (mode, default_auth) = {
            let state = self.state.lock().unwrap();
            (state.settings.backend_mode, state.settings.auth_mode)
        };
        let (registry, acct_stamp) = if mode == BackendMode::Mock {
            let mut next = (*self.state.lock().unwrap().mock_accounts).clone();
            next.switch(account_id)?;
            (next, None)
        } else {
            let registry = self.account_store.load()?;
            let auth_of = |profile: &AccountProfile| {
                if profile.id == ADC_ACCOUNT_ID {
                    default_auth
                } else {
                    profile.auth_mode
                }
            };
            let current = registry.active().ok_or_else(account_mismatch)?;
            let target = registry
                .get(account_id)
                .ok_or_else(|| Error::invalid("account_id", "account is not registered"))?;
            let leaving_oauth = current.id != account_id && auth_of(current) == AuthMode::OAuth2;
            if leaving_oauth {
                self.check_live_oauth_departure(&current.id)?;
            }
            if auth_of(target) == AuthMode::OAuth2 {
                self.real_backend
                    .verified_env(account_id, AuthMode::OAuth2, &self.shutdown)?;
            }
            let (saved, stamp) = self.update_ledger(mode, |ledger| {
                let mut latest = self.account_store.load()?;
                if latest.active_id != registry.active_id
                    || latest.get(account_id).is_none_or(|profile| {
                        profile.auth_mode != target.auth_mode || profile.email != target.email
                    })
                    || latest.active().is_none_or(|profile| {
                        profile.auth_mode != current.auth_mode || profile.email != current.email
                    })
                {
                    return Err(Error::invalid(
                        "account_id",
                        "account registry changed; refresh panel",
                    ));
                }
                if leaving_oauth {
                    self.check_oauth_departure_claims(ledger, &current.id)?;
                }
                latest.switch(account_id)?;
                let stamp = self.account_store.save_stamped(&latest)?;
                Ok((latest, stamp))
            })?;
            self.real_backend.invalidate_credentials(None);
            (saved, Some(stamp))
        };
        let keep_auth = registry
            .get(account_id)
            .map(|profile| {
                if profile.id == ADC_ACCOUNT_ID {
                    default_auth
                } else {
                    profile.auth_mode
                }
            })
            .unwrap_or(default_auth);
        self.tunnels
            .close_other_accounts(account_id, keep_auth, mode == BackendMode::Mock);
        self.set_accounts(mode, registry.clone(), None, acct_stamp);
        Ok(registry)
    }

    fn check_live_oauth_departure(&self, account_id: &str) -> Result<()> {
        if !self
            .ledger_store
            .load()?
            .active_for_account(account_id)
            .is_empty()
        {
            return Err(oauth_in_use());
        }
        let file = self.account_store.cli_state_file(account_id);
        if !self
            .real_backend
            .sessions(account_id, AuthMode::OAuth2, &file, &self.shutdown)?
            .is_empty()
        {
            return Err(oauth_in_use());
        }
        Ok(())
    }

    fn check_oauth_departure_claims(&self, ledger: &LedgerData, account_id: &str) -> Result<()> {
        if !ledger.active_for_account(account_id).is_empty()
            || self
                .ledger_store
                .active_claims()?
                .iter()
                .any(|claim| claim.account_id == account_id)
        {
            return Err(oauth_in_use());
        }
        Ok(())
    }

    pub fn add_account(self: &Arc<Self>, profile: AccountProfile) -> Result<AccountRegistry> {
        let _config = self.config_write.lock().unwrap();
        let mode = self.state.lock().unwrap().settings.backend_mode;
        let add = |registry: &mut AccountRegistry| {
            if let Some(existing) = registry.get(&profile.id) {
                if existing.auth_mode != profile.auth_mode || existing.email != profile.email {
                    return Err(Error::invalid(
                        "account_id",
                        "credential bindings are immutable for existing account IDs",
                    ));
                }
            }
            registry.upsert(profile, false)
        };
        let (registry, acct_stamp) = if mode == BackendMode::Mock {
            let mut next = (*self.state.lock().unwrap().mock_accounts).clone();
            add(&mut next)?;
            (next, None)
        } else {
            let (saved, stamp) = self.update_ledger(mode, |_| {
                let mut registry = self.account_store.load()?;
                add(&mut registry)?;
                let stamp = self.account_store.save_stamped(&registry)?;
                Ok((registry, stamp))
            })?;
            (saved, Some(stamp))
        };
        self.set_accounts(mode, registry.clone(), None, acct_stamp);
        Ok(registry)
    }

    pub fn remove_account(self: &Arc<Self>, account_id: &str) -> Result<AccountRegistry> {
        let _config = self.config_write.lock().unwrap();
        let in_use = || {
            Error::invalid(
                "account_id",
                "stop tracked runtimes and plugin runs before removing their account",
            )
        };
        let (mode, default_auth) =
            {
                let state = self.state.lock().unwrap();
                let mode = state.settings.backend_mode;
                if state.reservations.iter().any(|(key, names)| {
                    key.mode == mode && key.id == account_id && !names.is_empty()
                }) || state.runs.iter().any(|r| {
                    r.context.key.mode == mode && r.context.key.id == account_id && r.active()
                }) {
                    return Err(in_use());
                }
                (mode, state.real_settings.auth_mode)
            };
        let (registry, acct_stamp) = if mode == BackendMode::Mock {
            let mut next = {
                let state = self.state.lock().unwrap();
                if !state.mock_ledger.active_for_account(account_id).is_empty() {
                    return Err(in_use());
                }
                (*state.mock_accounts).clone()
            };
            let prev_active = next.active_id.clone();
            next.remove(account_id)?;
            if next.active_id != prev_active {
                let keep_auth = next
                    .active()
                    .map(|profile| {
                        if profile.id == ADC_ACCOUNT_ID {
                            default_auth
                        } else {
                            profile.auth_mode
                        }
                    })
                    .unwrap_or(default_auth);
                self.tunnels
                    .close_other_accounts(&next.active_id, keep_auth, true);
            }
            (next, None)
        } else {
            let previous = self.account_store.load()?;
            let target = previous
                .get(account_id)
                .ok_or_else(|| Error::invalid("account_id", "account is not registered"))?;
            let mut next = previous.clone();
            next.remove(account_id)?;
            let auth = if account_id == ADC_ACCOUNT_ID {
                default_auth
            } else {
                target.auth_mode
            };
            let leaving_oauth = previous.active_id == account_id && auth == AuthMode::OAuth2;
            if leaving_oauth {
                self.check_live_oauth_departure(account_id)?;
            }
            let (registry, stamp) = self.update_ledger(mode, |ledger| {
                let mut registry = self.account_store.load()?;
                if registry.active_id != previous.active_id
                    || registry.get(account_id) != Some(target)
                {
                    return Err(Error::invalid(
                        "account_id",
                        "account registry changed; refresh panel",
                    ));
                }
                if leaving_oauth {
                    self.check_oauth_departure_claims(ledger, account_id)?;
                }
                if !ledger.active_for_account(account_id).is_empty()
                    || ledger.deployments.values().any(|deployment| {
                        deployment
                            .runs
                            .values()
                            .any(|run| run.account_id == account_id)
                    })
                    || self
                        .ledger_store
                        .active_claims()?
                        .iter()
                        .any(|claim| claim.account_id == account_id)
                {
                    return Err(in_use());
                }
                registry.remove(account_id)?;
                let stamp = self.account_store.save_stamped(&registry)?;
                Ok((registry, stamp))
            })?;
            if registry.active_id != previous.active_id {
                let keep_auth = registry
                    .active()
                    .map(|profile| {
                        if profile.id == ADC_ACCOUNT_ID {
                            default_auth
                        } else {
                            profile.auth_mode
                        }
                    })
                    .unwrap_or(default_auth);
                self.tunnels.close_other_accounts(
                    &registry.active_id,
                    keep_auth,
                    mode == BackendMode::Mock,
                );
            }
            self.real_backend.invalidate_credentials(Some(account_id));
            (registry, Some(stamp))
        };
        self.set_accounts(mode, registry.clone(), Some(account_id), acct_stamp);
        Ok(registry)
    }

    fn set_accounts(
        self: &Arc<Self>,
        mode: BackendMode,
        registry: AccountRegistry,
        removed_id: Option<&str>,
        real_stamp: Option<DiskStamp>,
    ) {
        let should_refresh = {
            let mut state = self.state.lock().unwrap();
            let prev_active = state
                .accounts(mode)
                .active()
                .map(|p| (p.id.clone(), p.auth_mode, p.email.clone()));
            let next_active = registry
                .active()
                .map(|p| (p.id.clone(), p.auth_mode, p.email.clone()));
            let cleared_err = mode == BackendMode::Real && state.real_accounts_error.is_some();
            if let Some(id) = removed_id {
                state.samples.remove(&AccountKey {
                    mode,
                    id: id.to_owned(),
                });
            }
            match mode {
                BackendMode::Mock => state.mock_accounts.set(registry),
                BackendMode::Real => {
                    state.real_accounts.set(registry);
                    if let Some(stamp) = real_stamp {
                        state.accounts_stamp = stamp;
                    }
                    state.real_accounts_error = None;
                }
            }
            let active_changed = prev_active != next_active || cleared_err;
            if active_changed {
                state.config_changed();
            }
            active_changed
        };
        self.publish();
        if should_refresh {
            self.schedule_active(false);
        }
    }

    pub fn set_hf_token(&self, token: String) {
        let token = token.trim();
        let next = (!token.is_empty()).then(|| token.to_owned());
        {
            let mut state = self.state.lock().unwrap();
            if state.hf_token != next {
                state.hf_token = next;
                state.hf_token_ver = next_version();
            }
        }
        self.publish();
    }

    pub fn search_hf(&self, query: &str) -> Result<Vec<HfModel>> {
        let (mock, token) = self.hf_context();
        search_gguf_models(&self.host, query, 12, token.as_deref(), mock)
    }

    pub fn inspect_hf(
        &self,
        repo: &str,
        accelerator: Accelerator,
    ) -> Result<(Vec<FitChoice>, Value)> {
        let (mock, token) = self.hf_context();
        let listing = list_gguf_files(&self.host, repo, token.as_deref(), mock)?;
        let fits = preview_for_accelerator(&listing, accelerator, "auto", 0);
        Ok((fits, serde_json::to_value(listing)?))
    }

    fn hf_context(&self) -> (bool, Option<String>) {
        let state = self.state.lock().unwrap();
        (
            state.settings.backend_mode == BackendMode::Mock,
            state.hf_token.clone(),
        )
    }
}
