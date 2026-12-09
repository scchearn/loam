//! The machine-local hub checkout map (`<configRoot>/hubs/hub-checkouts.json`):
//! which listed hub repos this machine knows the canonical key of, and which
//! of the user's own working copies are candidates for, or adopted as, a
//! hub's checkout.
//!
//! `listed` holds every listed hub's canonical repo key and tier, keyed by
//! collection; sync rewrites it. Records are `candidate` (detected,
//! unconfirmed) or `adopted` (only `hub checkout add` creates one). One record
//! per path; at most one adopted record per collection. `registry.json` keeps
//! its schema and key set: an entry's `path` simply points at the checkout.
//!
//! Writes are read-modify-write under the sync lock, through temp file +
//! rename; reads are lock-free and treat a missing file as an empty map.
use crate::hub_check::Tier;
use crate::hub_sync::clones::is_within;
use crate::hub_sync::config::normalize;
use crate::hub_sync::registry::{is_collection_shape, SyncLock};
use crate::hub_sync::repo_key::{self, RepoKey};
use crate::json::{self, Value};
use std::collections::BTreeMap;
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

// ---------------------------------------------------------------------------
// Map types
// ---------------------------------------------------------------------------

/// A listed hub's canonical repo key and tier, as the last sync saw them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedHub {
    pub key: RepoKey,
    pub tier: Tier,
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

#[derive(Clone, Debug, PartialEq, Eq)]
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
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Checkouts {
    /// Collection → listed hub key and tier (rewritten by each sync).
    pub listed: BTreeMap<String, ListedHub>,
    pub records: Vec<Record>,
}

const ROOT_KEYS: [&str; 3] = ["schema", "listed", "records"];
const LISTED_KEYS: [&str; 2] = ["key", "tier"];
const KEY_KEYS: [&str; 2] = ["host", "path"];
const RECORD_KEYS: [&str; 8] = [
    "state",
    "path",
    "collection",
    "key",
    "match",
    "adopted_by",
    "adopted_at",
    "superseded_note_shown",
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
    match state {
        RecordState::Adopted if adopted_by != AdoptedBy::Add || adopted_at.is_empty() => {
            return Err(malformed(
                "an adopted record needs `adopted_by: add` and `adopted_at`",
            ));
        }
        RecordState::Candidate if adopted_by != AdoptedBy::None || !adopted_at.is_empty() => {
            return Err(malformed(
                "a candidate record has empty `adopted_by` and `adopted_at`",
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
    ])
}

/// Component-wise path equality (case-insensitive on Windows and macOS).
fn same_path(a: &Path, b: &Path) -> bool {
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
                    if !is_collection_shape(collection) {
                        return Err(malformed("a `listed` key must be `hub-<8hex>`"));
                    }
                    keys(hub, &LISTED_KEYS, "a listed hub")?;
                    let key = parse_key(hub.get("key"))?;
                    let tier = parse_tier(&string(hub, "tier")?)
                        .ok_or_else(|| malformed("listed `tier` is unknown"))?;
                    if listed
                        .insert(collection.clone(), ListedHub { key, tier })
                        .is_some()
                    {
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
        let s = |v: &str| Value::String(v.to_owned());
        let listed = self
            .listed
            .iter()
            .map(|(collection, hub)| {
                (
                    collection.clone(),
                    Value::Object(vec![
                        ("key".to_owned(), render_key(&hub.key)),
                        ("tier".to_owned(), s(hub.tier.name())),
                    ]),
                )
            })
            .collect();
        Value::Object(vec![
            ("schema".to_owned(), s(SCHEMA)),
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

    /// Inserts `record`, replacing any record at the same path; returns the
    /// replaced one.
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
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn adopted(path: &str, collection: &str) -> Record {
        Record {
            state: RecordState::Adopted,
            path: path.to_owned(),
            collection: collection.to_owned(),
            key: key("https://github.com/acme/commercial"),
            matched: MatchKind::Exact,
            adopted_by: AdoptedBy::Add,
            adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
            superseded_note_shown: true,
        }
    }

    fn candidate(path: &str, collection: &str) -> Record {
        Record {
            state: RecordState::Candidate,
            path: path.to_owned(),
            collection: collection.to_owned(),
            key: key("https://github.com/acme/org-hub"),
            matched: MatchKind::PathOnly,
            adopted_by: AdoptedBy::None,
            adopted_at: String::new(),
            superseded_note_shown: false,
        }
    }

    fn sample(base: &str) -> Checkouts {
        let mut map = Checkouts::default();
        map.listed.insert(
            "hub-1a2b3c4d".to_owned(),
            ListedHub {
                key: key("https://github.com/acme/commercial"),
                tier: Tier::Restricted,
            },
        );
        map.listed.insert(
            "hub-0123abcd".to_owned(),
            ListedHub {
                key: key("https://github.com/acme/org-hub"),
                tier: Tier::Org,
            },
        );
        map.records = vec![
            adopted(&format!("{base}/commercial"), "hub-1a2b3c4d"),
            candidate(&format!("{base}/org-hub"), "hub-0123abcd"),
        ];
        map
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
        let adopted_path = format!("\"path\":\"{base}/commercial\"");
        let bad = [
            good.replace("\"records\"", "\"extra\""),
            good.replace("\"tier\":\"org\"", "\"tier\":\"org\",\"x\":1"),
            good.replace("\"match\":\"exact\"", "\"match\":\"exact\",\"x\":1"),
            good.replace("\"tier\":\"org\"", "\"tier\":\"public\""),
            good.replace("\"hub-0123abcd\":{", "\"hub-xyz\":{"),
            good.replace("\"state\":\"adopted\"", "\"state\":\"bound\""),
            good.replace("\"adopted_by\":\"add\"", "\"adopted_by\":\"\""),
            good.replace("\"adopted_by\":\"\"", "\"adopted_by\":\"add\""),
            good.replace("\"adopted_by\":\"add\"", "\"adopted_by\":\"migration\""),
            good.replace("\"match\":\"exact\"", "\"match\":\"link\""),
            good.replace(
                "\"adopted_at\":\"2026-12-09T09:00:00+02:00\"",
                "\"adopted_at\":\"x\"",
            ),
            good.replace(
                "\"adopted_at\":\"2026-12-09T09:00:00+02:00\"",
                "\"adopted_at\":\"2026-12-09T07:00:00Z\"",
            ),
            good.replace(
                "\"adopted_at\":\"\"",
                "\"adopted_at\":\"2026-12-09T09:00:00+02:00\"",
            ),
            good.replace(&adopted_path, "\"path\":\"rel/commercial\""),
            good.replace(&adopted_path, &format!("\"path\":\"{base}/../commercial\"")),
            good.replace(
                "\"collection\":\"hub-1a2b3c4d\"",
                "\"collection\":\"commercial\"",
            ),
            good.replace("\"host\":\"github.com\"", "\"host\":\"GitHub.com\""),
            good.replace(
                "\"superseded_note_shown\":true",
                "\"superseded_note_shown\":1",
            ),
            "[]".to_owned(),
        ];
        for text in bad {
            assert!(
                matches!(Checkouts::parse(&text), Err(CheckoutsError::Malformed(_))),
                "{text}"
            );
        }
        // One record per path; one adopted record per collection.
        let mut dup = sample(base);
        dup.records
            .push(candidate(&format!("{base}/commercial"), "hub-0123abcd"));
        assert!(Checkouts::parse(&dup.render()).is_err());
        let mut two = sample(base);
        two.records
            .push(adopted(&format!("{base}/other"), "hub-1a2b3c4d"));
        assert!(Checkouts::parse(&two.render()).is_err());
    }

    #[test]
    fn save_refuses_a_map_its_parser_rejects_and_writes_nothing() {
        let s = Scratch::new("refuse");
        let base = s.0.join("work").to_string_lossy().into_owned();
        let mut map = sample(&base);
        map.records
            .push(adopted(&format!("{base}/other"), "hub-1a2b3c4d"));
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

        let commercial = work.join("commercial");
        assert!(map.is_adopted_path(&commercial));
        // A non-canonical spelling of the same directory still matches.
        assert!(map.is_adopted_path(&commercial.join("sub").join("..")));
        // A subdirectory is not the checkout itself.
        assert!(!map.is_adopted_path(&commercial.join("sub")));
        // A candidate is not adopted.
        assert!(!map.is_adopted_path(&work.join("org-hub")));
        assert_eq!(
            map.record_for(&work.join("org-hub")).map(|r| r.state),
            Some(RecordState::Candidate)
        );
        assert_eq!(
            map.adopted_for("hub-1a2b3c4d").map(|r| r.path.clone()),
            Some(commercial.to_string_lossy().into_owned())
        );
        assert!(map.adopted_for("hub-0123abcd").is_none());

        // Confirming the candidate replaces it in place.
        let org = work.join("org-hub").to_string_lossy().into_owned();
        let prior = map.upsert(adopted(&org, "hub-0123abcd"));
        assert_eq!(prior.map(|r| r.state), Some(RecordState::Candidate));
        assert_eq!(map.records.len(), 2);
        assert!(map.is_adopted_path(&work.join("org-hub")));

        let gone = map.remove(&commercial).unwrap();
        assert_eq!(gone.collection, "hub-1a2b3c4d");
        assert!(map.adopted_for("hub-1a2b3c4d").is_none());
        assert!(map.remove(&commercial).is_none());
    }
}
