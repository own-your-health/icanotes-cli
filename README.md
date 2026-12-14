# icanotes — your records from a practice on ICANotes

`icanotes` downloads your own records from a practice that uses ICANotes,
through the patient API key the practice's patient portal
(patientonlineportal.com) lets you generate. It writes them as a
`records-stream/v1` stream, the format
[medrec](https://github.com/own-your-health/medrec-cli) imports.

Unofficial; not affiliated with or endorsed by ICANotes.

It reads, and never changes anything at ICANotes:

- demographics, allergies, medication requests, conditions, observations
  (vitals, labs, social history), diagnostic reports, immunizations,
  procedures, devices, care plans, goals and the care team, as FHIR
  resources;
- the C-CDA documents the portal offers, as a DocumentReference and a Binary
  each.

## Who it is for

Any patient of a practice that keeps its records in ICANotes and gives its
patients the ICANotes patient portal. You need a portal account from the
practice; the practice creates it, as the portal has no sign-up of its own.
There is no app to register: you generate a key and secret on the portal, and
icanotes stores them. [`docs/registration.md`](docs/registration.md) walks
through it, including what to do when the portal says "Use of the Patient
Portal has been disabled".

## Status

Built and tested against ICANotes' published API documentation and a
local mock serving a synthetic patient. `docs/api.md` records what has and has
not been confirmed on a signed-in account.

## Install

From a release (macOS arm64 and x86_64, Linux x86_64):

```sh
gh release download --repo own-your-health/icanotes-cli --pattern "icanotes-$(rustc -vV | sed -n 's/host: //p').tar.gz"
tar xzf icanotes-*.tar.gz && mv icanotes ~/.local/bin/
```

From source: `make install` (Rust 1.89 or later).

`icanotes self-update` replaces the binary with the latest release.

## Quick start

A profile is one portal login; name it for the person (`me` below). Every
command that uses a key needs `--profile <NAME>`; there is no default.

```sh
icanotes profiles add me
icanotes auth login --browser --profile me --label me
icanotes auth status --profile me --check
icanotes records export --profile me --ndjson > me.ndjson
medrec --profile <FOLDER> import --from icanotes --from-profile me --patient me
```

1. `profiles add` names the login.
2. `auth login --browser` opens the portal in Chrome, in that profile's own
   browser profile. Sign in, open My History, then FHIR API Access, and
   choose Generate New Credentials. icanotes reads the key and secret off the
   page, checks them with ICANotes, stores them in its vault, and closes the
   window. Neither is printed.
3. `auth status --check` asks ICANotes whether the stored key works.
4. `records export` writes everything as a `records-stream/v1` stream.
5. [medrec](https://github.com/own-your-health/medrec-cli) runs that export itself
   and files the records.

These steps need a person:
- the portal password, typed or filled by a password manager;
- any code, terms or consent prompt the portal shows;
- on macOS, the Keychain prompt the first time a newly installed icanotes
  stores or reads a key ("Always Allow"; each new build asks once).

The key lasts until you delete it on the portal's FHIR API Access page: it
does not expire. ICANotes' documentation says you can generate as many as
you need, so an earlier key should stay valid when you generate another (not
yet confirmed on a signed-in account). The portal sign-in is needed only
once per key; exports never sign in.
`icanotes auth logout` and `icanotes profiles remove` forget only icanotes'
copy.

A key you generated yourself goes in from stdin instead:

```sh
pbpaste | icanotes auth set-credential --profile me --stdin   # <key>:<secret>
```

`icanotes info` says whether any profile holds a key (`setup.configured`) and
where setup is explained; `icanotes auth status --profile <NAME>` says it for
one profile. A command that finds no key exits 3 and names the command to run
and `docs/registration.md`.

## Use

```sh
icanotes patients list --profile me              # who the profile holds keys for
icanotes records export --profile me --ndjson --since 2026-01-01
icanotes documents list --profile me
icanotes documents download --profile me --all -o ~/Documents/ccd
icanotes api GET 'Goal?req_type=Complete' --profile me
```

ICANotes allows 10 requests per window (about ten minutes) and locks a client
out for 15 minutes after exceeding it. An export makes 13, so it waits once,
saying so on stderr; `--max-wait <MIN>` bounds the wait. Every run shares one
window.

## Commands

| Command | Does |
|---|---|
| `orgs list\|search` | the one organization, ICANotes' patient API (`org-list/v1`) |
| `profiles list\|add\|rename\|remove\|leftovers` | the logins, and what is kept that no profile has (`profile-list/v1`, `profile-change/v1`, `profile-leftovers/v1`, `profile-leftover-removed/v1`) |
| `auth login --browser` | generate-and-store from the portal |
| `auth set-credential` | store a `<key>:<secret>` from stdin, `--from-env` or a prompt |
| `auth status [--check]` | what is stored, and with `--check` whether ICANotes accepts it (`auth-status/v1`) |
| `auth logout` | forget the profile's stored keys |
| `auth reset` | forget every stored key, of every `--config`, and the vault's own key (`auth-reset/v1`, cli-common's: `entries_removed`, and `keys_removed`, the same count, deprecated: it goes at the next minor version) |
| `auth key` | read the vault's key past every cache and say whether macOS asked (auth-key/v1); no profile. Run it once at the screen after an install or an update and choose "Always Allow"; `--no-dialog` then checks, exit 0 when the next read raises no dialog, exit 3 when it would |
| `patients list` | the patients a profile holds keys for (`patient-list/v1`) |
| `records export` | everything, as `records-stream/v1` (`--ndjson` to stdout) |
| `documents list\|download` | the C-CDA documents (`documents/v1`) |
| `api GET <Endpoint>?<query>` | one request, the key added and redacted from the output |
| `config path\|show\|set\|unset` | `api_base`, `portal_url` |
| `self-update`, `completions`, `info` | the family's standard commands; `info` also reports `setup` |

Every command takes `--json` (one schema-tagged document on stdout), except
`records export --ndjson`, whose stream is the output. Exit codes: 0 ok, 2
usage, 3 auth, 4 not found, 5 upstream, 6 confirmation required. What the
keychain and the lock give:

| Exit code | When |
| --- | --- |
| 1 | From the keychain: the vault's key is lost (`icanotes auth reset`), what is stored for a patient does not read (`icanotes auth logout --profile <NAME> --patient <ID>`), or the key was not given at a terminal: its dialog was denied there, or the keychain is locked; nothing is lost, so run the command again and allow it. While the dialog is open the command waits |
| 3 | ICANotes refused the API key, or none is stored. Also the vault's key not given with nobody to answer: a read without a terminal that waited 60 seconds for its dialog (`ICANOTES_KEYCHAIN_WAIT` sets another wait in seconds, `0` for none; do not run it again at once, since each run raises another dialog: answer it, or run `icanotes auth key` at the screen), `profiles leftovers` with `--no-dialog` or `--wait`, and `auth key` whenever it did not get the key |
| 5 | ICANotes did not answer or refused for now; the keychain is out of reach (`error.reason` is `keychain_unreachable`: the process outlived its login session, or runs with another HOME); or another icanotes held the lock on the stored keys for too long. After that last one `auth logout` has deleted the keys: run it again to finish |

A key that was not given has `error.reason` `key_not_read`, whatever the exit
code: exit 1 at a terminal, exit 3 without one past its wait, and exit 3 from
`auth key` always (cli-common's `auth key` contract, DESIGN.md §1.4). A script
that must tell "allow the keychain's dialog" from "sign in again" reads
`error.reason`.

`records export --ndjson` that fails before its stream begins prints the error
line, then its `--json` error document as the last line of stderr, so medrec
reads why; stdout stays empty. `--ndjson` with `--json` is refused (exit 2),
with its document on stdout as `--json` asks, since no stream begins.

## Where a profile's data is

What icanotes keeps for a profile is under the profile's storage name: its
patients' API keys in the vault (`<storage name>/icanotes/<patient id>`) and
its Chrome profile (`browser-profile-<storage name>`).

A storage name is a profile's own and never changes: the name the profile was
added with, or for one added since `profiles rename` came, that name and 16
random hex digits (`storage_name` in the config). So a profile removed and
added again, or a config made anew, starts with no API key.

`profiles leftovers` lists what is kept that no profile in this config has, and
`--remove <STORAGE_NAME>` deletes one after asking. Another `--config` of yours
may still use a listed one.

`medrec refresh` finds a source's login by the profile's name. After a rename,
bind the source again: `medrec --profile <FOLDER> refresh add --source <ID>
--provider-profile <NEW NAME>`.

## Upgrading

### To v0.3.0

On cli-common v0.57.0 and medical-common v0.6.21. Nothing to do for stored
keys. Scripts change where they relied on one of these:

- `auth reset` is cli-common's: `auth-reset/v1` counts what went as
  `entries_removed`. `keys_removed`, the same count, is still there and
  deprecated: it goes at the next minor version; read `entries_removed`. It also
  gives `ended_at_provider: false` and, where the names read without a dialog,
  `entries_of_no_profile`.
- A command that nobody watches no longer waits for ever for the keychain:
  without a terminal it ends after 60 seconds with exit 3 (`key_not_read`).
- A missing, unknown or malformed `--profile` has a reason in the JSON error:
  `profile_required`, `profile_unknown`, `profile_invalid`. Exit 2, as before.
- New: `auth key`, and the error document at the end of stderr of an export
  that failed before its stream began.

Going back: the first `profiles add` or `rename` of this release keeps the
config as it was, in `config.json.before-storage-names`. To return to v0.2.0,
install it and put that file in the place of `config.json`. Profiles added
since are not in it.

### To v0.2.0

Nothing to do for stored API keys: the profiles you have keep their names,
stored API keys, browser profiles and settings. Scripts change where they relied on one of these:

- `ICANOTES_PROFILE` is not read. Pass `--profile`.
- `profiles add` and `profiles remove` print `profile-change/v1`.
- `profiles add` of a configured profile is exit 2 (it was 0). A setup step
  that may run twice checks `profiles list --json` first.
- A keychain that is out of reach (the process outlived its login session, or
  runs with another HOME) is exit 5 (it was 1), with `error.reason`
  `keychain_unreachable`. A vault key that was not given is exit 1 as before,
  now with `error.reason` `key_not_read`.
- `profiles remove` no longer prints how many keys went. It says on stderr that
  the API key stays valid at ICANotes.
- `auth set-credential` asks the keychain before it reads the secret.
- `auth status` is an error, not `"authenticated": false`, when the keychain
  does not give the vault's key.

Going back to v0.1.3 works until a profile is added or renamed. After that
v0.1.3 refuses the config (exit 1, "was written by a newer version") and
changes nothing. Before going back, remove each profile added since and rename
each renamed one back, with this release. A profile removed for this is added
and its API key stored again there.

## Build

`make verify` runs formatting, clippy, the tests and a smoke test on the
release binary, offline and without the real Keychain. `CONTRIBUTING.md` shows
how to dogfood against the local mock.

## Privacy

`PRIVACY.md`. In short: records go only to your stdout or files you name;
the key lives in icanotes' vault under the macOS Keychain; nothing goes
anywhere else.

## License

Copyright (C) 2026 Caleb Piekstra. Licensed under the GNU Affero General Public License, version 3 only (AGPL-3.0-only); see LICENSE. Releases up to and including v0.1.3 were published under MIT OR Apache-2.0.
