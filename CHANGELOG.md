# Changelog

## v0.3.0

On cli-common v0.57.0 and medical-common v0.6.21 (from v0.56.0 and v0.6.17).
README's "To v0.3.0" has the details.

- **`auth reset` is cli-common's**: `auth-reset/v1` counts what went as
  `entries_removed`; `keys_removed`, the same count, is deprecated and goes at the
  next minor version.
- **A command that nobody watches no longer waits for ever for the keychain**:
  without a terminal it ends after 60 seconds with exit 3 (`key_not_read`);
  `ICANOTES_KEYCHAIN_WAIT` sets another wait.
- **A missing, unknown or malformed `--profile` has a reason in the JSON error.**
- **Going back**: `config.json.before-storage-names` keeps the config as it was.
- New: `auth key`; an export that fails before its stream begins ends stderr with
  its error document.

## v0.2.0 (2026-12-12)

- **Breaking: every command that uses a sign-in names its profile with
  `--profile`.** `ICANOTES_PROFILE` is no longer read. Without the flag it is exit 2,
  listing the configured profiles, before the keychain is read or a request
  made.
- **Breaking: `profiles add` and `profiles remove` print `profile-change/v1`**
  (`action`, `name`), not `profile-add/v1` and `profile-remove/v1`. Adding a
  configured profile is exit 2 (was 0 with `added: false`).
- **Breaking: a keychain that is out of reach is exit 5 (was 1)**,
  `error.reason` `keychain_unreachable`: the process outlived its login session,
  or runs with another HOME. A vault key that was not given is exit 1 as before,
  now with `error.reason` `key_not_read`.
- `profiles rename <FROM> <TO>`: the profile keeps its API keys. `profiles
  leftovers` lists what is kept that no profile in the config has; `--remove
  <STORAGE_NAME>` deletes one after asking. A profile added from now on keeps
  what it has under a storage name of its own, so one removed and added again
  starts with none.
- `auth login` and `auth set-credential` ask the keychain before the window
  opens or the secret is read. `auth status` returns a keychain error: until now
  it printed `"authenticated": false` and exit 0.
- `auth logout` and `profiles remove` need no vault key. `profiles remove` also
  removes a key that no patient of the profile names, which v0.1.3 could leave,
  when the vault can be read without a dialog, and says so when it cannot. `auth reset` (new)
  removes every stored key, of every `--config`, and the vault's own key, for
  when that one is lost.
- A key generated for a profile that was removed meanwhile is not stored. When a
  key cannot be stored, the profile lists what it listed before.
- A key that a newer icanotes stored says so, also in another shape. It was called
  damaged, with the advice to remove it. The advice for a damaged key names its
  patient, and no longer removes the profile's other keys.
- With `ICANOTES_KEYCHAIN_SERVICE` set, the kept browser profiles are left
  alone, and the vault is `vault/<service>/` beside the config.
- Two icanotes commands that change the config at once both land.
- cli-common v0.56.0 and medical-common v0.6.17. Building needs Rust 1.89.

Upgrading and going back: README, "Upgrading".

## v0.1.3 (2026-11-22)

- The repository moved to own-your-health/icanotes-cli. `self-update`,
  `info` and the setup-doc link name the new owner; GitHub redirects the old
  URLs. The FHIR tag system
  (`https://github.com/piekstra/icanotes-cli/fhir/tag`) and the Keychain
  service (`piekstra.icanotes`) are identifiers in stored records and keys,
  and stay as they were.
- medical-common comes from own-your-health/medical-common, at the same tag.

## v0.1.2 (2026-11-20)

- `docs/registration.md`: setup for anyone, from the practice's portal
  account to a stored key, with what each refusal means.
- `info` reports `setup`: the doc, whether any profile holds a key
  (`configured`) and how many keys each profile records. It reads the config
  file only, so it still runs anywhere and never prompts.
- `auth status` carries `setup_doc` and prints a Setup line when the profile
  holds no key; the missing-key error and the disabled-portal error name the
  doc.
- README: who it is for and a quick start from `profiles add` to `medrec
  import`, with the steps that need a person and how long a key lasts.

## v0.1.1 (2026-11-19)

- `auth login --browser` ends at once with exit 3 when the portal's sign-in
  says "Use of the Patient Portal has been disabled", instead of waiting out
  `--timeout` on a sign-in that cannot finish. The remedy is to ask the
  practice to turn the portal back on.

## v0.1.0 (2026-11-19)

First release.

- `auth login --browser`: opens the patient portal in the profile's own
  Chrome profile, reads the key and secret the FHIR API Access page
  generates, checks them with one `PatientID` request and stores them in the
  vault. `auth set-credential` stores a pair from stdin, `--from-env` or a
  prompt. `auth status [--check]`, `auth logout [--forget]`.
- Profiles, one per portal account; `--profile` or `ICANOTES_PROFILE`, no
  default.
- `records export`: demographics, the 11 resource endpoints and the C-CDA
  documents (as DocumentReference and Binary) as `records-stream/v1`, FHIR
  STU3 as ICANotes serves it and passed through unchanged; `--since` as a
  date range. `-o` only for a test server.
- `documents list|download` for the C-CDA files (`documents/v1`).
- `api GET`: one request, the key and secret added by icanotes and redacted
  from the output in any encoding the answer echoes them in.
- ICANotes' request window of 10 kept in `rate.json` and shared by every
  run, one at a time or at once: an export waits once (`--max-wait`), and
  nothing is sent for 15 minutes after a 429.
- `orgs`, `config`, `self-update`, `completions`, `info` (`health-records/v1`,
  `documents/v1`, `login-profiles`).
