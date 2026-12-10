//! `loam hub checkout add|remove|list`: the user's explicit binding of their
//! own working copy of a listed hub, in place.
//!
//! `add` is the only command that adopts a checkout; detection (state, sync)
//! only proposes candidates. `add` and `remove` read-modify-write the
//! registry and the hub checkout map under the sync lock (exit 6 while a
//! sync holds it); `list` reads lock-free. Nothing here runs git, or writes
//! into, moves or deletes a checkout or a managed clone; `add` asks qmd only
//! to list and show collections.
//!
//! Write order: the adopted record is the protecting fact (it keeps loam's
//! background writers out of the checkout), so it is written first and
//! removed last. `add` saves the record, then the registry entry: a crash in
//! between leaves a record whose hub's entry does not point at it, which the
//! next locked sync drops (`drop_orphans`); re-running `add` repairs it.
//! `remove` repoints the entry, then drops the record: a crash in between
//! leaves the record on an entry that no longer points at it, which the next
//! locked sync drops too, and re-running `remove` finishes the job. Every
//! refusal comes before the first write, so a refusal writes nothing.
//!
//! Exit codes: 0 ok; 1 usage, config, a refused path or an unreadable map;
//! 3 nothing to bind (`checkout_no_match`, `checkout_ambiguous`); 6 the sync
//! lock is held.
//!
//! Output never carries a clone URL, and no local path or repo name unless
//! `list --verbose`: refusals print codes, hub collections and the user's own
//! qmd collection name.
use std::io::Write;
use std::path::{Path, PathBuf};

use super::checkouts::{
    AdoptError, AdoptedBy, Checkouts, MatchKind, Record, RecordState, FILE_NAME,
};
use super::cli::Redactor;
use super::clones::{self, is_within};
use super::config::{self, normalize};
use super::engine::digest_of;
use super::index::{ProcessQmd, QmdFail, QmdRunner};
use super::links::{self, MAX_MARKER_BYTES};
use super::registry::{self, Entry, LockError, Registry, State, SyncLock};
use super::repo_key::RepoKey;
use crate::hub_check::Tier;
use crate::json::Value;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_AWAITING: i32 = 3;

const USAGE: &str =
    "Usage: loam hub checkout add <path> [--hub <collection>] | remove <path> | list [--json] [--verbose]";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Add { path: String, hub: Option<String> },
    Remove { path: String },
    List { json: bool, verbose: bool },
}

/// Parses the words after `loam hub checkout`; unknown flags, missing values
/// and extra positionals are usage errors.
pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut args = args;
    let sub = args.next().ok_or("a subcommand is required")?;
    let mut path: Option<String> = None;
    let mut hub: Option<String> = None;
    let (mut json, mut verbose) = (false, false);
    while let Some(arg) = args.next() {
        match (sub.as_str(), arg.as_str()) {
            ("add", "--hub") => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or("--hub needs a value")?;
                if hub.replace(value).is_some() {
                    return Err("--hub given twice".to_owned());
                }
            }
            ("list", "--json") => json = true,
            ("list", "--verbose") => verbose = true,
            ("add" | "remove", other) if !other.starts_with("--") && path.is_none() => {
                if other.is_empty() {
                    return Err("the path is empty".to_owned());
                }
                path = Some(other.to_owned());
            }
            (_, other) => return Err(format!("unexpected argument: {other}")),
        }
    }
    match sub.as_str() {
        "add" => Ok(Command::Add {
            path: path.ok_or("add needs a path")?,
            hub,
        }),
        "remove" => Ok(Command::Remove {
            path: path.ok_or("remove needs a path")?,
        }),
        "list" => Ok(Command::List { json, verbose }),
        other => Err(format!("unknown subcommand: {other}")),
    }
}

/// The production entry: the real qmd, run from the loam-owned hubs dir.
pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let (mut out, mut err) = (stdout.lock(), stderr.lock());
    match registry::hubs_dir() {
        Ok(hubs) => execute_with(&ProcessQmd::new(&hubs), args, &mut out, &mut err),
        Err(e) => {
            emit(&mut err, &format!("loam hub checkout: {e}\n"));
            EXIT_USAGE
        }
    }
}

thread_local! {
    static FAIL_SAVE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Test seam: makes this thread's next `add`/`remove` fail just before it
/// saves `which` (`"registry"` or `"record"`), as a crash there would.
#[doc(hidden)]
pub fn fail_before_save_for_test(which: Option<&'static str>) {
    FAIL_SAVE.with(|f| f.set(which));
}

fn injected(which: &str) -> Result<(), Refusal> {
    if FAIL_SAVE.with(|f| f.get()) == Some(which) {
        FAIL_SAVE.with(|f| f.set(None));
        return Err(refuse(
            EXIT_USAGE,
            format!("injected failure before saving the {which}"),
        ));
    }
    Ok(())
}

fn emit<W: Write>(out: &mut W, text: &str) {
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// A refusal: `loam hub checkout: <message>` on stderr and its exit code.
struct Refusal(i32, String);

fn refuse(code: i32, message: impl Into<String>) -> Refusal {
    Refusal(code, message.into())
}

/// Parses and runs one `hub checkout` command against the configured config
/// dir; `qmd` answers the `add` collection check.
pub fn execute_with<Q: QmdRunner, W: Write, E: Write>(
    qmd: &Q,
    args: impl Iterator<Item = String>,
    out: &mut W,
    err: &mut E,
) -> i32 {
    let command = match parse_args(args) {
        Ok(c) => c,
        Err(why) => {
            emit(err, &format!("loam hub checkout: {why}\n{USAGE}\n"));
            return EXIT_USAGE;
        }
    };
    let result = match command {
        Command::Add { path, hub } => add(qmd, &path, hub.as_deref()),
        Command::Remove { path } => remove(&path),
        Command::List { json, verbose } => list(json, verbose),
    };
    match result {
        Ok(text) => {
            emit(out, &text);
            EXIT_OK
        }
        Err(Refusal(code, message)) => {
            emit(err, &format!("loam hub checkout: {message}\n"));
            code
        }
    }
}

// ---------------------------------------------------------------------------
// Shared steps
// ---------------------------------------------------------------------------

/// `<configRoot>/hubs`, the registry and the checkout map paths.
fn paths() -> Result<(PathBuf, PathBuf, PathBuf), Refusal> {
    let hubs = registry::hubs_dir().map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    let reg = hubs.join("registry.json");
    let map = hubs.join(FILE_NAME);
    Ok((hubs, reg, map))
}

fn load_map(map_path: &Path) -> Result<Checkouts, Refusal> {
    Checkouts::load(map_path)
        .map_err(|e| refuse(EXIT_USAGE, format!("hub_checkouts_unreadable {}", e.code())))
}

fn load(reg_path: &Path, map_path: &Path) -> Result<(Registry, Checkouts), Refusal> {
    let registry = Registry::load(reg_path).map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    Ok((registry, load_map(map_path)?))
}

/// The resolved clone root and the user-listed synced roots.
fn placement() -> Result<(PathBuf, Vec<PathBuf>), Refusal> {
    let config = config::load().map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    let root = config::resolve_clone_root(&config, &config::CloneRootEnv::from_process())
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    Ok((root, synced_roots(&config)))
}

/// The folders the user listed in `hub.synced_roots`, as given.
pub(crate) fn synced_roots(config: &config::HubConfig) -> Vec<PathBuf> {
    config
        .synced_roots
        .iter()
        .map(|s| PathBuf::from(s.trim()))
        .collect()
}

/// Why a hub checkout at any of `paths` (the path given and its toplevel)
/// can never be bound: inside or containing the hub clone root, the loam
/// config dir or a folder listed in `hub.synced_roots`. One rule for
/// `hub checkout add`, sync's candidate pass and SessionStart's proposal, so
/// detection never proposes what `add` refuses. Compares paths only.
pub(crate) fn protected_reason(
    paths: &[&Path],
    clone_root: &Path,
    config_root: Option<&Path>,
    synced: &[PathBuf],
) -> Option<&'static str> {
    for p in paths {
        if overlaps(p, clone_root) {
            return Some("the checkout is inside or contains the hub clone root");
        }
        if config_root.is_some_and(|c| overlaps(p, c)) {
            return Some("the checkout is inside or contains the loam config dir");
        }
        if synced.iter().any(|s| overlaps(p, s)) {
            return Some(
                "the checkout is inside or contains a folder listed in `hub.synced_roots`",
            );
        }
    }
    None
}

fn lock(hubs: &Path) -> Result<SyncLock, Refusal> {
    let now = chrono::Local::now().fixed_offset();
    SyncLock::acquire(hubs, now).map_err(|e| match e {
        e @ LockError::Held { .. } => refuse(e.exit_code(), e.to_string()),
        e => refuse(EXIT_USAGE, e.to_string()),
    })
}

/// An absolute spelling of the user's path (relative to the working dir).
fn absolute(path: &str) -> Result<PathBuf, Refusal> {
    let p = Path::new(path);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    std::env::current_dir().map(|cwd| cwd.join(p)).map_err(|e| {
        refuse(
            EXIT_USAGE,
            format!("cannot read the working directory: {e}"),
        )
    })
}

/// Equal, inside or containing, compared component-wise (case-insensitive on
/// Windows and macOS), over both the given and the resolved spellings.
pub(crate) fn overlaps(a: &Path, b: &Path) -> bool {
    let (na, nb) = (normalize(a), normalize(b));
    [a, na.as_path()].iter().any(|x| {
        [b, nb.as_path()]
            .iter()
            .any(|y| is_within(x, y) || is_within(y, x))
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    let (na, nb) = (normalize(a), normalize(b));
    is_within(&na, &nb) && is_within(&nb, &na)
}

fn path_refused(why: &str) -> Refusal {
    refuse(EXIT_USAGE, format!("checkout_path_refused: {why}"))
}

const NOT_GIT: &str = "checkout_not_git: the path is not inside a git work tree";

// ---------------------------------------------------------------------------
// add
// ---------------------------------------------------------------------------

/// The listed collections the checkout's remotes match, with the match kind:
/// every exact match, or (when none is exact) every path-only match.
fn matching_hubs(map: &Checkouts, top: &Path) -> Result<Vec<(String, MatchKind)>, Refusal> {
    let remotes = clones::remotes(top).map_err(|e| {
        refuse(
            EXIT_USAGE,
            format!(
                "checkout_not_git: the work tree is unreadable ({})",
                e.code()
            ),
        )
    })?;
    let keys: Vec<RepoKey> = map.listed.values().map(|h| h.key.clone()).collect();
    let mut out: Vec<(String, MatchKind)> = Vec::new();
    for (key, kind, _) in clones::match_remotes(&remotes, &keys) {
        let kind = match kind {
            clones::MatchKind::PathOnly => MatchKind::PathOnly,
            _ => MatchKind::Exact,
        };
        for (collection, _) in map.listed.iter().filter(|(_, h)| h.key == key) {
            if !out.iter().any(|(c, _)| c == collection) {
                out.push((collection.clone(), kind));
            }
        }
    }
    Ok(out)
}

/// The tier a `.loam-hub.json` in the checkout's working tree asks for:
/// read only when it is a regular file within the size cap. An absent or
/// invalid marker narrows nothing (as sync treats an invalid marker).
fn marker_tier(top: &Path) -> Option<Tier> {
    let path = top.join(".loam-hub.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MARKER_BYTES as u64 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    links::parse_marker(&text).ok()?.tier
}

/// The collection names in `qmd collection list` output.
fn collection_names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter(|l| !l.starts_with(char::is_whitespace))
        .filter_map(|l| l.split_once(" (qmd://").map(|(name, _)| name.trim()))
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The `Path:` line of `qmd collection show`.
fn shown_path(shown: &str) -> Option<String> {
    shown
        .lines()
        .find_map(|l| l.trim().strip_prefix("Path:"))
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
}

/// Refuses when a qmd collection other than `own` covers `top` or
/// `wiki_root` (equal, ancestor or descendant). Skipped when qmd is absent.
fn check_qmd<Q: QmdRunner>(
    qmd: &Q,
    own: &str,
    top: &Path,
    wiki_root: &Path,
) -> Result<(), Refusal> {
    let failed = || {
        refuse(
            EXIT_USAGE,
            "checkout_qmd_failed: qmd could not list its collections; retry",
        )
    };
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let listing = match qmd.capture(&args(&["collection", "list"])) {
        Ok(text) => text,
        Err(QmdFail::Missing) => return Ok(()),
        Err(_) => return Err(failed()),
    };
    for name in collection_names(&listing) {
        if name == own {
            continue;
        }
        let shown = match qmd.capture(&args(&["collection", "show", &name])) {
            Ok(text) => text,
            Err(QmdFail::Missing) => return Ok(()),
            Err(_) => return Err(failed()),
        };
        let Some(stored) = shown_path(&shown) else {
            continue;
        };
        let stored = Path::new(&stored);
        if stored.is_absolute() && (overlaps(stored, top) || overlaps(stored, wiki_root)) {
            return Err(refuse(
                EXIT_USAGE,
                format!(
                    "checkout_indexed_elsewhere: qmd collection `{name}` already indexes this checkout; run `qmd collection remove {name}` and add again. The next sync indexes it under its hub collection, so searches using `-c {name}` stop finding it, and an engagement or restricted hub leaves everyday search"
                ),
            ));
        }
    }
    Ok(())
}

fn add<Q: QmdRunner>(qmd: &Q, path: &str, hub: Option<&str>) -> Result<String, Refusal> {
    let (hubs, reg_path, map_path) = paths()?;
    let (clone_root, synced) = placement()?;
    let lock = lock(&hubs)?;
    let (mut registry, mut map) = load(&reg_path, &map_path)?;
    let given = absolute(path)?;
    if !given.is_dir() {
        return Err(refuse(EXIT_USAGE, NOT_GIT));
    }
    let top = clones::toplevel(&given).ok_or_else(|| refuse(EXIT_USAGE, NOT_GIT))?;
    let config_root = crate::provisioning::configured_config_root();
    if let Some(why) = protected_reason(
        &[given.as_path(), top.as_path()],
        &clone_root,
        config_root.as_deref(),
        &synced,
    ) {
        return Err(path_refused(why));
    }

    // Which listed hub.
    let found = matching_hubs(&map, &top)?;
    let (collection, matched) = match (hub, found.as_slice()) {
        (Some(h), _) => found
            .iter()
            .find(|(c, _)| c == h)
            .cloned()
            .ok_or_else(|| {
                refuse(
                    EXIT_AWAITING,
                    "checkout_no_match: no remote of this checkout matches that listed hub",
                )
            })?,
        (None, []) => {
            return Err(refuse(
                EXIT_AWAITING,
                "checkout_no_match: no remote matches a listed hub; if the hub is new, run `loam hub sync` and add again (a --dry-run records no hubs)",
            ))
        }
        (None, [one]) => one.clone(),
        (None, many) => {
            let names: Vec<&str> = many.iter().map(|(c, _)| c.as_str()).collect();
            return Err(refuse(
                EXIT_AWAITING,
                format!(
                    "checkout_ambiguous: the remotes match {}; pick one with --hub <collection>",
                    names.join(", ")
                ),
            ));
        }
    };
    let listed = map.listed[&collection].clone();
    let canonical = clones::canonical_path(&top);

    // Binding conflicts.
    if let Some(r) = map.record_for(&top) {
        if r.state == RecordState::Adopted && r.collection != collection {
            return Err(refuse(
                EXIT_USAGE,
                format!(
                    "checkout_already_bound: this checkout is bound to {}; run `loam hub checkout remove` first",
                    r.collection
                ),
            ));
        }
    }
    if let Some(r) = map.adopted_for(&collection) {
        if !same_path(Path::new(&r.path), &top) {
            return Err(refuse(
                EXIT_USAGE,
                format!(
                    "checkout_hub_already_adopted: {collection} is adopted at another checkout; remove that one first"
                ),
            ));
        }
    }
    // Every other hub's tree; the hub's own entry only when it is not this
    // very checkout (a re-add or a repair).
    for e in &registry.entries {
        let own_here = e.collection == collection && same_path(Path::new(&e.path), &top);
        if !own_here
            && [given.as_path(), top.as_path()]
                .iter()
                .any(|p| overlaps(p, Path::new(&e.path)))
        {
            return Err(path_refused(
                "the checkout is inside or contains another hub's tree",
            ));
        }
    }

    // The registry entry, built in memory.
    // A `tier: "marker"` source caps nothing: the marker decides, and no
    // tier in it means restricted. An unreadable config is treated as
    // delegating, which only narrows.
    let delegated = super::config::load().map_or(true, |c| {
        c.sources
            .iter()
            .any(|s| s.tier_from_marker && listed.sources.contains(&s.id))
    });
    let tier = links::hub_tier(listed.tier, delegated, marker_tier(&top));
    let narrowest = |a: Tier, b: Tier| {
        if links::breadth(a) >= links::breadth(b) {
            a
        } else {
            b
        }
    };
    let wiki_refused =
        |_: registry::RegistryError| path_refused("the checkout's `wiki` is a symlink");
    let mut entry = match registry
        .entries
        .iter()
        .find(|e| e.forge_repo_id == listed.forge_repo_id)
    {
        Some(existing) => {
            if existing.pruning || existing.state == State::Revoked {
                return Err(refuse(
                    EXIT_USAGE,
                    format!(
                        "checkout_hub_revoked: {collection} is revoked here; run `loam hub sync` first"
                    ),
                ));
            }
            let mut e = existing.clone();
            e.path = canonical.clone();
            // The digest revoke compares against: the listed URL's.
            e.remote_digest = digest_of(&listed.clone_url);
            e.refresh_paths().map_err(wiki_refused)?;
            // Never widen what the registry already holds: sync decides
            // widenings (and holds them).
            e.tier = narrowest(e.tier, tier);
            e
        }
        None => {
            let source = listed.sources.first().cloned().unwrap_or_default();
            let mut e = Entry::new(
                &source,
                &listed.forge_repo_id,
                &digest_of(&listed.clone_url),
                tier,
                &top,
            )
            .map_err(wiki_refused)?;
            for s in &listed.sources {
                e.add_source(s);
            }
            e
        }
    };
    entry.state = State::Live;
    entry.progress.cloned = true;
    entry.held_oid.clear();

    let wiki_root = PathBuf::from(&entry.wiki_root);
    check_qmd(qmd, &collection, &top, &wiki_root)?;

    // The adopted record, validated before anything is written.
    let managed = clone_root.join(&collection);
    let prior = map
        .record_for(&top)
        .filter(|r| r.state == RecordState::Adopted)
        .cloned();
    let shown_before = prior.as_ref().is_some_and(|r| r.superseded_note_shown);
    let superseded = clones::is_work_tree(&managed);
    let record = Record {
        state: RecordState::Adopted,
        path: canonical,
        collection: collection.clone(),
        key: listed.key.clone(),
        matched,
        adopted_by: AdoptedBy::Add,
        adopted_at: prior
            .as_ref()
            .map(|r| r.adopted_at.clone())
            .unwrap_or_else(|| chrono::Local::now().fixed_offset().to_rfc3339()),
        superseded_note_shown: shown_before || superseded,
        clone_url: listed.clone_url.clone(),
        landed_oid: prior.map(|r| r.landed_oid).unwrap_or_default(),
    };
    map.adopt(record).map_err(|e| match e {
        AdoptError::Invalid(_) => refuse(EXIT_USAGE, e.code()),
        e => refuse(EXIT_USAGE, e.to_string()),
    })?;
    registry
        .upsert(entry)
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;

    // The record first, then the registry (see the module docs).
    map.save(&lock, &map_path)
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    injected("registry")?;
    let now = chrono::Local::now().fixed_offset();
    registry
        .save(&lock, &reg_path, now)
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;

    let mut text = format!(
        "adopted {collection} (tier={}, match={}); the next hub sync indexes it\n",
        tier_of(&registry, &collection).name(),
        matched.name()
    );
    if superseded && !shown_before {
        text.push_str(&format!(
            "note: superseded_clone: the managed clone of {collection} is no longer used and was left untouched; delete it when you no longer need it\n"
        ));
    }
    Ok(text)
}

fn tier_of(registry: &Registry, collection: &str) -> Tier {
    registry
        .entries
        .iter()
        .find(|e| e.collection == collection)
        .map_or(Tier::Restricted, |e| e.tier)
}

// ---------------------------------------------------------------------------
// remove
// ---------------------------------------------------------------------------

fn remove(path: &str) -> Result<String, Refusal> {
    let (hubs, reg_path, map_path) = paths()?;
    let (clone_root, _) = placement()?;
    let lock = lock(&hubs)?;
    let (mut registry, mut map) = load(&reg_path, &map_path)?;
    let given = absolute(path)?;
    let mut wanted = vec![given.clone()];
    // A path inside an existing checkout also names its toplevel; a path
    // that no longer exists names only itself.
    if given.exists() {
        if let Some(top) = clones::toplevel(&given) {
            wanted.push(top);
        }
    }
    let record = wanted
        .iter()
        .find_map(|p| map.record_for(p))
        .filter(|r| r.state == RecordState::Adopted)
        .cloned()
        .ok_or_else(|| {
            refuse(
                EXIT_USAGE,
                "checkout_not_adopted: no adopted hub checkout has this path",
            )
        })?;
    let collection = record.collection.clone();

    // The entry, repointed at managed placement, built before any write.
    let idx = registry
        .entries
        .iter()
        .position(|e| e.collection == collection);
    if let Some(i) = idx {
        let e = &mut registry.entries[i];
        e.path = clones::canonical_path(&clone_root.join(&collection));
        e.refresh_paths().map_err(|_| {
            refuse(
                EXIT_USAGE,
                "checkout_path_refused: the managed clone's `wiki` is a symlink",
            )
        })?;
        e.progress.cloned = false;
        // A revoked hub stays revoked: releasing must not re-grant it.
        if e.state != State::Revoked {
            e.state = State::Pending;
        }
        e.held_oid.clear();
    }

    // The registry first, then the record (see the module docs).
    if idx.is_some() {
        registry
            .save(&lock, &reg_path, chrono::Local::now().fixed_offset())
            .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    }
    injected("record")?;
    map.remove(Path::new(&record.path));
    map.save(&lock, &map_path)
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    Ok(format!(
        "released {collection}; the checkout is untouched and the next hub sync restores the managed clone\n"
    ))
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

fn list(json: bool, verbose: bool) -> Result<String, Refusal> {
    let (_, reg_path, map_path) = paths()?;
    let map = load_map(&map_path)?;
    // The registry only supplies tiers; an unreadable one is not fatal here.
    let registry = Registry::load(&reg_path).unwrap_or_default();
    let mut red = Redactor::new(verbose);
    let mut records = map.records.clone();
    let rank = |s: RecordState| match s {
        RecordState::Adopted => 0,
        RecordState::Candidate => 1,
    };
    records.sort_by(|a, b| {
        (rank(a.state), &a.collection, &a.path).cmp(&(rank(b.state), &b.collection, &b.path))
    });
    let tier = |r: &Record| -> &'static str {
        registry
            .entries
            .iter()
            .find(|e| e.collection == r.collection && r.state == RecordState::Adopted)
            .map(|e| e.tier)
            .or_else(|| map.listed.get(&r.collection).map(|h| h.tier))
            .map_or("", Tier::name)
    };
    let rows: Vec<(String, String, &Record)> = records
        .iter()
        .map(|r| {
            // The repo is named by its canonical key, never the clone URL.
            let repo = format!("https://{}/{}", r.key.host, r.key.path);
            let repo = red.hide(&format!("repo:{repo}"), &repo);
            let path = red.hide(&format!("path:{}", r.path), &r.path);
            (repo, path, r)
        })
        .collect();
    if json {
        let s = |v: &str| Value::String(v.to_owned());
        let items = rows
            .iter()
            .map(|(repo, path, r)| {
                Value::Object(vec![
                    ("state".to_owned(), s(r.state.name())),
                    ("collection".to_owned(), s(&r.collection)),
                    ("tier".to_owned(), s(tier(r))),
                    ("repo".to_owned(), s(repo)),
                    ("path".to_owned(), s(path)),
                    ("match".to_owned(), s(r.matched.name())),
                    ("adopted_at".to_owned(), s(&r.adopted_at)),
                    (
                        "exists".to_owned(),
                        Value::Bool(clones::is_work_tree(Path::new(&r.path))),
                    ),
                ])
            })
            .collect();
        let doc = Value::Object(vec![("records".to_owned(), Value::Array(items))]);
        return Ok(doc.to_json() + "\n");
    }
    let mut text = String::new();
    if rows.is_empty() {
        text.push_str("no hub checkouts\n");
    }
    for (repo, path, r) in &rows {
        let missing = if clones::is_work_tree(Path::new(&r.path)) {
            ""
        } else {
            " (missing)"
        };
        text.push_str(&format!(
            "{} {}: {repo} at {path}{missing} (tier={}, match={})\n",
            r.state.name(),
            r.collection,
            tier(r),
            r.matched.name()
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Result<Command, String> {
        parse_args(words.iter().map(|w| (*w).to_owned()))
    }

    #[test]
    fn parses_each_verb_and_rejects_strays() {
        assert_eq!(
            parse(&["add", "p", "--hub", "hub-0123abcd"]),
            Ok(Command::Add {
                path: "p".to_owned(),
                hub: Some("hub-0123abcd".to_owned())
            })
        );
        assert_eq!(
            parse(&["list", "--verbose", "--json"]),
            Ok(Command::List {
                json: true,
                verbose: true
            })
        );
        for bad in [
            &["add", "p", "--hub", "a", "--hub", "b"][..],
            &["remove", "p", "--hub", "x"],
            &["list", "p"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn reads_qmd_collection_names_and_paths() {
        let listing = "Collections (2):\n\nmy-wiki (qmd://my-wiki/)\n  Pattern:  **/*.md\n\nhub-0123abcd (qmd://hub-0123abcd/)\n  Files: 1\n";
        assert_eq!(collection_names(listing), vec!["my-wiki", "hub-0123abcd"]);
        assert_eq!(
            shown_path("Collection: x\n  Path:     /a/b c\n"),
            Some("/a/b c".to_owned())
        );
        assert_eq!(shown_path("Collection: x\n"), None);
    }
}
