//! The machine-local sync registry (`<configRoot>/hubs/registry.json`) and the
//! sync lock (`<configRoot>/hubs/sync.lock`). Written atomically through the
//! workspaces store's temp-file-and-rename helper; never inside a clone.
//!
//! One entry per repo, keyed by the host-qualified repo id
//! (`<forge>:<host>:<id>`), however many sources list it. `sources` records
//! every source that grants access; revocation therefore requires EVERY
//! granting source's complete listing to drop the repo.
use crate::hub_check::Tier;
use crate::hub_sync::config::{normalize, safe_segment};
use crate::json::{self, Value};
use crate::sha256;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

const SCHEMA: &str = "1";
/// Distinct exit code for "another sync holds the lock". Avoids 0-3
/// (`hub check`) and 75/78 (setup).
pub const EXIT_LOCK_BUSY: i32 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// `hub_registry_malformed`
    Malformed(String),
    /// `hub_registry_io`
    Io(String),
    /// `hub_registry_collection_collision`
    Collision(String),
    /// `hub_registry_unsafe_path`
    UnsafePath(String),
}

impl RegistryError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "hub_registry_malformed",
            Self::Io(_) => "hub_registry_io",
            Self::Collision(_) => "hub_registry_collection_collision",
            Self::UnsafePath(_) => "hub_registry_unsafe_path",
        }
    }
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Malformed(d) | Self::Io(d) | Self::Collision(d) | Self::UnsafePath(d)) = self;
        write!(f, "{}: {d}", self.code())
    }
}

/// Per-repo state. Registry entries use the full set so later tasks can park
/// a repo as `held`, `pending`, `diverged` or `unmatched` without a schema bump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Live,
    Held,
    Pending,
    Diverged,
    Unmatched,
    Revoked,
    Unavailable,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Held => "held",
            Self::Pending => "pending",
            Self::Diverged => "diverged",
            Self::Unmatched => "unmatched",
            Self::Revoked => "revoked",
            Self::Unavailable => "unavailable",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "live" => Self::Live,
            "held" => Self::Held,
            "pending" => Self::Pending,
            "diverged" => Self::Diverged,
            "unmatched" => Self::Unmatched,
            "revoked" => Self::Revoked,
            "unavailable" => Self::Unavailable,
            _ => return None,
        })
    }
}

/// Which steps of a sync have completed, so a crashed run can be reconciled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Progress {
    pub cloned: bool,
    pub indexed_add: bool,
    pub indexed_update: bool,
    pub indexed_embed: bool,
    /// A fetch deleted files and `qmd cleanup` has not yet succeeded since:
    /// every run with this set runs cleanup after its update. Optional in the
    /// file (absent = false); always written.
    pub cleanup_pending: bool,
}

/// 1.3.x revocation bookkeeping for one loam-made client code clone under an
/// engagement hub's `code/`: refused fetches counted across runs, and whether
/// a dirty clone was kept after its access ended. Read for the migration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeLinkRecord {
    /// The canonical clone URL of the link (no credentials).
    pub url: String,
    /// The clone's directory name under `<hub>/code/`.
    pub dir: String,
    /// Consecutive refused fetches, reset by any success.
    pub refusals: u32,
    /// Access ended and the clone was kept (dirty); waits for `--prune`.
    pub revoked: bool,
    /// RFC 3339 time of the first refusal in the current streak (empty when
    /// none); a second refusal counts only after the configured gap.
    pub first_refusal_at: String,
}

/// A clone directory name that cannot escape `code/`.
pub fn is_code_dir_name(dir: &str) -> bool {
    !dir.is_empty()
        && dir != "."
        && dir != ".."
        && dir.len() <= 255
        && !dir.starts_with('.')
        && !dir.chars().any(|c| c.is_control() || "/\\:".contains(c))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Every source id whose listing grants this repo (non-empty, unique).
    pub sources: Vec<String>,
    /// Host-qualified: `<forge>:<host>:<id>` (see [`qualified_repo_id`]).
    pub forge_repo_id: String,
    /// Empty before the first fetch, else `sha256:<64 hex>`.
    pub remote_digest: String,
    pub tier: Tier,
    /// Canonical clone path (`dos_compatible`).
    pub path: String,
    /// Canonical `<path>/wiki` when that directory exists, else `<path>`.
    pub wiki_root: String,
    pub collection: String,
    pub state: State,
    /// 1.3.x links awaiting `--accept`, read only so the migration can tell
    /// an unmigrated registry; always written empty.
    pub pending_links: Vec<String>,
    /// Consecutive refused fetches, persisted across runs.
    pub refusals: u32,
    pub progress: Progress,
    /// The commit a `held` update was reported at (empty when nothing is
    /// held). `--accept` fast-forwards to exactly this commit.
    pub held_oid: String,
    /// 1.3.x per client code clone revocation state, read for the migration
    /// (revoked records become released clone-map records) and written only
    /// while non-empty, so an unmigrated registry never loses them.
    pub code_links: Vec<CodeLinkRecord>,
    /// RFC 3339 time of the first refusal in the current streak (or empty).
    pub first_refusal_at: String,
    /// `--prune` has started deleting this revoked hub's clone: finishing a
    /// half-deleted clone needs no `.git`.
    pub pruning: bool,
}

/// `<forge>:<host>:<id>`, host lowercased, so the same numeric id on two
/// forges or hosts never aliases.
pub fn qualified_repo_id(forge: &str, host: &str, id: &str) -> String {
    normalize_repo_id(&format!("{forge}:{host}:{id}"))
}

/// The one place repo ids are case-folded: every key (registry, marker cache,
/// listings, verified hubs) goes through here so the same Azure DevOps GUID in
/// two spellings is one repo.
///
/// Case folding is safe only because these ids are case-insensitive: numeric
/// REST ids and lowercase Azure DevOps GUIDs. A GraphQL `node_id` is
/// case-sensitive, so it must never be used as a repo id.
pub fn normalize_repo_id(id: &str) -> String {
    id.to_lowercase()
}

/// `hub-` plus the first 8 hex of sha256 of the host-qualified repo id:
/// opaque, stable.
pub fn collection_name(forge_repo_id: &str) -> String {
    let digest = sha256::hex(forge_repo_id.as_bytes());
    format!("hub-{}", &digest[..8])
}

pub(crate) fn is_collection_shape(name: &str) -> bool {
    name.len() == 12
        && name.starts_with("hub-")
        && name[4..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn is_digest_shape(digest: &str) -> bool {
    digest.is_empty()
        || digest.strip_prefix("sha256:").is_some_and(|h| {
            h.len() == 64
                && h.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
}

pub(crate) fn is_qualified_id_shape(id: &str) -> bool {
    let mut parts = id.splitn(3, ':');
    let (Some(forge), Some(host), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    ["github", "azure-devops", "gitlab", "gitea"].contains(&forge)
        && !host.is_empty()
        && id == normalize_repo_id(id)
        && !rest.is_empty()
        && id.len() <= 512
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn clean_absolute(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir))
}

/// The canonical clone path and wiki root for a clone directory. A `wiki`
/// that is a symlink is refused: it could point anywhere.
pub fn canonical_paths(clone_dir: &Path) -> Result<(String, String), RegistryError> {
    let path = normalize(clone_dir);
    let wiki = path.join("wiki");
    let wiki_root = match fs::symlink_metadata(&wiki) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(RegistryError::UnsafePath(
                "the clone's `wiki` is a symlink".to_owned(),
            ))
        }
        Ok(meta) if meta.is_dir() => wiki,
        _ => path.clone(),
    };
    Ok((
        path.to_string_lossy().into_owned(),
        wiki_root.to_string_lossy().into_owned(),
    ))
}

impl Entry {
    /// A fresh `pending` entry for a clone directory, with canonical paths and
    /// the opaque collection name derived from the host-qualified repo id.
    pub fn new(
        source: &str,
        forge_repo_id: &str,
        remote_digest: &str,
        tier: Tier,
        clone_dir: &Path,
    ) -> Result<Self, RegistryError> {
        let (path, wiki_root) = canonical_paths(clone_dir)?;
        Ok(Self {
            sources: vec![source.to_owned()],
            forge_repo_id: forge_repo_id.to_owned(),
            remote_digest: remote_digest.to_owned(),
            tier,
            path,
            wiki_root,
            collection: collection_name(forge_repo_id),
            state: State::Pending,
            pending_links: Vec::new(),
            refusals: 0,
            progress: Progress::default(),
            held_oid: String::new(),
            code_links: Vec::new(),
            first_refusal_at: String::new(),
            pruning: false,
        })
    }

    /// Re-derives the canonical paths after the clone has been renamed into
    /// place or its `wiki/` directory appeared.
    pub fn refresh_paths(&mut self) -> Result<(), RegistryError> {
        let (path, wiki_root) = canonical_paths(Path::new(&self.path))?;
        self.path = path;
        if self.wiki_root != wiki_root && !self.wiki_root.is_empty() {
            // qmd's collection still points at the old root: the next index
            // run must replace it.
            self.progress.indexed_add = false;
            self.progress.indexed_update = false;
            self.progress.indexed_embed = false;
        }
        self.wiki_root = wiki_root;
        Ok(())
    }

    /// Whether the clone lives strictly under `clone_root`; T4 and T6 check
    /// this before writing or deleting anything.
    pub fn path_is_under(&self, clone_root: &Path) -> bool {
        // Exact, case-sensitive segments: `Path::starts_with`, not the
        // case-folding `is_inside` the clone-root refusals use. The stored
        // path is re-resolved so a clone dir swapped for a symlink after
        // registration is caught.
        let stored = Path::new(&self.path);
        let root = normalize(clone_root);
        let resolved = normalize(stored);
        clean_absolute(&self.path)
            && resolved == stored
            && resolved.starts_with(&root)
            && resolved != root
    }

    /// Adds a granting source, keeping the list unique.
    pub fn add_source(&mut self, source: &str) {
        if !self.sources.iter().any(|s| s == source) {
            self.sources.push(source.to_owned());
        }
    }
}

/// A cached `.loam-hub.json` presence check at one default-branch commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkerEntry {
    pub oid: String,
    pub found: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Registry {
    pub entries: Vec<Entry>,
    /// RFC 3339 with a `+00:00`-style offset; set by `save`.
    pub updated_at: Option<String>,
    /// Marker-check result per `forge_repo_id` for its default-branch commit
    /// `oid`; a new commit replaces the entry, so the cache stays bounded.
    pub marker_cache: std::collections::BTreeMap<String, MarkerEntry>,
}

const ROOT_KEYS: [&str; 4] = ["schema", "updated_at", "entries", "marker_cache"];
const ENTRY_KEYS: [&str; 15] = [
    "sources",
    "forge_repo_id",
    "remote_digest",
    "tier",
    "path",
    "wiki_root",
    "collection",
    "state",
    "pending_links",
    "refusals",
    "progress",
    "held_oid",
    "code_links",
    "first_refusal_at",
    "pruning",
];
const PROGRESS_KEYS: [&str; 5] = [
    "cloned",
    "indexed_add",
    "indexed_update",
    "indexed_embed",
    "cleanup_pending",
];

fn malformed(why: impl Into<String>) -> RegistryError {
    RegistryError::Malformed(why.into())
}

fn keys(value: &Value, allowed: &[&str]) -> Result<(), RegistryError> {
    match value {
        Value::Object(entries) => {
            for (k, _) in entries {
                if !allowed.contains(&k.as_str()) {
                    return Err(malformed("unknown key"));
                }
            }
            Ok(())
        }
        _ => Err(malformed("expected an object")),
    }
}

fn string(value: &Value, key: &str) -> Result<String, RegistryError> {
    match value.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(malformed(format!("`{key}` must be a string"))),
    }
}

fn flag(value: &Value, key: &str) -> Result<bool, RegistryError> {
    match value.get(key) {
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(malformed(format!("`progress.{key}` must be a boolean"))),
    }
}

/// `first_refusal_at`: absent or empty, else an RFC 3339 stamp.
fn stamp_of(item: &Value) -> Result<String, RegistryError> {
    match item.get("first_refusal_at") {
        None => Ok(String::new()),
        Some(Value::String(s))
            if s.is_empty() || chrono::DateTime::parse_from_rfc3339(s).is_ok() =>
        {
            Ok(s.clone())
        }
        Some(_) => Err(malformed("`first_refusal_at` must be empty or RFC 3339")),
    }
}

fn parse_entry(item: &Value) -> Result<Entry, RegistryError> {
    keys(item, &ENTRY_KEYS)?;
    let tier = match string(item, "tier")?.as_str() {
        "org" => Tier::Org,
        "engagement" => Tier::Engagement,
        "restricted" => Tier::Restricted,
        _ => return Err(malformed("unknown tier")),
    };
    let state = State::parse(&string(item, "state")?).ok_or_else(|| malformed("unknown state"))?;
    let sources = match item.get("sources") {
        Some(Value::Array(list)) if !list.is_empty() => {
            let mut out: Vec<String> = Vec::new();
            for v in list {
                match v {
                    Value::String(s) if safe_segment(s) && !out.contains(s) => out.push(s.clone()),
                    _ => return Err(malformed("`sources` must be unique safe source ids")),
                }
            }
            out
        }
        _ => return Err(malformed("`sources` must be a non-empty array")),
    };
    let pending_links = match item.get("pending_links") {
        Some(Value::Array(links)) => links
            .iter()
            .map(|l| match l {
                Value::String(s) => Ok(s.clone()),
                _ => Err(malformed("`pending_links` must be strings")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(malformed("`pending_links` must be an array")),
    };
    let refusals = match item.get("refusals") {
        Some(Value::Number(n)) => n
            .parse::<u32>()
            .map_err(|_| malformed("`refusals` must be a non-negative integer"))?,
        _ => return Err(malformed("`refusals` must be a number")),
    };
    let progress = match item.get("progress") {
        Some(p) => {
            keys(p, &PROGRESS_KEYS)?;
            Progress {
                cloned: flag(p, "cloned")?,
                indexed_add: flag(p, "indexed_add")?,
                indexed_update: flag(p, "indexed_update")?,
                indexed_embed: flag(p, "indexed_embed")?,
                cleanup_pending: match p.get("cleanup_pending") {
                    None => false,
                    Some(_) => flag(p, "cleanup_pending")?,
                },
            }
        }
        None => return Err(malformed("`progress` is required")),
    };
    let code_links = match item.get("code_links") {
        None => Vec::new(),
        Some(Value::Array(list)) => {
            let mut out: Vec<CodeLinkRecord> = Vec::new();
            for rec in list {
                keys(
                    rec,
                    &["url", "dir", "refusals", "revoked", "first_refusal_at"],
                )?;
                let url = string(rec, "url")?;
                let dir = string(rec, "dir")?;
                let refusals = match rec.get("refusals") {
                    Some(Value::Number(n)) => n
                        .parse::<u32>()
                        .map_err(|_| malformed("`code_links` `refusals` must be a count"))?,
                    _ => return Err(malformed("`code_links` `refusals` must be a number")),
                };
                let revoked = match rec.get("revoked") {
                    Some(Value::Bool(b)) => *b,
                    _ => return Err(malformed("`code_links` `revoked` must be a boolean")),
                };
                let first_refusal_at = stamp_of(rec)?;
                if url.is_empty()
                    || url.len() > 2048
                    || url.chars().any(|c| c.is_control() || c.is_whitespace())
                    || !is_code_dir_name(&dir)
                    || out.iter().any(|r| r.dir == dir)
                {
                    return Err(malformed("`code_links` entry is not well formed"));
                }
                out.push(CodeLinkRecord {
                    url,
                    dir,
                    refusals,
                    revoked,
                    first_refusal_at,
                });
            }
            out
        }
        Some(_) => return Err(malformed("`code_links` must be an array")),
    };
    let first_refusal_at = stamp_of(item)?;
    let pruning = match item.get("pruning") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(malformed("`pruning` must be a boolean")),
    };
    let entry = Entry {
        first_refusal_at,
        pruning,
        code_links,
        sources,
        forge_repo_id: string(item, "forge_repo_id")?,
        remote_digest: string(item, "remote_digest")?,
        tier,
        path: string(item, "path")?,
        wiki_root: string(item, "wiki_root")?,
        collection: string(item, "collection")?,
        state,
        pending_links,
        refusals,
        progress,
        held_oid: match item.get("held_oid") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(malformed("`held_oid` must be a string")),
        },
    };
    if !(entry.held_oid.is_empty()
        || (matches!(entry.held_oid.len(), 40 | 64)
            && entry
                .held_oid
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))))
    {
        return Err(malformed("`held_oid` must be empty or a hex object id"));
    }
    if !is_qualified_id_shape(&entry.forge_repo_id) {
        return Err(malformed("`forge_repo_id` must be `<forge>:<host>:<id>`"));
    }
    if !is_collection_shape(&entry.collection)
        || entry.collection != collection_name(&entry.forge_repo_id)
    {
        return Err(malformed("`collection` does not match the repo id"));
    }
    if !is_digest_shape(&entry.remote_digest) {
        return Err(malformed(
            "`remote_digest` must be empty or sha256:<64 hex>",
        ));
    }
    if !clean_absolute(&entry.path) || !clean_absolute(&entry.wiki_root) {
        return Err(malformed(
            "`path` and `wiki_root` must be absolute, without `..`",
        ));
    }
    let path = Path::new(&entry.path);
    let wiki_root = Path::new(&entry.wiki_root);
    if wiki_root != path && wiki_root != path.join("wiki") {
        return Err(malformed(
            "`wiki_root` must be the clone path or its `wiki`",
        ));
    }
    Ok(entry)
}

impl Registry {
    /// Strict parse: unknown keys, bad states, stamps, shapes and duplicate
    /// repos or collections are refused.
    pub fn parse(text: &str) -> Result<Self, RegistryError> {
        let doc = json::parse(text).map_err(|e| malformed(format!("invalid JSON: {e}")))?;
        keys(&doc, &ROOT_KEYS)?;
        if doc.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
            return Err(malformed("`schema` must be \"1\""));
        }
        let updated_at = match doc.get("updated_at") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                chrono::DateTime::parse_from_rfc3339(s)
                    .map_err(|_| malformed("`updated_at` must be an RFC 3339 timestamp"))?;
                Some(s.clone())
            }
            Some(_) => return Err(malformed("`updated_at` must be a string")),
        };
        let items = doc
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("`entries` must be an array"))?;
        let mut entries: Vec<Entry> = Vec::new();
        for item in items {
            let entry = parse_entry(item)?;
            if entries
                .iter()
                .any(|e| e.forge_repo_id == entry.forge_repo_id)
            {
                return Err(malformed("duplicate `forge_repo_id`"));
            }
            if entries.iter().any(|e| e.collection == entry.collection) {
                return Err(malformed("duplicate `collection`"));
            }
            entries.push(entry);
        }
        let mut marker_cache = std::collections::BTreeMap::new();
        match doc.get("marker_cache") {
            None => {}
            Some(Value::Object(pairs)) => {
                for (k, v) in pairs {
                    keys(v, &["oid", "found"])?;
                    let oid = string(v, "oid")?;
                    let found = flag(v, "found")?;
                    if oid.is_empty() {
                        return Err(malformed("`marker_cache` `oid` must not be empty"));
                    }
                    if marker_cache
                        .insert(k.clone(), MarkerEntry { oid, found })
                        .is_some()
                    {
                        return Err(malformed("duplicate `marker_cache` key"));
                    }
                }
            }
            Some(_) => return Err(malformed("`marker_cache` must be an object")),
        }
        Ok(Self {
            entries,
            updated_at,
            marker_cache,
        })
    }

    pub fn render(&self) -> String {
        let s = |v: &str| Value::String(v.to_owned());
        let b = Value::Bool;
        let entries = self
            .entries
            .iter()
            .map(|e| {
                let mut fields = vec![
                    (
                        "sources".to_owned(),
                        Value::Array(e.sources.iter().map(|x| s(x)).collect()),
                    ),
                    ("forge_repo_id".to_owned(), s(&e.forge_repo_id)),
                    ("remote_digest".to_owned(), s(&e.remote_digest)),
                    ("tier".to_owned(), s(e.tier.name())),
                    ("path".to_owned(), s(&e.path)),
                    ("wiki_root".to_owned(), s(&e.wiki_root)),
                    ("collection".to_owned(), s(&e.collection)),
                    ("state".to_owned(), s(e.state.name())),
                    // Always empty: 1.3.1 requires the key, and links are
                    // never pended any more (`engagement::migrate`).
                    ("pending_links".to_owned(), Value::Array(Vec::new())),
                    ("refusals".to_owned(), Value::Number(e.refusals.to_string())),
                    ("held_oid".to_owned(), s(&e.held_oid)),
                    ("first_refusal_at".to_owned(), s(&e.first_refusal_at)),
                    ("pruning".to_owned(), b(e.pruning)),
                    (
                        "progress".to_owned(),
                        Value::Object(vec![
                            ("cloned".to_owned(), b(e.progress.cloned)),
                            ("indexed_add".to_owned(), b(e.progress.indexed_add)),
                            ("indexed_update".to_owned(), b(e.progress.indexed_update)),
                            ("indexed_embed".to_owned(), b(e.progress.indexed_embed)),
                            ("cleanup_pending".to_owned(), b(e.progress.cleanup_pending)),
                        ]),
                    ),
                ];
                // 1.3.x records are carried only until the migration turns
                // them into clone-map records; then the key is never written.
                if !e.code_links.is_empty() {
                    fields.push((
                        "code_links".to_owned(),
                        Value::Array(
                            e.code_links
                                .iter()
                                .map(|r| {
                                    Value::Object(vec![
                                        ("url".to_owned(), s(&r.url)),
                                        ("dir".to_owned(), s(&r.dir)),
                                        (
                                            "refusals".to_owned(),
                                            Value::Number(r.refusals.to_string()),
                                        ),
                                        ("revoked".to_owned(), b(r.revoked)),
                                        ("first_refusal_at".to_owned(), s(&r.first_refusal_at)),
                                    ])
                                })
                                .collect(),
                        ),
                    ));
                }
                Value::Object(fields)
            })
            .collect();
        let mut root = vec![("schema".to_owned(), s(SCHEMA))];
        if let Some(stamp) = &self.updated_at {
            root.push(("updated_at".to_owned(), s(stamp)));
        }
        root.push(("entries".to_owned(), Value::Array(entries)));
        if !self.marker_cache.is_empty() {
            root.push((
                "marker_cache".to_owned(),
                Value::Object(
                    self.marker_cache
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                Value::Object(vec![
                                    ("oid".to_owned(), s(&v.oid)),
                                    ("found".to_owned(), b(v.found)),
                                ]),
                            )
                        })
                        .collect(),
                ),
            ));
        }
        Value::Object(root).to_json()
    }

    /// `<configRoot>/hubs/registry.json` through the profile ladder.
    pub fn default_path() -> Result<PathBuf, RegistryError> {
        Ok(hubs_dir()?.join("registry.json"))
    }

    /// An absent registry is empty; an unreadable or malformed one is an error.
    pub fn load(path: &Path) -> Result<Self, RegistryError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(RegistryError::Io(format!("cannot read registry: {e}"))),
        }
    }

    /// Stamps `updated_at` and writes via temp file + rename. Needs the sync
    /// lock: nothing else may write the registry.
    pub fn save(
        &mut self,
        _lock: &SyncLock,
        path: &Path,
        now: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<(), RegistryError> {
        self.updated_at = Some(now.to_rfc3339());
        let dir = path
            .parent()
            .ok_or_else(|| RegistryError::Io("registry path has no directory".to_owned()))?;
        crate::workspaces::write_atomic(dir, path, &self.render())
            .map_err(|e| RegistryError::Io(format!("cannot write registry: {e}")))
    }

    /// Inserts or replaces by host-qualified repo id. A different repo whose
    /// collection name collides is refused rather than shared.
    pub fn upsert(&mut self, entry: Entry) -> Result<(), RegistryError> {
        if self
            .entries
            .iter()
            .any(|e| e.collection == entry.collection && e.forge_repo_id != entry.forge_repo_id)
        {
            return Err(RegistryError::Collision(entry.collection));
        }
        match self
            .entries
            .iter_mut()
            .find(|e| e.forge_repo_id == entry.forge_repo_id)
        {
            Some(slot) => *slot = entry,
            None => self.entries.push(entry),
        }
        Ok(())
    }

    /// The entry whose canonical wiki root (or clone path) is `wiki_root`.
    /// Both sides are canonicalized, so a symlinked or `/private/var` spelling
    /// finds the same entry.
    pub fn find_by_wiki_root(&self, wiki_root: &Path) -> Option<&Entry> {
        let wanted = normalize(wiki_root).to_string_lossy().into_owned();
        self.entries
            .iter()
            .find(|e| e.wiki_root == wanted || e.path == wanted)
    }
}

/// `<configRoot>/hubs`.
pub fn hubs_dir() -> Result<PathBuf, RegistryError> {
    let root = crate::provisioning::configured_config_root()
        .ok_or_else(|| RegistryError::Io("the config directory cannot be resolved".to_owned()))?;
    if !root.is_absolute() {
        return Err(RegistryError::Io(
            "the config directory is not absolute".to_owned(),
        ));
    }
    Ok(root.join("hubs"))
}

// ---------------------------------------------------------------------------
// Sync lock
// ---------------------------------------------------------------------------

/// What a crashed run left in the lock file; reported when reclaimed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleLock {
    pub pid: Option<u32>,
    pub started_at: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LockError {
    /// Another run holds the OS lock; exit with [`EXIT_LOCK_BUSY`]. The pid is
    /// reporting only, and absent where the OS forbids reading a locked file.
    Held {
        pid: Option<u32>,
    },
    Io(String),
}

impl LockError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Held { .. } => EXIT_LOCK_BUSY,
            Self::Io(_) => 1,
        }
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held { pid: Some(p) } => write!(f, "hub_sync_lock_busy: held by pid {p}"),
            Self::Held { pid: None } => write!(f, "hub_sync_lock_busy: held by another run"),
            Self::Io(d) => write!(f, "hub_sync_lock_io: {d}"),
        }
    }
}

/// `sync.lock` must never be deleted: the lock lives on the file's identity,
/// so removing it while a run holds it lets a second run lock a fresh file.
///
/// An OS advisory lock (flock / LockFileEx) on `sync.lock`, held for the life
/// of this value. The kernel releases it when the process dies, so a crashed
/// run can never wedge the next one and a recycled pid can never fool it.
/// The file's pid and start time are for reporting only.
#[derive(Debug)]
pub struct SyncLock {
    file: fs::File,
    /// What a crashed run left behind, to be reported by the caller.
    pub reclaimed: Option<StaleLock>,
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn parse_lock_body(text: &str) -> StaleLock {
    let doc = json::parse(text).ok();
    StaleLock {
        pid: doc.as_ref().and_then(|d| match d.get("pid") {
            Some(Value::Number(n)) => n.parse().ok(),
            _ => None,
        }),
        started_at: doc
            .as_ref()
            .and_then(|d| d.get("started_at"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

impl SyncLock {
    pub fn acquire(
        dir: &Path,
        now: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<Self, LockError> {
        let io = |e: std::io::Error| LockError::Io(e.to_string());
        ensure_private_dir(dir).map_err(io)?;
        let path = dir.join("sync.lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path).map_err(io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                let mut text = String::new();
                let pid = fs::File::open(&path)
                    .and_then(|mut f| f.read_to_string(&mut text))
                    .ok()
                    .and_then(|_| parse_lock_body(&text).pid);
                return Err(LockError::Held { pid });
            }
            Err(fs::TryLockError::Error(e)) => return Err(io(e)),
        }
        let mut previous = String::new();
        file.read_to_string(&mut previous).map_err(io)?;
        let reclaimed = (!previous.trim().is_empty()).then(|| parse_lock_body(&previous));
        let body = Value::Object(vec![
            (
                "pid".to_owned(),
                Value::Number(std::process::id().to_string()),
            ),
            ("started_at".to_owned(), Value::String(now.to_rfc3339())),
        ])
        .to_json();
        file.set_len(0).map_err(io)?;
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        file.write_all(body.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(io)?;
        Ok(Self { file, reclaimed })
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        // A clean exit leaves the file empty, so the next acquire reports
        // nothing stale. The lock itself drops with the handle.
        let _ = self.file.set_len(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, FixedOffset};

    /// Re-acquire after a drop. On macOS a child forked by a parallel test can
    /// briefly inherit the flock'd handle until it execs, so retry a moment.
    fn reacquire(dir: &Path) -> SyncLock {
        for _ in 0..100 {
            match SyncLock::acquire(dir, now()) {
                Err(LockError::Held { .. }) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                other => return other.unwrap(),
            }
        }
        panic!("lock never came free");
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "loam-hubsync-{tag}-{}-{}",
                std::process::id(),
                crate::workspaces::unique_suffix()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-04T10:00:00+00:00").unwrap()
    }

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn rid(id: &str) -> String {
        qualified_repo_id("github", "GitHub.com", id)
    }

    fn sample(dir: &Path) -> Entry {
        let mut e = Entry::new(
            "acme-gh",
            &rid("R_kgDOabc123"),
            DIGEST,
            Tier::Restricted,
            dir,
        )
        .unwrap();
        e.state = State::Live;
        e.refusals = 2;
        e.progress = Progress {
            cloned: true,
            indexed_add: true,
            indexed_update: false,
            indexed_embed: false,
            cleanup_pending: true,
        };
        e
    }

    fn registry_of(entry: Entry) -> Registry {
        let mut r = Registry::default();
        r.upsert(entry).unwrap();
        r
    }

    #[test]
    fn marker_cache_round_trips_and_parses_strictly() {
        let mut reg = Registry::default();
        reg.marker_cache.insert(
            "azure-devops:dev.azure.com:g1".to_owned(),
            MarkerEntry {
                oid: "abc".to_owned(),
                found: true,
            },
        );
        let back = Registry::parse(&reg.render()).unwrap();
        assert_eq!(back.marker_cache, reg.marker_cache);
        for bad in [
            r#"{"schema":"1","entries":[],"marker_cache":{"k":true}}"#,
            r#"{"schema":"1","entries":[],"marker_cache":{"k":{"oid":"a"}}}"#,
            r#"{"schema":"1","entries":[],"marker_cache":{"k":{"oid":"","found":true}}}"#,
            r#"{"schema":"1","entries":[],"marker_cache":{"k":{"oid":"a","found":true,"x":1}}}"#,
            r#"{"schema":"1","entries":[],"marker_cache":{"k":{"oid":"a","found":true},"k":{"oid":"b","found":false}}}"#,
        ] {
            assert!(Registry::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn registry_round_trips_through_the_real_parser_with_a_utc_stamp() {
        let s = Scratch::new("rt");
        let clone = s.0.join("clone");
        fs::create_dir_all(clone.join("wiki")).unwrap();
        let mut entry = sample(&clone);
        entry.add_source("second-source");
        entry.add_source("second-source");
        let mut reg = registry_of(entry);
        let path = s.0.join("hubs").join("registry.json");
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        reg.save(&lock, &path, now()).unwrap();
        let back = Registry::load(&path).unwrap();
        assert_eq!(back, reg);
        assert!(back.entries[0].progress.cleanup_pending);
        assert_eq!(
            back.updated_at.as_deref(),
            Some("2026-12-04T10:00:00+00:00")
        );
        assert_eq!(back.entries[0].sources, ["acme-gh", "second-source"]);
        assert_eq!(
            back.entries[0].forge_repo_id,
            "github:github.com:r_kgdoabc123"
        );
        assert!(back.entries[0].wiki_root.ends_with("wiki"));
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    /// The 1.3.1 entry contract, frozen from
    /// `git show cli-v1.3.1:cli/src/hub_sync/registry.rs`.
    const V131_ENTRY_KEYS: [&str; 15] = [
        "sources",
        "forge_repo_id",
        "remote_digest",
        "tier",
        "path",
        "wiki_root",
        "collection",
        "state",
        "pending_links",
        "refusals",
        "progress",
        "held_oid",
        "code_links",
        "first_refusal_at",
        "pruning",
    ];
    const V131_REQUIRED: [&str; 11] = [
        "sources",
        "forge_repo_id",
        "remote_digest",
        "tier",
        "path",
        "wiki_root",
        "collection",
        "state",
        "pending_links",
        "refusals",
        "progress",
    ];

    fn assert_v131_entries(text: &str) {
        let doc = json::parse(text).unwrap();
        assert_eq!(doc.get("schema").and_then(Value::as_str), Some("1"));
        for entry in doc.get("entries").and_then(Value::as_array).unwrap() {
            let Value::Object(pairs) = entry else {
                panic!("entry is not an object")
            };
            for (k, _) in pairs {
                assert!(V131_ENTRY_KEYS.contains(&k.as_str()), "1.3.1 refuses {k}");
            }
            for k in V131_REQUIRED {
                assert!(entry.get(k).is_some(), "1.3.1 needs {k}");
            }
        }
    }

    #[test]
    fn a_1_3_x_entry_is_read_whole_and_rewritten_in_the_1_3_1_contract() {
        let s = Scratch::new("v13");
        let clone = s.0.join("clone");
        fs::create_dir_all(clone.join("wiki")).unwrap();
        let mut entry = sample(&clone);
        entry.pending_links = vec!["https://github.com/acme/app".to_owned()];
        entry.code_links = vec![CodeLinkRecord {
            url: "https://github.com/acme/old.git".to_owned(),
            dir: "old".to_owned(),
            refusals: 2,
            revoked: true,
            first_refusal_at: String::new(),
        }];
        let mut reg = registry_of(entry);
        let path = s.0.join("hubs").join("registry.json");
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        reg.save(&lock, &path, now()).unwrap();
        // Pending links are never written; revoked records are carried until
        // the migration takes them.
        let text = fs::read_to_string(&path).unwrap();
        assert_v131_entries(&text);
        assert!(text.contains("\"pending_links\":[]"), "{text}");
        let back = Registry::load(&path).unwrap();
        assert!(back.entries[0].pending_links.is_empty());
        assert_eq!(back.entries[0].code_links, reg.entries[0].code_links);
        // A 1.3.x file with both keys is read whole.
        let v13 = text.replace(
            "\"pending_links\":[]",
            "\"pending_links\":[\"https://github.com/acme/app\"]",
        );
        let read = Registry::parse(&v13).unwrap();
        assert_eq!(
            read.entries[0].pending_links,
            ["https://github.com/acme/app"]
        );
        // Once migrated, no `code_links` key is written at all.
        reg.entries[0].code_links.clear();
        reg.save(&lock, &path, now()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_v131_entries(&text);
        assert!(!text.contains("code_links"), "{text}");
        assert!(Registry::load(&path).unwrap().entries[0]
            .code_links
            .is_empty());
    }

    #[test]
    fn cleanup_pending_is_optional_on_read_and_strict_on_type() {
        let s = Scratch::new("cp");
        let clone = s.0.join("clone");
        fs::create_dir_all(clone.join("wiki")).unwrap();
        let mut reg = registry_of(sample(&clone));
        let path = s.0.join("hubs").join("registry.json");
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        reg.save(&lock, &path, now()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"cleanup_pending\":true"), "{text}");
        let absent = text.replace(",\"cleanup_pending\":true", "");
        assert_ne!(absent, text);
        let old = Registry::parse(&absent).unwrap();
        assert!(!old.entries[0].progress.cleanup_pending);
        let wrong = text.replace("\"cleanup_pending\":true", "\"cleanup_pending\":\"yes\"");
        assert!(Registry::parse(&wrong).is_err());
        let extra = text.replace(
            "\"cleanup_pending\":true",
            "\"cleanup_pending\":true,\"bogus\":true",
        );
        assert!(Registry::parse(&extra).is_err());
    }

    #[test]
    fn two_sources_listing_one_repo_share_one_entry() {
        let s = Scratch::new("multi");
        let mut reg = Registry::default();
        reg.upsert(sample(&s.0)).unwrap();
        let mut again = reg.entries[0].clone();
        again.add_source("other-source");
        reg.upsert(again).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].sources.len(), 2);
    }

    #[test]
    fn every_state_round_trips() {
        for st in [
            State::Live,
            State::Held,
            State::Pending,
            State::Diverged,
            State::Unmatched,
            State::Revoked,
            State::Unavailable,
        ] {
            assert_eq!(State::parse(st.name()), Some(st));
        }
    }

    #[test]
    fn absent_registry_is_empty_and_malformed_ones_are_refused() {
        let s = Scratch::new("bad");
        assert_eq!(
            Registry::load(&s.0.join("nope.json")).unwrap(),
            Registry::default()
        );
        let entry = sample(&s.0);
        let good = registry_of(entry.clone()).render();
        // The entry's own (canonical) path: `/var` is `/private/var` on
        // macOS and Windows may add a verbatim prefix.
        let path = entry.path.replace('\\', "\\\\");
        let wiki = format!("{path}/wiki");
        let cases = [
            "{".to_owned(),
            good.replace("\"live\"", "\"zombie\""),
            good.replace("\"restricted\"", "\"public\""),
            good.replace("\"schema\":\"1\"", "\"schema\":\"2\""),
            good.replace("\"refusals\":2", "\"refusals\":-1"),
            good.replace("\"cloned\":true", "\"cloned\":1"),
            good.replace("\"collection\"", "\"extra\":1,\"collection\""),
            good.replace("\"entries\"", "\"updated_at\":\"yesterday\",\"entries\""),
            // collection shape and binding
            good.replace(&collection_name(&rid("R_kgDOabc123")), "hub-ZZZZZZZZ"),
            good.replace(&collection_name(&rid("R_kgDOabc123")), "hub-00000000"),
            // unqualified or mixed-case ids
            good.replace("github:github.com:r_kgdoabc123", "r_kgdoabc123"),
            good.replace("github:github.com:", "github:GitHub.com:"),
            // digest shape
            good.replace(DIGEST, "sha256:feed"),
            good.replace(DIGEST, "md5:abc"),
            // sources
            good.replace("[\"acme-gh\"]", "[]"),
            good.replace("[\"acme-gh\"]", "[\"../x\"]"),
            good.replace("[\"acme-gh\"]", "[\"a\",\"a\"]"),
            // paths
            good.replace(&format!("\"path\":\"{path}\""), "\"path\":\"relative/x\""),
            good.replace(
                &format!("\"wiki_root\":\"{path}\""),
                &format!("\"wiki_root\":\"{path}/../x\""),
            ),
            good.replace(
                &format!("\"wiki_root\":\"{path}\""),
                &format!("\"wiki_root\":\"{wiki}/deeper\""),
            ),
            good.replace(
                &format!("\"wiki_root\":\"{path}\""),
                "\"wiki_root\":\"/elsewhere\"",
            ),
        ];
        for broken in cases {
            assert_eq!(
                Registry::parse(&broken).unwrap_err().code(),
                "hub_registry_malformed",
                "{broken}"
            );
        }
        assert!(Registry::parse(&good).is_ok());
    }

    #[test]
    fn duplicate_repos_and_collections_are_refused_on_parse() {
        let s = Scratch::new("dup");
        let one = registry_of(sample(&s.0));
        let entry = one.render();
        // Extract the entry object and repeat it.
        let start = entry.find("\"entries\":[").unwrap() + "\"entries\":[".len();
        let obj = &entry[start..entry.len() - 2];
        let doubled = entry.replace(obj, &format!("{obj},{obj}"));
        assert_eq!(
            Registry::parse(&doubled).unwrap_err().code(),
            "hub_registry_malformed"
        );
        // Same collection under a different id cannot validate, so build the
        // second entry with its own (consistent) id and force the collection.
        let mut other = sample(&s.0);
        other.forge_repo_id = rid("R_other");
        other.collection = one.entries[0].collection.clone();
        let reg = Registry {
            entries: vec![one.entries[0].clone(), other],
            updated_at: None,
            marker_cache: Default::default(),
        };
        assert!(Registry::parse(&reg.render()).is_err());
    }

    #[test]
    fn collection_name_is_opaque_stable_host_qualified_and_collision_checked() {
        let name = collection_name(&rid("R_kgDOabc123"));
        assert_eq!(name, collection_name(&rid("R_kgDOabc123")));
        assert!(is_collection_shape(&name));
        assert!(!name.contains("abc123"));
        // The same id on another forge or host is another repo.
        assert_ne!(
            name,
            collection_name(&qualified_repo_id("gitlab", "github.com", "R_kgDOabc123"))
        );
        assert_ne!(
            name,
            collection_name(&qualified_repo_id(
                "github",
                "ghe.example.com",
                "R_kgDOabc123"
            ))
        );
        let names: std::collections::BTreeSet<_> = (0..500)
            .map(|i| collection_name(&rid(&format!("repo-{i}"))))
            .collect();
        assert_eq!(names.len(), 500);

        let s = Scratch::new("coll");
        let mut reg = registry_of(sample(&s.0));
        let mut clash = Entry::new("other", &rid("R_other"), "", Tier::Org, &s.0).unwrap();
        clash.collection = reg.entries[0].collection.clone();
        assert_eq!(
            reg.upsert(clash).unwrap_err().code(),
            "hub_registry_collection_collision"
        );
        let mut again = sample(&s.0);
        again.state = State::Held;
        reg.upsert(again).unwrap();
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].state, State::Held);
    }

    #[test]
    fn wiki_root_is_the_wiki_dir_when_present_else_the_clone() {
        let s = Scratch::new("wiki");
        let with = s.0.join("with");
        let without = s.0.join("without");
        fs::create_dir_all(with.join("wiki")).unwrap();
        fs::create_dir_all(&without).unwrap();
        let (p1, w1) = canonical_paths(&with).unwrap();
        let (p2, w2) = canonical_paths(&without).unwrap();
        assert_eq!(Path::new(&w1), Path::new(&p1).join("wiki"));
        assert_eq!(w2, p2);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_wiki_is_refused() {
        let s = Scratch::new("wikilink");
        let clone = s.0.join("clone");
        let elsewhere = s.0.join("elsewhere");
        fs::create_dir_all(&clone).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, clone.join("wiki")).unwrap();
        assert_eq!(
            canonical_paths(&clone).unwrap_err().code(),
            "hub_registry_unsafe_path"
        );
        let made = Entry::new("s", &rid("x"), "", Tier::Org, &clone);
        assert!(made.is_err());
    }

    #[test]
    fn path_is_under_is_strict_and_canonical() {
        let s = Scratch::new("under");
        let root = s.0.join("hubs");
        let clone = root.join("hub-1");
        fs::create_dir_all(&clone).unwrap();
        let e = Entry::new("s", &rid("x"), "", Tier::Org, &clone).unwrap();
        assert!(e.path_is_under(&root));
        assert!(!e.path_is_under(&clone), "equal is not under");
        assert!(!e.path_is_under(&s.0.join("other")));
        let mut escaped = e.clone();
        escaped.path = root.join("..").join("x").to_string_lossy().into_owned();
        assert!(!escaped.path_is_under(&root));
    }

    #[cfg(unix)]
    #[test]
    fn path_is_under_is_case_sensitive_and_catches_a_swapped_symlink() {
        let s = Scratch::new("case");
        let real = s.0.join("hubs").join("h");
        fs::create_dir_all(&real).unwrap();
        let e = Entry::new("s", &rid("x"), "", Tier::Org, &real).unwrap();
        assert!(e.path_is_under(&s.0.join("hubs")));
        // Only meaningful on a case-sensitive temp FS (APFS defaults to
        // case-insensitive, where `Hubs` really is the same directory).
        if !s.0.join("Hubs").exists() {
            assert!(
                !e.path_is_under(&s.0.join("Hubs")),
                "mixed-case root is another root"
            );
        }
        // A clone dir replaced by a symlink after registration.
        let outside = s.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::remove_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&outside, &real).unwrap();
        assert!(!e.path_is_under(&s.0.join("hubs")));
    }

    #[cfg(unix)]
    #[test]
    fn lookup_by_wiki_root_is_canonical_across_symlinks() {
        // Stands in for macOS `/var` -> `/private/var`.
        let s = Scratch::new("canon");
        let real = s.0.join("real");
        fs::create_dir_all(real.join("wiki")).unwrap();
        let link = s.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let reg = registry_of(Entry::new("s", &rid("id1"), "", Tier::Org, &link).unwrap());
        assert_eq!(
            reg.entries[0].path,
            fs::canonicalize(&real).unwrap().to_string_lossy()
        );
        assert!(reg.find_by_wiki_root(&link.join("wiki")).is_some());
        assert!(reg.find_by_wiki_root(&real.join("wiki")).is_some());
        assert!(reg.find_by_wiki_root(&s.0.join("elsewhere")).is_none());
    }

    #[test]
    fn the_os_lock_is_exclusive_between_two_handles_and_released_on_drop() {
        let s = Scratch::new("lock");
        let first = SyncLock::acquire(&s.0, now()).unwrap();
        assert!(first.reclaimed.is_none());
        let busy = SyncLock::acquire(&s.0, now()).unwrap_err();
        assert!(matches!(busy, LockError::Held { .. }));
        assert_eq!(busy.exit_code(), EXIT_LOCK_BUSY);
        drop(first);
        let again = reacquire(&s.0);
        assert!(
            again.reclaimed.is_none(),
            "a clean release leaves nothing stale"
        );
    }

    #[test]
    fn a_crashed_runs_leftover_is_reported_and_reclaimed() {
        let s = Scratch::new("stale");
        fs::write(
            s.0.join("sync.lock"),
            r#"{"pid":4242,"started_at":"2026-12-04T09:00:00+00:00"}"#,
        )
        .unwrap();
        let lock = SyncLock::acquire(&s.0, now()).unwrap();
        let stale = lock.reclaimed.as_ref().expect("leftover reported");
        assert_eq!(stale.pid, Some(4242));
        assert_eq!(
            stale.started_at.as_deref(),
            Some("2026-12-04T09:00:00+00:00")
        );
        // Garbage left behind is still reclaimed, with nothing to report.
        drop(lock);
        fs::write(s.0.join("sync.lock"), "???").unwrap();
        let junk = reacquire(&s.0);
        assert_eq!(
            junk.reclaimed,
            Some(StaleLock {
                pid: None,
                started_at: None
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_hubs_dir_is_private_and_the_busy_error_names_the_holder() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new("private");
        let dir = s.0.join("hubs");
        let first = SyncLock::acquire(&dir, now()).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        match SyncLock::acquire(&dir, now()).unwrap_err() {
            LockError::Held { pid } => assert_eq!(pid, Some(std::process::id())),
            other => panic!("{other:?}"),
        }
        drop(first);
    }

    #[test]
    fn default_path_follows_the_pinned_config_dir() {
        let _guard = crate::env_lock();
        let s = Scratch::new("cfgdir");
        let previous = std::env::var("LOAM_CONFIG_DIR").ok();
        std::env::set_var("LOAM_CONFIG_DIR", &s.0);
        let path = Registry::default_path();
        match previous {
            Some(v) => std::env::set_var("LOAM_CONFIG_DIR", v),
            None => std::env::remove_var("LOAM_CONFIG_DIR"),
        }
        assert_eq!(path.unwrap(), s.0.join("hubs").join("registry.json"));
    }

    #[test]
    fn repo_ids_fold_case_in_one_place_and_parse_requires_it() {
        let id = qualified_repo_id("azure-devops", "Dev.Azure.com", "ABCD-1234");
        assert_eq!(id, "azure-devops:dev.azure.com:abcd-1234");
        assert_eq!(normalize_repo_id("GitHub:X:Y"), "github:x:y");
        let e = Entry::new("s", &id, "", Tier::Org, Path::new("/tmp/loam-x/hub")).unwrap();
        let mut reg = Registry::default();
        reg.entries.push(e);
        let text = reg.render();
        assert!(Registry::parse(&text).is_ok());
        assert!(Registry::parse(&text.replace("abcd-1234", "ABCD-1234")).is_err());
    }

    #[test]
    fn held_oid_round_trips_and_must_be_a_hex_object_id() {
        let id = qualified_repo_id("github", "github.com", "7");
        let mut e = Entry::new("s", &id, "", Tier::Org, Path::new("/tmp/loam-x/hub")).unwrap();
        e.held_oid = "a".repeat(40);
        let mut reg = Registry::default();
        reg.entries.push(e);
        let text = reg.render();
        assert_eq!(
            Registry::parse(&text).unwrap().entries[0].held_oid,
            "a".repeat(40)
        );
        assert!(Registry::parse(&text.replace(&"a".repeat(40), "zz")).is_err());
    }
}
