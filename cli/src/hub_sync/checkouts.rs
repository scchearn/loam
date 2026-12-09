//! The machine-local hub checkout map (`<configRoot>/hubs/hub-checkouts.json`):
//! which listed hub repos this machine knows the canonical key of, and which
//! of the user's own working copies are candidates for, or adopted as, a
//! hub's checkout.
//!
//! `listed` holds every listed hub's canonical repo key, tier, repo id,
//! granting sources and raw listing clone URL, keyed by collection; sync
//! rewrites it. Records are `candidate` (detected, unconfirmed) or `adopted`
//! (only `hub checkout add` creates one). One record per path; at most one
//! adopted record per collection. `registry.json` keeps its schema and key
//! set: an entry's `path` simply points at the checkout.
//!
//! Clone URLs are stored, never printed: no error message carries one and the
//! `Debug` form of [`ListedHub`] and [`Record`] redacts them.
//!
//! Writes are read-modify-write under the sync lock, through temp file +
//! rename; reads are lock-free and treat a missing file as an empty map.
use crate::hub_check::Tier;
use crate::hub_sync::clones::is_within;
use crate::hub_sync::config::{normalize, safe_segment};
use crate::hub_sync::registry::{
    collection_name, is_collection_shape, is_qualified_id_shape, Registry, SyncLock,
};
use crate::hub_sync::repo_key::{self, RepoKey};
use crate::json::{self, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

const SCHEMA: &str = "1";
pub const FILE_NAME: &str = "hub-checkouts.json";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutsError {
    /// `hub_checkouts_malformed`
    Malformed(String),
    /// `hub_checkouts_schema_unknown`: written by a newer runtime.
    UnknownSchema,
    /// `hub_checkouts_io`
    Io(String),
}

impl CheckoutsError {
    /// The stable report code for this error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "hub_checkouts_malformed",
            Self::UnknownSchema => "hub_checkouts_schema_unknown",
            Self::Io(_) => "hub_checkouts_io",
        }
    }
}

impl fmt::Display for CheckoutsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(d) | Self::Io(d) => write!(f, "{}: {d}", self.code()),
            Self::UnknownSchema => write!(
                f,
                "{}: the hub checkout map was written by a newer runtime",
                self.code()
            ),
        }
    }
}

fn malformed(why: impl Into<String>) -> CheckoutsError {
    CheckoutsError::Malformed(why.into())
}

/// Why [`Checkouts::adopt`] refused, writing nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptError {
    /// `checkout_hub_already_adopted`: the hub is adopted at another path.
    HubAlreadyAdopted { path: String },
    /// `checkout_already_bound`: the path is adopted for another hub.
    PathAlreadyBound { collection: String },
    /// `hub_checkouts_malformed`: the record is not a valid adopted record.
    Invalid(String),
}

impl AdoptError {
    /// The stable report code for this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::HubAlreadyAdopted { .. } => "checkout_hub_already_adopted",
            Self::PathAlreadyBound { .. } => "checkout_already_bound",
            Self::Invalid(_) => "hub_checkouts_malformed",
        }
    }
}

impl fmt::Display for AdoptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HubAlreadyAdopted { .. } => write!(
                f,
                "{}: this hub is already adopted at another checkout",
                self.code()
            ),
            Self::PathAlreadyBound { collection } => write!(
                f,
                "{}: this checkout is already bound to {collection}",
                self.code()
            ),
            Self::Invalid(why) => write!(f, "{}: {why}", self.code()),
        }
    }
}

/// What [`Checkouts::set_candidate`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateOutcome {
    /// A new or changed candidate record was written into the map.
    Recorded,
    /// The same candidate was already recorded.
    Unchanged,
    /// The path is already adopted (for any hub); nothing changed.
    PathAdopted,
    /// The hub already has an adopted checkout elsewhere; nothing changed.
    HubAdopted,
}

// ---------------------------------------------------------------------------
// Map types
// ---------------------------------------------------------------------------

/// A listed hub as the last sync saw it.
#[derive(Clone, PartialEq, Eq)]
pub struct ListedHub {
    /// Canonical repo key of the listing's clone URL.
    pub key: RepoKey,
    pub tier: Tier,
    /// Host-qualified `<forge>:<host>:<id>`; the collection is derived from it.
    pub forge_repo_id: String,
    /// Every source id whose listing grants the repo (non-empty, unique).
    pub sources: Vec<String>,
    /// The raw listing clone URL. Stored, never printed.
    pub clone_url: String,
}

impl fmt::Debug for ListedHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListedHub")
            .field("key", &self.key)
            .field("tier", &self.tier)
            .field("forge_repo_id", &self.forge_repo_id)
            .field("sources", &self.sources)
            .field("clone_url", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordState {
    /// Detected (sync ledger pass), not confirmed.
    Candidate,
    /// Bound by `hub checkout add`; the registry entry points here.
    Adopted,
}

impl RecordState {
    /// The persisted spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Adopted => "adopted",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "candidate" => Some(Self::Candidate),
            "adopted" => Some(Self::Adopted),
            _ => None,
        }
    }
}

/// How the checkout's remote was tied to the hub key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// A remote's key equals the listed key.
    Exact,
    /// Unknown host, uniquely matching path (SSH host alias).
    PathOnly,
}

impl MatchKind {
    /// The persisted spelling.
    pub fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::PathOnly => "path_only",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "exact" => Some(Self::Exact),
            "path_only" => Some(Self::PathOnly),
            _ => None,
        }
    }
}

/// Who adopted a checkout. Empty for a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdoptedBy {
    None,
    /// `hub checkout add`, the only binder.
    Add,
}

impl AdoptedBy {
    /// The persisted spelling (`""` or `"add"`).
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Add => "add",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "" => Some(Self::None),
            "add" => Some(Self::Add),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Record {
    pub state: RecordState,
    /// Canonical work-tree toplevel ([`crate::hub_sync::clones::canonical_path`]).
    pub path: String,
    /// The hub's collection (`hub-<8hex>`).
    pub collection: String,
    /// The hub's canonical repo key the checkout matched.
    pub key: RepoKey,
    pub matched: MatchKind,
    pub adopted_by: AdoptedBy,
    /// RFC 3339 with a `±HH:MM` offset; empty for a candidate.
    pub adopted_at: String,
    /// The one-time `superseded_clone` note was printed for this record.
    pub superseded_note_shown: bool,
    /// The hub's listing clone URL at adoption (revoke probes it). Required
    /// for an adopted record; may be empty for a candidate. Never printed.
    pub clone_url: String,
    /// The commit sync last fast-forwarded the checkout to (40 or 64 hex),
    /// or empty. Always empty for a candidate.
    pub landed_oid: String,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("state", &self.state)
            .field("path", &self.path)
            .field("collection", &self.collection)
            .field("key", &self.key)
            .field("matched", &self.matched)
            .field("adopted_by", &self.adopted_by)
            .field("adopted_at", &self.adopted_at)
            .field("superseded_note_shown", &self.superseded_note_shown)
            .field("clone_url", &"<redacted>")
            .field("landed_oid", &self.landed_oid)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Checkouts {
    /// Collection → listed hub (rewritten by each sync).
    pub listed: BTreeMap<String, ListedHub>,
    pub records: Vec<Record>,
}

const ROOT_KEYS: [&str; 3] = ["schema", "listed", "records"];
const LISTED_KEYS: [&str; 5] = ["key", "tier", "forge_repo_id", "sources", "clone_url"];
const KEY_KEYS: [&str; 2] = ["host", "path"];
const RECORD_KEYS: [&str; 10] = [
    "state",
    "path",
    "collection",
    "key",
    "match",
    "adopted_by",
    "adopted_at",
    "superseded_note_shown",
    "clone_url",
    "landed_oid",
];

fn keys(value: &Value, allowed: &[&str], what: &str) -> Result<(), CheckoutsError> {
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

fn string(value: &Value, key: &str) -> Result<String, CheckoutsError> {
    match value.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(malformed(format!("`{key}` must be a string"))),
    }
}

fn parse_key(value: Option<&Value>) -> Result<RepoKey, CheckoutsError> {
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

fn parse_tier(s: &str) -> Option<Tier> {
    match s {
        "org" => Some(Tier::Org),
        "engagement" => Some(Tier::Engagement),
        "restricted" => Some(Tier::Restricted),
        _ => None,
    }
}

/// RFC 3339 with an explicit `±HH:MM` offset (no `Z`).
fn is_offset_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    chrono::DateTime::parse_from_rfc3339(s).is_ok()
        && b.len() > 6
        && matches!(b[b.len() - 6], b'+' | b'-')
        && b[b.len() - 3] == b':'
}

/// A 40 (SHA-1) or 64 (SHA-256) lowercase hex object id.
pub(crate) fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// A storable clone URL: non-empty, no whitespace or control characters, and
/// no userinfo password (`user:secret@`). A bare userinfo name (`org@`, as
/// Azure DevOps URLs carry) is allowed; the URL is still never printed.
fn is_storable_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    match authority.rsplit_once('@') {
        Some((userinfo, _)) => !userinfo.contains(':'),
        None => true,
    }
}

fn parse_sources(value: Option<&Value>) -> Result<Vec<String>, CheckoutsError> {
    match value {
        Some(Value::Array(list)) if !list.is_empty() => {
            let mut out: Vec<String> = Vec::new();
            for v in list {
                match v {
                    Value::String(s) if safe_segment(s) && !out.contains(s) => out.push(s.clone()),
                    _ => return Err(malformed("listed `sources` must be unique safe source ids")),
                }
            }
            Ok(out)
        }
        _ => Err(malformed("listed `sources` must be a non-empty array")),
    }
}

fn parse_listed(collection: &str, hub: &Value) -> Result<ListedHub, CheckoutsError> {
    if !is_collection_shape(collection) {
        return Err(malformed("a `listed` key must be `hub-<8hex>`"));
    }
    keys(hub, &LISTED_KEYS, "a listed hub")?;
    let key = parse_key(hub.get("key"))?;
    let tier =
        parse_tier(&string(hub, "tier")?).ok_or_else(|| malformed("listed `tier` is unknown"))?;
    let forge_repo_id = string(hub, "forge_repo_id")?;
    if !is_qualified_id_shape(&forge_repo_id) || collection_name(&forge_repo_id) != collection {
        return Err(malformed(
            "listed `forge_repo_id` must be `<forge>:<host>:<id>` naming its collection",
        ));
    }
    let sources = parse_sources(hub.get("sources"))?;
    let clone_url = string(hub, "clone_url")?;
    if !is_storable_url(&clone_url) {
        return Err(malformed("listed `clone_url` is not a storable clone URL"));
    }
    Ok(ListedHub {
        key,
        tier,
        forge_repo_id,
        sources,
        clone_url,
    })
}

fn render_listed(hub: &ListedHub) -> Value {
    let s = |v: &str| Value::String(v.to_owned());
    Value::Object(vec![
        ("key".to_owned(), render_key(&hub.key)),
        ("tier".to_owned(), s(hub.tier.name())),
        ("forge_repo_id".to_owned(), s(&hub.forge_repo_id)),
        (
            "sources".to_owned(),
            Value::Array(hub.sources.iter().map(|x| s(x)).collect()),
        ),
        ("clone_url".to_owned(), s(&hub.clone_url)),
    ])
}

fn parse_record(item: &Value) -> Result<Record, CheckoutsError> {
    keys(item, &RECORD_KEYS, "a record")?;
    let state = RecordState::parse(&string(item, "state")?)
        .ok_or_else(|| malformed("record `state` must be candidate or adopted"))?;
    let path = string(item, "path")?;
    let p = Path::new(&path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(malformed("record `path` must be a clean absolute path"));
    }
    let collection = string(item, "collection")?;
    if !is_collection_shape(&collection) {
        return Err(malformed("record `collection` must be `hub-<8hex>`"));
    }
    let key = parse_key(item.get("key"))?;
    let matched = MatchKind::parse(&string(item, "match")?)
        .ok_or_else(|| malformed("record `match` must be exact or path_only"))?;
    let adopted_by = AdoptedBy::parse(&string(item, "adopted_by")?)
        .ok_or_else(|| malformed("record `adopted_by` must be add or empty"))?;
    let adopted_at = string(item, "adopted_at")?;
    if !adopted_at.is_empty() && !is_offset_stamp(&adopted_at) {
        return Err(malformed(
            "record `adopted_at` must be RFC 3339 with a ±HH:MM offset",
        ));
    }
    let clone_url = string(item, "clone_url")?;
    if !clone_url.is_empty() && !is_storable_url(&clone_url) {
        return Err(malformed("record `clone_url` is not a storable clone URL"));
    }
    let landed_oid = string(item, "landed_oid")?;
    if !landed_oid.is_empty() && !is_oid(&landed_oid) {
        return Err(malformed(
            "record `landed_oid` must be empty or a hex object id",
        ));
    }
    match state {
        RecordState::Adopted
            if adopted_by != AdoptedBy::Add || adopted_at.is_empty() || clone_url.is_empty() =>
        {
            return Err(malformed(
                "an adopted record needs `adopted_by: add`, `adopted_at` and `clone_url`",
            ));
        }
        RecordState::Candidate
            if adopted_by != AdoptedBy::None
                || !adopted_at.is_empty()
                || !landed_oid.is_empty() =>
        {
            return Err(malformed(
                "a candidate record has empty `adopted_by`, `adopted_at` and `landed_oid`",
            ));
        }
        _ => {}
    }
    let superseded_note_shown = match item.get("superseded_note_shown") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(malformed("`superseded_note_shown` must be a boolean")),
    };
    Ok(Record {
        state,
        path,
        collection,
        key,
        matched,
        adopted_by,
        adopted_at,
        superseded_note_shown,
        clone_url,
        landed_oid,
    })
}

fn render_record(r: &Record) -> Value {
    let s = |v: &str| Value::String(v.to_owned());
    Value::Object(vec![
        ("state".to_owned(), s(r.state.name())),
        ("path".to_owned(), s(&r.path)),
        ("collection".to_owned(), s(&r.collection)),
        ("key".to_owned(), render_key(&r.key)),
        ("match".to_owned(), s(r.matched.name())),
        ("adopted_by".to_owned(), s(r.adopted_by.name())),
        ("adopted_at".to_owned(), s(&r.adopted_at)),
        (
            "superseded_note_shown".to_owned(),
            Value::Bool(r.superseded_note_shown),
        ),
        ("clone_url".to_owned(), s(&r.clone_url)),
        ("landed_oid".to_owned(), s(&r.landed_oid)),
    ])
}

/// Component-wise path equality (case-insensitive on Windows and macOS).
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    is_within(a, b) && is_within(b, a)
}

impl Checkouts {
    /// Strict parse: an unknown schema is [`CheckoutsError::UnknownSchema`];
    /// unknown keys, bad states, non-canonical keys, relative paths,
    /// duplicate paths and two adopted records for one collection are malformed.
    pub fn parse(text: &str) -> Result<Self, CheckoutsError> {
        let doc = json::parse(text).map_err(|e| malformed(format!("invalid JSON: {e}")))?;
        if !matches!(doc, Value::Object(_)) {
            return Err(malformed("the hub checkout map must be an object"));
        }
        match doc.get("schema") {
            Some(Value::String(s)) if s == SCHEMA => {}
            Some(Value::String(_)) => return Err(CheckoutsError::UnknownSchema),
            _ => return Err(malformed("`schema` must be a string")),
        }
        keys(&doc, &ROOT_KEYS, "the hub checkout map")?;
        let mut listed = BTreeMap::new();
        match doc.get("listed") {
            None => {}
            Some(Value::Object(pairs)) => {
                for (collection, hub) in pairs {
                    let hub = parse_listed(collection, hub)?;
                    if listed.insert(collection.clone(), hub).is_some() {
                        return Err(malformed("duplicate `listed` key"));
                    }
                }
            }
            Some(_) => return Err(malformed("`listed` must be an object")),
        }
        let mut records: Vec<Record> = Vec::new();
        match doc.get("records") {
            None => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let r = parse_record(item)?;
                    if records
                        .iter()
                        .any(|o| same_path(Path::new(&o.path), Path::new(&r.path)))
                    {
                        return Err(malformed("duplicate record path"));
                    }
                    if r.state == RecordState::Adopted
                        && records.iter().any(|o| {
                            o.state == RecordState::Adopted && o.collection == r.collection
                        })
                    {
                        return Err(malformed("two adopted records for one collection"));
                    }
                    records.push(r);
                }
            }
            Some(_) => return Err(malformed("`records` must be an array")),
        }
        Ok(Self { listed, records })
    }

    /// The document as written to disk (compact JSON, schema "1").
    pub fn render(&self) -> String {
        let listed = self
            .listed
            .iter()
            .map(|(collection, hub)| (collection.clone(), render_listed(hub)))
            .collect();
        Value::Object(vec![
            ("schema".to_owned(), Value::String(SCHEMA.to_owned())),
            ("listed".to_owned(), Value::Object(listed)),
            (
                "records".to_owned(),
                Value::Array(self.records.iter().map(render_record).collect()),
            ),
        ])
        .to_json()
    }

    /// `<configRoot>/hubs/hub-checkouts.json` through the profile ladder.
    pub fn default_path() -> Result<PathBuf, CheckoutsError> {
        crate::hub_sync::registry::hubs_dir()
            .map(|d| d.join(FILE_NAME))
            .map_err(|e| CheckoutsError::Io(e.to_string()))
    }

    /// Lock-free read. An absent map is empty; an unreadable, malformed or
    /// newer-schema map is an error.
    pub fn load(path: &Path) -> Result<Self, CheckoutsError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(CheckoutsError::Io(format!(
                "cannot read the hub checkout map: {e}"
            ))),
        }
    }

    /// Writes via temp file + rename under the sync lock. Refuses (writing
    /// nothing) a map its own parser would reject.
    pub fn save(&self, _lock: &SyncLock, path: &Path) -> Result<(), CheckoutsError> {
        let text = self.render();
        Self::parse(&text)?;
        let dir = path.parent().ok_or_else(|| {
            CheckoutsError::Io("the hub checkout map path has no directory".to_owned())
        })?;
        crate::workspaces::write_atomic(dir, path, &text)
            .map_err(|e| CheckoutsError::Io(format!("cannot write the hub checkout map: {e}")))
    }

    /// The record whose path is `path` (canonicalized first), any state.
    pub fn record_for(&self, path: &Path) -> Option<&Record> {
        let path = normalize(path);
        self.records
            .iter()
            .find(|r| same_path(Path::new(&r.path), &path))
    }

    /// Whether `path` is an adopted checkout (not merely a candidate).
    pub fn is_adopted_path(&self, path: &Path) -> bool {
        self.record_for(path)
            .is_some_and(|r| r.state == RecordState::Adopted)
    }

    /// The adopted record for a hub collection, if any.
    pub fn adopted_for(&self, collection: &str) -> Option<&Record> {
        self.records
            .iter()
            .find(|r| r.state == RecordState::Adopted && r.collection == collection)
    }

    /// Every adopted record, keyed by collection (the engine's `Env.adopted`).
    pub fn adopted_map(&self) -> BTreeMap<String, Record> {
        self.records
            .iter()
            .filter(|r| r.state == RecordState::Adopted)
            .map(|r| (r.collection.clone(), r.clone()))
            .collect()
    }

    /// Collections with a candidate record and no adopted one (the engine's
    /// `Env.candidates`).
    pub fn candidate_collections(&self) -> BTreeSet<String> {
        self.records
            .iter()
            .filter(|r| r.state == RecordState::Candidate)
            .filter(|r| self.adopted_for(&r.collection).is_none())
            .map(|r| r.collection.clone())
            .collect()
    }

    /// Inserts `record`, replacing any record at the same path; returns the
    /// replaced one. Low-level: prefer [`Self::adopt`] and
    /// [`Self::set_candidate`], which keep the map's invariants.
    pub fn upsert(&mut self, record: Record) -> Option<Record> {
        let at = self
            .records
            .iter()
            .position(|r| same_path(Path::new(&r.path), Path::new(&record.path)));
        match at {
            Some(i) => Some(std::mem::replace(&mut self.records[i], record)),
            None => {
                self.records.push(record);
                None
            }
        }
    }

    /// Removes and returns the record at `path` (canonicalized first).
    pub fn remove(&mut self, path: &Path) -> Option<Record> {
        let path = normalize(path);
        let at = self
            .records
            .iter()
            .position(|r| same_path(Path::new(&r.path), &path))?;
        Some(self.records.remove(at))
    }

    /// Records (or replaces) the listing data for `collection`.
    pub fn set_listed(&mut self, collection: &str, hub: ListedHub) {
        self.listed.insert(collection.to_owned(), hub);
    }

    /// Drops every `listed` hub whose collection is not in `keep`. Records
    /// are untouched (an adopted record outlives its listing until revoke
    /// and prune deal with it). Callers pass only complete listings.
    pub fn retain_listed(&mut self, keep: &BTreeSet<String>) {
        self.listed
            .retain(|collection, _| keep.contains(collection));
    }

    /// Records `path` (canonicalized) as a candidate checkout of
    /// `collection`, replacing a candidate already at that path. Never
    /// touches an adopted record and records nothing for a hub that already
    /// has an adopted checkout.
    pub fn set_candidate(
        &mut self,
        path: &Path,
        collection: &str,
        key: RepoKey,
        matched: MatchKind,
        clone_url: &str,
    ) -> CandidateOutcome {
        let path = normalize(path);
        if self.is_adopted_path(&path) {
            return CandidateOutcome::PathAdopted;
        }
        if self.adopted_for(collection).is_some() {
            return CandidateOutcome::HubAdopted;
        }
        let record = Record {
            state: RecordState::Candidate,
            path: path.to_string_lossy().into_owned(),
            collection: collection.to_owned(),
            key,
            matched,
            adopted_by: AdoptedBy::None,
            adopted_at: String::new(),
            superseded_note_shown: false,
            clone_url: clone_url.to_owned(),
            landed_oid: String::new(),
        };
        match self.record_for(&path) {
            Some(prior) if *prior == record => CandidateOutcome::Unchanged,
            _ => {
                self.upsert(record);
                CandidateOutcome::Recorded
            }
        }
    }

    /// Drops every candidate record whose path is not in `keep` (canonical
    /// path strings, compared component-wise). Adopted records stay. Returns
    /// how many were dropped.
    pub fn forget_candidates_not_in(&mut self, keep: &BTreeSet<String>) -> usize {
        let before = self.records.len();
        self.records.retain(|r| {
            r.state != RecordState::Candidate
                || keep
                    .iter()
                    .any(|k| same_path(Path::new(k), Path::new(&r.path)))
        });
        before - self.records.len()
    }

    /// Binds `record` (state `adopted`). Refuses, changing nothing, when the
    /// hub is adopted at another path or the path is adopted for another
    /// hub. Re-adopting the same path for the same hub replaces the record.
    /// A candidate at the path, and every other candidate for the hub, is
    /// dropped. Returns the record it replaced at the path, if any.
    pub fn adopt(&mut self, record: Record) -> Result<Option<Record>, AdoptError> {
        if record.state != RecordState::Adopted {
            return Err(AdoptError::Invalid("the record is not adopted".to_owned()));
        }
        // Validate through the real parser so `save` cannot refuse later.
        if let Err(e) = parse_record(&render_record(&record)) {
            return Err(AdoptError::Invalid(match e {
                CheckoutsError::Malformed(why) | CheckoutsError::Io(why) => why,
                CheckoutsError::UnknownSchema => e.to_string(),
            }));
        }
        let path = Path::new(&record.path);
        if let Some(other) = self.adopted_for(&record.collection) {
            if !same_path(Path::new(&other.path), path) {
                return Err(AdoptError::HubAlreadyAdopted {
                    path: other.path.clone(),
                });
            }
        }
        if let Some(here) = self
            .records
            .iter()
            .find(|r| same_path(Path::new(&r.path), path))
        {
            if here.state == RecordState::Adopted && here.collection != record.collection {
                return Err(AdoptError::PathAlreadyBound {
                    collection: here.collection.clone(),
                });
            }
        }
        let collection = record.collection.clone();
        let prior = self.upsert(record);
        self.records
            .retain(|r| !(r.state == RecordState::Candidate && r.collection == collection));
        Ok(prior)
    }

    /// Records the commit sync fast-forwarded `collection`'s adopted
    /// checkout to. False (nothing changed) when the hub has no adopted
    /// record or `oid` is not a 40/64 hex object id.
    pub fn set_landed(&mut self, collection: &str, oid: &str) -> bool {
        if !is_oid(oid) {
            return false;
        }
        match self
            .records
            .iter_mut()
            .find(|r| r.state == RecordState::Adopted && r.collection == collection)
        {
            Some(r) => {
                r.landed_oid = oid.to_owned();
                true
            }
            None => false,
        }
    }

    /// Crash recovery: drops adopted records whose hub has no registry
    /// entry pointing at the record's path: prune dropped the entry, `add`
    /// saved the record but not the entry, or `remove` repointed the entry
    /// but did not drop the record. Candidates stay. Returns the dropped
    /// records.
    pub fn drop_orphans(&mut self, registry: &Registry) -> Vec<Record> {
        let (orphans, kept): (Vec<Record>, Vec<Record>) = std::mem::take(&mut self.records)
            .into_iter()
            .partition(|r| {
                r.state == RecordState::Adopted
                    && !registry.entries.iter().any(|e| {
                        e.collection == r.collection
                            && same_path(Path::new(&e.path), Path::new(&r.path))
                    })
            });
        self.records = kept;
        orphans
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_sync::registry::{Entry, State};
    use chrono::{DateTime, FixedOffset};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "loam-checkouts-{tag}-{}-{}",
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
        DateTime::parse_from_rfc3339("2026-12-09T10:00:00+02:00").unwrap()
    }

    fn key(raw: &str) -> RepoKey {
        repo_key::canonicalize(raw).unwrap()
    }

    const COMMERCIAL_ID: &str = "azure-devops:dev.azure.com:3f9a";
    const ORG_ID: &str = "github:github.com:101";
    /// An Azure DevOps listing URL with its `org@` userinfo: stored, never printed.
    const ADO_URL: &str = "https://acme@dev.azure.com/acme/sales/_git/commercial";
    const ORG_URL: &str = "https://github.com/acme/org-hub.git";
    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn commercial() -> String {
        collection_name(COMMERCIAL_ID)
    }
    fn org() -> String {
        collection_name(ORG_ID)
    }

    fn adopted(path: &str, collection: &str) -> Record {
        Record {
            state: RecordState::Adopted,
            path: path.to_owned(),
            collection: collection.to_owned(),
            key: key(ADO_URL),
            matched: MatchKind::Exact,
            adopted_by: AdoptedBy::Add,
            adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
            superseded_note_shown: true,
            clone_url: ADO_URL.to_owned(),
            landed_oid: OID.to_owned(),
        }
    }

    fn candidate(path: &str, collection: &str) -> Record {
        Record {
            state: RecordState::Candidate,
            path: path.to_owned(),
            collection: collection.to_owned(),
            key: key(ORG_URL),
            matched: MatchKind::PathOnly,
            adopted_by: AdoptedBy::None,
            adopted_at: String::new(),
            superseded_note_shown: false,
            clone_url: String::new(),
            landed_oid: String::new(),
        }
    }

    fn sample(base: &str) -> Checkouts {
        let mut map = Checkouts::default();
        map.set_listed(
            &commercial(),
            ListedHub {
                key: key(ADO_URL),
                tier: Tier::Restricted,
                forge_repo_id: COMMERCIAL_ID.to_owned(),
                sources: vec!["sales".to_owned(), "delivery".to_owned()],
                clone_url: ADO_URL.to_owned(),
            },
        );
        map.set_listed(
            &org(),
            ListedHub {
                key: key(ORG_URL),
                tier: Tier::Org,
                forge_repo_id: ORG_ID.to_owned(),
                sources: vec!["acme".to_owned()],
                clone_url: ORG_URL.to_owned(),
            },
        );
        map.records = vec![
            adopted(
                &Path::new(base).join("commercial").to_string_lossy(),
                &commercial(),
            ),
            candidate(&Path::new(base).join("org-hub").to_string_lossy(), &org()),
        ];
        map
    }

    fn entry(collection_of: &str) -> Entry {
        Entry {
            sources: vec!["acme".to_owned()],
            forge_repo_id: collection_of.to_owned(),
            remote_digest: String::new(),
            tier: Tier::Org,
            path: "/x".to_owned(),
            wiki_root: "/x".to_owned(),
            collection: collection_name(collection_of),
            state: State::Live,
            pending_links: Vec::new(),
            refusals: 0,
            progress: Default::default(),
            held_oid: String::new(),
            code_links: Vec::new(),
            first_refusal_at: String::new(),
            pruning: false,
        }
    }

    #[test]
    fn map_round_trips_through_the_real_parser() {
        let s = Scratch::new("rt");
        let map = sample(&s.0.join("work").to_string_lossy());
        let path = s.0.join("hubs").join(FILE_NAME);
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        map.save(&lock, &path).unwrap();
        let back = Checkouts::load(&path).unwrap();
        assert_eq!(back, map);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"schema\":\"1\""), "{text}");
        assert!(text.contains("\"tier\":\"restricted\""), "{text}");
        assert!(text.contains("\"adopted_by\":\"add\""), "{text}");
        assert!(
            text.contains(&format!("\"landed_oid\":\"{OID}\"")),
            "{text}"
        );
        assert!(
            text.contains("\"sources\":[\"sales\",\"delivery\"]"),
            "{text}"
        );
        // The raw listing URL is stored as given, userinfo included.
        assert!(text.contains(ADO_URL), "{text}");
        // `superseded_note_shown` is optional on read, strict on type.
        let absent =
            Checkouts::parse(&text.replace(",\"superseded_note_shown\":true", "")).unwrap();
        assert!(!absent.records[0].superseded_note_shown);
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
        assert_eq!(
            Checkouts::load(&s.0.join("nope.json")).unwrap(),
            Checkouts::default()
        );
        assert_eq!(
            Checkouts::parse(r#"{"schema":"2","records":[]}"#),
            Err(CheckoutsError::UnknownSchema)
        );
        assert_eq!(
            CheckoutsError::UnknownSchema.code(),
            "hub_checkouts_schema_unknown"
        );
        assert_eq!(
            CheckoutsError::Malformed(String::new()).code(),
            "hub_checkouts_malformed"
        );
        assert!(Checkouts::parse(r#"{"schema":"1"}"#).is_ok());
    }

    #[test]
    fn parse_is_strict() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let good = sample(base).render();
        assert!(Checkouts::parse(&good).is_ok(), "{good}");
        // As rendered: the fixture joins with the platform separator, and
        // JSON escapes a backslash.
        let adopted_path = format!(
            "\"path\":\"{}\"",
            Path::new(base)
                .join("commercial")
                .to_string_lossy()
                .replace('\\', "\\\\")
        );
        let adopted_at = "\"adopted_at\":\"2026-12-09T09:00:00+02:00\"";
        let commercial_c = format!("\"collection\":\"{}\"", commercial());
        let org_listed = format!("\"{}\":{{", org());
        let landed = format!("\"landed_oid\":\"{OID}\"");
        let ado_url = format!("\"clone_url\":\"{ADO_URL}\"");
        let org_url = format!("\"clone_url\":\"{ORG_URL}\"");
        let bad = [
            good.replace("\"records\"", "\"extra\""),
            good.replace("\"tier\":\"org\"", "\"tier\":\"org\",\"x\":1"),
            good.replace("\"match\":\"exact\"", "\"match\":\"exact\",\"x\":1"),
            good.replace("\"tier\":\"org\"", "\"tier\":\"public\""),
            good.replace(&org_listed, "\"hub-xyz\":{"),
            // A listed collection must be the one its repo id names.
            good.replace(&org_listed, "\"hub-00000000\":{"),
            good.replace(ORG_ID, "github.com:101"),
            good.replace("\"sources\":[\"acme\"]", "\"sources\":[]"),
            good.replace("\"sources\":[\"acme\"]", "\"sources\":[\"acme\",\"acme\"]"),
            good.replace("\"sources\":[\"acme\"]", "\"sources\":[\"a/b\"]"),
            good.replace("\"sources\":[\"acme\"]", "\"sources\":\"acme\""),
            good.replace(&org_url, "\"clone_url\":\"\""),
            good.replace(
                &org_url,
                "\"clone_url\":\"https://u:secret@github.com/a/b\"",
            ),
            good.replace(&org_url, "\"clone_url\":\"https://github.com/a b\""),
            good.replace("\"state\":\"adopted\"", "\"state\":\"bound\""),
            good.replace("\"adopted_by\":\"add\"", "\"adopted_by\":\"\""),
            good.replace("\"adopted_by\":\"\"", "\"adopted_by\":\"add\""),
            good.replace("\"adopted_by\":\"add\"", "\"adopted_by\":\"migration\""),
            good.replace("\"match\":\"exact\"", "\"match\":\"link\""),
            good.replace(adopted_at, "\"adopted_at\":\"x\""),
            good.replace(adopted_at, "\"adopted_at\":\"2026-12-09T07:00:00Z\""),
            good.replace("\"adopted_at\":\"\"", adopted_at),
            good.replace(&adopted_path, "\"path\":\"rel/commercial\""),
            good.replace(&adopted_path, &format!("\"path\":\"{base}/../commercial\"")),
            good.replace(&commercial_c, "\"collection\":\"commercial\""),
            good.replace("\"host\":\"github.com\"", "\"host\":\"GitHub.com\""),
            good.replace(
                "\"superseded_note_shown\":true",
                "\"superseded_note_shown\":1",
            ),
            // An adopted record needs the clone URL revoke probes.
            good.replace(
                &format!("{ado_url},{landed}"),
                &format!("\"clone_url\":\"\",{landed}"),
            ),
            good.replace(&landed, "\"landed_oid\":\"abc123\""),
            good.replace(
                &landed,
                &format!("\"landed_oid\":\"{}\"", OID.to_uppercase()),
            ),
            good.replace(&landed, "\"landed_oid\":1"),
            // A candidate never carries a landed commit.
            good.replace("\"landed_oid\":\"\"", &landed),
            good.replace(",\"landed_oid\":\"\"", ""),
            "[]".to_owned(),
        ];
        for text in bad {
            assert_ne!(text, good, "a replacement did not apply");
            assert!(
                matches!(Checkouts::parse(&text), Err(CheckoutsError::Malformed(_))),
                "{text}"
            );
        }
        // A 64-hex (SHA-256) landed commit is fine.
        let sha256 = good.replace(&landed, &format!("\"landed_oid\":\"{}\"", "a".repeat(64)));
        assert!(Checkouts::parse(&sha256).is_ok());
        // One record per path; one adopted record per collection.
        let mut dup = sample(base);
        dup.records.push(candidate(
            &Path::new(&base).join("commercial").to_string_lossy(),
            &org(),
        ));
        assert!(Checkouts::parse(&dup.render()).is_err());
        let mut two = sample(base);
        two.records.push(adopted(
            &Path::new(&base).join("other").to_string_lossy(),
            &commercial(),
        ));
        assert!(Checkouts::parse(&two.render()).is_err());
    }

    #[test]
    fn a_clone_url_never_appears_in_a_rendered_message() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let good = map.render();
        // Every parse refusal of a document carrying the URL.
        let refusals = [
            good.replace("\"tier\":\"restricted\"", "\"tier\":\"x\""),
            good.replace("\"state\":\"adopted\"", "\"state\":\"x\""),
            good.replace(&format!("\"landed_oid\":\"{OID}\""), "\"landed_oid\":\"x\""),
            good.replace(ADO_URL, "https://acme:tok@dev.azure.com/acme/sales/_git/c"),
            good.replace("\"records\"", "\"extra\""),
        ];
        for text in refusals {
            let e = Checkouts::parse(&text).unwrap_err();
            for shown in [e.to_string(), format!("{e:?}")] {
                assert!(!shown.contains("acme@"), "{shown}");
                assert!(!shown.contains("tok@"), "{shown}");
            }
        }
        // Debug output of the map and its parts redacts the URL.
        let shown = format!("{map:?}");
        assert!(!shown.contains("acme@"), "{shown}");
        assert!(!shown.contains(ORG_URL), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        // Adopt refusals do not name it either.
        let other = Path::new(&base)
            .join("other")
            .to_string_lossy()
            .into_owned();
        let e = map.adopt(adopted(&other, &commercial())).unwrap_err();
        assert!(!e.to_string().contains("acme@"), "{e}");
        assert!(!format!("{e:?}").contains("acme@"), "{e:?}");
        let mut bad = adopted(&other, &org());
        bad.clone_url = "https://acme:tok@dev.azure.com/x".to_owned();
        let e = map.adopt(bad).unwrap_err();
        assert!(!e.to_string().contains("tok@"), "{e}");
    }

    #[test]
    fn save_refuses_a_map_its_parser_rejects_and_writes_nothing() {
        let s = Scratch::new("refuse");
        let base = s.0.join("work").to_string_lossy().into_owned();
        let mut map = sample(&base);
        map.records.push(adopted(
            &Path::new(&base).join("other").to_string_lossy(),
            &commercial(),
        ));
        let path = s.0.join("hubs").join(FILE_NAME);
        let lock = SyncLock::acquire(&s.0.join("hubs"), now()).unwrap();
        assert!(matches!(
            map.save(&lock, &path),
            Err(CheckoutsError::Malformed(_))
        ));
        assert!(!path.exists());
    }

    #[test]
    fn helpers_find_records_by_canonical_path_and_collection() {
        let s = Scratch::new("helpers");
        let work = s.0.join("work");
        fs::create_dir_all(work.join("commercial").join("sub")).unwrap();
        fs::create_dir_all(work.join("org-hub")).unwrap();
        let mut map = sample(&work.to_string_lossy());

        let commercial_dir = work.join("commercial");
        assert!(map.is_adopted_path(&commercial_dir));
        // A non-canonical spelling of the same directory still matches.
        assert!(map.is_adopted_path(&commercial_dir.join("sub").join("..")));
        // A subdirectory is not the checkout itself.
        assert!(!map.is_adopted_path(&commercial_dir.join("sub")));
        // A candidate is not adopted.
        assert!(!map.is_adopted_path(&work.join("org-hub")));
        assert_eq!(
            map.record_for(&work.join("org-hub")).map(|r| r.state),
            Some(RecordState::Candidate)
        );
        assert_eq!(
            map.adopted_for(&commercial()).map(|r| r.path.clone()),
            Some(commercial_dir.to_string_lossy().into_owned())
        );
        assert!(map.adopted_for(&org()).is_none());

        // Confirming the candidate replaces it in place.
        let org_path = work.join("org-hub").to_string_lossy().into_owned();
        let mut confirmed = adopted(&org_path, &org());
        confirmed.clone_url = ORG_URL.to_owned();
        let prior = map.upsert(confirmed);
        assert_eq!(prior.map(|r| r.state), Some(RecordState::Candidate));
        assert_eq!(map.records.len(), 2);
        assert!(map.is_adopted_path(&work.join("org-hub")));

        let gone = map.remove(&commercial_dir).unwrap();
        assert_eq!(gone.collection, commercial());
        assert!(map.adopted_for(&commercial()).is_none());
        assert!(map.remove(&commercial_dir).is_none());
    }

    #[test]
    fn engine_sets_split_adopted_records_from_waiting_candidates() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let adopted_set = map.adopted_map();
        assert_eq!(
            adopted_set.keys().cloned().collect::<Vec<_>>(),
            [commercial()]
        );
        assert_eq!(
            adopted_set[&commercial()].path,
            Path::new(&base)
                .join("commercial")
                .to_string_lossy()
                .into_owned()
        );
        assert_eq!(map.candidate_collections(), BTreeSet::from([org()]));
        // A stray candidate for an adopted hub is not a waiting candidate.
        map.records.push(candidate(
            &Path::new(&base).join("stray").to_string_lossy(),
            &commercial(),
        ));
        assert_eq!(map.candidate_collections(), BTreeSet::from([org()]));
        assert!(Checkouts::default().adopted_map().is_empty());
        assert!(Checkouts::default().candidate_collections().is_empty());
    }

    #[test]
    fn listed_hubs_are_set_and_retained_without_touching_records() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let mut changed = map.listed[&org()].clone();
        changed.tier = Tier::Engagement;
        map.set_listed(&org(), changed.clone());
        assert_eq!(map.listed[&org()], changed);
        map.retain_listed(&BTreeSet::from([org()]));
        assert_eq!(map.listed.keys().cloned().collect::<Vec<_>>(), [org()]);
        // The adopted record of the hub that left the listing stays.
        assert!(map.adopted_for(&commercial()).is_some());
        assert_eq!(map.records.len(), 2);
        map.retain_listed(&BTreeSet::new());
        assert!(map.listed.is_empty());
    }

    #[test]
    fn candidates_are_recorded_and_forgotten_but_never_displace_an_adoption() {
        let s = Scratch::new("cand");
        let work = s.0.join("work");
        for d in ["commercial", "org-hub", "second", "third"] {
            fs::create_dir_all(work.join(d)).unwrap();
        }
        let mut map = sample(&work.to_string_lossy());
        let org_dir = work.join("org-hub");

        // The same candidate again: unchanged.
        assert_eq!(
            map.set_candidate(&org_dir, &org(), key(ORG_URL), MatchKind::PathOnly, ""),
            CandidateOutcome::Unchanged
        );
        // A changed match at the same path replaces it in place.
        assert_eq!(
            map.set_candidate(&org_dir, &org(), key(ORG_URL), MatchKind::Exact, ORG_URL),
            CandidateOutcome::Recorded
        );
        assert_eq!(map.records.len(), 2);
        let r = map.record_for(&org_dir).unwrap();
        assert_eq!(
            (r.matched, r.clone_url.as_str()),
            (MatchKind::Exact, ORG_URL)
        );
        // Paths are stored canonically.
        let second = work.join("second");
        assert_eq!(
            map.set_candidate(
                &second.join("..").join("second"),
                &org(),
                key(ORG_URL),
                MatchKind::Exact,
                ORG_URL
            ),
            CandidateOutcome::Recorded
        );
        assert_eq!(
            map.record_for(&second).unwrap().path,
            crate::hub_sync::clones::canonical_path(&second)
        );
        // An adopted path is never turned back into a candidate.
        let commercial_dir = work.join("commercial");
        assert_eq!(
            map.set_candidate(&commercial_dir, &org(), key(ORG_URL), MatchKind::Exact, ""),
            CandidateOutcome::PathAdopted
        );
        assert!(map.is_adopted_path(&commercial_dir));
        // A hub adopted elsewhere gets no candidate.
        assert_eq!(
            map.set_candidate(
                &work.join("third"),
                &commercial(),
                key(ADO_URL),
                MatchKind::Exact,
                ADO_URL
            ),
            CandidateOutcome::HubAdopted
        );
        assert!(map.record_for(&work.join("third")).is_none());

        // Forget every candidate not still matching; adopted records stay.
        let keep = BTreeSet::from([crate::hub_sync::clones::canonical_path(&second)]);
        assert_eq!(map.forget_candidates_not_in(&keep), 1);
        assert!(map.record_for(&org_dir).is_none());
        assert!(map.record_for(&second).is_some());
        assert!(map.is_adopted_path(&commercial_dir));
        assert_eq!(map.forget_candidates_not_in(&BTreeSet::new()), 1);
        assert_eq!(map.records.len(), 1);
        assert!(map.is_adopted_path(&commercial_dir));
    }

    #[test]
    fn adopt_refuses_a_second_binding_and_clears_the_hubs_candidates() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let before = map.clone();

        // The hub is adopted at another path.
        let e = map
            .adopt(adopted(
                &Path::new(&base).join("elsewhere").to_string_lossy(),
                &commercial(),
            ))
            .unwrap_err();
        assert_eq!(e.code(), "checkout_hub_already_adopted");
        assert_eq!(
            e,
            AdoptError::HubAlreadyAdopted {
                path: Path::new(&base)
                    .join("commercial")
                    .to_string_lossy()
                    .into_owned()
            }
        );
        // The path is adopted for another hub.
        let mut other = adopted(
            &Path::new(&base).join("commercial").to_string_lossy(),
            &org(),
        );
        other.clone_url = ORG_URL.to_owned();
        let e = map.adopt(other).unwrap_err();
        assert_eq!(e.code(), "checkout_already_bound");
        // Not an adopted record, or one its parser rejects.
        let e = map
            .adopt(candidate(
                &Path::new(&base).join("x").to_string_lossy(),
                &org(),
            ))
            .unwrap_err();
        assert_eq!(e.code(), "hub_checkouts_malformed");
        let mut no_url = adopted(&Path::new(&base).join("x").to_string_lossy(), &org());
        no_url.clone_url.clear();
        assert!(matches!(map.adopt(no_url), Err(AdoptError::Invalid(_))));
        assert_eq!(map, before, "a refused adopt changes nothing");

        // Adopting a second checkout path of the org hub: its candidates go.
        map.records.push(candidate(
            &Path::new(&base).join("org-two").to_string_lossy(),
            &org(),
        ));
        let mut ok = adopted(&Path::new(&base).join("org-hub").to_string_lossy(), &org());
        ok.clone_url = ORG_URL.to_owned();
        ok.landed_oid.clear();
        let prior = map.adopt(ok.clone()).unwrap();
        assert_eq!(prior.map(|r| r.state), Some(RecordState::Candidate));
        assert_eq!(map.adopted_for(&org()), Some(&ok));
        assert!(map.candidate_collections().is_empty());
        assert_eq!(map.records.len(), 2);
        // Re-adopting the same path for the same hub replaces the record.
        let mut again = ok.clone();
        again.superseded_note_shown = false;
        assert_eq!(map.adopt(again.clone()).unwrap(), Some(ok));
        assert_eq!(map.adopted_for(&org()), Some(&again));
        // The result always saves.
        assert!(Checkouts::parse(&map.render()).is_ok());
    }

    #[test]
    fn landed_commits_are_recorded_only_for_adopted_hubs() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let next = "fedcba9876543210fedcba9876543210fedcba98";
        assert!(map.set_landed(&commercial(), next));
        assert_eq!(map.adopted_for(&commercial()).unwrap().landed_oid, next);
        // A candidate-only hub, an unknown hub and a bad oid change nothing.
        let before = map.clone();
        assert!(!map.set_landed(&org(), next));
        assert!(!map.set_landed("hub-00000000", next));
        assert!(!map.set_landed(&commercial(), "HEAD"));
        assert!(!map.set_landed(&commercial(), &next.to_uppercase()));
        assert_eq!(map, before);
        assert!(map.set_landed(&commercial(), &"b".repeat(64)));
        assert!(Checkouts::parse(&map.render()).is_ok());
    }

    #[test]
    fn orphaned_adopted_records_are_dropped_against_the_registry() {
        let base = if cfg!(windows) { "C:/w" } else { "/w" };
        let mut map = sample(base);
        let mut registry = Registry::default();
        registry.entries.push(entry(COMMERCIAL_ID));
        // The hub's entry points elsewhere (`add` saved the record, then
        // stopped before the entry; or `remove` repointed the entry, then
        // stopped before the record): the record goes.
        let mut stale = map.clone();
        assert_eq!(stale.drop_orphans(&registry).len(), 1);
        assert_eq!(stale.records.len(), 1);
        // Every adopted record has its entry at its path: nothing dropped.
        registry.entries[0].path = Path::new(&base)
            .join("commercial")
            .to_string_lossy()
            .into_owned();
        assert!(map.drop_orphans(&registry).is_empty());
        assert_eq!(map.records.len(), 2);
        // Prune dropped the entry and stopped: the record goes, the
        // unrelated candidate stays.
        registry.entries.clear();
        let dropped = map.drop_orphans(&registry);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].collection, commercial());
        assert_eq!(map.records.len(), 1);
        assert_eq!(map.records[0].state, RecordState::Candidate);
        assert!(map.drop_orphans(&registry).is_empty());
    }
}
