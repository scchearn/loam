//! The sync engine: one pass over every source's listing that clones new
//! hubs, fast-forwards live ones, holds protected-path and tier-widening
//! changes until `--accept`, and records each step in the registry.
//!
//! Rules the code below keeps:
//! - git is the only thing that touches a clone, and only through a hardened
//!   command (see [`Git`]): no hooks, no submodules, no LFS smudge, no
//!   fsmonitor, no credential helper, https only, the token only in the
//!   child's environment, scoped to the clone URL.
//! - Fetching never touches the working tree; only an accepted or clean
//!   `merge --ff-only` does. A diverged clone is reported, never reset.
//! - Nothing is written or deleted under a path that failed
//!   `Entry::path_is_under`.
//! - A failure leaves the registry entry and the clone as they were.
//! - An adopted checkout (the user's own, `Env.adopted`) is checked before
//!   any clone-root rule and only ever fetched into and fast-forwarded with
//!   `merge --ff-only <oid>`: on its default branch tracking the hub, clean,
//!   strictly behind, no symlink or LFS path in the range, branch and HEAD
//!   re-checked right before the merge. Every other case is reported and
//!   changes nothing (`held` alone sets the state).
//! - Indexing (qmd) and revocation are not here: T5 and T6 own them.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::checkouts::{self, Record};
use super::clones;
use super::config::{ForgeKind, HubConfig, Role, Source};
use super::forge::{self, az_verify, ForgeRunner, ListedRepo, Listing, MarkerCache, Unavailable};
use super::links::{breadth, hub_tier, parse_marker, Marker, MAX_MARKER_BYTES};
use super::registry::{
    collection_name, normalize_repo_id, Entry, Registry, RegistryError, State, SyncLock,
};
use super::repo_key;
use crate::hub_check::{kill_tree, protected_paths, rule_matches, Fail, Tier};
use crate::sha256;

const MARKER_FILE: &str = ".loam-hub.json";
const MAX_GIT_CAPTURE: usize = 1024 * 1024;
const MAX_COMMITS_REPORTED: usize = 20;
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Which git behaviours a run allows. Production allows `https` only and
/// reads the user's git configuration; the hermetic form is for fixtures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitPolicy {
    /// Also allow the `file` protocol and non-https remotes, so a local bare
    /// repository can stand in for a forge. Never set by the CLI.
    pub allow_file: bool,
    /// Ignore the system git configuration (`GIT_CONFIG_NOSYSTEM`).
    pub ignore_system_config: bool,
}

impl GitPolicy {
    pub const fn production() -> Self {
        Self {
            allow_file: false,
            ignore_system_config: false,
        }
    }

    #[doc(hidden)]
    pub const fn hermetic() -> Self {
        Self {
            allow_file: true,
            ignore_system_config: true,
        }
    }
}

pub struct Options {
    pub dry_run: bool,
    /// Repos to confirm: a `forge_repo_id` or collection name. Only a repo
    /// already `held` is accepted.
    pub accept_holds: Vec<String>,
    /// Hubs `loam hub check` has verified; `AGENTS.md` is not held for them.
    verified_hubs: BTreeSet<String>,
    /// Bytes of git output kept per call (a longer `diff-tree` is held).
    pub capture_cap: usize,
    pub git: GitPolicy,
    /// Per git call.
    pub git_timeout: Duration,
    pub now: chrono::DateTime<chrono::FixedOffset>,
    /// `--prune`: delete revoked hub clones (never a client code clone).
    pub prune: bool,
    /// `--accept-revocations <source>`: lets a capped run revoke for these
    /// source ids.
    pub accept_revocations: Vec<String>,
    /// Revocation blast-radius cap: more than this many repos per source in
    /// one run revokes none.
    pub revoke_max: usize,
    /// ... or more than this percentage of a source's registered repos
    /// (when more than one would go).
    pub revoke_percent: u32,
    /// Minimum time between the first refusal and the one that counts as the
    /// second (default one hour), so a transient forge incident inside one
    /// window cannot revoke.
    pub refusal_gap: Duration,
}

impl Options {
    /// Marks a hub `loam hub check` has verified (its root `AGENTS.md` is
    /// not held). The id is normalized like every other repo id.
    pub fn verify_hub(&mut self, forge_repo_id: &str) {
        self.verified_hubs.insert(normalize_repo_id(forge_repo_id));
    }

    pub fn new(now: chrono::DateTime<chrono::FixedOffset>) -> Self {
        let timeout = std::env::var("LOAM_HUB_SYNC_GIT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_GIT_TIMEOUT);
        Self {
            dry_run: false,
            accept_holds: Vec::new(),
            verified_hubs: BTreeSet::new(),
            capture_cap: MAX_GIT_CAPTURE,
            git: GitPolicy::production(),
            git_timeout: timeout,
            now,
            prune: false,
            accept_revocations: Vec::new(),
            revoke_max: 3,
            revoke_percent: 20,
            refusal_gap: Duration::from_secs(3600),
        }
    }
}

/// Where a sync pass runs. `adopted` and `candidates` come from
/// `hub-checkouts.json`, read once per sync; both empty (the default, and
/// what a machine without that file gets) means today's behaviour.
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub clone_root: PathBuf,
    pub registry_path: PathBuf,
    /// Adopted checkout records by collection: the user's own working copy
    /// is the hub's entry path. Never deleted, moved or reset.
    pub adopted: BTreeMap<String, Record>,
    /// Collections with a waiting (unconfirmed) candidate checkout: a hub
    /// with no entry here is not cloned while the user decides.
    pub candidates: BTreeSet<String>,
}

impl Env {
    /// `hub-checkouts.json`, beside the registry.
    pub fn checkouts_path(&self) -> PathBuf {
        self.registry_path.with_file_name(checkouts::FILE_NAME)
    }

    /// The adopted record for `entry`: its collection is adopted AND the
    /// entry's path is that record's checkout. An entry pointing anywhere
    /// else is not treated as adopted.
    pub fn adopted_entry(&self, entry: &Entry) -> Option<&Record> {
        self.adopted
            .get(&entry.collection)
            .filter(|r| checkouts::same_path(Path::new(&r.path), Path::new(&entry.path)))
    }

    /// Whether `collection` has a waiting candidate checkout.
    pub fn is_candidate(&self, collection: &str) -> bool {
        self.candidates.contains(collection)
    }
}

/// One source and what listing it gave.
pub struct SourceListing {
    pub source: Source,
    pub listing: Result<Listing, Unavailable>,
}

/// Lists every `ours` source. `role: client-code` sources are inert: never
/// listed and never handed to the forge runner (so no token is minted for
/// them). Returns the listings and the marker cache as the listings left it.
pub fn list_all<R: ForgeRunner>(
    runner: &R,
    config: &HubConfig,
    cache: &MarkerCache,
) -> (Vec<SourceListing>, MarkerCache) {
    let mut cache = cache.clone();
    let listings = config
        .sources
        .iter()
        .filter(|source| source.role != Role::ClientCode)
        .map(|source| SourceListing {
            listing: forge::list(runner, source, &mut cache),
            source: source.clone(),
        })
        .collect();
    (listings, cache)
}

#[derive(Debug)]
pub enum EngineError {
    Registry(RegistryError),
    Io(String),
    /// A real (non dry-run) pass needs the sync lock.
    LockRequired,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registry(e) => write!(f, "{e}"),
            Self::Io(d) => write!(f, "hub_sync_io: {d}"),
            Self::LockRequired => write!(f, "hub_sync_lock_required"),
        }
    }
}

impl From<RegistryError> for EngineError {
    fn from(e: RegistryError) -> Self {
        Self::Registry(e)
    }
}

/// What happened to one repo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub repo: String,
    pub name: String,
    /// `cloned`, `updated`, `unchanged`, `held`, `diverged`, `would_clone`,
    /// `would_fetch`, `clone_failed`, `fetch_failed`, `remote_changed`,
    /// `path_outside_clone_root`, `clone_dir_occupied`, `refused`,
    /// `candidate` (not cloned: a checkout awaits `hub checkout add`).
    pub status: &'static str,
    pub state: Option<State>,
    /// Protected paths an update touches (held), sanitized.
    pub paths: Vec<String>,
    /// Commits the update brings, abbreviated.
    pub commits: Vec<String>,
    /// The commit a `held` outcome was reported at (what `--accept` takes).
    pub held_oid: String,
    /// Why: `protected_paths`, `tier_widened`, or a redacted reason.
    pub detail: String,
    /// The landed range (`HEAD..FETCH_HEAD`) deleted files, or the listing
    /// was cut off and cannot prove it did not: qmd must `cleanup` after its
    /// `update` so the deleted pages leave the index.
    pub deleted: bool,
    /// For a hold that changes the marker's `code`/`client_shared` lists:
    /// the links the held commit adds and removes. Each is the canonical
    /// URL, or `refused:<code>` for a link the shape rule refuses (its text
    /// is never repeated).
    pub links_added: Vec<String>,
    pub links_removed: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub outcomes: Vec<Outcome>,
    /// Run-level notes: `source_unavailable <id> <reason>`, `orphan_clone`, ...
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// An `Authorization` header value plus every secret form of it, for
/// redaction. Never printed.
#[derive(Clone)]
pub(crate) struct Auth {
    header: String,
    secrets: Vec<String>,
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Auth(..)")
    }
}

impl Auth {
    fn basic(user: &str, token: &str) -> Self {
        let encoded = base64(format!("{user}:{token}").as_bytes());
        Self {
            header: format!("Authorization: Basic {encoded}"),
            secrets: vec![token.to_owned(), encoded],
        }
    }

    fn bearer(token: &str) -> Self {
        Self {
            header: format!("Authorization: Bearer {token}"),
            secrets: vec![token.to_owned()],
        }
    }
}

/// Removes every secret and any `Authorization` line, strips control
/// characters and bounds the length.
fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.to_ascii_lowercase().contains("authorization") {
            continue;
        }
        let mut line = line.to_owned();
        for secret in secrets.iter().filter(|s| !s.is_empty()) {
            line = line.replace(secret.as_str(), "[redacted]");
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&line);
    }
    let clean: String = out
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(300)
        .collect();
    clean.trim().to_owned()
}

pub(crate) fn mint_token<R: ForgeRunner>(runner: &R, source: &Source) -> Result<Auth, String> {
    let code = |f: Fail| Unavailable::from(f).reason().to_owned();
    match source.forge.kind {
        ForgeKind::Github => {
            let args: Vec<String> = [
                "auth",
                "token",
                "--hostname",
                &source.forge.host,
                "--user",
                &source.account,
            ]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
            let token = runner.run("gh", &args, &[]).map_err(code)?;
            let token = token.trim();
            if token.is_empty() {
                return Err("no_token".to_owned());
            }
            Ok(Auth::basic("x-access-token", token))
        }
        ForgeKind::AzureDevops => {
            // The signed-in account must still be the source's before a token
            // is minted for it.
            az_verify(runner, &source.account).map_err(|u| u.reason().to_owned())?;
            let args: Vec<String> = [
                "account",
                "get-access-token",
                "--resource",
                forge::ADO_RESOURCE,
                "--query",
                "accessToken",
                "--output",
                "tsv",
            ]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
            let token = runner.run("az", &args, &[]).map_err(code)?;
            let token = token.trim();
            if token.is_empty() {
                return Err("no_token".to_owned());
            }
            Ok(Auth::bearer(token))
        }
        ForgeKind::Gitlab | ForgeKind::Gitea => Err("unsupported_forge".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// Git
// ---------------------------------------------------------------------------

pub(crate) struct GitOut {
    pub(crate) ok: bool,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    /// Stdout was cut at the capture cap.
    pub(crate) truncated: bool,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
}

impl GitOut {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }
}

pub(crate) struct Git {
    policy: GitPolicy,
    hooks: PathBuf,
    limit: Duration,
    cap: usize,
    /// Carry `core.symlinks=false` (loam's own clones). Off inside an
    /// adopted checkout, whose symlink setting is the user's.
    override_symlinks: bool,
}

/// Reads the stream to its end, keeping the first `cap` bytes; the flag says
/// bytes were dropped.
fn drain<R: Read>(stream: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    if let Some(mut stream) = stream {
        let mut buf = [0u8; 8192];
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            let room = cap.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
            truncated |= n > room;
        }
    }
    (kept, truncated)
}

impl Git {
    /// The one hardened runner; `hooks` is an empty directory.
    pub(crate) fn new(policy: GitPolicy, hooks: PathBuf, limit: Duration, cap: usize) -> Self {
        Self {
            policy,
            hooks,
            limit,
            cap,
            override_symlinks: true,
        }
    }

    /// `-c` settings every call carries. The `credential.helper=` reset keeps
    /// any configured helper from storing the token; protocols are denied
    /// except https.
    fn config_args(&self) -> Vec<String> {
        let mut kv: Vec<String> = vec![
            format!("core.hooksPath={}", self.hooks.display()),
            "core.fsmonitor=false".to_owned(),
            "core.askPass=".to_owned(),
            "http.sslVerify=true".to_owned(),
            "http.followRedirects=false".to_owned(),
            "transfer.fsckObjects=true".to_owned(),
            "core.longpaths=true".to_owned(),
            "core.protectNTFS=true".to_owned(),
            "core.protectHFS=true".to_owned(),
            "credential.helper=".to_owned(),
            "protocol.allow=never".to_owned(),
            "protocol.https.allow=always".to_owned(),
            "submodule.recurse=false".to_owned(),
            "filter.lfs.smudge=".to_owned(),
            "filter.lfs.process=".to_owned(),
            "filter.lfs.required=false".to_owned(),
            "gc.auto=0".to_owned(),
            "maintenance.auto=false".to_owned(),
        ];
        if self.override_symlinks {
            kv.push("core.symlinks=false".to_owned());
        }
        if self.policy.allow_file {
            kv.push("protocol.file.allow=always".to_owned());
        }
        kv.into_iter().flat_map(|v| ["-c".to_owned(), v]).collect()
    }

    /// The command for one git call: scrubbed environment, no prompts, the
    /// token (if any) only as `http.<url>.extraHeader` through
    /// `GIT_CONFIG_COUNT`, never on argv and never as a bare `http.extraHeader`.
    fn command(&self, cwd: Option<&Path>, scope: Option<(&str, &Auth)>, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.args(self.config_args())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        for (key, _) in std::env::vars_os() {
            let upper = key.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("GIT_") || upper == "SSH_ASKPASS" || upper == "GCM_INTERACTIVE" {
                cmd.env_remove(&key);
            }
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C");
        if self.policy.ignore_system_config {
            cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        }
        if let Some((url, auth)) = scope {
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{url}.extraHeader"))
                .env("GIT_CONFIG_VALUE_0", &auth.header);
        }
        cmd
    }

    pub(crate) fn run(
        &self,
        cwd: Option<&Path>,
        scope: Option<(&str, &Auth)>,
        args: &[&str],
    ) -> GitOut {
        let failed = |why: &str| GitOut {
            ok: false,
            code: None,
            stdout: Vec::new(),
            truncated: false,
            stderr: why.to_owned(),
            timed_out: false,
        };
        let mut child = match self.command(cwd, scope, args).spawn() {
            Ok(child) => child,
            Err(_) => return failed("git could not be started"),
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let cap = self.cap;
        let out = std::thread::spawn(move || drain(stdout, cap));
        let err = std::thread::spawn(move || drain(stderr, 64 * 1024).0);
        let deadline = Instant::now() + self.limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    kill_tree(&mut child);
                    let mut out = failed("git timed out");
                    out.timed_out = true;
                    return out;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    kill_tree(&mut child);
                    return failed("waiting for git failed");
                }
            }
        };
        let (stdout, truncated) = out.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
        let secrets = scope.map(|(_, a)| a.secrets.clone()).unwrap_or_default();
        GitOut {
            ok: status.success(),
            code: status.code(),
            stdout,
            truncated,
            stderr: redact(&stderr, &secrets),
            timed_out: false,
        }
    }

    pub(crate) fn ok_text(&self, dir: &Path, args: &[&str]) -> Option<String> {
        let out = self.run(Some(dir), None, args);
        out.ok.then(|| out.text())
    }
}

// ---------------------------------------------------------------------------
// Validation and analysis helpers
// ---------------------------------------------------------------------------

/// A clone URL we will hand to git: `https://`, a host, no userinfo, no
/// whitespace or control characters. Anything else is refused outright.
pub(crate) fn clone_url_ok(url: &str, policy: GitPolicy) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if policy.allow_file {
        return !url.starts_with('-');
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@')
}

fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.ends_with(".lock")
        && !branch
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
}

fn sanitize_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(300)
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Change {
    path: String,
    old_mode: String,
    new_mode: String,
}

/// Parses `git diff-tree -r -z --raw --no-renames` output.
fn parse_changes(raw: &[u8]) -> Vec<Change> {
    let mut parts = raw.split(|b| *b == 0).filter(|p| !p.is_empty());
    let mut out = Vec::new();
    while let Some(meta) = parts.next() {
        let meta = String::from_utf8_lossy(meta);
        let Some(meta) = meta.strip_prefix(':') else {
            continue;
        };
        let mut fields = meta.split_whitespace();
        let (old_mode, new_mode) = (fields.next(), fields.next());
        let Some(path) = parts.next() else { break };
        out.push(Change {
            path: String::from_utf8_lossy(path).into_owned(),
            old_mode: old_mode.unwrap_or("").to_owned(),
            new_mode: new_mode.unwrap_or("").to_owned(),
        });
    }
    out
}

fn is_root_agents_md(path: &str) -> bool {
    path.eq_ignore_ascii_case("AGENTS.md")
}

/// Unicode default-ignorable code points, which a filesystem or a viewer may
/// drop, so `.clau<ZWNJ>de` can alias `.claude`.
fn is_default_ignorable(c: char) -> bool {
    matches!(
        c as u32,
        0xAD | 0x34F
            | 0x61C
            | 0x115F
            | 0x1160
            | 0x17B4
            | 0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFF8
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
    )
}

/// A component that looks like a Windows 8.3 short name (`~` then a digit).
fn looks_short(component: &str) -> bool {
    let chars: Vec<char> = component.chars().collect();
    chars
        .windows(2)
        .any(|w| w[0] == '~' && w[1].is_ascii_digit())
}

/// The path as a filesystem that drops ignorable characters and trailing dots
/// and spaces would see it, lowercased, plus whether any component looks like
/// a short name.
fn alias_normalized(path: &str) -> (String, bool) {
    let mut short = false;
    let parts: Vec<String> = path
        .split('/')
        .map(|comp| {
            let kept: String = comp.chars().filter(|c| !is_default_ignorable(*c)).collect();
            short |= looks_short(&kept);
            kept.trim_end_matches(['.', ' ']).to_lowercase()
        })
        .collect();
    (parts.join("/"), short)
}

/// Why a change is held, if it is: a protected path (matched
/// case-insensitively and after alias normalization), a component that looks
/// like an 8.3 short name, or any added or changed symlink or gitlink.
fn is_held_change(change: &Change, patterns: &[String], agents_exempt: bool) -> bool {
    let special = |m: &str| m == "120000" || m == "160000";
    if special(&change.old_mode) || special(&change.new_mode) {
        return true;
    }
    if agents_exempt && is_root_agents_md(&change.path) {
        return false;
    }
    let (normalized, short) = alias_normalized(&change.path);
    short
        || patterns.iter().any(|p| rule_matches(p, &normalized))
        || patterns
            .iter()
            .any(|p| rule_matches(p, &change.path.to_lowercase()))
}

/// A change at or under the root `code/` directory, matched after the same
/// alias normalization as the protected paths.
fn touches_code_dir(change: &Change) -> bool {
    let (normalized, _) = alias_normalized(&change.path);
    normalized == "code" || normalized.starts_with("code/")
}

fn lowered_patterns() -> Vec<String> {
    protected_paths()
        .into_iter()
        .map(str::to_lowercase)
        .collect()
}

/// The links one marker list pair adds and removes against another, each
/// rendered safely: the canonical URL, or `refused:<code>` (never the raw
/// text, which may carry a credential).
fn link_diff(
    old: &(Vec<String>, Vec<String>),
    new: &(Vec<String>, Vec<String>),
) -> (Vec<String>, Vec<String>) {
    let shown = |raw: &String| match super::links::validate_marker_link(raw) {
        Ok(link) => link.url,
        Err(why) => format!("refused:{}", why.code()),
    };
    let all = |l: &(Vec<String>, Vec<String>)| -> Vec<String> {
        l.0.iter().chain(&l.1).cloned().collect()
    };
    let (old, new) = (all(old), all(new));
    let mut added: Vec<String> = Vec::new();
    for raw in new.iter().filter(|r| !old.contains(r)) {
        let s = shown(raw);
        if !added.contains(&s) {
            added.push(s);
        }
    }
    let mut removed: Vec<String> = Vec::new();
    for raw in old.iter().filter(|r| !new.contains(r)) {
        let s = shown(raw);
        if !removed.contains(&s) {
            removed.push(s);
        }
    }
    // A link only respelled (`.git` added, host case changed) renders the
    // same canonical URL on both sides: it neither leaves nor joins the list.
    // Refusals stay on both sides (two refused links may differ).
    let respelled: Vec<String> = added
        .iter()
        .filter(|s| !s.starts_with("refused:") && removed.contains(s))
        .cloned()
        .collect();
    added.retain(|s| !respelled.contains(s));
    removed.retain(|s| !respelled.contains(s));
    (added, removed)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MarkerState {
    Absent,
    Valid(Marker),
    Invalid(String),
}

impl MarkerState {
    fn marker_tier(&self) -> Option<Tier> {
        match self {
            Self::Valid(m) => m.tier,
            _ => None,
        }
    }
}

/// The marker as committed at `treeish`, read from the object database (never
/// the working tree), size-capped and only if it is a regular file.
pub(crate) fn read_marker(git: &Git, dir: &Path, treeish: &str) -> MarkerState {
    let listed = git.run(
        Some(dir),
        None,
        &["ls-tree", "-z", treeish, "--", MARKER_FILE],
    );
    if !listed.ok {
        return MarkerState::Invalid("ls_tree_failed".to_owned());
    }
    let line = String::from_utf8_lossy(&listed.stdout).into_owned();
    let line = line.trim_end_matches('\0');
    if line.is_empty() {
        return MarkerState::Absent;
    }
    let meta = line.split('\t').next().unwrap_or("");
    let mut fields = meta.split_whitespace();
    let (mode, kind, oid) = (fields.next(), fields.next(), fields.next());
    let (Some(mode), Some("blob"), Some(oid)) = (mode, kind, oid) else {
        return MarkerState::Invalid("not_a_file".to_owned());
    };
    if mode != "100644" && mode != "100755" {
        return MarkerState::Invalid("not_a_file".to_owned());
    }
    match git
        .ok_text(dir, &["cat-file", "-s", oid])
        .and_then(|s| s.parse::<usize>().ok())
    {
        Some(size) if size <= MAX_MARKER_BYTES => {}
        Some(_) => return MarkerState::Invalid("too_large".to_owned()),
        None => return MarkerState::Invalid("cat_file_failed".to_owned()),
    }
    let blob = git.run(Some(dir), None, &["cat-file", "blob", oid]);
    if !blob.ok {
        return MarkerState::Invalid("cat_file_failed".to_owned());
    }
    // A body that is not UTF-8 is an invalid marker for this hub, never a
    // reason to fail the pass.
    match String::from_utf8(blob.stdout) {
        Ok(text) => match parse_marker(&text) {
            Ok(m) => MarkerState::Valid(m),
            Err(e) => MarkerState::Invalid(e.code().to_owned()),
        },
        Err(_) => MarkerState::Invalid("marker_not_utf8".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// The pass
// ---------------------------------------------------------------------------

struct Desired {
    repo: ListedRepo,
    /// Granting sources, in listing order.
    sources: Vec<Source>,
}

impl Desired {
    /// The narrowest tier any granting source assigns: the tier a new entry
    /// starts at before its marker is read. Restricted when a source
    /// delegates the tier to the marker, until the marker says otherwise.
    fn source_tier(&self) -> Tier {
        if self.delegated() {
            return Tier::Restricted;
        }
        self.cap()
    }

    fn cap(&self) -> Tier {
        self.sources
            .iter()
            .map(|s| s.tier)
            .max_by_key(|t| breadth(*t))
            .unwrap_or(Tier::Restricted)
    }

    fn delegated(&self) -> bool {
        self.sources.iter().any(|s| s.tier_from_marker)
    }

    /// The hub's tier under `marker` (see [`hub_tier`]).
    fn tier_under(&self, marker: Option<Tier>) -> Tier {
        hub_tier(self.cap(), self.delegated(), marker)
    }
}

struct Engine<'a, R: ForgeRunner> {
    runner: &'a R,
    clone_root: PathBuf,
    registry_path: PathBuf,
    registry: &'a mut Registry,
    lock: Option<&'a SyncLock>,
    opts: &'a Options,
    git: Git,
    patterns: Vec<String>,
    tokens: BTreeMap<String, Result<Auth, String>>,
    /// Collections with a waiting candidate checkout (`Env.candidates`).
    candidates: BTreeSet<String>,
    /// Adopted checkout records by collection (`Env.adopted`).
    adopted: BTreeMap<String, Record>,
    /// `hub-checkouts.json`, where a landed commit is recorded.
    checkouts_path: PathBuf,
    /// Hosts of every configured forge source: an SSH host alias in an
    /// adopted checkout's tracking remote must not be one of them.
    forge_hosts: BTreeSet<String>,
    /// Set by `update` once an `--accept` landing is persisted (the value
    /// is whether it deleted files): `process` must then keep the entry.
    accept_landed: Option<bool>,
    report: Report,
}

/// A real directory (not a symlink).
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

pub(crate) fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A directory (not a symlink) holding a `.git` directory.
pub(crate) fn is_clone_dir(path: &Path) -> bool {
    let real = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    real(path) && real(&path.join(".git"))
}

fn narrowing(entry_tier: Tier, new_tier: Tier) -> std::cmp::Ordering {
    breadth(new_tier).cmp(&breadth(entry_tier))
}

/// Runs one sync pass. `lock` is required unless `opts.dry_run`; a dry run
/// touches nothing (no lock, no registry write, no clone or fetch).
pub fn sync<R: ForgeRunner>(
    runner: &R,
    env: &Env,
    lock: Option<&SyncLock>,
    registry: &mut Registry,
    inputs: &[SourceListing],
    marker_cache: MarkerCache,
    opts: &Options,
) -> Result<Report, EngineError> {
    if lock.is_none() && !opts.dry_run {
        return Err(EngineError::LockRequired);
    }
    let clone_root = super::config::normalize(&env.clone_root);
    let hooks = clone_root.join(".nohooks");
    let mut engine = Engine {
        runner,
        clone_root,
        registry_path: env.registry_path.clone(),
        registry,
        lock,
        opts,
        git: Git {
            policy: opts.git,
            hooks,
            limit: opts.git_timeout,
            cap: opts.capture_cap,
            override_symlinks: true,
        },
        patterns: lowered_patterns(),
        tokens: BTreeMap::new(),
        candidates: env.candidates.clone(),
        adopted: env.adopted.clone(),
        checkouts_path: env.checkouts_path(),
        forge_hosts: inputs
            .iter()
            .map(|i| i.source.forge.host.to_ascii_lowercase())
            .collect(),
        accept_landed: None,
        report: Report::default(),
    };
    engine.run(inputs, marker_cache)?;
    Ok(engine.report)
}

impl<R: ForgeRunner> Engine<'_, R> {
    fn run(
        &mut self,
        inputs: &[SourceListing],
        marker_cache: MarkerCache,
    ) -> Result<(), EngineError> {
        if !self.opts.dry_run {
            self.prepare_root()?;
        }
        let desired = self.collect(inputs);
        for d in desired.values() {
            let outcome = self.process(d)?;
            self.report.outcomes.push(outcome);
        }
        for arg in &self.opts.accept_holds {
            let known = self.registry.entries.iter().any(|e| accepts(arg, e));
            if !known {
                self.report.notes.push("accept_unknown".to_owned());
            }
        }
        // Trim the marker cache to what this pass's listings consulted; with
        // any listing failed we cannot tell, so keep it whole.
        let all_ok = inputs.iter().all(|i| i.listing.is_ok());
        let trimmed: MarkerCache = if all_ok {
            let checked: BTreeSet<&String> = inputs
                .iter()
                .filter_map(|i| i.listing.as_ref().ok())
                .flat_map(|l| l.checked.iter())
                .collect();
            marker_cache
                .into_iter()
                .filter(|(k, _)| checked.contains(k))
                .collect()
        } else {
            marker_cache
        };
        if trimmed != self.registry.marker_cache && !self.opts.dry_run {
            self.registry.marker_cache = trimmed;
            self.persist()?;
        }
        Ok(())
    }

    fn persist(&mut self) -> Result<(), EngineError> {
        if self.opts.dry_run {
            return Ok(());
        }
        let lock = self.lock.ok_or(EngineError::LockRequired)?;
        self.registry
            .save(lock, &self.registry_path, self.opts.now)?;
        Ok(())
    }

    /// Creates the root and the empty hooks directory, and removes the
    /// half-written `.tmp-*` clones a killed run left behind.
    fn prepare_root(&mut self) -> Result<(), EngineError> {
        let io = |e: std::io::Error| EngineError::Io(e.to_string());
        std::fs::create_dir_all(&self.clone_root).map_err(io)?;
        std::fs::create_dir_all(&self.git.hooks).map_err(io)?;
        for item in std::fs::read_dir(&self.clone_root).map_err(io)? {
            let item = item.map_err(io)?;
            let name = item.file_name().to_string_lossy().into_owned();
            // `file_type` does not follow symlinks: a symlink named `.tmp-*`
            // is left alone.
            if name.starts_with(".tmp-") && item.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = std::fs::remove_dir_all(item.path());
                self.report.notes.push("stale_tmp_removed".to_owned());
            }
        }
        Ok(())
    }

    /// The union of every source's listing, deduped on a case-folded
    /// repo id (the same Azure DevOps GUID in two spellings is one repo).
    fn collect(&mut self, inputs: &[SourceListing]) -> BTreeMap<String, Desired> {
        let mut out: BTreeMap<String, Desired> = BTreeMap::new();
        for input in inputs {
            if input.source.role == Role::ClientCode {
                // Client code is never cloned; markers list it by URL only.
                continue;
            }
            match &input.listing {
                Err(why) => self.report.notes.push(format!(
                    "source_unavailable {} {}",
                    input.source.id,
                    why.reason()
                )),
                Ok(listing) => {
                    for repo in &listing.repos {
                        // Ids arrive normalized from the forge adapters.
                        let key = repo.forge_repo_id.clone();
                        let repo = repo.clone();
                        let slot = out.entry(key).or_insert_with(|| Desired {
                            repo,
                            sources: Vec::new(),
                        });
                        if !slot.sources.iter().any(|s| s.id == input.source.id) {
                            slot.sources.push(input.source.clone());
                        }
                    }
                }
            }
        }
        out
    }

    fn outcome(&self, d: &Desired, status: &'static str, detail: &str) -> Outcome {
        Outcome {
            repo: d.repo.forge_repo_id.clone(),
            name: d.repo.name.clone(),
            status,
            state: self
                .registry
                .entries
                .iter()
                .find(|e| e.forge_repo_id == d.repo.forge_repo_id)
                .map(|e| e.state),
            paths: Vec::new(),
            commits: Vec::new(),
            held_oid: String::new(),
            detail: detail.to_owned(),
            deleted: false,
            links_added: Vec::new(),
            links_removed: Vec::new(),
        }
    }

    fn auth_for(&mut self, d: &Desired) -> Result<Auth, String> {
        let mut last = "no_token".to_owned();
        for source in &d.sources {
            let runner = self.runner;
            let minted = self
                .tokens
                .entry(source.id.clone())
                .or_insert_with(|| mint_token(runner, source))
                .clone();
            match minted {
                Ok(auth) => return Ok(auth),
                Err(why) => last = why,
            }
        }
        Err(last)
    }

    fn process(&mut self, d: &Desired) -> Result<Outcome, EngineError> {
        let id = &d.repo.forge_repo_id;
        if !clone_url_ok(&d.repo.clone_url, self.opts.git) {
            return Ok(self.outcome(d, "refused", "clone_url_refused"));
        }
        if !branch_ok(&d.repo.default_branch) {
            return Ok(self.outcome(d, "refused", "bad_branch"));
        }
        let position = self
            .registry
            .entries
            .iter()
            .position(|e| &e.forge_repo_id == id);
        let clone_dir = self.clone_root.join(collection_name(id));
        let Some(idx) = position else {
            // The user's own checkout is waiting for `hub checkout add`:
            // neither clone nor take over an orphan while they decide.
            if self.candidates.contains(&collection_name(id)) {
                return Ok(self.outcome(d, "candidate", ""));
            }
            if self.opts.dry_run {
                return Ok(self.outcome(d, "would_clone", ""));
            }
            if exists(&clone_dir) {
                return self.take_over_orphan(d, &clone_dir);
            }
            return self.clone_new(d, None);
        };
        // An adopted checkout is checked first: it takes the adopted path
        // even when a clone root was later set above it, so it is never
        // cloned into, managed-updated or swept.
        let adopted = self.adopted_record(idx);
        // Sources and path checks come before anything is written.
        let entry_path_ok =
            adopted.is_some() || self.registry.entries[idx].path_is_under(&self.clone_root);
        if !entry_path_ok {
            return Ok(self.outcome(d, "path_outside_clone_root", ""));
        }
        if self.opts.dry_run {
            let dir = PathBuf::from(&self.registry.entries[idx].path);
            if adopted.is_some() {
                let status = if clones::is_work_tree(&dir) {
                    "would_fetch"
                } else {
                    "checkout_missing"
                };
                return Ok(self.outcome(d, status, ""));
            }
            let status = if is_clone_dir(&dir) {
                "would_fetch"
            } else {
                "would_clone"
            };
            return Ok(self.outcome(d, status, ""));
        }
        let before = self.registry.entries[idx].clone();
        let mut sources_changed = false;
        for s in &d.sources {
            if !self.registry.entries[idx].sources.contains(&s.id) {
                self.registry.entries[idx].add_source(&s.id);
                sources_changed = true;
            }
        }
        let dir = PathBuf::from(&self.registry.entries[idx].path);
        self.accept_landed = None;
        let mut result = if let Some(record) = &adopted {
            if real_dir(&dir) && clones::is_work_tree(&dir) {
                // The user's checkout keeps its own symlink setting.
                self.git.override_symlinks = false;
                let r = self.update(d, idx, Some(record));
                self.git.override_symlinks = true;
                r
            } else {
                Ok(self.outcome(d, "checkout_missing", "not_a_git_checkout"))
            }
        } else if !exists(&dir) {
            self.clone_new(d, Some(idx))
        } else if !is_clone_dir(&dir) {
            Ok(self.outcome(d, "clone_dir_occupied", "not_a_git_clone"))
        } else {
            self.update(d, idx, None)
        };
        // An `--accept` landing `update` already persisted is kept whatever
        // the rest of the range did, and reported with what it deleted.
        let accept_landed = self.accept_landed.take();
        if let (Some(deleted), Ok(o)) = (accept_landed, &mut result) {
            o.deleted |= deleted;
        }
        let progressed = accept_landed.is_some()
            || matches!(
                &result,
                Ok(o) if ["cloned", "updated", "unchanged", "held", "diverged", "dirty", "merge_failed", "accept_refused"].contains(&o.status)
            );
        if progressed {
            if sources_changed {
                self.persist()?;
            }
        } else if let Some(slot) = self
            .registry
            .entries
            .iter_mut()
            .find(|e| &e.forge_repo_id == id)
        {
            // Nothing was done for this repo: keep its entry as it was.
            *slot = before;
        }
        result
    }

    /// A clone directory with no registry entry (a run died between rename and
    /// registration, or the registry was lost): take it over only if its
    /// `origin` is exactly this repo's URL.
    fn take_over_orphan(&mut self, d: &Desired, dir: &Path) -> Result<Outcome, EngineError> {
        let origin = self
            .git
            .ok_text(dir, &["config", "--get", "remote.origin.url"])
            .unwrap_or_default();
        if !is_clone_dir(dir) || origin != d.repo.clone_url {
            return Ok(self.outcome(d, "clone_dir_occupied", "orphan_clone"));
        }
        if self.dirty(dir) {
            // Local edits in a clone we did not make: not ours to manage.
            return Ok(self.outcome(d, "clone_dir_occupied", "dirty_working_tree"));
        }
        self.report.notes.push("orphan_clone_adopted".to_owned());
        let digest = digest_of(&d.repo.clone_url);
        let mut entry = match Entry::new(
            &d.sources[0].id,
            &d.repo.forge_repo_id,
            &digest,
            d.source_tier(),
            dir,
        ) {
            Ok(e) => e,
            Err(e) => return Ok(self.outcome(d, "refused", &e.to_string())),
        };
        for s in &d.sources {
            entry.add_source(&s.id);
        }
        entry.progress.cloned = true;
        if !entry.path_is_under(&self.clone_root) {
            return Ok(self.outcome(d, "path_outside_clone_root", ""));
        }
        if let Err(e) = self.registry.upsert(entry) {
            return Ok(self.outcome(d, "refused", e.code()));
        }
        self.persist()?;
        let idx = self
            .registry
            .entries
            .iter()
            .position(|e| e.forge_repo_id == d.repo.forge_repo_id)
            .ok_or_else(|| EngineError::Io("registry entry vanished".to_owned()))?;
        self.update(d, idx, None)
    }

    /// The adopted record for entry `idx`: its collection is adopted and the
    /// entry's path is that record's checkout (as [`Env::adopted_entry`]).
    fn adopted_record(&self, idx: usize) -> Option<Record> {
        let entry = &self.registry.entries[idx];
        self.adopted
            .get(&entry.collection)
            .filter(|r| checkouts::same_path(Path::new(&r.path), Path::new(&entry.path)))
            .cloned()
    }

    /// Clone into `.tmp-<collection>` then rename into place, recording the
    /// pending entry first so a crash after the rename is reconciled.
    fn clone_new(&mut self, d: &Desired, existing: Option<usize>) -> Result<Outcome, EngineError> {
        let id = d.repo.forge_repo_id.clone();
        let collection = collection_name(&id);
        let final_dir = self.clone_root.join(&collection);
        let tmp = self.clone_root.join(format!(".tmp-{collection}"));
        let auth = match self.auth_for(d) {
            Ok(a) => a,
            Err(why) => return Ok(self.outcome(d, "clone_failed", &why)),
        };
        let previous = existing.map(|i| self.registry.entries[i].clone());
        let mut entry = match &previous {
            Some(e) => e.clone(),
            None => match Entry::new(
                &d.sources[0].id,
                &id,
                &digest_of(&d.repo.clone_url),
                d.source_tier(),
                &final_dir,
            ) {
                Ok(e) => e,
                Err(e) => return Ok(self.outcome(d, "refused", &e.to_string())),
            },
        };
        for s in &d.sources {
            entry.add_source(&s.id);
        }
        entry.progress.cloned = false;
        entry.state = State::Pending;
        // The write-or-delete guard: refuse before anything lands on disk.
        if !entry.path_is_under(&self.clone_root) {
            return Ok(self.outcome(d, "path_outside_clone_root", ""));
        }
        if let Err(e) = self.registry.upsert(entry) {
            return Ok(self.outcome(d, "refused", e.code()));
        }
        self.persist()?;
        let rollback = |engine: &mut Self| -> Result<(), EngineError> {
            match &previous {
                Some(prev) => engine.registry.upsert(prev.clone())?,
                None => engine.registry.entries.retain(|e| e.forge_repo_id != id),
            }
            engine.persist()
        };
        if exists(&tmp) {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        let tmp_text = tmp.to_string_lossy().into_owned();
        let out = self.git.run(
            Some(&self.clone_root),
            Some((&d.repo.clone_url, &auth)),
            &[
                "clone",
                "--quiet",
                "-c",
                "core.symlinks=false",
                "--no-recurse-submodules",
                "--single-branch",
                "--no-tags",
                "--branch",
                &d.repo.default_branch,
                "--",
                &d.repo.clone_url,
                &tmp_text,
            ],
        );
        if !out.ok {
            let _ = std::fs::remove_dir_all(&tmp);
            rollback(self)?;
            return Ok(self.outcome(d, "clone_failed", &out.stderr));
        }
        if exists(&final_dir) || std::fs::rename(&tmp, &final_dir).is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
            rollback(self)?;
            return Ok(self.outcome(d, "clone_failed", "rename_failed"));
        }
        // Registered `pending` + cloned until the marker and tier are read.
        let marker = read_marker(&self.git, &final_dir, "HEAD");
        let tier = d.tier_under(marker.marker_tier());
        let idx = self
            .registry
            .entries
            .iter()
            .position(|e| e.forge_repo_id == id)
            .ok_or_else(|| EngineError::Io("registry entry vanished".to_owned()))?;
        {
            let entry = &mut self.registry.entries[idx];
            entry.progress.cloned = true;
            entry.tier = tier;
            entry.state = State::Live;
            if let Err(e) = entry.refresh_paths() {
                entry.state = State::Held;
                self.persist()?;
                let detail = e.to_string();
                return Ok(self.outcome(d, "held", &detail));
            }
        }
        self.persist()?;
        Ok(self.outcome(d, "cloned", ""))
    }

    /// Whether `HEAD..target` changes anything at or under `code/`: a
    /// case-insensitive pathspec (uncapped, so it cannot be truncated away)
    /// plus the alias-normalized listing.
    fn touches_code(&self, dir: &Path, from: &str, target: &str) -> bool {
        let base = ["diff-tree", "-r", "-z", "--name-only", "--no-renames"];
        let narrow = self.git.run(
            Some(dir),
            None,
            &[base.as_slice(), &[from, target, "--", ":(icase)code"]].concat(),
        );
        if !narrow.ok || !narrow.stdout.is_empty() {
            return true;
        }
        let full = self.git.run(
            Some(dir),
            None,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                from,
                target,
                "--",
            ],
        );
        !full.ok || parse_changes(&full.stdout).iter().any(touches_code_dir)
    }

    /// Advances `refs/remotes/<remote>/<branch>` to a commit that is now in the
    /// working tree, so a fully synced hub reads as pushed. Never backward:
    /// a ref the user already fetched past `oid` (or one that is not an
    /// ancestor of it) is left alone, and the move is a compare-and-swap
    /// against the value checked. A failure leaves the ref behind, which
    /// only makes a later prune more cautious.
    fn land(&self, dir: &Path, remote: &str, branch: &str, oid: &str) {
        let name = format!("refs/remotes/{remote}/{branch}");
        let current = self
            .git
            .ok_text(dir, &["rev-parse", "--verify", "--quiet", &name])
            .filter(|c| !c.is_empty());
        let old = match current {
            None => String::new(),
            Some(c) if c == oid => return,
            Some(c) if self.is_ancestor(dir, &c, oid) => c,
            Some(_) => return,
        };
        // An empty old value means "must not exist yet".
        let _ = self
            .git
            .run(Some(dir), None, &["update-ref", &name, oid, &old]);
    }

    fn is_ancestor(&self, dir: &Path, older: &str, newer: &str) -> bool {
        self.git
            .run(
                Some(dir),
                None,
                &["merge-base", "--is-ancestor", older, newer],
            )
            .code
            == Some(0)
    }

    /// Whether `from..HEAD` deleted any file. Reads the whole range: the
    /// output is only tested for emptiness, so the capture cap cannot hide a
    /// deletion, and a failed or cut-off check counts as deleted.
    fn deleted_since(&self, dir: &Path, from: &str) -> bool {
        let out = self.git.run(
            Some(dir),
            None,
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--diff-filter=D",
                "--name-only",
                "-z",
                from,
                "HEAD",
                "--",
            ],
        );
        !out.ok || out.truncated || !out.stdout.is_empty()
    }

    /// Records, in the registry write that accompanies a landing, that the
    /// index must `cleanup` and re-index: a crash before the index step must
    /// not lose it.
    fn arm_reindex(&mut self, idx: usize) {
        let p = &mut self.registry.entries[idx].progress;
        p.cleanup_pending = true;
        p.indexed_update = false;
        p.indexed_embed = false;
    }

    /// Tracked files differ from HEAD (an unreadable status counts as dirty).
    fn dirty(&self, dir: &Path) -> bool {
        self.git
            .ok_text(dir, &["status", "--porcelain", "--untracked-files=no"])
            .is_none_or(|s| !s.is_empty())
    }

    /// The branch HEAD names is `refs/heads/<branch>` (not detached).
    fn on_branch(&self, dir: &Path, branch: &str) -> bool {
        self.git.ok_text(dir, &["symbolic-ref", "-q", "HEAD"])
            == Some(format!("refs/heads/{branch}"))
    }

    /// An adopted checkout is updated only on its default branch, and only
    /// when that branch tracks the hub: `branch.<b>.merge` is
    /// `refs/heads/<b>` and `branch.<b>.remote` names a remote whose URL
    /// matches the record's key. Returns the tracking remote's name. Reads
    /// config only.
    fn adopted_gate(
        &self,
        dir: &Path,
        branch: &str,
        record: &Record,
    ) -> Result<String, &'static str> {
        if !self.on_branch(dir, branch) {
            return Err("not_on_default_branch");
        }
        let get = |key: String| {
            self.git
                .ok_text(dir, &["config", "--get", &key])
                .unwrap_or_default()
        };
        let remote = get(format!("branch.{branch}.remote"));
        let merge = get(format!("branch.{branch}.merge"));
        if remote.is_empty() || remote == "." || merge != format!("refs/heads/{branch}") {
            return Err("not_tracking_hub");
        }
        let url = get(format!("remote.{remote}.url"));
        match repo_key::matches_url(std::slice::from_ref(&record.key), &url) {
            repo_key::Match::Exact(_) => Ok(remote),
            // `matches_url` already limits a path-only match to an ssh or
            // scp remote on a host the key does not name (the 1.4.0 code
            // clone rule). Writing into the user's checkout asks more: the
            // host must look like an `~/.ssh/config` alias (a single label,
            // as `github-work`), not a real host such as an internal
            // mirror, and no configured forge source may use it.
            repo_key::Match::PathOnly(_) if self.ssh_alias(&url) => Ok(remote),
            _ => Err("not_tracking_hub"),
        }
    }

    /// The remote's host is a single-label name no forge source uses.
    fn ssh_alias(&self, url: &str) -> bool {
        repo_key::canonicalize(url).is_ok_and(|k| {
            !k.host.is_empty()
                && !k.host.contains(['.', ':', '[', ']'])
                && !self.forge_hosts.contains(&k.host)
        })
    }

    /// What in `from..to` an adopted checkout never takes, even accepted:
    /// a symlink (mode 120000, either side) or a path whose `filter`
    /// attribute is `lfs` (at `to` or in the working tree). A listing that
    /// cannot be read whole counts as a symlink; attributes that cannot be
    /// read count as LFS.
    fn adopted_blocker(&self, d: &Desired, dir: &Path, from: &str, to: &str) -> Option<Outcome> {
        let listed = self.git.run(
            Some(dir),
            None,
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                from,
                to,
                "--",
            ],
        );
        if !listed.ok || listed.truncated {
            return Some(self.outcome(d, "symlink_in_update", "diff_unreadable"));
        }
        let changes = parse_changes(&listed.stdout);
        if changes
            .iter()
            .any(|c| c.old_mode == "120000" || c.new_mode == "120000")
        {
            return Some(self.outcome(d, "symlink_in_update", ""));
        }
        let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
        match self.lfs_in(dir, to, &paths) {
            Some(false) => None,
            Some(true) => Some(self.outcome(d, "lfs_in_update", "")),
            None => Some(self.outcome(d, "lfs_in_update", "check_attr_failed")),
        }
    }

    /// Whether any of `paths` has `filter=lfs`, by the attributes at `to`
    /// (`check-attr --source`, git 2.40+) and in the working tree. `None`
    /// when the working-tree check fails. Without `--source`, a range that
    /// changes a `.gitattributes` counts as LFS.
    fn lfs_in(&self, dir: &Path, to: &str, paths: &[&str]) -> Option<bool> {
        let lfs = |raw: &[u8]| {
            raw.split(|b| *b == 0)
                .collect::<Vec<_>>()
                .chunks(3)
                .any(|t| t.len() == 3 && t[2] == b"lfs")
        };
        let source = format!("--source={to}");
        let mut source_ok = true;
        for chunk in paths.chunks(64) {
            let at_target = self.git.run(
                Some(dir),
                None,
                &[
                    &["check-attr", "-z", source.as_str(), "filter", "--"][..],
                    chunk,
                ]
                .concat(),
            );
            if !at_target.ok {
                source_ok = false;
            } else if lfs(&at_target.stdout) {
                return Some(true);
            }
            let here = self.git.run(
                Some(dir),
                None,
                &[&["check-attr", "-z", "filter", "--"][..], chunk].concat(),
            );
            if !here.ok {
                return None;
            }
            if lfs(&here.stdout) {
                return Some(true);
            }
        }
        let attributes_changed = paths
            .iter()
            .any(|p| p.rsplit('/').next() == Some(".gitattributes"));
        Some(!source_ok && attributes_changed)
    }

    /// `merge --ff-only <oid>`. In an adopted checkout the branch, HEAD and
    /// a clean tree are re-checked first, right before the merge.
    ///
    /// Residual window: the re-check and the merge are separate git calls,
    /// so a branch switch, commit or edit landing between them is not seen
    /// here. git offers no atomic "merge only if HEAD is still X"; the
    /// merge's own `--ff-only` and untracked/dirty-file refusals are the
    /// last line. The window is milliseconds and needs a concurrent writer.
    fn ff_merge(
        &self,
        dir: &Path,
        branch: &str,
        adopted: bool,
        head: &str,
        oid: &str,
    ) -> Result<(), (&'static str, &'static str)> {
        if adopted {
            if !self.on_branch(dir, branch) {
                return Err(("not_on_default_branch", ""));
            }
            let now = self
                .git
                .ok_text(dir, &["rev-parse", "--verify", "HEAD^{commit}"]);
            if now.as_deref() != Some(head) {
                return Err(("merge_failed", "head_changed"));
            }
            if self.dirty(dir) {
                return Err(("dirty", "dirty_working_tree"));
            }
        }
        let merged = self.git.run(
            Some(dir),
            None,
            &[
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--quiet",
                "--no-edit",
                oid,
            ],
        );
        if merged.ok {
            Ok(())
        } else {
            Err(("merge_failed", "ff_only_failed"))
        }
    }

    /// Records in `hub-checkouts.json` the commit an adopted checkout now
    /// sits at. An unreadable map is noted and left alone.
    fn record_landed(&mut self, collection: &str, oid: &str) -> Result<(), EngineError> {
        if self.opts.dry_run {
            return Ok(());
        }
        let lock = self.lock.ok_or(EngineError::LockRequired)?;
        let mut map = match checkouts::Checkouts::load(&self.checkouts_path) {
            Ok(m) => m,
            Err(e) => {
                self.report
                    .notes
                    .push(format!("hub_checkouts_unreadable {}", e.code()));
                return Ok(());
            }
        };
        let current = map.adopted_for(collection).map(|r| r.landed_oid.clone());
        if current.as_deref() != Some(oid) && map.set_landed(collection, oid) {
            // The commit is already in the tree: a failed save must not
            // stop the sync before the registry is saved. The next sync
            // records it again (an up-to-date checkout records HEAD).
            if let Err(e) = map.save(lock, &self.checkouts_path) {
                self.report
                    .notes
                    .push(format!("landed_oid_unsaved {}", e.code()));
            }
        }
        if let Some(r) = self.adopted.get_mut(collection) {
            r.landed_oid = oid.to_owned();
        }
        Ok(())
    }

    fn update(
        &mut self,
        d: &Desired,
        idx: usize,
        adopted: Option<&Record>,
    ) -> Result<Outcome, EngineError> {
        let id = d.repo.forge_repo_id.clone();
        let dir = PathBuf::from(&self.registry.entries[idx].path);
        let url = d.repo.clone_url.as_str();
        // Set only at clone, never edited: a listing that now points
        // elsewhere is reported and left alone.
        let original = self.registry.entries[idx].clone();
        if original.remote_digest != digest_of(url) {
            return Ok(self.outcome(d, "remote_changed", ""));
        }
        let branch = d.repo.default_branch.clone();
        // The user's checkout: branch and tracking are checked before
        // anything is fetched or accepted.
        let remote = match adopted {
            Some(record) => match self.adopted_gate(&dir, &branch, record) {
                Ok(remote) => remote,
                Err(status) => return Ok(self.outcome(d, status, "")),
            },
            None => "origin".to_owned(),
        };
        let auth = match self.auth_for(d) {
            Ok(a) => a,
            Err(why) => return Ok(self.outcome(d, "fetch_failed", &why)),
        };
        // The fetch lands in FETCH_HEAD only: `refs/remotes/origin/<b>` moves
        // only when a commit lands in the working tree (see `land`), so a hub
        // holding protected-path commits does not advertise them as "behind"
        // in `git status`. A destination-less refspec also cannot be rejected
        // as non-fast-forward after an upstream force-push (the effect a `+`
        // refspec has for a tracking ref): we judge divergence ourselves with
        // `merge-base --is-ancestor`, and report `diverged` instead of failing
        // the fetch.
        let refspec = format!("refs/heads/{branch}");
        let fetched = self.git.run(
            Some(&dir),
            Some((url, &auth)),
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                url,
                &refspec,
            ],
        );
        if !fetched.ok {
            return Ok(self.outcome(d, "fetch_failed", &fetched.stderr));
        }
        // FETCH_HEAD and HEAD are resolved once: every later step (ancestry,
        // diff, markers, merge) names these oids, so a FETCH_HEAD rewritten
        // meanwhile is never merged.
        let (Some(mut head), Some(target)) = (
            self.git
                .ok_text(&dir, &["rev-parse", "--verify", "HEAD^{commit}"]),
            self.git
                .ok_text(&dir, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"]),
        ) else {
            return Ok(self.outcome(d, "fetch_failed", "unresolvable_head"));
        };
        let is_adopted = adopted.is_some();
        // A managed clone records divergence; the user's checkout is only
        // reported on.
        let diverged = |engine: &mut Self| {
            if is_adopted {
                Ok(engine.outcome(d, "diverged", ""))
            } else {
                engine.set_state(d, idx, State::Diverged, "diverged", "")
            }
        };
        if is_adopted && head != target && self.is_ancestor(&dir, &target, &head) {
            return Ok(self.outcome(d, "ahead", ""));
        }
        let pre_head = head.clone();
        let mut pin_deleted = false;
        let mut entry = original.clone();
        let mut moved = false;
        // `--accept` confirms exactly the commit that was reported held, and
        // only while that commit is still part of the remote's history.
        let pinned = entry.state == State::Held
            && !entry.held_oid.is_empty()
            && self.opts.accept_holds.iter().any(|a| accepts(a, &entry));
        if pinned {
            let held = entry.held_oid.clone();
            if held != target && !self.is_ancestor(&dir, &held, &target) {
                return Ok(self.outcome(d, "accept_refused", "held_commit_not_ancestor"));
            }
            if head != held && self.touches_code(&dir, &head, &held) {
                // Accepting would write into the hub's `code/`, where client
                // clones live. The hold stays; the fix is upstream.
                return Ok(self.outcome(d, "accept_refused", "code_dir_change"));
            }
            if head != held {
                if !self.is_ancestor(&dir, &head, &held) {
                    return diverged(self);
                }
                if is_adopted {
                    if let Some(o) = self.adopted_blocker(d, &dir, &head, &held) {
                        return Ok(o);
                    }
                }
                if self.dirty(&dir) {
                    return Ok(self.outcome(d, "dirty", "dirty_working_tree"));
                }
                if let Err((status, detail)) =
                    self.ff_merge(&dir, &branch, is_adopted, &head, &held)
                {
                    return Ok(self.outcome(d, status, detail));
                }
                head = held.clone();
                moved = true;
            }
            // What was confirmed is now in place, with its tier; the rest of
            // the fetch is judged afresh below.
            let confirmed = read_marker(&self.git, &dir, &head);
            let tier = d.tier_under(confirmed.marker_tier());
            if moved && self.deleted_since(&dir, &pre_head) {
                pin_deleted = true;
                self.arm_reindex(idx);
            }
            if moved {
                // The checkout moved: re-index it even if the rest of the
                // range is then held or blocked.
                let p = &mut self.registry.entries[idx].progress;
                p.indexed_update = false;
                p.indexed_embed = false;
            }
            let slot = &mut self.registry.entries[idx];
            slot.tier = tier;
            slot.held_oid.clear();
            // The hold is settled; what follows is judged afresh and may
            // hold again.
            if slot.state == State::Held && slot.refresh_paths().is_ok() {
                slot.state = State::Live;
            }
            entry = slot.clone();
            self.persist()?;
            self.accept_landed = Some(pin_deleted);
            self.land(&dir, &remote, &branch, &head);
            if is_adopted {
                self.record_landed(&original.collection, &head)?;
            }
        }
        let same = head == target;
        if !same && !self.is_ancestor(&dir, &head, &target) {
            return diverged(self);
        }
        if is_adopted && !same {
            if let Some(o) = self.adopted_blocker(d, &dir, &head, &target) {
                return Ok(o);
            }
        }
        let mut commits = Vec::new();
        let mut changes = Vec::new();
        let mut truncated = false;
        if !same {
            let listed = self.git.run(
                Some(&dir),
                None,
                &[
                    "diff-tree",
                    "-r",
                    "-z",
                    "--raw",
                    "--no-renames",
                    "--no-abbrev",
                    &head,
                    &target,
                    "--",
                ],
            );
            if !listed.ok {
                return Ok(self.outcome(d, "fetch_failed", "diff_failed"));
            }
            truncated = listed.truncated;
            changes = parse_changes(&listed.stdout);
            let max = format!("--max-count={MAX_COMMITS_REPORTED}");
            let range = format!("{head}..{target}");
            commits = self
                .git
                .ok_text(&dir, &["rev-list", &max, &range])
                .unwrap_or_default()
                .lines()
                .map(|l| l.chars().take(12).collect())
                .collect();
        }
        let old_marker = read_marker(&self.git, &dir, &head);
        let new_marker = if same {
            read_marker(&self.git, &dir, &head)
        } else {
            read_marker(&self.git, &dir, &target)
        };
        let new_tier = d.tier_under(new_marker.marker_tier());
        let tier_order = narrowing(entry.tier, new_tier);
        // A marker-only change is not held when it parses, keeps the same
        // links and does not widen the tier (a widening is held on its own).
        let links_of = |m: &MarkerState| match m {
            MarkerState::Absent => Some((Vec::new(), Vec::new())),
            MarkerState::Valid(m) => Some((m.code.clone(), m.client_shared.clone())),
            MarkerState::Invalid(_) => None,
        };
        let marker_exempt = match (links_of(&old_marker), links_of(&new_marker)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        let agents_exempt = self.opts.verified_hubs.contains(&id);
        // Engagement client clones live under the hub's ignored `code/`; a
        // hub push must never reach into them.
        let code_dir_change = changes.iter().any(touches_code_dir);
        let held_paths: Vec<String> = changes
            .iter()
            .filter(|c| !(marker_exempt && c.path == MARKER_FILE && c.new_mode != "120000"))
            .filter(|c| touches_code_dir(c) || is_held_change(c, &self.patterns, agents_exempt))
            .map(|c| sanitize_path(&c.path))
            .collect();
        let mut reasons = Vec::new();
        let protected = changes.iter().any(|c| {
            !touches_code_dir(c)
                && (!marker_exempt || c.path != MARKER_FILE || c.new_mode == "120000")
                && is_held_change(c, &self.patterns, agents_exempt)
        });
        if protected {
            reasons.push("protected_paths");
        }
        if code_dir_change {
            reasons.push("code_dir_change");
        }
        // A listing cut off at the capture cap cannot be proven clean.
        if truncated {
            reasons.push("diff_too_large");
        }
        if tier_order == std::cmp::Ordering::Less {
            reasons.push("tier_widened");
        }
        // Narrowing takes effect immediately, even while the update is held.
        let narrowed = tier_order == std::cmp::Ordering::Greater;
        if !reasons.is_empty() {
            let slot = &mut self.registry.entries[idx];
            slot.state = State::Held;
            slot.held_oid = target;
            if narrowed {
                slot.tier = new_tier;
            }
            self.persist()?;
            let held_oid = self.registry.entries[idx].held_oid.clone();
            let mut o = self.outcome(d, "held", &reasons.join(","));
            o.held_oid = held_oid;
            o.paths = held_paths;
            o.commits = commits;
            o.deleted = pin_deleted;
            // An invalid marker follows no link, so for the report it lists
            // none: a held fix of a broken marker shows every link it adds.
            let shown_links = |m: &MarkerState| links_of(m).unwrap_or_default();
            (o.links_added, o.links_removed) =
                link_diff(&shown_links(&old_marker), &shown_links(&new_marker));
            return Ok(o);
        }
        if !same {
            if self.dirty(&dir) {
                return Ok(self.outcome(d, "dirty", "dirty_working_tree"));
            }
            if let Err((status, detail)) = self.ff_merge(&dir, &branch, is_adopted, &head, &target)
            {
                return Ok(self.outcome(d, status, detail));
            }
        }
        // The commit is in the working tree (same, or just fast-forwarded):
        // only now does the tracking ref advance (in an adopted checkout,
        // the tracking remote's, which the gate proved is the hub).
        self.land(&dir, &remote, &branch, &target);
        if is_adopted {
            self.record_landed(&original.collection, &target)?;
        }
        // Judge the whole range this run landed, accepted hold included.
        let deleted_landed = pin_deleted
            || (self
                .git
                .ok_text(&dir, &["rev-parse", "--verify", "HEAD^{commit}"])
                != Some(pre_head.clone())
                && self.deleted_since(&dir, &pre_head));
        if deleted_landed {
            self.arm_reindex(idx);
        }
        {
            let slot = &mut self.registry.entries[idx];
            slot.tier = new_tier;
            slot.state = State::Live;
            slot.held_oid.clear();
            slot.progress.cloned = true;
            if let Err(e) = slot.refresh_paths() {
                slot.state = State::Held;
                slot.held_oid = target;
                let detail = e.to_string();
                let held_oid = slot.held_oid.clone();
                self.persist()?;
                let mut o = self.outcome(d, "held", &detail);
                o.held_oid = held_oid;
                return Ok(o);
            }
        }
        if self.registry.entries[idx] != original {
            self.persist()?;
        }
        let mut o = self.outcome(
            d,
            if same && !moved {
                "unchanged"
            } else {
                "updated"
            },
            "",
        );
        o.commits = commits;
        o.deleted = deleted_landed;
        Ok(o)
    }

    fn set_state(
        &mut self,
        d: &Desired,
        idx: usize,
        state: State,
        status: &'static str,
        detail: &str,
    ) -> Result<Outcome, EngineError> {
        if self.registry.entries[idx].state != state {
            self.registry.entries[idx].state = state;
            self.persist()?;
        }
        Ok(self.outcome(d, status, detail))
    }
}

pub(crate) fn digest_of(url: &str) -> String {
    format!("sha256:{}", sha256::hex(url.as_bytes()))
}

pub(crate) fn accepts(arg: &str, entry: &Entry) -> bool {
    arg.eq_ignore_ascii_case(&entry.forge_repo_id) || arg.eq_ignore_ascii_case(&entry.collection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(policy: GitPolicy) -> Git {
        Git {
            policy,
            hooks: PathBuf::from("/empty-hooks"),
            limit: Duration::from_secs(5),
            cap: MAX_GIT_CAPTURE,
            override_symlinks: true,
        }
    }

    fn env_of(cmd: &Command) -> BTreeMap<String, Option<String>> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn env_treats_an_entry_as_adopted_only_at_the_records_path() {
        use super::super::checkouts::{AdoptedBy, MatchKind, RecordState};
        let id = normalize_repo_id("github:github.com:7");
        let base = std::env::temp_dir().join("loam-env-adopted");
        let entry = Entry::new("s", &id, "", Tier::Org, &base.join("mine")).unwrap();
        let record = Record {
            state: RecordState::Adopted,
            path: entry.path.clone(),
            collection: entry.collection.clone(),
            key: super::super::repo_key::canonicalize("https://github.com/a/b").unwrap(),
            matched: MatchKind::Exact,
            adopted_by: AdoptedBy::Add,
            adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
            superseded_note_shown: false,
            clone_url: "https://github.com/a/b.git".to_owned(),
            landed_oid: String::new(),
        };
        let mut env = Env {
            clone_root: base.join("clones"),
            registry_path: base.join("hubs").join("registry.json"),
            ..Env::default()
        };
        // Empty sets: nothing is adopted or waiting (today's behaviour).
        assert!(env.adopted_entry(&entry).is_none());
        assert!(!env.is_candidate(&entry.collection));
        assert_eq!(
            env.checkouts_path(),
            base.join("hubs").join(checkouts::FILE_NAME)
        );
        env.adopted.insert(entry.collection.clone(), record.clone());
        env.candidates.insert("hub-0123abcd".to_owned());
        assert_eq!(env.adopted_entry(&entry), Some(&record));
        assert!(env.is_candidate("hub-0123abcd"));
        // The same collection pointing elsewhere is not the adopted checkout.
        let moved = Entry::new("s", &id, "", Tier::Org, &base.join("clones/x")).unwrap();
        assert!(env.adopted_entry(&moved).is_none());
    }

    #[test]
    fn list_all_never_lists_or_runs_for_client_code_sources() {
        use super::super::config;
        use std::sync::Mutex;
        struct Recorder(Mutex<Vec<Vec<String>>>);
        impl ForgeRunner for Recorder {
            fn run(
                &self,
                _program: &str,
                args: &[String],
                _env: &[(String, String)],
            ) -> Result<String, Fail> {
                self.0.lock().unwrap().push(args.to_vec());
                Ok("[]".to_owned())
            }
        }
        let text = r#"{"hub":{"sources":[
            {"id":"ours","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"prefix:hub","tier":"engagement"},
            {"id":"cc","forge":"github","host":"github.com","scope":"clientorg","account":"carol","role":"client-code","match":"none","tier":"engagement","engagement":"ours/hub-1"}
        ]}}"#;
        let cfg = config::parse(text).unwrap();
        let runner = Recorder(Mutex::new(Vec::new()));
        let (listings, _) = list_all(&runner, &cfg, &MarkerCache::default());
        let ids: Vec<&str> = listings.iter().map(|l| l.source.id.as_str()).collect();
        assert_eq!(ids, ["ours"]);
        assert!(runner.0.lock().unwrap().iter().all(|args| !args
            .iter()
            .any(|a| a.contains("clientorg") || a.contains("carol"))));
    }

    #[test]
    fn protected_paths_embedded_list_equals_the_file() {
        let file = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../skills/loam-using/references/protected-paths.txt"),
        )
        .unwrap();
        let parsed: Vec<&str> = file
            .lines()
            .map(|l| l.trim_end_matches('\r').trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(protected_paths(), parsed);
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn token_rides_only_in_a_url_scoped_config_env_never_argv() {
        let g = git(GitPolicy::production());
        let auth = Auth::basic("x-access-token", "ghs_SECRET");
        let url = "https://github.com/acme/hub.git";
        let cmd = g.command(
            None,
            Some((url, &auth)),
            &["fetch", "--", url, "refs/heads/main"],
        );
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!argv
            .iter()
            .any(|a| a.contains("SECRET") || a.contains(&auth.secrets[1])));
        assert!(!argv
            .iter()
            .any(|a| a.to_lowercase().contains("extraheader")));
        let env = env_of(&cmd);
        assert_eq!(env["GIT_CONFIG_COUNT"].as_deref(), Some("1"));
        assert_eq!(
            env["GIT_CONFIG_KEY_0"].as_deref(),
            Some("http.https://github.com/acme/hub.git.extraHeader")
        );
        assert!(env["GIT_CONFIG_VALUE_0"]
            .as_deref()
            .unwrap()
            .contains(&auth.secrets[1]));
        assert!(!env.contains_key("GIT_ASKPASS") || env["GIT_ASKPASS"].is_none());
        assert_eq!(env["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
        assert_eq!(env["GCM_INTERACTIVE"].as_deref(), Some("never"));
    }

    #[test]
    fn every_call_carries_the_hardening_settings() {
        let args = git(GitPolicy::production()).config_args().join(" ");
        for want in [
            "core.hooksPath=/empty-hooks",
            "core.fsmonitor=false",
            "credential.helper=",
            "protocol.allow=never",
            "protocol.https.allow=always",
            "submodule.recurse=false",
            "filter.lfs.smudge=",
            "core.longpaths=true",
            "core.askPass=",
            "core.symlinks=false",
            "http.sslVerify=true",
            "http.followRedirects=false",
            "transfer.fsckObjects=true",
        ] {
            assert!(args.contains(want), "missing {want}");
        }
        assert!(!args.contains("protocol.file.allow"));
        assert!(git(GitPolicy::hermetic())
            .config_args()
            .join(" ")
            .contains("protocol.file.allow=always"));
    }

    #[test]
    fn redaction_drops_secrets_and_authorization_lines() {
        let secrets = vec!["tok123".to_owned(), "dG9r".to_owned()];
        let text = "fatal: bad tok123\nAuthorization: Basic dG9r\nremote: dG9r end\u{7}";
        let out = redact(text, &secrets);
        assert!(
            !out.contains("tok123")
                && !out.contains("dG9r")
                && !out.to_lowercase().contains("authorization")
        );
        assert!(!out.contains('\u{7}'));
    }

    #[test]
    fn url_and_branch_gates() {
        let p = GitPolicy::production();
        assert!(clone_url_ok("https://github.com/a/b.git", p));
        for bad in [
            "http://github.com/a/b.git",
            "ssh://git@github.com/a/b.git",
            "git@github.com:a/b.git",
            "https://user:pw@github.com/a/b.git",
            "file:///tmp/x",
            "ext::sh -c id",
            "-oProxyCommand=x",
            "https://a b/c",
            "",
        ] {
            assert!(!clone_url_ok(bad, p), "{bad}");
        }
        assert!(branch_ok("release/1.0") && branch_ok("main"));
        for bad in [
            "", "-x", "a..b", "a b", "a:b", "x.lock", "/a", "a/", "a\u{7}",
        ] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn changes_parse_and_protected_matching_is_case_insensitive() {
        let raw = b":100644 100644 aaa bbb M\0.CLAUDE/x.json\0:000000 120000 000 ccc A\0link\0:100644 100644 a b M\0docs/a.md\0:100644 100644 a b M\0sub/Agents.md\0:100644 100644 a b M\0agents.MD\0";
        let changes = parse_changes(raw);
        assert_eq!(changes.len(), 5);
        let patterns = lowered_patterns();
        let held: Vec<bool> = changes
            .iter()
            .map(|c| is_held_change(c, &patterns, false))
            .collect();
        assert_eq!(held, [true, true, false, true, true]);
        // Verified: only the root file is exempt, never a nested one.
        let exempt: Vec<bool> = changes
            .iter()
            .map(|c| is_held_change(c, &patterns, true))
            .collect();
        assert_eq!(exempt, [true, true, false, true, false]);
    }

    fn held(path: &str) -> bool {
        let c = Change {
            path: path.to_owned(),
            old_mode: "100644".to_owned(),
            new_mode: "100644".to_owned(),
        };
        is_held_change(&c, &lowered_patterns(), false)
    }

    #[test]
    fn alias_spellings_of_protected_paths_are_held() {
        assert!(held("CLAUDE~1/settings.json"));
        assert!(held(".clau\u{200c}de/x"));
        assert!(held(".claude./x"));
        assert!(held(".claude /x"));
        assert!(held(".\u{feff}mcp.json"));
        assert!(held("a/.GITHUB~2/workflows/x.yml"));
        assert!(held(".github\u{ad}/workflows/ci.yml"));
        assert!(!held("docs/readme.md"));
        assert!(!held("wiki/a.b.md"));
    }

    #[test]
    fn drain_reports_truncation() {
        let data = vec![7u8; 20_000];
        let (kept, cut) = drain(Some(&data[..]), 100);
        assert_eq!((kept.len(), cut), (100, true));
        let (kept, cut) = drain(Some(&data[..]), 20_000);
        assert_eq!((kept.len(), cut), (20_000, false));
    }

    #[test]
    fn link_diff_ignores_respellings_and_never_repeats_raw_text() {
        let list = |code: &[&str]| -> (Vec<String>, Vec<String>) {
            (code.iter().map(|s| s.to_string()).collect(), Vec::new())
        };
        // `.git` and host case are respellings of the same repo.
        let (added, removed) = link_diff(
            &list(&["https://github.com/acme/app", "https://github.com/acme/old"]),
            &list(&[
                "https://GitHub.com/acme/app.git",
                "https://u:secret@github.com/acme/x",
            ]),
        );
        assert_eq!(added, ["refused:code_link_userinfo"]);
        assert_eq!(removed, ["https://github.com/acme/old"]);
        assert!(!format!("{added:?}{removed:?}").contains("secret"));
        // A broken marker made valid lists everything it adds.
        let (added, removed) = link_diff(&list(&[]), &list(&["https://github.com/acme/app"]));
        assert_eq!(added, ["https://github.com/acme/app"]);
        assert!(removed.is_empty());
    }
}
