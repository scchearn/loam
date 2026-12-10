//! `loam hub sync`: argument parsing, the run order under the sync lock and
//! the redacted report.
//!
//! Hub checkouts: after listing, a real run rewrites `hub-checkouts.json`'s
//! `listed` hubs (only when every listing succeeded) and records hook-ledger
//! workspaces (loam workspaces included) whose remotes match exactly one
//! listed hub as candidates, before the engine runs; a hub with a waiting
//! candidate and no entry is not cloned (`candidate`). A dry run computes
//! the same in memory and writes nothing.
//!
//! Run order, all under one [`SyncLock`]: the 1.3.x migration
//! (`engagement::migrate`, when the clone map is readable), list every
//! source, engine sync,
//! engagement code repo lists, revocation (and `--prune`), the clone map
//! refresh, then qmd indexing; the clone map and then the registry are saved
//! under the lock. A `--dry-run` takes no lock, writes nothing (no clone map,
//! no registry, no last-run summary), clones and fetches nothing, and never
//! calls qmd; it only reads the forges' listings, the hubs' committed
//! markers, the clone map, the hook ledger and code clones' git config files.
//!
//! Client code repos are reported per listed repo (`code_repos`), never
//! cloned, fetched or written; their status never changes the exit code.
//!
//! Exit codes. When several reasons apply the exit is the first of 2, 5, 3, 4
//! (unavailable, then cap tripped, then awaiting the user, then index
//! partial); `--json` `exit_reasons` lists every reason that applied:
//!
//! | code | meaning                                                       |
//! | ---- | ------------------------------------------------------------- |
//! | 0    | ok (a missing qmd degrades the run but still exits 0)         |
//! | 1    | usage (incl. a bare `--accept`), config or registry error     |
//! | 2    | a source or a hub was unreachable (listing, clone or fetch)   |
//! | 3    | held, pending or diverged hub, or a hub waiting on a candidate |
//! |      | checkout (`candidate`): awaiting the user                     |
//! | 4    | index partial: a qmd step failed (qmd present)                |
//! | 5    | revocation cap tripped: `--accept-revocations <source>` needed |
//! | 6    | another sync holds the lock                                   |
//!
//! Redaction: hubs that are not org-tier, client links, local code clone
//! paths, client repo names in kept-clone paths, restricted source ids, and
//! every account and host print as `<restricted:N>` unless `--verbose`. Tokens never appear. The
//! `--json` form carries the same redaction, and so does `last-run.json`
//! (always the non-verbose form).
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use super::checkouts::{self, Checkouts};
use super::clones::{self, CloneMap};
use super::config::{self, Role, Source};
use super::engagement::{self, CodeReport};
use super::engine::{self, EngineError, Env, GitPolicy, Options, Report, SourceListing};
use super::forge::{ForgeRunner, MarkerCache, ProcessRunner};
use super::index::{self, IndexReport, ProcessQmd, QmdRunner};
use super::links::breadth;
use super::registry::{self, LockError, Registry, State, SyncLock, EXIT_LOCK_BUSY};
use super::revoke::{self, RevokeReport};
use crate::hub_check::Tier;
use crate::json::Value;

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_UNAVAILABLE: i32 = 2;
pub const EXIT_AWAITING: i32 = 3;
pub const EXIT_INDEX_PARTIAL: i32 = 4;
pub const EXIT_REVOKE_CAPPED: i32 = 5;

const USAGE: &str = "Usage: loam hub sync [--dry-run] [--accept <collection-or-repo-id>@<full-oid>]... [--accept-revocations <source>]... [--prune] [--verbose] [--json]";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub dry_run: bool,
    pub accept: Vec<String>,
    pub accept_revocations: Vec<String>,
    pub prune: bool,
    pub verbose: bool,
    pub json: bool,
}

/// Parses the flags after `loam hub sync`, in the style of `workspaces::run`
/// and `hub check`: unknown flags and missing values are usage errors.
pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => out.dry_run = true,
            "--prune" => out.prune = true,
            "--verbose" => out.verbose = true,
            "--json" => out.json = true,
            "--accept" | "--accept-revocations" => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("{arg} needs a value"))?;
                if arg == "--accept" {
                    out.accept.push(value);
                } else {
                    out.accept_revocations.push(value);
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(out)
}

/// The production entry: real `gh`/`az`/`qmd`, the production git policy.
pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let args = match parse_args(args) {
        Ok(a) => a,
        Err(why) => {
            eprintln!("loam hub sync: {why}");
            eprintln!("{USAGE}");
            return EXIT_USAGE;
        }
    };
    let cwd = match registry::hubs_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("loam hub sync: {e}");
            return EXIT_USAGE;
        }
    };
    // qmd runs from the loam-owned hubs directory (see `ProcessQmd::new`);
    // the lock creates it before any qmd call, and a dry run makes none.
    let deps = Deps {
        forge: &ProcessRunner,
        qmd: &ProcessQmd::new(&cwd),
        git: GitPolicy::production(),
    };
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    execute(&deps, &args, &mut stdout.lock(), &mut stderr.lock())
}

/// What a run talks to. Production is built only by [`run`]; the library
/// entry [`execute`] exists so tests can substitute fakes.
pub struct Deps<'a, R: ForgeRunner, Q: QmdRunner> {
    pub forge: &'a R,
    pub qmd: &'a Q,
    pub git: GitPolicy,
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

/// Hands out `<restricted:N>` tags, one stable number per distinct value.
pub(super) struct Redactor {
    verbose: bool,
    seen: BTreeMap<String, usize>,
}

impl Redactor {
    pub(super) fn new(verbose: bool) -> Self {
        Self {
            verbose,
            seen: BTreeMap::new(),
        }
    }

    /// `value` under `--verbose`, else a stable tag for `key`.
    pub(super) fn hide(&mut self, key: &str, value: &str) -> String {
        if self.verbose {
            return value.to_owned();
        }
        let next = self.seen.len() + 1;
        let n = *self.seen.entry(key.to_owned()).or_insert(next);
        format!("<restricted:{n}>")
    }
}

/// Reasons that are plain codes print as they are: comma-separated
/// `[a-z0-9_]+`, an `n/m` counter, or a leading code followed by `k=v` pairs
/// (`refused 1/2`, `clone_missing unindex=done cleanup=done`). Anything else
/// (a git message can carry a URL, host or repo name) is hidden.
fn is_code(text: &str) -> bool {
    let word = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let codes = |t: &str| !t.is_empty() && t.split(',').all(word);
    let counter = |t: &str| {
        t.split_once('/').is_some_and(|(n, m)| {
            !n.is_empty() && !m.is_empty() && n.chars().chain(m.chars()).all(|c| c.is_ascii_digit())
        })
    };
    let pair = |t: &str| t.split_once('=').is_some_and(|(k, v)| word(k) && word(v));
    if text.len() > 80 || text.is_empty() {
        return false;
    }
    let mut parts = text.split(' ');
    let first = parts.next().unwrap_or("");
    if !(codes(first) || counter(first) || pair(first)) {
        return false;
    }
    parts.all(|p| pair(p) || counter(p))
}

/// A revocation segment of a fixed shape: `<label>: <codes>` (a label of
/// lowercase words) or any plain code (see [`is_code`]).
fn is_known_segment(part: &str) -> bool {
    if is_code(part) {
        return true;
    }
    part.split_once(": ").is_some_and(|(label, rest)| {
        label
            .split(' ')
            .all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            && is_code(rest)
    })
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

#[derive(Default)]
struct View {
    dry_run: bool,
    sources: Vec<SourceRow>,
    hubs: Vec<HubRow>,
    unchanged: usize,
    accepting: Vec<AcceptRow>,
    code: Vec<LinkRow>,
    revocation: Vec<LinkRow>,
    index: Vec<IndexRow>,
    qmd_available: bool,
    index_ran: bool,
    notes: Vec<String>,
    notices: Vec<String>,
    reasons: Vec<&'static str>,
    exit: i32,
}

struct SourceRow {
    id: String,
    forge: String,
    role: &'static str,
    account: String,
    host: String,
    /// `None` when the listing succeeded.
    unavailable: Option<String>,
    repos: usize,
}

struct HubRow {
    hub: String,
    collection: String,
    tier: &'static str,
    status: String,
    detail: String,
    held_oid: String,
    paths: Vec<String>,
    /// Paths withheld (a non-org hub, no `--verbose`).
    paths_hidden: usize,
    paths_partial: bool,
    commits: Vec<String>,
    hint: String,
    /// Marker links a held commit adds / removes (redacted).
    links_added: Vec<String>,
    links_removed: Vec<String>,
}

struct AcceptRow {
    hub: String,
    collection: String,
    what: String,
}

struct LinkRow {
    hub: String,
    collection: String,
    link: String,
    status: String,
    detail: String,
    /// Local clone paths (code rows only; redacted unless `--verbose`).
    paths: Vec<String>,
}

struct IndexRow {
    hub: String,
    collection: String,
    steps: Vec<(&'static str, &'static str)>,
}

/// Everything a run produced.
struct Outputs<'a> {
    listings: &'a [SourceListing],
    registry: &'a Registry,
    report: &'a Report,
    code: &'a CodeReport,
    revoke: &'a RevokeReport,
    index: Option<&'a IndexReport>,
    pre_notes: &'a [String],
    /// The 1.3.x migration's one-time notes.
    migration: &'a engagement::Migration,
    /// Configured `role: client-code` source ids (inert; one note each).
    inert_sources: &'a [String],
    /// `(collection, oid)` of the holds `--accept` is taking.
    taking: &'a [(String, String)],
    /// Candidate checkout paths by collection (hint lines; redacted).
    candidates: &'a BTreeMap<String, Vec<String>>,
    /// Ledger checkouts matching more than one listed hub (redacted notes).
    ambiguous: &'a [String],
    dry_run: bool,
}

fn narrowest_listed_tier(listings: &[SourceListing]) -> BTreeMap<String, Tier> {
    let mut out: BTreeMap<String, Tier> = BTreeMap::new();
    for l in listings {
        if l.source.role != Role::Ours {
            continue;
        }
        // A `tier: "marker"` hub is restricted until its marker is read.
        let tier = if l.source.tier_from_marker {
            Tier::Restricted
        } else {
            l.source.tier
        };
        if let Ok(listing) = &l.listing {
            for repo in &listing.repos {
                let slot = out
                    .entry(registry::normalize_repo_id(&repo.forge_repo_id))
                    .or_insert(tier);
                if breadth(tier) < breadth(*slot) {
                    *slot = tier;
                }
            }
        }
    }
    out
}

/// Replaces every whitespace/comma separated word that is a configured
/// source id with that source's label.
fn relabel(text: &str, sources: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        match sources.get(word.as_str()) {
            Some(label) => out.push_str(label),
            None => out.push_str(word),
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_whitespace() || c == ',' {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// A revocation detail can name a client clone three ways: `<reasons> at
/// <path>`, `code/<name>: <reasons>` (one per `; `-separated blocker) and a
/// free-form partial-delete message. The client repo's directory name is
/// hidden in each; anything else that is not a plain code is hidden whole.
fn redact_revoke_detail(red: &mut Redactor, repo: &str, detail: &str) -> String {
    if red.verbose {
        return detail.to_owned();
    }
    let parts: Vec<String> = detail
        .split("; ")
        .map(|part| {
            if let Some(rel) = part
                .strip_prefix(revoke::NESTED_CLONE)
                .and_then(|r| r.strip_prefix(": "))
            {
                let tag = red.hide(&format!("path:{rel}"), rel);
                return format!("{}: {tag}", revoke::NESTED_CLONE);
            }
            if let Some(rest) = part.strip_prefix("code/") {
                let (name, why) = rest.split_once(": ").unwrap_or((rest, ""));
                let tag = red.hide(&format!("key:{name}"), name);
                return if why.is_empty() {
                    format!("code/{tag}")
                } else {
                    format!("code/{tag}: {why}")
                };
            }
            if let Some(at) = part.rfind(" at ") {
                // Split on the last separator of either kind and keep the
                // text as written, so the output does not depend on the
                // platform's separator.
                let path = &part[at + 4..];
                if let Some(cut) = path.rfind(['/', '\\']) {
                    let (dir, leaf) = (&path[..=cut], &path[cut + 1..]);
                    let tag = red.hide(&format!("key:{leaf}"), leaf);
                    return format!("{} at {dir}{tag}", &part[..at]);
                }
            }
            if is_known_segment(part) {
                part.to_owned()
            } else {
                red.hide(&format!("detail:{repo}:{part}"), part)
            }
        })
        .collect();
    parts.join("; ")
}

fn build(o: &Outputs<'_>, verbose: bool) -> View {
    let mut red = Redactor::new(verbose);
    let mut view = View {
        dry_run: o.dry_run,
        ..View::default()
    };
    let listed_tier = narrowest_listed_tier(o.listings);
    let by_id: BTreeMap<&str, &registry::Entry> = o
        .registry
        .entries
        .iter()
        .map(|e| (e.forge_repo_id.as_str(), e))
        .collect();
    let names: BTreeMap<String, String> = o
        .report
        .outcomes
        .iter()
        .map(|x| (x.repo.clone(), x.name.clone()))
        .chain(o.listings.iter().flat_map(|l| {
            l.listing.iter().flat_map(|x| x.repos.iter()).map(|r| {
                (
                    registry::normalize_repo_id(&r.forge_repo_id),
                    r.name.clone(),
                )
            })
        }))
        .collect();

    // Sources.
    let mut source_labels: BTreeMap<String, String> = BTreeMap::new();
    for l in o.listings {
        let s: &Source = &l.source;
        let public = s.tier == Tier::Org && !s.tier_from_marker && s.role == Role::Ours;
        let label = if public || verbose {
            s.id.clone()
        } else {
            red.hide(&format!("source:{}", s.id), &s.id)
        };
        source_labels.insert(s.id.clone(), label.clone());
        view.sources.push(SourceRow {
            id: label,
            forge: s.forge.kind.name().to_owned(),
            role: s.role.name(),
            account: red.hide(&format!("account:{}", s.account), &s.account),
            host: red.hide(&format!("host:{}", s.forge.host), &s.forge.host),
            unavailable: l.listing.as_ref().err().map(|u| u.reason().to_owned()),
            repos: l.listing.as_ref().map_or(0, |x| x.repos.len()),
        });
    }

    let hub_label = |red: &mut Redactor, id: &str| -> (String, String, Tier) {
        let id = registry::normalize_repo_id(id);
        let entry = by_id.get(id.as_str());
        let tier = entry
            .map(|e| e.tier)
            .or_else(|| listed_tier.get(&id).copied())
            .unwrap_or(Tier::Restricted);
        let collection = entry
            .map(|e| e.collection.clone())
            .unwrap_or_else(|| registry::collection_name(&id));
        let name = names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| collection.clone());
        let label = if tier == Tier::Org || verbose {
            name
        } else {
            red.hide(&format!("hub:{id}"), &name)
        };
        (label, collection, tier)
    };

    // Hub outcomes.
    let mut covered_holds: BTreeSet<String> = BTreeSet::new();
    for x in &o.report.outcomes {
        if x.status == "unchanged" {
            view.unchanged += 1;
            continue;
        }
        let (hub, collection, tier) = hub_label(&mut red, &x.repo);
        let mut row = HubRow {
            hub,
            collection: collection.clone(),
            tier: tier.name(),
            status: x.status.to_owned(),
            detail: x.detail.clone(),
            held_oid: String::new(),
            paths: if tier == Tier::Org || verbose {
                x.paths.clone()
            } else {
                Vec::new()
            },
            paths_hidden: if tier == Tier::Org || verbose {
                0
            } else {
                x.paths.len()
            },
            paths_partial: false,
            commits: x.commits.clone(),
            hint: String::new(),
            links_added: Vec::new(),
            links_removed: Vec::new(),
        };
        let mut shown = |links: &[String]| -> Vec<String> {
            links
                .iter()
                .map(|l| match l.strip_prefix("refused:") {
                    Some(code) => format!("refused {code}"),
                    None => red.hide(&format!("link:{l}"), l),
                })
                .collect()
        };
        row.links_added = shown(&x.links_added);
        row.links_removed = shown(&x.links_removed);
        if !is_code(&row.detail) {
            row.detail = red.hide(&format!("detail:{}:{}", x.repo, x.detail), &x.detail);
        }
        match x.status {
            "held" => {
                row.held_oid = x.held_oid.clone();
                row.paths_partial = x.detail.split(',').any(|r| r == "diff_too_large");
                let not_acceptable = x.detail.split(',').any(|r| r == "code_dir_change");
                row.hint = if not_acceptable {
                    "not acceptable: code_dir_change (a hub update must not touch code/; fix it upstream, the hold stays)".to_owned()
                } else {
                    format!("accept with: --accept {collection}@{}", x.held_oid)
                };
                covered_holds.insert(x.repo.clone());
            }
            "candidate" => {
                let paths: Vec<String> = o
                    .candidates
                    .get(&collection)
                    .into_iter()
                    .flatten()
                    .map(|p| red.hide(&format!("path:{p}"), p))
                    .collect();
                if !paths.is_empty() {
                    row.hint = format!(
                        "not cloned: confirm your checkout with loam hub checkout add {}",
                        paths.join(" | ")
                    );
                }
            }
            "accept_refused" => {
                if let Some(e) = by_id.get(x.repo.as_str()) {
                    row.held_oid = e.held_oid.clone();
                }
                if x.detail == "code_dir_change" {
                    row.hint = "not acceptable: code_dir_change (a hub update must not touch code/; fix it upstream, the hold stays)".to_owned();
                }
                covered_holds.insert(x.repo.clone());
            }
            _ => {}
        }
        view.hubs.push(row);
    }
    // Holds an unlisted hub still carries from an earlier run.
    for e in &o.registry.entries {
        if e.state == State::Held
            && !e.held_oid.is_empty()
            && !covered_holds.contains(&e.forge_repo_id)
        {
            let (hub, collection, tier) = hub_label(&mut red, &e.forge_repo_id);
            view.hubs.push(HubRow {
                hub,
                collection: collection.clone(),
                tier: tier.name(),
                status: "held".to_owned(),
                detail: "earlier_run".to_owned(),
                held_oid: e.held_oid.clone(),
                paths: Vec::new(),
                paths_hidden: 0,
                paths_partial: false,
                commits: Vec::new(),
                hint: format!("accept with: --accept {collection}@{}", e.held_oid),
                links_added: Vec::new(),
                links_removed: Vec::new(),
            });
        }
    }

    // Holds an accept is taking (the collection is opaque, so it is safe).
    for (collection, oid) in o.taking {
        view.accepting.push(AcceptRow {
            hub: collection.clone(),
            collection: collection.clone(),
            what: format!("held commit {oid}"),
        });
    }
    // Engagement code repos.
    let hide_link = |red: &mut Redactor, link: &str| -> String {
        if link.is_empty() {
            String::new()
        } else {
            red.hide(&format!("link:{link}"), link)
        }
    };
    for c in &o.code.outcomes {
        let (hub, collection) = if c.hub.is_empty() {
            // A released record whose hub is gone: only its collection is
            // known, and an engagement hub is never public.
            let hub = red.hide(&format!("hub:{}", c.collection), &c.collection);
            (hub, c.collection.clone())
        } else {
            let (hub, collection, _) = hub_label(&mut red, &c.hub);
            (hub, collection)
        };
        let link = hide_link(&mut red, &c.link);
        let detail = if is_code(&c.detail) || c.detail.is_empty() {
            c.detail.clone()
        } else {
            red.hide(&format!("detail:{}:{}", c.link, c.detail), &c.detail)
        };
        let paths = c
            .paths
            .iter()
            .map(|p| red.hide(&format!("path:{p}"), p))
            .collect();
        view.code.push(LinkRow {
            hub,
            collection,
            link,
            status: c.status.to_owned(),
            detail,
            paths,
        });
    }
    // Revocation and prune.
    for r in &o.revoke.outcomes {
        let (hub, collection, _) = hub_label(&mut red, &r.repo);
        let link = r
            .link
            .as_ref()
            .map(|u| red.hide(&format!("link:{u}"), u))
            .unwrap_or_default();
        let detail = redact_revoke_detail(&mut red, &r.repo, &r.detail);
        view.revocation.push(LinkRow {
            hub,
            collection,
            link,
            status: r.status.to_owned(),
            detail: relabel(&detail, &source_labels),
            paths: Vec::new(),
        });
    }

    // Index.
    match o.index {
        Some(report) => {
            view.index_ran = true;
            view.qmd_available = report.qmd_available;
            for x in &report.outcomes {
                let (hub, collection, _) = hub_label(&mut red, &x.repo);
                view.index.push(IndexRow {
                    hub,
                    collection,
                    steps: vec![
                        ("add", x.add.name()),
                        ("exclude", x.exclude.name()),
                        ("rollback", x.rollback.name()),
                        ("update", x.update.name()),
                        ("cleanup", x.cleanup.name()),
                        ("embed", x.embed.name()),
                    ],
                });
            }
        }
        None => view.qmd_available = true,
    }

    // Notes.
    let mut notes: Vec<String> = Vec::new();
    for n in o
        .pre_notes
        .iter()
        .chain(&o.report.notes)
        .chain(&o.code.notes)
        .chain(&o.revoke.notes)
    {
        let n = relabel(n, &source_labels);
        if !notes.contains(&n) {
            notes.push(n);
        }
    }
    for id in o.inert_sources {
        let label = source_labels
            .get(id)
            .cloned()
            .unwrap_or_else(|| red.hide(&format!("source:{id}"), id));
        let n = format!("client_code_source_unused {label}");
        if !notes.contains(&n) {
            notes.push(n);
        }
    }
    for c in &o.migration.legacy {
        let path = red.hide(&format!("path:{}", c.path), &c.path);
        notes.push(format!(
            "legacy_clone {path}: loam-made 1.3.x copy, not updated since it was cloned; \
             work in your own clone, or bind this one with loam hub code add"
        ));
        if c.limited {
            notes.push(format!(
                "legacy_clone_limited {path}: cloned with --single-branch/--no-tags; \
                 widen it with git remote set-branches origin '*', git fetch --tags, \
                 git lfs pull and git submodule update --init"
            ));
        }
    }
    for p in o.ambiguous {
        let path = red.hide(&format!("path:{p}"), p);
        notes.push(format!(
            "hub_candidate_ambiguous {path}: its remotes match more than one listed hub; \
             bind it with loam hub checkout add --hub <collection>"
        ));
    }
    for p in &o.migration.tmp_failed {
        let path = red.hide(&format!("path:{p}"), p);
        notes.push(format!("code_tmp_remove_failed {path}"));
    }
    if o.migration.runtime_repoint {
        notes.push(
            "runtime_repoint: a scheduled hub sync pinned to an older runtime path must be \
             re-pointed at this runtime"
                .to_owned(),
        );
    }
    for r in &o.code.released {
        let link = hide_link(&mut red, &r.link);
        let path = red.hide(&format!("path:{}", r.path), &r.path);
        notes.push(format!(
            "code_repo_released {link} at {path}: no active engagement lists it; \
             delete your clone if the engagement has ended"
        ));
    }
    view.notes = notes;
    if let Some(n) = o.revoke.notice() {
        view.notices.push(n.to_owned());
    }
    if view.index_ran && !view.qmd_available {
        view.notices.push(
            "qmd was not found: hubs are synced but not indexed; install qmd and run sync again"
                .to_owned(),
        );
    }
    view
}

fn exit_reasons(o: &Outputs<'_>) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    let unreachable = o.listings.iter().any(|l| l.listing.is_err())
        || o.report
            .outcomes
            .iter()
            .any(|x| matches!(x.status, "clone_failed" | "fetch_failed"));
    if unreachable {
        reasons.push("source_unavailable");
    }
    if o.revoke
        .outcomes
        .iter()
        .any(|r| r.status == "revocation_capped")
    {
        reasons.push("revocation_capped");
    }
    let awaiting = o
        .registry
        .entries
        .iter()
        .any(|e| matches!(e.state, State::Held | State::Pending | State::Diverged))
        || o.report.outcomes.iter().any(|x| {
            matches!(
                x.status,
                "held"
                    | "diverged"
                    | "accept_refused"
                    | "candidate"
                    | "symlink_in_update"
                    | "lfs_in_update"
            )
        });
    if awaiting {
        reasons.push("awaiting_user");
    }
    if let Some(idx) = o.index {
        if idx.qmd_available && !idx.unindexed.is_empty() {
            reasons.push("index_partial");
        }
    }
    reasons
}

fn exit_for(reasons: &[&'static str]) -> i32 {
    for (name, code) in [
        ("source_unavailable", EXIT_UNAVAILABLE),
        ("revocation_capped", EXIT_REVOKE_CAPPED),
        ("awaiting_user", EXIT_AWAITING),
        ("index_partial", EXIT_INDEX_PARTIAL),
    ] {
        if reasons.contains(&name) {
            return code;
        }
    }
    EXIT_OK
}

fn s(t: &str) -> Value {
    Value::String(t.to_owned())
}

fn strings(items: &[String]) -> Value {
    Value::Array(items.iter().map(|i| s(i)).collect())
}

fn to_json(v: &View, at: &str) -> String {
    let sources = v
        .sources
        .iter()
        .map(|x| {
            Value::Object(vec![
                ("source".to_owned(), s(&x.id)),
                ("forge".to_owned(), s(&x.forge)),
                ("role".to_owned(), s(x.role)),
                ("account".to_owned(), s(&x.account)),
                ("host".to_owned(), s(&x.host)),
                (
                    "status".to_owned(),
                    s(if x.unavailable.is_some() {
                        "unavailable"
                    } else {
                        "ok"
                    }),
                ),
                (
                    "reason".to_owned(),
                    x.unavailable.as_deref().map_or(Value::Null, s),
                ),
                ("repos".to_owned(), Value::Number(x.repos.to_string())),
            ])
        })
        .collect();
    let hubs = v
        .hubs
        .iter()
        .map(|x| {
            Value::Object(vec![
                ("hub".to_owned(), s(&x.hub)),
                ("collection".to_owned(), s(&x.collection)),
                ("tier".to_owned(), s(x.tier)),
                ("status".to_owned(), s(&x.status)),
                ("detail".to_owned(), s(&x.detail)),
                ("held_oid".to_owned(), s(&x.held_oid)),
                ("paths".to_owned(), strings(&x.paths)),
                (
                    "paths_hidden".to_owned(),
                    Value::Number(x.paths_hidden.to_string()),
                ),
                ("paths_partial".to_owned(), Value::Bool(x.paths_partial)),
                ("commits".to_owned(), strings(&x.commits)),
                ("hint".to_owned(), s(&x.hint)),
                ("links_added".to_owned(), strings(&x.links_added)),
                ("links_removed".to_owned(), strings(&x.links_removed)),
            ])
        })
        .collect();
    let links = |rows: &[LinkRow], with_paths: bool| {
        Value::Array(
            rows.iter()
                .map(|x| {
                    let mut f = vec![
                        ("hub".to_owned(), s(&x.hub)),
                        ("collection".to_owned(), s(&x.collection)),
                        ("link".to_owned(), s(&x.link)),
                        ("status".to_owned(), s(&x.status)),
                        ("detail".to_owned(), s(&x.detail)),
                    ];
                    if with_paths {
                        f.push(("paths".to_owned(), strings(&x.paths)));
                    }
                    Value::Object(f)
                })
                .collect(),
        )
    };
    let index = v
        .index
        .iter()
        .map(|x| {
            let mut f = vec![
                ("hub".to_owned(), s(&x.hub)),
                ("collection".to_owned(), s(&x.collection)),
            ];
            f.extend(x.steps.iter().map(|(k, val)| ((*k).to_owned(), s(val))));
            Value::Object(f)
        })
        .collect();
    Value::Object(vec![
        ("schema".to_owned(), s("1")),
        ("at".to_owned(), s(at)),
        ("dry_run".to_owned(), Value::Bool(v.dry_run)),
        ("exit".to_owned(), Value::Number(v.exit.to_string())),
        (
            "exit_reasons".to_owned(),
            Value::Array(v.reasons.iter().map(|r| s(r)).collect()),
        ),
        ("sources".to_owned(), Value::Array(sources)),
        ("hubs".to_owned(), Value::Array(hubs)),
        (
            "unchanged".to_owned(),
            Value::Number(v.unchanged.to_string()),
        ),
        ("code_repos".to_owned(), links(&v.code, true)),
        ("revocation".to_owned(), links(&v.revocation, false)),
        (
            "index".to_owned(),
            Value::Object(vec![
                ("ran".to_owned(), Value::Bool(v.index_ran)),
                ("qmd_available".to_owned(), Value::Bool(v.qmd_available)),
                ("hubs".to_owned(), Value::Array(index)),
            ]),
        ),
        ("notes".to_owned(), strings(&v.notes)),
        ("notices".to_owned(), strings(&v.notices)),
    ])
    .to_json()
}

fn to_text(v: &View) -> String {
    let mut out = String::new();
    let mut line = |t: String| {
        out.push_str(&t);
        out.push('\n');
    };
    if v.dry_run {
        line("dry run: nothing was cloned, fetched, indexed or written".to_owned());
    }
    for x in &v.sources {
        let state = match &x.unavailable {
            Some(why) => format!("unavailable ({why})"),
            None => format!("ok ({} repos)", x.repos),
        };
        line(format!(
            "source {} [{} {}] {}@{}: {state}",
            x.id, x.forge, x.role, x.account, x.host
        ));
    }
    for x in &v.hubs {
        let detail = if x.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", x.detail)
        };
        line(format!(
            "hub {} [{}] {}: {}{detail}",
            x.hub, x.collection, x.tier, x.status
        ));
        if !x.held_oid.is_empty() {
            line(format!("  held_oid: {}", x.held_oid));
        }
        if !x.paths.is_empty() {
            let partial = if x.paths_partial {
                " (partial: the diff was too large to list every path)"
            } else {
                ""
            };
            line(format!(
                "  protected paths{partial}: {}",
                x.paths.join(", ")
            ));
        } else if x.paths_hidden > 0 {
            let partial = if x.paths_partial {
                ", list partial"
            } else {
                ""
            };
            line(format!(
                "  protected paths: {} (names hidden{partial}; use --verbose)",
                x.paths_hidden
            ));
        } else if x.paths_partial {
            line("  protected paths: partial list (the diff was too large)".to_owned());
        }
        if !x.commits.is_empty() {
            line(format!("  commits: {}", x.commits.join(", ")));
        }
        if !x.links_added.is_empty() {
            line(format!("  links added: {}", x.links_added.join(", ")));
        }
        if !x.links_removed.is_empty() {
            line(format!("  links removed: {}", x.links_removed.join(", ")));
        }
        if !x.hint.is_empty() {
            line(format!("  {}", x.hint));
        }
    }
    if v.unchanged > 0 {
        line(format!("{} hub(s) unchanged", v.unchanged));
    }
    for x in &v.accepting {
        line(format!(
            "accepting for {} [{}]: {}",
            x.hub, x.collection, x.what
        ));
    }
    for x in &v.code {
        let link = if x.link.is_empty() {
            String::new()
        } else {
            format!(" {}", x.link)
        };
        let detail = if x.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", x.detail)
        };
        let at = if x.paths.is_empty() {
            String::new()
        } else {
            format!(" at {}", x.paths.join(", "))
        };
        line(format!(
            "code {} [{}]{link}: {}{detail}{at}",
            x.hub, x.collection, x.status
        ));
    }
    for x in &v.revocation {
        let link = if x.link.is_empty() {
            String::new()
        } else {
            format!(" {}", x.link)
        };
        let detail = if x.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", x.detail)
        };
        line(format!(
            "access {} [{}]{link}: {}{detail}",
            x.hub, x.collection, x.status
        ));
    }
    for x in &v.index {
        let steps: Vec<String> = x
            .steps
            .iter()
            .map(|(k, val)| format!("{k}={val}"))
            .collect();
        line(format!(
            "index {} [{}]: {}",
            x.hub,
            x.collection,
            steps.join(" ")
        ));
    }
    for n in &v.notes {
        line(format!("note: {n}"));
    }
    for n in &v.notices {
        line(format!("notice: {n}"));
    }
    let result = if v.reasons.is_empty() {
        "ok".to_owned()
    } else {
        v.reasons.join(", ")
    };
    line(format!("result: {result} (exit {})", v.exit));
    out
}

// ---------------------------------------------------------------------------
// Hub checkouts: listed keys and ledger candidates
// ---------------------------------------------------------------------------

/// Every listed hub as this pass's listings give it, keyed by collection.
/// A hub whose clone URL has no repo key, or whose data the map's own parser
/// would refuse, is left out (it can never be proposed).
fn listed_hubs(listings: &[SourceListing]) -> BTreeMap<String, checkouts::ListedHub> {
    let mut out: BTreeMap<String, checkouts::ListedHub> = BTreeMap::new();
    for l in listings {
        if l.source.role == Role::ClientCode {
            continue;
        }
        let Ok(listing) = &l.listing else { continue };
        for repo in &listing.repos {
            let collection = registry::collection_name(&repo.forge_repo_id);
            if let Some(hub) = out.get_mut(&collection) {
                if !hub.sources.contains(&l.source.id) {
                    hub.sources.push(l.source.id.clone());
                }
                if breadth(l.source.tier) < breadth(hub.tier) {
                    hub.tier = l.source.tier;
                }
                continue;
            }
            let Ok(key) = super::repo_key::canonicalize(&repo.clone_url) else {
                continue;
            };
            out.insert(
                collection,
                checkouts::ListedHub {
                    key,
                    tier: l.source.tier,
                    forge_repo_id: repo.forge_repo_id.clone(),
                    sources: vec![l.source.id.clone()],
                    clone_url: repo.clone_url.clone(),
                },
            );
        }
    }
    out.retain(|collection, hub| {
        let mut one = Checkouts::default();
        one.set_listed(collection, hub.clone());
        Checkouts::parse(&one.render()).is_ok()
    });
    out
}

/// Rewrites `listed` from this pass's listings. With any listing failed the
/// set is incomplete: hubs it did see are refreshed, none is dropped.
fn refresh_listed(map: &mut Checkouts, listings: &[SourceListing]) {
    let hubs = listed_hubs(listings);
    if listings.iter().all(|l| l.listing.is_ok()) {
        map.retain_listed(&hubs.keys().cloned().collect());
    }
    for (collection, hub) in hubs {
        map.set_listed(&collection, hub);
    }
}

/// Records each hook-ledger work tree whose remotes match exactly one listed
/// hub as that hub's candidate checkout (never adopted here) and forgets
/// candidates that no longer match. Loam workspaces are included: hubs have
/// wikis. Paths `hub checkout add` refuses (the clone root, the config dir,
/// a `hub.synced_roots` folder) and paths inside or containing any registry
/// entry path are skipped.
///
/// Every recorded candidate is examined again along with the ledger. One is
/// forgotten only when it was examined and is no longer a work tree, is
/// refused, or no longer matches exactly one hub; one whose directory or git
/// config is merely unreadable this run is kept. With the ledger unreadable
/// (`ledger` is `None`) nothing is forgotten, so a waiting hub keeps waiting.
/// Returns the canonical paths that matched more than one listed hub
/// (nothing is recorded for them).
fn candidate_pass(
    map: &mut Checkouts,
    registry: &Registry,
    clone_root: &std::path::Path,
    synced: &[std::path::PathBuf],
    ledger: Option<&[std::path::PathBuf]>,
) -> Vec<String> {
    use super::checkout_cli::{overlaps, protected_reason};
    use std::path::{Path, PathBuf};
    let mut keep: BTreeSet<String> = BTreeSet::new();
    let mut ambiguous: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let listed: Vec<(String, checkouts::ListedHub)> = map
        .listed
        .iter()
        .map(|(c, h)| (c.clone(), h.clone()))
        .collect();
    let keys: Vec<super::repo_key::RepoKey> = listed
        .iter()
        .map(|(_, h)| h.key.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let config_root = crate::provisioning::configured_config_root();
    let recorded: Vec<PathBuf> = map
        .records
        .iter()
        .filter(|r| r.state == checkouts::RecordState::Candidate)
        .map(|r| PathBuf::from(&r.path))
        .collect();
    for cwd in ledger.unwrap_or_default().iter().chain(&recorded) {
        if keys.is_empty() {
            break;
        }
        if !cwd.is_absolute() {
            continue;
        }
        match cwd.metadata() {
            Ok(meta) if meta.is_dir() => {}
            // Gone, or no longer a directory: examined, forgotten.
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // Unavailable this run (permissions, an offline mount): kept.
            Err(_) => {
                keep.insert(clones::canonical_path(cwd));
                continue;
            }
        }
        let Some(top) = clones::toplevel(cwd) else {
            continue;
        };
        let top = config::normalize(&top);
        if protected_reason(
            &[cwd.as_path(), top.as_path()],
            clone_root,
            config_root.as_deref(),
            synced,
        )
        .is_some()
            || registry
                .entries
                .iter()
                .any(|e| overlaps(&top, Path::new(&e.path)))
        {
            continue;
        }
        let path = clones::canonical_path(&top);
        if !seen.insert(path.clone()) {
            continue;
        }
        let Ok(remotes) = clones::remotes(&top) else {
            // An unreadable git config: unavailable this run, kept.
            keep.insert(path);
            continue;
        };
        let matched = clones::match_remotes(&remotes, &keys);
        let hits: Vec<(&String, &checkouts::ListedHub, checkouts::MatchKind)> = matched
            .iter()
            .flat_map(|(key, kind, _)| {
                // `match_remotes` yields only exact or path-only matches.
                let kind = match kind {
                    clones::MatchKind::PathOnly => checkouts::MatchKind::PathOnly,
                    _ => checkouts::MatchKind::Exact,
                };
                listed
                    .iter()
                    .filter(move |(_, h)| &h.key == key)
                    .map(move |(c, h)| (c, h, kind))
            })
            .collect();
        match hits.as_slice() {
            [] => {}
            [(collection, hub, kind)] => {
                let outcome = map.set_candidate(
                    Path::new(&path),
                    collection,
                    hub.key.clone(),
                    *kind,
                    &hub.clone_url,
                );
                if matches!(
                    outcome,
                    checkouts::CandidateOutcome::Recorded | checkouts::CandidateOutcome::Unchanged
                ) {
                    keep.insert(path);
                }
            }
            _ => ambiguous.push(path),
        }
    }
    if ledger.is_some() {
        map.forget_candidates_not_in(&keep);
    }
    ambiguous
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// How an `--accept` argument splits: `<repo>@<hex>` (at least seven digits;
/// only the full `held_oid` is then accepted).
fn split_oid(arg: &str) -> Option<(&str, &str)> {
    let (base, oid) = arg.rsplit_once('@')?;
    (oid.len() >= 7 && oid.chars().all(|c| c.is_ascii_hexdigit()) && !base.is_empty())
        .then_some((base, oid))
}

/// What `--accept` resolved to: the hold list the engine sees and the
/// `(collection, oid)` holds being taken.
struct Accepts {
    holds: Vec<String>,
    taking: Vec<(String, String)>,
}

/// Resolves `--accept` arguments. Only `<repo>@<full held_oid>` is accepted:
/// it takes exactly that hold; a mismatch takes nothing
/// (`accept_oid_mismatch`). A bare argument is a usage error (exit 1): one
/// naming a held hub says `accept_needs_oid`, any other (the retired 1.3.x
/// `<hub>` and `<hub>:<url>` link accepts) points at `hub code add`.
fn resolve_accepts(
    args: &[String],
    registry: &Registry,
    notes: &mut Vec<String>,
) -> Result<Accepts, String> {
    let holds: Vec<&registry::Entry> = registry
        .entries
        .iter()
        .filter(|e| e.state == State::Held && !e.held_oid.is_empty())
        .collect();
    let mut out = Accepts {
        holds: Vec::new(),
        taking: Vec::new(),
    };
    for arg in args {
        if let Some((base, oid)) = split_oid(arg) {
            if let Some(e) = holds.iter().find(|e| engine::accepts(base, e)) {
                if e.held_oid.eq_ignore_ascii_case(oid) {
                    out.holds.push(base.to_owned());
                    out.taking.push((e.collection.clone(), e.held_oid.clone()));
                } else {
                    notes.push(format!(
                        "accept_oid_mismatch {}: the hold is at {}, not {oid}",
                        e.collection, e.held_oid
                    ));
                }
                continue;
            }
        }
        if let Some(e) = holds.iter().find(|e| engine::accepts(arg, e)) {
            return Err(format!(
                "accept_needs_oid {}: a hold is taken only by naming its commit; use --accept {}@{}",
                e.collection, e.collection, e.held_oid
            ));
        }
        if split_oid(arg).is_none() {
            return Err(
                "accept_link_retired: --accept takes only <collection-or-repo-id>@<full-oid>; \
                 hub sync no longer clones client code. Bind your own clone of a listed repo \
                 with: loam hub code add <path>"
                    .to_owned(),
            );
        }
    }
    Ok(out)
}

fn emit<W: Write>(out: &mut W, text: &str) {
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// Runs one sync. See the module docs for the order, redaction and exits.
pub fn execute<R: ForgeRunner, Q: QmdRunner, W: Write, E: Write>(
    deps: &Deps<'_, R, Q>,
    args: &Args,
    out: &mut W,
    err: &mut E,
) -> i32 {
    fn fail<E: Write>(err: &mut E, why: String) -> i32 {
        emit(err, &format!("loam hub sync: {why}\n"));
        EXIT_USAGE
    }
    /// A failure after the lock is taken: the message goes to stderr and a
    /// minimal redacted `last-run.json` (exit 1 and an error code) records it,
    /// so a failed timer run is visible later.
    fn fail_recorded<E: Write>(
        err: &mut E,
        hubs: Option<&std::path::Path>,
        at: &str,
        code: &str,
        why: String,
    ) -> i32 {
        emit(err, &format!("loam hub sync: {why}\n"));
        if let Some(dir) = hubs {
            let doc = Value::Object(vec![
                ("schema".to_owned(), s("1")),
                ("at".to_owned(), s(at)),
                ("dry_run".to_owned(), Value::Bool(false)),
                ("exit".to_owned(), Value::Number(EXIT_USAGE.to_string())),
                ("error".to_owned(), s(code)),
                ("exit_reasons".to_owned(), Value::Array(vec![s("error")])),
            ]);
            let path = dir.join("last-run.json");
            if crate::workspaces::write_atomic(dir, &path, &(doc.to_json() + "\n")).is_err() {
                emit(
                    err,
                    "loam hub sync: could not record this failed run in last-run.json\n",
                );
            }
        }
        EXIT_USAGE
    }
    fn engine_code(e: &EngineError) -> &'static str {
        match e {
            EngineError::Registry(r) => r.code(),
            EngineError::Io(_) => "hub_sync_io",
            EngineError::LockRequired => "hub_sync_lock_required",
        }
    }
    let now = chrono::Local::now().fixed_offset();
    let at = now.to_rfc3339();
    let config = match config::load() {
        Ok(c) => c,
        Err(e) => return fail(err, e.to_string()),
    };
    if config.sources.is_empty() {
        return fail(
            err,
            "no hub sources are configured (hub.sources in config.json)".to_owned(),
        );
    }
    let clone_root =
        match config::resolve_clone_root(&config, &config::CloneRootEnv::from_process()) {
            Ok(p) => p,
            Err(e) => return fail(err, e.to_string()),
        };
    let hubs = match registry::hubs_dir() {
        Ok(d) => d,
        Err(e) => return fail(err, e.to_string()),
    };
    let registry_path = hubs.join("registry.json");
    let mut pre_notes: Vec<String> = Vec::new();
    let lock = if args.dry_run {
        None
    } else {
        match SyncLock::acquire(&hubs, now) {
            Ok(l) => {
                if let Some(stale) = &l.reclaimed {
                    pre_notes.push(format!(
                        "stale_lock_reclaimed{}",
                        stale.pid.map(|p| format!(" pid={p}")).unwrap_or_default()
                    ));
                }
                Some(l)
            }
            Err(e @ LockError::Held { .. }) => {
                emit(err, &format!("loam hub sync: {e}\n"));
                return EXIT_LOCK_BUSY;
            }
            Err(e) => return fail(err, e.to_string()),
        }
    };
    let recorded = lock.as_ref().map(|_| hubs.as_path());
    let mut registry = match Registry::load(&registry_path) {
        Ok(r) => r,
        Err(e) => return fail_recorded(err, recorded, &at, e.code(), e.to_string()),
    };
    let accepts = match resolve_accepts(&args.accept, &registry, &mut pre_notes) {
        Ok(a) => a,
        Err(why) => return fail(err, why),
    };
    // The clone map: an unreadable or newer-schema map skips the code repo
    // report (and is never overwritten); it never fails the hub sync.
    let map_path = hubs.join(clones::FILE_NAME);
    let mut clone_map = match CloneMap::load(&map_path) {
        Ok(m) => Some(m),
        Err(e) => {
            pre_notes.push(format!("code_clones_unreadable {}", e.code()));
            None
        }
    };
    // The 1.3.x migration runs before anything else can save the registry,
    // so its `code_links` are read before the rewrite drops them and a
    // leftover `code/.tmp-*` is gone before prune looks for nested clones.
    // Adopted checkouts are known before the migration, so no
    // clone-root rule (a `code/.tmp-*` sweep) ever reaches one, even under
    // a clone root. An unreadable checkout map skips the migration (it is
    // retried next run) rather than guess.
    let early_adopted = Checkouts::load(&hubs.join(checkouts::FILE_NAME))
        .ok()
        .map(|m| m.adopted_map());
    // An adopted checkout at or under the clone root would sit where clone
    // root rules (and an older runtime's managed update) apply: refuse the
    // whole sync, writing nothing, until the clone root or the checkout
    // moves. `hub checkout add` refuses the same overlap.
    if let Some(adopted) = early_adopted.as_ref() {
        let root = config::normalize(&clone_root);
        if adopted
            .values()
            .any(|r| clones::is_within(std::path::Path::new(&r.path), &root))
        {
            return fail_recorded(
                err,
                recorded,
                &at,
                "hub_clone_root_contains_adopted",
                "hub_clone_root_contains_adopted: the hub clone root contains an adopted hub checkout; move the clone root (hub.clone_root) or the checkout (hub checkout remove, then add it elsewhere), then sync again".to_owned(),
            );
        }
    }
    let mut migration = engagement::Migration::default();
    if let (Some(lock), Some(map), Some(adopted)) =
        (lock.as_ref(), clone_map.as_mut(), early_adopted.as_ref())
    {
        match engagement::migrate(
            &clone_root,
            adopted,
            lock,
            &mut registry,
            &registry_path,
            map,
            &map_path,
            now,
        ) {
            Ok(m) => migration = m,
            Err(e) => return fail_recorded(err, recorded, &at, e.code(), e.to_string()),
        }
    }
    let (ledger, ledger_read) = match engagement::ledger_cwds() {
        Ok(l) => (l, true),
        Err(_) => {
            pre_notes.push("code_ledger_unreadable".to_owned());
            (Vec::new(), false)
        }
    };
    let inert_sources: Vec<String> = config
        .client_code_source_ids()
        .into_iter()
        .map(str::to_owned)
        .collect();

    let (listings, cache): (Vec<SourceListing>, MarkerCache) =
        engine::list_all(deps.forge, &config, &registry.marker_cache);
    let mut opts = Options::new(now);
    opts.dry_run = args.dry_run;
    opts.accept_holds = accepts.holds.clone();
    opts.accept_revocations = args.accept_revocations.clone();
    opts.prune = args.prune;
    opts.git = deps.git;
    // The hub checkout map: adopted checkouts and waiting candidates, read
    // once per sync. A missing map is empty (today's behaviour); an
    // unreadable or newer-schema one is treated as empty and never
    // overwritten. Deletes stay clone-root guarded either way.
    let checkouts_path = hubs.join(checkouts::FILE_NAME);
    let mut ambiguous: Vec<String> = Vec::new();
    let checkouts = match Checkouts::load(&checkouts_path) {
        Ok(mut map) => {
            let before = map.clone();
            // Crash recovery: prune dropped an adopted hub's entry, then
            // stopped before dropping its record.
            map.drop_orphans(&registry);
            // Listed keys and ledger candidates, before the engine runs, so
            // the first sync that lists a hub already waits for the user.
            refresh_listed(&mut map, &listings);
            ambiguous = candidate_pass(
                &mut map,
                &registry,
                &config::normalize(&clone_root),
                &super::checkout_cli::synced_roots(&config),
                ledger_read.then_some(ledger.as_slice()),
            );
            if map != before {
                if let Some(lock) = lock.as_ref() {
                    if let Err(e) = map.save(lock, &checkouts_path) {
                        return fail_recorded(err, recorded, &at, e.code(), e.to_string());
                    }
                }
            }
            Some(map)
        }
        Err(e) => {
            // Without the map, an adopted checkout cannot be told apart from
            // a managed clone. Fail closed when any entry sits anywhere but
            // its own managed directory: never git-update or sweep a path
            // that may be the user's own working copy.
            let root = config::normalize(&clone_root);
            let foreign = registry.entries.iter().any(|en| {
                !checkouts::same_path(std::path::Path::new(&en.path), &root.join(&en.collection))
            });
            if foreign {
                return fail_recorded(
                    err,
                    recorded,
                    &at,
                    "hub_checkouts_unreadable",
                    format!(
                        "{} is unreadable ({}) and a hub entry is outside its managed directory; fix or restore the file, then sync again",
                        checkouts::FILE_NAME,
                        e.code()
                    ),
                );
            }
            pre_notes.push(format!("hub_checkouts_unreadable {}", e.code()));
            None
        }
    };
    let mut env = Env {
        clone_root,
        registry_path: registry_path.clone(),
        adopted: checkouts
            .as_ref()
            .map(Checkouts::adopted_map)
            .unwrap_or_default(),
        candidates: checkouts
            .as_ref()
            .map(Checkouts::candidate_collections)
            .unwrap_or_default(),
    };
    let candidate_paths: BTreeMap<String, Vec<String>> = checkouts
        .as_ref()
        .map(|map| {
            let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for r in &map.records {
                if r.state == checkouts::RecordState::Candidate {
                    out.entry(r.collection.clone())
                        .or_default()
                        .push(r.path.clone());
                }
            }
            out
        })
        .unwrap_or_default();
    let lock_ref = lock.as_ref();

    let report = match engine::sync(
        deps.forge,
        &env,
        lock_ref,
        &mut registry,
        &listings,
        cache,
        &opts,
    ) {
        Ok(r) => r,
        Err(e) => return fail_recorded(err, recorded, &at, engine_code(&e), e.to_string()),
    };
    // The engine records each adopted checkout's landed commit; the
    // engagement pass reads markers there, so pick those up.
    if checkouts.is_some() && lock_ref.is_some() {
        if let Ok(map) = Checkouts::load(&checkouts_path) {
            env.adopted = map.adopted_map();
        }
    }
    let mut code = match engagement::sync_code(&env, lock_ref, &registry, &listings, &opts) {
        Ok(r) => r,
        Err(e) => return fail_recorded(err, recorded, &at, engine_code(&e), e.to_string()),
    };
    let revoked = match revoke::revoke(
        deps.forge,
        deps.qmd,
        &env,
        lock_ref,
        &mut registry,
        &listings,
        &opts,
    ) {
        Ok(r) => r,
        Err(e) => return fail_recorded(err, recorded, &at, engine_code(&e), e.to_string()),
    };
    if let Some(map) = clone_map.as_mut() {
        engagement::refresh_clones(&mut code, map, &registry, &ledger);
    }
    let indexed = match lock_ref {
        Some(lock) => match index::index_hubs(
            deps.qmd,
            &mut registry,
            &registry_path,
            lock,
            &index::changed_repos(&report),
            &index::deleted_repos(&report),
            now,
        ) {
            Ok(r) => Some(r),
            Err(e) => return fail_recorded(err, recorded, &at, e.code(), e.to_string()),
        },
        None => None,
    };
    if let (Some(lock), Some(map)) = (lock_ref, clone_map.as_mut()) {
        if let Err(e) = map.save(lock, &map_path, now) {
            return fail_recorded(err, recorded, &at, e.code(), e.to_string());
        }
    }
    if let Some(lock) = lock_ref {
        if let Err(e) = registry.save(lock, &registry_path, now) {
            return fail_recorded(err, recorded, &at, e.code(), e.to_string());
        }
    }

    // A hold is announced as taken only when that exact commit landed: the
    // pass did not stop on it (refused, dirty, diverged, failed) and the hub
    // is not still held at that same commit.
    let taking: Vec<(String, String)> = accepts
        .taking
        .iter()
        .filter(|(collection, oid)| {
            let Some(e) = registry
                .entries
                .iter()
                .find(|e| &e.collection == collection)
            else {
                return false;
            };
            let stopped = report.outcomes.iter().any(|x| {
                x.repo == e.forge_repo_id
                    && matches!(
                        x.status,
                        "accept_refused"
                            | "dirty"
                            | "diverged"
                            | "merge_failed"
                            | "fetch_failed"
                            | "clone_failed"
                            | "remote_changed"
                    )
            });
            let still_held_here = e.state == State::Held && &e.held_oid == oid;
            !args.dry_run && !stopped && !still_held_here
        })
        .cloned()
        .collect();
    let outputs = Outputs {
        listings: &listings,
        registry: &registry,
        report: &report,
        code: &code,
        revoke: &revoked,
        index: indexed.as_ref(),
        pre_notes: &pre_notes,
        migration: &migration,
        inert_sources: &inert_sources,
        taking: &taking,
        candidates: &candidate_paths,
        ambiguous: &ambiguous,
        dry_run: args.dry_run,
    };
    let reasons = exit_reasons(&outputs);
    let exit = exit_for(&reasons);
    let mut view = build(&outputs, args.verbose);
    view.reasons = reasons.clone();
    view.exit = exit;
    let rendered = if args.json {
        to_json(&view, &at) + "\n"
    } else {
        to_text(&view)
    };
    emit(out, &rendered);
    if !args.dry_run {
        // The persisted summary is always the redacted form.
        let saved = if args.verbose {
            let mut v = build(&outputs, false);
            v.reasons = reasons;
            v.exit = exit;
            v
        } else {
            view
        };
        let path = hubs.join("last-run.json");
        let _ = crate::workspaces::write_atomic(&hubs, &path, &(to_json(&saved, &at) + "\n"));
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_documented_precedence() {
        assert_eq!(exit_for(&[]), 0);
        assert_eq!(exit_for(&["index_partial"]), EXIT_INDEX_PARTIAL);
        assert_eq!(exit_for(&["awaiting_user", "index_partial"]), EXIT_AWAITING);
        assert_eq!(
            exit_for(&["awaiting_user", "revocation_capped"]),
            EXIT_REVOKE_CAPPED
        );
        assert_eq!(
            exit_for(&["revocation_capped", "source_unavailable"]),
            EXIT_UNAVAILABLE
        );
        assert_eq!(EXIT_LOCK_BUSY, 6);
    }

    #[test]
    fn oid_suffixes_split_only_when_they_look_like_commits() {
        assert_eq!(
            split_oid("hub-1234abcd@abcdef0"),
            Some(("hub-1234abcd", "abcdef0"))
        );
        assert_eq!(split_oid("hub-1234abcd@abc"), None);
        assert!(is_code("protected_paths,tier_widened"));
        assert!(!is_code("fatal: https://x/y"));
        assert!(!is_code("a b"));
        assert!(is_code("1/2"));
        assert!(is_code("clone_missing unindex=done cleanup=done"));
        assert!(!is_code("fatal: x"));
        assert!(!is_code("a https://x"));
        assert!(!is_code("a,,b"));
        assert_eq!(split_oid("hub-1234abcd@notahexoid"), None);
        assert_eq!(split_oid("hub-1234abcd"), None);
    }

    #[test]
    fn kept_clone_paths_hide_the_client_repo_name_unless_verbose() {
        let mut red = Redactor::new(false);
        let d = redact_revoke_detail(
            &mut red,
            "r",
            "dirty: untracked at /data/hubs/hub-1/code/acme-app",
        );
        assert_eq!(
            d,
            "dirty: untracked at /data/hubs/hub-1/code/<restricted:1>"
        );
        let d = redact_revoke_detail(
            &mut red,
            "r",
            "code/acme-app: untracked; hub clone: unpushed",
        );
        assert_eq!(d, "code/<restricted:1>: untracked; hub clone: unpushed");
        let d = redact_revoke_detail(&mut red, "r", "fatal: https://x.example/acme/app failed");
        assert!(d.starts_with("<restricted:"), "{d}");
        let mut loud = Redactor::new(true);
        let raw = "dirty: untracked at /data/hubs/hub-1/code/acme-app";
        assert_eq!(redact_revoke_detail(&mut loud, "r", raw), raw);
    }

    #[test]
    fn a_diff_too_large_hold_says_its_path_list_is_partial() {
        let view = View {
            hubs: vec![HubRow {
                hub: "h".to_owned(),
                collection: "hub-00000000".to_owned(),
                tier: "org",
                status: "held".to_owned(),
                detail: "diff_too_large".to_owned(),
                held_oid: "abc1234".to_owned(),
                paths: vec![".claude/x".to_owned()],
                paths_hidden: 0,
                paths_partial: true,
                commits: Vec::new(),
                hint: String::new(),
                links_added: Vec::new(),
                links_removed: Vec::new(),
            }],
            ..View::default()
        };
        let text = to_text(&view);
        assert!(text.contains("held_oid: abc1234"), "{text}");
        assert!(text.contains("partial"), "{text}");
    }
}
