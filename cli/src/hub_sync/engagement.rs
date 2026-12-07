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
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::clones::{self, CloneMap, HubRepos, Listed, MatchKind, Record, RecordState};
use super::config::{normalize, Role, Source};
use super::engine::{
    is_clone_dir, read_marker, EngineError, Env, Git, MarkerState, Options, SourceListing,
};
use super::forge::ListedRepo;
use super::links::{effective_tier, followable, CodeLink};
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
    report: CodeReport,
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
            self.hub(entry, tier);
        }
    }

    fn hub(&mut self, entry: &super::registry::Entry, source_tier: Tier) {
        let hub_dir = PathBuf::from(&entry.path);
        if !entry.path_is_under(&self.clone_root) || !is_clone_dir(&hub_dir) {
            self.report.notes.push("hub_path_refused".to_owned());
            return;
        }
        let marker = match read_marker(&self.git, &hub_dir, "HEAD") {
            MarkerState::Valid(m) => m,
            MarkerState::Absent => Default::default(),
            MarkerState::Invalid(why) => {
                // Fail closed: nothing new is followed; the map keeps the
                // list it already holds for this hub.
                self.report.notes.push(format!("marker_invalid {why}"));
                return;
            }
        };
        let (effective, _) = effective_tier(source_tier, marker.tier);
        let follow = followable(source_tier, effective, &marker);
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
            let Ok(key) = repo_key::canonicalize(url) else {
                continue;
            };
            match repo_key::matches(listed, &key) {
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
        .filter_map(|url| repo_key::canonicalize(url).ok())
        .any(|k| match repo_key::matches(listed, &k) {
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
        if map.records.iter().any(|r| r.key == key && r.path == path) {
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
