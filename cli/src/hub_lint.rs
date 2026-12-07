//! `hub` lint domain (HUB001-HUB009): the gate a hub runs before it accepts
//! promoted memory. It runs only under `--only hub`, so default lint output
//! stays unchanged.
//!
//! The provenance stamp grammar lives here too (`parse_provenance`): a flat
//! `provenance:` list in front matter, one entry appended per promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::json::{self, Value};
use crate::lint::{Finding, Severity};
use crate::markers::{self, Kind};
use crate::seal::record::{self, RecordKind};
use crate::state;

type Rule = (&'static str, &'static str, &'static str);

const R_MISSING: Rule = (
    "HUB001",
    "hub-stamp-missing",
    "Hub page has no provenance stamp",
);
const R_MALFORMED: Rule = (
    "HUB002",
    "hub-stamp-malformed",
    "Hub page has a malformed provenance stamp",
);
const R_CHECKPOINT: Rule = (
    "HUB003",
    "hub-checkpoint-present",
    "Checkpoints never belong in a hub",
);
const R_DUPLICATE: Rule = (
    "HUB004",
    "hub-duplicate-subject",
    "Another hub page covers the same subject",
);
const R_ORPHAN: Rule = (
    "HUB005",
    "hub-seal-orphaned",
    "Seal record or capture outlived its page",
);
const R_TEXT_GONE: Rule = (
    "HUB006",
    "hub-sealed-text-retained",
    "Seal record or capture still carries text its page no longer holds",
);
const R_HIDDEN: Rule = (
    "HUB007",
    "hub-hidden-content",
    "Page carries hidden or encoded content",
);
const R_UNINDEXED: Rule = (
    "HUB008",
    "hub-page-unindexed",
    "Wiki page is missing from index.md",
);
const R_LOCAL_PATH: Rule = (
    "HUB009",
    "hub-local-path",
    "Page carries a local home-directory path",
);

const SCOPE_DIRS: [&str; 4] = ["topics", "entities", "concepts", "analyses"];
const EXEMPT_NAMES: [&str; 4] = ["index.md", "log.md", "SCHEMA.md", "_index.md"];
const DEFAULT_STOP_WORDS: [&str; 10] = [
    "a", "an", "the", "of", "and", "for", "to", "in", "on", "with",
];

// ---------------------------------------------------------------------------
// Provenance stamp grammar
// ---------------------------------------------------------------------------

/// One promotion or amend record from a page's `provenance:` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub origin: String,
    pub revision: String,
    pub actor: String,
    /// Canonical `YYYY-MM-DD HH:MM ±HH:MM`.
    pub promoted_at: String,
    pub trust_tier_at_promotion: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StampError {
    /// No front matter, no `provenance` key, or an empty list.
    Missing,
    Malformed(String),
}

const STAMP_KEYS: [&str; 5] = [
    "origin",
    "revision",
    "actor",
    "promoted_at",
    "trust_tier_at_promotion",
];

fn is_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn plain_segment(value: &str) -> bool {
    !value.is_empty()
        && !value.bytes().all(|byte| byte == b'.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_origin(origin: &str) -> bool {
    if origin == "legacy" || origin == "hub" {
        return true;
    }
    if !origin.contains('/') {
        return origin.split_once(':').is_some_and(|(tier, digest)| {
            matches!(tier, "engagement" | "restricted" | "client-shared") && is_hex(digest, &[12])
        });
    }
    // `<host>[:port]/<group>[/<subgroup>...]/<repo>`.
    let parts: Vec<&str> = origin.split('/').collect();
    if parts.len() < 3 {
        return false;
    }
    let (host, port) = match parts[0].split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (parts[0], None),
    };
    host.contains('.')
        && plain_segment(host)
        && port.is_none_or(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        && parts[1..].iter().all(|part| plain_segment(part))
}

fn valid_revision(revision: &str) -> bool {
    match revision.strip_prefix("uncommitted:") {
        Some(digest) => is_hex(digest, &[64]),
        None => is_hex(revision, &[40, 64]),
    }
}

fn valid_actor(actor: &str) -> bool {
    !actor.is_empty()
        && !actor.contains('@')
        && !actor.chars().any(char::is_whitespace)
        && actor.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'[' | b']')
        })
}

/// Accepts `±HH:MM` and the unambiguous `±HHMM`, returning the canonical form.
fn normalize_stamp(value: &str) -> Option<String> {
    let mut text = value.to_owned();
    if value.is_ascii() && value.len() == 22 {
        let (head, tail) = value.split_at(17);
        if matches!(tail.as_bytes()[0], b'+' | b'-')
            && tail[1..].bytes().all(|b| b.is_ascii_digit())
        {
            text = format!("{head}{}:{}", &tail[..3], &tail[3..]);
        }
    }
    record::valid_timestamp(&text).then_some(text)
}

/// A YAML scalar: quotes must pair up, and an unquoted ` #` starts a comment.
fn clean_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(quote) = raw.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let end = raw[1..].find(quote)? + 1;
        let after = raw[end + 1..].trim();
        if !(after.is_empty() || after.starts_with('#')) {
            return None;
        }
        return Some(raw[1..end].to_owned());
    }
    let body = raw.split(" #").next().unwrap_or(raw).trim();
    if body.ends_with('"') || body.ends_with('\'') {
        return None;
    }
    Some(body.to_owned())
}

fn build_stamp(fields: &[(String, String)]) -> Result<Stamp, String> {
    let mut seen = BTreeSet::new();
    for (key, _) in fields {
        if !STAMP_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown stamp field {key:?}"));
        }
        if !seen.insert(key.as_str()) {
            return Err(format!("duplicate stamp field {key:?}"));
        }
    }
    let get = |name: &str| -> Result<&str, String> {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("stamp is missing {name}"))
    };
    let origin = get("origin")?;
    if !valid_origin(origin) {
        return Err(format!("origin {origin:?} is not a recognised origin"));
    }
    let revision = get("revision")?;
    if !valid_revision(revision) {
        return Err(format!("revision {revision:?} is not a commit id"));
    }
    let actor = get("actor")?;
    if !valid_actor(actor) {
        return Err(format!(
            "actor {actor:?} must be a login or instance id, never an email"
        ));
    }
    let promoted = get("promoted_at")?;
    let promoted_at = normalize_stamp(promoted)
        .ok_or_else(|| format!("promoted_at {promoted:?} is not 'YYYY-MM-DD HH:MM ±HH:MM'"))?;
    let tier = get("trust_tier_at_promotion")?;
    if !matches!(tier, "asserted" | "verified" | "derived") {
        return Err(format!(
            "trust_tier_at_promotion {tier:?} is not asserted, verified or derived"
        ));
    }
    Ok(Stamp {
        origin: origin.to_owned(),
        revision: revision.to_owned(),
        actor: actor.to_owned(),
        promoted_at,
        trust_tier_at_promotion: tier.to_owned(),
    })
}

fn split_pair(text: &str) -> Option<(String, String)> {
    let (key, value) = text.split_once(':')?;
    Some((key.trim().to_owned(), clean_value(value)?))
}

/// Parses the `provenance:` list out of a page's front matter. Entries are
/// block mappings (`- origin: ...` plus indented keys) or flow mappings
/// (`- {origin: ..., revision: ...}`).
pub(crate) fn parse_provenance(content: &str) -> Result<Vec<Stamp>, StampError> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut lines = content.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err(StampError::Missing);
    }
    let mut front = Vec::new();
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        front.push(line);
    }
    let Some(start) = front
        .iter()
        .position(|line| line.starts_with("provenance:") || line.trim_end() == "provenance:")
    else {
        return Err(StampError::Missing);
    };
    let inline = front[start]["provenance:".len()..].trim();
    if inline == "[]" {
        return Err(StampError::Missing);
    }
    if !inline.is_empty() && !inline.starts_with('#') {
        return Err(StampError::Malformed(
            "provenance must be a list of entries".to_owned(),
        ));
    }
    let mut entries: Vec<Vec<(String, String)>> = Vec::new();
    for line in &front[start + 1..] {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented && !trimmed.starts_with("- ") && trimmed != "-" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let rest = rest.trim();
            let mut fields = Vec::new();
            if let Some(flow) = rest.strip_prefix('{') {
                let closed = flow.rfind('}').filter(|end| {
                    let after = flow[end + 1..].trim();
                    after.is_empty() || after.starts_with('#')
                });
                let Some(flow) = closed.map(|end| &flow[..end]) else {
                    return Err(StampError::Malformed("unterminated flow entry".to_owned()));
                };
                for part in flow.split(',').filter(|part| !part.trim().is_empty()) {
                    match split_pair(part) {
                        Some(pair) => fields.push(pair),
                        None => {
                            return Err(StampError::Malformed(format!("bad stamp field {part:?}")))
                        }
                    }
                }
            } else if !rest.is_empty() && !rest.starts_with('#') {
                match split_pair(rest) {
                    Some(pair) => fields.push(pair),
                    None => return Err(StampError::Malformed(format!("bad stamp field {rest:?}"))),
                }
            }
            entries.push(fields);
        } else {
            let Some(current) = entries.last_mut() else {
                return Err(StampError::Malformed(
                    "stamp field outside a list entry".to_owned(),
                ));
            };
            match split_pair(trimmed) {
                Some(pair) => current.push(pair),
                None => {
                    return Err(StampError::Malformed(format!(
                        "bad stamp field {trimmed:?}"
                    )))
                }
            }
        }
    }
    if entries.is_empty() {
        return Err(StampError::Missing);
    }
    entries
        .iter()
        .map(|fields| build_stamp(fields).map_err(StampError::Malformed))
        .collect()
}

/// Renders stamps in the block form `parse_provenance` reads back.
#[cfg(test)]
pub(crate) fn render_provenance(stamps: &[Stamp]) -> String {
    let mut out = String::from("provenance:\n");
    for stamp in stamps {
        out.push_str(&format!(
            "  - origin: {}\n    revision: {}\n    actor: {}\n    promoted_at: {}\n    trust_tier_at_promotion: {}\n",
            stamp.origin, stamp.revision, stamp.actor, stamp.promoted_at, stamp.trust_tier_at_promotion
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Lint
// ---------------------------------------------------------------------------

struct Page {
    /// Wiki-relative, forward slashes (`topics/alpha.md`).
    rel: String,
    content: String,
}

/// Findings plus the other paths whose change keeps each one under
/// `--changed-from` (a deleted page keeps its records' findings, and so on).
struct Sink {
    hits: Vec<(Finding, Vec<String>)>,
}

impl Sink {
    fn add(&mut self, found: Finding) {
        self.hits.push((found, Vec::new()));
    }

    fn add_related(&mut self, found: Finding, related: Vec<String>) {
        self.hits.push((found, related));
    }
}

#[derive(Default)]
struct Tree {
    files: Vec<PathBuf>,
    links: Vec<PathBuf>,
}

/// Never follows a symlink: a link is recorded, not entered or read.
fn walk(dir: &Path, tree: &mut Tree) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_symlink() => tree.links.push(path),
            Ok(kind) if kind.is_dir() => walk(&path, tree),
            Ok(_) => tree.files.push(path),
            Err(_) => {}
        }
    }
}

fn rel_of(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn in_scope(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or("");
    rel.ends_with(".md")
        && rel.contains('/')
        && SCOPE_DIRS.contains(&first)
        && !EXEMPT_NAMES.contains(&file_name(rel))
}

fn finding(rule: Rule, file: &str, detail: String) -> Finding {
    let mut found = Finding::file(rule.0, rule.1, Severity::Error, file, rule.2);
    found.detail = detail;
    found
}

/// Runs the hub gate. With `changed`, a finding survives only if its file, or
/// a file its consequence rests on, is in the changed set.
pub(crate) fn findings(
    workspace: &Path,
    changed: Option<&BTreeSet<String>>,
    out: &mut Vec<Finding>,
) {
    let Some(wiki) = state::resolve_wiki_root(workspace) else {
        return;
    };
    let root = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let prefix = rel_of(&root, &wiki);
    let show = |rel: &str| {
        if prefix.is_empty() || prefix == "." {
            rel.to_owned()
        } else {
            format!("{prefix}/{rel}")
        }
    };

    let mut sink = Sink { hits: Vec::new() };
    let mut tree = Tree::default();
    walk(&wiki, &mut tree);

    for link in &tree.links {
        sink.add(finding(
            R_HIDDEN,
            &show(&rel_of(&wiki, link)),
            "symlink under the wiki".to_owned(),
        ));
    }

    let mut pages = Vec::new();
    for path in &tree.files {
        let rel = rel_of(&wiki, path);
        if rel.starts_with(".seals/") || !rel.ends_with(".md") {
            continue;
        }
        match fs::read(path).map(String::from_utf8) {
            Ok(Ok(content)) => pages.push(Page { rel, content }),
            _ => sink.add(finding(
                R_MALFORMED,
                &show(&rel),
                "page is unreadable or not valid UTF-8".to_owned(),
            )),
        }
    }

    // HUB003: any committable file under checkpoints/. Git-ignored checkpoints
    // are per-clone session state (the skeleton ignores them), so a working
    // clone stays clean; a fresh CI checkout never has ignored files anyway.
    let checkpoints: Vec<String> = tree
        .files
        .iter()
        .map(|path| rel_of(&wiki, path))
        .filter(|rel| rel.starts_with("checkpoints/"))
        .collect();
    let ignored = git_ignored(&wiki, &checkpoints);
    for rel in checkpoints.iter().filter(|rel| !ignored.contains(*rel)) {
        sink.add(finding(R_CHECKPOINT, &show(rel), String::new()));
    }

    // HUB001 / HUB002.
    for page in pages.iter().filter(|page| in_scope(&page.rel)) {
        match parse_provenance(&page.content) {
            Ok(_) => {}
            Err(StampError::Missing) => {
                sink.add(finding(R_MISSING, &show(&page.rel), String::new()))
            }
            Err(StampError::Malformed(why)) => {
                sink.add(finding(R_MALFORMED, &show(&page.rel), why))
            }
        }
    }

    duplicates(&root, &wiki, &pages, &show, &mut sink);
    hidden(&pages, &show, &mut sink);
    local_path(&pages, &show, &mut sink);
    unindexed(&wiki, &pages, &show, &mut sink);
    seals(&wiki, &pages, &show, &mut sink);

    for (found, related) in sink.hits {
        let keep = changed.is_none_or(|set| {
            set.contains(&found.file)
                || related.iter().any(|path| match path.strip_suffix('/') {
                    // A trailing slash is a prefix: any changed path below it.
                    Some(_) => set.iter().any(|changed| changed.starts_with(path.as_str())),
                    None => set.contains(path),
                })
        });
        if keep {
            out.push(found);
        }
    }
}

// -- HUB004 -----------------------------------------------------------------

/// Stop words from `.loam-hub.json`. A config that exists but cannot be read
/// as intended is an error, never a silent fall back to the defaults.
fn stop_words(root: &Path, wiki: &Path, sink: &mut Sink) -> BTreeSet<String> {
    let defaults = || {
        DEFAULT_STOP_WORDS
            .iter()
            .map(|word| (*word).to_owned())
            .collect()
    };
    for base in [root, wiki] {
        let path = base.join(".loam-hub.json");
        if !path.is_file() {
            continue;
        }
        let shown = rel_of(root, &path);
        let parsed = fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|text| json::parse(&text));
        let words = parsed.and_then(|value| match value.get("stop_words") {
            None => Ok(None),
            Some(list) => list
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().map(str::to_lowercase))
                        .collect::<Option<BTreeSet<String>>>()
                })
                .map(Some)
                .ok_or_else(|| "stop_words must be an array of strings".to_owned()),
        });
        return match words {
            Ok(Some(words)) => words,
            Ok(None) => defaults(),
            Err(why) => {
                sink.add(finding(
                    R_DUPLICATE,
                    &shown,
                    format!("invalid .loam-hub.json: {why}"),
                ));
                defaults()
            }
        };
    }
    defaults()
}

fn normalize_subject(text: &str, stops: &BTreeSet<String>) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !stops.contains(*word))
        .collect::<Vec<_>>()
        .join("-")
}

fn front_title(content: &str) -> Option<String> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut lines = content.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        if let Some(value) = line.strip_prefix("title:") {
            return clean_value(value).filter(|value| !value.is_empty());
        }
    }
    None
}

fn duplicates(
    root: &Path,
    wiki: &Path,
    pages: &[Page],
    show: &impl Fn(&str) -> String,
    sink: &mut Sink,
) {
    let stops = stop_words(root, wiki, sink);
    let allow: BTreeSet<String> = [root, wiki]
        .iter()
        .find_map(|base| fs::read_to_string(base.join(".loam-hub-dedup-allow")).ok())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.trim_end_matches(".md").to_owned())
        .collect();

    let mut groups: BTreeMap<(&str, String), Vec<&Page>> = BTreeMap::new();
    for page in pages.iter().filter(|page| in_scope(&page.rel)) {
        let stem = file_name(&page.rel).trim_end_matches(".md");
        let slug = normalize_subject(stem, &stops);
        if !slug.is_empty() {
            groups.entry(("slug", slug)).or_default().push(page);
        }
        if let Some(title) = front_title(&page.content) {
            let key = normalize_subject(&title, &stops);
            if !key.is_empty() {
                groups.entry(("title", key)).or_default().push(page);
            }
        }
    }
    let mut reported: BTreeSet<(String, String)> = BTreeSet::new();
    for ((kind, key), members) in &groups {
        if members.len() < 2 || allow.contains(key) {
            continue;
        }
        for page in members {
            let path = page.rel.trim_end_matches(".md");
            if allow.contains(path) || !reported.insert((page.rel.clone(), (*kind).to_owned())) {
                continue;
            }
            let others: Vec<&str> = members
                .iter()
                .filter(|other| other.rel != page.rel)
                .map(|other| other.rel.as_str())
                .collect();
            sink.add(
                finding(
                    R_DUPLICATE,
                    &show(&page.rel),
                    format!("{kind} collision on {key:?} with {}", others.join(", ")),
                )
                .with_target(key),
            );
        }
    }
}

// -- HUB007 -----------------------------------------------------------------

/// Bidirectional controls and zero-width space/non-joiner. U+200D (ZWJ) and
/// U+200E/U+200F (directional marks) are left alone: emoji sequences and
/// right-to-left prose use them legitimately.
fn is_hidden_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'
            | '\u{200C}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{061C}'
            | '\u{FEFF}'
    )
}

/// 128+ contiguous base64 characters with all of upper, lower and digit, which
/// rules out hex digests and long lowercase paths.
fn has_base64_run(text: &str) -> bool {
    let (mut run, mut upper, mut lower, mut digit) = (0usize, false, false, false);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=') {
            run += 1;
            upper |= byte.is_ascii_uppercase();
            lower |= byte.is_ascii_lowercase();
            digit |= byte.is_ascii_digit();
            if run >= 128 && upper && lower && digit {
                return true;
            }
        } else {
            run = 0;
            upper = false;
            lower = false;
            digit = false;
        }
    }
    false
}

/// `data:<mime>;base64,` as one contiguous token.
fn has_data_uri(text: &str) -> bool {
    let mut rest = text;
    let mut offset = 0;
    while let Some(at) = rest.find("data:") {
        let start = offset + at;
        let boundary = start == 0
            || !text[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let token: String = text[start + 5..]
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '"' | '\'' | '>' | ']'))
            .collect();
        let (mime, params) = token.split_once(';').unwrap_or((token.as_str(), ""));
        let mime_ok = mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'/' | b'-'));
        if boundary && mime_ok && (params.starts_with("base64,") || params.contains(";base64,")) {
            return true;
        }
        offset = start + 5;
        rest = &text[offset..];
    }
    false
}

/// True if `body` has an HTML comment that is not a marker `markers::scan`
/// accepts or the exact memory-map pair. Comments inside code are ignored.
fn foreign_comment(body: &str) -> bool {
    let scan = markers::scan(body);
    let allowed: Vec<std::ops::Range<usize>> = scan
        .markers
        .iter()
        .filter(|marker| matches!(marker.kind, Kind::Seal | Kind::Class))
        .flat_map(|marker| [marker.opener.clone(), marker.closer.clone()])
        .collect();
    let leading_front_matter = body.starts_with("---");
    let code: Vec<std::ops::Range<usize>> = crate::markdown::excluded_ranges(body)
        .into_iter()
        .filter(|range| !(leading_front_matter && range.start == 0))
        .collect();
    let mut from = 0;
    while let Some(at) = body[from..].find("<!--") {
        let start = from + at;
        let line_start = body[..start].rfind('\n').map_or(0, |n| n + 1);
        let inline_code = body[line_start..start].matches('`').count() % 2 == 1;
        let end = body[start + 4..].find("-->").map(|n| start + 4 + n + 3);
        if code.iter().any(|range| range.contains(&start)) || inline_code {
            from = end.unwrap_or(start + 4);
            continue;
        }
        let Some(end) = end else { return true };
        let comment = &body[start..end];
        let marker = allowed.iter().any(|range| range.contains(&start));
        if !marker && comment != crate::guidance::MAP_OPEN && comment != crate::guidance::MAP_CLOSE
        {
            return true;
        }
        from = end;
    }
    false
}

fn hidden(pages: &[Page], show: &impl Fn(&str) -> String, sink: &mut Sink) {
    for page in pages {
        let body = page
            .content
            .strip_prefix('\u{FEFF}')
            .unwrap_or(&page.content);
        let reason = if body.chars().any(is_hidden_char) {
            "bidirectional or zero-width character"
        } else if foreign_comment(body) {
            "HTML comment that is not a loam marker"
        } else if has_data_uri(body) {
            "base64 data URI"
        } else if has_base64_run(body) {
            "long base64 run"
        } else {
            continue;
        };
        sink.add(finding(R_HIDDEN, &show(&page.rel), reason.to_owned()));
    }
}

// -- HUB009 -----------------------------------------------------------------

const KIND_HOME: &str = "/home/<user>";
const KIND_USERS: &str = "/Users/<user>";
const KIND_DRIVE: &str = "C:\\Users\\<user>";
const KIND_TILDE: &str = "~/";

/// Home-directory segments that name no person: placeholders are caught by
/// their first character, these by name (compared case-insensitively).
const EXEMPT_SEGMENTS: [&str; 17] = [
    "user",
    "username",
    "example",
    "shared",
    "public",
    "default",
    "runner",
    "runneradmin",
    "node",
    "ubuntu",
    "vscode",
    "codespace",
    "gitpod",
    "ec2-user",
    "linuxbrew",
    // Windows profile names with a space; the segment scan stops at the
    // space, so these are also matched as prefixes in `drive_hit`.
    "default user",
    "all users",
];

/// A character that may precede a match.
fn path_boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '`' | '\'' | '"' | '(' | '[' | '{' | '<' | '=' | ',' | ';' | ':' | '|' | '*'
        )
}

/// A character that ends a home-directory segment.
fn segment_end(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '/' | '\\' | '`' | '\'' | '"' | ')' | ']' | ',' | ';' | ':' | '|' | '*'
        )
}

/// Length in bytes of the segment at the start of `rest`.
fn segment_len(rest: &str) -> usize {
    rest.find(segment_end).unwrap_or(rest.len())
}

fn exempt_segment(segment: &str, tilde: bool) -> bool {
    segment.starts_with(['<', '$', '%', '{'])
        || EXEMPT_SEGMENTS
            .iter()
            .any(|name| segment.eq_ignore_ascii_case(name))
        || (tilde && (segment.starts_with('.') || segment.eq_ignore_ascii_case("library")))
}

/// Length of a `/`, `\` or JSON-doubled `\\` separator at the start of `rest`.
fn separator_len(rest: &str) -> usize {
    if rest.starts_with("\\\\") {
        2
    } else if rest.starts_with(['/', '\\']) {
        1
    } else {
        0
    }
}

/// `<drive>:` + `Users` + `<seg>` at the start of `rest`; returns the byte
/// length consumed and whether the segment counts.
fn drive_hit(rest: &str) -> Option<(usize, bool)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let mut at = 2;
    let sep = separator_len(&rest[at..]);
    if sep == 0
        || !rest
            .get(at + sep..at + sep + 5)?
            .eq_ignore_ascii_case("users")
    {
        return None;
    }
    at += sep + 5;
    let sep = separator_len(&rest[at..]);
    if sep == 0 {
        return None;
    }
    at += sep;
    let tail = &rest[at..];
    for spaced in ["default user", "all users"] {
        let Some(head) = tail.get(..spaced.len()) else {
            continue;
        };
        if head.eq_ignore_ascii_case(spaced)
            && tail[spaced.len()..].chars().next().is_none_or(segment_end)
        {
            return Some((at + spaced.len(), false));
        }
    }
    segment_hit(rest, at, false)
}

/// The segment starting at byte `at` of `rest`: `None` when it is empty.
fn segment_hit(rest: &str, at: usize, tilde: bool) -> Option<(usize, bool)> {
    let len = segment_len(&rest[at..]);
    (len > 0).then(|| (at + len, !exempt_segment(&rest[at..at + len], tilde)))
}

/// True when `line[..at]` ends with `file://` or `file:///` (any case).
fn after_file_scheme(line: &str, at: usize) -> bool {
    let head = &line.as_bytes()[..at];
    ["file://", "file:///"].iter().any(|scheme| {
        head.len() >= scheme.len()
            && head[head.len() - scheme.len()..].eq_ignore_ascii_case(scheme.as_bytes())
    })
}

/// True when the match at `at` sits inside a URL with a scheme other than
/// `file`: the token is the run before `at` of characters a URL may carry
/// unencoded, so a quote, angle bracket, brace, pipe, backslash or whitespace
/// ends it (a one-line JSON object holding a URL does not hide a later path).
fn in_url(line: &str, at: usize) -> bool {
    let start = line[..at]
        .rfind(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`' | '{' | '}' | '|' | '\\' | '^')
        })
        .map_or(0, |n| {
            n + line[n..].chars().next().map_or(1, char::len_utf8)
        });
    let token = &line[start..at];
    let mut from = 0;
    while let Some(found) = token[from..].find("://") {
        let colon = from + found;
        let scheme_start = token[..colon]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |n| n + 1);
        let scheme = &token[scheme_start..colon];
        if !scheme.is_empty() && !scheme.eq_ignore_ascii_case("file") {
            return true;
        }
        from = colon + 3;
    }
    false
}

/// Home-directory paths in `text` as `(1-based line, kind)`, one per path
/// (overlapping forms count once). The one implementation behind HUB009 and
/// `loam hub scan-paths`. Kinds never carry the user segment or the path.
pub(crate) fn local_paths(text: &str) -> Vec<(usize, &'static str)> {
    let mut hits = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let mut skip_to = 0;
        let mut prev: Option<char> = None;
        for (at, c) in line.char_indices() {
            let before = prev;
            prev = Some(c);
            if at < skip_to {
                continue;
            }
            let boundary = before.is_none_or(path_boundary) || after_file_scheme(line, at);
            if !boundary {
                continue;
            }
            let rest = &line[at..];
            let found = if let Some(hit) = drive_hit(rest) {
                Some((hit, KIND_DRIVE))
            } else if rest.starts_with("/home/") {
                segment_hit(rest, 6, false).map(|hit| (hit, KIND_HOME))
            } else if rest.starts_with("/Users/") {
                segment_hit(rest, 7, false).map(|hit| (hit, KIND_USERS))
            } else if rest.starts_with("~/") {
                segment_hit(rest, 2, true).map(|hit| (hit, KIND_TILDE))
            } else {
                None
            };
            let Some(((len, counts), kind)) = found else {
                continue;
            };
            skip_to = at + len;
            if counts && !in_url(line, at) {
                hits.push((index + 1, kind));
            }
        }
    }
    hits
}

fn local_path(pages: &[Page], show: &impl Fn(&str) -> String, sink: &mut Sink) {
    for page in pages.iter().filter(|p| !p.rel.starts_with("checkpoints/")) {
        for (line, kind) in local_paths(&page.content) {
            let mut found = finding(
                R_LOCAL_PATH,
                &show(&page.rel),
                format!("line {line}: {kind}"),
            );
            found.line = line;
            sink.add(found);
        }
    }
}

/// `loam hub scan-paths <file>...`: HUB009 over arbitrary text files (promote
/// PR text, branch names, commit messages). Exit 0 clean, 1 a finding (one
/// `HUB009 <file>:<line> <kind>` line each), 2 usage or an unreadable or
/// non-UTF-8 file. `Usage:` prints only with exit 2: an older runtime answers
/// the unknown subcommand with usage and exit 1, and callers tell the two
/// apart by that text.
pub(crate) fn scan_paths(args: impl Iterator<Item = String>) -> i32 {
    let files: Vec<String> = args.collect();
    if files.is_empty() || files.iter().any(|f| f.starts_with('-')) {
        eprintln!(
            "Usage: loam hub scan-paths <file>...\n\n  Exits 0 clean, 1 home-directory path found, 2 usage or unreadable file."
        );
        return 2;
    }
    let mut texts = Vec::with_capacity(files.len());
    for file in &files {
        match fs::read(file).map(String::from_utf8) {
            Ok(Ok(text)) => texts.push(text),
            _ => {
                eprintln!("hub scan-paths: cannot read {file} as UTF-8 text");
                return 2;
            }
        }
    }
    let mut found = false;
    for (file, text) in files.iter().zip(&texts) {
        for (line, kind) in local_paths(text) {
            println!("HUB009 {file}:{line} {kind}");
            found = true;
        }
    }
    i32::from(found)
}

// -- HUB008 -----------------------------------------------------------------

fn index_targets(index: &str) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();
    let mut rest = index;
    while let Some(at) = rest.find("[[") {
        let after = &rest[at + 2..];
        let Some(end) = after.find("]]") else { break };
        // `\|` is the table-cell escape for the alias separator.
        let target = after[..end].split(['|', '#']).next().unwrap_or("");
        targets.insert(
            target
                .trim()
                .trim_end_matches('\\')
                .trim_end_matches(".md")
                .to_owned(),
        );
        rest = &after[end + 2..];
    }
    let mut rest = index;
    while let Some(at) = rest.find("](") {
        let after = &rest[at + 2..];
        let Some(end) = after.find(')') else { break };
        let target = after[..end].split('#').next().unwrap_or("");
        if target.ends_with(".md") && !target.contains("://") {
            targets.insert(
                target
                    .trim_end_matches(".md")
                    .trim_start_matches("./")
                    .to_owned(),
            );
        }
        rest = &after[end + 1..];
    }
    targets
}

fn unindexed(wiki: &Path, pages: &[Page], show: &impl Fn(&str) -> String, sink: &mut Sink) {
    let index = fs::read_to_string(wiki.join("index.md")).unwrap_or_default();
    let targets = index_targets(&index);
    for page in pages {
        let first = page.rel.split('/').next().unwrap_or("");
        if EXEMPT_NAMES.contains(&file_name(&page.rel))
            || matches!(first, "code" | "checkpoints" | "log-archive")
            || page.rel.split('/').any(|part| part.starts_with('.'))
        {
            continue;
        }
        let path = page.rel.trim_end_matches(".md");
        let stem = file_name(path);
        let named = targets.iter().any(|target| {
            target == path
                || target == stem
                || target.strip_prefix("wiki/") == Some(path)
                || target.ends_with(&format!("/{path}"))
        });
        if !named {
            sink.add_related(
                finding(R_UNINDEXED, &show(&page.rel), String::new()),
                vec![show("index.md")],
            );
        }
    }
}

// -- HUB005 / HUB006 --------------------------------------------------------

fn squash(text: &str) -> String {
    text.replace("\r\n", "\n")
        .lines()
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Rec {
    id: String,
    kind: RecordKind,
    page: String,
    anchor: String,
    content: Option<String>,
    prefix: String,
    suffix: String,
    parent: Option<String>,
    captures: Vec<String>,
    cited_seals: Vec<String>,
    status_target: Option<(String, String)>,
}

/// HUB005(b): a capture no record references at all (erasure leftover).
fn stray_captures(
    wiki: &Path,
    referenced: &BTreeSet<&str>,
    capture_file: &impl Fn(&str) -> String,
    sink: &mut Sink,
) {
    let Ok(entries) = fs::read_dir(record::evidence_path(wiki, "")) else {
        return;
    };
    // Deleting records under `.seals/` keeps the finding: the PR never touches
    // the capture itself.
    let seals_prefix = capture_file("x")
        .strip_suffix("evidence/sha256/x")
        .unwrap_or_default()
        .to_owned();
    let mut stray: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !referenced.contains(name.as_str()))
        .collect();
    stray.sort();
    for hex in stray {
        sink.add_related(
            finding(
                R_ORPHAN,
                &capture_file(&hex),
                "file under evidence/sha256 that no record references".to_owned(),
            )
            .with_evidence("capture", &hex),
            vec![seals_prefix.clone()],
        );
    }
}

fn seals(wiki: &Path, pages: &[Page], show: &impl Fn(&str) -> String, sink: &mut Sink) {
    let loaded = match record::load_all(wiki) {
        Ok(loaded) => loaded,
        Err(why) => {
            sink.add(finding(
                R_ORPHAN,
                &show(".seals/records"),
                format!("seal store cannot be read: {why}"),
            ));
            return;
        }
    };
    let record_file = |id: &str| show(&format!(".seals/records/{id}.json"));
    let capture_file = |hex: &str| show(&format!(".seals/evidence/sha256/{hex}"));
    let mut records = Vec::new();
    for entry in loaded {
        let view = match entry.view {
            Ok(view) => view,
            Err(why) => {
                // Fail closed: a record that cannot be read may still carry text.
                sink.add(finding(
                    R_ORPHAN,
                    &record_file(&entry.id),
                    format!("seal record is malformed or unreadable: {why}"),
                ));
                continue;
            }
        };
        let page = view
            .subject_name
            .split_once("#^")
            .map_or(view.subject_name.as_str(), |(page, _)| page)
            .to_owned();
        let mut captures = Vec::new();
        let mut cited = Vec::new();
        for item in &view.evidence {
            match item.get("kind").and_then(Value::as_str) {
                Some("capture") => {
                    if let Some(hex) = item.get("sha256").and_then(Value::as_str) {
                        captures.push(hex.to_owned());
                    }
                }
                Some("seal") => {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        cited.push(id.to_owned());
                    }
                }
                _ => {}
            }
        }
        let locator = |key: &str| {
            view.document
                .get("predicate")
                .and_then(|p| p.get("locator"))
                .and_then(|l| l.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        records.push(Rec {
            id: entry.id,
            kind: view.kind,
            page,
            anchor: view.anchor.clone(),
            content: view.content.clone(),
            prefix: locator("prefix"),
            suffix: locator("suffix"),
            parent: view.parent.as_ref().map(|parent| parent.id.clone()),
            captures,
            cited_seals: cited,
            status_target: view
                .status
                .as_ref()
                .map(|status| (status.type_.clone(), status.updates.clone())),
        });
    }
    let referenced: BTreeSet<&str> = records
        .iter()
        .flat_map(|rec| rec.captures.iter().map(String::as_str))
        .collect();
    stray_captures(wiki, &referenced, &capture_file, sink);
    if records.is_empty() {
        return;
    }

    let superseded: BTreeSet<&str> = records
        .iter()
        .filter_map(|rec| match (&rec.kind, &rec.parent, &rec.status_target) {
            (RecordKind::Seal, Some(parent), _) => Some(parent.as_str()),
            (RecordKind::Status, _, Some((kind, target)))
                if kind == "supersede" || kind == "retract" =>
            {
                Some(target.as_str())
            }
            _ => None,
        })
        .collect();

    // Where each sealed anchor lives now, for pages that moved.
    let mut anchor_pages: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for page in pages {
        for marker in markers::scan(&page.content).markers {
            if marker.kind == Kind::Seal {
                anchor_pages
                    .entry(marker.id)
                    .or_default()
                    .push(page.rel.clone());
            }
        }
    }
    let page_text = |rel: &str| {
        pages
            .iter()
            .find(|page| page.rel == rel)
            .map(|p| &p.content)
    };
    // A record resolves to its own page. It follows a move only when the
    // anchor is unique in the hub and the file name is unchanged; otherwise a
    // deleted page's record must not bind to someone else's same anchor.
    let resolve = |rec: &Rec| -> Option<String> {
        if rec.page.split('/').any(|part| part == "..") {
            return None;
        }
        let direct = format!("{}.md", rec.page);
        if page_text(&direct).is_some() {
            return Some(direct);
        }
        match anchor_pages.get(&rec.anchor).map(Vec::as_slice) {
            Some([only]) if file_name(only) == file_name(&direct) => Some(only.clone()),
            _ => None,
        }
    };
    let has_text = |rec: &Rec| rec.content.is_some() && rec.kind != RecordKind::Status;
    let page_paths = |rec: &Rec| {
        let mut paths = vec![show(&format!("{}.md", rec.page))];
        if let Some(rel) = resolve(rec) {
            paths.push(show(&rel));
        }
        paths
    };
    let related_for = |rec: &Rec| {
        let mut paths = page_paths(rec);
        paths.push(record_file(&rec.id));
        paths.extend(rec.captures.iter().map(|hex| capture_file(hex)));
        paths
    };

    // HUB005(a): live record, page gone.
    let mut gone: BTreeSet<&str> = BTreeSet::new();
    for rec in records.iter().filter(|rec| rec.kind == RecordKind::Seal) {
        if superseded.contains(rec.id.as_str()) || resolve(rec).is_some() {
            continue;
        }
        gone.insert(rec.id.as_str());
        sink.add_related(
            finding(
                R_ORPHAN,
                &record_file(&rec.id),
                format!("page {:?} no longer exists", rec.page),
            )
            .with_evidence("seal", &rec.id),
            related_for(rec),
        );
    }

    // HUB006, page gone: retracting or superseding a record does not remove
    // the text it carries, so every text-carrying record whose page is gone
    // and that HUB005(a) did not report is reported here.
    let mut dead: BTreeSet<&str> = gone.clone();
    for rec in records.iter().filter(|rec| has_text(rec)) {
        if resolve(rec).is_some() || gone.contains(rec.id.as_str()) {
            continue;
        }
        dead.insert(rec.id.as_str());
        sink.add_related(
            finding(
                R_TEXT_GONE,
                &record_file(&rec.id),
                format!(
                    "page {:?} no longer exists but the record still carries its text",
                    rec.page
                ),
            )
            .with_evidence("seal", &rec.id),
            related_for(rec),
        );
    }

    let mut referrers: BTreeMap<&str, Vec<&Rec>> = BTreeMap::new();
    for rec in &records {
        for hex in &rec.captures {
            referrers.entry(hex.as_str()).or_default().push(rec);
        }
    }
    let capture_related = |hex: &str, refs: &[&Rec]| {
        let mut paths = vec![capture_file(hex)];
        for rec in refs {
            paths.push(record_file(&rec.id));
            paths.extend(page_paths(rec));
        }
        paths
    };

    // HUB005(b): capture whose every referencing record is dead.
    for (hex, refs) in &referrers {
        if record::evidence_path(wiki, hex).is_file()
            && refs.iter().all(|rec| dead.contains(rec.id.as_str()))
        {
            sink.add_related(
                finding(
                    R_ORPHAN,
                    &capture_file(hex),
                    "referenced only by records whose page is gone".to_owned(),
                )
                .with_evidence("capture", hex),
                capture_related(hex, refs),
            );
        }
    }

    // HUB005(c): live record citing an (a) record.
    for rec in records.iter().filter(|rec| rec.kind == RecordKind::Seal) {
        if superseded.contains(rec.id.as_str()) || gone.contains(rec.id.as_str()) {
            continue;
        }
        for cited in rec
            .cited_seals
            .iter()
            .filter(|id| gone.contains(id.as_str()))
        {
            let mut warn = Finding::file(
                R_ORPHAN.0,
                R_ORPHAN.1,
                Severity::Warning,
                &record_file(&rec.id),
                R_ORPHAN.2,
            )
            .with_evidence("seal", &rec.id)
            .with_evidence("cites", cited);
            warn.detail = format!("cites record {cited} whose page is gone");
            let mut related = related_for(rec);
            related.push(record_file(cited));
            sink.add_related(warn, related);
        }
    }

    // HUB006: carried text no longer in the page, superseded members included.
    let mut stale: BTreeSet<&str> = BTreeSet::new();
    for rec in records.iter().filter(|rec| has_text(rec)) {
        let Some(rel) = resolve(rec) else { continue };
        let Some(page) = page_text(&rel) else {
            continue;
        };
        let haystack = squash(page);
        let carried = squash(rec.content.as_deref().unwrap_or(""))
            .trim()
            .to_owned();
        let why = if !carried.is_empty() && !haystack.contains(&carried) {
            "sealed text"
        } else if !rec.prefix.is_empty() && !haystack.contains(squash(&rec.prefix).trim()) {
            "locator prefix"
        } else if !rec.suffix.is_empty() && !haystack.contains(squash(&rec.suffix).trim()) {
            "locator suffix"
        } else {
            continue;
        };
        stale.insert(rec.id.as_str());
        sink.add_related(
            finding(
                R_TEXT_GONE,
                &record_file(&rec.id),
                format!("{why} is no longer in {}", show(&rel)),
            )
            .with_evidence("seal", &rec.id),
            related_for(rec),
        );
    }
    for (hex, refs) in &referrers {
        let checked: Vec<&&Rec> = refs
            .iter()
            .filter(|rec| has_text(rec) && resolve(rec).is_some())
            .collect();
        if record::evidence_path(wiki, hex).is_file()
            && !checked.is_empty()
            && checked.iter().all(|rec| stale.contains(rec.id.as_str()))
        {
            sink.add_related(
                finding(
                    R_TEXT_GONE,
                    &capture_file(hex),
                    "every record citing this capture carries text its page dropped".to_owned(),
                )
                .with_evidence("capture", hex),
                capture_related(hex, refs),
            );
        }
    }
}

/// The subset of `rels` (relative to `dir`) that git ignores. Tracked files
/// are never reported, even if a pattern matches them. Fails closed: outside a
/// repository, or if git cannot run, nothing counts as ignored.
fn git_ignored(dir: &Path, rels: &[String]) -> BTreeSet<String> {
    if rels.is_empty() {
        return BTreeSet::new();
    }
    let mut input = Vec::new();
    for rel in rels {
        input.extend_from_slice(rel.as_bytes());
        input.push(0);
    }
    let child = Command::new("git")
        .args(["-c", "core.quotepath=off", "check-ignore", "-z", "--stdin"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .spawn();
    let Ok(mut child) = child else {
        return BTreeSet::new();
    };
    // Feed stdin from a thread: check-ignore streams results as it reads, so
    // writing everything first deadlocks once both pipes fill.
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        })
    });
    let output = child.wait_with_output();
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let Ok(output) = output else {
        return BTreeSet::new();
    };
    // 0: some ignored; 1: none; anything else is an error.
    if output.status.code() != Some(0) {
        return BTreeSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(|name| name.replace('\\', "/"))
        .collect()
}

// ---------------------------------------------------------------------------
// --changed-from
// ---------------------------------------------------------------------------

/// Paths changed since `reference` (`git diff --name-only <ref>...HEAD`),
/// relative to the workspace, forward slashes.
pub(crate) fn changed_since(workspace: &Path, reference: &str) -> Result<BTreeSet<String>, String> {
    let output = Command::new("git")
        .args([
            "-c",
            "core.quotepath=off",
            "diff",
            "--name-only",
            "-z",
            "--relative",
        ])
        .arg(format!("{reference}...HEAD"))
        .arg("--")
        .current_dir(workspace)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git diff against {reference:?} failed (a shallow clone needs history to the merge base, e.g. fetch-depth: 0): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(|name| name.replace('\\', "/"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    fn stamp() -> Stamp {
        Stamp {
            origin: "example.com/org/repo".to_owned(),
            revision: REV.to_owned(),
            actor: "octocat".to_owned(),
            promoted_at: "2026-12-04 10:00 +02:00".to_owned(),
            trust_tier_at_promotion: "verified".to_owned(),
        }
    }

    fn page(stamps: &[Stamp]) -> String {
        format!("---\ntitle: T\n{}---\n\n# T\n", render_provenance(stamps))
    }

    #[test]
    fn local_paths_count_overlapping_forms_once() {
        assert_eq!(local_paths("C:/Users/jdoe/src"), vec![(1, KIND_DRIVE)]);
        assert_eq!(local_paths("x C:\\\\Users\\\\jdoe"), vec![(1, KIND_DRIVE)]);
        assert_eq!(
            local_paths("a\n(/home/jdoe) [~/w] file:///Users/jdoe/x\nfile:///C:/Users/jdoe"),
            vec![
                (2, KIND_HOME),
                (2, KIND_TILDE),
                (2, KIND_USERS),
                (3, KIND_DRIVE)
            ]
        );
    }

    #[test]
    fn local_paths_skip_exempt_and_non_boundary_text() {
        for text in [
            "/home/<user>/x",
            "C:\\Users\\All Users\\x",
            "~/.ssh/config",
            "~/Library/Caches",
            "a/home/jdoe",
            "{\"u\":\"https://h.example/x;/home/jdoe\"}",
            "https://h.example/p?x=/home/jdoe",
            "/home/",
            "\u{00e9}/home/jdoe",
        ] {
            assert_eq!(local_paths(text), vec![], "{text}");
        }
        assert_eq!(local_paths("\u{00e9} /home/jdoe"), vec![(1, KIND_HOME)]);
        // A URL earlier on a whitespace-free line does not mask a later path.
        assert_eq!(
            local_paths("{\"url\":\"https://github.com/acme/app\",\"cwd\":\"/home/jdoe/app\"}"),
            vec![(1, KIND_HOME)]
        );
        assert_eq!(
            local_paths("<https://h.example/a>,/Users/jdoe/x"),
            vec![(1, KIND_USERS)]
        );
    }

    #[test]
    fn round_trips_through_the_real_parser() {
        let mut second = stamp();
        second.origin = "engagement:0123456789ab".to_owned();
        second.revision = format!("uncommitted:{}", "ab".repeat(32));
        second.trust_tier_at_promotion = "derived".to_owned();
        let stamps = vec![stamp(), second];
        assert_eq!(parse_provenance(&page(&stamps)).unwrap(), stamps);
    }

    #[test]
    fn flow_entries_parse() {
        let text = format!(
            "---\nprovenance:\n  - {{origin: hub, revision: {REV}, actor: bot-1, promoted_at: 2026-12-04 10:00 -0530, trust_tier_at_promotion: asserted}}\n---\n"
        );
        let parsed = parse_provenance(&text).unwrap();
        assert_eq!(parsed[0].promoted_at, "2026-12-04 10:00 -05:30");
    }

    #[test]
    fn missing_is_distinct_from_malformed() {
        assert_eq!(
            parse_provenance("# no front matter"),
            Err(StampError::Missing)
        );
        assert_eq!(
            parse_provenance("---\ntitle: T\n---\n"),
            Err(StampError::Missing)
        );
        assert_eq!(
            parse_provenance("---\nprovenance: []\n---\n"),
            Err(StampError::Missing)
        );
        assert!(matches!(
            parse_provenance("---\nprovenance: yes\n---\n"),
            Err(StampError::Malformed(_))
        ));
    }

    #[test]
    fn emails_and_bad_fields_are_rejected() {
        for (from, to) in [
            ("octocat", "a@b.example"),
            (REV, "abc"),
            ("verified", "maybe"),
            ("2026-12-04 10:00 +02:00", "2026-12-04 10:00"),
            ("2026-12-04 10:00 +02:00", "2026-13-04 10:00 +02:00"),
            ("example.com/org/repo", "example.com/org"),
            ("example.com/org/repo", "restricted:ABCDEF012345"),
            ("example.com/org/repo", "personal:0123456789ab"),
        ] {
            let text = page(&[stamp()]).replace(from, to);
            assert!(
                matches!(parse_provenance(&text), Err(StampError::Malformed(_))),
                "{to}"
            );
        }
    }

    #[test]
    fn unknown_and_duplicate_keys_are_rejected() {
        let extra = page(&[stamp()]).replace("    actor:", "    email: x\n    actor:");
        assert!(matches!(
            parse_provenance(&extra),
            Err(StampError::Malformed(_))
        ));
        let twice =
            page(&[stamp()]).replace("    actor: octocat\n", "    actor: a\n    actor: b\n");
        assert!(matches!(
            parse_provenance(&twice),
            Err(StampError::Malformed(_))
        ));
    }

    #[test]
    fn full_length_sha256_revisions_pass() {
        let mut s = stamp();
        s.revision = "cd".repeat(32);
        assert_eq!(parse_provenance(&page(&[s.clone()])).unwrap(), vec![s]);
    }
}
