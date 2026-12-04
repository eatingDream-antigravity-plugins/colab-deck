use super::{classify_failure, CliCommand, RealCliBackend};
use crate::accounts::{validate_account_id, ADC_ACCOUNT_ID};
use crate::error::{Error, ErrorKind, Result};
use crate::host::ExecResult;
use crate::settings::AuthMode;
use crate::util::{
    lock_file, open_private_nofollow, read_private_bounded, write_atomic_private, CancelToken,
    PrivateDir, MAX_CREDENTIAL_BYTES, MAX_STATE_BYTES,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const CREDENTIAL_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, Eq)]
pub(super) struct CredentialSource {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

impl CredentialSource {
    pub(super) fn read(path: PathBuf) -> Result<Self> {
        let unavailable = || {
            Error::new(
                ErrorKind::AuthRequired,
                "configure a private credentials.json for this account or use the local gcloud ADC store for the default ADC account",
            )
        };
        let file = open_private_nofollow(&path).map_err(|_| unavailable())?;
        let meta = file.metadata().map_err(|_| unavailable())?;
        if !meta.is_file() {
            return Err(unavailable());
        }
        if meta.len() > MAX_CREDENTIAL_BYTES {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "credentials.json exceeds 256 KiB limit",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(Error::new(
                    ErrorKind::AuthRequired,
                    "credentials.json must not be group- or world-accessible (chmod 0600)",
                ));
            }
        }
        Ok(Self {
            path,
            modified: meta.modified().map_err(|_| unavailable())?,
            len: meta.len(),
        })
    }
}

#[derive(Clone)]
pub(crate) struct VerifiedCredentials {
    source: CredentialSource,
    authorized_user: bool,
    valid: Arc<AtomicBool>,
    verified_at: Instant,
    directory: Arc<PrivateDir>,
    pub(crate) identity: String,
}

impl VerifiedCredentials {
    pub(crate) fn env(&self) -> Vec<(String, String)> {
        vec![(
            "GOOGLE_APPLICATION_CREDENTIALS".into(),
            self.directory
                .path()
                .join("credentials.json")
                .to_string_lossy()
                .into_owned(),
        )]
    }

    pub(crate) fn invalidate(&self) {
        self.valid.store(false, Ordering::Relaxed);
    }
}

fn bound_identity(path: &Path) -> Result<Option<String>> {
    match read_private_bounded(path, MAX_STATE_BYTES) {
        Ok(raw) => {
            let (_, email): (AuthMode, String) = serde_json::from_slice(&raw).map_err(|_| {
                Error::new(
                    ErrorKind::AuthRequired,
                    "account credential binding is invalid",
                )
            })?;
            Ok(Some(email))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::new(
            ErrorKind::AuthRequired,
            "cannot read account credential binding",
        )),
    }
}

fn whoami_identity(out: &ExecResult) -> Result<String> {
    if out.code != Some(0) || !out.stderr.trim().is_empty() {
        return Err(Error::new(
            classify_failure(out).kind,
            "Colab CLI could not verify the account credentials",
        ));
    }
    let mut identities = out
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("Email:"))
        .map(str::trim);
    match (identities.next(), identities.next()) {
        (Some(email), None)
            if email.contains('@') && email.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(email.to_ascii_lowercase())
        }
        _ => Err(Error::new(
            ErrorKind::AuthRequired,
            "Colab CLI could not verify a single credential email; check the userinfo.email scope",
        )),
    }
}

impl RealCliBackend {
    pub(crate) fn invalidate_credentials(&self, account_id: Option<&str>) {
        let mut cache = self.credentials.lock().unwrap();
        if let Some(account_id) = account_id {
            cache.remove(account_id);
        } else {
            cache.clear();
        }
    }

    pub(crate) fn binding_identity(&self, account_id: &str) -> Result<Option<String>> {
        let file = self
            .accounts
            .cli_state_file(account_id)
            .with_file_name("credential-binding.json");
        Ok(bound_identity(&file)?.map(|email| email.to_ascii_lowercase()))
    }

    pub(crate) fn verified_env(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        cancel: &CancelToken,
    ) -> Result<VerifiedCredentials> {
        self.host.require_external_io()?;
        cancel.check()?;
        self.verified_env_with(account_id, auth_mode, |credentials| {
            let out = self.run_command(
                AuthMode::Adc,
                None,
                &CliCommand::Whoami,
                None,
                15,
                cancel,
                credentials.env(),
            )?;
            whoami_identity(&out)
        })
    }

    pub(super) fn verified_env_with(
        &self,
        account_id: &str,
        auth_mode: AuthMode,
        verify: impl FnOnce(&VerifiedCredentials) -> Result<String>,
    ) -> Result<VerifiedCredentials> {
        validate_account_id(account_id)?;
        let slot = self
            .credentials
            .lock()
            .unwrap()
            .entry(account_id.to_owned())
            .or_default()
            .clone();
        // Coalesce concurrent whoami calls for this account only.
        let mut cache = slot.lock().unwrap();
        let previous = cache.take();
        let state = self.accounts.cli_state_file(account_id);
        let profile = self
            .accounts
            .load()?
            .get(account_id)
            .cloned()
            .ok_or_else(|| Error::new(ErrorKind::AuthRequired, "account profile is missing"))?;
        if account_id != ADC_ACCOUNT_ID && auth_mode != profile.auth_mode {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "account authentication mode changed",
            ));
        }
        let profile_file = state.with_file_name("credentials.json");
        let source = if auth_mode == AuthMode::OAuth2 {
            // The Colab CLI uses one OS keyring entry for OAuth2. An authorized-user
            // ADC file pins the OAuth identity through both whoami and the actual command.
            CredentialSource::read(profile_file).map_err(|e| {
                if e.message.contains("chmod 0600") || e.message.contains("256 KiB") {
                    e
                } else {
                    Error::new(
                        ErrorKind::AuthRequired,
                        "OAuth2 requires an account-specific authorized-user credentials.json; the shared OS keyring cannot pin the account",
                    )
                }
            })?
        } else if account_id != ADC_ACCOUNT_ID
            || !fs::symlink_metadata(&profile_file)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            CredentialSource::read(profile_file)?
        } else {
            let path = if let Some(path) = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS") {
                PathBuf::from(path)
            } else if let Some(path) = std::env::var_os("CLOUDSDK_CONFIG") {
                PathBuf::from(path).join("application_default_credentials.json")
            } else {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".config/gcloud/application_default_credentials.json")
            };
            CredentialSource::read(path)?
        };
        let binding = state.with_file_name("credential-binding.json");
        let matches_profile = |email: &str| {
            profile
                .email
                .as_ref()
                .is_none_or(|e| e.eq_ignore_ascii_case(email))
        };
        let bound = bound_identity(&binding)?;
        if let Some(previous) = previous.filter(|previous| {
            previous.source == source
                && previous.valid.load(Ordering::Relaxed)
                && previous.verified_at.elapsed() < CREDENTIAL_TTL
                && matches_profile(&previous.identity)
                && bound
                    .as_ref()
                    .is_some_and(|email| email.eq_ignore_ascii_case(&previous.identity))
        }) {
            if auth_mode != AuthMode::OAuth2 || previous.authorized_user {
                *cache = Some(previous.clone());
                return Ok(previous);
            }
        }
        let creds = read_private_bounded(&source.path, MAX_CREDENTIAL_BYTES)
            .map_err(|_| Error::new(ErrorKind::AuthRequired, "cannot read account credentials"))?;
        if source != CredentialSource::read(source.path.clone())? {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "credentials changed during verification; retry",
            ));
        }
        let config: Value = serde_json::from_slice(&creds).map_err(|_| {
            Error::new(
                ErrorKind::AuthRequired,
                "account credentials are not valid JSON",
            )
        })?;
        let credential_type = config["type"].as_str();
        let authorized_user = credential_type == Some("authorized_user");
        let self_contained = authorized_user
            || credential_type == Some("service_account")
            || (credential_type == Some("impersonated_service_account")
                && matches!(
                    config["source_credentials"]["type"].as_str(),
                    Some("authorized_user" | "service_account")
                ));
        if !self_contained || (auth_mode == AuthMode::OAuth2 && !authorized_user) {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "ADC requires a self-contained user or service-account file. OAuth2 requires authorized-user credentials.",
            ));
        }
        let directory = Arc::new(PrivateDir::new(&std::env::temp_dir(), "adc")?);
        write_atomic_private(&directory.path().join("credentials.json"), &creds)?;
        let mut verified = VerifiedCredentials {
            source,
            authorized_user,
            valid: Arc::new(AtomicBool::new(true)),
            verified_at: Instant::now(),
            directory,
            identity: String::new(),
        };
        let identity = verify(&verified)?;
        if !matches_profile(&identity) {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "Colab credential email differs from the account profile",
            ));
        }
        let _binding_lock = lock_file(&binding.with_extension("lock"))?;
        if verified.source != CredentialSource::read(verified.source.path.clone())? {
            return Err(Error::new(
                ErrorKind::AuthRequired,
                "credentials changed during verification; retry",
            ));
        }
        match bound_identity(&binding)? {
            Some(email) if !email.eq_ignore_ascii_case(&identity) => {
                return Err(Error::new(
                    ErrorKind::AuthRequired,
                    "Colab credential differs from the account's saved credential binding",
                ));
            }
            Some(_) => {}
            None => write_atomic_private(&binding, &serde_json::to_vec(&(auth_mode, &identity))?)?,
        }
        verified.verified_at = Instant::now();
        verified.identity = identity;
        *cache = Some(verified.clone());
        Ok(verified)
    }
}
