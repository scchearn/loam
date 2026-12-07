//! Engagement code repo lists. An engagement hub's marker (`.loam-hub.json`)
//! lists client code repos by URL; this pass reads that list and reports each
//! link. It never clones, fetches, pulls, checks out or deletes a client
//! repo, never creates the hub's `code/`, and mints no token for client code.
//!
//! Rules the code below keeps:
//! - Only links `followable` returns are reported: the source tier and the
//!   effective tier (marker narrowing applied) must both be engagement.
//! - The marker is read from the committed object database at `HEAD`, capped
//!   at `MAX_MARKER_BYTES`, never from the working tree.
//! - A client-code source binds to a hub as `<ours-source-id>/<repo-name>`;
//!   when two listed hubs resolve to the same binding nothing is followed.
//! - Links are deduplicated on their repo key (`repo_key`).
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::config::{normalize, HubConfig, Role, Source};
use super::engine::{
    is_clone_dir, read_marker, EngineError, Env, Git, MarkerState, Options, SourceListing,
};
use super::forge::ListedRepo;
use super::links::{bound_sources, effective_tier, followable, CodeLink};
use super::registry::{normalize_repo_id, Registry, State, SyncLock};
use super::repo_key;
use crate::hub_check::Tier;

/// The directory under an engagement hub where 1.3.x cloned client code.
/// Kept as a name: the hold, the skeleton ignore rule and the qmd mask still
/// protect it, and prune refuses while clones sit there.
pub const CODE_DIR: &str = "code";

/// What one listed code link resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeOutcome {
    /// The engagement hub's registry id.
    pub hub: String,
    /// The canonical link URL (no credentials).
    pub link: String,
    /// `listed`, or `duplicate` for a second link with the same repo key.
    pub status: &'static str,
    /// A redacted reason or the refusal code.
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeReport {
    pub outcomes: Vec<CodeOutcome>,
    /// `(hub id, canonical url)` of validated `client_shared` links; this
    /// module neither clones nor indexes them.
    pub client_shared: Vec<(String, String)>,
    /// Run-level notes: `code_link_refused <code>`, `marker_invalid <reason>`,
    /// `hub_not_listed`, ...
    pub notes: Vec<String>,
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

struct Runner {
    git: Git,
    clone_root: PathBuf,
    report: CodeReport,
}

/// Runs the engagement pass over every registered engagement hub. Call it
/// after `engine::sync`. `lock` is required unless `opts.dry_run`. The pass
/// writes nothing and makes no network call; it only reads committed markers.
pub fn sync_code(
    env: &Env,
    lock: Option<&SyncLock>,
    registry: &Registry,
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
        git: Git::new(opts.git, hooks, opts.git_timeout, opts.capture_cap),
        clone_root,
        report: CodeReport::default(),
    };
    pass.run(registry, config, inputs);
    Ok(pass.report)
}

impl Runner {
    fn run(&mut self, registry: &Registry, config: &HubConfig, inputs: &[SourceListing]) {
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
        for entry in &registry.entries {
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
            self.hub(entry, config, &bindings, tier);
        }
    }

    fn push(&mut self, hub: &str, link: &CodeLink, status: &'static str, detail: &str) {
        self.report.outcomes.push(CodeOutcome {
            hub: hub.to_owned(),
            link: link.url.clone(),
            status,
            detail: detail.to_owned(),
        });
    }

    fn hub(
        &mut self,
        entry: &super::registry::Entry,
        config: &HubConfig,
        bindings: &[String],
        source_tier: Tier,
    ) {
        let hub_dir = PathBuf::from(&entry.path);
        if !entry.path_is_under(&self.clone_root) || !is_clone_dir(&hub_dir) {
            self.report.notes.push("hub_path_refused".to_owned());
            return;
        }
        let marker = match read_marker(&self.git, &hub_dir, "HEAD") {
            MarkerState::Valid(m) => m,
            MarkerState::Absent => Default::default(),
            MarkerState::Invalid(why) => {
                // Fail closed: nothing followed.
                self.report.notes.push(format!("marker_invalid {why}"));
                return;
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
        let mut seen = BTreeSet::new();
        for link in &follow.code {
            let fresh = match repo_key::canonicalize(&link.url) {
                Ok(key) => seen.insert(key),
                Err(_) => seen.insert(repo_key::RepoKey {
                    host: String::new(),
                    path: link.url.to_ascii_lowercase(),
                }),
            };
            let status = if fresh { "listed" } else { "duplicate" };
            self.push(&entry.forge_repo_id, link, status, "");
        }
    }
}
