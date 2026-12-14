//! Login, export, documents, `api`, status and logout in-process against the
//! mock ICANotes API on 127.0.0.1 (`tests/support/mock.rs`). Keys live in a
//! vault over a temporary directory with an in-memory key; nothing touches
//! the Keychain, a browser or the network beyond 127.0.0.1. Every value is
//! the mock's synthetic patient, under the profile `adult1`.

#[path = "support/mock.rs"]
mod mock;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use pk_cli_auth::vault::{KeyStore, MemoryKeys, Refusal, Vault};
use pk_cli_browser::Confirm;
use pk_cli_config::profile::command::ProfilesWithoutAdopt;
use pk_cli_config::profile::{ProfileName, StorageName, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::{Secret, SecretSourceArgs};
use pk_med_records::{Item, RecordsReader};
use serde_json::Value;

use icanotes::cli::{
    ApiArgs, AuthCmd, DocumentsCmd, DownloadArgs, ExportArgs, LoginArgs, LogoutArgs, PatientArgs,
    SetCredentialArgs, StatusArgs,
};
use icanotes::client::{Api, Fetch, Reqwest};
use icanotes::commands::{self, Ctx};
use icanotes::config::{Config, Grant, ProfileSettings};
use icanotes::credential::{KeyPair, Keys};
use icanotes::export::{self, Plan};
use icanotes::login::WindowRequest;
use icanotes::ratelimit::RateLimiter;

use mock::{Mock, KEY, OTHER_KEY, OTHER_SECRET, PATIENT_ID, SECRET};

fn tmp() -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "icanotes-e2e-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn named(name: &str) -> ProfileName {
    ProfileName::parse(name).unwrap()
}

fn adult1() -> ProfileName {
    named("adult1")
}

fn stored(ctx: &Ctx, name: &str) -> StoredProfile {
    ctx.configured().unwrap().stored(&named(name)).unwrap()
}

fn settings(ctx: &Ctx, name: &str) -> ProfileSettings {
    ctx.configured().unwrap().settings(&named(name)).unwrap()
}

/// `--from-env` with a variable of the test's own.
fn set_credential(ctx: &Ctx, var: &str) -> Result<(), CliError> {
    commands::auth::run(
        ctx,
        &AuthCmd::SetCredential(SetCredentialArgs {
            source: SecretSourceArgs {
                stdin: false,
                from_env: Some(var.into()),
            },
            label: None,
            no_verify: false,
            patient_id: None,
        }),
    )
    .map(drop)
}

fn logout(ctx: &Ctx, forget: bool) -> Result<(), CliError> {
    commands::auth::run(
        ctx,
        &AuthCmd::Logout(LogoutArgs {
            patient: None,
            forget,
        }),
    )
    .map(drop)
}

fn remove(ctx: &Ctx, name: &str) -> Result<(), CliError> {
    commands::profiles::run(
        ctx,
        &ProfilesWithoutAdopt::Remove {
            name: name.into(),
            force: true,
        },
    )
}

/// The browser's part: the page shows `pair`, and the window hands it over
/// once the check accepts it, as pk-cli-browser's capture does.
fn window(pair: (&'static str, &'static str)) -> icanotes::login::Window {
    Box::new(move |req: &WindowRequest| {
        assert_eq!(req.profile.name().as_str(), "adult1");
        assert_eq!(req.host, "patientonlineportal.com");
        let shown = KeyPair::new(pair.0, pair.1)?;
        // The page shows it on every poll; the check asks ICANotes once.
        for _ in 0..3 {
            match (req.confirm)(&shown) {
                Confirm::Ready => return Ok(shown),
                Confirm::NotYet(_) => continue,
                _ => break,
            }
        }
        Err(CliError::Auth(
            "the window closed without a key ICANotes accepts".into(),
        ))
    })
}

fn ctx_with(dir: &Path, mock: &Mock, pair: (&'static str, &'static str)) -> Ctx {
    let store = ConfigStore::new("icanotes")
        .with_override(Some(dir.join("config.json")))
        .with_lock_dir(dir);
    let mut config: Config = store.load().unwrap();
    if config.profiles.list().profiles.is_empty() {
        config.set("api_base", &mock.api_base()).unwrap();
        config.profiles.add(adult1());
        store.save(&config).unwrap();
    }
    Ctx {
        common: pk_cli_core::CommonArgs {
            quiet: true,
            json: true,
            ..Default::default()
        },
        store,
        profile: Some("adult1".into()),
        keys: Keys::with_vault(Vault::new(MemoryKeys::new(), dir.join("vault"))),
        fetch: Box::new(|| Ok(Box::new(Reqwest::new("icanotes", "0.0.0-test")?) as Box<dyn Fetch>)),
        window: window(pair),
        forget_browser: Box::new(|_| Ok(false)),
        rate_file: Some(dir.join("rate.json")),
    }
}

fn ctx(dir: &Path, mock: &Mock) -> Ctx {
    ctx_with(dir, mock, (KEY, SECRET))
}

fn login(ctx: &Ctx, label: Option<&str>) -> Result<(), CliError> {
    commands::auth::run(
        ctx,
        &AuthCmd::Login(LoginArgs {
            browser: true,
            label: label.map(str::to_string),
            timeout: 1,
        }),
    )
    .map(drop)
}

/// Run the export the way `records export --ndjson` does, into memory.
fn export_bytes(ctx: &Ctx, since: Option<&str>) -> (Vec<u8>, Result<Option<CliError>, CliError>) {
    export_lines(ctx, since, pk_med_records::MAX_LINE_BYTES)
}

/// The same, with a lower stream line limit.
fn export_lines(
    ctx: &Ctx,
    since: Option<&str>,
    max_line_bytes: usize,
) -> (Vec<u8>, Result<Option<CliError>, CliError>) {
    let config = ctx.config().unwrap();
    let profile = ctx.profile(&config).unwrap();
    let (grant, cred) = ctx
        .grant(&config, &profile, &PatientArgs::default())
        .unwrap();
    let api = ctx.api(&config, commands::minutes(1)).unwrap();
    let plan = Plan {
        credential: &cred,
        patient: grant.context(&profile),
        organization: icanotes::config::organization(&config.api_base()),
        since: icanotes::commands::records::parse_since(since).unwrap(),
        today: pk_cli_core::dates::today(),
        pulled_at: "2026-01-01T00:00:00Z".into(),
        version: "0.0.0-test",
        max_line_bytes,
    };
    let mut out = Vec::new();
    let r = export::run(&api, &plan, &mut out, &|_| {}).map(|(_, ended)| ended);
    (out, r)
}

struct Read {
    header: pk_med_records::Header,
    resources: Vec<pk_med_fhir::RawResource>,
    trailer: pk_med_records::Trailer,
}

fn read(bytes: &[u8]) -> Read {
    let mut r = RecordsReader::new(bytes);
    let header = r.header().unwrap().clone();
    let mut resources = Vec::new();
    let mut trailer = None;
    for item in r {
        match item {
            Ok(Item::Resource(res)) => resources.push(res),
            Ok(Item::Trailer(t)) => trailer = Some(t),
            // The reader reports a stream that ended early as an error
            // carrying its trailer.
            Err(pk_med_records::StreamError::Incomplete { trailer: t }) => trailer = Some(*t),
            Err(e) => panic!("the stream did not read: {e}"),
        }
    }
    Read {
        header,
        resources,
        trailer: trailer.expect("a trailer"),
    }
}

fn count(r: &Read, t: &str) -> u64 {
    r.trailer.counts.get(t).copied().unwrap_or(0)
}

#[test]
fn a_browser_login_stores_the_key_the_page_shows() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, Some("self")).unwrap();
    let config = ctx.config().unwrap();
    let settings = config
        .profiles
        .settings::<icanotes::config::ProfileSettings>(&adult1())
        .unwrap();
    assert_eq!(settings.grants.len(), 1);
    let g = &settings.grants[0];
    assert_eq!(g.id, PATIENT_ID);
    assert_eq!(g.label.as_deref(), Some("self"));
    assert_eq!(g.method, "browser");
    let cred = ctx
        .keys
        .get(&stored(&ctx, "adult1"), &g.entry())
        .unwrap()
        .unwrap();
    assert_eq!(cred.user_key, KEY);
    assert_eq!(cred.user_secret, SECRET);
    assert_eq!(cred.patient_id, PATIENT_ID);
    // One PatientID request: the check, remembered for the window's polls.
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].endpoint, "PatientID");
    // The config holds no key or secret.
    let text = std::fs::read_to_string(dir.join("config.json")).unwrap();
    assert!(!text.contains(KEY) && !text.contains(SECRET));
    // A second login of the same patient keeps the label.
    login(&ctx, None).unwrap();
    let config = ctx.config().unwrap();
    let settings = config
        .profiles
        .settings::<icanotes::config::ProfileSettings>(&adult1())
        .unwrap();
    assert_eq!(settings.grants.len(), 1);
    assert_eq!(settings.grants[0].label.as_deref(), Some("self"));
}

#[test]
fn a_key_icanotes_refuses_is_never_stored() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx_with(
        &dir,
        &mock,
        ("synthetic-wrong-key", "synthetic-wrong-secret"),
    );
    let e = login(&ctx, None).unwrap_err();
    assert_eq!(e.exit_code(), 3);
    assert!(!e.to_string().contains("synthetic-wrong"));
    let config = ctx.config().unwrap();
    let settings = config
        .profiles
        .settings::<icanotes::config::ProfileSettings>(&adult1())
        .unwrap();
    assert!(settings.grants.is_empty());
    assert!(ctx.keys.vault.names().unwrap().is_empty());
    // The page kept showing it: asked once.
    assert_eq!(mock.seen().len(), 1);
}

#[test]
fn set_credential_checks_the_key_and_takes_the_patient_id_from_icanotes() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let var = "ICANOTES_E2E_SET_CREDENTIAL";
    std::env::set_var(var, format!("{OTHER_KEY}:{OTHER_SECRET}\n"));
    commands::auth::run(
        &ctx,
        &AuthCmd::SetCredential(SetCredentialArgs {
            source: SecretSourceArgs {
                stdin: false,
                from_env: Some(var.into()),
            },
            label: Some("adult2".into()),
            no_verify: false,
            patient_id: None,
        }),
    )
    .unwrap();
    std::env::remove_var(var);
    let config = ctx.config().unwrap();
    let settings = config
        .profiles
        .settings::<icanotes::config::ProfileSettings>(&adult1())
        .unwrap();
    assert_eq!(settings.grants[0].id, mock::OTHER_PATIENT_ID);
    assert_eq!(settings.grants[0].method, "stdin");

    // A wrong patient id with the check is refused before storing.
    let var = "ICANOTES_E2E_SET_CREDENTIAL_WRONG";
    std::env::set_var(var, format!("{KEY}:{SECRET}"));
    let e = commands::auth::run(
        &ctx,
        &AuthCmd::SetCredential(SetCredentialArgs {
            source: SecretSourceArgs {
                stdin: false,
                from_env: Some(var.into()),
            },
            label: None,
            no_verify: false,
            patient_id: Some("999".into()),
        }),
    )
    .unwrap_err();
    std::env::remove_var(var);
    assert_eq!(e.exit_code(), 2);
    let config = ctx.config().unwrap();
    let settings = config
        .profiles
        .settings::<icanotes::config::ProfileSettings>(&adult1())
        .unwrap();
    assert_eq!(settings.grants.len(), 1);
}

#[test]
fn an_export_carries_every_endpoint_and_the_ccd() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, Some("self")).unwrap();
    let before = mock.seen().len();
    let (bytes, r) = export_bytes(&ctx, None);
    assert!(r.unwrap().is_none());
    let text = String::from_utf8(bytes.clone()).unwrap();
    assert!(
        !text.contains(KEY) && !text.contains(SECRET),
        "the key reached the stream"
    );
    let got = read(&bytes);
    assert_eq!(got.header.fhir_version, "3.0.1");
    assert_eq!(got.header.patient.id, PATIENT_ID);
    assert_eq!(got.header.patient.label.as_deref(), Some("self"));
    assert_eq!(got.header.organization.id, "icanotes");
    assert!(got.trailer.complete, "{:?}", got.trailer);
    assert!(got.trailer.skipped.is_empty(), "{:?}", got.trailer.skipped);
    for (t, n) in [
        ("Patient", 1),
        ("AllergyIntolerance", 2),
        ("MedicationRequest", 2),
        ("Condition", 2),
        ("Observation", 2),
        ("DiagnosticReport", 1),
        ("Immunization", 2),
        ("Procedure", 1),
        ("Device", 0),
        ("CarePlan", 1),
        ("Goal", 1),
        ("CareTeam", 1),
        ("DocumentReference", 1),
        ("Binary", 1),
    ] {
        assert_eq!(count(&got, t), n, "{t}");
    }
    // The CareTeam ICANotes sends without an id goes in as sent.
    let team = got
        .resources
        .iter()
        .find(|r| r.resource_type == "CareTeam")
        .unwrap();
    assert_eq!(team.id, "");
    assert!(!team.raw.contains("\"id\":\"icanotes"), "{}", team.raw);
    // The document's Binary carries the C-CDA as ICANotes sent it.
    let bin = got
        .resources
        .iter()
        .find(|r| r.resource_type == "Binary")
        .unwrap();
    let v: Value = serde_json::from_str(&bin.raw).unwrap();
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD
        .decode(v["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(data, mock::CCD);
    assert_eq!(v["contentType"], "application/xml");
    let docref = got
        .resources
        .iter()
        .find(|r| r.resource_type == "DocumentReference")
        .unwrap();
    let d: Value = serde_json::from_str(&docref.raw).unwrap();
    assert_eq!(
        d["content"][0]["attachment"]["url"],
        format!("Binary/{}", bin.id)
    );
    assert_eq!(d["subject"]["reference"], "Patient/MU2014-SYN-100001");

    // 13 requests, each with the key in the query and the patient's id.
    let seen = &mock.seen()[before..];
    assert_eq!(seen.len(), export::REQUESTS);
    assert!(seen.iter().all(|s| s.keyed));
    assert!(seen
        .iter()
        .all(|s| s.params.get("patientID").map(String::as_str) == Some(PATIENT_ID)));
    assert!(seen.iter().all(|s| s.params["req_type"] == "Complete"));
    let condition = seen.iter().find(|s| s.endpoint == "Condition").unwrap();
    assert_eq!(condition.params["cat_type"], "All");

    // A second export writes the same ids.
    let (again, _) = export_bytes(&ctx, None);
    let ids = |r: &Read| {
        r.resources
            .iter()
            .map(|x| (x.resource_type.clone(), x.id.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&read(&again)), ids(&got));
}

#[test]
fn since_asks_for_a_date_range_and_keeps_demographics_whole() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    let before = mock.seen().len();
    let (bytes, r) = export_bytes(&ctx, Some("2020-01-02"));
    assert!(r.unwrap().is_none());
    let got = read(&bytes);
    assert_eq!(got.header.since.as_deref(), Some("2020-01-02"));
    assert_eq!(got.header.since_unbounded, vec!["Patient".to_string()]);
    let seen = &mock.seen()[before..];
    let demo = seen
        .iter()
        .find(|s| s.endpoint == "PatientDemographics")
        .unwrap();
    assert_eq!(demo.params["req_type"], "Complete");
    let today = pk_cli_core::dates::fmt_mm_slash_dd_yyyy(pk_cli_core::dates::today());
    for s in seen.iter().filter(|s| s.endpoint != "PatientDemographics") {
        assert_eq!(s.params["req_type"], "DateRange", "{}", s.endpoint);
        assert_eq!(s.params["FromDate"], "01/02/2020", "{}", s.endpoint);
        assert_eq!(s.params["ToDate"], today, "{}", s.endpoint);
    }
}

#[test]
fn a_failed_endpoint_is_a_skip_and_the_export_goes_on() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    mock.fault("Goal", 500);
    mock.fault("Device", 404);
    mock.fault("Immunization", 403);
    let (bytes, r) = export_bytes(&ctx, None);
    assert!(r.unwrap().is_none());
    let got = read(&bytes);
    assert!(got.trailer.complete);
    let skipped: Vec<(String, String)> = got
        .trailer
        .skipped
        .iter()
        .map(|s| (s.search.clone().unwrap_or_default(), s.code.clone()))
        .collect();
    assert!(
        skipped.contains(&("Goal?req_type=Complete".into(), "upstream".into())),
        "{skipped:?}"
    );
    assert!(
        skipped.contains(&("Device?req_type=Complete".into(), "not_found".into())),
        "{skipped:?}"
    );
    assert!(
        skipped.contains(&("Immunization?req_type=Complete".into(), "forbidden".into())),
        "{skipped:?}"
    );
    assert_eq!(count(&got, "Goal"), 0);
    assert_eq!(count(&got, "CareTeam"), 1);
    assert_eq!(count(&got, "Binary"), 1);
    // A skip names no key, secret or patient id.
    let line = serde_json::to_string(&got.trailer).unwrap();
    assert!(!line.contains(KEY) && !line.contains(SECRET) && !line.contains(PATIENT_ID));
}

#[test]
fn resources_with_empty_ids_are_written_as_sent() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    // ICANotes writes empty strings for absent values.
    mock.body(
        "PatientDemographics",
        br#"[{"resource":{"resourceType":"Patient","id":"","name":[{"family":"Testpatient"}]},"request":{"method":"POST"}}]"#,
    );
    mock.body(
        "CareTeam",
        br#"[{"resource":{"resourceType":"CareTeam","id":null,"status":"active"}},{"resource":{"resourceType":"CareTeam","status":"inactive"}}]"#,
    );
    let (bytes, r) = export_bytes(&ctx, None);
    assert!(r.unwrap().is_none());
    let got = read(&bytes);
    assert!(got.trailer.complete, "{:?}", got.trailer);
    assert_eq!(count(&got, "Patient"), 1);
    assert_eq!(count(&got, "CareTeam"), 2);
    let patient = got
        .resources
        .iter()
        .find(|r| r.resource_type == "Patient")
        .unwrap();
    assert_eq!(patient.raw.matches("\"id\"").count(), 1, "{}", patient.raw);
}

#[test]
fn a_document_too_large_for_a_line_is_skipped_whole() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    // The synthetic C-CDA is a few KiB; as base64 in a Binary it is over a
    // 3000-byte line, and every other resource is under it.
    let (bytes, r) = export_lines(&ctx, None, 3000);
    assert!(r.unwrap().is_none());
    let got = read(&bytes);
    assert!(got.trailer.complete);
    assert_eq!(count(&got, "DocumentReference"), 0);
    assert_eq!(count(&got, "Binary"), 0);
    assert_eq!(count(&got, "CareTeam"), 1);
    let skip = got
        .trailer
        .skipped
        .iter()
        .find(|s| s.code == "too_large")
        .expect("a too_large skip");
    assert_eq!(skip.resource_type.as_deref(), Some("DocumentReference"));
    assert!(
        skip.reason.contains("documents download"),
        "{}",
        skip.reason
    );
}

#[test]
fn a_key_refused_mid_export_ends_the_stream_incomplete() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    mock.fault("Condition", 401);
    let (bytes, r) = export_bytes(&ctx, None);
    let ended = r.unwrap().expect("the export ended early");
    assert_eq!(ended.exit_code(), 3);
    let got = read(&bytes);
    assert!(!got.trailer.complete);
    assert_eq!(got.trailer.error.as_ref().unwrap().exit_code, Some(3));
    assert_eq!(count(&got, "MedicationRequest"), 2);
    assert_eq!(count(&got, "Observation"), 0);
}

#[test]
fn a_key_refused_before_the_header_writes_nothing() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    mock.revoke(KEY);
    let (bytes, r) = export_bytes(&ctx, None);
    let e = r.unwrap_err();
    assert_eq!(e.exit_code(), 3);
    assert!(bytes.is_empty());
    assert!(e
        .remedy()
        .unwrap_or_default()
        .contains("auth login --browser"));
}

#[test]
fn a_429_ends_the_export_and_the_next_run_sends_nothing() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    mock.fault("MedicationRequest", 429);
    let (bytes, r) = export_bytes(&ctx, None);
    let ended = r.unwrap().expect("the export ended early");
    assert_eq!(ended.exit_code(), 5);
    let got = read(&bytes);
    assert!(!got.trailer.complete);
    assert_eq!(count(&got, "AllergyIntolerance"), 2);
    // The block is kept in rate.json: the next run refuses before sending.
    let before = mock.seen().len();
    let (bytes, r) = export_bytes(&ctx, None);
    assert_eq!(r.unwrap_err().exit_code(), 5);
    assert!(bytes.is_empty());
    assert_eq!(mock.seen().len(), before);
}

#[test]
fn the_export_waits_out_icanotes_window_of_ten() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    // A two-second window keeps the test short; ICANotes' is ten minutes.
    // Set before the login's request, so every answer counts in it.
    mock.window(10, 2);
    login(&ctx, None).unwrap();
    let started = std::time::Instant::now();
    let (bytes, r) = export_bytes(&ctx, None);
    let ended = r.unwrap();
    assert!(ended.is_none(), "{:?}", ended.map(|e| e.to_string()));
    let got = read(&bytes);
    assert!(got.trailer.complete, "{:?}", got.trailer);
    assert_eq!(count(&got, "Binary"), 1);
    assert!(started.elapsed() >= std::time::Duration::from_secs(1));
}

#[test]
fn a_window_longer_than_max_wait_is_refused_not_waited() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    mock.window(3, 600);
    let config = ctx.config().unwrap();
    let profile = ctx.profile(&config).unwrap();
    let (_, cred) = ctx
        .grant(&config, &profile, &PatientArgs::default())
        .unwrap();
    let rate = RateLimiter::new(
        Some(dir.join("rate.json")),
        std::time::Duration::from_secs(60),
        Box::new(|_| {}),
    );
    let api = Api::new(
        config.api_base(),
        Box::new(Reqwest::new("icanotes", "0").unwrap()),
        rate,
    );
    for _ in 0..3 {
        api.patient_id(&cred.pair()).unwrap();
    }
    let e = api.patient_id(&cred.pair()).unwrap_err();
    assert_eq!(e.exit_code(), 5);
    assert!(e.remedy().unwrap_or_default().contains("--max-wait"));
}

#[test]
fn documents_download_writes_the_ccd() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    let out = dir.join("docs");
    commands::documents::run(
        &ctx,
        &DocumentsCmd::Download(DownloadArgs {
            id: None,
            all: true,
            output: out.clone(),
            force: false,
            who: PatientArgs::default(),
        }),
    )
    .unwrap();
    let files: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].to_string_lossy().into_owned();
    // The day, the title and the end of the document's id.
    assert!(
        name.starts_with("2020-01-02_Continuity_of_Care_Document_") && name.ends_with(".xml"),
        "{name}"
    );
    assert_eq!(
        name.len(),
        "2020-01-02_Continuity_of_Care_Document_".len() + 8 + 4
    );
    assert_eq!(std::fs::read(out.join(&name)).unwrap(), mock::CCD);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(out.join(&name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the file is owner-only");
    }
    // Again without --force: the file is there.
    let e = commands::documents::run(
        &ctx,
        &DocumentsCmd::Download(DownloadArgs {
            id: None,
            all: true,
            output: out.clone(),
            force: false,
            who: PatientArgs::default(),
        }),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2);
    // An id no document has.
    let e = commands::documents::run(
        &ctx,
        &DocumentsCmd::Download(DownloadArgs {
            id: Some("ccd-000000000000000000000000".into()),
            all: false,
            output: dir.join("one.xml"),
            force: false,
            who: PatientArgs::default(),
        }),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 4);
}

#[test]
fn api_passthrough_redacts_the_key_from_what_it_writes() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    // A server that echoes the query back.
    mock.body(
        "Goal",
        format!(
            "[{{\"echo\":\"userKey={KEY}&userSecret={}\"}}]",
            url::form_urlencoded::byte_serialize(SECRET.as_bytes()).collect::<String>()
        )
        .as_bytes(),
    );
    let file = dir.join("goal.json");
    commands::api::run(
        &ctx,
        &ApiArgs {
            method: "GET".into(),
            path: "Goal?req_type=Complete".into(),
            output: Some(file.clone()),
            who: PatientArgs::default(),
        },
    )
    .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains(KEY), "{text}");
    assert!(
        !text.contains("synthetic%2Bsecret") && !text.contains(SECRET),
        "{text}"
    );
    assert!(text.contains("[redacted]"), "{text}");
    // Echoed JSON-escaped and lowercase-encoded: still nothing, in the
    // bytes or in what they parse to.
    let escaped = SECRET
        .replace('/', "\\/")
        .replace('+', "\\u002B")
        .replace('=', "\\u003d");
    let lower: String = url::form_urlencoded::byte_serialize(SECRET.as_bytes())
        .collect::<String>()
        .to_ascii_lowercase();
    mock.body(
        "Goal",
        format!("[{{\"a\":\"{escaped}\",\"b\":\"x?userSecret={lower}&y\"}}]").as_bytes(),
    );
    commands::api::run(
        &ctx,
        &ApiArgs {
            method: "GET".into(),
            path: "Goal?req_type=Complete".into(),
            output: Some(file.clone()),
            who: PatientArgs::default(),
        },
    )
    .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    for shown in [text.clone(), parsed.to_string()] {
        assert!(!shown.contains("synthetic"), "{shown}");
        assert!(!shown.contains("secret"), "{shown}");
    }
    let seen = mock.seen();
    let last = seen.last().unwrap();
    assert_eq!(last.endpoint, "Goal");
    assert_eq!(last.params["patientID"], PATIENT_ID);
    // The key is never taken from the path.
    let e = commands::api::run(
        &ctx,
        &ApiArgs {
            method: "GET".into(),
            path: "Goal?userKey=x".into(),
            output: None,
            who: PatientArgs::default(),
        },
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2);
}

#[test]
fn a_transport_error_names_no_url_or_key() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    login(&ctx, None).unwrap();
    // Nothing listens on port 9 of 127.0.0.1.
    let mut config = ctx.config().unwrap();
    config.set("api_base", "http://127.0.0.1:9/API").unwrap();
    ctx.store.save(&config).unwrap();
    let (bytes, r) = export_bytes(&ctx, None);
    let e = r.unwrap_err();
    assert!(bytes.is_empty());
    let text = format!("{e} {:?}", e);
    assert!(
        !text.contains(KEY) && !text.contains(SECRET) && !text.contains("userKey"),
        "{text}"
    );
}

#[test]
fn status_check_logout_and_profile_removal() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let (status, v) = commands::auth::status_of(&ctx, false).unwrap();
    assert!(!status.authenticated);
    assert_eq!(v["patients"].as_array().unwrap().len(), 0);
    login(&ctx, Some("self")).unwrap();
    let (status, v) = commands::auth::status_of(&ctx, false).unwrap();
    assert!(status.authenticated);
    assert_eq!(v["patients"][0]["credential_in_keychain"], true);
    assert!(v["patients"][0].get("works").is_none());
    let (status, v) = commands::auth::status_of(&ctx, true).unwrap();
    assert!(status.authenticated);
    assert_eq!(v["patients"][0]["works"], true);
    mock.revoke(KEY);
    let (status, v) = commands::auth::status_of(&ctx, true).unwrap();
    assert!(!status.authenticated);
    assert_eq!(v["patients"][0]["works"], false);
    let text = v.to_string();
    assert!(!text.contains(KEY) && !text.contains(SECRET));

    commands::auth::run(&ctx, &AuthCmd::Status(StatusArgs { check: false })).unwrap();
    let keys_before = ctx.keys.vault.names().unwrap().len();
    assert_eq!(keys_before, 1);
    logout(&ctx, true).unwrap();
    assert!(ctx.keys.vault.names().unwrap().is_empty());
    let (status, _) = commands::auth::status_of(&ctx, false).unwrap();
    assert!(!status.authenticated);

    // Removing the profile takes its keys and its config.
    login(&ctx, None).unwrap_err(); // the key is revoked now
    let ctx2 = ctx_with(&dir, &mock, (OTHER_KEY, OTHER_SECRET));
    login(&ctx2, None).unwrap();
    assert_eq!(ctx2.keys.vault.names().unwrap().len(), 1);
    remove(&ctx2, "adult1").unwrap();
    assert!(ctx2.keys.vault.names().unwrap().is_empty());
    assert!(ctx2.config().unwrap().profiles.list().profiles.is_empty());
}

#[test]
fn export_needs_a_destination_and_a_known_patient() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let e = commands::records::run(
        &ctx,
        &icanotes::cli::RecordsCmd::Export(ExportArgs {
            who: PatientArgs::default(),
            since: None,
            ndjson: false,
            output: None,
        }),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2);
    // No key stored yet: exit 3 with the way to store one.
    let e = commands::records::run(
        &ctx,
        &icanotes::cli::RecordsCmd::Export(ExportArgs {
            who: PatientArgs::default(),
            since: None,
            ndjson: false,
            output: Some(dir.join("out")),
        }),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 3, "{e}");
    assert!(mock.seen().is_empty());
}

/// A context over the config, vault and key v0.1.3 wrote
/// (`fixtures/written-by-v0.1.3.json`), with `keys` as the keychain.
fn upgraded(dir: &Path, mock: &Mock, keys: &Arc<MemoryKeys>) -> Ctx {
    let old: Value = serde_json::from_str(include_str!("fixtures/written-by-v0.1.3.json")).unwrap();
    let mut config = old["config"].clone();
    config["api_base"] = mock.api_base().into();
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    std::fs::create_dir_all(dir.join("vault")).unwrap();
    for (file, sealed) in old["vault"].as_object().unwrap() {
        let bytes = STANDARD.decode(sealed.as_str().unwrap()).unwrap();
        std::fs::write(dir.join("vault").join(file), bytes).unwrap();
    }
    let key = Secret::new(old["vault_key"].as_str().unwrap());
    keys.set("vault-key", &key).unwrap();
    let mut ctx = ctx(dir, mock);
    ctx.keys = Keys::with_vault(Vault::new(keys.clone(), dir.join("vault")));
    ctx
}

/// The vault's entry files with their bytes.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let all = std::fs::read_dir(dir.join("vault")).unwrap();
    let mut all: Vec<_> = all.map(|f| f.unwrap().path()).collect();
    all.retain(|f| f.extension().is_some_and(|e| e == "pkv"));
    all.sort();
    all.into_iter()
        .map(|f| (f.clone(), std::fs::read(f).unwrap()))
        .collect()
}

/// What v0.1.3 stored is read with no new sign-in and no new vault key. A
/// rename moves nothing, and the config keeps the shape v0.1.3 reads until
/// then.
#[test]
fn what_an_earlier_release_stored_works_without_a_new_sign_in() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    let before = files(&dir);
    assert_eq!(before.len(), 2);
    let (status, v) = commands::auth::status_of(&ctx, true).unwrap();
    assert!(status.authenticated);
    assert_eq!(v["patients"][0]["label"], "self");
    assert_eq!(v["patients"][0]["works"], true);
    assert_eq!(v["patients"][0]["session"], "adult1/icanotes/100001");
    let raw = || std::fs::read_to_string(dir.join("config.json")).unwrap();
    assert!(!raw().contains("storage_name"), "{}", raw());

    commands::profiles::run(
        &ctx,
        &ProfilesWithoutAdopt::Rename {
            from: "adult1".into(),
            to: "home".into(),
        },
    )
    .unwrap();
    ctx.profile = Some("home".into());
    let (status, v) = commands::auth::status_of(&ctx, true).unwrap();
    assert!(status.authenticated);
    assert_eq!(v["profile"], "home");
    assert_eq!(v["patients"][0]["session"], "adult1/icanotes/100001");
    assert_eq!(files(&dir), before);
    assert_eq!(keys.writes(), 1, "the key stays the one that was there");

    // A profile added under the old name is another one, with no key.
    commands::profiles::run(
        &ctx,
        &ProfilesWithoutAdopt::Add {
            name: "adult1".into(),
        },
    )
    .unwrap();
    ctx.profile = Some("adult1".into());
    let (status, _) = commands::auth::status_of(&ctx, false).unwrap();
    assert!(!status.authenticated);
}

/// A keychain that does not give the vault's key has lost nothing. A new key
/// and the removal of a leftover stop before the window opens or the secret is
/// read, `auth status` and a read have the error, and nothing changes. `auth
/// logout` and `profiles remove` read no vault key, and stop only where nothing
/// can be deleted.
#[test]
fn a_keychain_that_does_not_give_the_key_stops_with_nothing_changed() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    ctx.window = Box::new(|_| panic!("the window opened"));
    let before = files(&dir);
    let raw = || std::fs::read_to_string(dir.join("config.json")).unwrap();
    let config = raw();
    let left = pk_cli_config::profile::leftovers::Leftover {
        storage_name: StorageName::parse("adult9").unwrap(),
        entries: 1,
        browser_profile: true,
        files: 0,
    };
    let refusals = Refusal::ALL.map(Some).into_iter().chain([None]);
    for (how, code) in refusals.zip([1, 3, 3, 5]) {
        match how {
            Some(how) => keys.refuse(how),
            None => keys.cut_off(),
        }
        let expect = |what: &str, r: Result<(), CliError>| {
            let e = r.err().unwrap_or_else(|| panic!("{what} went through"));
            assert_eq!(e.exit_code(), code, "{what}: {e}");
            if how.is_some() {
                assert_eq!(e.reason(), Some(Reason::KeyNotRead), "{what}: {e}");
            }
        };
        expect("login", login(&ctx, None));
        // Reading the secret would be exit 2: the variable is not set.
        expect(
            "set-credential",
            set_credential(&ctx, "ICANOTES_E2E_NOT_SET"),
        );
        expect("status", commands::auth::status_of(&ctx, false).map(drop));
        let c = ctx.config().unwrap();
        let grant = ctx.grant(&c, &stored(&ctx, "adult1"), &PatientArgs::default());
        expect("a read", grant.map(drop));
        ctx.forget_browser = Box::new(|_| panic!("the browser profile was touched"));
        expect(
            "a leftover",
            commands::profiles::remove_leftover(&ctx, &left),
        );
        ctx.forget_browser = Box::new(|_| Ok(false));
        assert_eq!(files(&dir), before);
        assert_eq!(raw(), config);
        if how.is_none() {
            expect("logout", logout(&ctx, false));
            expect("remove", remove(&ctx, "adult1"));
            assert_eq!(files(&dir), before);
            assert_eq!(raw(), config);
        }
    }
    assert!(mock.seen().is_empty(), "{:?}", mock.seen());

    keys.reconnect();
    keys.refuse(Refusal::Denied);
    let reads = keys.reads();
    logout(&ctx, false).unwrap();
    remove(&ctx, "adult2").unwrap();
    assert!(files(&dir).is_empty());
    assert!(settings(&ctx, "adult1").grants.is_empty());
    assert_eq!(keys.reads(), reads, "a dialog");
}

/// A profile removed while its sign-in window was open: the key that came back
/// is not stored, under its name or any other.
#[test]
fn a_key_of_a_profile_removed_meanwhile_is_not_stored() {
    let mock = Mock::start();
    let dir = tmp();
    let mut ctx = ctx(&dir, &mock);
    let config = dir.join("config.json");
    ctx.window = Box::new(move |req: &WindowRequest| {
        let mut c: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        c["profiles"] = serde_json::json!({});
        std::fs::write(&config, c.to_string()).unwrap();
        let pair = KeyPair::new(KEY, SECRET)?;
        assert!(matches!((req.confirm)(&pair), Confirm::Ready));
        Ok(pair)
    });
    let e = login(&ctx, None).unwrap_err();
    assert!(!e.to_string().contains(KEY), "{e}");
    assert!(ctx.keys.vault.names().unwrap().is_empty());
    assert!(ctx.configured().unwrap().is_empty());
}

/// With the vault's key lost, `auth status` says so and names `auth reset`,
/// which takes every key of every config.
#[test]
fn a_lost_vault_key_is_named_and_reset() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    keys.forget();
    let fresh = || Keys::with_vault(Vault::new(keys.clone(), dir.join("vault")));
    ctx.keys = fresh();
    let e = commands::auth::status_of(&ctx, false).err().unwrap();
    assert!(e.remedy().unwrap().contains("icanotes auth reset"), "{e}");
    let e = login(&ctx, None).unwrap_err();
    assert!(e.remedy().unwrap().contains("icanotes auth reset"), "{e}");
    let reset = |ctx: &Ctx, force| commands::auth::run(ctx, &AuthCmd::Reset { force });
    assert_eq!(reset(&ctx, false).unwrap_err().exit_code(), 6);
    assert_eq!(files(&dir).len(), 2);
    reset(&ctx, true).unwrap();
    assert!(files(&dir).is_empty());
    ctx.keys = fresh();
    login(&ctx, None).unwrap();
    assert!(
        commands::auth::status_of(&ctx, false)
            .unwrap()
            .0
            .authenticated
    );
}

/// A pair that does not parse is refused without being quoted, and nothing is
/// stored or sent.
#[test]
fn a_malformed_pair_is_refused_without_echoing_it() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let var = "ICANOTES_E2E_MALFORMED";
    for input in [
        "has space:secret-value-1",
        "only-one-part-secret-value-1",
        ":secret-value-1",
    ] {
        std::env::set_var(var, input);
        let e = set_credential(&ctx, var).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(
            !format!("{e} {:?}", e.remedy()).contains("secret-value-1"),
            "{e}"
        );
    }
    std::env::remove_var(var);
    assert!(ctx.keys.vault.names().unwrap().is_empty());
    assert!(mock.seen().is_empty());
}

/// A stored key that does not read is in its patient's row of `auth status`,
/// with the command that removes it and nothing of what it holds; the other
/// profile's is not touched by it.
#[test]
fn a_damaged_key_is_named_in_its_row() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    let entry = "adult1/icanotes/100001";
    ctx.keys
        .vault
        .put(entry, &Secret::new("not-a-key"))
        .unwrap();
    let (status, v) = commands::auth::status_of(&ctx, false).unwrap();
    assert!(!status.authenticated);
    let error = v["patients"][0]["error"].as_str().unwrap();
    assert!(
        error.contains("icanotes auth logout --profile adult1"),
        "{error}"
    );
    assert!(!v.to_string().contains("not-a-key"), "{v}");
    ctx.profile = Some("adult2".into());
    assert!(
        commands::auth::status_of(&ctx, false)
            .unwrap()
            .0
            .authenticated
    );
}

/// A second patient in `adult1`, as the config and vault of v0.1.3 can hold one.
fn with_second_patient(ctx: &Ctx) {
    let profile = stored(ctx, "adult1");
    ctx.update(|c| {
        let mut s: ProfileSettings = c.profiles.settings(&adult1())?;
        let second = Grant {
            id: "100002".into(),
            label: Some("other".into()),
            ..s.grants[0].clone()
        };
        s.upsert(second);
        c.profiles.set_settings(&adult1(), &s)
    })
    .unwrap();
    let pair = KeyPair::new(OTHER_KEY, OTHER_SECRET).unwrap();
    let key = pair.into_credential("100002".into(), "2026-01-02T03:04:05Z".into());
    ctx.keys.put(&profile, "icanotes/100002", &key).unwrap();
}

/// The way out of one damaged key removes that patient's alone: ICANotes shows
/// a secret once, so the healthy one must stay.
#[test]
fn a_damaged_keys_remedy_leaves_the_other_patients() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = upgraded(&dir, &mock, &Arc::new(MemoryKeys::new()));
    with_second_patient(&ctx);
    let put = |text: &str| {
        let entry = "adult1/icanotes/100001";
        ctx.keys.vault.put(entry, &Secret::new(text)).unwrap()
    };
    let first = || {
        let (_, v) = commands::auth::status_of(&ctx, false).unwrap();
        let rows = v["patients"].as_array().unwrap().clone();
        assert!(rows[1].get("error").is_none(), "{v}");
        rows[0]["error"].as_str().unwrap().to_string()
    };
    // One a newer release wrote in another shape is not damaged.
    put(r#"{"format":2,"keys":[]}"#);
    let newer = first();
    assert!(
        newer.contains("self-update") && !newer.contains("logout"),
        "{newer}"
    );
    put("not-a-key");
    let said = first();
    assert!(
        said.contains("icanotes auth logout --profile adult1 --patient 100001"),
        "{said}"
    );
    commands::auth::run(
        &ctx,
        &AuthCmd::Logout(LogoutArgs {
            patient: Some("100001".into()),
            forget: false,
        }),
    )
    .unwrap();
    let left = settings(&ctx, "adult1").grants;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, "100002");
    assert!(
        commands::auth::status_of(&ctx, false)
            .unwrap()
            .0
            .authenticated
    );
}

/// A key that could not be stored leaves the profile listing what it listed.
#[test]
fn a_key_that_cannot_be_stored_lists_no_patient() {
    let mock = Mock::start();
    let dir = tmp();
    for signed_in in [false, true] {
        let dir = dir.join(signed_in.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctx = ctx(&dir, &mock);
        if signed_in {
            login(&ctx, Some("self")).unwrap();
        }
        let before = settings(&ctx, "adult1").grants;
        // A directory is in the entry's place by the time the key is written.
        let scratch = dir.join("scratch");
        let name = Vault::new(MemoryKeys::new(), scratch.join("vault"));
        let entry = stored(&ctx, "adult1").storage().entry("icanotes/100001");
        name.put(&entry, &Secret::new("x")).unwrap();
        let file = files(&scratch)[0].0.file_name().unwrap().to_owned();
        let place = dir.join("vault").join(file);
        ctx.window = Box::new(move |req: &WindowRequest| {
            let pair = KeyPair::new(KEY, SECRET)?;
            assert!(matches!((req.confirm)(&pair), Confirm::Ready));
            assert_eq!(std::fs::remove_file(&place).is_ok(), signed_in);
            std::fs::create_dir_all(place.join("in-the-way")).unwrap();
            Ok(pair)
        });
        login(&ctx, Some("new")).unwrap_err();
        let after = settings(&ctx, "adult1").grants;
        let shape = |all: &[Grant]| serde_json::to_value(all).unwrap();
        assert_eq!(shape(&after), shape(&before));
    }
}

/// `auth logout` removes the keys the profile has once it holds the lock, also
/// one another icanotes stored after this one read the config.
#[test]
fn a_logout_takes_a_key_stored_while_it_waited() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let (locked, waits) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let ctx = ctx_with(&dir, &mock, (KEY, SECRET));
            let lock = Keys::with_vault(Vault::new(MemoryKeys::new(), dir.join("vault"))).lock;
            lock.forget(|| {
                let _ = locked.send(());
                // Long enough for the logout to have read the config and wait.
                std::thread::sleep(std::time::Duration::from_millis(600));
                let s: ProfileSettings = serde_json::from_value(serde_json::json!({
                    "grants": [{"id": PATIENT_ID, "organization": "icanotes",
                                "stored_at": "2026-01-02T03:04:05Z", "method": "browser"}]
                }))
                .unwrap();
                ctx.update(|c| c.profiles.set_settings(&adult1(), &s))
            })
            .unwrap();
        });
        waits.recv().unwrap();
        logout(&ctx, false).unwrap();
    });
    assert!(settings(&ctx, "adult1").grants.is_empty());
}

/// A sign-in that held the lock had listed its patient when the logout's first
/// pass ran, and stores the key after it: the second pass takes that key too.
#[test]
fn a_logout_during_a_sign_in_leaves_no_key() {
    let mock = Mock::start();
    let dir = tmp();
    let ctx = ctx(&dir, &mock);
    let (listed, waits) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            let ctx = ctx_with(&dir, &mock, (KEY, SECRET));
            ctx.keys
                .lock
                .forget(|| {
                    let s: ProfileSettings = serde_json::from_value(serde_json::json!({
                        "grants": [{"id": PATIENT_ID, "organization": "icanotes",
                                    "stored_at": "2026-01-02T03:04:05Z", "method": "browser"}]
                    }))
                    .unwrap();
                    ctx.update(|c| c.profiles.set_settings(&adult1(), &s))?;
                    listed.send(()).unwrap();
                    while !settings(&ctx, "adult1").grants.is_empty() {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let key = KeyPair::new(KEY, SECRET)?
                        .into_credential(PATIENT_ID.into(), "2026-01-02T03:04:05Z".into());
                    let entry = format!("icanotes/{PATIENT_ID}");
                    ctx.keys.put(&stored(&ctx, "adult1"), &entry, &key)
                })
                .unwrap();
        });
        waits.recv().unwrap();
        logout(&ctx, false).unwrap();
    });
    assert!(settings(&ctx, "adult1").grants.is_empty());
    assert!(files(&dir).is_empty(), "the key stayed");
}

/// `auth logout --forget` has removed the keys by the time it looks at the rest
/// of the vault: counting those needs no vault key.
#[test]
fn a_logout_that_forgets_needs_no_vault_key() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    keys.forget();
    ctx.keys = Keys::with_vault(Vault::new(keys.clone(), dir.join("vault")));
    logout(&ctx, true).unwrap();
    assert!(settings(&ctx, "adult1").grants.is_empty());
    assert_eq!(files(&dir).len(), 1, "adult2's");
}

/// v0.1.3 could leave a key with no patient listed for it. `profiles remove`
/// takes it too when the vault reads without a dialog; else it stays and
/// `profiles leftovers` has it.
#[test]
fn a_removed_profile_leaves_no_key_behind() {
    let mock = Mock::start();
    for dialog in [false, true] {
        let dir = tmp();
        let keys = Arc::new(MemoryKeys::new());
        let mut ctx = upgraded(&dir, &mock, &keys);
        let orphan = "adult1/icanotes/100009";
        ctx.keys.vault.put(orphan, &Secret::new("{}")).unwrap();
        ctx.keys = Keys::with_vault(Vault::new(keys.clone(), dir.join("vault")));
        if dialog {
            keys.refuse(Refusal::Denied);
        }
        remove(&ctx, "adult1").unwrap();
        assert_eq!(files(&dir).len(), if dialog { 2 } else { 1 });
        if dialog {
            keys.reconnect();
            let left = pk_cli_config::profile::leftovers::Leftover {
                storage_name: StorageName::parse("adult1").unwrap(),
                entries: 1,
                browser_profile: false,
                files: 0,
            };
            commands::profiles::remove_leftover(&ctx, &left).unwrap();
            assert_eq!(files(&dir).len(), 1);
        }
        ctx.profile = Some("adult2".into());
        assert!(
            commands::auth::status_of(&ctx, false)
                .unwrap()
                .0
                .authenticated
        );
    }
}

/// Settings that do not read name no patient, so the removal needs the vault's
/// key: not given, the browser profile and the keys stay.
#[test]
fn a_profile_with_settings_that_do_not_read_is_removed_whole_or_not_at_all() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let mut ctx = upgraded(&dir, &mock, &keys);
    let config = dir.join("config.json");
    let mut c: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    c["profiles"]["adult1"]["grants"] = "not a list".into();
    std::fs::write(&config, c.to_string()).unwrap();
    keys.refuse(Refusal::Denied);
    ctx.forget_browser = Box::new(|_| panic!("the browser profile was touched"));
    let e = remove(&ctx, "adult1").unwrap_err();
    assert_eq!(e.reason(), Some(Reason::KeyNotRead), "{e}");
    assert_eq!(files(&dir).len(), 2);
    assert!(ctx.configured().unwrap().stored(&adult1()).is_ok());

    keys.reconnect();
    ctx.forget_browser = Box::new(|_| Ok(false));
    remove(&ctx, "adult1").unwrap();
    assert_eq!(files(&dir).len(), 1);
    assert!(ctx.configured().unwrap().stored(&adult1()).is_err());
}

/// `auth reset` is cli-common's: every key of every config goes, and the
/// vault's key; the profiles stay. (Its `auth-reset/v1`, with `keys_removed`
/// beside `entries_removed`, is cli-common's `Reset` with `count_as`.)
#[test]
fn a_reset_takes_every_key_and_leaves_the_profiles() {
    let mock = Mock::start();
    let dir = tmp();
    let keys = Arc::new(MemoryKeys::new());
    let ctx = upgraded(&dir, &mock, &keys);
    ctx.keys
        .vault
        .put("adult9/icanotes/100009", &Secret::new("{}"))
        .unwrap();
    let profiles = ctx.configured().unwrap();
    assert!(!ctx.keys.vault.names().unwrap().is_empty());
    let code = commands::auth::run(&ctx, &AuthCmd::Reset { force: true }).unwrap();
    assert_eq!(code, 0);
    let fresh = Keys::with_vault(Vault::new(keys.clone(), dir.join("vault")));
    assert!(fresh.vault.names().unwrap().is_empty());
    assert_eq!(
        ctx.configured().unwrap().names().count(),
        profiles.names().count()
    );
}
