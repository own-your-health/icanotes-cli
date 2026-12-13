//! `icanotes auth login|set-credential|status|logout|reset`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::Arc;

use pk_cli_auth::profile::{browser_signin, store_signin};
use pk_cli_auth::vault::{Held, KEY_UNUSABLE};
use pk_cli_auth::{AuthLogin, AuthMethod, AuthStatus};
use pk_cli_browser::Confirm;
use pk_cli_config::profile::leftovers::{Leftovers, LeftoversArgs};
use pk_cli_config::profile::StoredProfile;
use pk_cli_core::{output, CliError, Reason};
use serde_json::{json, Value};

use super::{minutes, Ctx, BIN};
use crate::cli::{AuthCmd, LoginArgs, LogoutArgs, SetCredentialArgs, StatusArgs};
use crate::config::{Grant, ProfileSettings, ORG_ID, PORTAL_HOST};
use crate::credential::{lost_key, KeyPair};
use crate::login::{Verdict, Verdicts, WindowRequest};

pub fn run(ctx: &Ctx, cmd: &AuthCmd) -> Result<(), CliError> {
    match cmd {
        AuthCmd::Login(args) => login(ctx, args),
        AuthCmd::SetCredential(args) => set_credential(ctx, args),
        AuthCmd::Status(args) => status(ctx, args),
        AuthCmd::Logout(args) => logout(ctx, args),
        AuthCmd::Reset { force } => reset(ctx, *force),
    }
}

/// A household label: 1 to 32 of `a-z 0-9 - _`, as profile names are.
pub fn check_label(label: Option<&str>) -> Result<(), CliError> {
    if let Some(l) = label {
        let ok = !l.is_empty()
            && l.len() <= 32
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if !ok {
            return Err(CliError::Usage(
                "a --label is 1 to 32 lowercase letters, digits, `-` or `_` (`adult1`)".into(),
            ));
        }
    }
    Ok(())
}

fn login(ctx: &Ctx, args: &LoginArgs) -> Result<(), CliError> {
    if !args.browser {
        return Err(CliError::Usage(
            "`auth login` opens the patient portal in a browser window: pass --browser".into(),
        )
        .with_remedy(format!(
            "run `{BIN} auth login --browser --profile <NAME>`, or store a key generated on the portal with `{BIN} auth set-credential --profile <NAME>`"
        )));
    }
    check_label(args.label.as_deref())?;
    if args.timeout == 0 {
        return Err(CliError::Usage("--timeout is at least 1 minute".into()));
    }
    let config = ctx.config()?;
    let profile = ctx.profile(&config)?;
    // Before the window: a key generated there that could not be stored would
    // be shown once and lost.
    ctx.keys.before_signin()?;
    let url = config.portal_url();
    let host = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| PORTAL_HOST.into());
    // The check inside the window may wait for a request window, but not
    // for long: the page holds a secret it shows once.
    let api = Arc::new(ctx.api(&config, minutes(5))?);
    let verdicts = Arc::new(Verdicts::default());
    let confirm = {
        let api = api.clone();
        let verdicts = verdicts.clone();
        Arc::new(move |pair: &KeyPair| -> Confirm {
            match verdicts.get(pair) {
                Some(Verdict::Works(_)) => return Confirm::Ready,
                Some(Verdict::Refused(why)) => return Confirm::NotYet(why),
                None => {}
            }
            match api.patient_id(pair) {
                Ok(id) => {
                    verdicts.put(pair, Verdict::Works(id));
                    Confirm::Ready
                }
                Err(e) if e.exit_code() == 3 => {
                    let why = "ICANotes refused the key on the page (PatientID)".to_string();
                    verdicts.put(pair, Verdict::Refused(why.clone()));
                    Confirm::NotYet(why)
                }
                Err(e) => Confirm::undecided(e.message().to_string()),
            }
        })
    };
    ctx.note(format!(
        "Opening the patient portal for profile {}. Sign in, open My History, then FHIR API Access, and choose Generate New Credentials. icanotes reads the key off the page and closes the window.",
        profile.name()
    ));
    let capture = || {
        let pair = (ctx.window)(&WindowRequest {
            profile: &profile,
            url: &url,
            host: &host,
            timeout: minutes(args.timeout),
            confirm,
        })?;
        // The window hands over only a key the check accepted, so it has a
        // patient id; ask once more only if the window was a stand-in.
        let patient_id = match verdicts.accepted(&pair) {
            Some(id) => id,
            None => api.patient_id(&pair)?,
        };
        Ok((pair, patient_id))
    };
    let grant = browser_signin(
        &ctx.keys.lock,
        || ctx.configured(),
        &profile,
        capture,
        |_, (pair, id)| store(ctx, &profile, args.label.clone(), pair, id, "browser"),
        &ctx.forget_browser,
    )?;
    report_stored(ctx, &profile, &grant, true);
    Ok(())
}

fn set_credential(ctx: &Ctx, args: &SetCredentialArgs) -> Result<(), CliError> {
    check_label(args.label.as_deref())?;
    if let Some(id) = &args.patient_id {
        if !pk_med_fhir::is_id(id) {
            return Err(CliError::Usage(
                "--patient-id is 1 to 256 of A-Z a-z 0-9 - .".into(),
            ));
        }
    }
    if args.source.stdin && args.source.from_env.is_some() {
        return Err(CliError::Usage("pass one of --stdin and --from-env".into()));
    }
    let config = ctx.config()?;
    let profile = ctx.profile(&config)?;
    // Before the secret is read: what cannot be stored is not asked for.
    ctx.keys.before_signin()?;
    let secret = args
        .source
        .read(Some("ICANotes API key and secret, as <key>:<secret>"))?;
    let pair = KeyPair::parse(&secret)?;
    let (patient_id, verified) = if args.no_verify {
        (args.patient_id.clone().unwrap_or_default(), false)
    } else {
        let api = ctx.api(&config, minutes(16))?;
        let id = api.patient_id(&pair)?;
        if let Some(given) = &args.patient_id {
            if *given != id {
                return Err(CliError::Usage(
                    "ICANotes ties this key to another patient id than --patient-id".into(),
                )
                .with_remedy("leave out --patient-id; ICANotes gives it"));
            }
        }
        (id, true)
    };
    let label = args.label.clone();
    let grant = store_signin(
        &ctx.keys.lock,
        || ctx.configured(),
        &profile,
        |_| store(ctx, &profile, label, pair, patient_id, "stdin"),
    )?;
    report_stored(ctx, &profile, &grant, verified);
    Ok(())
}

/// The grant into the config, then the key into the vault, with the lock held
/// and the profile still configured. The grant goes first: it names the vault
/// entry, so whatever is stored can be found and removed without the vault's
/// key. When the key cannot be stored the grant is put back as it was.
fn store(
    ctx: &Ctx,
    profile: &StoredProfile,
    label: Option<String>,
    pair: KeyPair,
    patient_id: String,
    method: &str,
) -> Result<Grant, CliError> {
    let stored_at = pk_cli_core::dates::fmt_rfc3339(crate::ratelimit::now());
    let same = |g: &Grant| g.id == patient_id && g.organization == ORG_ID;
    let (grant, before) = ctx.update(|config| {
        let name = config.profiles.holder(profile)?;
        let mut settings: ProfileSettings = config.profiles.settings(&name)?;
        // A label stays the household's: one already given keeps it unless a
        // new one is passed.
        let before = settings.grants.iter().find(|g| same(g)).cloned();
        let label = label.or_else(|| before.as_ref().and_then(|g| g.label.clone()));
        let grant = Grant {
            id: patient_id.clone(),
            organization: ORG_ID.into(),
            label,
            stored_at: stored_at.clone(),
            method: method.into(),
        };
        settings.upsert(grant.clone());
        config.profiles.set_settings(&name, &settings)?;
        Ok((grant, before))
    })?;
    let cred = pair.into_credential(patient_id.clone(), stored_at);
    let Err(failed) = ctx.keys.put(profile, &grant.entry(), &cred) else {
        return Ok(grant);
    };
    let back = ctx.update(|config| {
        let name = config.profiles.holder(profile)?;
        let mut settings: ProfileSettings = config.profiles.settings(&name)?;
        settings.remove(&grant.organization, &grant.id);
        if let Some(before) = before {
            settings.upsert(before);
        }
        config.profiles.set_settings(&name, &settings)
    });
    Err(match back {
        Ok(()) => failed,
        Err(e) => failed.with_note(format_args!(
            "the profile lists the patient without a key, and that could not be put back: {e}"
        )),
    })
}

fn report_stored(ctx: &Ctx, profile: &StoredProfile, grant: &Grant, verified: bool) {
    let mut v = AuthLogin::stored(verified).to_json();
    v["profile"] = profile.name().as_str().into();
    v["patient"] = serde_json::to_value(grant.context(profile)).unwrap_or_default();
    let profile = profile.name();
    if ctx.json() {
        output::json(&v);
    } else {
        // The label, not the patient id: `patients list` shows the id to
        // whoever needs it, and this line lands in transcripts.
        let who = grant
            .label
            .as_deref()
            .map(|l| format!("patient {l}"))
            .unwrap_or_else(|| "the patient".into());
        println!(
            "Stored the API key for {who} in profile {profile}{}.",
            if verified {
                ", checked with ICANotes"
            } else {
                " (not checked)"
            }
        );
        println!("Export with `{BIN} records export --profile {profile} --ndjson`.");
    }
}

/// What each listed patient's key is. A keychain that does not give the
/// vault's key, or a vault key that is lost, is an error: it never reads as
/// signed out. An entry that cannot be used says so in its patient's row.
pub fn status_of(ctx: &Ctx, check: bool) -> Result<(AuthStatus, Value), CliError> {
    let config = ctx.config()?;
    let profile = ctx.profile(&config)?;
    let settings = ctx.settings(&config, &profile)?;
    let api = if check && !settings.grants.is_empty() {
        Some(ctx.api(&config, minutes(16))?)
    } else {
        None
    };
    let mut rows = Vec::new();
    let mut any_stored = false;
    let mut any_works = false;
    for g in &settings.grants {
        let mut row = serde_json::to_value(g.context(&profile)).unwrap_or_default();
        row["stored_at"] = g.stored_at.clone().into();
        row["method"] = g.method.clone().into();
        // The vault reads its key only when the entry exists, so a profile
        // with nothing stored raises no keychain prompt.
        let held = match ctx.keys.held(&profile, &g.entry()) {
            Ok(Held::Nothing) => Ok(None),
            Ok(Held::Is(cred)) => Ok(Some(cred)),
            Ok(Held::Lost(e)) if e.reason() == Some(KEY_UNUSABLE) => return Err(e),
            Ok(Held::Lost(e)) => Err(e),
            // One a newer release stored.
            Err(e) if e.reason() == Some(Reason::CredentialUnreadable) => Err(e),
            Err(e) => return Err(e),
        };
        let cred = held.unwrap_or_else(|e| {
            // With its remedy: which command gets past it.
            row["error"] = e.to_string().into();
            None
        });
        row["credential_in_keychain"] = cred.is_some().into();
        any_stored |= cred.is_some();
        if let (Some(api), Some(cred)) = (&api, &cred) {
            match api.patient_id(&cred.pair()) {
                Ok(id) if id == cred.patient_id => {
                    row["works"] = true.into();
                    any_works = true;
                }
                Ok(_) => {
                    row["works"] = false.into();
                    row["error"] = "ICANotes ties the key to another patient now".into();
                }
                Err(e) => {
                    row["works"] = false.into();
                    row["error"] = e.message().into();
                }
            }
        }
        rows.push(row);
    }
    let usable = if check { any_works } else { any_stored };
    let mut status = AuthStatus::new(true, usable, AuthMethod::Password);
    status.credential_in_keychain = Some(any_stored);
    if check {
        status.session_valid = Some(any_works);
    }
    status.browser_profile = pk_cli_browser::named_profile_exists(BIN, profile.storage()).ok();
    let mut v = status.to_json();
    v["profile"] = profile.name().as_str().into();
    v["patients"] = Value::Array(rows);
    v["setup_doc"] = super::SETUP_DOC.into();
    Ok((status, v))
}

fn status(ctx: &Ctx, args: &StatusArgs) -> Result<(), CliError> {
    let (status, v) = status_of(ctx, args.check)?;
    if ctx.json() {
        output::json(&v);
        return Ok(());
    }
    let profile = v["profile"].as_str().unwrap_or_default();
    println!("Profile:       {profile}");
    status.render();
    let rows = v["patients"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        println!("Patients:      none (`{BIN} auth login --browser --profile {profile}`)");
        println!("Setup:         {}", super::SETUP_DOC);
    }
    for r in rows {
        let who = match r["label"].as_str() {
            Some(l) => format!("{l} ({})", r["id"].as_str().unwrap_or_default()),
            None => r["id"].as_str().unwrap_or_default().to_string(),
        };
        let state = if let Some(e) = r["error"].as_str() {
            format!("not usable: {e}")
        } else if r["works"] == true {
            "key stored, ICANotes accepts it".into()
        } else if r["credential_in_keychain"] == true {
            "key stored".into()
        } else {
            "no key stored".into()
        };
        println!("Patient {who}: {state}");
    }
    Ok(())
}

fn logout(ctx: &Ctx, args: &LogoutArgs) -> Result<(), CliError> {
    let config = ctx.config()?;
    let profile = ctx.profile(&config)?;
    let settings = ctx.settings(&config, &profile)?;
    let name = profile.name().as_str();
    // Which patient is decided here; what there is to remove, under the lock.
    let only = match args.patient.as_deref() {
        Some(_) => Some(settings.pick(args.patient.as_deref(), name)?.entry()),
        None => None,
    };
    // The lock makes the directory it is in. Without one nothing was ever stored,
    // and no icanotes is storing now.
    let had_vault = ctx.keys.vault.dir().exists();
    // Runs again when another icanotes held the lock: then what that one
    // stored goes too.
    let (removed, patients) = (Cell::new(0), RefCell::new(BTreeSet::new()));
    let take = || {
        let chosen = |g: &Grant| only.as_ref().is_none_or(|only| *only == g.entry());
        // Another removal may have taken the profile.
        let now = ctx.current(&profile)?;
        if let Some((_, settings)) = &now {
            let entries = settings.grants.iter().filter(|g| chosen(g));
            patients.borrow_mut().extend(entries.map(Grant::entry));
        }
        // With what the first pass took out of the config as well: a sign-in that
        // held the lock had listed its patient by then and stores the key after.
        let entries: Vec<String> = patients.borrow().iter().cloned().collect();
        if entries.is_empty() {
            return Ok(());
        }
        removed.set(removed.get() + ctx.keys.delete(&profile, &entries)?);
        if now.is_none() {
            return Ok(());
        }
        ctx.update(|config| {
            let name = config.profiles.holder(&profile)?;
            let mut settings: ProfileSettings = config.profiles.settings(&name)?;
            settings.grants.retain(|g| !entries.contains(&g.entry()));
            config.profiles.set_settings(&name, &settings)
        })
    };
    if had_vault || !settings.grants.is_empty() {
        ctx.keys.lock.forget(take)?;
    }
    let removed = removed.get();
    // With nothing left in the vault, its key item goes too, so icanotes
    // leaves nothing in the Keychain. No vault directory means no key was
    // ever made, and the Keychain is not touched.
    let mut cleared = false;
    let mut kept = 0;
    let vault = &ctx.keys.vault;
    if args.forget && (had_vault || removed > 0) {
        let said = |e: CliError| {
            lost_key(e).with_note(format_args!(
                "{removed} stored key(s) of profile {name} were removed"
            ))
        };
        cleared = ctx
            .keys
            .lock
            .forget(|| vault.clear_if_empty())
            .map_err(said)?;
        if !cleared {
            kept = ctx.keys.count();
        }
    }
    let v = json!({
        "profile": name,
        "patients_removed": patients.borrow().len(),
        "keys_removed": removed,
        "vault_cleared": cleared,
        "keys_kept_elsewhere": kept,
        "note": "a key stays valid at ICANotes until it is deleted on the portal's FHIR API Access page",
    });
    output::emit(ctx.json(), "auth-logout", v, |_| {
        println!(
            "Removed {removed} stored key(s) from profile {name}. They stay valid at ICANotes until deleted on the portal's FHIR API Access page."
        );
        if cleared {
            println!("The vault is empty, and its Keychain key is deleted.");
        } else if args.forget && kept > 0 {
            println!(
                "The vault still holds {kept} key(s) of other profiles, so its Keychain key stays."
            );
        }
    });
    Ok(())
}

/// What `auth reset` asks. One vault serves every `--config`, so it names
/// how many keys no profile of this one has, when the vault can be
/// listed without a keychain dialog; its key is often why one resets it.
pub fn reset_question(ctx: &Ctx) -> String {
    let quietly = LeftoversArgs {
        no_dialog: true,
        ..Default::default()
    };
    let others = ctx.configured().and_then(|profiles| {
        let mut found = Leftovers::new(BIN, &profiles)?;
        ctx.keys.leftovers(&quietly, &mut found)?;
        Ok(found
            .list()
            .leftovers
            .iter()
            .map(|l| l.entries)
            .sum::<usize>())
    });
    let others = match others {
        Ok(0) | Err(_) => String::new(),
        Ok(1) => ", 1 of them of no profile in this config".into(),
        Ok(n) => format!(", {n} of them of no profile in this config"),
    };
    format!(
        "Remove every API key in {BIN}'s vault{others}, and the vault's key? Every --config shares the \
         vault. The keys stay valid at ICANotes, which shows each one only once: you will have to store \
         each key again yourself (`{BIN} auth login` or `{BIN} auth set-credential`)"
    )
}

/// `auth reset`: every API key in the vault and the vault's key, whichever
/// `--config` they are of. For a vault key that is lost, when no stored key
/// reads; the profiles, the patients they list and the browser profiles stay.
/// It asks on a terminal and needs `--force` otherwise (exit 6), decided before
/// the vault is opened.
fn reset(ctx: &Ctx, force: bool) -> Result<(), CliError> {
    let what = "remove every --config's API keys and the vault's key";
    pk_cli_core::confirm::require_confirmable(force, ctx.common.interactive(), what)?;
    if !force {
        pk_cli_core::confirm::confirm(force, &reset_question(ctx))?;
    }
    let removed = ctx.keys.clear()?;
    let v = json!({ "keys_removed": removed });
    output::emit(ctx.json(), "auth-reset", v, |_| {
        println!("Removed {removed} stored key(s) and the vault's key. They stay valid at ICANotes until deleted on the portal's FHIR API Access page.");
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_checked() {
        check_label(None).unwrap();
        check_label(Some("adult1")).unwrap();
        for bad in ["", "Adult1", "a b", &"x".repeat(33)] {
            assert_eq!(check_label(Some(bad)).unwrap_err().exit_code(), 2, "{bad}");
        }
    }
}
