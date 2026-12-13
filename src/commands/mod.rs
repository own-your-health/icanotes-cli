//! Command implementations. `main` builds a [`Ctx`] and dispatches; the
//! tests build one over a vault with an in-memory key, a scratch config and
//! a stand-in for the browser window.

pub mod api;
pub mod auth;
pub mod config;
pub mod documents;
pub mod orgs;
pub mod patients;
pub mod profiles;
pub mod records;

use std::path::PathBuf;
use std::time::Duration;

use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::Vault;
use pk_cli_config::profile::{ProfileName, Profiles, StorageName, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::{CliError, CommonArgs};
use pk_cli_secrets::CredentialStore;
use pk_med_records::{require_profile, EarlierSignIns};

use crate::cli::PatientArgs;
use crate::client::{Api, Fetch, Reqwest};
use crate::config::{Config, Grant, ProfileSettings, ORG_ID};
use crate::credential::{Credential, Keys};
use crate::login::Window;
use crate::ratelimit::RateLimiter;

pub const BIN: &str = "icanotes";
pub const REPO: &str = "own-your-health/icanotes-cli";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What a patient and their practice do before icanotes can read anything:
/// named by `info`, `auth status` and every missing-key error.
pub const SETUP_DOC: &str =
    "https://github.com/own-your-health/icanotes-cli/blob/main/docs/registration.md";

/// `info`'s `setup`: the doc, and how many keys each profile records. It
/// reads the config file alone, never the vault or the Keychain, so `info`
/// stays free of prompts. `configured` is true when at least one profile
/// records a key. A config, or a profile's settings, that does not read is
/// reported as `error` (in place of `keys` for a profile), not fatal.
pub fn setup_state(config: Option<PathBuf>) -> serde_json::Value {
    let mut v = serde_json::json!({ "doc": SETUP_DOC });
    match ConfigStore::new(BIN).with_override(config).load::<Config>() {
        Ok(c) => {
            let logins: Vec<serde_json::Value> = c
                .profiles
                .names()
                .map(|p| match c.profiles.settings::<ProfileSettings>(p) {
                    Ok(s) => serde_json::json!({ "profile": p.as_str(), "keys": s.grants.len() }),
                    Err(e) => serde_json::json!({ "profile": p.as_str(), "error": e.message() }),
                })
                .collect();
            v["configured"] = logins
                .iter()
                .any(|l| l["keys"].as_u64().is_some_and(|k| k > 0))
                .into();
            v["logins"] = logins.into();
        }
        Err(e) => {
            v["configured"] = false.into();
            v["error"] = e.message().into();
        }
    }
    v
}

/// Names the keychain service a run uses instead of `piekstra.icanotes`.
/// For the test suite and for dogfooding: a service that holds nothing reads
/// as signed out without a keychain prompt. With it, the vault lives beside
/// the config file (`vault/<service>/`), so a test's entries never meet the
/// real vault's key, a sign-in uses a browser profile that is not kept, and
/// the kept ones are left alone.
pub const KEYCHAIN_SERVICE_ENV: &str = "ICANOTES_KEYCHAIN_SERVICE";

/// Removes a profile's kept browser profile; whether there was one.
pub type ForgetBrowser = Box<dyn Fn(&StorageName) -> Result<bool, CliError>>;

/// Makes the transport for one run.
pub type MakeFetch = Box<dyn Fn() -> Result<Box<dyn Fetch>, CliError>>;

pub struct Ctx {
    pub common: CommonArgs,
    pub store: ConfigStore,
    /// `--profile`, before it is checked against the config.
    pub profile: Option<String>,
    pub keys: Keys,
    pub fetch: MakeFetch,
    pub window: Window,
    pub forget_browser: ForgetBrowser,
    /// Where the request window is kept between runs (none: in memory).
    pub rate_file: Option<PathBuf>,
}

impl Ctx {
    /// The binary's context: icanotes' vault (or one under
    /// `ICANOTES_KEYCHAIN_SERVICE`), `~/.config/icanotes`, reqwest, and
    /// Chrome in the profile's own browser profile.
    pub fn for_binary(
        common: CommonArgs,
        config: Option<PathBuf>,
        profile: Option<String>,
    ) -> Result<Self, CliError> {
        let store = ConfigStore::new(BIN).with_override(config);
        let dir = store
            .path()?
            .parent()
            .map(|d| d.to_path_buf())
            .ok_or_else(|| CliError::Other("the config path has no directory".into()))?;
        let service = keychain_override();
        let hermetic = service.is_some();
        let keys = match service {
            Some(service) => Keys::with_vault(Vault::new(
                CredentialStore::new(service.clone()),
                dir.join("vault").join(&service),
            )),
            None => Keys {
                vault: Vault::for_binary(BIN)?,
                lock: RefreshLock::for_binary(BIN)?,
            },
        };
        Ok(Ctx {
            common,
            store,
            profile,
            keys,
            fetch: Box::new(|| Ok(Box::new(Reqwest::new(BIN, VERSION)?) as Box<dyn Fetch>)),
            window: crate::login::chrome_window(hermetic),
            forget_browser: Box::new(move |storage| match hermetic {
                true => Ok(false),
                false => pk_cli_browser::forget_named_profile(BIN, storage).map_err(CliError::from),
            }),
            rate_file: Some(dir.join("rate.json")),
        })
    }

    pub fn json(&self) -> bool {
        self.common.json
    }

    /// The config, its hosts checked ([`Config::check`]).
    pub fn config(&self) -> Result<Config, CliError> {
        let c: Config = self.store.load()?;
        c.check()?;
        Ok(c)
    }

    /// The config as stored, for `config show|set|unset` to show and fix.
    pub fn config_unchecked(&self) -> Result<Config, CliError> {
        self.store.load()
    }

    /// Change the config as it is now and write it, as one step no other
    /// icanotes comes between. Its grants carry patient ids: it is written
    /// owner-only and whole.
    pub fn update<T>(
        &self,
        change: impl FnOnce(&mut Config) -> Result<T, CliError>,
    ) -> Result<T, CliError> {
        self.store.update(change)
    }

    /// The profiles in the config as it is now.
    pub fn configured(&self) -> Result<Profiles, CliError> {
        Ok(self.config_unchecked()?.profiles)
    }

    /// The profile this command runs as: `--profile`, which must be given and
    /// configured. There is no default. icanotes has had profiles from its
    /// first release.
    pub fn profile(&self, config: &Config) -> Result<StoredProfile, CliError> {
        let given = self.profile.as_deref();
        require_profile(given, &config.profiles, BIN, EarlierSignIns::Never)
    }

    /// The profile's settings as they are now, whatever it was renamed to; `None`
    /// once it was removed, also when one of its name was added since.
    pub fn current(
        &self,
        p: &StoredProfile,
    ) -> Result<Option<(ProfileName, ProfileSettings)>, CliError> {
        let profiles = self.configured()?;
        let Ok(name) = profiles.holder(p) else {
            return Ok(None);
        };
        let s = profiles.settings(&name)?;
        Ok(Some((name, s)))
    }

    pub fn settings(
        &self,
        config: &Config,
        profile: &StoredProfile,
    ) -> Result<ProfileSettings, CliError> {
        config.profiles.settings(profile.name())
    }

    /// The API client for this run, waiting at most `max_wait` for a window.
    pub fn api(&self, config: &Config, max_wait: Duration) -> Result<Api, CliError> {
        let quiet = self.common.quiet;
        let rate = RateLimiter::new(
            self.rate_file.clone(),
            max_wait,
            Box::new(move |m| {
                if !quiet {
                    eprintln!("{m}");
                }
            }),
        );
        Ok(Api::new(config.api_base(), (self.fetch)()?, rate))
    }

    /// The profile's patient `who` names, with its stored key.
    pub fn grant(
        &self,
        config: &Config,
        profile: &StoredProfile,
        who: &PatientArgs,
    ) -> Result<(Grant, Credential), CliError> {
        if let Some(org) = who.org.as_deref() {
            if org != ORG_ID {
                return Err(CliError::Usage(format!(
                    "`{org}` is not an organization icanotes reaches (only `{ORG_ID}`)"
                )));
            }
        }
        let settings = self.settings(config, profile)?;
        let grant = settings
            .pick(who.patient.as_deref(), profile.name().as_str())?
            .clone();
        let cred = self.keys.get(profile, &grant.entry())?.ok_or_else(|| {
            let profile = profile.name();
            CliError::Auth(format!(
                "profile {profile} lists the patient but holds no key for them"
            ))
            .because(pk_cli_core::Reason::NoCredential)
            .with_remedy(format!(
                "run `{BIN} auth login --browser --profile {profile}` again"
            ))
        })?;
        Ok((grant, cred))
    }

    pub fn note(&self, msg: impl AsRef<str>) {
        if !self.common.quiet {
            eprintln!("{}", msg.as_ref());
        }
    }
}

fn keychain_override() -> Option<String> {
    std::env::var(KEYCHAIN_SERVICE_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// An error as one line for stderr, its remedy after it, for a command
/// whose stdout already carries its output.
pub fn report(e: &CliError) {
    eprintln!("error: {e}");
}

/// Minutes as a duration.
pub fn minutes(m: u64) -> Duration {
    Duration::from_secs(m.saturating_mul(60))
}
