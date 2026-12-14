use clap::{CommandFactory, Parser};
use pk_cli_core::info::{AuthInfo, CliInfo};
use pk_cli_core::{output, CliError};
use pk_cli_selfupdate::Updater;

use icanotes::cli::{Cli, Command, RecordsCmd};
use icanotes::commands::{self, Ctx, BIN, REPO};

/// The profiles `info` declares: the records stream, and the C-CDA
/// documents through `documents list|download`.
const PROFILES: &[&str] = &["health-records/v1", "documents/v1"];

fn main() {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // An export that failed before its stream began: after the line
            // people read, its `--json` document as stderr's last line, for
            // medrec to read its reason (medical-common v0.6.20). One that
            // failed after the header ended its stream and exited already.
            if let Command::Records(RecordsCmd::Export(a)) = &cli.command {
                if a.ndjson && !cli.common.json {
                    std::process::exit(pk_med_records::fail_before_header(&e));
                }
            }
            std::process::exit(output::fail(&e, cli.common.json));
        }
    }
}

/// The command; `Ok` with the exit code to end with: a report's own (`auth
/// key`), else 0.
fn run(cli: &Cli) -> Result<i32, CliError> {
    let given = cli.profile.profile.clone();
    if let Some(command) = cli.command.without_profile() {
        pk_med_records::refuse_profile(given.as_deref(), BIN, command)?;
    }
    // Commands that need neither the config nor the vault run first, so
    // `info` and `completions` work wherever the binary does.
    match &cli.command {
        Command::Completions { shell } => {
            clap_complete::generate(*shell, &mut Cli::command(), BIN, &mut std::io::stdout());
            return Ok(0);
        }
        Command::Info => {
            info(cli.config.clone());
            return Ok(0);
        }
        Command::SelfUpdate(args) => {
            return Updater {
                repo: REPO.into(),
                binary: BIN.into(),
                target: env!("BUILD_TARGET").into(),
                current: env!("CARGO_PKG_VERSION").into(),
            }
            .run(args, cli.common.json, cli.common.quiet)
            .map(|()| 0);
        }
        _ => {}
    }
    let ctx = Ctx::for_binary(cli.common.clone(), cli.config.clone(), given)?;
    let done = match &cli.command {
        Command::Auth(cmd) => return commands::auth::run(&ctx, cmd),
        Command::Orgs(cmd) => commands::orgs::run(&ctx, cmd),
        Command::Profiles(cmd) => commands::profiles::run(&ctx, cmd),
        Command::Patients(cmd) => commands::patients::run(&ctx, cmd),
        Command::Records(cmd) => commands::records::run(&ctx, cmd),
        Command::Documents(cmd) => commands::documents::run(&ctx, cmd),
        Command::Api(args) => commands::api::run(&ctx, args),
        Command::Config(cmd) => commands::config::run(&ctx, cmd),
        Command::Completions { .. } | Command::Info | Command::SelfUpdate(_) => unreachable!(),
    };
    done.map(|()| 0)
}

fn info(config: Option<std::path::PathBuf>) {
    let mut info = CliInfo::new(
        BIN,
        env!("CARGO_PKG_VERSION"),
        &format!("https://github.com/{REPO}"),
        AuthInfo {
            required: true,
            method: "password".into(),
            login_hint: Some(format!(
                "{BIN} profiles add <NAME>, then {BIN} auth login --browser --profile <NAME> (or {BIN} auth set-credential --profile <NAME>)"
            )),
        },
        &[
            "orgs", "profiles", "auth", "patients", "records", "documents", "api", "config",
        ],
    )
    .with_profiles(PROFILES);
    // Login commands take --profile, so a records store passes one.
    info.capabilities
        .push(pk_med_records::LOGIN_PROFILES.to_string());
    let mut v = serde_json::to_value(&info).expect("CliInfo serializes to JSON");
    // Whether a key is set up, and where setup is explained; from the
    // config file only, so `info` still runs anywhere and never prompts.
    v["setup"] = commands::setup_state(config);
    output::json(&v);
}
