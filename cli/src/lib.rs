mod check;
mod checkpoint;
mod codegraph;
pub mod connector;
mod datecheck;
pub mod enrollment;
pub mod enrollment_auto;
pub mod envelope;
mod federation;
pub mod guidance;
pub mod harness;
pub(crate) mod hooks;
pub mod hub_check;
mod hub_lint;
pub mod hub_sync;
pub mod ipc;
pub mod json;
mod lint;
mod markdown;
pub mod markers;
mod memory;
pub mod provisioning;
pub mod seal;
pub mod seal_cache;
mod service;
pub mod sha256;
mod state;
pub mod transport;
mod workspaces;

pub fn run(mut args: impl Iterator<Item = String>) -> i32 {
    match args.next().as_deref() {
        Some("--version") | Some("-V") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("state") => state::run(args),
        Some("codegraph") => codegraph::run(args),
        Some("datecheck") => datecheck::run(args),
        Some("hooks") => hooks::run(args),
        Some("lint") => lint::run(args),
        Some("checkpoint") => checkpoint::run(args),
        Some("check") => check::run(args),
        Some("federation") => federation::run(args),
        Some("hook") => harness::run(args),
        Some("workspaces") => workspaces::run(args),
        Some("seal") => seal::run(args),
        Some("hub") => run_hub(args),
        _ => {
            usage();
            1
        }
    }
}

/// `loam hub <list|check|sync|code|checkout|scan-paths>`.
fn run_hub(mut args: impl Iterator<Item = String>) -> i32 {
    match args.next().as_deref() {
        Some("list") => hub_sync::list_cli::run(args),
        Some("check") => hub_check::run(args),
        Some("sync") => hub_sync::cli::run(args),
        Some("code") => hub_sync::code_cli::run(args),
        Some("checkout") => hub_sync::checkout_cli::run(args),
        Some("scan-paths") => hub_lint::scan_paths(args),
        _ => {
            usage();
            1
        }
    }
}

fn usage() {
    eprintln!(
        "Usage:\n  loam state [--fast] <workspace-root>\n  loam codegraph index <wiki-root> [--codebase-root <codebase-root>]\n  loam codegraph walk <codebase-root> [--exclusions <file>] [--summary] [--no-gitignore] [--ref <commit>] [--generator-version <opaque>]\n  loam codegraph diff <codebase-root> [<wiki-root>] [--exclusions <file>] [--no-gitignore] [--strict] [--ref <commit>] [--generator-version <opaque>]\n  loam datecheck <check|fix> <wiki-root> [--offset +HH:MM]\n  loam hooks begin <global-root> --harness <id> --hook <id> --workspace <absolute-path> --plugin-version <semver> [--session-id <id>]\n  loam hooks finish <global-root> --id <positive-integer> --status <succeeded|failed|continued> [--action <spawn_worker|skip|request_worker>] [--reason <id>] [--detail <diagnostic>]\n  loam hooks event <global-root> --id <positive-integer> --event <type> [--phase <phase>] --outcome <outcome> [typed event fields]\n  loam hooks worker-start <global-root> --id <positive-integer> [--origin <external|fallback>] [--session-id <id>]\n  loam hooks worker-finish <global-root> --id <positive-integer> --status <succeeded|skipped|failed> --reason <id> [--origin <external|fallback>] [--session-id <id>] [--detail <diagnostic>]\n  loam hooks list [<global-root>] [--harness <id>] [--hook <id>] [--status <started|succeeded|failed|continued>] [--session-id <id>] [--limit <1..1000>]\n  loam lint [--only guidance|hub|markdown|memory|seals|work] [--fix] [--changed-from <ref>] <workspace-root> [--now 'YYYY-MM-DD HH:MM ±HH:MM']\n  loam checkpoint verify <note.md>\n  loam checkpoint state [--window <minutes>] [<workspace-root>]\n  loam check versions <repo-root> [--plugin | --runtime]\n  loam hook <opencode|claude|codex|cursor> [--workspace <absolute-path>]\n  loam workspaces list [--checkpoints] [--limit <N>] [--json]\n  loam workspaces add <path>\n  loam workspaces import [--ledger <path>]\n  loam workspaces prune [--yes]\n  loam seal hash <file> <anchor>\n  loam seal verify [<page>[#^anchor]] [--json] [--now <stamp>]\n  loam seal status [--json] [--now <stamp>]\n  loam seal trust init|add <principal> <pubkey>|show\n  loam hub list [--remote] [--json] [--verbose]\n  loam hub check [--hub <id>] [--json] [--verbose] [--allow-unknown] [--config <check.json>]\n  loam hub sync [--dry-run] [--accept <repo>@<oid>]... [--accept-revocations <source>]... [--prune] [--verbose] [--json]\n  loam hub code add <path> [--link <url>] [--hub <collection>] | remove <path> | list [--json] [--verbose]\n  loam hub checkout add <path> [--hub <collection>] | remove <path> | list [--json] [--verbose]\n  loam hub scan-paths <file>...\n\n  lint runs all five domains by default; --only runs exactly one.\n  The hub domain (HUB001-HUB009) runs only under --only hub.\n  --fix regenerates the AGENTS.md `loam:memory-map` region and writes\n  nothing outside its fenced markers. Rewriting tools (lint --fix,\n  datecheck fix) skip sealed spans and report SEL008.\n  --now overrides the clock for date-relative rules; it exists for\n  deterministic tests and replay, not for routine use.\n  hub check exits 0 ok, 2 drift, 3 unknown (--allow-unknown downgrades unknown only), 1 usage or config.\n  hub sync exits 0 ok, 1 usage or config, 2 source unavailable, 3 held/pending/diverged awaiting you, 4 index partial, 5 revocation cap tripped, 6 lock busy.\n  hub code exits 0 ok, 1 usage or refused path, 3 no match, ambiguous or migration pending, 6 lock busy.\n  hub checkout exits 0 ok, 1 usage, config, refused path or binding, 3 no match or ambiguous, 6 lock busy.\n  hub scan-paths exits 0 clean, 1 home-directory path found (HUB009), 2 usage or unreadable file.\n  seal exits 0 ok, 1 refused or non-citable, 2 usage or malformed input.\n  checkpoint verify always exits 0: it must never block a save.\n  check versions is offline and asserts one version within each domain:\n  plugin (released as v<version>) and runtime (released as cli-v<version>).\n  The two are independent and are never compared to each other."
    );
}

/// Serializes tests that mutate process-global env vars read by the config-dir
/// resolution ladder (`LOAM_CONFIG_DIR`). cargo runs the test binary
/// multi-threaded, so two tests setting the same var otherwise race. Hold the
/// returned guard for the set → call → restore window. Poison-tolerant: a test
/// that panics under the lock still hands the next test a usable guard.
#[cfg(test)]
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    #[test]
    fn library_dispatch_keeps_the_existing_invalid_command_contract() {
        assert_eq!(super::run(["not-a-command".to_owned()].into_iter()), 1);
    }

    #[test]
    fn launcher_version_reports_the_compiled_runtime_version() {
        assert_eq!(super::run(["--version".to_owned()].into_iter()), 0);
    }
}
