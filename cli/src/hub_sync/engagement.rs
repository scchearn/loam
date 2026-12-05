//! Engagement code clones. An engagement hub's marker (`.loam-hub.json`)
//! lists client code repos; each link that passes the one link validator and
//! binds to a `client-code` source for this engagement is cloned under the
//! hub's git-ignored `code/` with that source's account.
//!
//! Rules the code below keeps:
//! - Only links `followable` returns are cloned: the source tier and the
//!   effective tier (marker narrowing applied) must both be engagement.
//! - The marker is read from the committed object database at `HEAD`, capped
//!   at `MAX_MARKER_BYTES`, never from the working tree.
//! - A client-code source binds to a hub as `<ours-source-id>/<repo-name>`;
//!   when two listed hubs resolve to the same binding nothing is followed.
//! - A new link waits in `pending_links`; `--accept` takes only a link a
//!   previous run already reported pending.
//! - `code/` must be ignored by the hub (`.git/info/exclude` is the fallback,
//!   outside the working tree) or nothing is cloned.
//! - The one hardened git runner is reused: https only (a user `insteadOf`
//!   rewrite to another protocol becomes a refusal), token scoped to the
//!   clone URL, no hooks, submodules or LFS.
//! - Nothing is ever written into a client clone, and client clones are not
//!   indexed.
//! - A link whose bound source is unavailable or no longer lists the repo is
//!   not cloned and causes no token request.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::config::{normalize, HubConfig, Role, Source};
use super::engine::{
    accepts, clone_url_ok, exists, is_clone_dir, mint_token, read_marker, Auth, EngineError, Env,
    Git, MarkerState, Options, SourceListing,
};
use super::forge::{ForgeRunner, ListedRepo};
use super::links::{bound_sources, effective_tier, followable, CodeLink};
use super::registry::{normalize_repo_id, Entry, Registry, State, SyncLock};
use crate::hub_check::Tier;

/// The directory under an engagement hub that holds client code clones.
pub const CODE_DIR: &str = "code";

/// What happened to one code link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeOutcome {
    /// The engagement hub's registry id.
    pub hub: String,
    /// The canonical clone URL (no credentials).
    pub link: String,
    /// `pending`, `would_pend`, `cloned`, `would_clone`, `present`,
    /// `clone_failed`, `clone_dir_occupied`, `not_visible`,
    /// `source_unavailable`, `code_dir_refused`.
    pub status: &'static str,
    /// A redacted reason or the refusal code.
    pub detail: String,
    /// Whether the bound source's listing still shows the repo (feeds
    /// revocation); `None` when that listing was unavailable. `revoke`
    /// counts refused fetches for a clone that is no longer visible.
    pub visible: Option<bool>,
    /// The clone's directory name under `<hub>/code/`.
    pub key: String,
    /// The client-code source that accepted the link.
    pub source_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeReport {
    pub outcomes: Vec<CodeOutcome>,
    /// `(hub id, canonical url)` of validated `client_shared` links, for the
    /// indexing step; this module neither clones nor indexes them.
    pub client_shared: Vec<(String, String)>,
    /// `(hub id, canonical url)` of pending links an accept is taking now,
    /// for the CLI to print before the clones run.
    pub accepting: Vec<(String, String)>,
    /// Run-level notes: `code_link_refused <code>`, `marker_invalid <reason>`,
    /// `hub_not_listed`, ...
    pub notes: Vec<String>,
}

/// The listing's view of a link: compares the canonical URL with the forge's
/// clone URL, ignoring case, userinfo, a trailing `.git` and a trailing `/`.
fn same_repo_url(a: &str, b: &str) -> bool {
    fn norm(url: &str) -> String {
        let lower = url.to_ascii_lowercase();
        let (scheme, rest) = lower.split_once("://").unwrap_or(("", &lower));
        let rest = match rest.split_once('/') {
            Some((authority, path)) => {
                let host = authority.rsplit('@').next().unwrap_or(authority);
                format!("{host}/{path}")
            }
            None => rest.to_owned(),
        };
        let rest = rest.trim_end_matches('/');
        let rest = rest.strip_suffix(".git").unwrap_or(rest);
        format!("{scheme}://{rest}")
    }
    norm(a) == norm(b)
}

/// The hub clone's tier before its marker narrows it: the narrowest tier any
/// granting source assigns.
fn source_tier(sources: &[&Source]) -> Tier {
    use super::links::breadth;
    sources
        .iter()
        .map(|s| s.tier)
        .max_by_key(|t| breadth(*t))
        .unwrap_or(Tier::Restricted)
}

struct Runner<'a, R: ForgeRunner> {
    runner: &'a R,
    git: Git,
    clone_root: PathBuf,
    registry_path: PathBuf,
    lock: Option<&'a SyncLock>,
    opts: &'a Options,
    tokens: BTreeMap<String, Result<Auth, String>>,
    report: CodeReport,
}

/// Runs the engagement pass over every registered engagement hub. Call it
/// after `engine::sync`. `lock` is required unless `opts.dry_run`; a dry run
/// writes nothing and makes no network call.
pub fn sync_code<R: ForgeRunner>(
    runner: &R,
    env: &Env,
    lock: Option<&SyncLock>,
    registry: &mut Registry,
    config: &HubConfig,
    inputs: &[SourceListing],
    opts: &Options,
) -> Result<CodeReport, EngineError> {
    if lock.is_none() && !opts.dry_run {
        return Err(EngineError::LockRequired);
    }
    let clone_root = normalize(&env.clone_root);
    let hooks = clone_root.join(".nohooks");
    let mut pass = Runner {
        runner,
        git: Git::new(opts.git, hooks, opts.git_timeout, opts.capture_cap),
        clone_root,
        registry_path: env.registry_path.clone(),
        lock,
        opts,
        tokens: BTreeMap::new(),
        report: CodeReport::default(),
    };
    pass.run(registry, config, inputs)?;
    Ok(pass.report)
}

impl<R: ForgeRunner> Runner<'_, R> {
    fn run(
        &mut self,
        registry: &mut Registry,
        config: &HubConfig,
        inputs: &[SourceListing],
    ) -> Result<(), EngineError> {
        // Hubs we list and the sources that grant each.
        let mut listed: BTreeMap<String, (ListedRepo, Vec<&Source>)> = BTreeMap::new();
        for input in inputs {
            if input.source.role != Role::Ours {
                continue;
            }
            if let Ok(listing) = &input.listing {
                for repo in &listing.repos {
                    let slot = listed
                        .entry(normalize_repo_id(&repo.forge_repo_id))
                        .or_insert_with(|| (repo.clone(), Vec::new()));
                    if !slot.1.iter().any(|s| s.id == input.source.id) {
                        slot.1.push(&input.source);
                    }
                }
            }
        }
        // Hub ids per binding, over every listed hub: a binding two hubs
        // share is ambiguous and binds nothing.
        let mut claims: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (id, (repo, sources)) in &listed {
            for s in sources {
                claims
                    .entry(format!("{}/{}", s.id, repo.name))
                    .or_default()
                    .insert(id.clone());
            }
        }
        for idx in 0..registry.entries.len() {
            let entry = &registry.entries[idx];
            if entry.tier != Tier::Engagement || !matches!(entry.state, State::Live | State::Held) {
                continue;
            }
            let Some((repo, sources)) = listed.get(&entry.forge_repo_id) else {
                self.report.notes.push("hub_not_listed".to_owned());
                continue;
            };
            let tier = source_tier(sources);
            let bindings: Vec<String> = sources
                .iter()
                .map(|s| format!("{}/{}", s.id, repo.name))
                .collect();
            if bindings
                .iter()
                .any(|b| claims.get(b).is_some_and(|hubs| hubs.len() > 1))
            {
                self.report
                    .notes
                    .push("engagement_binding_ambiguous".to_owned());
                continue;
            }
            self.hub(registry, idx, config, inputs, &bindings, tier)?;
        }
        Ok(())
    }

    fn persist(&self, registry: &mut Registry) -> Result<(), EngineError> {
        if self.opts.dry_run {
            return Ok(());
        }
        let lock = self.lock.ok_or(EngineError::LockRequired)?;
        registry.save(lock, &self.registry_path, self.opts.now)?;
        Ok(())
    }

    fn push(&mut self, hub: &str, link: &CodeLink, status: &'static str, detail: &str) {
        self.report.outcomes.push(CodeOutcome {
            hub: hub.to_owned(),
            link: link.url.clone(),
            status,
            detail: detail.to_owned(),
            visible: None,
            key: link.repo.to_ascii_lowercase(),
            source_id: link.source_id.clone(),
        });
    }

    fn hub(
        &mut self,
        registry: &mut Registry,
        idx: usize,
        config: &HubConfig,
        inputs: &[SourceListing],
        bindings: &[String],
        source_tier: Tier,
    ) -> Result<(), EngineError> {
        let entry = registry.entries[idx].clone();
        // Write-or-delete guard, before anything touches the hub.
        let hub_dir = PathBuf::from(&entry.path);
        if !entry.path_is_under(&self.clone_root) || !is_clone_dir(&hub_dir) {
            self.report.notes.push("hub_path_refused".to_owned());
            return Ok(());
        }
        let marker = match read_marker(&self.git, &hub_dir, "HEAD") {
            MarkerState::Valid(m) => m,
            MarkerState::Absent => Default::default(),
            MarkerState::Invalid(why) => {
                // Fail closed: nothing followed, pending links kept as they were.
                self.report.notes.push(format!("marker_invalid {why}"));
                return Ok(());
            }
        };
        let (effective, _) = effective_tier(source_tier, marker.tier);
        let mut bound: Vec<&Source> = Vec::new();
        for binding in bindings {
            for s in bound_sources(config, binding) {
                if !bound.iter().any(|b| b.id == s.id) {
                    bound.push(s);
                }
            }
        }
        let follow = followable(source_tier, effective, &marker, &bound);
        for why in &follow.refused {
            self.report
                .notes
                .push(format!("code_link_refused {}", why.code()));
        }
        for link in &follow.client_shared {
            self.report
                .client_shared
                .push((entry.forge_repo_id.clone(), link.url.clone()));
        }
        // Dedupe on the case-folded URL, then on the case-folded clone dir
        // (case-insensitive filesystems).
        let mut seen_url = BTreeSet::new();
        let mut seen_dir: BTreeMap<String, String> = BTreeMap::new();
        let mut links: Vec<(CodeLink, String)> = Vec::new();
        for link in &follow.code {
            if !seen_url.insert(link.url.to_ascii_lowercase()) {
                continue;
            }
            let key = link.repo.to_ascii_lowercase();
            if !super::registry::is_code_dir_name(&key) {
                self.push(
                    &entry.forge_repo_id,
                    link,
                    "clone_dir_occupied",
                    "bad_dir_name",
                );
                continue;
            }
            if seen_dir.contains_key(&key) {
                self.push(
                    &entry.forge_repo_id,
                    link,
                    "clone_dir_occupied",
                    "dir_collision",
                );
                continue;
            }
            seen_dir.insert(key.clone(), link.url.clone());
            links.push((link.clone(), key));
        }
        // Pending links the marker no longer carries are dropped.
        let wanted: BTreeSet<String> = links.iter().map(|(l, _)| l.url.clone()).collect();
        let mut pending = entry.pending_links.clone();
        pending.retain(|p| wanted.contains(p));
        let mut guard: Option<Result<(), &'static str>> = None;
        // A hub that already holds clones is re-checked every run: the ignore
        // rule must still hold, or clones would show as untracked changes.
        if !self.opts.dry_run && has_clones(&hub_dir.join(CODE_DIR)) {
            let checked = self.ensure_code_ignored(&hub_dir);
            if let Err(why) = checked {
                self.report.notes.push(why.to_owned());
            }
            guard = Some(checked);
        }
        for (link, key) in &links {
            let hub = entry.forge_repo_id.clone();
            let Some(input) = inputs.iter().find(|i| i.source.id == link.source_id) else {
                self.push(&hub, link, "source_unavailable", "not_in_run");
                continue;
            };
            // The client-code listing is used only to see the repo is still
            // visible; an unavailable listing is no reason to clone or revoke.
            let visible = match &input.listing {
                Err(_) => None,
                Ok(l) => Some(
                    l.repos
                        .iter()
                        .any(|r| same_repo_url(&r.clone_url, &link.url)),
                ),
            };
            let (status, detail) = self.decide(
                &hub_dir,
                &entry,
                &bound,
                link,
                key,
                visible,
                &mut pending,
                &mut guard,
            );
            self.report.outcomes.push(CodeOutcome {
                hub,
                link: link.url.clone(),
                status,
                detail,
                visible,
                key: key.clone(),
                source_id: link.source_id.clone(),
            });
        }
        if pending != entry.pending_links {
            registry.entries[idx].pending_links = pending;
            self.persist(registry)?;
        }
        Ok(())
    }

    /// What to do with one visible-or-not link; performs the clone when it
    /// is confirmed.
    #[allow(clippy::too_many_arguments)]
    fn decide(
        &mut self,
        hub_dir: &Path,
        entry: &Entry,
        bound: &[&Source],
        link: &CodeLink,
        key: &str,
        visible: Option<bool>,
        pending: &mut Vec<String>,
        guard: &mut Option<Result<(), &'static str>>,
    ) -> (&'static str, String) {
        match visible {
            None => return ("source_unavailable", "listing_unavailable".to_owned()),
            Some(false) => return ("not_visible", String::new()),
            Some(true) => {}
        }
        // The hub's own code pages are `wiki/code/`; the root `code/` is for
        // client clones, which needs the `wiki/` layout.
        if entry.wiki_root == entry.path {
            return ("code_dir_refused", "engagement_layout".to_owned());
        }
        let target = hub_dir.join(CODE_DIR).join(key);
        if exists(&target) {
            if is_clone_dir(&target) && self.origin_is(&target, &link.url) {
                pending.retain(|p| p != &link.url);
                return ("present", String::new());
            }
            return ("clone_dir_occupied", "not_this_clone".to_owned());
        }
        let confirmed = pending.contains(&link.url) && self.accepts_link(entry, &link.url);
        if !confirmed {
            if self.opts.dry_run {
                return ("would_pend", String::new());
            }
            if !pending.contains(&link.url) {
                pending.push(link.url.clone());
            }
            return ("pending", String::new());
        }
        if self.opts.dry_run {
            return ("would_clone", String::new());
        }
        self.report
            .accepting
            .push((entry.forge_repo_id.clone(), link.url.clone()));
        if !clone_url_ok(&link.url, self.opts.git) {
            return ("clone_failed", "clone_url_refused".to_owned());
        }
        let ready = *guard.get_or_insert_with(|| self.ensure_code_ignored(hub_dir));
        if let Err(why) = ready {
            return ("code_dir_refused", why.to_owned());
        }
        let Some(source) = bound.iter().find(|s| s.id == link.source_id) else {
            return ("source_unavailable", "not_bound".to_owned());
        };
        match self.clone_link(hub_dir, source, link, key) {
            Ok(()) => {
                pending.retain(|p| p != &link.url);
                ("cloned", String::new())
            }
            Err(detail) => ("clone_failed", detail),
        }
    }

    /// `--accept <hub>` (id or collection) takes every pending link of that
    /// hub; `--accept <hub>:<url>` takes one. A bare URL is ambiguous (it
    /// names no hub) and takes nothing.
    fn accepts_link(&mut self, entry: &Entry, url: &str) -> bool {
        let mut taken = false;
        for arg in &self.opts.accept_links {
            let hub_prefixed = [entry.forge_repo_id.as_str(), entry.collection.as_str()]
                .iter()
                .any(|h| {
                    arg.len() > h.len() + 1
                        && arg.as_bytes()[h.len()] == b':'
                        && arg[..h.len()].eq_ignore_ascii_case(h)
                        && arg[h.len() + 1..].eq_ignore_ascii_case(url)
                });
            if accepts(arg, entry) || hub_prefixed {
                taken = true;
            } else if arg.eq_ignore_ascii_case(url) {
                let note = "accept_ambiguous_url".to_owned();
                if !self.report.notes.contains(&note) {
                    self.report.notes.push(note);
                }
            }
        }
        taken
    }

    fn origin_is(&self, dir: &Path, url: &str) -> bool {
        self.git
            .ok_text(dir, &["config", "--get", "remote.origin.url"])
            .is_some_and(|o| o.eq_ignore_ascii_case(url))
    }

    /// `code/` must be a real directory (or absent), hold no tracked file and
    /// be ignored by the hub; `.git/info/exclude` is added when it is not.
    fn ensure_code_ignored(&self, hub_dir: &Path) -> Result<(), &'static str> {
        let code = hub_dir.join(CODE_DIR);
        match fs::symlink_metadata(&code) {
            Ok(m) if !m.is_dir() => return Err("code_not_a_directory"),
            _ => {}
        }
        let tracked = self.git.run(
            Some(hub_dir),
            None,
            &["ls-files", "-z", "--", ":(icase)code"],
        );
        if !tracked.ok || !tracked.stdout.is_empty() {
            return Err("code_dir_tracked");
        }
        let ignored = |git: &Git| {
            git.run(Some(hub_dir), None, &["check-ignore", "-q", "code/"])
                .code
                == Some(0)
        };
        if !ignored(&self.git) {
            let info = hub_dir.join(".git").join("info");
            let exclude = info.join("exclude");
            if fs::symlink_metadata(&info).is_ok_and(|m| m.file_type().is_symlink())
                || fs::symlink_metadata(&exclude).is_ok_and(|m| !m.is_file())
            {
                return Err("code_dir_not_ignored");
            }
            fs::create_dir_all(&info).map_err(|_| "code_dir_not_ignored")?;
            let mut text = fs::read_to_string(&exclude).unwrap_or_default();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("code/\n");
            fs::write(&exclude, text).map_err(|_| "code_dir_not_ignored")?;
            if !ignored(&self.git) {
                return Err("code_dir_not_ignored");
            }
        }
        Ok(())
    }

    fn auth_for(&mut self, source: &Source) -> Result<Auth, String> {
        let runner = self.runner;
        self.tokens
            .entry(source.id.clone())
            .or_insert_with(|| mint_token(runner, source))
            .clone()
    }

    /// Clone into `code/.tmp-<key>` then rename into place.
    fn clone_link(
        &mut self,
        hub_dir: &Path,
        source: &Source,
        link: &CodeLink,
        key: &str,
    ) -> Result<(), String> {
        let code = hub_dir.join(CODE_DIR);
        fs::create_dir_all(&code).map_err(|_| "code_dir_unwritable".to_owned())?;
        let (real_hub, real_code) = (normalize(hub_dir), normalize(&code));
        if real_code != real_hub.join(CODE_DIR) || !real_code.is_dir() {
            return Err("code_dir_outside_hub".to_owned());
        }
        let final_dir = real_code.join(key);
        let tmp = real_code.join(format!(".tmp-{key}"));
        if exists(&tmp) {
            let _ = fs::remove_dir_all(&tmp);
        }
        let auth = self.auth_for(source)?;
        let tmp_text = tmp.to_string_lossy().into_owned();
        let out = self.git.run(
            Some(&real_code),
            Some((&link.url, &auth)),
            &[
                "clone",
                "--quiet",
                "--no-recurse-submodules",
                "--single-branch",
                "--no-tags",
                "--",
                &link.url,
                &tmp_text,
            ],
        );
        if !out.ok {
            let _ = fs::remove_dir_all(&tmp);
            return Err(out.stderr);
        }
        if exists(&final_dir) || fs::rename(&tmp, &final_dir).is_err() {
            let _ = fs::remove_dir_all(&tmp);
            return Err("rename_failed".to_owned());
        }
        Ok(())
    }
}

/// Whether `code/` holds at least one client clone.
fn has_clones(code: &Path) -> bool {
    fs::read_dir(code).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            !e.file_name().to_string_lossy().starts_with(".tmp-") && is_clone_dir(&e.path())
        })
    })
}
