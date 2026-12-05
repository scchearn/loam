//! Opaque qmd indexing of sync-managed hubs.
//!
//! Each live hub is indexed under its `hub-<8hex>` collection (never a repo,
//! org or host name: collection names reach every session through the qmd
//! MCP). Steps are recorded in the registry's progress flags, so a failed
//! embed is retried on the next run without re-running `add`:
//!
//! 1. `qmd collection add <wiki root> --name <collection> --mask ...`, then,
//!    for engagement and restricted hubs, `qmd collection exclude <name>` so
//!    their content never answers a default query made in another session
//!    (org hubs stay included; a session inside the hub binds its collection
//!    explicitly). The exclude is part of step 1: until it succeeds the hub is
//!    not marked added, so it is retried and counts as not indexed. (`add`
//!    itself indexes the files, so the exclude cannot precede it; the window
//!    is one sync step.)
//! 2. ONE `qmd update` per run, after every add. qmd 2.8.3 accepts `-c` on
//!    `update` but ignores it: it re-scans every collection and runs their
//!    `update:` hooks, so a per-hub call would repeat all of that per hub.
//!    The single call arms `indexed_update` for every hub that needed it.
//!    When a fetch deleted files in any hub, `qmd cleanup` follows that
//!    `update` once (update alone leaves deleted documents indexed); its
//!    outcome is its own step.
//! 3. `qmd embed -c <collection>` per hub (scoped). `update` alone leaves
//!    vectors stale, and `embed` may download its embedding model on first
//!    run: a non-forge network call, deliberately outside the forge-host-only
//!    assertion.
//!
//! qmd stores the collection path (the opaque clone directory), the name and
//! the mask in its own config; no context strings are ever set. Every call
//! passes `--index index` and runs from a loam-owned directory: qmd otherwise
//! walks up from the cwd for a project-local `.qmd/index.yml`, which would
//! override the global config and `QMD_CONFIG_DIR` (a cloned hub or a parent
//! directory could plant one). qmd absent is "unindexed", never a failed
//! sync. Nothing here writes into a clone.
use super::registry::{Entry, Registry, RegistryError, State, SyncLock};
use crate::hub_check::{Fail, Tier, Tool};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The collection mask. `.git/` is always excluded (on top of qmd's own
/// hidden-directory filter; fast-glob negation is honoured by qmd). `code/`
/// is excluded only when the hub's root IS its wiki (`wiki_root == path`):
/// there a top-level `code/` holds client clones. With the `wiki/` layout the
/// clones sit at `<path>/code/`, outside the indexed root, and `wiki/code/`
/// holds code pages that must be indexed.
pub fn mask_for(wiki_root: &str, path: &str) -> String {
    if wiki_root == path {
        "**/*.md,!code/**,!.git/**".to_owned()
    } else {
        "**/*.md,!.git/**".to_owned()
    }
}

const SHORT_LIMIT: Duration = Duration::from_secs(10 * 60);
const EMBED_LIMIT: Duration = Duration::from_secs(40 * 60);

/// Why a qmd call did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QmdFail {
    /// qmd is not installed (not on `PATH`).
    Missing,
    /// qmd ran and refused, or could not be started.
    Failed,
    Timeout,
}

/// The qmd seam: tests substitute a fake.
pub trait QmdRunner {
    fn run(&self, args: &[String]) -> Result<(), QmdFail>;

    /// Like [`run`](Self::run) but returns stdout. The default returns
    /// nothing, which callers treat as "unknown" (and act conservatively).
    fn capture(&self, args: &[String]) -> Result<String, QmdFail> {
        self.run(args).map(|()| String::new())
    }
}

/// Spawns the real `qmd`: time-bounded, stdin closed, `GIT_*` stripped, run
/// from a loam-owned directory with `--index index`. `pinned` also points its
/// config and index at a private directory.
#[derive(Clone, Debug)]
pub struct ProcessQmd {
    env: Vec<(String, String)>,
    cwd: PathBuf,
    limit_override: Option<Duration>,
}

impl ProcessQmd {
    /// Production: qmd's own configuration and index. `cwd` must be a
    /// loam-owned directory (the config root or clone root), never a hub.
    pub fn new(cwd: &Path) -> Self {
        Self {
            env: Vec::new(),
            cwd: cwd.to_owned(),
            limit_override: None,
        }
    }

    /// qmd's config dir, cache dir and index file all live under `dir`, so
    /// nothing touches the user's real index (tests and dry integrations).
    /// The caller creates `dir/run`, the working directory.
    pub fn pinned(dir: &Path) -> Self {
        let run = dir.join("run");
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        Self {
            env: vec![
                ("QMD_CONFIG_DIR".to_owned(), s(dir.join("config"))),
                ("XDG_CONFIG_HOME".to_owned(), s(dir.join("xdg-config"))),
                ("XDG_CACHE_HOME".to_owned(), s(dir.join("cache"))),
                ("INDEX_PATH".to_owned(), s(dir.join("cache/index.sqlite"))),
            ],
            cwd: run,
            limit_override: None,
        }
    }

    pub fn with_limit(mut self, limit: Duration) -> Self {
        self.limit_override = Some(limit);
        self
    }
}

impl ProcessQmd {
    fn tool(&self, args: &[String]) -> Result<(Tool, Vec<String>), QmdFail> {
        let limit =
            self.limit_override
                .unwrap_or(if args.first().map(String::as_str) == Some("embed") {
                    EMBED_LIMIT
                } else {
                    SHORT_LIMIT
                });
        let tool = Tool::with_env_limit("qmd", self.env.clone(), limit).map_err(|f| match f {
            Fail::NoTool(_) => QmdFail::Missing,
            _ => QmdFail::Failed,
        })?;
        let mut full = vec!["--index".to_owned(), "index".to_owned()];
        full.extend_from_slice(args);
        Ok((tool.in_dir(&self.cwd), full))
    }
}

fn map_fail(f: Fail) -> QmdFail {
    match f {
        Fail::Timeout => QmdFail::Timeout,
        _ => QmdFail::Failed,
    }
}

impl QmdRunner for ProcessQmd {
    fn run(&self, args: &[String]) -> Result<(), QmdFail> {
        let (tool, full) = self.tool(args)?;
        tool.exec_status(&full).map_err(map_fail)
    }

    fn capture(&self, args: &[String]) -> Result<String, QmdFail> {
        let (tool, full) = self.tool(args)?;
        let out = tool.exec_bytes(&full).map_err(map_fail)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

/// How one step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Ran and succeeded this run.
    Done,
    /// Recorded complete by an earlier run; not repeated.
    AlreadyDone,
    /// Not attempted: an earlier step did not complete, or not applicable.
    Skipped,
    Failed(QmdFail),
    /// `add` was refused and the collection is absent: most likely the path
    /// and mask already belong to another collection in the user's qmd.
    AddRefused,
    /// The single global `qmd update` failed (a broken user hook, say).
    UpdateFailed,
}

impl Step {
    pub fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::AlreadyDone => "already_done",
            Self::Skipped => "skipped",
            Self::Failed(QmdFail::Missing) => "qmd_missing",
            Self::Failed(QmdFail::Timeout) => "timeout",
            Self::Failed(QmdFail::Failed) => "failed",
            Self::AddRefused => "add_refused_path_may_belong_to_another_collection",
            Self::UpdateFailed => "update_failed",
        }
    }

    fn ok(self) -> bool {
        matches!(self, Self::Done | Self::AlreadyDone)
    }
}

/// Per-hub result: add, exclude, update and embed are reported separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOutcome {
    pub repo: String,
    pub collection: String,
    pub add: Step,
    /// `qmd collection exclude` (engagement and restricted hubs only;
    /// `Skipped` for org hubs, which stay in default queries).
    pub exclude: Step,
    /// `qmd collection remove` run because `exclude` failed after a good
    /// `add`: the privacy control fails closed (`Skipped` otherwise).
    pub rollback: Step,
    pub update: Step,
    /// `qmd cleanup` after the run's `update`, only when a fetch deleted files
    /// in some hub (`Skipped` otherwise). Reported on its own.
    pub cleanup: Step,
    pub embed: Step,
}

impl IndexOutcome {
    /// Searchable with fresh vectors. A failed exclude withholds the later
    /// steps, so it also keeps this false.
    pub fn indexed(&self) -> bool {
        self.add.ok()
            && self.update.ok()
            && (self.cleanup == Step::Skipped || self.cleanup.ok())
            && self.embed.ok()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexReport {
    pub outcomes: Vec<IndexOutcome>,
    /// False once qmd was found missing; the remaining hubs are "unindexed".
    pub qmd_available: bool,
    /// Repo ids left without a finished index (a failed step or no qmd).
    pub unindexed: Vec<String>,
}

/// Repo ids whose landed range deleted files.
pub fn deleted_repos(report: &super::engine::Report) -> BTreeSet<String> {
    report
        .outcomes
        .iter()
        .filter(|o| o.deleted)
        .map(|o| o.repo.clone())
        .collect()
}

/// Repo ids the engine report changed on disk (cloned or fast-forwarded).
pub fn changed_repos(report: &super::engine::Report) -> BTreeSet<String> {
    report
        .outcomes
        .iter()
        .filter(|o| matches!(o.status, "cloned" | "updated"))
        .map(|o| o.repo.clone())
        .collect()
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_owned()).collect()
}

fn step(r: Result<(), QmdFail>) -> Step {
    match r {
        Ok(()) => Step::Done,
        Err(e) => Step::Failed(e),
    }
}

/// Brings every live hub's index up to date. `changed` names the repos whose
/// content moved this run: their update and embed steps are re-armed. A hub
/// with an unfinished step from an earlier run resumes at that step.
/// Unchanged, fully indexed hubs cause no qmd call at all. The registry is
/// saved after every recorded step.
pub fn index_hubs<Q: QmdRunner>(
    qmd: &Q,
    registry: &mut Registry,
    registry_path: &Path,
    lock: &SyncLock,
    changed: &BTreeSet<String>,
    deleted: &BTreeSet<String>,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<IndexReport, RegistryError> {
    let mut report = IndexReport {
        qmd_available: true,
        ..IndexReport::default()
    };
    let targets: Vec<String> = registry
        .entries
        .iter()
        .filter(|e| matches!(e.state, State::Live | State::Held) && e.progress.cloned)
        .map(|e| e.forge_repo_id.clone())
        .collect();
    let pos = |registry: &Registry, id: &str| {
        registry
            .entries
            .iter()
            .position(|e| e.forge_repo_id == id)
            .expect("target came from the registry")
    };
    let mut work: Vec<IndexOutcome> = Vec::new();
    // Phase 1: re-arm changed hubs, then add (and exclude) where needed.
    for id in &targets {
        let idx = pos(registry, id);
        if changed.contains(id) {
            let p = &mut registry.entries[idx].progress;
            p.indexed_update = false;
            p.indexed_embed = false;
            // Recorded before any qmd call: a crash or a failed cleanup must
            // not lose the fact that the index holds deleted pages.
            if deleted.contains(id) {
                p.cleanup_pending = true;
            }
            registry.save(lock, registry_path, now)?;
        }
        let e = &registry.entries[idx];
        let p = e.progress;
        if p.indexed_add && p.indexed_update && p.indexed_embed && !p.cleanup_pending {
            continue;
        }
        let mut out = IndexOutcome {
            repo: id.clone(),
            collection: e.collection.clone(),
            add: Step::AlreadyDone,
            exclude: Step::Skipped,
            rollback: Step::Skipped,
            update: Step::Skipped,
            cleanup: Step::Skipped,
            embed: Step::Skipped,
        };
        if !report.qmd_available {
            out.add = Step::Skipped;
        } else if !p.indexed_add {
            let (collection, wiki_root, tier) = (e.collection.clone(), e.wiki_root.clone(), e.tier);
            let mask = mask_for(&e.wiki_root, &e.path);
            out.add = run_add(qmd, &collection, &wiki_root, &mask);
            if out.add.ok() && tier != Tier::Org {
                out.exclude = step(qmd.run(&args(&["collection", "exclude", &collection])));
            }
            let excluded = out.exclude.ok() || tier == Tier::Org;
            if out.add.ok() && !excluded {
                // Fail closed: never leave a restricted collection searchable.
                out.rollback = step(qmd.run(&args(&["collection", "remove", &collection])));
            }
            if out.add.ok() && excluded {
                let p = &mut registry.entries[idx].progress;
                p.indexed_add = true;
                // `add` indexes the files itself: a freshly added hub needs no
                // separate update.
                if out.add == Step::Done {
                    p.indexed_update = true;
                }
                registry.save(lock, registry_path, now)?;
            }
            if matches!(out.add, Step::Failed(QmdFail::Missing))
                || matches!(out.exclude, Step::Failed(QmdFail::Missing))
            {
                report.qmd_available = false;
            }
        }
        work.push(out);
    }
    // Phase 2: ONE `qmd update` for every hub that needs it (see module docs).
    let needs_update: Vec<usize> = (0..work.len())
        .filter(|&i| {
            let idx = pos(registry, &work[i].repo);
            let p = registry.entries[idx].progress;
            p.indexed_add && (!p.indexed_update || p.cleanup_pending)
        })
        .collect();
    if !needs_update.is_empty() && report.qmd_available {
        let result = match step(qmd.run(&args(&["update"]))) {
            Step::Failed(QmdFail::Failed) => Step::UpdateFailed,
            other => other,
        };
        if matches!(result, Step::Failed(QmdFail::Missing)) {
            report.qmd_available = false;
        }
        // Deleted pages leave the index only through `cleanup`, so any run
        // with a hub's `cleanup_pending` set runs it once, after `update`.
        // The flag clears only when it succeeds; a failed cleanup leaves the
        // hub unindexed and is retried next run.
        let pending = |registry: &Registry, id: &str| {
            registry.entries[pos(registry, id)].progress.cleanup_pending
        };
        let wants_cleanup = result.ok()
            && report.qmd_available
            && needs_update
                .iter()
                .any(|&i| pending(registry, &work[i].repo));
        let cleanup = if wants_cleanup {
            let c = step(qmd.run(&args(&["cleanup"])));
            if matches!(c, Step::Failed(QmdFail::Missing)) {
                report.qmd_available = false;
            }
            c
        } else {
            Step::Skipped
        };
        for &i in &needs_update {
            work[i].update = result;
            let idx = pos(registry, &work[i].repo);
            let mut cleaned = true;
            if registry.entries[idx].progress.cleanup_pending {
                work[i].cleanup = cleanup;
                cleaned = cleanup.ok();
                if cleaned {
                    registry.entries[idx].progress.cleanup_pending = false;
                }
            }
            if result.ok() && cleaned {
                registry.entries[idx].progress.indexed_update = true;
            }
        }
        if result.ok() {
            registry.save(lock, registry_path, now)?;
        }
    }
    // Phase 3: embed per hub (scoped), only after its add and update.
    for out in &mut work {
        let idx = pos(registry, &out.repo);
        let p = registry.entries[idx].progress;
        if p.indexed_add && p.indexed_update && !p.indexed_embed && report.qmd_available {
            out.embed = step(qmd.run(&args(&["embed", "-c", &out.collection])));
            if out.embed.ok() {
                registry.entries[idx].progress.indexed_embed = true;
                registry.save(lock, registry_path, now)?;
            } else if matches!(out.embed, Step::Failed(QmdFail::Missing)) {
                report.qmd_available = false;
            }
        }
        // Steps recorded by an earlier run are reported as such.
        if p.indexed_update && out.update == Step::Skipped {
            out.update = Step::AlreadyDone;
        }
        if p.indexed_embed && out.embed == Step::Skipped {
            out.embed = Step::AlreadyDone;
        }
    }
    for out in work {
        if !out.indexed() {
            report.unindexed.push(out.repo.clone());
        }
        report.outcomes.push(out);
    }
    Ok(report)
}

/// `collection add`. When qmd refuses, `collection show` tells a collection
/// of ours that already exists (a crashed earlier run, or a moved wiki root)
/// from a refusal for another reason. An existing collection is removed and
/// re-added so its stored path and mask are exactly ours.
fn run_add<Q: QmdRunner>(qmd: &Q, collection: &str, wiki_root: &str, mask: &str) -> Step {
    let add = args(&[
        "collection",
        "add",
        wiki_root,
        "--name",
        collection,
        "--mask",
        mask,
    ]);
    match qmd.run(&add) {
        Ok(()) => Step::Done,
        Err(QmdFail::Failed) => match qmd.capture(&args(&["collection", "show", collection])) {
            Ok(shown) => {
                // Crash recovery with the root unmoved: the collection is
                // already ours, keep it (the caller re-applies `exclude`).
                if stored_path(&shown).is_some_and(|p| p == wiki_root) {
                    return Step::AlreadyDone;
                }
                // The root moved (or is unknown): replace it.
                if qmd
                    .run(&args(&["collection", "remove", collection]))
                    .is_err()
                {
                    return Step::Failed(QmdFail::Failed);
                }
                step(qmd.run(&add))
            }
            // Ours is absent, so the refusal is not "already added": qmd
            // refuses an identical path and mask under another name.
            Err(QmdFail::Failed) => Step::AddRefused,
            Err(e) => Step::Failed(e),
        },
        Err(e) => Step::Failed(e),
    }
}

/// The `Path:` line of `qmd collection show`.
fn stored_path(shown: &str) -> Option<&str> {
    shown
        .lines()
        .find_map(|l| l.trim().strip_prefix("Path:"))
        .map(str::trim)
}

/// How `unindex` ended: the removal and the orphan cleanup, separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unindexed {
    pub remove: Step,
    pub cleanup: Step,
}

/// Drops an entry's collection from qmd (`collection remove`, then `cleanup`
/// for the orphaned vectors). When the removal succeeds the entry's index
/// progress is cleared, so a hub granted again later is indexed afresh. The
/// caller (revocation, T6) saves the registry.
///
/// Assumption: `remove` exits non-zero only for "not found" or a real
/// failure, and `collection show` exits non-zero only for "not found"; so
/// remove failing while show also fails means the collection is already gone.
/// A show failing for another reason is indistinguishable and treated the
/// same (the qmd CLI exposes only exit codes here).
pub fn unindex<Q: QmdRunner>(qmd: &Q, entry: &mut Entry) -> Unindexed {
    let collection = entry.collection.clone();
    let remove = match qmd.run(&args(&["collection", "remove", &collection])) {
        Ok(()) => Step::Done,
        Err(QmdFail::Failed) => match qmd.run(&args(&["collection", "show", &collection])) {
            Err(QmdFail::Failed) => Step::AlreadyDone,
            _ => Step::Failed(QmdFail::Failed),
        },
        Err(e) => Step::Failed(e),
    };
    if remove.ok() {
        entry.progress.indexed_add = false;
        entry.progress.indexed_update = false;
        entry.progress.indexed_embed = false;
    }
    let cleanup = if remove.ok() {
        step(qmd.run(&args(&["cleanup"])))
    } else {
        Step::Skipped
    };
    Unindexed { remove, cleanup }
}
