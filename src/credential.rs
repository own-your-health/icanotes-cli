//! A patient's API key and secret, as the portal's "FHIR API Access" page
//! generates them: one vault entry per (profile, patient),
//! `<storage name>/icanotes/<patient id>` (the profile's storage name, which a
//! rename leaves alone), in icanotes' one-key vault (cli-common
//! `pk_cli_auth::vault`), so the whole CLI reads one keychain item.
//!
//! ICANotes shows the secret once and takes both in the query string, so
//! neither is ever printed, logged, put in a plain file or taken from argv,
//! and every text that could carry a request URL is redacted
//! ([`crate::redact`]).

use pk_cli_auth::profile::{remove_vault_leftover, vault_leftovers};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::{Held, KeyState, QuietLoad, Vault, KEY_UNUSABLE};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{ProfileName, StoredProfile};
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::Secret;
use serde::{Deserialize, Serialize};

use crate::commands::BIN;
use crate::redact::Redactor;

/// The entry's shape. A release refuses an entry with a newer one rather
/// than read it in its own shape and write it back.
pub const FORMAT: u32 = 1;

/// What follows the storage name in the vault entry of a patient at an
/// organization.
pub fn entry(organization: &str, patient: &str) -> String {
    format!("{}/{}", encode(organization), encode(patient))
}

fn encode(part: &str) -> String {
    part.replace('%', "%25").replace('/', "%2F")
}

/// The patient id in an [`entry`].
fn patient_of(entry: &str) -> String {
    let patient = entry.rsplit('/').next().unwrap_or(entry);
    patient.replace("%2F", "/").replace("%25", "%")
}

/// The key and secret. No `Debug` that shows either.
#[derive(Clone, Serialize, Deserialize)]
pub struct Credential {
    pub format: u32,
    pub user_key: String,
    pub user_secret: String,
    /// The id ICANotes' `PatientID` answered for this key.
    pub patient_id: String,
    pub stored_at: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("format", &self.format)
            .field("patient_id", &"…")
            .finish_non_exhaustive()
    }
}

/// A key and secret not yet tied to a patient.
#[derive(Clone)]
pub struct KeyPair {
    pub user_key: String,
    pub user_secret: String,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyPair(..)")
    }
}

const SHAPE: &str = "the API key and secret are the single-line values the portal's FHIR API Access page shows, with no spaces";

impl KeyPair {
    /// Check a key and secret without quoting either in an error.
    pub fn new(key: &str, secret: &str) -> Result<Self, CliError> {
        let ok =
            |v: &str| !v.is_empty() && v.len() <= 1000 && v.bytes().all(|b| b.is_ascii_graphic());
        let key = key.trim();
        let secret = secret.trim();
        if !ok(key) || !ok(secret) {
            return Err(CliError::Usage(SHAPE.into()));
        }
        Ok(KeyPair {
            user_key: key.into(),
            user_secret: secret.into(),
        })
    }

    /// `<key>:<secret>`, or the key and the secret on two lines, as
    /// `--stdin` and `--from-env` take them. A key holds no colon; a secret
    /// may.
    pub fn parse(text: &Secret) -> Result<Self, CliError> {
        let text = text.expose().trim();
        let split = text
            .split_once('\n')
            .or_else(|| text.split_once(':'))
            .ok_or_else(|| {
                CliError::Usage(
                    "give the API key and secret as `<key>:<secret>`, or on two lines".into(),
                )
            })?;
        Self::new(split.0, split.1)
    }

    pub fn redactor(&self) -> Redactor {
        Redactor::new([self.user_key.as_str(), self.user_secret.as_str()])
    }

    pub fn into_credential(self, patient_id: String, stored_at: String) -> Credential {
        Credential {
            format: FORMAT,
            user_key: self.user_key,
            user_secret: self.user_secret,
            patient_id,
            stored_at,
        }
    }
}

impl Credential {
    /// A vault entry's text as a key: `None` for one that does not read. The
    /// format is looked at first, so one a newer release wrote in another shape is
    /// its own error and is never taken for damage: ICANotes shows a secret once,
    /// and that release can still read it.
    fn read(text: &Secret) -> Result<Option<Self>, CliError> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text.expose()) else {
            return Ok(None);
        };
        if v["format"].as_u64().is_some_and(|f| f > u64::from(FORMAT)) {
            return Err(CliError::Auth(
                "the stored API key was written by a newer release of icanotes".into(),
            )
            .because(Reason::CredentialUnreadable)
            .with_remedy("run `icanotes self-update`"));
        }
        Ok(serde_json::from_value(v).ok())
    }

    pub fn pair(&self) -> KeyPair {
        KeyPair {
            user_key: self.user_key.clone(),
            user_secret: self.user_secret.clone(),
        }
    }

    pub fn redactor(&self) -> Redactor {
        Redactor::new([self.user_key.as_str(), self.user_secret.as_str()])
    }
}

/// A vault entry's file name ends so.
const ENTRY_EXTENSION: &str = "pkv";

/// The API keys, one per profile and patient, and the lock held around every
/// write and removal.
pub struct Keys {
    pub vault: Vault,
    pub lock: RefreshLock,
}

impl Keys {
    /// Keys in `vault`, with the lock beside it: a test's.
    pub fn with_vault(vault: Vault) -> Self {
        let lock = RefreshLock::at(vault.dir().join("../token-refresh.lock"));
        Keys { vault, lock }
    }

    /// What is stored as `entry` for the profile. An entry that can never be
    /// read is [`Held::Lost`], which names the command that removes it alone and
    /// quotes nothing of it. A keychain that did not give the vault's key is an
    /// error, and so is a key a newer release stored: the entry is fine.
    pub fn held(&self, profile: &StoredProfile, entry: &str) -> Result<Held<Credential>, CliError> {
        let held = self
            .vault
            .held(&profile.storage().entry(entry), Credential::read)?;
        Ok(held.map_lost(|e| remedied(e, profile.name(), &patient_of(entry))))
    }

    /// The key, for a command that sends it: one that cannot be used is an
    /// error.
    pub fn get(
        &self,
        profile: &StoredProfile,
        entry: &str,
    ) -> Result<Option<Credential>, CliError> {
        self.held(profile, entry)?.into_result()
    }

    pub fn put(
        &self,
        profile: &StoredProfile,
        entry: &str,
        key: &Credential,
    ) -> Result<(), CliError> {
        self.vault
            .put_json(&profile.storage().entry(entry), key)
            .map_err(lost_key)
    }

    /// Whether a key could be stored, asked before one is read or generated:
    /// the lock is free and the keychain gives the vault's key.
    pub fn before_signin(&self) -> Result<(), CliError> {
        self.vault.before_signin().map_err(lost_key)?;
        self.lock.before_signin()
    }

    /// Delete the profile's `entries`, with the lock held, and say how many
    /// there were. By name, not by listing the vault, so it needs no vault key:
    /// `auth logout` and `profiles remove` work with the key lost and raise no
    /// keychain dialog.
    pub fn delete(&self, profile: &StoredProfile, entries: &[String]) -> Result<usize, CliError> {
        let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
        self.vault.remove_entries(profile.storage(), &entries)
    }

    /// Delete what the vault still has under the profile's storage name, with the
    /// lock held: a key of v0.1.3 whose config write never came. Only when the
    /// vault's key is at hand without a dialog; `None` when it is not, and
    /// nothing was looked for.
    pub fn sweep(&self, gone: &StoredProfile) -> Result<Option<usize>, CliError> {
        match self.vault.load_key_quietly() {
            Ok(QuietLoad::Loaded) => Ok(Some(self.vault.remove_owned(gone)?.removed)),
            Ok(QuietLoad::Empty | QuietLoad::EmptyLocked) => Ok(Some(0)),
            _ => Ok(None),
        }
    }

    /// How many keys the vault holds, whoever's. Reads no keychain item.
    pub fn count(&self) -> usize {
        let files = std::fs::read_dir(self.vault.dir()).into_iter().flatten();
        let entry =
            |f: &std::fs::DirEntry| f.path().extension().is_some_and(|e| e == ENTRY_EXTENSION);
        files.flatten().filter(entry).count()
    }

    /// The vault's part of `profiles leftovers`.
    pub fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        vault_leftovers(&self.vault, args, &[], found).map_err(lost_key)
    }

    /// Read the vault's key, which the removal of a leftover needs: lost or not
    /// given, nothing of it goes.
    pub fn read_key(&self) -> Result<(), CliError> {
        match self.vault.read_key()? {
            KeyState::Lost(e) => Err(lost_key(e)),
            KeyState::NoEntries | KeyState::Read => Ok(()),
        }
    }

    /// Delete the entries counted in `left`, which no profile has.
    pub fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        let removed = self
            .lock
            .forget(|| remove_vault_leftover(&self.vault, left));
        removed.map(drop).map_err(lost_key)
    }

    /// Remove every API key and the vault's key, for every `--config` (`auth
    /// reset`), and say how many entries went.
    pub fn clear(&self) -> Result<usize, CliError> {
        self.lock.forget(|| self.vault.clear())
    }
}

/// A lost entry's error with icanotes' own command as its remedy.
fn remedied(e: CliError, profile: &ProfileName, patient: &str) -> CliError {
    match e.reason() {
        Some(KEY_UNUSABLE) => lost_key(e),
        _ => e.with_remedy(format!(
            "`{BIN} auth logout --profile {profile} --patient {patient}`, then store that patient's API \
             key again"
        )),
    }
}

/// The error of a lost vault key, naming icanotes' own way out.
pub fn lost_key(e: CliError) -> CliError {
    match e.reason() {
        Some(KEY_UNUSABLE) => e.with_remedy(format!(
            "`{BIN} auth reset` removes every API key icanotes stored and the vault's key, for every --config; then store them again"
        )),
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_reads_in_either_form() {
        let a = KeyPair::parse(&Secret::new("key-one:secret-one\n")).unwrap();
        assert_eq!(
            (a.user_key.as_str(), a.user_secret.as_str()),
            ("key-one", "secret-one")
        );
        let b = KeyPair::parse(&Secret::new("key-two\nsec:ret\n")).unwrap();
        assert_eq!(
            (b.user_key.as_str(), b.user_secret.as_str()),
            ("key-two", "sec:ret")
        );
    }

    #[test]
    fn a_bad_pair_is_a_usage_error_that_quotes_nothing() {
        for bad in [
            "only-one-part",
            "has space:secret-x",
            ":secret-x",
            "key-x:",
            "key-x\n",
        ] {
            let err = KeyPair::parse(&Secret::new(bad)).err().unwrap();
            assert_eq!(err.exit_code(), 2, "{bad}");
            let m = err.to_string();
            assert!(
                !m.contains("secret-x") && !m.contains("key-x") && !m.contains("has space"),
                "{m}"
            );
        }
    }

    #[test]
    fn debug_shows_neither_value() {
        let c = KeyPair::new("key-one", "secret-one")
            .unwrap()
            .into_credential("1001".into(), "2020-01-01T00:00:00Z".into());
        let d = format!("{c:?} {:?}", c.pair());
        assert!(
            !d.contains("key-one") && !d.contains("secret-one") && !d.contains("1001"),
            "{d}"
        );
    }

    #[test]
    fn entries_cannot_collide() {
        assert_eq!(entry("icanotes", "1001"), "icanotes/1001");
        assert_ne!(entry("b/c", "d"), entry("b", "c/d"));
    }

    #[test]
    fn the_credential_round_trips_and_a_newer_format_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Keys::with_vault(Vault::new(
            pk_cli_auth::vault::MemoryKeys::new(),
            dir.path().join("vault"),
        ));
        let profiles: pk_cli_config::profile::Profiles =
            serde_json::from_str(r#"{"adult1":{}}"#).unwrap();
        let adult1 = profiles
            .stored(&ProfileName::parse("adult1").unwrap())
            .unwrap();
        let name = entry("icanotes", "1001");
        assert!(keys.get(&adult1, &name).unwrap().is_none());
        let c = KeyPair::new("key-one", "secret-one")
            .unwrap()
            .into_credential("1001".into(), "2020-01-01T00:00:00Z".into());
        keys.put(&adult1, &name, &c).unwrap();
        // The entry an earlier release reads and writes.
        assert_eq!(keys.vault.names().unwrap(), ["adult1/icanotes/1001"]);
        assert_eq!(
            keys.get(&adult1, &name).unwrap().unwrap().user_key,
            "key-one"
        );
        let mut newer = c.clone();
        newer.format = FORMAT + 1;
        keys.put(&adult1, &name, &newer).unwrap();
        assert_eq!(keys.get(&adult1, &name).unwrap_err().exit_code(), 3);
        // Of another shape too: it is not damage, and nothing says to remove it.
        let shape = format!(r#"{{"format":{},"keys":["synthetic-x"]}}"#, FORMAT + 1);
        keys.vault
            .put("adult1/icanotes/1001", &Secret::new(shape))
            .unwrap();
        let e = keys.held(&adult1, &name).map(drop).unwrap_err();
        assert_eq!(e.remedy(), Some("run `icanotes self-update`"));
        assert!(!e.to_string().contains("synthetic-x"), "{e}");
        // One that is not an API key is named by the command that removes it.
        keys.vault
            .put("adult1/icanotes/1001", &Secret::new("not-a-key"))
            .unwrap();
        let e = keys.get(&adult1, &name).unwrap_err();
        assert!(
            e.remedy()
                .unwrap()
                .contains("auth logout --profile adult1 --patient 1001"),
            "{e}"
        );
        assert!(!e.to_string().contains("not-a-key"), "{e}");
    }
}
