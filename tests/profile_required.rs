//! Every command names its login, and nothing picks one silently
//! (medical-common DESIGN.md §1.1). The tests are pk-med-records'; this is
//! icanotes' command table.

use clap::CommandFactory;
use pk_med_records::test_util::commands::{Commands, Needs::*};

fn commands() -> Commands {
    Commands::new(
        env!("CARGO_BIN_EXE_icanotes"),
        icanotes::cli::Cli::command(),
        // The arguments leave only the command's login missing.
        &[
            ("auth login", &["--browser"], Login),
            ("auth set-credential", &["--stdin"], Login),
            ("auth status", &[], Login),
            ("auth logout", &[], Login),
            ("auth reset", &[], Nothing),
            ("auth key", &[], Nothing),
            ("patients list", &[], Login),
            ("records export", &["--ndjson"], Records),
            ("documents list", &[], Records),
            ("documents download", &["doc-1", "-o", "out"], Records),
            ("api", &["GET", "Goal?req_type=Complete"], Login),
            ("orgs list", &[], Nothing),
            ("orgs search", &["icanotes"], Nothing),
            ("profiles list", &[], Nothing),
            ("profiles add", &["adult9"], Nothing),
            ("profiles rename", &["adult1", "adult9"], Nothing),
            ("profiles remove", &["adult1"], Nothing),
            ("profiles leftovers", &[], Nothing),
            ("config path", &[], Nothing),
            ("config show", &[], Nothing),
            (
                "config set",
                &["portal_url", "https://portal.invalid/"],
                Nothing,
            ),
            ("config unset", &["portal_url"], Nothing),
            ("self-update", &["--check"], Nothing),
            ("completions", &["bash"], Nothing),
            ("info", &[], Nothing),
        ],
    )
    // `auth status` of a profile with no key does not open the vault.
    .reads_a_sign_in(&["profiles", "leftovers"])
}

pk_med_records::command_tests!(commands());
