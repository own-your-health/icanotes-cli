//! `icanotes profiles`: the logins icanotes keeps, one per patient-portal
//! account. The commands are cli-common's; this is what icanotes keeps for a
//! profile beside its config entry: the API keys of its patients in the vault
//! and its browser profile, under its storage name.

use pk_cli_auth::profile::remove_with_browser;
use pk_cli_config::profile::command::{
    run_without_adopt, update_in, Change, DropEntry, ProfileHost, ProfilesWithoutAdopt,
};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{Profiles, StoredProfile};
use pk_cli_core::CliError;

use super::{Ctx, BIN};
use crate::config::{Config, ProfileSettings};

pub fn run(ctx: &Ctx, cmd: &ProfilesWithoutAdopt) -> Result<(), CliError> {
    run_without_adopt(cmd, &Host(ctx), &ctx.common)
}

struct Host<'a>(&'a Ctx);

impl ProfileHost for Host<'_> {
    type Help = crate::cli::Help;
    fn bin(&self) -> &str {
        BIN
    }
    fn load(&self) -> Result<Profiles, CliError> {
        self.0.configured()
    }
    fn save(&self, profiles: &Profiles) -> Result<(), CliError> {
        self.update(&mut |now| {
            *now = profiles.clone();
            Ok(())
        })
    }
    fn update(&self, change: Change<'_>) -> Result<(), CliError> {
        update_in(&self.0.store, |c: &mut Config| &mut c.profiles, change)
    }
    /// Refused while Chrome is open on the browser profile or the keychain is
    /// out of reach, with everything in place.
    fn remove_data(&self, gone: &StoredProfile, drop_entry: DropEntry<'_>) -> Result<(), CliError> {
        let ctx = self.0;
        let check = || ctx.keys.vault.reachable();
        let delete = || delete_keys(ctx, gone);
        let removed = remove_with_browser(
            &ctx.keys.lock,
            gone,
            check,
            &ctx.forget_browser,
            delete,
            drop_entry,
        )?;
        if removed {
            ctx.note("The API key stays valid at ICANotes until it is deleted on the portal's FHIR API Access page.");
        }
        Ok(())
    }
    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        self.0.keys.leftovers(args, found)?;
        if super::keychain_override().is_none() {
            for storage in pk_cli_browser::named_profiles(BIN)? {
                found.browser_profile(storage);
            }
        }
        Ok(())
    }
    fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        remove_leftover(self.0, left)
    }
}

/// The steps that can refuse come first, with everything then left in place:
/// the keychain, then the browser profile (a Chrome open on it).
pub fn remove_leftover(ctx: &Ctx, left: &Leftover) -> Result<(), CliError> {
    if left.entries > 0 {
        ctx.keys.read_key()?;
    }
    (ctx.forget_browser)(&left.storage_name)?;
    ctx.keys.remove_leftover(left)
}

/// Delete the API keys of every patient the profile lists, by name, which needs
/// no vault key. Settings that do not read name none: then what is under the
/// storage name is found by listing the vault, which does.
fn delete_keys(ctx: &Ctx, gone: &StoredProfile) -> Result<bool, CliError> {
    let profiles = ctx.configured()?;
    let Ok(name) = profiles.holder(gone) else {
        // Another removal took the profile, and its keys with it.
        return Ok(false);
    };
    match profiles.settings::<ProfileSettings>(&name) {
        Ok(s) => {
            let entries: Vec<String> = s.grants.iter().map(|g| g.entry()).collect();
            Ok(ctx.keys.delete(gone, &entries)? > 0)
        }
        Err(_) => {
            let removed = ctx.keys.vault.remove_profile(gone.storage());
            removed.map(|_| true).map_err(crate::credential::lost_key)
        }
    }
}
