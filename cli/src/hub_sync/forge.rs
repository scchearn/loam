//! Forge listing adapters: `list(runner, source)` returns the repos a source's
//! own account can read, or `Unavailable(reason)`. Listing is read-only and
//! all-or-nothing: any failed page, wrong identity or SSO gap is
//! `Unavailable`, never a partial listing (a partial listing would look like
//! revocation). Credentials live only in a child's environment for the length
//! of one call; they are never written to argv, disk, logs or the registry.
//! This module never calls `gh auth switch` or `az login`.
//!
//! Azure DevOps listing uses the machine's `az` login (no PAT is read or
//! held), so exactly one account can be signed in at a time: a source whose
//! `account` is not the signed-in one is `Unavailable(identity_mismatch)`.
//! The time limit (`LOAM_HUB_CHECK_TIMEOUT_MS`, default 30 s) applies per
//! forge call, not per listing.
use std::collections::BTreeMap;

use super::config::{ForgeKind, Match, Source};
use super::registry::{qualified_repo_id, MarkerEntry};
use crate::hub_check::{gh_token_var, Fail, Tool};
use crate::json::{self, Value};

const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 500;
/// Azure DevOps resource id for `az rest --resource`.
pub(crate) const ADO_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";
const MARKER_FILE: &str = ".loam-hub.json";

/// Why a listing could not be trusted. A stable lowercase code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl Unavailable {
    fn new(code: &str) -> Self {
        Self(code.to_owned())
    }

    pub fn reason(&self) -> &str {
        &self.0
    }
}

impl From<Fail> for Unavailable {
    fn from(fail: Fail) -> Self {
        Self::new(match fail {
            Fail::NoTool(_) => "no_tool",
            Fail::NoToken(_) => "no_token",
            Fail::Missing => "not_found",
            Fail::Denied => "denied",
            Fail::PlanGated => "denied",
            Fail::Timeout => "timeout",
            Fail::Unavailable(_) => "forge_error",
        })
    }
}

/// One repo a source's account can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedRepo {
    /// `<forge>:<host>:<id>` (see [`qualified_repo_id`]).
    pub forge_repo_id: String,
    pub name: String,
    /// `https://` with no userinfo, built from the source, never from a
    /// forge-supplied URL.
    pub clone_url: String,
    pub default_branch: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    pub source: String,
    pub repos: Vec<ListedRepo>,
    /// Repo ids whose marker-cache entry this listing consulted (marker match
    /// only). Everything else in the cache is stale and may be dropped.
    pub checked: std::collections::BTreeSet<String>,
    /// Repos the account can read that have no default branch (empty, or
    /// disabled): never hubs, listed only for `hub list`.
    pub empty: Vec<ListedRepo>,
}

/// Marker-check results keyed by `forge_repo_id`, one default-branch commit
/// each; persisted as `Registry::marker_cache`.
pub type MarkerCache = BTreeMap<String, MarkerEntry>;

/// The seam between the adapters and the outside world. Production spawns the
/// tool; tests may substitute anything that answers the same calls.
pub trait ForgeRunner: Sync {
    /// Runs `program args` with exactly `env` as credentials (the process's
    /// own credential variables are scrubbed). Returns stdout.
    fn run(&self, program: &str, args: &[String], env: &[(String, String)])
        -> Result<String, Fail>;

    /// Like [`run`](Self::run) but only success matters: the reply body is
    /// not read, so a file that is not UTF-8 (a marker with a stray byte)
    /// cannot turn a successful existence check into a failed listing.
    fn probe(&self, program: &str, args: &[String], env: &[(String, String)]) -> Result<(), Fail> {
        self.run(program, args, env).map(|_| ())
    }
}

/// Spawns `gh`/`az`: time-bounded, stdin closed, scrubbed environment,
/// process-tree kill on timeout (the `hub check` runner).
pub struct ProcessRunner;

impl ForgeRunner for ProcessRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
    ) -> Result<String, Fail> {
        Tool::with_env(program, env.to_vec())?.exec(args)
    }

    fn probe(&self, program: &str, args: &[String], env: &[(String, String)]) -> Result<(), Fail> {
        Tool::with_env(program, env.to_vec())?
            .exec_bytes(args)
            .map(|_| ())
    }
}

/// Lists `source` as its configured account. Never contacts a host other
/// than the source's.
pub fn list<R: ForgeRunner>(
    runner: &R,
    source: &Source,
    cache: &mut MarkerCache,
) -> Result<Listing, Unavailable> {
    let mut checked = std::collections::BTreeSet::new();
    let mut empty = Vec::new();
    let repos = match source.forge.kind {
        ForgeKind::Github => github(runner, source, &mut empty)?,
        ForgeKind::AzureDevops => azure(runner, source, cache, &mut checked, &mut empty)?,
        ForgeKind::Gitlab | ForgeKind::Gitea => return Err(Unavailable::new("unsupported_forge")),
    };
    Ok(Listing {
        source: source.id.clone(),
        repos,
        checked,
        empty,
    })
}

fn parse(text: &str) -> Result<Value, Unavailable> {
    json::parse(text).map_err(|_| Unavailable::new("bad_reply"))
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// A forge id may be a JSON number or string.
fn id_of(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::Number(n) => Some(n.clone()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

// ------------------------------------------------------------------ GitHub

struct GhSession<'a, R: ForgeRunner> {
    runner: &'a R,
    host: String,
    env: Vec<(String, String)>,
}

/// Splits `gh api --include` output into (header block, body).
fn split_response(text: &str) -> Result<(&str, &str), Unavailable> {
    if !text.starts_with("HTTP/") {
        return Err(Unavailable::new("bad_reply"));
    }
    for sep in ["\r\n\r\n", "\n\n"] {
        if let Some(at) = text.find(sep) {
            return Ok((&text[..at], &text[at + sep.len()..]));
        }
    }
    Err(Unavailable::new("bad_reply"))
}

fn header_present(headers: &str, name: &str) -> bool {
    headers.lines().skip(1).any(|line| {
        line.split_once(':')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(name))
    })
}

fn has_next(headers: &str) -> bool {
    headers.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("link") && v.contains("rel=\"next\"")
        })
    })
}

impl<R: ForgeRunner> GhSession<'_, R> {
    /// One GET with response headers. A token that is not SSO-authorized for
    /// the org makes GitHub silently drop private repos and say so only in
    /// `X-GitHub-SSO`; treat that header as unavailable.
    fn get(&self, path: &str) -> Result<(String, Value), Unavailable> {
        let args: Vec<String> = [
            "api",
            path,
            "--include",
            "--hostname",
            &self.host,
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let text = self.runner.run("gh", &args, &self.env)?;
        let (headers, body) = split_response(&text)?;
        if header_present(headers, "x-github-sso") {
            return Err(Unavailable::new("sso_not_authorized"));
        }
        Ok((headers.to_owned(), parse(body)?))
    }

    /// Every page, merged; a failure on any page fails the whole listing. A
    /// page shorter than `per_page` while a next page is advertised is a
    /// truncated reply.
    fn pages(&self, path: &str, key: Option<&str>) -> Result<Vec<Value>, Unavailable> {
        let mut items = Vec::new();
        for page in 1..=MAX_PAGES {
            let sep = if path.contains('?') { '&' } else { '?' };
            let (headers, body) =
                self.get(&format!("{path}{sep}per_page={PER_PAGE}&page={page}"))?;
            let list = match (&body, key) {
                (Value::Array(l), None) => l.clone(),
                (Value::Object(_), Some(k)) => body
                    .get(k)
                    .and_then(Value::as_array)
                    .ok_or_else(|| Unavailable::new("bad_reply"))?
                    .to_vec(),
                _ => return Err(Unavailable::new("bad_reply")),
            };
            let next = has_next(&headers);
            if next && list.len() < PER_PAGE {
                return Err(Unavailable::new("short_page"));
            }
            items.extend(list);
            if !next {
                return Ok(items);
            }
        }
        Err(Unavailable::new("too_many_pages"))
    }
}

fn github<R: ForgeRunner>(
    runner: &R,
    source: &Source,
    empty: &mut Vec<ListedRepo>,
) -> Result<Vec<ListedRepo>, Unavailable> {
    let host = &source.forge.host;
    // The token for exactly this account; never `gh auth switch`.
    let args: Vec<String> = [
        "auth",
        "token",
        "--hostname",
        host,
        "--user",
        &source.account,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let token = runner.run("gh", &args, &[]).map_err(|f| match f {
        Fail::Timeout | Fail::NoTool(_) => Unavailable::from(f),
        _ => Unavailable::new("no_token"),
    })?;
    let token = token.trim();
    if token.is_empty() {
        return Err(Unavailable::new("no_token"));
    }
    let var = gh_token_var(host);
    let gh = GhSession {
        runner,
        host: host.clone(),
        env: vec![(var.to_owned(), token.to_owned())],
    };
    // Identity is verified before any listing is read.
    let (_, me) = gh.get("user")?;
    match str_of(&me, "login") {
        Some(login) if login.eq_ignore_ascii_case(&source.account) => {}
        _ => return Err(Unavailable::new("identity_mismatch")),
    }
    let org = &source.scope;
    let repos = gh.pages(&format!("orgs/{org}/repos"), None)?;
    let mut out = Vec::new();
    // A repo created or pushed while paging can shift across a page boundary
    // and appear twice, or be skipped. A duplicate is dropped by id. A skipped
    // repo is safe: it only looks absent for one run, and revocation (T6)
    // needs absence from a complete listing plus two refused fetches.
    let mut seen = std::collections::BTreeSet::new();
    for repo in &repos {
        let (Some(id), Some(name)) = (id_of(repo, "id"), str_of(repo, "name")) else {
            return Err(Unavailable::new("bad_reply"));
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let branch = str_of(repo, "default_branch").unwrap_or("");
        let keep = match &source.match_rule {
            Match::None => true,
            Match::Prefix(p) => name.starts_with(p.as_str()),
            Match::Topic(t) => repo
                .get("topics")
                .and_then(Value::as_array)
                .is_some_and(|ts| ts.iter().any(|x| x.as_str() == Some(t.as_str()))),
            Match::Property {
                name: pn,
                value: pv,
            } => github_property(repo, pn, pv),
            Match::Marker => return Err(Unavailable::new("unsupported_match")),
        };
        let listed = ListedRepo {
            forge_repo_id: qualified_repo_id("github", host, &id),
            name: name.to_owned(),
            clone_url: format!("https://{host}/{org}/{name}.git"),
            default_branch: branch.to_owned(),
        };
        if branch.is_empty() {
            empty.push(listed);
        } else if keep {
            out.push(listed);
        }
    }
    Ok(out)
}

/// The repo's `custom_properties` (carried by the org repo list) has
/// `prop == value` (string, or a multi-select array containing it).
fn github_property(repo: &Value, prop: &str, value: &str) -> bool {
    match repo.get("custom_properties").and_then(|c| c.get(prop)) {
        Some(Value::String(s)) => s == value,
        Some(Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(value)),
        _ => false,
    }
}

// ------------------------------------------------------------ Azure DevOps

pub(crate) fn encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn az_rest_args(url: &str) -> Vec<String> {
    [
        "rest",
        "--method",
        "get",
        "--resource",
        ADO_RESOURCE,
        "--url",
        url,
        "--output",
        "json",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

fn az_get<R: ForgeRunner>(runner: &R, url: &str) -> Result<Value, Unavailable> {
    // No credential in our environment: `az` mints the token itself for the
    // verified signed-in account; we never hold it.
    parse(&runner.run("az", &az_rest_args(url), &[])?)
}

/// Like [`az_get`] but any successful reply counts; the body is not parsed
/// (a marker file need not be JSON and may carry a BOM).
fn az_exists<R: ForgeRunner>(runner: &R, url: &str) -> Result<(), Unavailable> {
    runner.probe("az", &az_rest_args(url), &[])?;
    Ok(())
}

/// The signed-in `az` account must be `account`.
pub(crate) fn az_verify<R: ForgeRunner>(runner: &R, account: &str) -> Result<(), Unavailable> {
    let args: Vec<String> = ["account", "show", "--output", "json"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let shown = parse(&runner.run("az", &args, &[])?)?;
    let who = shown
        .get("user")
        .and_then(|u| str_of(u, "name"))
        .unwrap_or("");
    if who.eq_ignore_ascii_case(account) {
        Ok(())
    } else {
        Err(Unavailable::new("identity_mismatch"))
    }
}

fn azure<R: ForgeRunner>(
    runner: &R,
    source: &Source,
    cache: &mut MarkerCache,
    checked: &mut std::collections::BTreeSet<String>,
    empty: &mut Vec<ListedRepo>,
) -> Result<Vec<ListedRepo>, Unavailable> {
    let host = &source.forge.host;
    az_verify(runner, &source.account)?;
    // `<org>/<project>` lists one project; a bare `<org>` lists every
    // project the account can read (the org-level repositories endpoint).
    let (org, project) = match source.scope.split_once('/') {
        Some((org, project)) => (org, Some(project)),
        None => (source.scope.as_str(), None),
    };
    if org.is_empty() || project.is_some_and(str::is_empty) {
        return Err(Unavailable::new("bad_scope"));
    }
    let org_base = format!("https://{host}/{}", encode(org));
    let base = match project {
        Some(project) => format!("{org_base}/{}", encode(project)),
        None => org_base.clone(),
    };
    let listing = az_get(
        runner,
        &format!("{base}/_apis/git/repositories?api-version=7.1"),
    )?;
    let list = listing
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| Unavailable::new("bad_reply"))?;
    // The API reports its own count; a mismatch is a truncated reply.
    match listing.get("count") {
        Some(Value::Number(n)) if n.parse::<usize>().ok() == Some(list.len()) => {}
        _ => return Err(Unavailable::new("short_page")),
    }
    // (repo, project, branch, forge_repo_id) for every readable repo.
    let mut candidates = Vec::new();
    for repo in list {
        let (Some(id), Some(name)) = (id_of(repo, "id"), str_of(repo, "name")) else {
            return Err(Unavailable::new("bad_reply"));
        };
        let disabled = matches!(repo.get("isDisabled"), Some(Value::Bool(true)));
        let branch = str_of(repo, "defaultBranch")
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
            .unwrap_or("");
        // An org-wide listing names each repo's own project in its clone URL.
        let Some(repo_project) =
            project.or_else(|| repo.get("project").and_then(|p| str_of(p, "name")))
        else {
            return Err(Unavailable::new("bad_reply"));
        };
        let listed = ListedRepo {
            forge_repo_id: qualified_repo_id("azure-devops", host, &id),
            name: name.to_owned(),
            clone_url: format!("{org_base}/{}/_git/{}", encode(repo_project), encode(name)),
            default_branch: branch.to_owned(),
        };
        if disabled || branch.is_empty() {
            empty.push(listed);
            continue;
        }
        candidates.push((id, listed));
    }
    let keep: Vec<bool> = match &source.match_rule {
        Match::None => vec![true; candidates.len()],
        Match::Prefix(p) => candidates
            .iter()
            .map(|(_, r)| r.name.starts_with(p.as_str()))
            .collect(),
        Match::Marker => {
            let found = ado_markers(runner, &base, &candidates, cache)?;
            checked.extend(candidates.iter().map(|(_, r)| r.forge_repo_id.clone()));
            found
        }
        Match::Property { .. } | Match::Topic(_) => {
            return Err(Unavailable::new("unsupported_match"))
        }
    };
    let out = candidates
        .into_iter()
        .zip(keep)
        .filter_map(|((_, r), k)| k.then_some(r))
        .collect();
    // The signed-in account must not have changed while we were reading.
    az_verify(runner, &source.account)?;
    Ok(out)
}

/// Marker presence for every candidate, checked on up to 8 threads (each
/// check is two `az` calls, about a second each). Results fold into `cache`
/// in order; the first failure fails the listing.
fn ado_markers<R: ForgeRunner>(
    runner: &R,
    base: &str,
    candidates: &[(String, ListedRepo)],
    cache: &mut MarkerCache,
) -> Result<Vec<bool>, Unavailable> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<MarkerEntry, Unavailable>>>> =
        Mutex::new(candidates.iter().map(|_| None).collect());
    let snapshot = &*cache;
    std::thread::scope(|scope| {
        for _ in 0..candidates.len().min(8) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                let Some((id, repo)) = candidates.get(at) else {
                    break;
                };
                let hit = ado_marker(
                    runner,
                    base,
                    id,
                    &repo.default_branch,
                    snapshot.get(&repo.forge_repo_id),
                );
                results.lock().unwrap_or_else(|e| e.into_inner())[at] = Some(hit);
            });
        }
    });
    let mut found = Vec::with_capacity(candidates.len());
    for ((_, repo), result) in candidates
        .iter()
        .zip(results.into_inner().unwrap_or_else(|e| e.into_inner()))
    {
        let entry = result.unwrap_or_else(|| Err(Unavailable::new("forge_error")))?;
        found.push(entry.found);
        cache.insert(repo.forge_repo_id.clone(), entry);
    }
    Ok(found)
}

/// `.loam-hub.json` at the default-branch root, reusing `cached` when the
/// default-branch commit is unchanged. An unchanged repo still costs one ref
/// call (the repo list carries no head commit and ADO has no project-wide ref
/// list), but no item call.
fn ado_marker<R: ForgeRunner>(
    runner: &R,
    base: &str,
    id: &str,
    branch: &str,
    cached: Option<&MarkerEntry>,
) -> Result<MarkerEntry, Unavailable> {
    let refs = az_get(
        runner,
        &format!(
            "{base}/_apis/git/repositories/{}/refs?filter=heads/{}&api-version=7.1",
            encode(id),
            encode(branch)
        ),
    )?;
    let oid = refs
        .get("value")
        .and_then(Value::as_array)
        .and_then(|v| {
            v.iter()
                .find(|r| str_of(r, "name") == Some(&format!("refs/heads/{branch}")))
        })
        .and_then(|r| str_of(r, "objectId"))
        .ok_or_else(|| Unavailable::new("bad_reply"))?
        .to_owned();
    if let Some(hit) = cached {
        if hit.oid == oid {
            return Ok(hit.clone());
        }
    }
    let url = format!(
        "{base}/_apis/git/repositories/{}/items?path=/{MARKER_FILE}&versionDescriptor.version={}&versionDescriptor.versionType=commit&api-version=7.1",
        encode(id),
        encode(&oid)
    );
    let found = match az_exists(runner, &url) {
        Ok(()) => true,
        Err(e) if e.reason() == "not_found" => false,
        Err(e) => return Err(e),
    };
    Ok(MarkerEntry { oid, found })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_split_and_headers() {
        let text =
            "HTTP/2.0 200 OK\r\nLink: <x>; rel=\"next\"\r\nX-GitHub-SSO: required\r\n\r\n[1]";
        let (h, b) = split_response(text).unwrap();
        assert_eq!(b, "[1]");
        assert!(has_next(h));
        assert!(header_present(h, "x-github-sso"));
        assert!(split_response("[1]").is_err());
    }

    #[test]
    fn encoding_keeps_unreserved_only() {
        assert_eq!(encode("a b/c"), "a%20b%2Fc");
    }
}
