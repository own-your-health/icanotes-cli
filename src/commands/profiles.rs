//! `icanotes profiles`: the logins icanotes keeps, one per patient-portal
//! account. The commands are cli-common's; this is what icanotes keeps for a
//! profile beside its config entry: the API keys of its patients in the vault
//! and its browser profile, under its storage name.

use std::cell::Cell;

use pk_cli_auth::profile::remove_with_browser;
use pk_cli_config::profile::command::{
    run_without_adopt, update_in, Change, DropEntry, ProfileHost, ProfilesWithoutAdopt,
};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{Profiles, StoredProfile};
use pk_cli_core::CliError;

use super::{Ctx, BIN};
use crate::config::Config;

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
        // What the settings do not name is found with the vault's key.
        let check = || match ctx.current(gone) {
            Ok(_) => ctx.keys.vault.reachable(),
            Err(_) => ctx.keys.read_key(),
        };
        let unswept = Cell::new(false);
        let removed = Cell::new(0);
        let delete = || {
            let (n, swept) = delete_keys(ctx, gone)?;
            removed.set(removed.get() + n);
            unswept.set(!swept);
            Ok(())
        };
        remove_with_browser(
            &ctx.keys.lock,
            gone,
            check,
            &ctx.forget_browser,
            delete,
            drop_entry,
        )?;
        if unswept.get() && ctx.keys.count() > 0 {
            ctx.note(format!(
                "Only the keys of the patients the profile lists were looked for: `{BIN} profiles \
                 leftovers` lists any other kept under `{}`",
                gone.storage()
            ));
        }
        if removed.get() > 0 {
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

/// Delete the profile's API keys, and say how many there were: those of the
/// patients it lists by name, which needs no vault key, then whatever else is
/// under its storage name when the vault's key is at hand without a dialog
/// ([`Keys::sweep`](crate::credential::Keys::sweep)); whether that was looked for.
/// Settings that do not read name no patient: then the key is needed.
fn delete_keys(ctx: &Ctx, gone: &StoredProfile) -> Result<(usize, bool), CliError> {
    match ctx.current(gone) {
        Ok(None) => {
            // Another removal took the profile, and its keys with it.
            Ok((0, true))
        }
        Ok(Some((_, s))) => {
            let entries: Vec<String> = s.grants.iter().map(|g| g.entry()).collect();
            let listed = ctx.keys.delete(gone, &entries)?;
            let swept = ctx.keys.sweep(gone)?;
            Ok((listed + swept.unwrap_or(0), swept.is_some()))
        }
        Err(_) => {
            let removed = ctx.keys.vault.remove_profile(gone.storage());
            let removed = removed.map_err(crate::credential::lost_key)?;
            Ok((removed.removed, true))
        }
    }
}
