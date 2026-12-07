//! The machine-local clone map (`<configRoot>/hubs/code-clones.json`), a
//! git-config file reader that runs no subprocess, and the path rule every
//! binding, ledger candidate and state detection shares.
//!
//! The map is the only place a local clone path is persisted. It holds each
//! engagement hub's listed repo keys and this machine's records for them, in
//! state `bound` (only `hub code add` creates one), `candidate` (detected,
//! unconfirmed) or `released` (no active engagement lists the repo any more).
//! Writes are read-modify-write under the sync lock, through temp file +
//! rename; reads are lock-free and treat a missing file as an empty map.
//!
//! The reader finds a work tree's toplevel, follows a `.git` file to its
//! gitdir and `commondir`, and reads raw `remote.*` values from `config`. It
//! never follows `[include]`/`includeIf`, never applies `insteadOf`, and never
//! writes into or spawns anything in the clone.
use crate::hub_sync::config::normalize;
use crate::hub_sync::registry::{is_code_dir_name, Registry, SyncLock};
use crate::hub_sync::repo_key::{self, RepoKey};
use crate::json::{self, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

const SCHEMA: &str = "1";
pub const FILE_NAME: &str = "code-clones.json";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloneMapError {
    /// `code_clones_malformed`
    Malformed(String),
    /// `code_clones_schema_unknown`: written by a newer runtime.
    UnknownSchema,
    /// `code_clones_io`
    Io(String),
}

impl CloneMapError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "code_clones_malformed",
            Self::UnknownSchema => "code_clones_schema_unknown",
            Self::Io(_) => "code_clones_io",
        }
    }
}

impl fmt::Display for CloneMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(d) | Self::Io(d) => write!(f, "{}: {d}", self.code()),
            Self::UnknownSchema => write!(
                f,
                "{}: the clone map was written by a newer runtime",
                self.code()
            ),
        }
    }
}

fn malformed(why: impl Into<String>) -> CloneMapError {
    CloneMapError::Malformed(why.into())
}

// ---------------------------------------------------------------------------
// Map types
// ---------------------------------------------------------------------------

/// A marker link's shape under the source-free rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// A path with a `_git` segment (Azure DevOps Services or Server).
    Ado,
    /// Any other host: the last segment is the repo.
    Path,
}

impl Shape {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ado => "ado",
            Self::Path => "path",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "ado" => Some(Self::Ado),
            "path" => Some(Self::Path),
            _ => None,
        }
    }
}

/// One repo on an engagement hub's committed repo list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub key: RepoKey,
    /// The marker link (https, no userinfo; the link rule guarantees both).
    pub url: String,
    pub shape: Shape,
}

/// Per-hub data, keyed by collection in [`CloneMap::hubs`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HubRepos {
    pub listed: Vec<Listed>,
    /// `<hub>/code/<dir>` names whose one-time `legacy_clone` note was shown.
    pub legacy_notes_shown: Vec<String>,
    /// The 1.3.x migration finished for this hub (its `code/` was scanned
    /// and its `code/.tmp-*` removed). A hub first seen by this runtime has
    /// nothing to migrate and starts `true`. Absent in the file = false.
    pub migrated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordState {
    Bound,
    Candidate,
    Released,
}

impl RecordState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::Candidate => "candidate",
            Self::Released => "released",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "bound" => Some(Self::Bound),
            "candidate" => Some(Self::Candidate),
            "released" => Some(Self::Released),
            _ => None,
        }
    }
}

/// How the record's clone was tied to its repo key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// A remote's key equals the listed key.
    Exact,
    /// Unknown host, uniquely matching path (SSH host alias).
    PathOnly,
    /// The user named the link (`hub code add --link`).
    Link,
}

impl MatchKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::PathOnly => "path_only",
            Self::Link => "link",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "exact" => Some(Self::Exact),
            "path_only" => Some(Self::PathOnly),
            "link" => Some(Self::Link),
            _ => None,
        }
    }
}

/// Who created a binding. Empty for a candidate never bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundBy {
    None,
    /// `hub code add`, the only binder.
    Add,
    /// A 1.3.x revoked `code_links` record turned into a released record.
    Migration,
}

impl BoundBy {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Add => "add",
            Self::Migration => "migration",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "" => Some(Self::None),
            "add" => Some(Self::Add),
            "migration" => Some(Self::Migration),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub state: RecordState,
    pub key: RepoKey,
    /// Canonical local path (`dos_compatible` on Windows).
    pub path: String,
    pub collection: String,
    /// The remote whose URL matched (empty for `Link` or a migrated record).
    pub remote_name: String,
    pub matched: MatchKind,
    pub bound_by: BoundBy,
    /// RFC 3339; empty for a candidate that was never bound.
    pub bound_at: String,
    /// The one-time `code_repo_released` note was printed for this record.
    pub released_note_shown: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CloneMap {
    /// RFC 3339; set by `save`.
    pub updated_at: Option<String>,
    /// Engagement hub collection → its listed repos.
    pub hubs: BTreeMap<String, HubRepos>,
    pub records: Vec<Record>,
    /// Machine-wide one-time notes already printed (e.g. `runtime_repoint`).
    pub notes_shown: Vec<String>,
}

const ROOT_KEYS: [&str; 5] = ["schema", "updated_at", "hubs", "records", "notes_shown"];
const HUB_KEYS: [&str; 3] = ["listed", "legacy_notes_shown", "migrated"];
const LISTED_KEYS: [&str; 3] = ["key", "url", "shape"];
const KEY_KEYS: [&str; 2] = ["host", "path"];
const RECORD_KEYS: [&str; 9] = [
    "state",
    "key",
    "path",
    "collection",
    "remote_name",
    "match",
    "bound_by",
    "bound_at",
    "released_note_shown",
];

fn keys(value: &Value, allowed: &[&str], what: &str) -> Result<(), CloneMapError> {
    match value {
        Value::Object(entries) => {
            for (k, _) in entries {
                if !allowed.contains(&k.as_str()) {
                    return Err(malformed(format!("unknown key in {what}")));
                }
            }
            Ok(())
        }
        _ => Err(malformed(format!("{what} must be an object"))),
    }
}

fn string(value: &Value, key: &str) -> Result<String, CloneMapError> {
    match value.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(malformed(format!("`{key}` must be a string"))),
    }
}

fn strings(value: Option<&Value>, key: &str) -> Result<Vec<String>, CloneMapError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => Ok(s.clone()),
                _ => Err(malformed(format!("`{key}` must hold strings"))),
            })
            .collect(),
        Some(_) => Err(malformed(format!("`{key}` must be an array"))),
    }
}

fn parse_key(value: Option<&Value>) -> Result<RepoKey, CloneMapError> {
    let value = value.ok_or_else(|| malformed("`key` is required"))?;
    keys(value, &KEY_KEYS, "`key`")?;
    let host = string(value, "host")?;
    let path = string(value, "path")?;
    // A stored key must already be canonical: re-canonicalizing it is a no-op.
    match repo_key::canonicalize(&format!("https://{host}/{path}")) {
        Ok(k) if k.host == host && k.path == path => Ok(RepoKey { host, path }),
        _ => Err(malformed("`key` is not a canonical repo key")),
    }
}

fn render_key(key: &RepoKey) -> Value {
    Value::Object(vec![
        ("host".to_owned(), Value::String(key.host.clone())),
        ("path".to_owned(), Value::String(key.path.clone())),
    ])
}

fn is_stamp(s: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(s).is_ok()
}

fn is_collection(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn parse_record(item: &Value) -> Result<Record, CloneMapError> {
    keys(item, &RECORD_KEYS, "a record")?;
    let state = RecordState::parse(&string(item, "state")?)
        .ok_or_else(|| malformed("record `state` must be bound, candidate or released"))?;
    let key = parse_key(item.get("key"))?;
    let path = string(item, "path")?;
    let p = Path::new(&path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(malformed("record `path` must be a clean absolute path"));
    }
    let collection = string(item, "collection")?;
    if !is_collection(&collection) {
        return Err(malformed("record `collection` is not a collection name"));
    }
    let remote_name = string(item, "remote_name")?;
    if remote_name.chars().any(char::is_control) {
        return Err(malformed("record `remote_name` has control characters"));
    }
    let matched = MatchKind::parse(&string(item, "match")?)
        .ok_or_else(|| malformed("record `match` must be exact, path_only or link"))?;
    let bound_by = BoundBy::parse(&string(item, "bound_by")?)
        .ok_or_else(|| malformed("record `bound_by` must be add, migration or empty"))?;
    let bound_at = string(item, "bound_at")?;
    if !bound_at.is_empty() && !is_stamp(&bound_at) {
        return Err(malformed("record `bound_at` must be an RFC 3339 timestamp"));
    }
    if state == RecordState::Bound && (bound_by != BoundBy::Add || bound_at.is_empty()) {
        return Err(malformed(
            "a bound record needs `bound_by: add` and `bound_at`",
        ));
    }
    let released_note_shown = match item.get("released_note_shown") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(malformed("`released_note_shown` must be a boolean")),
    };
    Ok(Record {
        state,
        key,
        path,
        collection,
        remote_name,
        matched,
        bound_by,
        bound_at,
        released_note_shown,
    })
}

fn render_record(r: &Record) -> Value {
    let s = |v: &str| Value::String(v.to_owned());
    Value::Object(vec![
        ("state".to_owned(), s(r.state.name())),
        ("key".to_owned(), render_key(&r.key)),
        ("path".to_owned(), s(&r.path)),
        ("collection".to_owned(), s(&r.collection)),
        ("remote_name".to_owned(), s(&r.remote_name)),
        ("match".to_owned(), s(r.matched.name())),
        ("bound_by".to_owned(), s(r.bound_by.name())),
        ("bound_at".to_owned(), s(&r.bound_at)),
        (
            "released_note_shown".to_owned(),
            Value::Bool(r.released_note_shown),
        ),
    ])
}

impl CloneMap {
    /// Strict parse: an unknown schema is [`CloneMapError::UnknownSchema`];
    /// unknown keys, bad states, non-canonical keys, relative paths and
    /// duplicate `(key, path, collection)` records are malformed.
    pub fn parse(text: &str) -> Result<Self, CloneMapError> {
        let doc = json::parse(text).map_err(|e| malformed(format!("invalid JSON: {e}")))?;
        if !matches!(doc, Value::Object(_)) {
            return Err(malformed("the clone map must be an object"));
        }
        match doc.get("schema") {
            Some(Value::String(s)) if s == SCHEMA => {}
            Some(Value::String(_)) => return Err(CloneMapError::UnknownSchema),
            _ => return Err(malformed("`schema` must be a string")),
        }
        keys(&doc, &ROOT_KEYS, "the clone map")?;
        let updated_at = match doc.get("updated_at") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_stamp(s) => Some(s.clone()),
            Some(_) => return Err(malformed("`updated_at` must be an RFC 3339 timestamp")),
        };
        let mut hubs = BTreeMap::new();
        match doc.get("hubs") {
            None => {}
            Some(Value::Object(pairs)) => {
                for (collection, hub) in pairs {
                    if !is_collection(collection) {
                        return Err(malformed("a `hubs` key is not a collection name"));
                    }
                    keys(hub, &HUB_KEYS, "a hub")?;
                    let mut listed: Vec<Listed> = Vec::new();
                    for item in hub
                        .get("listed")
                        .and_then(Value::as_array)
                        .ok_or_else(|| malformed("`listed` must be an array"))?
                    {
                        keys(item, &LISTED_KEYS, "a listed repo")?;
                        let key = parse_key(item.get("key"))?;
                        let url = string(item, "url")?;
                        if repo_key::canonicalize(&url).ok().as_ref() != Some(&key) {
                            return Err(malformed("a listed `url` does not match its `key`"));
                        }
                        let shape = Shape::parse(&string(item, "shape")?)
                            .ok_or_else(|| malformed("listed `shape` must be ado or path"))?;
                        if listed.iter().any(|l| l.key == key) {
                            return Err(malformed("duplicate listed repo key"));
                        }
                        listed.push(Listed { key, url, shape });
                    }
                    let legacy_notes_shown =
                        strings(hub.get("legacy_notes_shown"), "legacy_notes_shown")?;
                    let migrated = match hub.get("migrated") {
                        None => false,
                        Some(Value::Bool(b)) => *b,
                        Some(_) => return Err(malformed("`migrated` must be a boolean")),
                    };
                    if hubs
                        .insert(
                            collection.clone(),
                            HubRepos {
                                listed,
                                legacy_notes_shown,
                                migrated,
                            },
                        )
                        .is_some()
                    {
                        return Err(malformed("duplicate `hubs` key"));
                    }
                }
            }
            Some(_) => return Err(malformed("`hubs` must be an object")),
        }
        let mut records: Vec<Record> = Vec::new();
        match doc.get("records") {
            None => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let r = parse_record(item)?;
                    if records
                        .iter()
                        .any(|o| o.key == r.key && o.path == r.path && o.collection == r.collection)
                    {
                        return Err(malformed("duplicate record"));
                    }
                    records.push(r);
                }
            }
            Some(_) => return Err(malformed("`records` must be an array")),
        }
        let notes_shown = strings(doc.get("notes_shown"), "notes_shown")?;
        Ok(Self {
            updated_at,
            hubs,
            records,
            notes_shown,
        })
    }

    pub fn render(&self) -> String {
        let s = |v: &str| Value::String(v.to_owned());
        let list = |v: &[String]| Value::Array(v.iter().map(|x| s(x)).collect());
        let mut root = vec![("schema".to_owned(), s(SCHEMA))];
        if let Some(stamp) = &self.updated_at {
            root.push(("updated_at".to_owned(), s(stamp)));
        }
        let hubs = self
            .hubs
            .iter()
            .map(|(collection, hub)| {
                let listed = hub
                    .listed
                    .iter()
                    .map(|l| {
                        Value::Object(vec![
                            ("key".to_owned(), render_key(&l.key)),
                            ("url".to_owned(), s(&l.url)),
                            ("shape".to_owned(), s(l.shape.name())),
                        ])
                    })
                    .collect();
                (
                    collection.clone(),
                    Value::Object(vec![
                        ("listed".to_owned(), Value::Array(listed)),
                        (
                            "legacy_notes_shown".to_owned(),
                            list(&hub.legacy_notes_shown),
                        ),
                        ("migrated".to_owned(), Value::Bool(hub.migrated)),
                    ]),
                )
            })
            .collect();
        root.push(("hubs".to_owned(), Value::Object(hubs)));
        root.push((
            "records".to_owned(),
            Value::Array(self.records.iter().map(render_record).collect()),
        ));
        root.push(("notes_shown".to_owned(), list(&self.notes_shown)));
        Value::Object(root).to_json()
    }

    /// `<configRoot>/hubs/code-clones.json` through the profile ladder.
    pub fn default_path() -> Result<PathBuf, CloneMapError> {
        crate::hub_sync::registry::hubs_dir()
            .map(|d| d.join(FILE_NAME))
            .map_err(|e| CloneMapError::Io(e.to_string()))
    }

    /// Lock-free read. An absent map is empty; an unreadable, malformed or
    /// newer-schema map is an error.
    pub fn load(path: &Path) -> Result<Self, CloneMapError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(CloneMapError::Io(format!("cannot read the clone map: {e}"))),
        }
    }

    /// Stamps `updated_at` and writes via temp file + rename. Needs the sync
    /// lock: callers read, modify and save while holding it.
    pub fn save(
        &mut self,
        _lock: &SyncLock,
        path: &Path,
        now: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<(), CloneMapError> {
        self.updated_at = Some(now.to_rfc3339());
        let dir = path
            .parent()
            .ok_or_else(|| CloneMapError::Io("the clone map path has no directory".to_owned()))?;
        crate::workspaces::write_atomic(dir, path, &self.render())
            .map_err(|e| CloneMapError::Io(format!("cannot write the clone map: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Git-config file reader
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitError {
    /// `code_clone_not_git`: no `.git` at or above the path.
    NotGit,
    /// `code_clone_git_unreadable`: a `.git` file, `commondir` or `config`
    /// that cannot be read or parsed.
    Unreadable,
}

impl GitError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotGit => "code_clone_not_git",
            Self::Unreadable => "code_clone_git_unreadable",
        }
    }
}

/// One `[remote "<name>"]` section's raw values, in file order.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Remote {
    pub name: String,
    pub urls: Vec<String>,
    pub fetch: Vec<String>,
    pub tag_opt: Option<String>,
}

/// The nearest ancestor-or-self of `start` holding a `.git` directory or
/// file. Tells them apart with `symlink_metadata`, never by opening one.
pub fn toplevel(start: &Path) -> Option<PathBuf> {
    let start = normalize(start);
    start
        .ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

/// Whether `path` is a work tree root: it holds a `.git` directory, file or
/// link (stat only; nothing is opened).
pub fn is_work_tree(path: &Path) -> bool {
    fs::symlink_metadata(path.join(".git")).is_ok()
}

/// The common git dir for a toplevel: `.git` itself, or for a linked
/// worktree the `gitdir:` target's `commondir`.
pub fn common_dir(toplevel: &Path) -> Result<PathBuf, GitError> {
    let dot_git = toplevel.join(".git");
    let meta = fs::symlink_metadata(&dot_git).map_err(|_| GitError::NotGit)?;
    // A symlinked `.git` (git supports one) is judged by its target; a
    // dangling link is unreadable, never "not git".
    let is_dir = if meta.file_type().is_symlink() {
        fs::metadata(&dot_git)
            .map_err(|_| GitError::Unreadable)?
            .is_dir()
    } else {
        meta.is_dir()
    };
    let git_dir = if is_dir {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).map_err(|_| GitError::Unreadable)?;
        let target = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or(GitError::Unreadable)?;
        let target = Path::new(target);
        if target.is_absolute() {
            target.to_path_buf()
        } else {
            toplevel.join(target)
        }
    };
    match fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let common = text.trim();
            if common.is_empty() {
                return Err(GitError::Unreadable);
            }
            let common = Path::new(common);
            Ok(if common.is_absolute() {
                common.to_path_buf()
            } else {
                git_dir.join(common)
            })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(git_dir),
        Err(_) => Err(GitError::Unreadable),
    }
}

/// The raw `remote.*` values of the work tree at `toplevel`. A missing
/// `config` has no remotes.
pub fn remotes(toplevel: &Path) -> Result<Vec<Remote>, GitError> {
    let config = common_dir(toplevel)?.join("config");
    match fs::read(&config) {
        // Lossy: a non-UTF-8 byte in an unrelated value (`user.name` in a
        // legacy encoding) must not hide the remotes.
        Ok(bytes) => Ok(parse_remotes(&String::from_utf8_lossy(&bytes))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(GitError::Unreadable),
    }
}

/// Parses the `remote` sections of a git config file: section and key names
/// case-insensitive, subsection names case-sensitive, quoted values and
/// escapes honoured, `#`/`;` comments and `\` continuations handled. Includes
/// are not followed. Malformed lines are skipped.
pub fn parse_remotes(text: &str) -> Vec<Remote> {
    let mut out: Vec<Remote> = Vec::new();
    let mut current: Option<usize> = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let mut rest = line.trim_start();
        if rest.starts_with('[') {
            let Some((name, after)) = section_header(rest) else {
                current = None;
                continue;
            };
            current = name.map(|n| match out.iter().position(|r| r.name == n) {
                Some(i) => i,
                None => {
                    out.push(Remote {
                        name: n,
                        ..Remote::default()
                    });
                    out.len() - 1
                }
            });
            rest = after.trim_start();
        }
        let Some(idx) = current else { continue };
        if rest.is_empty() || rest.starts_with(['#', ';']) {
            continue;
        }
        let key_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .unwrap_or(rest.len());
        let key = rest[..key_len].to_ascii_lowercase();
        let after_key = rest[key_len..].trim_start();
        let Some(raw) = after_key.strip_prefix('=') else {
            continue; // a bare boolean or a malformed line
        };
        let mut raw = raw.to_owned();
        let value = loop {
            match value_of(&raw) {
                Some(Ok(v)) => break Some(v),
                Some(Err(())) => break None,
                None => match lines.next() {
                    // Trailing `\`: the value continues on the next line.
                    Some(next) => {
                        raw.pop();
                        raw.push_str(next);
                    }
                    None => break None,
                },
            }
        };
        let Some(value) = value else { continue };
        let remote = &mut out[idx];
        match key.as_str() {
            "url" => remote.urls.push(value),
            "fetch" => remote.fetch.push(value),
            "tagopt" => remote.tag_opt = Some(value),
            _ => {}
        }
    }
    out
}

/// `[remote "name"]` → `Some(Some(name))`, any other section → `Some(None)`,
/// plus the text after `]`. The deprecated `[remote.name]` form counts, its
/// subsection lowercased as git does.
fn section_header(line: &str) -> Option<(Option<String>, &str)> {
    let body = &line[1..];
    let name_end = body.find(|c: char| c == ']' || c.is_whitespace())?;
    let section = &body[..name_end];
    let mut rest = body[name_end..].trim_start();
    let mut subsection = None;
    if let Some(quoted) = rest.strip_prefix('"') {
        let mut name = String::new();
        let mut chars = quoted.char_indices();
        let end = loop {
            match chars.next()? {
                (i, '"') => break i,
                (_, '\\') => name.push(chars.next()?.1),
                (_, c) => name.push(c),
            }
        };
        subsection = Some(name);
        rest = quoted[end + 1..].trim_start();
    }
    let after = rest.strip_prefix(']')?;
    let lower = section.to_ascii_lowercase();
    let remote = match subsection {
        Some(name) if lower == "remote" => Some(name),
        Some(_) => None,
        None => lower
            .strip_prefix("remote.")
            .filter(|n| !n.is_empty())
            .map(|_| section["remote.".len()..].to_ascii_lowercase()),
    };
    Some((remote, after))
}

/// A raw value after `=`: `Some(Ok(v))`, `Some(Err(()))` when malformed,
/// `None` when it ends in a continuation `\`.
fn value_of(raw: &str) -> Option<Result<String, ()>> {
    let mut out = String::new();
    let mut pending_space = String::new();
    let mut quoted = false;
    let mut chars = raw.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push_str(&pending_space);
                pending_space.clear();
                quoted = !quoted;
            }
            '\\' => {
                let escaped = match chars.next() {
                    None => return None,
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('b') => '\u{8}',
                    Some('"') => '"',
                    Some('\\') => '\\',
                    Some(_) => return Some(Err(())),
                };
                out.push_str(&pending_space);
                pending_space.clear();
                out.push(escaped);
            }
            '#' | ';' if !quoted => break,
            c if c.is_whitespace() && !quoted => pending_space.push(c),
            c => {
                out.push_str(&pending_space);
                pending_space.clear();
                out.push(c);
            }
        }
    }
    if quoted {
        return Some(Err(()));
    }
    Some(Ok(out))
}

// ---------------------------------------------------------------------------
// Path rule
// ---------------------------------------------------------------------------

/// Why a path may not be bound or recorded. Every variant reports as
/// `code_clone_path_refused`; the variant says which rule fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathRefusal {
    /// Not absolute, or carries `..`.
    NotClean,
    /// Inside (or containing) a hub clone's tracked tree.
    HubTree,
    /// Inside (or containing) the config dir.
    ConfigDir,
    /// Under `<hub>/code/` but not exactly one level deep with a valid name.
    CodeDepth,
    /// `<hub>/code` or `<hub>/code/<dir>` is a symlink or not a directory.
    CodeNotRealDir,
}

impl PathRefusal {
    pub fn code(self) -> &'static str {
        "code_clone_path_refused"
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotClean => "the path must be absolute without `..`",
            Self::HubTree => "the path is inside or contains a hub's tracked tree",
            Self::ConfigDir => "the path is inside or contains the loam config dir",
            Self::CodeDepth => "only `<hub>/code/<dir>` exactly one level deep is allowed",
            Self::CodeNotRealDir => "`<hub>/code/<dir>` must be a real directory, not a symlink",
        }
    }
}

const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

fn components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| {
            let s = c.as_os_str().to_string_lossy();
            if CASE_INSENSITIVE {
                s.to_lowercase()
            } else {
                s.into_owned()
            }
        })
        .collect()
}

/// `path` equals or sits below `root`, compared component-wise
/// (case-insensitive on Windows and macOS only).
pub fn is_within(path: &Path, root: &Path) -> bool {
    let (p, r) = (components(path), components(root));
    p.len() >= r.len() && p[..r.len()] == r[..]
}

/// The canonical spelling stored in the map (`dos_compatible` on Windows,
/// symlinks resolved, macOS `/private/var` folded).
pub fn canonical_path(path: &Path) -> String {
    normalize(path).to_string_lossy().into_owned()
}

/// The path rule shared by `hub code add`, ledger candidates and state:
/// refuses the hub clones' tracked trees and the config dir (inside or
/// containing), except `<hub>/code/<dir>` exactly one level deep as a real
/// directory.
pub fn path_allowed(path: &Path, registry: &Registry) -> Result<(), PathRefusal> {
    let hubs: Vec<PathBuf> = registry
        .entries
        .iter()
        .map(|e| PathBuf::from(&e.path))
        .collect();
    let config_root = crate::provisioning::configured_config_root();
    path_allowed_in(path, &hubs, config_root.as_deref())
}

/// [`path_allowed`] over explicit hub roots and config dir.
pub fn path_allowed_in(
    path: &Path,
    hubs: &[PathBuf],
    config_root: Option<&Path>,
) -> Result<(), PathRefusal> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(PathRefusal::NotClean);
    }
    // Check both the spelling given and the resolved one: a symlinked
    // `<hub>/code/x` resolves outside the hub, so only the given spelling
    // shows it.
    let resolved = normalize(path);
    for candidate in [path, resolved.as_path()] {
        if let Some(config) = config_root {
            for c in [config.to_path_buf(), normalize(config)] {
                if is_within(candidate, &c) || is_within(&c, candidate) {
                    return Err(PathRefusal::ConfigDir);
                }
            }
        }
        for hub in hubs {
            for h in [hub.clone(), normalize(hub)] {
                if is_within(&h, candidate) {
                    return Err(PathRefusal::HubTree);
                }
                if is_within(candidate, &h) {
                    code_dir_rule(candidate, &h)?;
                }
            }
        }
    }
    Ok(())
}

/// `candidate` is under `hub`: allowed only as `<hub>/code/<dir>`.
fn code_dir_rule(candidate: &Path, hub: &Path) -> Result<(), PathRefusal> {
    let below: Vec<Component> = candidate
        .components()
        .skip(hub.components().count())
        .collect();
    let [Component::Normal(code), Component::Normal(dir)] = below.as_slice() else {
        return Err(if below.is_empty() {
            PathRefusal::HubTree
        } else if matches!(below.first(), Some(Component::Normal(c)) if c.to_string_lossy() == "code")
        {
            PathRefusal::CodeDepth
        } else {
            PathRefusal::HubTree
        });
    };
    if code.to_string_lossy() != "code" {
        return Err(PathRefusal::HubTree);
    }
    if !is_code_dir_name(&dir.to_string_lossy()) {
        return Err(PathRefusal::CodeDepth);
    }
    let code_dir = hub.join("code");
    for p in [code_dir.clone(), code_dir.join(dir)] {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => return Err(PathRefusal::CodeNotRealDir),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Read-side lookups (state, codegraph)
// ---------------------------------------------------------------------------

impl CloneMap {
    /// The `bound` record whose path is the longest ancestor-or-equal of
    /// `path` (already in canonical spelling). Pure: no filesystem access.
    pub fn binding_for(&self, path: &Path) -> Option<&Record> {
        self.records
            .iter()
            .filter(|r| r.state == RecordState::Bound && is_within(path, Path::new(&r.path)))
            .max_by_key(|r| Path::new(&r.path).components().count())
    }

    /// The display URL `collection` lists for `key`, else one built from the
    /// key.
    pub fn listed_url(&self, collection: &str, key: &RepoKey) -> String {
        self.hubs
            .get(collection)
            .and_then(|h| h.listed.iter().find(|l| &l.key == key))
            .map(|l| l.url.clone())
            .unwrap_or_else(|| format!("https://{}/{}", key.host, key.path))
    }

    /// The code page and body-store directory name for `key` in
    /// `collection`: the key's last segment through [`repo_dir_name`]. When
    /// an earlier repo in the hub's list maps to the same name, the later
    /// one gets `--<first 8 hex of sha256(key)>`.
    pub fn page_name(&self, collection: &str, key: &RepoKey) -> String {
        let base = repo_dir_name(key);
        let listed = self
            .hubs
            .get(collection)
            .map(|h| h.listed.as_slice())
            .unwrap_or_default();
        let earlier = match listed.iter().position(|l| &l.key == key) {
            Some(i) => &listed[..i],
            // Not on the list (should not happen for a binding): any other
            // listed repo with the same name wins the plain name.
            None => listed,
        };
        if earlier
            .iter()
            .any(|l| &l.key != key && repo_dir_name(&l.key) == base)
        {
            let digest = crate::sha256::hex(key.to_string().as_bytes());
            format!("{base}--{}", &digest[..8])
        } else {
            base
        }
    }
}

/// The listed keys a clone's remotes match: every exact match, or (when none
/// is exact) every path-only match, each with the first remote naming it.
/// Pure: the caller reads the remotes.
pub fn match_remotes(remotes: &[Remote], listed: &[RepoKey]) -> Vec<(RepoKey, MatchKind, String)> {
    let (mut exact, mut path_only): (Vec<(RepoKey, MatchKind, String)>, Vec<_>) =
        (Vec::new(), Vec::new());
    for remote in remotes {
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
    if exact.is_empty() {
        path_only
    } else {
        exact
    }
}

/// A repo key's last path segment, lowercased, with every character outside
/// `[A-Za-z0-9._-]` mapped to `_`; `repo` when nothing usable is left.
pub fn repo_dir_name(key: &RepoKey) -> String {
    let leaf = key.path.rsplit('/').next().unwrap_or("").to_lowercase();
    let safe: String = leaf
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() || safe.chars().all(|c| c == '.') {
        "repo".to_owned()
    } else {
        safe
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, FixedOffset};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "loam-clones-{tag}-{}-{}",
                std::process::id(),
                crate::workspaces::unique_suffix()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(normalize(&dir))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-07T10:00:00+02:00").unwrap()
    }

    fn key(raw: &str) -> RepoKey {
        repo_key::canonicalize(raw).unwrap()
    }

    fn sample(path: &str) -> CloneMap {
        let mut map = CloneMap::default();
        map.hubs.insert(
            "hub-0123abcd".to_owned(),
            HubRepos {
                listed: vec![
                    Listed {
                        key: key("https://github.com/acme/app"),
                        url: "https://github.com/acme/app".to_owned(),
                        shape: Shape::Path,
                    },
                    Listed {
                        key: key("https://dev.azure.com/acme/proj/_git/api"),
                        url: "https://dev.azure.com/acme/proj/_git/api".to_owned(),
                        shape: Shape::Ado,
                    },
                ],
                legacy_notes_shown: vec!["app".to_owned()],
                migrated: true,
            },
        );
        map.records = vec![
            Record {
                state: RecordState::Bound,
                key: key("https://github.com/acme/app"),
                path: path.to_owned(),
                collection: "hub-0123abcd".to_owned(),
                remote_name: "origin".to_owned(),
                matched: MatchKind::Exact,
                bound_by: BoundBy::Add,
                bound_at: "2026-12-07T09:00:00+02:00".to_owned(),
                released_note_shown: false,
            },
            Record {
                state: RecordState::Candidate,
                key: key("https://dev.azure.com/acme/proj/_git/api"),
                path: path.to_owned(),
                collection: "hub-0123abcd".to_owned(),
                remote_name: "upstream".to_owned(),
                matched: MatchKind::PathOnly,
                bound_by: BoundBy::None,
                bound_at: String::new(),
                released_note_shown: false,
            },
            Record {
                state: RecordState::Released,
                key: key("https://github.com/acme/old"),
                path: format!("{path}-old"),
                collection: "hub-0123abcd".to_owned(),
                remote_name: String::new(),
                matched: MatchKind::Link,
                bound_by: BoundBy::Migration,
                bound_at: String::new(),
                released_note_shown: true,
            },
        ];
        map.notes_shown = vec!["runtime_repoint".to_owned()];
        map
    }

    #[test]
    fn map_round_trips_through_the_real_parser_with_its_stamp() {
        let s = Scratch::new("rt");
        let clone = s.0.join("work").join("app");
        let mut map = sample(&clone.to_string_lossy());
        let path = s.0.join("hubs").join(FILE_NAME);
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        map.save(&lock, &path, now()).unwrap();
        let back = CloneMap::load(&path).unwrap();
        assert_eq!(back, map);
        assert_eq!(
            back.updated_at.as_deref(),
            Some("2026-12-07T10:00:00+02:00")
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"schema\":\"1\""), "{text}");
        // `migrated` is optional on read (absent = not migrated), strict on type.
        assert!(text.contains(",\"migrated\":true"), "{text}");
        let absent = CloneMap::parse(&text.replace(",\"migrated\":true", "")).unwrap();
        assert!(!absent.hubs["hub-0123abcd"].migrated);
        assert!(CloneMap::parse(&text.replace("\"migrated\":true", "\"migrated\":1")).is_err());
        let leftovers = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn a_missing_map_is_empty_and_an_unknown_schema_is_typed() {
        let s = Scratch::new("missing");
        let map = CloneMap::load(&s.0.join("nope.json")).unwrap();
        assert_eq!(map, CloneMap::default());
        assert_eq!(
            CloneMap::parse(r#"{"schema":"2","records":[]}"#),
            Err(CloneMapError::UnknownSchema)
        );
        assert_eq!(
            CloneMapError::UnknownSchema.code(),
            "code_clones_schema_unknown"
        );
        assert!(CloneMap::parse(r#"{"schema":"1"}"#).is_ok());
    }

    #[test]
    fn parse_is_strict() {
        let p = if cfg!(windows) { "C:/w/app" } else { "/w/app" };
        let good = sample(p).render();
        assert!(CloneMap::parse(&good).is_ok(), "{good}");
        let bad = [
            good.replace("\"notes_shown\"", "\"extra\""),
            good.replace("\"state\":\"bound\"", "\"state\":\"live\""),
            good.replace("\"bound_by\":\"add\"", "\"bound_by\":\"\""),
            good.replace("\"match\":\"exact\"", "\"match\":\"fuzzy\""),
            good.replace("\"shape\":\"ado\"", "\"shape\":\"x\""),
            good.replace("\"host\":\"github.com\"", "\"host\":\"GitHub.com\""),
            good.replace(
                "\"url\":\"https://github.com/acme/app\"",
                "\"url\":\"https://github.com/acme/other\"",
            ),
            good.replace(
                "\"bound_at\":\"2026-12-07T09:00:00+02:00\"",
                "\"bound_at\":\"x\"",
            ),
            good.replace(&format!("\"path\":\"{p}\""), "\"path\":\"rel/app\""),
            good.replace("\"collection\":\"hub-0123abcd\"", "\"collection\":\"a b\""),
            "[]".to_owned(),
        ];
        for text in bad {
            assert!(
                matches!(CloneMap::parse(&text), Err(CloneMapError::Malformed(_))),
                "{text}"
            );
        }
        let mut dup = sample(p);
        let first = dup.records[0].clone();
        dup.records.push(first);
        assert!(CloneMap::parse(&dup.render()).is_err());
    }

    #[test]
    fn a_userinfo_url_never_reaches_the_map() {
        // A listed url must canonicalize to its key, and the link rule
        // refuses userinfo upstream; a key itself has no userinfo field.
        let k = key("https://user:secret@github.com/acme/app");
        let mut map = CloneMap::default();
        map.hubs.insert(
            "hub-0123abcd".to_owned(),
            HubRepos {
                listed: vec![Listed {
                    key: k,
                    url: "https://github.com/acme/app".to_owned(),
                    shape: Shape::Path,
                }],
                legacy_notes_shown: vec![],
                migrated: false,
            },
        );
        assert!(!map.render().contains("secret"));
    }

    // -- git-config reader -------------------------------------------------

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\
        [remote \"origin\"]\n\turl = git@github-work:acme/app.git\n\
        \tfetch = +refs/heads/main:refs/remotes/origin/main\n\ttagOpt = --no-tags\n\
        [Remote \"upstream\"] URL = \"https://github.com/acme/app\" ; comment\n\
        [include]\n\tpath = other.cfg\n\
        [branch \"main\"]\n\tremote = origin\n";

    #[test]
    fn reads_remotes_of_a_plain_clone() {
        let s = Scratch::new("plain");
        let repo = s.0.join("app");
        write(&repo.join(".git").join("config"), CONFIG);
        fs::create_dir_all(repo.join("src").join("deep")).unwrap();
        let top = toplevel(&repo.join("src").join("deep")).unwrap();
        assert_eq!(top, repo);
        let r = remotes(&top).unwrap();
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].name, "origin");
        assert_eq!(r[0].urls, ["git@github-work:acme/app.git"]);
        assert_eq!(r[0].fetch, ["+refs/heads/main:refs/remotes/origin/main"]);
        assert_eq!(r[0].tag_opt.as_deref(), Some("--no-tags"));
        assert_eq!(r[1].name, "upstream");
        assert_eq!(r[1].urls, ["https://github.com/acme/app"]);
    }

    #[test]
    fn reads_remotes_of_linked_worktrees_through_gitdir_and_commondir() {
        let s = Scratch::new("wt");
        let main = s.0.join("app");
        write(&main.join(".git").join("config"), CONFIG);
        // Relative `gitdir:` and relative `commondir` (git's own layout).
        let wt = s.0.join("app-wt");
        let admin = main.join(".git").join("worktrees").join("app-wt");
        write(&admin.join("commondir"), "../..\n");
        write(&wt.join(".git"), "gitdir: ../app/.git/worktrees/app-wt\n");
        let r = remotes(&toplevel(&wt).unwrap()).unwrap();
        assert_eq!(r.len(), 2);
        // Absolute `gitdir:` with forward slashes, as Git for Windows writes.
        let wt2 = s.0.join("app-wt2");
        let admin2 = main.join(".git").join("worktrees").join("app-wt2");
        write(&admin2.join("commondir"), "../..\n");
        let abs = admin2.to_string_lossy().replace('\\', "/");
        write(&wt2.join(".git"), &format!("gitdir: {abs}\n"));
        let r = remotes(&toplevel(&wt2).unwrap()).unwrap();
        assert_eq!(r[1].urls, ["https://github.com/acme/app"]);
    }

    #[test]
    fn missing_config_has_no_remotes_and_no_git_is_not_git() {
        let s = Scratch::new("nocfg");
        let repo = s.0.join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        assert_eq!(remotes(&repo).unwrap(), vec![]);
        let plain = s.0.join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(remotes(&plain), Err(GitError::NotGit));
        write(&s.0.join("bad").join(".git"), "nonsense\n");
        assert_eq!(remotes(&s.0.join("bad")), Err(GitError::Unreadable));
    }

    #[test]
    fn config_parser_handles_quotes_escapes_continuations_and_old_sections() {
        let text = "[remote.Fork]\n url = a\\\nb\n[remote \"q\\\"x\"]\n\
            url = \"has # hash\" # trailing\n url\n bogus line\n";
        let r = parse_remotes(text);
        assert_eq!(r[0].name, "fork");
        assert_eq!(r[0].urls, ["ab"]);
        assert_eq!(r[1].name, "q\"x");
        assert_eq!(r[1].urls, ["has # hash"]);
    }

    #[test]
    fn non_utf8_bytes_elsewhere_in_config_do_not_hide_remotes() {
        let s = Scratch::new("latin1");
        let repo = s.0.join("app");
        let mut bytes = b"[user]\n\tname = Jos\xe9\n".to_vec();
        bytes.extend_from_slice(b"[remote \"origin\"]\n\turl = https://github.com/acme/app\n");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git").join("config"), bytes).unwrap();
        let r = remotes(&repo).unwrap();
        assert_eq!(r[0].urls, ["https://github.com/acme/app"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_git_dir_is_followed_and_a_dangling_one_is_unreadable() {
        let s = Scratch::new("gitlink");
        let store = s.0.join("store.git");
        write(&store.join("config"), CONFIG);
        let repo = s.0.join("app");
        fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&store, repo.join(".git")).unwrap();
        assert_eq!(remotes(&repo).unwrap().len(), 2);
        let dangling = s.0.join("dangling");
        fs::create_dir_all(&dangling).unwrap();
        std::os::unix::fs::symlink(s.0.join("nowhere"), dangling.join(".git")).unwrap();
        assert_eq!(remotes(&dangling), Err(GitError::Unreadable));
    }

    // -- path rule ---------------------------------------------------------

    struct Layout {
        _s: Scratch,
        hub: PathBuf,
        config: PathBuf,
        outside: PathBuf,
    }

    fn layout(tag: &str) -> Layout {
        let s = Scratch::new(tag);
        let hub = s.0.join("hubs").join("hub-0123abcd");
        fs::create_dir_all(hub.join("wiki")).unwrap();
        fs::create_dir_all(hub.join("code").join("app")).unwrap();
        fs::create_dir_all(hub.join("code").join("a").join("b")).unwrap();
        let config = s.0.join("config");
        fs::create_dir_all(&config).unwrap();
        let outside = s.0.join("work").join("app");
        fs::create_dir_all(&outside).unwrap();
        Layout {
            hub,
            config,
            outside,
            _s: s,
        }
    }

    fn allowed(l: &Layout, p: &Path) -> Result<(), PathRefusal> {
        path_allowed_in(p, std::slice::from_ref(&l.hub), Some(&l.config))
    }

    #[test]
    fn path_rule_allows_own_clones_and_one_level_code_dirs() {
        let l = layout("allow");
        assert_eq!(allowed(&l, &l.outside), Ok(()));
        assert_eq!(allowed(&l, &l.hub.join("code").join("app")), Ok(()));
    }

    #[test]
    fn path_rule_refuses_hub_tree_config_dir_and_deep_code_dirs() {
        let l = layout("refuse");
        assert_eq!(allowed(&l, &l.hub), Err(PathRefusal::HubTree));
        assert_eq!(allowed(&l, &l.hub.join("wiki")), Err(PathRefusal::HubTree));
        assert_eq!(
            allowed(&l, l.hub.parent().unwrap()),
            Err(PathRefusal::HubTree)
        );
        assert_eq!(
            allowed(&l, &l.hub.join("code")),
            Err(PathRefusal::CodeDepth)
        );
        assert_eq!(
            allowed(&l, &l.hub.join("code").join("a").join("b")),
            Err(PathRefusal::CodeDepth)
        );
        assert_eq!(
            allowed(&l, &l.hub.join("code").join(".tmp-x")),
            Err(PathRefusal::CodeDepth)
        );
        assert_eq!(
            allowed(&l, &l.hub.join("code").join("gone")),
            Err(PathRefusal::CodeNotRealDir)
        );
        assert_eq!(allowed(&l, &l.config), Err(PathRefusal::ConfigDir));
        assert_eq!(
            allowed(&l, &l.config.join("hubs").join("x")),
            Err(PathRefusal::ConfigDir)
        );
        assert_eq!(
            allowed(&l, Path::new("relative/app")),
            Err(PathRefusal::NotClean)
        );
        assert_eq!(PathRefusal::HubTree.code(), "code_clone_path_refused");
    }

    #[cfg(unix)]
    #[test]
    fn path_rule_refuses_a_symlinked_code_dir() {
        let l = layout("symlink");
        let link = l.hub.join("code").join("x");
        std::os::unix::fs::symlink(&l.outside, &link).unwrap();
        assert_eq!(allowed(&l, &link), Err(PathRefusal::CodeNotRealDir));
        // The target itself, named directly, is an ordinary clone.
        assert_eq!(allowed(&l, &l.outside), Ok(()));
    }

    #[test]
    fn path_rule_compares_component_wise() {
        let l = layout("prefix");
        // `<hub>-other` shares a string prefix with the hub but not a component.
        let sibling = PathBuf::from(format!("{}-other", l.hub.to_string_lossy()));
        fs::create_dir_all(&sibling).unwrap();
        assert_eq!(allowed(&l, &sibling), Ok(()));
        let case = PathBuf::from(l.hub.to_string_lossy().to_uppercase()).join("wiki");
        let expected = if CASE_INSENSITIVE {
            Err(PathRefusal::HubTree)
        } else {
            Ok(())
        };
        assert_eq!(allowed(&l, &case), expected);
    }

    #[cfg(windows)]
    #[test]
    fn path_rule_and_canonical_path_fold_verbatim_paths() {
        let l = layout("verbatim");
        let verbatim = PathBuf::from(format!(r"\\?\{}", l.hub.join("wiki").display()));
        assert_eq!(allowed(&l, &verbatim), Err(PathRefusal::HubTree));
        assert!(!canonical_path(&verbatim).starts_with(r"\\?\"));
    }

    #[test]
    fn path_allowed_reads_hubs_from_the_registry_and_the_pinned_config_dir() {
        let _env = crate::env_lock();
        let l = layout("registry");
        let saved = std::env::var_os("LOAM_CONFIG_DIR");
        std::env::set_var("LOAM_CONFIG_DIR", &l.config);
        let mut reg = Registry::default();
        reg.entries.push(
            crate::hub_sync::registry::Entry::new(
                "src",
                "github:github.com:1",
                "",
                crate::hub_check::Tier::Engagement,
                &l.hub,
            )
            .unwrap(),
        );
        let wiki = path_allowed(&l.hub.join("wiki"), &reg);
        let config = path_allowed(&l.config.join("hubs"), &reg);
        let ok = path_allowed(&l.outside, &reg);
        match saved {
            Some(v) => std::env::set_var("LOAM_CONFIG_DIR", v),
            None => std::env::remove_var("LOAM_CONFIG_DIR"),
        }
        assert_eq!(wiki, Err(PathRefusal::HubTree));
        assert_eq!(config, Err(PathRefusal::ConfigDir));
        assert_eq!(ok, Ok(()));
    }

    fn bound_at(path: &str, key: RepoKey) -> Record {
        Record {
            state: RecordState::Bound,
            key,
            path: path.to_owned(),
            collection: "hub-0123abcd".to_owned(),
            remote_name: "origin".to_owned(),
            matched: MatchKind::Exact,
            bound_by: BoundBy::Add,
            bound_at: "2026-12-07T10:00:00+02:00".to_owned(),
            released_note_shown: false,
        }
    }

    #[test]
    fn binding_for_takes_the_longest_bound_ancestor_and_ignores_other_states() {
        let root = if cfg!(windows) { r"C:\work" } else { "/work" };
        let at = |rel: &str| Path::new(root).join(rel).to_string_lossy().into_owned();
        let mut map = sample(&at("app"));
        map.records = vec![
            bound_at(&at("mono"), key("https://github.com/acme/mono")),
            bound_at(&at("mono/vendor/app"), key("https://github.com/acme/app")),
            Record {
                state: RecordState::Candidate,
                bound_by: BoundBy::None,
                bound_at: String::new(),
                ..bound_at(&at("other"), key("https://github.com/acme/app"))
            },
        ];
        let deep = Path::new(root).join("mono/vendor/app/src");
        assert_eq!(map.binding_for(&deep).unwrap().key.path, "acme/app");
        let shallow = Path::new(root).join("mono/lib");
        assert_eq!(map.binding_for(&shallow).unwrap().key.path, "acme/mono");
        assert!(map.binding_for(&Path::new(root).join("other")).is_none());
        assert!(map.binding_for(&Path::new(root).join("monorepo")).is_none());
    }

    #[test]
    fn page_name_maps_the_leaf_and_suffixes_a_later_collision() {
        let mut map = CloneMap::default();
        let (a, b) = (
            key("https://dev.azure.com/org/projA/_git/My%20App"),
            key("https://dev.azure.com/org/projB/_git/my%20app"),
        );
        map.hubs.insert(
            "hub-0123abcd".to_owned(),
            HubRepos {
                listed: [&a, &b]
                    .iter()
                    .map(|k| Listed {
                        key: (*k).clone(),
                        url: format!("https://{k}"),
                        shape: Shape::Ado,
                    })
                    .collect(),
                ..HubRepos::default()
            },
        );
        assert_eq!(map.page_name("hub-0123abcd", &a), "my_app");
        let digest = crate::sha256::hex(b"dev.azure.com/org/projb/_git/my app");
        assert_eq!(
            map.page_name("hub-0123abcd", &b),
            format!("my_app--{}", &digest[..8])
        );
        // Another hub's list never causes a suffix.
        assert_eq!(map.page_name("hub-other", &b), "my_app");
        assert_eq!(
            repo_dir_name(&RepoKey {
                host: "h".into(),
                path: "o/..".into()
            }),
            "repo"
        );
    }
}
