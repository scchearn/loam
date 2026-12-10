//! Engagement code repo lists and the clone map. An engagement hub's marker
//! (`.loam-hub.json`) lists client code repos by URL; [`sync_code`] reads
//! those lists from the hubs' committed objects, and [`refresh_clones`]
//! brings the machine-local clone map in line with them: it re-verifies
//! bindings and candidates by reading git config files, records candidates
//! found among hook-ledger session directories, releases repos no active
//! engagement lists, and reports each listed repo. Nothing here clones,
//! fetches, pulls, checks out, writes into or deletes a client repo, creates
//! the hub's `code/`, runs git in a code repo or mints a token for client
//! code; the only git it runs reads a hub's own objects.
//!
//! Rules the code below keeps:
//! - Only links `followable` returns are listed: the source tier and the
//!   effective tier (marker narrowing applied) must both be engagement.
//! - The marker is read from the committed object database at `HEAD`, capped
//!   at `MAX_MARKER_BYTES`, never from the working tree.
//! - Links are validated by shape alone (`links::validate_marker_link`);
//!   `role: client-code` sources play no part.
//! - Links are deduplicated on their repo key (`repo_key`).
//! - Only `hub code add` binds. A candidate is a proposal; a released record
//!   returns to `bound` only if `hub code add` made it.
//! - A hub whose list could not be read this run (source unavailable, marker
//!   invalid) keeps the list the map already holds; one revoked, gone or no
//!   longer engagement-tier drops its list, which releases its bindings.
//! - The 1.3.x migration ([`migrate`]) runs first, under the lock: it binds
//!   no loam-made `<hub>/code/<dir>` clone (each is reported once), turns
//!   revoked `code_links` into released records, removes only
//!   `<hub>/code/.tmp-*` (through `revoke.rs`), and saves the clone map
//!   before it rewrites the registry.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::checkouts;
use super::clones::{self, CloneMap, HubRepos, Listed, MatchKind, Record, RecordState};
use super::config::{normalize, Role, Source};
use super::engine::{
    is_clone_dir, read_marker, EngineError, Env, Git, MarkerState, Options, SourceListing,
};
use super::forge::ListedRepo;
use super::links::{followable, hub_tier, CodeLink};
use super::registry::{normalize_repo_id, Registry, State, SyncLock};
use super::repo_key::{self, RepoKey};
use crate::hub_check::Tier;

/// The directory under an engagement hub where 1.3.x cloned client code.
/// Kept as a name: the hold, the skeleton ignore rule and the qmd mask still
/// protect it, and prune refuses while clones sit there.
pub const CODE_DIR: &str = "code";

/// What one listed code repo (or one released record) is on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeOutcome {
    /// The engagement hub's registry id; empty when the hub is gone.
    pub hub: String,
    /// The hub's collection.
    pub collection: String,
    /// The canonical link URL (no credentials); empty for a refused link.
    pub link: String,
    /// `bound`, `bound_missing`, `candidate`, `not_on_this_machine`,
    /// `released`, `ambiguous` or `refused`.
    pub status: &'static str,
    /// The refusal code, `count=<n>` for candidates, or empty.
    pub detail: String,
    /// Local paths (bindings, candidates, a released record). Output hides
    /// them unless `--verbose`.
    pub paths: Vec<String>,
}

/// A hub's committed repo list, as read this run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubList {
    pub hub: String,
    pub collection: String,
    /// Valid links, deduplicated on their repo key, in marker order.
    pub links: Vec<CodeLink>,
}

/// A record that became (or still is) released and whose one-time
/// `code_repo_released` note is due.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released {
    pub collection: String,
    pub link: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeReport {
    pub outcomes: Vec<CodeOutcome>,
    /// `(hub id, canonical url)` of validated `client_shared` links; this
    /// module neither clones nor indexes them.
    pub client_shared: Vec<(String, String)>,
    /// Run-level notes: `marker_invalid <reason>`, `hub_not_listed`,
    /// `code_candidate_forgotten`, ...
    pub notes: Vec<String>,
    /// The lists read this run, one per engagement hub whose marker was read.
    pub lists: Vec<HubList>,
    /// One-time `code_repo_released` notes due this run.
    pub released: Vec<Released>,
}

/// The hub clone's tier before its marker narrows it: the narrowest tier any
/// granting source assigns.
fn source_tier(sources: &[&Source]) -> Tier {
    use super::links::breadth;
    sources
        .iter()
        .map(|s| s.tier)
        .max_by_key(|t| breadth(*t))
        .unwrap_or(Tier::Restricted)
}

struct Runner {
    git: Git,
    clone_root: PathBuf,
    /// Adopted checkout records by collection (`Env.adopted`).
    adopted: BTreeMap<String, checkouts::Record>,
    report: CodeReport,
}

/// The adopted record for `entry` (its collection is adopted at exactly the
/// entry's path), as `Env::adopted_entry`. An adopted checkout is checked
/// before any clone-root rule: it is never swept, even under a clone root.
fn adopted_entry<'a>(
    adopted: &'a BTreeMap<String, checkouts::Record>,
    entry: &super::registry::Entry,
) -> Option<&'a checkouts::Record> {
    adopted
        .get(&entry.collection)
        .filter(|r| checkouts::same_path(Path::new(&r.path), Path::new(&entry.path)))
}

/// Reads every registered engagement hub's committed repo list. Call it
/// after `engine::sync`, then [`refresh_clones`] once revocation has run.
/// `lock` is required unless `opts.dry_run`. The pass writes nothing and
/// makes no network call; it only reads committed markers.
pub fn sync_code(
    env: &Env,
    lock: Option<&SyncLock>,
    registry: &Registry,
    inputs: &[SourceListing],
    opts: &Options,
) -> Result<CodeReport, EngineError> {
    if lock.is_none() && !opts.dry_run {
        return Err(EngineError::LockRequired);
    }
    let clone_root = normalize(&env.clone_root);
    let hooks = clone_root.join(".nohooks");
    let mut pass = Runner {
        git: Git::new(opts.git, hooks, opts.git_timeout, opts.capture_cap),
        clone_root,
        adopted: env.adopted.clone(),
        report: CodeReport::default(),
    };
    pass.run(registry, inputs);
    Ok(pass.report)
}

impl Runner {
    fn run(&mut self, registry: &Registry, inputs: &[SourceListing]) {
        // Hubs we list and the sources that grant each.
        let mut listed: BTreeMap<String, (ListedRepo, Vec<&Source>)> = BTreeMap::new();
        for input in inputs {
            if input.source.role != Role::Ours {
                continue;
            }
            if let Ok(listing) = &input.listing {
                for repo in &listing.repos {
                    let slot = listed
                        .entry(normalize_repo_id(&repo.forge_repo_id))
                        .or_insert_with(|| (repo.clone(), Vec::new()));
                    if !slot.1.iter().any(|s| s.id == input.source.id) {
                        slot.1.push(&input.source);
                    }
                }
            }
        }
        for entry in &registry.entries {
            if entry.tier != Tier::Engagement || !matches!(entry.state, State::Live | State::Held) {
                continue;
            }
            let Some((_, sources)) = listed.get(&entry.forge_repo_id) else {
                self.report.notes.push("hub_not_listed".to_owned());
                continue;
            };
            let tier = source_tier(sources);
            let delegated = sources.iter().any(|s| s.tier_from_marker);
            self.hub(entry, tier, delegated);
        }
    }

    fn hub(&mut self, entry: &super::registry::Entry, source_tier: Tier, delegated: bool) {
        let hub_dir = PathBuf::from(&entry.path);
        // An adopted checkout is read at the commit sync last landed there,
        // never at HEAD (the user's own commits are not the hub's list).
        let treeish = match adopted_entry(&self.adopted, entry) {
            Some(record) => {
                if !clones::is_work_tree(&hub_dir) {
                    self.report.notes.push("hub_path_refused".to_owned());
                    return;
                }
                if record.landed_oid.is_empty() {
                    // Nothing landed yet: keep the list the map holds.
                    self.report.notes.push("hub_not_landed".to_owned());
                    return;
                }
                record.landed_oid.clone()
            }
            None => {
                if !entry.path_is_under(&self.clone_root) || !is_clone_dir(&hub_dir) {
                    self.report.notes.push("hub_path_refused".to_owned());
                    return;
                }
                "HEAD".to_owned()
            }
        };
        let marker = match read_marker(&self.git, &hub_dir, &treeish) {
            MarkerState::Valid(m) => m,
            MarkerState::Absent => Default::default(),
            MarkerState::Invalid(why) => {
                // Fail closed: nothing new is followed; the map keeps the
                // list it already holds for this hub.
                self.report.notes.push(format!("marker_invalid {why}"));
                return;
            }
        };
        let effective = hub_tier(source_tier, delegated, marker.tier);
        let follow = followable(
            if delegated { effective } else { source_tier },
            effective,
            &marker,
        );
        for why in &follow.refused {
            self.report.outcomes.push(CodeOutcome {
                hub: entry.forge_repo_id.clone(),
                collection: entry.collection.clone(),
                link: String::new(),
                status: "refused",
                detail: why.code().to_owned(),
                paths: Vec::new(),
            });
        }
        for link in &follow.client_shared {
            self.report
                .client_shared
                .push((entry.forge_repo_id.clone(), link.url.clone()));
        }
        let mut seen = BTreeSet::new();
        let mut links = Vec::new();
        for link in &follow.code {
            if seen.insert(link.key.clone()) {
                links.push(link.clone());
            }
        }
        self.report.lists.push(HubList {
            hub: entry.forge_repo_id.clone(),
            collection: entry.collection.clone(),
            links,
        });
    }
}

// ---------------------------------------------------------------------------
// The clone map pass
// ---------------------------------------------------------------------------

/// The hook ledger's session directories (`hook_run.workspace`), read-only.
/// A missing ledger has none; rows that are not UTF-8 or not absolute are
/// skipped. The ledger is resolved as `loam workspaces import` resolves it.
pub fn ledger_cwds() -> Result<Vec<PathBuf>, String> {
    let ledger = crate::harness::HookPaths::from_env()
        .global_root
        .join(crate::hooks::DATABASE_NAME);
    Ok(crate::hooks::ledger_workspaces(&ledger)?
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect())
}

/// The best match between a work tree's remotes and `listed`: an exact key
/// on any remote wins over a path-only match. `None` when the clone cannot
/// be read or no remote matches.
fn match_clone(toplevel: &Path, listed: &[RepoKey]) -> Option<(RepoKey, MatchKind, String)> {
    let remotes = clones::remotes(toplevel).ok()?;
    let mut path_only = None;
    for remote in &remotes {
        for url in &remote.urls {
            match repo_key::matches_url(listed, url) {
                repo_key::Match::Exact(i) => {
                    return Some((listed[i].clone(), MatchKind::Exact, remote.name.clone()))
                }
                repo_key::Match::PathOnly(i) if path_only.is_none() => {
                    path_only = Some((listed[i].clone(), MatchKind::PathOnly, remote.name.clone()));
                }
                _ => {}
            }
        }
    }
    path_only
}

/// Whether any remote of the work tree at `toplevel` matches `key` among
/// `listed` (exactly, or path-only by the same rule [`match_clone`] uses).
/// Unlike [`match_clone`] it does not stop at the first matching remote, so a
/// clone whose remotes match two listed repos keeps a candidate for each.
fn clone_matches_key(toplevel: &Path, listed: &[RepoKey], key: &RepoKey) -> bool {
    let Ok(remotes) = clones::remotes(toplevel) else {
        return false;
    };
    remotes
        .iter()
        .flat_map(|r| &r.urls)
        .any(|url| match repo_key::matches_url(listed, url) {
            repo_key::Match::Exact(i) | repo_key::Match::PathOnly(i) => &listed[i] == key,
            repo_key::Match::None => false,
        })
}

/// A recorded path that is still a work tree root on this machine.
fn present(path: &str) -> bool {
    clones::is_work_tree(Path::new(path))
}

/// Brings `map` in line with the lists `report` read and the registry as
/// revocation left it, records ledger candidates, and appends one outcome
/// per listed repo and per released record to `report`. Reads git config
/// files and stats paths; runs no process and writes nothing (the caller
/// saves the map under the sync lock).
pub fn refresh_clones(
    report: &mut CodeReport,
    map: &mut CloneMap,
    registry: &Registry,
    ledger: &[PathBuf],
) {
    // Display URLs for keys that leave the lists this run.
    let mut urls: BTreeMap<(String, RepoKey), String> = BTreeMap::new();
    for (collection, hub) in &map.hubs {
        for l in &hub.listed {
            urls.insert((collection.clone(), l.key.clone()), l.url.clone());
        }
    }

    // 1. Each engagement hub's list: fresh when read, else the one held.
    let fresh: BTreeMap<&str, &HubList> = report
        .lists
        .iter()
        .map(|l| (l.collection.as_str(), l))
        .collect();
    let mut hubs: BTreeMap<String, HubRepos> = BTreeMap::new();
    for entry in &registry.entries {
        if entry.tier != Tier::Engagement || entry.state == State::Revoked {
            continue;
        }
        let old = map.hubs.get(&entry.collection);
        let listed = match fresh.get(entry.collection.as_str()) {
            Some(list) => list
                .links
                .iter()
                .map(|l| Listed {
                    key: l.key.clone(),
                    url: l.url.clone(),
                    shape: l.shape,
                })
                .collect(),
            None => match old {
                Some(old) => old.listed.clone(),
                None => continue,
            },
        };
        hubs.insert(
            entry.collection.clone(),
            HubRepos {
                listed,
                legacy_notes_shown: old
                    .map(|h| h.legacy_notes_shown.clone())
                    .unwrap_or_default(),
                // The migration runs first and adds every hub it knew;
                // one new this run has no 1.3.x state to migrate.
                migrated: old.is_none_or(|h| h.migrated),
            },
        );
    }
    map.hubs = hubs;
    for (collection, hub) in &map.hubs {
        for l in &hub.listed {
            urls.insert((collection.clone(), l.key.clone()), l.url.clone());
        }
    }
    let listed_here = |map: &CloneMap, collection: &str, key: &RepoKey| -> bool {
        map.hubs
            .get(collection)
            .is_some_and(|h| h.listed.iter().any(|l| &l.key == key))
    };
    let mut by_key: BTreeMap<RepoKey, Vec<String>> = BTreeMap::new();
    for (collection, hub) in &map.hubs {
        for l in &hub.listed {
            by_key
                .entry(l.key.clone())
                .or_default()
                .push(collection.clone());
        }
    }
    let keys: Vec<RepoKey> = by_key.keys().cloned().collect();

    // 2. Re-verify every record.
    let mut forgotten = false;
    let mut kept: Vec<Record> = Vec::new();
    for mut r in std::mem::take(&mut map.records) {
        let listed = listed_here(map, &r.collection, &r.key);
        match r.state {
            RecordState::Bound if !listed => r.state = RecordState::Released,
            RecordState::Released if listed && r.bound_by == clones::BoundBy::Add => {
                r.state = RecordState::Bound;
                r.released_note_shown = false;
            }
            RecordState::Candidate => {
                if !listed {
                    continue;
                }
                // Still a non-loam work tree the path rule allows, whose
                // remotes still match the record's key.
                let path = Path::new(&r.path);
                let still = present(&r.path)
                    && crate::state::resolve_wiki_root(path).is_none()
                    && clones::path_allowed(path, registry).is_ok()
                    && clone_matches_key(path, &keys, &r.key);
                if !still {
                    forgotten = true;
                    continue;
                }
            }
            _ => {}
        }
        if r.state == RecordState::Released && !r.released_note_shown {
            r.released_note_shown = true;
            let link = urls
                .get(&(r.collection.clone(), r.key.clone()))
                .cloned()
                .unwrap_or_else(|| format!("https://{}/{}", r.key.host, r.key.path));
            report.released.push(Released {
                collection: r.collection.clone(),
                link,
                path: r.path.clone(),
            });
        }
        kept.push(r);
    }
    map.records = kept;
    if forgotten {
        report.notes.push("code_candidate_forgotten".to_owned());
    }

    // 3. Ledger candidates: never bound, never a walk of the home directory.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for cwd in ledger {
        if keys.is_empty() {
            break;
        }
        if !cwd.is_absolute() || !cwd.is_dir() {
            continue;
        }
        let Some(top) = clones::toplevel(cwd) else {
            continue;
        };
        if crate::state::resolve_wiki_root(cwd).is_some()
            || crate::state::resolve_wiki_root(&top).is_some()
            || clones::path_allowed(&top, registry).is_err()
        {
            continue;
        }
        let path = clones::canonical_path(&top);
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some((key, matched, remote_name)) = match_clone(&top, &keys) else {
            continue;
        };
        // A path the user bound (to any repo or hub) is never re-proposed.
        if map
            .records
            .iter()
            .any(|r| r.path == path && (r.key == key || r.state == RecordState::Bound))
        {
            continue;
        }
        for collection in by_key.get(&key).into_iter().flatten() {
            map.records.push(Record {
                state: RecordState::Candidate,
                key: key.clone(),
                path: path.clone(),
                collection: collection.clone(),
                remote_name: remote_name.clone(),
                matched,
                bound_by: clones::BoundBy::None,
                bound_at: String::new(),
                released_note_shown: false,
            });
        }
    }

    // 4. One outcome per listed repo, then one per released record.
    let hub_id = |collection: &str| -> String {
        registry
            .entries
            .iter()
            .find(|e| e.collection == collection)
            .map(|e| e.forge_repo_id.clone())
            .unwrap_or_default()
    };
    for (collection, hub) in &map.hubs {
        let id = hub_id(collection);
        for l in &hub.listed {
            let of = |state: RecordState| -> Vec<&Record> {
                map.records
                    .iter()
                    .filter(|r| r.state == state && r.key == l.key && &r.collection == collection)
                    .collect()
            };
            let bound = of(RecordState::Bound);
            let candidates = of(RecordState::Candidate);
            let (status, detail, paths): (&'static str, String, Vec<String>) = if !bound.is_empty()
            {
                let paths = bound.iter().map(|r| r.path.clone()).collect();
                if bound.iter().any(|r| present(&r.path)) {
                    ("bound", String::new(), paths)
                } else {
                    ("bound_missing", String::new(), paths)
                }
            } else if by_key.get(&l.key).is_some_and(|c| c.len() > 1) {
                ("ambiguous", String::new(), Vec::new())
            } else if !candidates.is_empty() {
                (
                    "candidate",
                    format!("count={}", candidates.len()),
                    candidates.iter().map(|r| r.path.clone()).collect(),
                )
            } else {
                ("not_on_this_machine", String::new(), Vec::new())
            };
            report.outcomes.push(CodeOutcome {
                hub: id.clone(),
                collection: collection.clone(),
                link: l.url.clone(),
                status,
                detail,
                paths,
            });
        }
    }
    for r in map
        .records
        .iter()
        .filter(|r| r.state == RecordState::Released)
    {
        let link = urls
            .get(&(r.collection.clone(), r.key.clone()))
            .cloned()
            .unwrap_or_else(|| format!("https://{}/{}", r.key.host, r.key.path));
        report.outcomes.push(CodeOutcome {
            hub: hub_id(&r.collection),
            collection: r.collection.clone(),
            link,
            status: "released",
            detail: String::new(),
            paths: vec![r.path.clone()],
        });
    }
}

// ---------------------------------------------------------------------------
// 1.3.x migration
// ---------------------------------------------------------------------------

/// A 1.3.x loam-made clone under `<hub>/code/<dir>`, reported once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyClone {
    /// Canonical local path (output hides it unless `--verbose`).
    pub path: String,
    /// Its config shows `--single-branch` or `--no-tags`.
    pub limited: bool,
}

/// What one migration pass did; every list is empty on a migrated install.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Migration {
    /// Legacy clones whose one-time note is due this run.
    pub legacy: Vec<LegacyClone>,
    /// Revoked `code_links` records turned into released records this run.
    pub released: usize,
    /// `code/.tmp-*` directories removed, and ones that could not be.
    pub tmp_removed: Vec<String>,
    pub tmp_failed: Vec<String>,
    /// The one-time `runtime_repoint` note is due this run.
    pub runtime_repoint: bool,
}

/// Why the migration could not save.
#[derive(Debug)]
pub enum MigrationError {
    Map(clones::CloneMapError),
    Registry(super::registry::RegistryError),
}

impl MigrationError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Map(e) => e.code(),
            Self::Registry(e) => e.code(),
        }
    }
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Map(e) => e.fmt(f),
            Self::Registry(e) => e.fmt(f),
        }
    }
}

/// A live engagement hub: the only kind whose `code/` the migration scans.
pub(crate) fn live_engagement(entry: &super::registry::Entry) -> bool {
    entry.tier == Tier::Engagement && entry.state != State::Revoked
}

/// An engagement hub revoked (in 1.3.x or since) and not yet pruned: its
/// `code/.tmp-*` would block `--prune` as nested clones.
fn revoked_engagement(entry: &super::registry::Entry) -> bool {
    entry.tier == Tier::Engagement && entry.state == State::Revoked
}

/// A real directory (not a symlink).
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// `<hub>/code` when the hub is not an adopted checkout, sits under the
/// clone root and `code` is a real directory; the migration reads and
/// deletes nowhere else. An adopted checkout is never loam-made (1.3.x
/// never cloned into one), so it has no legacy clones to report.
fn legacy_code_dir(
    clone_root: &Path,
    adopted: &BTreeMap<String, checkouts::Record>,
    entry: &super::registry::Entry,
) -> Option<PathBuf> {
    if adopted_entry(adopted, entry).is_some() {
        return None;
    }
    let code = Path::new(&entry.path).join(CODE_DIR);
    (entry.path_is_under(clone_root) && real_dir(&code)).then_some(code)
}

/// The hub's `code/.tmp-*` may be removed: never in an adopted checkout,
/// only under the clone root.
fn tmp_sweep_allowed(
    clone_root: &Path,
    adopted: &BTreeMap<String, checkouts::Record>,
    entry: &super::registry::Entry,
) -> bool {
    adopted_entry(adopted, entry).is_none() && entry.path_is_under(clone_root)
}

/// The registry or map still needs the 1.3.x migration: an entry carries
/// `pending_links` or `code_links`, or a live engagement hub lacks the map's
/// `migrated` marker. `hub sync` runs the migration; `hub code list` only
/// reports this.
pub fn migration_pending(registry: &Registry, map: &CloneMap) -> bool {
    registry.entries.iter().any(|e| {
        !e.pending_links.is_empty()
            || !e.code_links.is_empty()
            || (live_engagement(e) && !map.hubs.get(&e.collection).is_some_and(|h| h.migrated))
    })
}

/// Migration step 1, in memory: turns each revoked 1.3.x `code_links`
/// record whose clone still exists into a `released` record (never a
/// candidate or a legacy clone), marks each other `<hub>/code/<dir>` clone
/// of a not-yet-migrated live engagement hub as shown and returns its
/// one-time note, and marks `runtime_repoint` shown when any 1.3.x client
/// code state exists. Binds nothing; reads directory entries and git config
/// files only. Idempotent: notes already marked shown are not returned again.
/// `adopted` (the hub checkout map's adopted records) is checked before any
/// clone-root rule.
pub fn migrate_map(
    clone_root: &Path,
    adopted: &BTreeMap<String, checkouts::Record>,
    registry: &Registry,
    map: &mut CloneMap,
) -> Migration {
    let mut out = Migration::default();
    let mut found_legacy = false;
    for entry in &registry.entries {
        if !entry.pending_links.is_empty() || !entry.code_links.is_empty() {
            found_legacy = true;
        }
        let code = legacy_code_dir(clone_root, adopted, entry);
        let mut released_dirs: BTreeSet<&str> = BTreeSet::new();
        for rec in entry.code_links.iter().filter(|r| r.revoked) {
            let Some(code) = &code else { continue };
            let dir = code.join(&rec.dir);
            // A record whose link no longer canonicalizes falls through to
            // a legacy clone note: it is still a loam-made copy on disk.
            let Ok(key) = repo_key::canonicalize(&rec.url) else {
                continue;
            };
            if !real_dir(&dir) {
                continue;
            }
            released_dirs.insert(rec.dir.as_str());
            let path = clones::canonical_path(&dir);
            let released = Record {
                state: RecordState::Released,
                key,
                path,
                collection: entry.collection.clone(),
                remote_name: String::new(),
                matched: MatchKind::Link,
                bound_by: clones::BoundBy::Migration,
                bound_at: String::new(),
                released_note_shown: false,
            };
            match map.records.iter_mut().find(|r| {
                r.key == released.key
                    && r.path == released.path
                    && r.collection == released.collection
            }) {
                // A candidate proposed before the migration ran: revoked
                // copies are never proposed.
                Some(r) if r.state == RecordState::Candidate => {
                    *r = released;
                    out.released += 1;
                }
                Some(_) => {}
                None => {
                    map.records.push(released);
                    out.released += 1;
                }
            }
        }
        if !live_engagement(entry) {
            if revoked_engagement(entry)
                && code.is_some()
                && !super::revoke::code_tmp_dirs(Path::new(&entry.path)).is_empty()
            {
                found_legacy = true;
            }
            continue;
        }
        let hub = map.hubs.entry(entry.collection.clone()).or_default();
        if hub.migrated {
            continue;
        }
        let Some(code) = &code else { continue };
        if !super::revoke::code_tmp_dirs(Path::new(&entry.path)).is_empty() {
            found_legacy = true;
        }
        let Ok(rd) = std::fs::read_dir(code) else {
            continue;
        };
        let mut dirs: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|item| Some((item.file_name().into_string().ok()?, item.path())))
            .filter(|(name, path)| {
                super::registry::is_code_dir_name(name)
                    && !released_dirs.contains(name.as_str())
                    && real_dir(path)
                    && std::fs::symlink_metadata(path.join(".git")).is_ok()
            })
            .collect();
        dirs.sort();
        for (name, path) in dirs {
            found_legacy = true;
            if hub.legacy_notes_shown.contains(&name) {
                continue;
            }
            hub.legacy_notes_shown.push(name);
            out.legacy.push(LegacyClone {
                path: clones::canonical_path(&path),
                limited: limited_clone(&path),
            });
        }
    }
    const REPOINT: &str = "runtime_repoint";
    if found_legacy && !map.notes_shown.iter().any(|n| n == REPOINT) {
        map.notes_shown.push(REPOINT.to_owned());
        out.runtime_repoint = true;
    }
    out
}

/// The clone was made `--single-branch` (its `origin` fetches one named
/// branch, no `*` refspec) or `--no-tags`.
fn limited_clone(path: &Path) -> bool {
    let Ok(remotes) = clones::remotes(path) else {
        return false;
    };
    let Some(origin) = remotes
        .iter()
        .find(|r| r.name == "origin")
        .or(remotes.first())
    else {
        return false;
    };
    let single = !origin.fetch.is_empty() && origin.fetch.iter().all(|f| !f.contains('*'));
    single || origin.tag_opt.as_deref() == Some("--no-tags")
}

/// Runs the 1.3.x migration under the sync lock, before anything else in
/// the run can save the registry: step 1 ([`migrate_map`]) is saved to the
/// clone map, step 2 removes each not-yet-migrated hub's `code/.tmp-*`
/// through the guarded remover and marks it migrated (saved again), step 3
/// rewrites the registry with `pending_links: []` and no `code_links`. Each
/// step finds its own work, so a run killed between any two is completed
/// by the next. A hub whose `.tmp-*` could not all be removed stays
/// unmigrated and is retried next run.
#[allow(clippy::too_many_arguments)]
pub fn migrate(
    clone_root: &Path,
    adopted: &BTreeMap<String, checkouts::Record>,
    lock: &SyncLock,
    registry: &mut Registry,
    registry_path: &Path,
    map: &mut CloneMap,
    map_path: &Path,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<Migration, MigrationError> {
    let before = map.clone();
    let mut out = migrate_map(clone_root, adopted, registry, map);
    if *map != before {
        map.save(lock, map_path, now).map_err(MigrationError::Map)?;
    }
    let before = map.clone();
    for entry in registry.entries.iter().filter(|e| live_engagement(e)) {
        let Some(hub) = map.hubs.get_mut(&entry.collection) else {
            continue;
        };
        if hub.migrated {
            continue;
        }
        // An adopted checkout is marked migrated without any delete.
        if tmp_sweep_allowed(clone_root, adopted, entry) {
            let (removed, failed) = super::revoke::remove_code_tmp(Path::new(&entry.path));
            let text = |p: PathBuf| p.to_string_lossy().into_owned();
            out.tmp_removed.extend(removed.into_iter().map(text));
            if !failed.is_empty() {
                out.tmp_failed.extend(failed.into_iter().map(text));
                continue;
            }
        }
        hub.migrated = true;
    }
    // A hub already revoked keeps no clone-map hub entry (so no marker), but
    // its leftover `code/.tmp-*` would make `--prune` refuse it as a nested
    // clone forever: remove them each run (idempotent, guarded the same way).
    for entry in registry.entries.iter().filter(|e| revoked_engagement(e)) {
        if tmp_sweep_allowed(clone_root, adopted, entry) {
            let (removed, failed) = super::revoke::remove_code_tmp(Path::new(&entry.path));
            let text = |p: PathBuf| p.to_string_lossy().into_owned();
            out.tmp_removed.extend(removed.into_iter().map(text));
            out.tmp_failed.extend(failed.into_iter().map(text));
        }
    }
    if *map != before {
        map.save(lock, map_path, now).map_err(MigrationError::Map)?;
    }
    let legacy = registry
        .entries
        .iter()
        .any(|e| !e.pending_links.is_empty() || !e.code_links.is_empty());
    if legacy {
        for e in &mut registry.entries {
            e.pending_links.clear();
            e.code_links.clear();
        }
        registry
            .save(lock, registry_path, now)
            .map_err(MigrationError::Registry)?;
    }
    Ok(out)
}
