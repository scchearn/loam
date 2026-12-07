//! `loam hub code add|remove|list`: the user's explicit binding of their own
//! clone of an engagement repo to the hub that lists it.
//!
//! `add` is the only command that creates a binding; detection (state, sync)
//! only proposes candidates. `add` and `remove` read-modify-write the clone
//! map under the sync lock (exit 6 while a sync holds it); `list` reads it
//! lock-free. Nothing here runs git, or writes into, moves or deletes a clone.
//!
//! Exit codes: 0 ok; 1 usage, config, a refused path or an unreadable map;
//! 3 nothing to bind (`code_clone_no_match`, `code_clone_ambiguous`) or a
//! pending 1.3.x migration; 6 the sync lock is held.
//!
//! Output never carries a client link or a local path unless `list
//! --verbose`: refusals print codes and hub collections only.
use std::io::Write;
use std::path::{Path, PathBuf};

use super::cli::Redactor;
use super::clones::{self, BoundBy, CloneMap, MatchKind, Record, RecordState};
use super::engagement;
use super::links;
use super::registry::{self, LockError, Registry, SyncLock};
use super::repo_key::{self, RepoKey};
use crate::json::Value;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_AWAITING: i32 = 3;

const USAGE: &str = "Usage: loam hub code add <path> [--link <url>] [--hub <collection>] | remove <path> | list [--json] [--verbose]";
const MIGRATION_PENDING: &str = "migration_pending: run hub sync";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Add {
        path: String,
        link: Option<String>,
        hub: Option<String>,
    },
    Remove {
        path: String,
    },
    List {
        json: bool,
        verbose: bool,
    },
}

/// Parses the words after `loam hub code`; unknown flags, missing values and
/// extra positionals are usage errors.
pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut args = args;
    let sub = args.next().ok_or("a subcommand is required")?;
    let mut path: Option<String> = None;
    let (mut link, mut hub) = (None, None);
    let (mut json, mut verbose) = (false, false);
    while let Some(arg) = args.next() {
        match (sub.as_str(), arg.as_str()) {
            ("add", "--link" | "--hub") => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{arg} needs a value"))?;
                let slot = if arg == "--link" { &mut link } else { &mut hub };
                if slot.replace(value).is_some() {
                    return Err(format!("{arg} given twice"));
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
            link,
            hub,
        }),
        "remove" => Ok(Command::Remove {
            path: path.ok_or("remove needs a path")?,
        }),
        "list" => Ok(Command::List { json, verbose }),
        other => Err(format!("unknown subcommand: {other}")),
    }
}

/// The production entry.
pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    execute(args, &mut stdout.lock(), &mut stderr.lock())
}

fn emit<W: Write>(out: &mut W, text: &str) {
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// A refusal: `loam hub code: <message>` on stderr and its exit code.
struct Refusal(i32, String);

fn refuse(code: i32, message: impl Into<String>) -> Refusal {
    Refusal(code, message.into())
}

/// Parses and runs one `hub code` command against the configured config dir.
pub fn execute<W: Write, E: Write>(
    args: impl Iterator<Item = String>,
    out: &mut W,
    err: &mut E,
) -> i32 {
    let command = match parse_args(args) {
        Ok(c) => c,
        Err(why) => {
            emit(err, &format!("loam hub code: {why}\n{USAGE}\n"));
            return EXIT_USAGE;
        }
    };
    let result = match command {
        Command::Add { path, link, hub } => add(&path, link.as_deref(), hub.as_deref()),
        Command::Remove { path } => remove(&path),
        Command::List { json, verbose } => list(json, verbose),
    };
    match result {
        Ok(text) => {
            emit(out, &text);
            EXIT_OK
        }
        Err(Refusal(code, message)) => {
            emit(err, &format!("loam hub code: {message}\n"));
            code
        }
    }
}

/// `<configRoot>/hubs`, the registry and the clone map paths.
fn paths() -> Result<(PathBuf, PathBuf, PathBuf), Refusal> {
    let hubs = registry::hubs_dir().map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    let reg = hubs.join("registry.json");
    let map = hubs.join(clones::FILE_NAME);
    Ok((hubs, reg, map))
}

fn load(reg_path: &Path, map_path: &Path) -> Result<(Registry, CloneMap), Refusal> {
    let registry = Registry::load(reg_path).map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    let map = CloneMap::load(map_path)
        .map_err(|e| refuse(EXIT_USAGE, format!("code_clones_unreadable {}", e.code())))?;
    Ok((registry, map))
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

fn path_refused(r: clones::PathRefusal) -> Refusal {
    refuse(EXIT_USAGE, format!("{}: {}", r.code(), r.reason()))
}

/// Collections of live engagement hubs whose committed list carries `key`.
fn listing_hubs(registry: &Registry, map: &CloneMap, key: &RepoKey) -> Vec<String> {
    registry
        .entries
        .iter()
        .filter(|e| engagement::live_engagement(e))
        .filter(|e| {
            map.hubs
                .get(&e.collection)
                .is_some_and(|h| h.listed.iter().any(|l| &l.key == key))
        })
        .map(|e| e.collection.clone())
        .collect()
}

/// Every repo key the live engagement hubs list.
fn listed_keys(registry: &Registry, map: &CloneMap) -> Vec<RepoKey> {
    let mut keys: Vec<RepoKey> = Vec::new();
    for entry in registry
        .entries
        .iter()
        .filter(|e| engagement::live_engagement(e))
    {
        for l in map
            .hubs
            .get(&entry.collection)
            .map(|h| h.listed.as_slice())
            .unwrap_or_default()
        {
            if !keys.contains(&l.key) {
                keys.push(l.key.clone());
            }
        }
    }
    keys
}

/// The listed keys the clone's remotes match: every exact match, or (when
/// none is exact) every path-only match, with the first remote naming each.
fn remote_matches(
    toplevel: &Path,
    listed: &[RepoKey],
) -> Result<Vec<(RepoKey, MatchKind, String)>, Refusal> {
    let remotes = clones::remotes(toplevel).map_err(|e| refuse(EXIT_USAGE, e.code()))?;
    let (mut exact, mut path_only): (Vec<(RepoKey, MatchKind, String)>, Vec<_>) =
        (Vec::new(), Vec::new());
    for remote in &remotes {
        for url in &remote.urls {
            let Ok(key) = repo_key::canonicalize(url) else {
                continue;
            };
            let (slot, i, kind) = match repo_key::matches(listed, &key) {
                repo_key::Match::Exact(i) => (&mut exact, i, MatchKind::Exact),
                repo_key::Match::PathOnly(i) => (&mut path_only, i, MatchKind::PathOnly),
                repo_key::Match::None => continue,
            };
            if !slot.iter().any(|(k, _, _)| k == &listed[i]) {
                slot.push((listed[i].clone(), kind, remote.name.clone()));
            }
        }
    }
    Ok(if exact.is_empty() { path_only } else { exact })
}

fn add(path: &str, link: Option<&str>, hub: Option<&str>) -> Result<String, Refusal> {
    let (hubs, reg_path, map_path) = paths()?;
    let lock = lock(&hubs)?;
    let (registry, mut map) = load(&reg_path, &map_path)?;
    if engagement::migration_pending(&registry, &map) {
        return Err(refuse(EXIT_AWAITING, MIGRATION_PENDING));
    }
    let given = absolute(path)?;
    clones::path_allowed(&given, &registry).map_err(path_refused)?;
    let top = clones::toplevel(&given)
        .ok_or_else(|| refuse(EXIT_USAGE, clones::GitError::NotGit.code()))?;
    clones::path_allowed(&top, &registry).map_err(path_refused)?;
    if crate::state::resolve_wiki_root(&given).is_some()
        || crate::state::resolve_wiki_root(&top).is_some()
    {
        return Err(refuse(
            EXIT_USAGE,
            "code_clone_is_loam: a loam workspace keeps its own memory",
        ));
    }
    let listed = listed_keys(&registry, &map);
    let (key, matched, remote_name) = match link {
        Some(url) => {
            let link =
                links::validate_marker_link(url).map_err(|e| refuse(EXIT_USAGE, e.code()))?;
            // The clone must still be a readable work tree.
            clones::remotes(&top).map_err(|e| refuse(EXIT_USAGE, e.code()))?;
            (link.key, MatchKind::Link, String::new())
        }
        None => {
            let found = remote_matches(&top, &listed)?;
            match found.as_slice() {
                [] => {
                    return Err(refuse(
                        EXIT_AWAITING,
                        "code_clone_no_match: no remote matches a repo an engagement hub lists; name it with --link <url>",
                    ))
                }
                [one] => one.clone(),
                _ => {
                    return Err(refuse(
                        EXIT_AWAITING,
                        format!(
                            "code_clone_ambiguous: the remotes match {} listed repos; name one with --link <url>",
                            found.len()
                        ),
                    ))
                }
            }
        }
    };
    let listing = listing_hubs(&registry, &map, &key);
    let collection = match (hub, listing.as_slice()) {
        (Some(h), _) if listing.iter().any(|c| c == h) => h.to_owned(),
        (Some(_), _) | (None, []) => {
            return Err(refuse(
                EXIT_AWAITING,
                "code_clone_no_match: no live engagement hub lists this repo",
            ))
        }
        (None, [one]) => one.clone(),
        (None, many) => {
            return Err(refuse(
                EXIT_AWAITING,
                format!(
                    "code_clone_ambiguous: listed by {}; pick one with --hub <collection>",
                    many.join(", ")
                ),
            ))
        }
    };
    let canonical = clones::canonical_path(&top);
    let now = chrono::Local::now().fixed_offset();
    // One clone, one memory target: the binding replaces every record on the
    // same path (a candidate or binding for another hub, an earlier
    // `--link`), so `add --hub <other>` re-pins instead of adding a second
    // binding that would leave the clone ambiguous.
    let before = map.records.len();
    map.records
        .retain(|r| !same_path(Path::new(&r.path), Path::new(&canonical)));
    let replaced = before - map.records.len();
    map.records.push(Record {
        state: RecordState::Bound,
        key,
        path: canonical,
        collection: collection.clone(),
        remote_name,
        matched,
        bound_by: BoundBy::Add,
        bound_at: now.to_rfc3339(),
        released_note_shown: false,
    });
    map.save(&lock, &map_path, now)
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    let note = match replaced {
        0 => String::new(),
        n => format!("; replaced {n} earlier record(s) for this clone"),
    };
    Ok(format!(
        "bound to {collection} (match={}){note}\n",
        matched.name()
    ))
}

/// Same path, compared component-wise (case-insensitive on Windows and macOS).
fn same_path(a: &Path, b: &Path) -> bool {
    clones::is_within(a, b) && clones::is_within(b, a)
}

fn remove(path: &str) -> Result<String, Refusal> {
    let (hubs, reg_path, map_path) = paths()?;
    let lock = lock(&hubs)?;
    let (registry, mut map) = load(&reg_path, &map_path)?;
    if engagement::migration_pending(&registry, &map) {
        return Err(refuse(EXIT_AWAITING, MIGRATION_PENDING));
    }
    let given = absolute(path)?;
    let mut wanted = vec![PathBuf::from(clones::canonical_path(&given))];
    // A path inside an existing clone also names its toplevel. A path that
    // no longer exists names only itself: walking up from a deleted clone
    // would reach an enclosing repo and drop that repo's record too.
    if given.exists() {
        if let Some(top) = clones::toplevel(&given) {
            wanted.push(PathBuf::from(clones::canonical_path(&top)));
        }
    }
    let before = map.records.len();
    map.records
        .retain(|r| !wanted.iter().any(|w| same_path(Path::new(&r.path), w)));
    let removed = before - map.records.len();
    if removed == 0 {
        return Err(refuse(
            EXIT_USAGE,
            "code_clone_not_recorded: no record has this path",
        ));
    }
    map.save(&lock, &map_path, chrono::Local::now().fixed_offset())
        .map_err(|e| refuse(EXIT_USAGE, e.to_string()))?;
    Ok(format!(
        "removed {removed} record(s); the clone is untouched\n"
    ))
}

/// The display link for a record: its hub's listed URL, else built from the
/// key (a released record whose hub is gone).
fn link_of(map: &CloneMap, r: &Record) -> String {
    map.hubs
        .get(&r.collection)
        .and_then(|h| h.listed.iter().find(|l| l.key == r.key))
        .map(|l| l.url.clone())
        .unwrap_or_else(|| format!("https://{}/{}", r.key.host, r.key.path))
}

fn list(json: bool, verbose: bool) -> Result<String, Refusal> {
    let (_, reg_path, map_path) = paths()?;
    let (registry, map) = load(&reg_path, &map_path)?;
    let pending = engagement::migration_pending(&registry, &map);
    let mut red = Redactor::new(verbose);
    let mut records = map.records.clone();
    let rank = |s: RecordState| match s {
        RecordState::Bound => 0,
        RecordState::Candidate => 1,
        RecordState::Released => 2,
    };
    records.sort_by(|a, b| {
        (rank(a.state), &a.collection, &a.key, &a.path).cmp(&(
            rank(b.state),
            &b.collection,
            &b.key,
            &b.path,
        ))
    });
    let rows: Vec<(String, String, &Record)> = records
        .iter()
        .map(|r| {
            let link = link_of(&map, r);
            let link = red.hide(&format!("link:{link}"), &link);
            let path = red.hide(&format!("path:{}", r.path), &r.path);
            (link, path, r)
        })
        .collect();
    if json {
        let s = |v: &str| Value::String(v.to_owned());
        let items = rows
            .iter()
            .map(|(link, path, r)| {
                Value::Object(vec![
                    ("state".to_owned(), s(r.state.name())),
                    ("collection".to_owned(), s(&r.collection)),
                    ("link".to_owned(), s(link)),
                    ("path".to_owned(), s(path)),
                    ("match".to_owned(), s(r.matched.name())),
                    ("bound_by".to_owned(), s(r.bound_by.name())),
                    ("bound_at".to_owned(), s(&r.bound_at)),
                    (
                        "exists".to_owned(),
                        Value::Bool(clones::is_work_tree(Path::new(&r.path))),
                    ),
                ])
            })
            .collect();
        let doc = Value::Object(vec![
            ("migration_pending".to_owned(), Value::Bool(pending)),
            ("records".to_owned(), Value::Array(items)),
        ]);
        return Ok(doc.to_json() + "\n");
    }
    let mut text = String::new();
    if pending {
        text.push_str(MIGRATION_PENDING);
        text.push('\n');
    }
    if rows.is_empty() {
        text.push_str("no code repo records\n");
    }
    for (link, path, r) in &rows {
        let missing = if clones::is_work_tree(Path::new(&r.path)) {
            ""
        } else {
            " (missing)"
        };
        text.push_str(&format!(
            "{} {}: {link} at {path}{missing} (match={})\n",
            r.state.name(),
            r.collection,
            r.matched.name()
        ));
    }
    Ok(text)
}
