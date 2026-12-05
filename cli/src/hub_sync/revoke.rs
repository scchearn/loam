//! Honest revocation, client-code cleanup and `--prune`.
//!
//! Run after `engine::sync` and `engagement::sync_code`, under the sync lock.
//!
//! Rules the code below keeps (every one guards a delete or a state change):
//! - A failed or unavailable listing changes nothing. A repo is a revocation
//!   candidate only when EVERY source that granted it gave a complete listing
//!   that omits it.
//! - A candidate is probed with a hardened, token-scoped `git ls-remote` that
//!   writes nothing. A probe that is refused (not found, forbidden,
//!   authentication failed) counts once per run in the persisted `refusals`;
//!   a probe that succeeds means the repo is still readable (hub:
//!   `unmatched`, counter reset); anything else (timeout, DNS, no token)
//!   changes nothing. Two refused runs in a row revoke; any success resets.
//! - Blast-radius cap: more than `revoke_max` repos, or more than
//!   `revoke_percent` of a source's registered repos (when more than one),
//!   in one run revokes none until `--accept-revocations <source>`.
//! - Revocation keeps the registry entry with `state: revoked`, clears the
//!   index (`index::unindex`) and leaves the clone. Only `--prune` deletes a
//!   hub clone, and only then is the entry removed.
//! - Client code clones are deleted at revocation only when clean (no
//!   uncommitted or untracked files, no stash, every local branch equal to
//!   or behind its upstream); a dirty one is kept, recorded `revoked` and
//!   reported. It is never deleted, not even under `--prune` (which refuses
//!   with the path): the user removes it by hand.
//! - Every delete passes the registry's `path_is_under` (or an equivalent
//!   canonical check for `code/` children), a layout check, and a canonical
//!   re-check immediately before removal. Symlinks are never followed: a
//!   link is removed as a link and a tree walk never enters one.
//! - Read-only attributes (Windows pack files) are cleared and the delete
//!   retried once; a partial delete is reported and the entry kept.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::config::{normalize, Role, Source};
use super::engagement::{CodeReport, CODE_DIR};
use super::engine::{
    clone_url_ok, digest_of, exists, is_clone_dir, mint_token, Auth, EngineError, Env, Git,
    Options, SourceListing,
};
use super::forge::ForgeRunner;
use super::index::{unindex, QmdRunner};
use super::registry::{is_code_dir_name, CodeLinkRecord, Registry, State, SyncLock};

/// Printed whenever access was revoked.
pub const CLAW_BACK_NOTICE: &str =
    "Already-cloned content and backups cannot be clawed back; treat a revoked clone as compromised.";

/// Consecutive refused runs that revoke.
const REVOKE_AFTER: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokeOutcome {
    /// The hub's registry id.
    pub repo: String,
    /// The client code link (canonical URL) for client-clone outcomes.
    pub link: Option<String>,
    /// Hubs: `would_probe`, `refused`, `unmatched`, `probe_inconclusive`,
    /// `probe_skipped`, `revoked`, `revocation_capped`, `pruned`,
    /// `would_prune`, `prune_refused`, `prune_partial`, `prune_unindex_pending`.
    /// Client clones: `client_refused`, `client_unlisted_readable`,
    /// `client_revoked_deleted`, `client_revoked_kept_dirty`,
    /// `client_delete_failed`, `client_pruned`, `client_would_prune`.
    pub status: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevokeReport {
    pub outcomes: Vec<RevokeOutcome>,
    /// `(source id, reason)` for every source whose listing failed.
    pub unavailable: Vec<(String, String)>,
    /// `source_not_in_run`, `stale_tmp_removed`, `accept_revocations_needed <id>`...
    pub notes: Vec<String>,
}

impl RevokeReport {
    /// An unavailable source makes the run exit non-zero.
    pub fn exit_nonzero(&self) -> bool {
        !self.unavailable.is_empty()
    }

    /// Whether any hub or client clone was revoked this run.
    pub fn revoked_any(&self) -> bool {
        self.outcomes.iter().any(|o| {
            matches!(
                o.status,
                "revoked"
                    | "client_revoked_deleted"
                    | "client_revoked_kept_dirty"
                    | "client_delete_failed"
            )
        })
    }

    /// The honesty line the CLI prints when anything was revoked.
    pub fn notice(&self) -> Option<&'static str> {
        self.revoked_any().then_some(CLAW_BACK_NOTICE)
    }
}

/// Whether `n` revocations against a source of `total` registered repos trip
/// the cap.
fn capped(n: usize, total: usize, opts: &Options) -> bool {
    n > opts.revoke_max
        || (n > 1 && (n as u64) * 100 > u64::from(opts.revoke_percent) * (total as u64))
}

/// Whether git's stderr is the forge's "no such repository" answer, as
/// opposed to anything that proves nothing about access (401/403, SAML/SSO,
/// OAuth App restrictions, IP allow-lists, proxies, expired tokens, DNS,
/// timeouts). Only git's fixed formats count, matched after the URL has been
/// stripped from the text, so a repo name cannot forge a match:
/// `remote: Repository not found`, `fatal: repository '<url>' not found`,
/// `fatal: unable to access '<url>': The requested URL returned error: 404`
/// and a `remote:` `TF401019`. The local-path form "does not appear to be a
/// git repository" counts only under the hermetic (file protocol) policy.
fn refused(stderr: &str, url: &str, hermetic: bool) -> bool {
    let mut s = stderr.to_ascii_lowercase();
    let base = url.to_ascii_lowercase();
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix(".git").unwrap_or(base);
    if !base.is_empty() {
        s = s.replace(base, "");
    }
    let after = |text: &str, head: &str, tail: &str| {
        text.find(head)
            .is_some_and(|at| text[at + head.len()..].contains(tail))
    };
    s.contains("remote: repository not found")
        || after(&s, "fatal: repository '", "' not found")
        || (s.contains("fatal: unable to access '")
            && s.trim_end()
                .ends_with("the requested url returned error: 404"))
        || (s.contains("remote:") && s.contains("tf401019"))
        || (hermetic && s.contains("does not appear to be a git repository"))
}

/// Outcome of counting one refusal.
enum Counted {
    /// The refusal counted; the new total.
    Counted(u32),
    /// Too soon after the first one: not counted.
    Waiting,
}

/// Counts a refusal. The first starts a streak (time recorded); the second
/// counts only once `gap` has passed since the first.
fn count_refusal(
    refusals: &mut u32,
    first: &mut String,
    now: chrono::DateTime<chrono::FixedOffset>,
    gap: std::time::Duration,
) -> Counted {
    if *refusals >= REVOKE_AFTER {
        *refusals = refusals.saturating_add(1);
        return Counted::Counted(*refusals);
    }
    if *refusals == 0 {
        *refusals = 1;
        *first = now.to_rfc3339();
        return Counted::Counted(1);
    }
    let elapsed = chrono::DateTime::parse_from_rfc3339(first)
        .ok()
        .and_then(|t| (now - t).to_std().ok());
    match elapsed {
        Some(d) if d >= gap => {
            *refusals += 1;
            Counted::Counted(*refusals)
        }
        Some(_) => Counted::Waiting,
        None => {
            // An unreadable or future first stamp restarts the streak.
            *first = now.to_rfc3339();
            Counted::Waiting
        }
    }
}

enum Probe {
    Readable,
    Refused,
    Inconclusive(String),
}

/// Revokes, cleans up client clones and prunes. `lock` is required unless
/// `opts.dry_run`; a dry run probes nothing, writes nothing and deletes
/// nothing.
#[allow(clippy::too_many_arguments)]
pub fn revoke<R: ForgeRunner, Q: QmdRunner>(
    runner: &R,
    qmd: &Q,
    env: &Env,
    lock: Option<&SyncLock>,
    registry: &mut Registry,
    inputs: &[SourceListing],
    code: &CodeReport,
    opts: &Options,
) -> Result<RevokeReport, EngineError> {
    if lock.is_none() && !opts.dry_run {
        return Err(EngineError::LockRequired);
    }
    let clone_root = normalize(&env.clone_root);
    let hooks = clone_root.join(".nohooks");
    let mut pass = Pass {
        runner,
        qmd,
        git: Git::new(opts.git, hooks.clone(), opts.git_timeout, opts.capture_cap),
        scan: Git::new(opts.git, hooks, opts.git_timeout, 64 * 1024 * 1024),
        clone_root,
        registry_path: env.registry_path.clone(),
        lock,
        opts,
        tokens: BTreeMap::new(),
        report: RevokeReport::default(),
        revoked_hubs: BTreeSet::new(),
        revoked_links: BTreeSet::new(),
    };
    if opts.dry_run {
        // Not even in-memory state changes in a dry run.
        let mut copy = registry.clone();
        pass.run(&mut copy, inputs, code)?;
    } else {
        pass.run(registry, inputs, code)?;
    }
    Ok(pass.report)
}

struct Pass<'a, R: ForgeRunner, Q: QmdRunner> {
    runner: &'a R,
    qmd: &'a Q,
    git: Git,
    /// Same hardened git with a larger capture, for `ls-files -v`.
    scan: Git,
    clone_root: PathBuf,
    registry_path: PathBuf,
    lock: Option<&'a SyncLock>,
    opts: &'a Options,
    tokens: BTreeMap<String, Result<Auth, String>>,
    report: RevokeReport,
    /// Revoked in THIS run: never deleted in the same pass.
    revoked_hubs: BTreeSet<String>,
    revoked_links: BTreeSet<(String, String)>,
}

/// Why a delete did not happen.
enum Gone {
    /// A guard said no; nothing was touched.
    Refused(&'static str),
    /// The delete started and did not finish.
    Partial(String),
}

/// `path` is its own canonical form (no symlink component, no `..`), sits
/// strictly under `root`, with case-exact segments.
fn guarded(path: &Path, root: &Path) -> bool {
    let (real, root) = (normalize(path), normalize(root));
    path.is_absolute()
        && !path.components().any(|c| matches!(c, Component::ParentDir))
        && real == path
        && real.starts_with(&root)
        && real != root
}

#[cfg(unix)]
fn make_writable(path: &Path, meta: &fs::Metadata) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if meta.is_dir() { 0o700 } else { 0o600 };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn make_writable(path: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    let _ = fs::set_permissions(path, perms);
}

/// The device a path lives on (Unix); `None` elsewhere.
#[cfg(unix)]
fn device_of(meta: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.dev())
}

#[cfg(not(unix))]
fn device_of(_: &fs::Metadata) -> Option<u64> {
    None
}

/// Clears read-only bits under `path`, never following a symlink and never
/// leaving the starting device.
fn clear_readonly(path: &Path, dev: Option<u64>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || device_of(&meta) != dev {
        return;
    }
    make_writable(path, &meta);
    if meta.is_dir() {
        if let Ok(rd) = fs::read_dir(path) {
            for item in rd.flatten() {
                clear_readonly(&item.path(), dev);
            }
        }
    }
}

/// Removes the tree at `path` without entering a symlink or another device;
/// returns the first thing it could not remove.
fn walk_remove(path: &Path, dev: Option<u64>) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return fs::remove_file(path)
            .or_else(|_| fs::remove_dir(path))
            .map_err(|e| e.to_string());
    }
    if !meta.is_dir() {
        return fs::remove_file(path).map_err(|e| e.to_string());
    }
    if device_of(&meta) != dev {
        return Err("crosses_device".to_owned());
    }
    let mut first_err: Option<String> = None;
    for item in fs::read_dir(path).map_err(|e| e.to_string())? {
        let item = item.map_err(|e| e.to_string())?;
        if let Err(e) = walk_remove(&item.path(), dev) {
            first_err.get_or_insert(e);
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    fs::remove_dir(path).map_err(|e| e.to_string())
}

/// Removes `path`: a symlink as a link, a directory as a tree that never
/// enters a link or crosses a device, retrying once after clearing
/// read-only bits.
fn delete_tree(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let dev = device_of(&meta);
    if walk_remove(path, dev).is_ok() {
        return Ok(());
    }
    clear_readonly(path, dev);
    walk_remove(path, dev)
}

impl<R: ForgeRunner, Q: QmdRunner> Pass<'_, R, Q> {
    fn persist(&self, registry: &mut Registry) -> Result<(), EngineError> {
        if self.opts.dry_run {
            return Ok(());
        }
        let lock = self.lock.ok_or(EngineError::LockRequired)?;
        registry.save(lock, &self.registry_path, self.opts.now)?;
        Ok(())
    }

    fn say(&mut self, repo: &str, link: Option<&str>, status: &'static str, detail: String) {
        self.report.outcomes.push(RevokeOutcome {
            repo: repo.to_owned(),
            link: link.map(str::to_owned),
            status,
            detail,
        });
    }

    fn run(
        &mut self,
        registry: &mut Registry,
        inputs: &[SourceListing],
        code: &CodeReport,
    ) -> Result<(), EngineError> {
        for input in inputs {
            if let Err(why) = &input.listing {
                self.report
                    .unavailable
                    .push((input.source.id.clone(), why.reason().to_owned()));
            }
        }
        if !self.opts.dry_run {
            self.sweep_tmp(registry, code);
            self.retry_unindex(registry)?;
        }
        self.hubs(registry, inputs)?;
        self.clients(registry, inputs, code)?;
        self.report_kept(registry);
        if self.opts.prune {
            self.prune(registry)?;
        }
        Ok(())
    }

    // -- probing ---------------------------------------------------------

    fn token(&mut self, source: &Source) -> Result<Auth, String> {
        let runner = self.runner;
        self.tokens
            .entry(source.id.clone())
            .or_insert_with(|| mint_token(runner, source))
            .clone()
    }

    fn origin_of(&self, dir: &Path) -> Option<String> {
        self.git
            .ok_text(dir, &["config", "--get", "remote.origin.url"])
    }

    /// `ls-remote` from the loam-owned clone root (never inside the clone),
    /// with the first source that yields a token.
    fn probe(&mut self, url: &str, sources: &[&Source]) -> Probe {
        if !clone_url_ok(url, self.opts.git) {
            return Probe::Inconclusive("clone_url_refused".to_owned());
        }
        let mut last = "no_token".to_owned();
        for source in sources {
            match self.token(source) {
                Err(why) => last = why,
                Ok(auth) => {
                    let out = self.git.run(
                        Some(&self.clone_root),
                        Some((url, &auth)),
                        &["ls-remote", "--quiet", "--", url, "HEAD"],
                    );
                    let hermetic = self.opts.git.allow_file;
                    return if out.ok {
                        Probe::Readable
                    } else if out.timed_out {
                        Probe::Inconclusive("timeout".to_owned())
                    } else if refused(&out.stderr, url, hermetic) {
                        Probe::Refused
                    } else {
                        Probe::Inconclusive("probe_failed".to_owned())
                    };
                }
            }
        }
        Probe::Inconclusive(last)
    }

    // -- hubs ------------------------------------------------------------

    fn hubs(
        &mut self,
        registry: &mut Registry,
        inputs: &[SourceListing],
    ) -> Result<(), EngineError> {
        let mut listed: BTreeSet<String> = BTreeSet::new();
        for input in inputs.iter().filter(|i| i.source.role == Role::Ours) {
            if let Ok(l) = &input.listing {
                listed.extend(l.repos.iter().map(|r| r.forge_repo_id.clone()));
            }
        }
        let mut candidates: Vec<usize> = Vec::new();
        let mut missing_hubs: BTreeSet<String> = BTreeSet::new();
        for idx in 0..registry.entries.len() {
            let entry = registry.entries[idx].clone();
            if entry.state == State::Revoked {
                continue;
            }
            if listed.contains(&entry.forge_repo_id) {
                if entry.refusals > 0 {
                    registry.entries[idx].refusals = 0;
                    registry.entries[idx].first_refusal_at.clear();
                    self.persist(registry)?;
                }
                continue;
            }
            // Every granting source must have given a complete listing.
            let mut granting: Vec<&Source> = Vec::new();
            let mut complete = true;
            for id in &entry.sources {
                match inputs.iter().find(|i| &i.source.id == id) {
                    None => {
                        let note = "source_not_in_run".to_owned();
                        if !self.report.notes.contains(&note) {
                            self.report.notes.push(note);
                        }
                        complete = false;
                    }
                    Some(i) if i.listing.is_err() => complete = false,
                    Some(i) => granting.push(&i.source),
                }
            }
            if !complete {
                continue;
            }
            let hub = entry.forge_repo_id.clone();
            if self.opts.dry_run {
                self.say(&hub, None, "would_probe", String::new());
                continue;
            }
            let dir = PathBuf::from(&entry.path);
            let layout_ok = entry.path_is_under(&self.clone_root)
                && dir == self.clone_root.join(&entry.collection);
            if !layout_ok {
                self.say(&hub, None, "probe_skipped", "no_usable_clone".to_owned());
                continue;
            }
            // A clone that is gone leaves nothing to probe: listing absence
            // alone counts, under the same spacing.
            let missing = !exists(&dir);
            let result = if missing {
                Probe::Refused
            } else {
                let Some(origin) = is_clone_dir(&dir).then(|| self.origin_of(&dir)).flatten()
                else {
                    self.say(&hub, None, "probe_skipped", "no_usable_clone".to_owned());
                    continue;
                };
                if digest_of(&origin) != entry.remote_digest {
                    self.say(&hub, None, "probe_skipped", "remote_changed".to_owned());
                    continue;
                }
                self.probe(&origin, &granting)
            };
            match result {
                Probe::Inconclusive(why) => {
                    self.say(&hub, None, "probe_inconclusive", why);
                }
                Probe::Readable => {
                    let e = &mut registry.entries[idx];
                    e.refusals = 0;
                    e.first_refusal_at.clear();
                    if e.state == State::Live {
                        e.state = State::Unmatched;
                    }
                    self.persist(registry)?;
                    self.say(&hub, None, "unmatched", String::new());
                }
                Probe::Refused => {
                    let (now, gap) = (self.opts.now, self.opts.refusal_gap);
                    let e = &mut registry.entries[idx];
                    let counted = count_refusal(&mut e.refusals, &mut e.first_refusal_at, now, gap);
                    self.persist(registry)?;
                    match counted {
                        Counted::Counted(n) if n >= REVOKE_AFTER => {
                            if missing {
                                missing_hubs.insert(hub.clone());
                            }
                            candidates.push(idx);
                        }
                        Counted::Counted(n) => {
                            self.say(&hub, None, "refused", format!("{n}/{REVOKE_AFTER}"));
                        }
                        Counted::Waiting => {
                            self.say(&hub, None, "refused", "waiting_for_gap".to_owned());
                        }
                    }
                }
            }
        }
        // Blast-radius cap, per source.
        let mut n_by: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_by: BTreeMap<String, usize> = BTreeMap::new();
        for e in registry
            .entries
            .iter()
            .filter(|e| e.state != State::Revoked)
        {
            for s in &e.sources {
                *total_by.entry(s.clone()).or_default() += 1;
            }
        }
        for &idx in &candidates {
            for s in &registry.entries[idx].sources {
                *n_by.entry(s.clone()).or_default() += 1;
            }
        }
        let tripped: BTreeSet<String> = n_by
            .iter()
            .filter(|(s, n)| {
                capped(**n, total_by.get(*s).copied().unwrap_or(0), self.opts)
                    && !self
                        .opts
                        .accept_revocations
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(s))
            })
            .map(|(s, _)| s.clone())
            .collect();
        for idx in candidates {
            let hub = registry.entries[idx].forge_repo_id.clone();
            let blocked: Vec<String> = registry.entries[idx]
                .sources
                .iter()
                .filter(|s| tripped.contains(*s))
                .cloned()
                .collect();
            if !blocked.is_empty() {
                for s in &blocked {
                    let note = format!("accept_revocations_needed {s}");
                    if !self.report.notes.contains(&note) {
                        self.report.notes.push(note);
                    }
                }
                self.say(&hub, None, "revocation_capped", blocked.join(","));
                continue;
            }
            let e = &mut registry.entries[idx];
            e.state = State::Revoked;
            e.pruning = false;
            e.held_oid.clear();
            e.pending_links.clear();
            self.persist(registry)?;
            self.revoked_hubs.insert(hub.clone());
            let un = unindex(self.qmd, &mut registry.entries[idx]);
            self.persist(registry)?;
            let mut detail = format!("unindex={} cleanup={}", un.remove.name(), un.cleanup.name());
            if missing_hubs.contains(&hub) {
                detail = format!("clone_missing {detail}");
            }
            self.say(&hub, None, "revoked", detail);
        }
        Ok(())
    }

    /// A revoked entry whose index removal failed earlier is retried.
    fn retry_unindex(&mut self, registry: &mut Registry) -> Result<(), EngineError> {
        for idx in 0..registry.entries.len() {
            let e = &registry.entries[idx];
            let p = e.progress;
            if e.state == State::Revoked && (p.indexed_add || p.indexed_update || p.indexed_embed) {
                unindex(self.qmd, &mut registry.entries[idx]);
                self.persist(registry)?;
            }
        }
        Ok(())
    }

    // -- client code clones ----------------------------------------------

    /// What makes a clone not safe to delete (empty means clean). Anything
    /// git cannot answer counts as dirty. `skip_code` leaves a hub's own
    /// `code/` (client clones, checked separately) out of the untracked scan.
    ///
    /// Dirty: tracked changes; ANY untracked file, ignored or not; a
    /// `skip-worktree` or `assume-unchanged` entry (it hides edits); a
    /// non-empty `.git/worktrees`; a stash; any ref other than local
    /// branches and remote-tracking ones (tags, notes); a branch without an
    /// upstream or ahead of it; any commit reachable from HEAD or a reflog
    /// but not from a remote-tracking ref (detached HEAD, reset-away work).
    fn dirty_reasons(&self, dir: &Path, skip_code: bool) -> Vec<&'static str> {
        let mut why: Vec<&'static str> = Vec::new();
        let mut add = |r: &'static str| {
            if !why.contains(&r) {
                why.push(r);
            }
        };
        let g = &self.git;
        let status = g.run(
            Some(dir),
            None,
            &["status", "--porcelain", "--untracked-files=no"],
        );
        if !status.ok || status.truncated {
            add("unreadable");
        } else if !status.stdout.is_empty() {
            add("uncommitted");
        }
        let mut others = vec!["ls-files", "--others", "--directory", "-z"];
        if skip_code {
            others.extend(["--", ".", ":(exclude,top)code"]);
        }
        let others = g.run(Some(dir), None, &others);
        if !others.ok || others.truncated {
            add("unreadable");
        } else if !others.stdout.is_empty() {
            add("untracked");
        }
        // The tracked listing can be long: a roomier capture, still bounded.
        let listing = self.scan.run(Some(dir), None, &["ls-files", "-v", "-z"]);
        if !listing.ok || listing.truncated {
            add("unreadable");
        } else {
            let hidden = listing.stdout.split(|b| *b == 0).any(|e| {
                e.first()
                    .is_some_and(|t| *t == b'S' || t.is_ascii_lowercase())
            });
            if hidden {
                add("hidden_changes");
            }
        }
        let worktrees = dir.join(".git").join("worktrees");
        match fs::symlink_metadata(&worktrees) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(m) if m.is_dir() => {
                if fs::read_dir(&worktrees).map_or(true, |mut rd| rd.next().is_some()) {
                    add("worktrees");
                }
            }
            _ => add("worktrees"),
        }
        match g
            .run(
                Some(dir),
                None,
                &["rev-parse", "--verify", "--quiet", "refs/stash"],
            )
            .code
        {
            Some(1) => {}
            Some(0) => add("stash"),
            _ => add("unreadable"),
        }
        let refs = g.run(Some(dir), None, &["for-each-ref", "--format=%(refname)"]);
        if !refs.ok || refs.truncated {
            add("unreadable");
        } else {
            for name in String::from_utf8_lossy(&refs.stdout).lines() {
                if !(name.starts_with("refs/heads/")
                    || name.starts_with("refs/remotes/")
                    || name == "refs/stash")
                {
                    add("extra_refs");
                }
            }
        }
        let branches = g.run(
            Some(dir),
            None,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(upstream)",
                "refs/heads",
            ],
        );
        if !branches.ok || branches.truncated {
            add("unreadable");
        } else {
            for line in String::from_utf8_lossy(&branches.stdout).lines() {
                let (branch, upstream) = line.split_once('\t').unwrap_or((line, ""));
                if upstream.is_empty() {
                    add("unpushed");
                    continue;
                }
                match g
                    .run(
                        Some(dir),
                        None,
                        &["merge-base", "--is-ancestor", branch, upstream],
                    )
                    .code
                {
                    Some(0) => {}
                    Some(1) => add("unpushed"),
                    _ => add("unreadable"),
                }
            }
        }
        let head = g.run(
            Some(dir),
            None,
            &[
                "rev-list",
                "-n",
                "1",
                "HEAD",
                "--reflog",
                "--not",
                "--remotes",
            ],
        );
        if !head.ok {
            add("unreadable");
        } else if !head.stdout.is_empty() {
            add("unpushed");
        }
        why
    }

    /// The clone directory of a client link, after every guard.
    fn client_dir(&self, hub_path: &str, key: &str) -> Result<(PathBuf, PathBuf), &'static str> {
        if !is_code_dir_name(key) {
            return Err("bad_dir_name");
        }
        let hub = PathBuf::from(hub_path);
        let code = hub.join(CODE_DIR);
        // `code/` must be a real directory under the hub, itself resolving to
        // exactly that path.
        let real_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        if !guarded(&code, &self.clone_root) || !real_dir(&code) {
            return Err("code_dir_unsafe");
        }
        Ok((code.clone(), code.join(key)))
    }

    /// Deletes a clone under `parent` after the canonical re-check. A leaf
    /// symlink is removed as a link.
    fn remove(&self, target: &Path, parent: &Path) -> Result<(), Gone> {
        let leaf_is_link = fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink());
        let ok = if leaf_is_link {
            // Only the link goes; its target is never resolved.
            target.parent().is_some_and(|p| p == parent) && guarded(parent, &self.clone_root)
        } else {
            target.parent().is_some_and(|p| p == parent) && guarded(target, &self.clone_root)
        };
        if !ok {
            return Err(Gone::Refused("path_outside_clone_root"));
        }
        delete_tree(target).map_err(Gone::Partial)
    }

    fn clients(
        &mut self,
        registry: &mut Registry,
        inputs: &[SourceListing],
        code: &CodeReport,
    ) -> Result<(), EngineError> {
        // (hub index, dir key, url, source id) of links refused twice.
        let mut candidates: Vec<(usize, String, String, String)> = Vec::new();
        let mut total_by: BTreeMap<String, usize> = BTreeMap::new();
        let mut gone_from: Vec<(usize, String)> = Vec::new();
        for o in &code.outcomes {
            let Some(idx) = registry
                .entries
                .iter()
                .position(|e| e.forge_repo_id == o.hub)
            else {
                continue;
            };
            let entry = registry.entries[idx].clone();
            if !entry.path_is_under(&self.clone_root) {
                continue;
            }
            let Ok((code_dir, target)) = self.client_dir(&entry.path, &o.key) else {
                continue;
            };
            let record = entry.code_links.iter().position(|r| r.dir == o.key);
            if !exists(&target) {
                if record.is_some() {
                    gone_from.push((idx, o.key.clone()));
                }
                continue;
            }
            *total_by.entry(o.source_id.clone()).or_default() += 1;
            match o.visible {
                None => continue,
                Some(true) => {
                    if record.is_some() {
                        gone_from.push((idx, o.key.clone()));
                    }
                    continue;
                }
                Some(false) => {}
            }
            if record.is_some_and(|r| entry.code_links[r].revoked) {
                continue;
            }
            if self.opts.dry_run {
                self.say(&o.hub, Some(&o.link), "would_probe", String::new());
                continue;
            }
            let leaf_real =
                is_clone_dir(&target) && fs::symlink_metadata(&code_dir).is_ok_and(|m| m.is_dir());
            let origin_ok = leaf_real
                && self
                    .origin_of(&target)
                    .is_some_and(|u| u.eq_ignore_ascii_case(&o.link));
            let source = inputs
                .iter()
                .find(|i| i.source.id == o.source_id && i.source.role == Role::ClientCode)
                .map(|i| &i.source);
            let (true, Some(source)) = (origin_ok, source) else {
                self.say(
                    &o.hub,
                    Some(&o.link),
                    "probe_skipped",
                    "not_this_clone".to_owned(),
                );
                continue;
            };
            match self.probe(&o.link, &[source]) {
                Probe::Inconclusive(why) => {
                    self.say(&o.hub, Some(&o.link), "probe_inconclusive", why);
                }
                Probe::Readable => {
                    if record.is_some() {
                        gone_from.push((idx, o.key.clone()));
                    }
                    self.say(
                        &o.hub,
                        Some(&o.link),
                        "client_unlisted_readable",
                        String::new(),
                    );
                }
                Probe::Refused => {
                    let (now, gap) = (self.opts.now, self.opts.refusal_gap);
                    let slot = &mut registry.entries[idx];
                    if !slot.code_links.iter().any(|r| r.dir == o.key) {
                        slot.code_links.push(CodeLinkRecord {
                            url: o.link.clone(),
                            dir: o.key.clone(),
                            refusals: 0,
                            revoked: false,
                            first_refusal_at: String::new(),
                        });
                    }
                    let r = slot
                        .code_links
                        .iter_mut()
                        .find(|r| r.dir == o.key)
                        .expect("record just ensured");
                    let counted = count_refusal(&mut r.refusals, &mut r.first_refusal_at, now, gap);
                    self.persist(registry)?;
                    match counted {
                        Counted::Counted(n) if n >= REVOKE_AFTER => candidates.push((
                            idx,
                            o.key.clone(),
                            o.link.clone(),
                            o.source_id.clone(),
                        )),
                        Counted::Counted(n) => self.say(
                            &o.hub,
                            Some(&o.link),
                            "client_refused",
                            format!("{n}/{REVOKE_AFTER}"),
                        ),
                        Counted::Waiting => self.say(
                            &o.hub,
                            Some(&o.link),
                            "client_refused",
                            "waiting_for_gap".to_owned(),
                        ),
                    }
                }
            }
        }
        if !gone_from.is_empty() {
            for (idx, key) in gone_from {
                registry.entries[idx].code_links.retain(|r| r.dir != key);
            }
            self.persist(registry)?;
        }
        let mut n_by: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, _, _, s) in &candidates {
            *n_by.entry(s.as_str()).or_default() += 1;
        }
        let tripped: BTreeSet<String> = n_by
            .iter()
            .filter(|(s, n)| {
                capped(**n, total_by.get(**s).copied().unwrap_or(0), self.opts)
                    && !self
                        .opts
                        .accept_revocations
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(s))
            })
            .map(|(s, _)| (*s).to_owned())
            .collect();
        for (idx, key, url, source) in candidates {
            let hub = registry.entries[idx].forge_repo_id.clone();
            if tripped.contains(&source) {
                let note = format!("accept_revocations_needed {source}");
                if !self.report.notes.contains(&note) {
                    self.report.notes.push(note);
                }
                self.say(&hub, Some(&url), "revocation_capped", source);
                continue;
            }
            self.revoke_client(registry, idx, &key, &url)?;
        }
        Ok(())
    }

    fn revoke_client(
        &mut self,
        registry: &mut Registry,
        idx: usize,
        key: &str,
        url: &str,
    ) -> Result<(), EngineError> {
        let hub = registry.entries[idx].forge_repo_id.clone();
        let path = registry.entries[idx].path.clone();
        let mark_kept = |registry: &mut Registry| {
            if let Some(r) = registry.entries[idx]
                .code_links
                .iter_mut()
                .find(|r| r.dir == key)
            {
                r.revoked = true;
            }
        };
        let (code_dir, target) = match self.client_dir(&path, key) {
            Ok(t) => t,
            Err(why) => {
                self.say(&hub, Some(url), "client_delete_failed", why.to_owned());
                return Ok(());
            }
        };
        self.revoked_links.insert((hub.clone(), key.to_owned()));
        let dirty = self.dirty_reasons(&target, false);
        if !dirty.is_empty() {
            mark_kept(registry);
            self.persist(registry)?;
            self.say(
                &hub,
                Some(url),
                "client_revoked_kept_dirty",
                dirty.join(","),
            );
            return Ok(());
        }
        match self.remove(&target, &code_dir) {
            Ok(()) => {
                registry.entries[idx].code_links.retain(|r| r.dir != key);
                self.persist(registry)?;
                self.say(&hub, Some(url), "client_revoked_deleted", String::new());
            }
            Err(gone) => {
                mark_kept(registry);
                self.persist(registry)?;
                let detail = match gone {
                    Gone::Refused(why) => why.to_owned(),
                    Gone::Partial(why) => format!("partial_delete {why}"),
                };
                self.say(&hub, Some(url), "client_delete_failed", detail);
            }
        }
        Ok(())
    }

    // -- sweeping and pruning --------------------------------------------

    /// Removes the half-written `code/.tmp-*` clones a killed run left in
    /// every registered hub. A symlink named `.tmp-*` is left alone.
    fn sweep_tmp(&mut self, registry: &Registry, code: &CodeReport) {
        for e in &registry.entries {
            if !e.path_is_under(&self.clone_root) || !is_clone_dir(Path::new(&e.path)) {
                continue;
            }
            let Ok((code_dir, _)) = self.client_dir(&e.path, "x") else {
                continue;
            };
            let Ok(rd) = fs::read_dir(&code_dir) else {
                continue;
            };
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                // Never a registered client clone or a current link's dir.
                let in_use = e.code_links.iter().any(|r| r.dir == name)
                    || code
                        .outcomes
                        .iter()
                        .any(|o| o.hub == e.forge_repo_id && o.key == name);
                if !in_use
                    && name.starts_with(".tmp-")
                    && item.file_type().is_ok_and(|t| t.is_dir())
                {
                    let path = item.path();
                    if self.remove(&path, &code_dir).is_ok() {
                        self.report.notes.push("stale_tmp_removed".to_owned());
                    }
                }
            }
        }
    }

    /// Dirty client clones kept after revocation are named on every run.
    fn report_kept(&mut self, registry: &Registry) {
        for e in &registry.entries {
            if !e.path_is_under(&self.clone_root) {
                continue;
            }
            for rec in e.code_links.iter().filter(|r| r.revoked) {
                if self
                    .revoked_links
                    .contains(&(e.forge_repo_id.clone(), rec.dir.clone()))
                {
                    continue;
                }
                let Ok((_, target)) = self.client_dir(&e.path, &rec.dir) else {
                    continue;
                };
                if exists(&target) {
                    let why = if is_clone_dir(&target) {
                        self.dirty_reasons(&target, false).join(",")
                    } else {
                        "not_a_clone".to_owned()
                    };
                    self.say(
                        &e.forge_repo_id,
                        Some(&rec.url),
                        "client_kept_dirty",
                        format!("{why} at {}", target.display()),
                    );
                }
            }
        }
    }

    /// Hub prune guard: every `code/*` client clone and the hub clone itself
    /// must be clean. Returns what blocks the prune.
    fn prune_blockers(&self, hub_dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let clean = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .take(100)
                .collect()
        };
        let code = hub_dir.join(CODE_DIR);
        if let Ok(rd) = fs::read_dir(&code) {
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                let is_dir = item.file_type().is_ok_and(|t| t.is_dir());
                if name.starts_with(".tmp-") && is_dir {
                    continue;
                }
                let path = item.path();
                if !is_dir || !is_clone_dir(&path) {
                    out.push(format!("code/{}: not_a_clone", clean(&name)));
                    continue;
                }
                let why = self.dirty_reasons(&path, false);
                if !why.is_empty() {
                    out.push(format!("code/{}: {}", clean(&name), why.join(",")));
                }
            }
        }
        let why = self.dirty_reasons(hub_dir, true);
        if !why.is_empty() {
            out.push(format!("hub clone: {}", why.join(",")));
        }
        out
    }

    fn prune(&mut self, registry: &mut Registry) -> Result<(), EngineError> {
        // Kept dirty client clones first, revoked in an EARLIER run only.
        for idx in 0..registry.entries.len() {
            let entry = registry.entries[idx].clone();
            if !entry.path_is_under(&self.clone_root) {
                continue;
            }
            for rec in entry.code_links.iter().filter(|r| r.revoked) {
                let hub = entry.forge_repo_id.clone();
                if self.revoked_links.contains(&(hub.clone(), rec.dir.clone())) {
                    continue;
                }
                if self.opts.dry_run {
                    self.say(&hub, Some(&rec.url), "client_would_prune", String::new());
                    continue;
                }
                let (code_dir, target) = match self.client_dir(&entry.path, &rec.dir) {
                    Ok(t) => t,
                    Err(why) => {
                        self.say(&hub, Some(&rec.url), "prune_refused", why.to_owned());
                        continue;
                    }
                };
                if exists(&target)
                    && !(is_clone_dir(&target)
                        && self
                            .origin_of(&target)
                            .is_some_and(|u| u.eq_ignore_ascii_case(&rec.url)))
                {
                    self.say(
                        &hub,
                        Some(&rec.url),
                        "prune_refused",
                        "not_this_clone".to_owned(),
                    );
                    continue;
                }
                // Never discards work: a clone that is dirty NOW stays, and
                // its path is named on every run. Delete it by hand.
                if exists(&target) {
                    let why = self.dirty_reasons(&target, false);
                    if !why.is_empty() {
                        self.say(
                            &hub,
                            Some(&rec.url),
                            "prune_refused",
                            format!("dirty: {} at {}", why.join(","), target.display()),
                        );
                        continue;
                    }
                }
                match self.remove(&target, &code_dir) {
                    Ok(()) => {
                        registry.entries[idx]
                            .code_links
                            .retain(|r| r.dir != rec.dir);
                        self.persist(registry)?;
                        self.say(&hub, Some(&rec.url), "client_pruned", String::new());
                    }
                    Err(Gone::Refused(why)) => {
                        self.say(&hub, Some(&rec.url), "prune_refused", why.to_owned());
                    }
                    Err(Gone::Partial(why)) => {
                        self.say(&hub, Some(&rec.url), "prune_partial", why);
                    }
                }
            }
        }
        // Hubs revoked in an EARLIER run: the clone first, the entry after.
        let mut idx = 0;
        while idx < registry.entries.len() {
            let entry = registry.entries[idx].clone();
            if entry.state != State::Revoked || self.revoked_hubs.contains(&entry.forge_repo_id) {
                idx += 1;
                continue;
            }
            let hub = entry.forge_repo_id.clone();
            let dir = PathBuf::from(&entry.path);
            // Only a directory loam itself created: `<clone root>/<collection>`.
            let layout_ok = entry.path_is_under(&self.clone_root)
                && dir == self.clone_root.join(&entry.collection)
                && guarded(&dir, &self.clone_root);
            if !layout_ok {
                self.say(
                    &hub,
                    None,
                    "prune_refused",
                    "path_outside_clone_root".to_owned(),
                );
                idx += 1;
                continue;
            }
            if self.opts.dry_run {
                self.say(&hub, None, "would_prune", entry.collection.clone());
                idx += 1;
                continue;
            }
            if exists(&dir) {
                let is_real_dir = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
                // A half-pruned clone (flag set by an earlier pass that
                // already checked it) needs no `.git`; otherwise it must be
                // a real clone, and clean.
                if !entry.pruning {
                    if !is_clone_dir(&dir) {
                        self.say(&hub, None, "prune_refused", "not_a_clone".to_owned());
                        idx += 1;
                        continue;
                    }
                    let blockers = self.prune_blockers(&dir);
                    if !blockers.is_empty() {
                        self.say(&hub, None, "prune_refused", blockers.join("; "));
                        idx += 1;
                        continue;
                    }
                } else if !is_real_dir {
                    self.say(&hub, None, "prune_refused", "not_a_directory".to_owned());
                    idx += 1;
                    continue;
                }
                registry.entries[idx].pruning = true;
                self.persist(registry)?;
                let parent = self.clone_root.clone();
                match self.remove(&dir, &parent) {
                    Ok(()) => {}
                    Err(Gone::Refused(why)) => {
                        self.say(&hub, None, "prune_refused", why.to_owned());
                        idx += 1;
                        continue;
                    }
                    Err(Gone::Partial(why)) => {
                        self.say(&hub, None, "prune_partial", why);
                        idx += 1;
                        continue;
                    }
                }
            }
            // Clone gone. Drop the entry once its index is gone too.
            let p = registry.entries[idx].progress;
            if p.indexed_add || p.indexed_update || p.indexed_embed {
                unindex(self.qmd, &mut registry.entries[idx]);
            }
            let p = registry.entries[idx].progress;
            if p.indexed_add || p.indexed_update || p.indexed_embed {
                self.persist(registry)?;
                self.say(&hub, None, "prune_unindex_pending", String::new());
                idx += 1;
                continue;
            }
            registry.marker_cache.remove(&hub);
            registry.entries.remove(idx);
            self.persist(registry)?;
            self.say(&hub, None, "pruned", entry.collection.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Options {
        Options::new(chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00+00:00").unwrap())
    }

    const URL: &str = "https://github.com/acme/hub-1";

    #[test]
    fn only_not_found_answers_count_as_refused() {
        for text in [
            // Redacted stderr joins git's lines with a space.
            "remote: Repository not found. fatal: repository 'https://github.com/acme/hub-1/' not found",
            "fatal: repository 'https://github.com/acme/hub-1/' not found",
            "fatal: unable to access 'https://github.com/acme/hub-1/': The requested URL returned error: 404",
            "remote: TF401019: The Git repository with name or identifier x does not exist or you do not have permissions fatal: unable to access 'https://dev.azure.com/o/p/_git/x/': The requested URL returned error: 404",
        ] {
            assert!(refused(text, URL, false), "{text}");
        }
        // 401/403, SSO, token trouble and plain network failures prove nothing.
        for text in [
            "fatal: Authentication failed for 'https://github.com/acme/hub-1/'",
            "fatal: unable to access 'https://github.com/acme/hub-1/': The requested URL returned error: 403",
            "fatal: unable to access 'https://github.com/acme/hub-1/': The requested URL returned error: 401",
            "remote: Invalid username or token. Password authentication is not supported",
            "remote: Resource protected by organization SAML enforcement. Access denied. forbidden",
            "fatal: unable to access 'https://github.com/acme/hub-1/': Could not resolve host: github.com",
            "fatal: unable to access 'https://github.com/acme/hub-1/': Connection timed out",
            "fatal: unable to access 'https://github.com/acme/hub-1/': The requested URL returned error: 503",
            "git timed out",
            "",
        ] {
            assert!(!refused(text, URL, false), "{text}");
        }
    }

    #[test]
    fn a_repo_name_cannot_forge_a_refusal() {
        let url = "https://github.com/acme/repository-not-found";
        for text in [
            "fatal: unable to access 'https://github.com/acme/repository-not-found/': Could not resolve host: github.com",
            "fatal: unable to access 'https://github.com/acme/repository-not-found/': Connection timed out",
        ] {
            assert!(!refused(text, url, false), "{text}");
        }
        let url = "https://github.com/acme/forbidden-404";
        assert!(!refused(
            "fatal: Authentication failed for 'https://github.com/acme/forbidden-404/'",
            url,
            false
        ));
    }

    #[test]
    fn the_local_path_form_counts_only_under_the_hermetic_policy() {
        let text = "fatal: '/x/y.git' does not appear to be a git repository";
        assert!(refused(text, "/x/y.git", true));
        assert!(!refused(text, "/x/y.git", false));
    }

    #[test]
    fn spacing_counts_the_second_refusal_only_after_the_gap() {
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00+00:00").unwrap();
        let gap = std::time::Duration::from_secs(3600);
        let (mut n, mut first) = (0u32, String::new());
        assert!(matches!(
            count_refusal(&mut n, &mut first, t0, gap),
            Counted::Counted(1)
        ));
        let soon = t0 + chrono::Duration::minutes(59);
        assert!(matches!(
            count_refusal(&mut n, &mut first, soon, gap),
            Counted::Waiting
        ));
        assert_eq!(n, 1);
        let late = t0 + chrono::Duration::minutes(61);
        assert!(matches!(
            count_refusal(&mut n, &mut first, late, gap),
            Counted::Counted(2)
        ));
    }

    #[test]
    fn an_unreadable_or_future_first_stamp_restarts_the_streak_without_counting() {
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00+00:00").unwrap();
        let gap = std::time::Duration::from_secs(3600);
        for bad in ["garbage", "2027-01-01T00:00:00+00:00", ""] {
            let (mut n, mut first) = (1u32, bad.to_owned());
            assert!(matches!(
                count_refusal(&mut n, &mut first, t0, gap),
                Counted::Waiting
            ));
            assert_eq!(n, 1, "{bad}");
            assert_eq!(first, t0.to_rfc3339(), "{bad}");
        }
    }

    #[test]
    fn cap_trips_on_count_or_share_but_never_for_a_lone_repo() {
        let o = opts();
        assert!(!capped(1, 1, &o));
        assert!(!capped(3, 30, &o));
        assert!(capped(4, 100, &o));
        assert!(capped(2, 5, &o));
        assert!(!capped(2, 10, &o));
    }

    #[test]
    fn delete_tree_removes_a_symlink_as_a_link_and_clears_read_only() {
        let base = std::env::temp_dir().join(format!("loam-revoke-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let outside = base.join("outside");
        let tree = base.join("tree");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        fs::write(tree.join("sub/f"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::symlink(&outside, tree.join("escape")).unwrap();
            fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        }
        delete_tree(&tree).unwrap();
        assert!(!tree.exists());
        assert!(outside.join("keep.txt").is_file());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();
            delete_tree(&base.join("link")).unwrap();
            assert!(fs::symlink_metadata(base.join("link")).is_err());
            assert!(outside.join("keep.txt").is_file());
        }
        let _ = fs::remove_dir_all(&base);
    }
}
