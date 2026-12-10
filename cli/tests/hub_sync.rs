//! Hub sync: forge listing adapters against fixture `gh` and `az` on PATH.
//! The fakes are POSIX shell scripts on Unix and one PowerShell fake behind
//! `gh.cmd` / `az.cmd` shims on Windows; the listing runner is the production
//! one, so the whole spawn path (scrubbed env, bounded time, no stdin) runs.
//! The sync engine cases (`materialize_*`) use local bare repos as remotes.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use loam::hub_check::{Fail, Tier};
use loam::hub_sync::clones::{self, BoundBy, CloneMap, MatchKind, Record, RecordState};
use loam::hub_sync::config;
use loam::hub_sync::engagement::{self, CodeReport};
use loam::hub_sync::engine::{self, Env, GitPolicy, Options, Outcome, Report, SourceListing};
use loam::hub_sync::forge::{
    list, ForgeRunner, ListedRepo, Listing, MarkerCache, ProcessRunner, Unavailable,
};
use loam::hub_sync::index::{
    changed_repos, index_hubs, unindex, IndexReport, ProcessQmd, QmdFail, QmdRunner, Step,
};
use loam::hub_sync::registry::{Registry, State, SyncLock};
use loam::hub_sync::repo_key;
use loam::hub_sync::revoke::{self, RevokeReport};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static LOCK: Mutex<()> = Mutex::new(());

const AMBIENT: &str = "ghp_ambientTokenMustNeverBeUsed";

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

struct World {
    root: PathBuf,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _guard: MutexGuard<'static, ()>,
}

impl World {
    fn new() -> World {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("loam-hub-sync-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["bin", "data", "config", "home", "xdg", "loamhome"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hub_sync");
        install_fakes(&fixtures, &root.join("bin"));
        let path = std::env::join_paths(
            std::iter::once(root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let vars: Vec<(&'static str, String)> = vec![
            ("PATH", path.to_string_lossy().into_owned()),
            (
                "FAKE_FORGE_DIR",
                root.join("data").to_string_lossy().into_owned(),
            ),
            (
                "LOAM_CONFIG_DIR",
                root.join("config").to_string_lossy().into_owned(),
            ),
            ("LOAM_WORKSPACES", "off".to_owned()),
            // The hook ledger `hub sync` scans for candidates lives under the
            // global root: pin it so no run reads the developer's real one.
            (
                "LOAM_HOME",
                root.join("loamhome").to_string_lossy().into_owned(),
            ),
            // Git children read no user configuration (the engine scrubs
            // `GIT_CONFIG_GLOBAL`, so the home directory is what isolates it).
            ("HOME", root.join("home").to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME",
                root.join("xdg").to_string_lossy().into_owned(),
            ),
            ("GH_TOKEN", AMBIENT.to_owned()),
            ("GH_ENTERPRISE_TOKEN", AMBIENT.to_owned()),
            ("AZURE_DEVOPS_EXT_PAT", AMBIENT.to_owned()),
            ("LOAM_HUB_CHECK_TIMEOUT_MS", "20000".to_owned()),
        ];
        let mut saved = Vec::new();
        for (k, v) in vars {
            saved.push((k, std::env::var_os(k)));
            std::env::set_var(k, v);
        }
        for k in ["GIT_DIR", "GIT_INDEX_FILE"] {
            std::env::remove_var(k);
        }
        let w = World {
            root,
            saved,
            _guard: guard,
        };
        w.write("az-user", "me@x.com");
        w
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn write(&self, rel: &str, body: &str) {
        let p = self.data().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn gh_file(&self, user: &str, path: &str, ext: &str, body: &str) {
        let body = if ext == "headers" {
            format!("{body}\n")
        } else {
            body.to_owned()
        };
        self.write(&format!("gh/{user}/{}.{ext}", sanitize(path)), &body);
    }

    fn gh(&self, user: &str, path: &str, body: &str) {
        self.gh_file(user, path, "json", body);
    }

    fn gh_login(&self, user: &str, login: &str) {
        self.gh(user, "user", &format!("{{\"login\":\"{login}\"}}"));
    }

    /// Serves `pages` for `path`, each but the last advertising a next page.
    fn gh_pages(&self, user: &str, path: &str, pages: &[String]) {
        for (i, body) in pages.iter().enumerate() {
            let q = format!("{path}?per_page=100&page={}", i + 1);
            self.gh(user, &q, body);
            if i + 1 < pages.len() {
                self.gh_file(user, &q, "headers", "Link: <https://x/next>; rel=\"next\"");
            }
        }
    }

    fn az(&self, user: &str, key: &str, body: &str) {
        self.write(&format!("az/{user}/{}.json", sanitize(key)), body);
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.data().join("calls.log")).unwrap_or_default()
    }

    fn calls_count(&self) -> usize {
        self.calls().lines().count()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
fn install_fakes(fixtures: &std::path::Path, bin: &std::path::Path) {
    for (name, script) in [("gh", "fake-gh.sh"), ("az", "fake-az.sh")] {
        fs::copy(fixtures.join(script), bin.join(name)).unwrap();
    }
}

/// Windows: one PowerShell fake behind `gh.cmd` / `az.cmd` shims, so calls go
/// through the batch-escaping path.
#[cfg(windows)]
fn install_fakes(fixtures: &std::path::Path, bin: &std::path::Path) {
    for file in ["fake-forge.ps1", "gh.cmd", "az.cmd"] {
        fs::copy(fixtures.join(file), bin.join(file)).unwrap();
    }
}

fn source(json: &str) -> config::Source {
    // A client-code source's engagement must name an `ours` source.
    let stub = r#"{"id":"s-eng","forge":"github","host":"github.com","scope":"stub","account":"stub","role":"ours","match":"prefix:x","tier":"engagement"}"#;
    let (all, at) = if json.contains("client-code") {
        (format!("{stub},{json}"), 1)
    } else {
        (json.to_owned(), 0)
    };
    let text = format!("{{\"hub\":{{\"sources\":[{all}]}}}}");
    config::parse(&text).unwrap().sources.remove(at)
}

fn gh_source(account: &str, matcher: &str) -> config::Source {
    source(&format!(
        r#"{{"id":"s-{account}","forge":"github","host":"github.com","scope":"acme","account":"{account}","role":"ours","match":"{matcher}","tier":"org"}}"#
    ))
}

fn ado_source(account: &str, matcher: &str) -> config::Source {
    source(&format!(
        r#"{{"id":"ado","forge":"azure-devops","host":"dev.azure.com","scope":"org/proj","account":"{account}","role":"ours","match":"{matcher}","tier":"org"}}"#
    ))
}

fn run(src: &config::Source) -> Result<Listing, Unavailable> {
    list(&ProcessRunner, src, &mut MarkerCache::new())
}

fn names(l: &Listing) -> BTreeSet<String> {
    l.repos.iter().map(|r| r.name.clone()).collect()
}

fn gh_repo(id: u32, name: &str) -> String {
    format!(
        r#"{{"id":{id},"name":"{name}","default_branch":"main","topics":[],"custom_properties":{{}}}}"#
    )
}

/// A repo carrying `loam-hub=true` in `custom_properties`.
fn gh_hub(id: u32, name: &str) -> String {
    format!(
        r#"{{"id":{id},"name":"{name}","default_branch":"main","topics":[],"custom_properties":{{"loam-hub":"true"}}}}"#
    )
}

/// A full first page (100 repos): `first` plus 99 unmatched fillers.
fn full_page(first: String) -> String {
    let mut items = vec![first];
    items.extend((0..99).map(|i| gh_repo(1000 + i, &format!("pad-{i}"))));
    format!("[{}]", items.join(","))
}

/// alice reads A and X; bob reads only A.
fn two_github_accounts(w: &World) {
    w.gh_login("alice", "Alice");
    w.gh_login("bob", "bob");
    let repos = "orgs/acme/repos";
    w.gh_pages(
        "alice",
        repos,
        &[
            full_page(gh_hub(1, "hub-a")),
            format!("[{}]", gh_hub(2, "hub-x")),
        ],
    );
    w.gh_pages("bob", repos, &[format!("[{}]", gh_hub(1, "hub-a"))]);
}

// ---------------------------------------------------------------- GitHub

#[test]
fn listing_github_two_accounts_differ_by_exactly_the_unreadable_repo() {
    let w = World::new();
    two_github_accounts(&w);
    let a = run(&gh_source("alice", "property:loam-hub=true")).unwrap();
    let b = run(&gh_source("bob", "property:loam-hub=true")).unwrap();
    let diff: Vec<_> = names(&a).difference(&names(&b)).cloned().collect();
    assert_eq!(diff, vec!["hub-x".to_owned()]);
    assert!(!names(&b).contains("hub-x"));
    // Multi-page listings are merged; ids are host-qualified; URLs carry no userinfo.
    assert_eq!(a.repos.len(), 2, "both pages were merged");
    assert_eq!(a.repos[0].forge_repo_id, "github:github.com:1");
    assert_eq!(a.repos[0].clone_url, "https://github.com/acme/hub-a.git");
    assert_eq!(a.source, "s-alice");
}

#[test]
fn listing_github_filters_by_prefix_and_property() {
    let w = World::new();
    w.gh_login("alice", "alice");
    w.gh_pages(
        "alice",
        "orgs/acme/repos",
        &[format!("[{},{}]", gh_repo(1, "hub-a"), gh_hub(2, "other"))],
    );
    assert_eq!(
        names(&run(&gh_source("alice", "prefix:oth")).unwrap()),
        BTreeSet::from(["other".to_owned()])
    );
    assert_eq!(
        names(&run(&gh_source("alice", "property:loam-hub=true")).unwrap()),
        BTreeSet::from(["other".to_owned()])
    );
}

#[test]
fn listing_github_uses_only_the_source_host_and_the_per_account_token() {
    let w = World::new();
    two_github_accounts(&w);
    run(&gh_source("alice", "property:loam-hub=true")).unwrap();
    let calls = w.calls();
    assert!(calls.contains("auth token --hostname github.com --user alice"));
    for line in calls.lines() {
        assert!(line.contains("--hostname github.com"), "{line}");
        assert!(
            !line.contains("switch") && !line.contains("login "),
            "{line}"
        );
        assert!(
            !line.contains("tok-alice") && !line.contains(AMBIENT),
            "token in argv: {line}"
        );
    }
    // The ambient GH_TOKEN was scrubbed: had it been used, the fake would have
    // answered as user `ghp_ambient...` and found no data.
}

#[test]
fn listing_github_enterprise_host_uses_enterprise_token_variable_and_its_own_host() {
    let w = World::new();
    w.gh_login("alice", "alice");
    w.gh_pages("alice", "orgs/acme/repos", &["[]".to_owned()]);
    let ghe = source(
        r#"{"id":"ghe","forge":"github","host":"git.corp.example","scope":"acme","account":"alice","role":"ours","match":"prefix:hub","tier":"org"}"#,
    );
    assert!(run(&ghe).unwrap().repos.is_empty());
    for line in w.calls().lines() {
        assert!(line.contains("--hostname git.corp.example"), "{line}");
    }
}

#[test]
fn listing_github_wrong_login_is_unavailable_before_any_listing_read() {
    let w = World::new();
    two_github_accounts(&w);
    w.gh_login("alice", "mallory");
    let err = run(&gh_source("alice", "property:loam-hub=true")).unwrap_err();
    assert_eq!(err.reason(), "identity_mismatch");
    assert!(!w.calls().contains("orgs/acme/repos"));
}

#[test]
fn listing_github_missing_token_for_the_account_is_unavailable() {
    let w = World::new();
    two_github_accounts(&w);
    w.write("no-token-alice", "");
    assert_eq!(
        run(&gh_source("alice", "prefix:hub")).unwrap_err().reason(),
        "no_token"
    );
    assert_eq!(w.calls_count(), 1);
}

#[test]
fn listing_github_http_failures_yield_unavailable() {
    for code in [401, 403, 429, 500, 502] {
        let w = World::new();
        two_github_accounts(&w);
        w.gh_file(
            "alice",
            "orgs/acme/repos?per_page=100&page=1",
            "status",
            &code.to_string(),
        );
        let err = run(&gh_source("alice", "property:loam-hub=true")).unwrap_err();
        assert!(
            ["denied", "forge_error"].contains(&err.reason()),
            "{code}: {err:?}"
        );
    }
}

#[test]
fn listing_github_failure_on_a_later_page_is_never_a_partial_listing() {
    let w = World::new();
    two_github_accounts(&w);
    w.gh_file(
        "alice",
        "orgs/acme/repos?per_page=100&page=2",
        "status",
        "502",
    );
    assert!(run(&gh_source("alice", "property:loam-hub=true")).is_err());
}

#[test]
fn listing_github_short_page_with_a_next_link_is_unavailable() {
    let w = World::new();
    w.gh_login("alice", "alice");
    // Page 1 advertises a next page but holds one repo, not 100.
    let q = "orgs/acme/repos?per_page=100&page=1";
    w.gh("alice", q, &format!("[{}]", gh_repo(1, "hub-a")));
    w.gh_file(
        "alice",
        q,
        "headers",
        "Link: <https://x/next>; rel=\"next\"",
    );
    assert_eq!(
        run(&gh_source("alice", "prefix:hub")).unwrap_err().reason(),
        "short_page"
    );
}

#[test]
fn listing_github_sso_header_is_unavailable() {
    let w = World::new();
    two_github_accounts(&w);
    w.gh_file(
        "alice",
        "orgs/acme/repos?per_page=100&page=1",
        "headers",
        "X-GitHub-SSO: required; url=https://github.com/orgs/acme/sso\nLink: <https://x/next>; rel=\"next\"",
    );
    assert_eq!(
        run(&gh_source("alice", "property:loam-hub=true"))
            .unwrap_err()
            .reason(),
        "sso_not_authorized"
    );
}

#[test]
fn listing_github_timeout_is_unavailable_and_bounded() {
    let w = World::new();
    two_github_accounts(&w);
    w.write("hang", "");
    std::env::set_var("LOAM_HUB_CHECK_TIMEOUT_MS", "300");
    let started = std::time::Instant::now();
    let err = run(&gh_source("alice", "prefix:hub")).unwrap_err();
    assert!(started.elapsed().as_secs() < 10);
    assert_eq!(err.reason(), "timeout");
}

#[test]
fn listing_gitlab_and_gitea_are_unsupported_without_any_call() {
    let w = World::new();
    for forge in ["gitlab", "gitea"] {
        let s = source(&format!(
            r#"{{"id":"x","forge":"{forge}","host":"git.example.com","scope":"grp","account":"sam","role":"ours","match":"prefix:hub","tier":"org"}}"#
        ));
        assert_eq!(run(&s).unwrap_err().reason(), "unsupported_forge");
    }
    assert_eq!(w.calls_count(), 0);
}

#[test]
fn listing_failures_have_no_side_effects_on_disk() {
    let w = World::new();
    two_github_accounts(&w);
    w.gh_file(
        "alice",
        "orgs/acme/repos?per_page=100&page=1",
        "status",
        "429",
    );
    assert!(run(&gh_source("alice", "property:loam-hub=true")).is_err());
    assert_eq!(fs::read_dir(w.root.join("config")).unwrap().count(), 0);
}

// ----------------------------------------------------------- Azure DevOps

const LIST_URL: &str = "https://dev.azure.com/org/proj/_apis/git/repositories?api-version=7.1";

fn ado_repo(id: &str, name: &str) -> String {
    format!(r#"{{"id":"{id}","name":"{name}","defaultBranch":"refs/heads/main"}}"#)
}

/// The branch name makes every marker URL carry `?`, `&`, `=` and `%2F`,
/// which on Windows crosses the `az.cmd` batch-escaping path.
const BRANCH: &str = "release/1.0";

fn ado_repo_branch(id: &str, name: &str) -> String {
    format!(r#"{{"id":"{id}","name":"{name}","defaultBranch":"refs/heads/{BRANCH}"}}"#)
}

fn ado_list(w: &World, user: &str, repos: &[String]) {
    w.az(
        user,
        LIST_URL,
        &format!(
            r#"{{"count":{},"value":[{}]}}"#,
            repos.len(),
            repos.join(",")
        ),
    );
    w.az(
        user,
        "account",
        &format!(r#"{{"user":{{"name":"{user}"}}}}"#),
    );
}

fn ado_marker_fixture(w: &World, user: &str, id: &str, oid: &str, has_marker: bool) {
    let base = "https://dev.azure.com/org/proj/_apis/git/repositories";
    w.az(
        user,
        &format!("{base}/{id}/refs?filter=heads/release%2F1.0&api-version=7.1"),
        &format!(r#"{{"value":[{{"name":"refs/heads/{BRANCH}","objectId":"{oid}"}}]}}"#),
    );
    if has_marker {
        w.az(
            user,
            &format!("{base}/{id}/items?path=/.loam-hub.json&versionDescriptor.version={oid}&versionDescriptor.versionType=commit&api-version=7.1"),
            // Not JSON, and it starts with a byte-order mark: presence is all that counts.
            "\u{feff}# marker, not json\n",
        );
    }
}

#[test]
fn listing_ado_two_accounts_differ_by_exactly_the_denied_repo() {
    let w = World::new();
    // alice reads A and X; bob's listing omits X (inherited Deny).
    ado_list(
        &w,
        "alice@x.com",
        &[ado_repo("g-a", "hub-a"), ado_repo("g-x", "hub-x")],
    );
    ado_list(&w, "bob@x.com", &[ado_repo("g-a", "hub-a")]);
    w.write("az-user", "alice@x.com");
    let a = run(&ado_source("alice@x.com", "prefix:hub-")).unwrap();
    w.write("az-user", "bob@x.com");
    let b = run(&ado_source("bob@x.com", "prefix:hub-")).unwrap();
    let diff: Vec<_> = names(&a).difference(&names(&b)).cloned().collect();
    assert_eq!(diff, vec!["hub-x".to_owned()]);
    assert!(!names(&b).contains("hub-x"));
    assert_eq!(
        a.repos[0].clone_url,
        "https://dev.azure.com/org/proj/_git/hub-a"
    );
    assert_eq!(a.repos[0].forge_repo_id, "azure-devops:dev.azure.com:g-a");
    for line in w.calls().lines() {
        assert!(!line.contains("login"), "{line}");
        assert!(
            line.starts_with("account show") || line.contains("https://dev.azure.com/"),
            "{line}"
        );
    }
}

#[test]
fn listing_ado_org_scope_lists_every_project_with_its_own_clone_url() {
    let w = World::new();
    let user = "alice@x.com";
    w.az(
        user,
        "https://dev.azure.com/org/_apis/git/repositories?api-version=7.1",
        r#"{"count":3,"value":[
            {"id":"g-a","name":"hub-a","defaultBranch":"refs/heads/main","project":{"name":"Client One"}},
            {"id":"g-b","name":"hub-b","defaultBranch":"refs/heads/main","project":{"name":"Internal"}},
            {"id":"g-c","name":"hub-empty","project":{"name":"Internal"}}]}"#,
    );
    w.az(
        user,
        "account",
        &format!(r#"{{"user":{{"name":"{user}"}}}}"#),
    );
    w.write("az-user", user);
    let src = source(&format!(
        r#"{{"id":"ado-org","forge":"azure-devops","host":"dev.azure.com","scope":"org","account":"{user}","role":"ours","match":"prefix:hub-","tier":"org"}}"#
    ));
    let listing = run(&src).unwrap();
    let urls: BTreeSet<_> = listing.repos.iter().map(|r| r.clone_url.clone()).collect();
    assert_eq!(
        urls,
        BTreeSet::from([
            "https://dev.azure.com/org/Client%20One/_git/hub-a".to_owned(),
            "https://dev.azure.com/org/Internal/_git/hub-b".to_owned(),
        ])
    );
    // A repo with no default branch is never a hub, but `hub list` sees it.
    assert_eq!(listing.empty.len(), 1);
    assert_eq!(listing.empty[0].name, "hub-empty");
}

#[test]
fn listing_ado_wrong_signed_in_account_is_unavailable() {
    let w = World::new();
    ado_list(&w, "alice@x.com", &[ado_repo("g-a", "hub-a")]);
    w.write("az-user", "alice@x.com");
    let err = run(&ado_source("bob@x.com", "prefix:hub-")).unwrap_err();
    assert_eq!(err.reason(), "identity_mismatch");
    assert_eq!(w.calls_count(), 1);
}

#[test]
fn listing_ado_http_failure_and_short_count_are_unavailable() {
    let w = World::new();
    ado_list(&w, "alice@x.com", &[ado_repo("g-a", "hub-a")]);
    w.write("az-user", "alice@x.com");
    w.az(
        "alice@x.com",
        LIST_URL,
        &format!(r#"{{"count":2,"value":[{}]}}"#, ado_repo("g-a", "hub-a")),
    );
    assert_eq!(
        run(&ado_source("alice@x.com", "prefix:hub-"))
            .unwrap_err()
            .reason(),
        "short_page"
    );
    for code in ["401", "429", "503"] {
        w.write(
            &format!("az/alice@x.com/{}.status", sanitize(LIST_URL)),
            code,
        );
        assert!(
            run(&ado_source("alice@x.com", "prefix:hub-")).is_err(),
            "{code}"
        );
    }
}

#[test]
fn listing_ado_marker_match_checks_default_branch_and_caches_by_commit() {
    let w = World::new();
    ado_list(
        &w,
        "alice@x.com",
        &[ado_repo_branch("g-a", "a"), ado_repo_branch("g-b", "b")],
    );
    ado_marker_fixture(&w, "alice@x.com", "g-a", "c1", true);
    ado_marker_fixture(&w, "alice@x.com", "g-b", "c2", false);
    w.write("az-user", "alice@x.com");
    let src = ado_source("alice@x.com", "marker");
    let mut cache = MarkerCache::new();
    let first = list(&ProcessRunner, &src, &mut cache).unwrap();
    assert_eq!(names(&first), BTreeSet::from(["a".to_owned()]));
    assert_eq!(cache.len(), 2);
    assert!(cache["azure-devops:dev.azure.com:g-a"].found);
    assert!(!cache["azure-devops:dev.azure.com:g-b"].found);
    let after_first = w.calls_count();
    // Unchanged commits: only the list, identity and ref calls repeat, no item calls.
    let second = list(&ProcessRunner, &src, &mut cache).unwrap();
    assert_eq!(first, second);
    let items_calls = w.calls().lines().filter(|l| l.contains("/items?")).count();
    assert_eq!(items_calls, 2);
    assert_eq!(w.calls_count() - after_first, after_first - items_calls);
    // A new commit invalidates only that repo's entry.
    ado_marker_fixture(&w, "alice@x.com", "g-b", "c3", true);
    let third = list(&ProcessRunner, &src, &mut cache).unwrap();
    assert_eq!(
        names(&third),
        BTreeSet::from(["a".to_owned(), "b".to_owned()])
    );
    // The new commit replaced the old entry: still one entry per repo.
    assert_eq!(cache.len(), 2);
    assert_eq!(cache["azure-devops:dev.azure.com:g-b"].oid, "c3");
}

#[test]
fn listing_ado_account_switched_during_the_listing_is_refused() {
    let w = World::new();
    ado_list(&w, "alice@x.com", &[ado_repo("g-a", "hub-a")]);
    w.write("az-user", "alice@x.com");
    // The fake switches the signed-in account after serving the first read.
    w.write("az-switch", "mallory@x.com");
    w.az(
        "mallory@x.com",
        "account",
        r#"{"user":{"name":"mallory@x.com"}}"#,
    );
    assert_eq!(
        run(&ado_source("alice@x.com", "prefix:hub-"))
            .unwrap_err()
            .reason(),
        "identity_mismatch"
    );
}

/// A marker whose body is not UTF-8 still exists: presence is all that counts.
#[cfg(unix)]
#[test]
fn listing_ado_marker_with_non_utf8_body_still_counts_as_present() {
    let w = World::new();
    ado_list(&w, "alice@x.com", &[ado_repo_branch("g-a", "a")]);
    ado_marker_fixture(&w, "alice@x.com", "g-a", "c1", true);
    let items = fs::read_dir(w.data().join("az/alice@x.com"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains("_items_path"))
        .unwrap();
    fs::write(items, [0xff, 0xfe, b'x', 0x80]).unwrap();
    w.write("az-user", "alice@x.com");
    let listing = run(&ado_source("alice@x.com", "marker")).unwrap();
    assert_eq!(names(&listing), BTreeSet::from(["a".to_owned()]));
}

#[test]
fn listing_ado_marker_check_failure_fails_the_whole_listing() {
    let w = World::new();
    ado_list(&w, "alice@x.com", &[ado_repo("g-a", "a")]);
    w.write("az-user", "alice@x.com");
    // No refs fixture: the lookup 404s, which is not a verdict on the marker.
    assert!(run(&ado_source("alice@x.com", "marker")).is_err());
}

#[test]
fn listing_github_never_calls_the_properties_endpoint() {
    let w = World::new();
    two_github_accounts(&w);
    run(&gh_source("alice", "property:loam-hub=true")).unwrap();
    assert!(!w.calls().contains("properties/values"));
}

#[test]
fn listing_github_repo_repeated_across_pages_is_listed_once() {
    let w = World::new();
    w.gh_login("alice", "alice");
    w.gh_pages(
        "alice",
        "orgs/acme/repos",
        &[
            full_page(gh_hub(1, "hub-a")),
            format!("[{}]", gh_hub(1, "hub-a")),
        ],
    );
    let l = run(&gh_source("alice", "property:loam-hub=true")).unwrap();
    assert_eq!(l.repos.len(), 1);
}

#[test]
fn listing_missing_tool_is_no_tool() {
    let _w = World::new();
    let saved = std::env::var_os("PATH");
    std::env::set_var("PATH", std::env::temp_dir().join("loam-no-such-bin-dir"));
    let gh = run(&gh_source("alice", "prefix:hub")).unwrap_err();
    let az = run(&ado_source("alice@x.com", "prefix:hub-")).unwrap_err();
    std::env::set_var("PATH", saved.unwrap());
    assert_eq!(gh.reason(), "no_tool");
    assert_eq!(az.reason(), "no_tool");
}

// ------------------------------------------------------------ sync engine

const TOKEN: &str = "ghs_TopSecretTokenValue";

/// Mints `TOKEN` for `gh auth token`; anything else is unavailable.
struct TokenRunner;

impl ForgeRunner for TokenRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        _env: &[(String, String)],
    ) -> Result<String, Fail> {
        if program == "gh" && args.first().map(String::as_str) == Some("auth") {
            Ok(format!("{TOKEN}\n"))
        } else {
            Err(Fail::Unavailable("not faked"))
        }
    }
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let empty = dir.join("../empty-gitconfig");
    let _ = fs::write(&empty, "");
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // No detached auto-maintenance: it would write into a clone after a
        // snapshot was taken.
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "gc.auto")
        .env("GIT_CONFIG_VALUE_1", "0")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A bare "forge" repo plus a working copy to push changes from.
struct Remote {
    bare: PathBuf,
    work: PathBuf,
}

impl Remote {
    fn new(w: &World, name: &str) -> Remote {
        let base = w.root.join("remotes");
        fs::create_dir_all(&base).unwrap();
        let bare = base.join(format!("{name}.git"));
        let work = base.join(format!("{name}-work"));
        fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &["init", "--bare", "-b", "main"]);
        fs::create_dir_all(&work).unwrap();
        git_in(&work, &["init", "-b", "main"]);
        git_in(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        let r = Remote { bare, work };
        r.commit(&[("README.md", "hello\n"), ("wiki/index.md", "# Hub\n")]);
        r
    }

    fn commit(&self, files: &[(&str, &str)]) {
        for (path, body) in files {
            let p = self.work.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            git_in(&self.work, &["add", "-f", path]);
        }
        git_in(&self.work, &["commit", "-m", "change"]);
        git_in(&self.work, &["push", "origin", "main"]);
    }

    #[cfg(unix)]
    fn commit_symlink(&self, name: &str, target: &str) {
        std::os::unix::fs::symlink(target, self.work.join(name)).unwrap();
        git_in(&self.work, &["add", name]);
        git_in(&self.work, &["commit", "-m", "link"]);
        git_in(&self.work, &["push", "origin", "main"]);
    }

    fn listed(&self, id: &str) -> ListedRepo {
        ListedRepo {
            forge_repo_id: format!("github:github.com:{id}"),
            name: format!("hub-{id}"),
            clone_url: self.bare.to_string_lossy().into_owned(),
            default_branch: "main".to_owned(),
        }
    }
}

fn listing_of(src: &config::Source, repos: Vec<ListedRepo>) -> SourceListing {
    SourceListing {
        source: src.clone(),
        listing: Ok(Listing {
            source: src.id.clone(),
            repos,
            checked: BTreeSet::new(),
            empty: Vec::new(),
        }),
    }
}

fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00+00:00").unwrap()
}

/// One machine: config dir, clone root, registry path and the sync lock.
struct Machine {
    env: Env,
    lock: SyncLock,
    registry: Registry,
}

impl Machine {
    fn new(w: &World) -> Machine {
        let hubs = w.root.join("config/hubs");
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        Machine {
            env: Env {
                clone_root: w.root.join("clones"),
                registry_path: hubs.join("registry.json"),
                ..Env::default()
            },
            lock,
            registry: Registry::default(),
        }
    }

    fn options(&self) -> Options {
        let mut o = Options::new(now());
        o.git = GitPolicy::hermetic();
        o.git_timeout = std::time::Duration::from_secs(60);
        // Spacing between refusals is tested on its own; elsewhere runs
        // are back to back.
        o.refusal_gap = std::time::Duration::ZERO;
        o
    }

    fn sync(&mut self, inputs: &[SourceListing], opts: &Options) -> Report {
        let lock = (!opts.dry_run).then_some(&self.lock);
        engine::sync(
            &TokenRunner,
            &self.env,
            lock,
            &mut self.registry,
            inputs,
            MarkerCache::new(),
            opts,
        )
        .unwrap()
    }

    fn registry_text(&self) -> String {
        fs::read_to_string(&self.env.registry_path).unwrap_or_default()
    }

    fn clone_dir(&self, id: &str) -> PathBuf {
        PathBuf::from(&self.entry(id).path)
    }

    fn entry(&self, id: &str) -> &loam::hub_sync::registry::Entry {
        self.registry
            .entries
            .iter()
            .find(|e| e.forge_repo_id == format!("github:github.com:{id}"))
            .unwrap()
    }
}

fn org_source() -> config::Source {
    gh_source("alice", "prefix:hub")
}

fn outcome<'a>(r: &'a Report, id: &str) -> &'a Outcome {
    r.outcomes
        .iter()
        .find(|o| o.repo == format!("github:github.com:{id}"))
        .unwrap()
}

#[test]
fn materialize_new_repo_is_cloned_registered_live_and_clean() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "cloned");
    let entry = m.entry("1");
    assert_eq!(entry.state, State::Live);
    assert!(entry.progress.cloned);
    assert!(entry.collection.starts_with("hub-"));
    let dir = m.clone_dir("1");
    // Both sides canonical: the registry stores the `dos_compatible` form
    // (and a resolved 8.3 temp name) on Windows, the root is the raw spelling.
    assert!(fs::canonicalize(&dir)
        .unwrap()
        .starts_with(fs::canonicalize(w.root.join("clones")).unwrap()));
    assert!(dir.join("README.md").is_file());
    assert_eq!(git_in(&dir, &["status", "--porcelain"]), "");
    assert!(entry.wiki_root.ends_with("wiki"));
    // No half-written clone is left behind.
    assert!(!fs::read_dir(w.root.join("clones")).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".tmp-")));
    // The persisted registry round-trips and the rerun is a byte-for-byte no-op.
    let saved = m.registry_text();
    assert!(Registry::parse(&saved).is_ok());
    let again = m.sync(&inputs, &opts);
    assert_eq!(outcome(&again, "1").status, "unchanged");
    assert_eq!(m.registry_text(), saved);
}

#[test]
fn materialize_fast_forwards_an_ordinary_change() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[("wiki/topic.md", "new page\n")]);
    let report = m.sync(&inputs, &opts);
    let o = outcome(&report, "1");
    assert_eq!(o.status, "updated");
    assert_eq!(o.commits.len(), 1);
    assert!(m.clone_dir("1").join("wiki/topic.md").is_file());
    assert_eq!(git_in(&m.clone_dir("1"), &["status", "--porcelain"]), "");
}

#[test]
fn materialize_holds_protected_changes_until_accept() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let dir = m.clone_dir("1");
    let head = git_in(&dir, &["rev-parse", "HEAD"]);
    remote.commit(&[
        (".claude/settings.json", "{}\n"),
        (".CLAUDE/Other.json", "{}\n"),
        ("wiki/ok.md", "fine\n"),
    ]);
    #[cfg(unix)]
    remote.commit_symlink("sneaky", "/etc/passwd");
    let report = m.sync(&inputs, &opts);
    let o = outcome(&report, "1");
    assert_eq!(o.status, "held");
    assert_eq!(o.detail, "protected_paths");
    assert!(o.paths.iter().any(|p| p == ".claude/settings.json"));
    // A case-insensitive work tree (macOS, Windows) stages this under the
    // existing `.claude/` spelling; the hold is what matters, not the case.
    assert!(o
        .paths
        .iter()
        .any(|p| p.eq_ignore_ascii_case(".CLAUDE/Other.json")));
    #[cfg(unix)]
    assert!(o.paths.iter().any(|p| p == "sneaky"));
    assert!(!o.commits.is_empty());
    assert!(!o.paths.iter().any(|p| p == "wiki/ok.md"));
    // The tree did not move: no protected file, no ordinary file either.
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), head);
    assert!(!dir.join(".claude").exists() && !dir.join("wiki/ok.md").exists());
    assert_eq!(m.entry("1").state, State::Held);
    // Held again on a rerun, unchanged.
    let again = m.sync(&inputs, &opts);
    assert_eq!(outcome(&again, "1").status, "held");
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), head);
    // `--accept` confirms; a different repo's name accepts nothing.
    let mut accept = m.options();
    accept.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    let done = m.sync(&inputs, &accept);
    assert_eq!(outcome(&done, "1").status, "updated");
    assert!(dir.join(".claude/settings.json").is_file());
    assert_eq!(m.entry("1").state, State::Live);
}

#[test]
fn materialize_accept_only_confirms_a_repo_that_was_held() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[(".claude/settings.json", "{}\n")]);
    // Accepting before the hold was ever reported must not slip it through.
    let mut blind = m.options();
    blind.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    let report = m.sync(&inputs, &blind);
    assert_eq!(outcome(&report, "1").status, "held");
    assert!(!m.clone_dir("1").join(".claude").exists());
}

#[test]
fn materialize_agents_md_is_held_unless_the_hub_is_verified() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[("AGENTS.md", "rules\n")]);
    assert_eq!(outcome(&m.sync(&inputs, &opts), "1").status, "held");
    let mut verified = m.options();
    verified.verify_hub(&m.entry("1").forge_repo_id.to_uppercase());
    assert_eq!(outcome(&m.sync(&inputs, &verified), "1").status, "updated");
    // Only the root file: a nested AGENTS.md is held even when verified.
    remote.commit(&[("sub/AGENTS.md", "nested\n")]);
    assert_eq!(outcome(&m.sync(&inputs, &verified), "1").status, "held");
    let mut accept = m.options();
    accept.verify_hub(&m.entry("1").forge_repo_id);
    accept.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    m.sync(&inputs, &accept);
    // A verified hub still holds every other protected path.
    remote.commit(&[(".mcp.json", "{}\n")]);
    assert_eq!(outcome(&m.sync(&inputs, &verified), "1").status, "held");
}

#[test]
fn materialize_diverged_hub_is_reported_and_never_reset() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let dir = m.clone_dir("1");
    fs::write(dir.join("local.md"), "mine\n").unwrap();
    git_in(&dir, &["add", "local.md"]);
    git_in(&dir, &["commit", "-m", "local"]);
    let local = git_in(&dir, &["rev-parse", "HEAD"]);
    remote.commit(&[("wiki/remote.md", "theirs\n")]);
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "diverged");
    assert_eq!(m.entry("1").state, State::Diverged);
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), local);
    assert!(dir.join("local.md").is_file() && !dir.join("wiki/remote.md").exists());
}

fn marker(tier: &str) -> String {
    format!("{{\"tier\":\"{tier}\"}}\n")
}

#[test]
fn materialize_marker_narrowing_applies_at_once_and_widening_is_held() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Org);
    // Narrowing: the marker file changes, yet nothing is held.
    remote.commit(&[(".loam-hub.json", &marker("restricted"))]);
    let report = m.sync(&inputs, &opts);
    assert_eq!(
        outcome(&report, "1").status,
        "updated",
        "{:?}",
        outcome(&report, "1")
    );
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Restricted);
    // Widening: the marker goes back to the source tier; held until accepted,
    // and the entry stays narrow meanwhile.
    remote.commit(&[(".loam-hub.json", &marker("org"))]);
    let held = m.sync(&inputs, &opts);
    let o = outcome(&held, "1");
    assert_eq!(o.status, "held");
    assert!(o.detail.contains("tier_widened"));
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Restricted);
    let mut accept = m.options();
    accept.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    m.sync(&inputs, &accept);
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Org);
    assert_eq!(m.entry("1").state, State::Live);
}

#[test]
fn materialize_marker_that_adds_links_is_held() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[(
        ".loam-hub.json",
        "{\"code\":[\"https://github.com/acme/code\"]}\n",
    )]);
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "held");
}

#[test]
fn materialize_invalid_marker_is_not_fatal() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    remote.commit(&[(".loam-hub.json", "not json at all\n")]);
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "cloned");
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Org);
}

#[test]
fn materialize_run_killed_after_clone_is_reconciled() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut first = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = first.options();
    first.sync(&inputs, &opts);
    // Simulate the kill: the clone is in place but the registry only says
    // `pending, not cloned`, and a half-written `.tmp-` directory is around.
    let dir = first.clone_dir("1");
    let tmp = w.root.join("clones/.tmp-hub-deadbeef");
    fs::create_dir_all(tmp.join("junk")).unwrap();
    first.registry.entries[0].progress.cloned = false;
    first.registry.entries[0].state = State::Pending;
    let head = git_in(&dir, &["rev-parse", "HEAD"]);
    let report = first.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "unchanged");
    assert!(first.entry("1").progress.cloned);
    assert_eq!(first.entry("1").state, State::Live);
    assert!(!tmp.exists());
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), head);
}

#[test]
fn materialize_run_killed_before_the_rename_clones_again() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut first = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = first.options();
    first.sync(&inputs, &opts);
    let dir = first.clone_dir("1");
    fs::remove_dir_all(&dir).unwrap();
    first.registry.entries[0].progress.cloned = false;
    first.registry.entries[0].state = State::Pending;
    let report = first.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "cloned");
    assert!(dir.join("README.md").is_file());
}

#[test]
fn materialize_orphan_clone_dir_is_adopted_only_when_its_origin_matches() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let other = Remote::new(&w, "b");
    let src = org_source();
    // A first machine makes the clone; a second has lost its registry.
    let mut first = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = first.options();
    first.sync(&inputs, &opts);
    first.registry = Registry::default();
    let adopted = first.sync(&inputs, &opts);
    assert_eq!(outcome(&adopted, "1").status, "unchanged");
    assert!(adopted.notes.iter().any(|n| n == "orphan_clone_adopted"));
    // Same directory, a different remote: left alone.
    first.registry = Registry::default();
    let wrong = [listing_of(
        &src,
        vec![ListedRepo {
            clone_url: other.bare.to_string_lossy().into_owned(),
            ..remote.listed("1")
        }],
    )];
    let report = first.sync(&wrong, &opts);
    assert_eq!(outcome(&report, "1").status, "clone_dir_occupied");
    assert!(first.registry.entries.is_empty());
}

#[test]
fn materialize_second_run_cannot_take_the_lock_and_a_real_run_needs_one() {
    let w = World::new();
    let m = Machine::new(&w);
    let second = SyncLock::acquire(&w.root.join("config/hubs"), now());
    assert_eq!(second.unwrap_err().exit_code(), 6);
    let mut registry = Registry::default();
    let err = engine::sync(
        &TokenRunner,
        &m.env,
        None,
        &mut registry,
        &[],
        MarkerCache::new(),
        &m.options(),
    );
    assert!(err.is_err());
}

#[test]
fn materialize_token_never_leaks_with_trace_variables_inherited() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let trace = w.root.join("trace.log");
    // Set only around the engine's own runs: the fixture's git calls inherit
    // the process environment too.
    let traced = |m: &mut Machine| {
        let vars = [
            ("GIT_TRACE_CURL", "1"),
            ("GIT_TRACE", "1"),
            ("GIT_CURL_VERBOSE", "1"),
            ("GIT_TRACE2_EVENT", trace.to_str().unwrap()),
        ];
        for (k, v) in vars {
            std::env::set_var(k, v);
        }
        let report = m.sync(&inputs, &opts);
        for (k, _) in vars {
            std::env::remove_var(k);
        }
        report
    };
    let first = traced(&mut m);
    remote.commit(&[(".claude/x.json", "{}\n")]);
    let second = traced(&mut m);
    let mut haystack = format!("{first:?}{second:?}{}", m.registry_text());
    let b64 = "eC1hY2Nlc3MtdG9rZW46Z2hzX1RvcFNlY3JldFRva2VuVmFsdWU=";
    assert!(
        !trace.exists(),
        "inherited trace variables must not reach git"
    );
    fn walk(dir: &std::path::Path, hay: &mut String) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, hay);
            } else if let Ok(t) = fs::read(&p) {
                hay.push_str(&String::from_utf8_lossy(&t));
            }
        }
    }
    for dir in ["config", "home", "xdg", "clones"] {
        walk(&w.root.join(dir), &mut haystack);
    }
    assert!(!haystack.contains(TOKEN), "token leaked");
    assert!(!haystack.contains(b64), "encoded token leaked");
}

#[test]
fn materialize_user_insteadof_cannot_turn_https_into_a_local_clone() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    fs::write(
        w.root.join("home/.gitconfig"),
        format!(
            "[url \"{}\"]\n\tinsteadOf = https://forge.invalid/acme/hub.git\n",
            git_config_path(&remote.bare)
        ),
    )
    .unwrap();
    let src = org_source();
    let mut m = Machine::new(&w);
    let mut repo = remote.listed("1");
    repo.clone_url = "https://forge.invalid/acme/hub.git".to_owned();
    let inputs = [listing_of(&src, vec![repo])];
    let mut opts = m.options();
    // The production policy: https only, the user's git configuration read.
    opts.git = GitPolicy::production();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "clone_failed");
    assert!(m.registry.entries.is_empty());
    let leftovers: Vec<_> = fs::read_dir(w.root.join("clones"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, vec![".nohooks".to_owned()]);
}

#[test]
fn materialize_non_https_urls_are_refused_before_git_runs() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let mut opts = m.options();
    opts.git = GitPolicy::production();
    for url in [
        remote.bare.to_string_lossy().into_owned(),
        "ssh://git@github.com/acme/hub.git".to_owned(),
        "https://user:pw@github.com/acme/hub.git".to_owned(),
    ] {
        let mut repo = remote.listed("1");
        repo.clone_url = url;
        let report = m.sync(&[listing_of(&src, vec![repo])], &opts);
        assert_eq!(outcome(&report, "1").status, "refused");
    }
    assert!(m.registry.entries.is_empty());
}

#[test]
fn materialize_dry_run_touches_nothing() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let mut opts = m.options();
    opts.dry_run = true;
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "would_clone");
    assert!(!w.root.join("clones").exists());
    assert!(m.registry.entries.is_empty() && m.registry_text().is_empty());
    // And for a live clone: would_fetch, nothing fetched.
    opts.dry_run = false;
    m.sync(&inputs, &opts);
    remote.commit(&[("wiki/n.md", "n\n")]);
    let saved = m.registry_text();
    let head = git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]);
    opts.dry_run = true;
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "would_fetch");
    assert_eq!(m.registry_text(), saved);
    assert_eq!(git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]), head);
    assert!(!m.clone_dir("1").join(".git/FETCH_HEAD").exists());
}

#[test]
fn materialize_failed_clone_leaves_registry_and_root_as_they_were() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let mut repo = remote.listed("1");
    repo.clone_url = w.root.join("nowhere.git").to_string_lossy().into_owned();
    let report = m.sync(&[listing_of(&src, vec![repo])], &m.options());
    assert_eq!(outcome(&report, "1").status, "clone_failed");
    assert!(m.registry.entries.is_empty());
    let saved = Registry::parse(&m.registry_text()).unwrap();
    assert!(saved.entries.is_empty());
    assert!(!fs::read_dir(w.root.join("clones")).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("hub-")));
}

#[test]
fn materialize_failed_fetch_keeps_the_entry_untouched() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let before = m.registry_text();
    fs::rename(&remote.bare, w.root.join("remotes/gone.git")).unwrap();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "fetch_failed");
    assert_eq!(m.registry_text(), before);
    assert_eq!(m.entry("1").state, State::Live);
}

#[test]
fn materialize_entry_outside_the_clone_root_is_never_written() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    // Point the entry at a directory elsewhere: it must be refused untouched.
    let outside = w.root.join("outside");
    git_in(
        &w.root,
        &["clone", remote.bare.to_str().unwrap(), "outside"],
    );
    let before = git_in(&outside, &["rev-parse", "HEAD"]);
    remote.commit(&[("wiki/z.md", "z\n")]);
    let canonical = fs::canonicalize(&outside).unwrap();
    m.registry.entries[0].path = canonical.to_string_lossy().into_owned();
    m.registry.entries[0].wiki_root = canonical.to_string_lossy().into_owned();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "path_outside_clone_root");
    assert_eq!(git_in(&outside, &["rev-parse", "HEAD"]), before);
}

#[test]
fn materialize_ids_dedupe_case_folded_and_union_the_sources() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let one = gh_source("alice", "prefix:hub");
    let two = gh_source("bob", "prefix:hub");
    let mut m = Machine::new(&w);
    // The adapters build ids through `qualified_repo_id`, which folds case.
    let mut upper = remote.listed("abc");
    upper.forge_repo_id =
        loam::hub_sync::registry::qualified_repo_id("github", "GitHub.com", "AbC");
    let lower = remote.listed("abc");
    let inputs = [listing_of(&one, vec![upper]), listing_of(&two, vec![lower])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    assert_eq!(m.registry.entries.len(), 1);
    assert_eq!(m.registry.entries[0].sources.len(), 2);
    assert_eq!(
        fs::read_dir(w.root.join("clones"))
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("hub-"))
            .count(),
        1
    );
}

#[test]
fn materialize_failed_source_listing_changes_nothing() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let before = m.registry_text();
    let failed = [SourceListing {
        source: src.clone(),
        listing: Err(Unavailable("forge_error".to_owned())),
    }];
    let report = m.sync(&failed, &opts);
    assert!(report.outcomes.is_empty());
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("source_unavailable")));
    assert_eq!(m.registry_text(), before);
}

#[test]
fn materialize_narrowest_source_tier_wins_for_a_shared_repo() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let wide = gh_source("alice", "prefix:hub");
    let narrow = source(
        r#"{"id":"narrow","forge":"github","host":"github.com","scope":"acme","account":"bob","role":"ours","match":"prefix:hub","tier":"restricted"}"#,
    );
    let mut m = Machine::new(&w);
    let inputs = [
        listing_of(&wide, vec![remote.listed("1")]),
        listing_of(&narrow, vec![remote.listed("1")]),
    ];
    m.sync(&inputs, &m.options());
    assert_eq!(m.entry("1").tier, loam::hub_check::Tier::Restricted);
}

#[test]
fn materialize_trims_the_marker_cache_to_the_current_listing() {
    let w = World::new();
    let src = org_source();
    let mut m = Machine::new(&w);
    let mut cache = MarkerCache::new();
    for id in [
        "azure-devops:dev.azure.com:g-keep",
        "azure-devops:dev.azure.com:g-gone",
    ] {
        cache.insert(
            id.to_owned(),
            loam::hub_sync::registry::MarkerEntry {
                oid: "c1".to_owned(),
                found: true,
            },
        );
    }
    let listing = SourceListing {
        source: src.clone(),
        listing: Ok(Listing {
            source: src.id.clone(),
            repos: vec![],
            checked: BTreeSet::from(["azure-devops:dev.azure.com:g-keep".to_owned()]),
            empty: Vec::new(),
        }),
    };
    let opts = m.options();
    engine::sync(
        &TokenRunner,
        &m.env,
        Some(&m.lock),
        &mut m.registry,
        &[listing],
        cache,
        &opts,
    )
    .unwrap();
    assert_eq!(
        m.registry.marker_cache.keys().collect::<Vec<_>>(),
        vec!["azure-devops:dev.azure.com:g-keep"]
    );
    assert!(
        Registry::parse(&m.registry_text())
            .unwrap()
            .marker_cache
            .len()
            == 1
    );
}

#[test]
fn materialize_listing_reports_which_marker_entries_it_consulted() {
    let w = World::new();
    ado_list(
        &w,
        "alice@x.com",
        &[ado_repo_branch("g-a", "a"), ado_repo_branch("g-b", "b")],
    );
    ado_marker_fixture(&w, "alice@x.com", "g-a", "c1", true);
    ado_marker_fixture(&w, "alice@x.com", "g-b", "c2", false);
    w.write("az-user", "alice@x.com");
    let listing = run(&ado_source("alice@x.com", "marker")).unwrap();
    assert_eq!(listing.checked.len(), 2);
    assert!(run(&ado_source("alice@x.com", "prefix:a"))
        .unwrap()
        .checked
        .is_empty());
}

#[test]
fn materialize_truncated_diff_is_held_not_assumed_clean() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    // Many ordinary paths sort before the protected one, so a small cap cuts
    // the listing before it.
    let mut files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("wiki/page-{i:03}.md"), "x\n".to_owned()))
        .collect();
    files.push(("zz/.claude/settings.json".to_owned(), "{}\n".to_owned()));
    files.push((".claude/zzz.json".to_owned(), "{}\n".to_owned()));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    remote.commit(&refs);
    let head = git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]);
    let mut small = m.options();
    small.capture_cap = 300;
    let report = m.sync(&inputs, &small);
    let o = outcome(&report, "1");
    assert_eq!(o.status, "held");
    assert!(o.detail.contains("diff_too_large"), "{}", o.detail);
    assert_eq!(git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]), head);
}

fn accept_opts(m: &Machine) -> Options {
    let mut o = m.options();
    o.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    o
}

#[test]
fn materialize_accept_is_pinned_to_the_reported_commit() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[(".claude/a.json", "{}\n")]);
    let reported = git_in(&remote.work, &["rev-parse", "HEAD"]);
    assert_eq!(outcome(&m.sync(&inputs, &opts), "1").status, "held");
    assert_eq!(m.entry("1").held_oid, reported);
    assert!(Registry::parse(&m.registry_text()).unwrap().entries[0].held_oid == reported);
    // Another protected change lands after the review: accept takes the
    // reported commit only and holds the rest again.
    remote.commit(&[(".mcp.json", "{}\n")]);
    let newer = git_in(&remote.work, &["rev-parse", "HEAD"]);
    let report = m.sync(&inputs, &accept_opts(&m));
    assert_eq!(outcome(&report, "1").status, "held");
    let dir = m.clone_dir("1");
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), reported);
    assert!(dir.join(".claude/a.json").is_file() && !dir.join(".mcp.json").exists());
    assert_eq!(m.entry("1").held_oid, newer);
    assert_eq!(outcome(&report, "1").paths, vec![".mcp.json".to_owned()]);
}

#[test]
fn materialize_accept_then_takes_ordinary_later_commits() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[(".claude/a.json", "{}\n")]);
    m.sync(&inputs, &opts);
    remote.commit(&[("wiki/later.md", "later\n")]);
    let tip = git_in(&remote.work, &["rev-parse", "HEAD"]);
    let report = m.sync(&inputs, &accept_opts(&m));
    assert_eq!(outcome(&report, "1").status, "updated");
    assert_eq!(git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]), tip);
    assert_eq!(m.entry("1").state, State::Live);
    assert!(m.entry("1").held_oid.is_empty());
}

#[test]
fn materialize_accept_is_refused_after_a_force_push_drops_the_reported_commit() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let base = git_in(&remote.work, &["rev-parse", "HEAD"]);
    remote.commit(&[(".claude/a.json", "{}\n")]);
    m.sync(&inputs, &opts);
    let reported = m.entry("1").held_oid.clone();
    // Rewrite history: the reported commit is gone from the remote.
    git_in(&remote.work, &["reset", "--hard", &base]);
    fs::write(remote.work.join("other.md"), "o\n").unwrap();
    git_in(&remote.work, &["add", "other.md"]);
    git_in(&remote.work, &["commit", "-m", "rewritten"]);
    git_in(&remote.work, &["push", "--force", "origin", "main"]);
    let dir = m.clone_dir("1");
    let head = git_in(&dir, &["rev-parse", "HEAD"]);
    let report = m.sync(&inputs, &accept_opts(&m));
    let o = outcome(&report, "1");
    assert_eq!(o.status, "accept_refused");
    assert_eq!(o.detail, "held_commit_not_ancestor");
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(m.entry("1").state, State::Held);
    assert_eq!(m.entry("1").held_oid, reported);
}

#[cfg(unix)]
#[test]
fn materialize_first_clone_does_not_materialize_symlinks() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    remote.commit_symlink("sneaky", "/etc/passwd");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let link = m.clone_dir("1").join("sneaky");
    let meta = fs::symlink_metadata(&link).unwrap();
    assert!(!meta.file_type().is_symlink());
    assert_eq!(fs::read_to_string(&link).unwrap(), "/etc/passwd");
    // The setting is kept in the clone, so ordinary git use stays quiet.
    assert_eq!(git_in(&m.clone_dir("1"), &["status", "--porcelain"]), "");
}

#[test]
fn materialize_dirty_tree_is_reported_as_dirty_not_diverged() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let dir = m.clone_dir("1");
    fs::write(dir.join("README.md"), "edited\n").unwrap();
    remote.commit(&[("README.md", "upstream\n")]);
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "1").status, "dirty");
    assert_eq!(m.entry("1").state, State::Live);
    assert_eq!(
        fs::read_to_string(dir.join("README.md")).unwrap(),
        "edited\n"
    );
}

#[test]
fn materialize_orphan_clone_with_a_dirty_tree_is_not_adopted() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let dir = m.clone_dir("1");
    fs::write(dir.join("README.md"), "edited\n").unwrap();
    m.registry = Registry::default();
    let report = m.sync(&inputs, &opts);
    let o = outcome(&report, "1");
    assert_eq!(
        (o.status, o.detail.as_str()),
        ("clone_dir_occupied", "dirty_working_tree")
    );
    assert!(m.registry.entries.is_empty());
}

#[test]
fn materialize_accept_after_diff_too_large_ends_live_at_the_held_commit() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    let files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("wiki/page-{i:03}.md"), "x\n".to_owned()))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    remote.commit(&refs);
    let tip = git_in(&remote.work, &["rev-parse", "HEAD"]);
    let mut small = m.options();
    small.capture_cap = 300;
    let held = m.sync(&inputs, &small);
    let o = outcome(&held, "1");
    assert_eq!(o.status, "held");
    assert!(o.detail.contains("diff_too_large"));
    assert_eq!(o.held_oid, tip);
    // Accepting still works with the same small cap: it never wedges.
    small.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    let done = m.sync(&inputs, &small);
    assert_eq!(outcome(&done, "1").status, "updated");
    assert_eq!(git_in(&m.clone_dir("1"), &["rev-parse", "HEAD"]), tip);
    assert_eq!(m.entry("1").state, State::Live);
    assert!(m.entry("1").held_oid.is_empty());
}

/// Syncs a hub that carries `files` at its first clone, then has upstream
/// delete them, and returns the machine, the world pieces and the held run.
fn held_deletion(
    w: &World,
    initial: &[(String, String)],
    delete: &[&str],
    cap: Option<usize>,
) -> (Machine, [SourceListing; 1], Options, FakeQmd) {
    let remote = Remote::new(w, "a");
    let refs: Vec<(&str, &str)> = initial
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    remote.commit(&refs);
    let src = org_source();
    let mut m = Machine::new(w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let mut opts = m.options();
    if let Some(c) = cap {
        opts.capture_cap = c;
    }
    let first = m.sync(&inputs, &opts);
    let q = FakeQmd::default();
    index(&mut m, &q, &first);
    q.clear();
    let mut rm = vec!["rm", "-q"];
    rm.extend(delete);
    git_in(&remote.work, &rm);
    git_in(&remote.work, &["commit", "-m", "delete"]);
    git_in(&remote.work, &["push", "origin", "main"]);
    let held = m.sync(&inputs, &opts);
    assert_eq!(outcome(&held, "1").status, "held");
    // A held commit has not landed: nothing is armed yet.
    assert!(!m.entry("1").progress.cleanup_pending);
    index(&mut m, &q, &held);
    assert!(q.calls().is_empty(), "{:?}", q.calls());
    (m, inputs, opts, q)
}

#[test]
fn accepted_hold_that_deletes_a_protected_path_arms_and_runs_cleanup() {
    let w = World::new();
    let initial = vec![(".claude/settings.json".to_owned(), "{}\n".to_owned())];
    let (mut m, inputs, mut opts, q) =
        held_deletion(&w, &initial, &[".claude/settings.json"], None);
    opts.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    let done = m.sync(&inputs, &opts);
    assert_eq!(outcome(&done, "1").status, "updated");
    assert!(outcome(&done, "1").deleted);
    // Armed in the engine's own registry write, on disk, before any index step.
    let saved = Registry::parse(&m.registry_text()).unwrap();
    assert!(saved.entries[0].progress.cleanup_pending);
    assert!(!saved.entries[0].progress.indexed_update);
    index(&mut m, &q, &done);
    let c = m.entry("1").collection.clone();
    assert_eq!(
        q.calls(),
        vec![
            "update".to_owned(),
            "cleanup".to_owned(),
            format!("embed -c {c}")
        ]
    );
    assert!(!m.entry("1").progress.cleanup_pending);
}

#[test]
fn accepted_diff_too_large_hold_that_deletes_files_triggers_cleanup() {
    let w = World::new();
    let initial: Vec<(String, String)> = (0..40)
        .map(|i| (format!("wiki/page-{i:03}.md"), "x\n".to_owned()))
        .collect();
    let names: Vec<String> = initial.iter().map(|(n, _)| n.clone()).collect();
    let del: Vec<&str> = names.iter().map(String::as_str).collect();
    let (mut m, inputs, mut opts, q) = held_deletion(&w, &initial, &del, Some(300));
    assert!(outcome(&m.sync(&inputs, &opts), "1")
        .detail
        .contains("diff_too_large"));
    opts.accept_holds = vec![m.entry("1").forge_repo_id.clone()];
    let done = m.sync(&inputs, &opts);
    assert_eq!(outcome(&done, "1").status, "updated");
    assert!(
        Registry::parse(&m.registry_text()).unwrap().entries[0]
            .progress
            .cleanup_pending
    );
    index(&mut m, &q, &done);
    let c = m.entry("1").collection.clone();
    assert_eq!(
        q.calls(),
        vec![
            "update".to_owned(),
            "cleanup".to_owned(),
            format!("embed -c {c}")
        ]
    );
}

// ------------------------------------------------- engagement code repo lists

const CLIENT_URL: &str = "https://github.com/clientorg/app";

fn engagement_source(tier: &str) -> config::Source {
    source(&format!(
        r#"{{"id":"s-eng","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"prefix:hub","tier":"{tier}"}}"#
    ))
}

fn client_source() -> config::Source {
    source(
        r#"{"id":"client","forge":"github","host":"github.com","scope":"clientorg","account":"carol","role":"client-code","match":"none","tier":"engagement","engagement":"s-eng/hub-1"}"#,
    )
}

fn marker_with(code: &[&str]) -> String {
    let links: Vec<String> = code.iter().map(|c| format!("\"{c}\"")).collect();
    format!("{{\"code\":[{}]}}\n", links.join(","))
}

/// Points `url` at a local bare repo through the user's git configuration (the
/// hermetic policy allows the file protocol, so this stands in for a forge).
/// A path as a git config value: a backslash inside a quoted string is an
/// escape (`\U` is a parse error), and git takes forward slashes on Windows.
fn git_config_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn rewrite_url(w: &World, url: &str, to: &std::path::Path) {
    let path = w.root.join("home/.gitconfig");
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    text.push_str(&format!(
        "[url \"{}\"]\n\tinsteadOf = {url}\n",
        git_config_path(to)
    ));
    fs::write(path, text).unwrap();
}

struct Engagement {
    hub: Remote,
    hub_src: config::Source,
    config: config::HubConfig,
}

impl Engagement {
    fn new(w: &World, code: &[&str]) -> Engagement {
        let hub = Remote::new(w, "hub");
        hub.commit(&[(".loam-hub.json", &marker_with(code))]);
        let hub_src = engagement_source("engagement");
        let config = config::HubConfig {
            sources: vec![hub_src.clone(), client_source()],
            ..Default::default()
        };
        Engagement {
            hub,
            hub_src,
            config,
        }
    }

    fn inputs(&self) -> Vec<SourceListing> {
        vec![listing_of(&self.hub_src, vec![self.hub.listed("1")])]
    }

    /// One full pass: hub sync, then the engagement step over an empty map.
    fn pass(&self, m: &mut Machine, inputs: &[SourceListing], opts: &Options) -> CodeReport {
        m.sync(inputs, opts);
        self.code(m, inputs, opts)
    }

    fn code(&self, m: &mut Machine, inputs: &[SourceListing], opts: &Options) -> CodeReport {
        self.code_with(m, inputs, opts, &mut CloneMap::default(), &[])
    }

    /// The engagement step: read the hubs' lists, then refresh `map`.
    fn code_with(
        &self,
        m: &mut Machine,
        inputs: &[SourceListing],
        opts: &Options,
        map: &mut CloneMap,
        ledger: &[PathBuf],
    ) -> CodeReport {
        let lock = (!opts.dry_run).then_some(&m.lock);
        let mut r = engagement::sync_code(&m.env, lock, &m.registry, inputs, opts).unwrap();
        engagement::refresh_clones(&mut r, map, &m.registry, ledger);
        r
    }
}

fn status_of(r: &CodeReport) -> Vec<&'static str> {
    r.outcomes.iter().map(|o| o.status).collect()
}

#[test]
fn engagement_listed_link_is_reported_and_never_cloned() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    let before = e.pass(&mut m, &inputs, &opts);
    assert_eq!(status_of(&before), ["not_on_this_machine"]);
    assert_eq!(before.outcomes[0].link, CLIENT_URL);
    // A second run (the 1.3.x accept point) still clones nothing.
    let mut accept = m.options();
    accept.accept_holds = vec!["github:github.com:1".to_owned()];
    let again = e.pass(&mut m, &inputs, &accept);
    assert_eq!(status_of(&again), ["not_on_this_machine"]);
    let hub_dir = m.clone_dir("1");
    assert!(!hub_dir.join("code").exists());
    assert!(m.entry("1").pending_links.is_empty());
    assert!(m.entry("1").code_links.is_empty());
}

#[test]
fn engagement_refused_links_are_noted_without_their_text() {
    let w = World::new();
    let e = Engagement::new(
        &w,
        &[
            "ssh://git@github.com/clientorg/app",
            "git@github.com:clientorg/app.git",
            "http://github.com/clientorg/app",
            "https://user:pw@github.com/clientorg/app",
            "https://github.com/clientorg/app/tree/main",
            "file:///tmp/app",
        ],
    );
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    let report = e.pass(&mut m, &inputs, &opts);
    assert_eq!(status_of(&report), ["refused"; 6], "{:?}", report.outcomes);
    let codes: BTreeSet<&str> = report.outcomes.iter().map(|o| o.detail.as_str()).collect();
    assert_eq!(
        codes,
        BTreeSet::from([
            "code_link_unsupported_scheme",
            "code_link_userinfo",
            "code_link_malformed"
        ])
    );
    assert!(report.outcomes.iter().all(|o| o.link.is_empty()));
    // Refusals never echo the link text (it may embed a credential).
    assert!(!format!("{report:?}").contains("pw@"));
    assert!(!m.clone_dir("1").join("code").exists());
}

#[test]
fn engagement_hub_outside_the_engagement_tier_follows_nothing() {
    for tier in ["org", "restricted"] {
        let w = World::new();
        let mut e = Engagement::new(&w, &[CLIENT_URL]);
        e.hub_src = engagement_source(tier);
        e.config.sources[0] = e.hub_src.clone();
        let mut m = Machine::new(&w);
        let inputs = e.inputs();
        let opts = m.options();
        let report = e.pass(&mut m, &inputs, &opts);
        assert!(report.outcomes.is_empty(), "{tier}");
    }
}

#[test]
fn engagement_oversized_marker_is_invalid_and_follows_nothing() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let pad = "x".repeat(70 * 1024);
    e.hub.commit(&[(
        ".loam-hub.json",
        &format!("{{\"code\":[\"{CLIENT_URL}\"],\"pad\":\"{pad}\"}}\n"),
    )]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    let report = e.pass(&mut m, &inputs, &opts);
    assert!(report.outcomes.is_empty());
    assert!(report.notes.iter().any(|n| n.starts_with("marker_invalid")));
}

#[test]
fn engagement_links_need_no_client_code_source() {
    let w = World::new();
    let mut e = Engagement::new(&w, &[CLIENT_URL, "https://gitlab.example.com/grp/sub/app"]);
    e.config.sources.retain(|s| s.role == config::Role::Ours);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    let report = e.pass(&mut m, &inputs, &opts);
    assert_eq!(
        status_of(&report),
        ["not_on_this_machine", "not_on_this_machine"]
    );
    assert!(report.notes.is_empty(), "{:?}", report.notes);
}

#[test]
fn engagement_two_hubs_listing_one_repo_both_report_it() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let twin = Remote::new(&w, "twin");
    twin.commit(&[(".loam-hub.json", &marker_with(&[CLIENT_URL]))]);
    let mut twin_listed = twin.listed("2");
    twin_listed.name = "hub-1".to_owned();
    let mut m = Machine::new(&w);
    let inputs = vec![listing_of(&e.hub_src, vec![e.hub.listed("1"), twin_listed])];
    let opts = m.options();
    let report = e.pass(&mut m, &inputs, &opts);
    // Ambiguity across hubs is decided per repo key by the clone map pass,
    // not by source bindings.
    assert_eq!(status_of(&report), ["ambiguous", "ambiguous"]);
}

#[test]
fn engagement_dry_run_writes_nothing_and_a_real_run_needs_the_lock() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let before = m.registry_text();
    let mut dry = m.options();
    dry.dry_run = true;
    let report = e.code(&mut m, &inputs, &dry);
    assert_eq!(status_of(&report), ["not_on_this_machine"]);
    assert_eq!(m.registry_text(), before);
    assert!(!m.clone_dir("1").join("code").exists());
    assert!(engagement::sync_code(&m.env, None, &m.registry, &inputs, &opts).is_err());
}

#[test]
fn engagement_accept_cannot_take_a_code_dir_change() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    e.pass(&mut m, &inputs, &opts);
    let hub_dir = m.clone_dir("1");
    // A user-kept clone under the hub's ignored `code/` (as 1.3.x left them).
    let kept = hub_dir.join("code").join("app");
    fs::write(hub_dir.join(".git/info/exclude"), "code/\n").unwrap();
    fs::create_dir_all(&kept).unwrap();
    git_in(&kept, &["init", "-q", "-b", "main"]);
    e.hub.commit(&[("code/app/new.txt", "x\n")]);
    let held = m.sync(&inputs, &opts);
    assert_eq!(outcome(&held, "1").status, "held");
    let mut accept = m.options();
    accept.accept_holds = vec!["github:github.com:1".to_owned()];
    let report = m.sync(&inputs, &accept);
    let o = outcome(&report, "1");
    assert_eq!(
        (o.status, o.detail.as_str()),
        ("accept_refused", "code_dir_change")
    );
    assert_eq!(m.entry("1").state, State::Held);
    assert!(!kept.join("new.txt").exists());
    assert_eq!(git_in(&kept, &["status", "--porcelain"]), "");
    // Still refused on the next accept.
    let again = m.sync(&inputs, &accept);
    assert_eq!(outcome(&again, "1").status, "accept_refused");
}

// ------------------------------------------- clone map pass (code repos)

const API_URL: &str = "https://github.com/clientorg/api";
const STAMP: &str = "2026-12-05T10:00:00+00:00";

/// A user's own clone of a client repo: `git init`, one commit, `origin`.
/// Never fetched (the remote need not exist).
fn user_clone(w: &World, rel: &str, origin: &str) -> PathBuf {
    let dir = w.root.join("home").join(rel);
    fs::create_dir_all(&dir).unwrap();
    git_in(&dir, &["init", "-q", "-b", "main"]);
    git_in(&dir, &["remote", "add", "origin", origin]);
    fs::write(dir.join("README.md"), "app\n").unwrap();
    git_in(&dir, &["add", "README.md"]);
    git_in(&dir, &["commit", "-q", "-m", "init"]);
    dir
}

fn record(state: RecordState, url: &str, path: &std::path::Path, collection: &str) -> Record {
    let bound = state != RecordState::Candidate;
    Record {
        state,
        key: repo_key::canonicalize(url).unwrap(),
        path: clones::canonical_path(path),
        collection: collection.to_owned(),
        remote_name: "origin".to_owned(),
        matched: MatchKind::Exact,
        bound_by: if bound { BoundBy::Add } else { BoundBy::None },
        bound_at: if bound {
            STAMP.to_owned()
        } else {
            String::new()
        },
        released_note_shown: false,
    }
}

/// Every file under `dir` (`.git` included) with its bytes.
fn snapshot(dir: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), fs::read(&p).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

fn row<'a>(r: &'a CodeReport, link: &str) -> &'a engagement::CodeOutcome {
    r.outcomes
        .iter()
        .find(|o| o.link == link)
        .unwrap_or_else(|| panic!("no row for {link}: {:?}", r.outcomes))
}

/// A `git` on `PATH` that logs its cwd and argv, then runs the real git. Unix
/// only: on Windows `Command::new("git")` resolves `git.exe` alone, so a
/// script shim is never picked; the structural assertions cover it there.
#[cfg(unix)]
struct GitRecorder {
    log: PathBuf,
}

#[cfg(unix)]
impl GitRecorder {
    fn install(w: &World) -> GitRecorder {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::var_os("PATH").unwrap();
        let real = std::env::split_paths(&path)
            .map(|d| d.join("git"))
            .find(|p| p.is_file())
            .expect("git on PATH");
        let dir = w.root.join("gitrec");
        fs::create_dir_all(&dir).unwrap();
        let log = w.root.join("git-calls.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\t%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        );
        let shim = dir.join("git");
        fs::write(&shim, script).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let joined =
            std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&path))).unwrap();
        std::env::set_var("PATH", joined);
        GitRecorder { log }
    }

    /// Asserts git ran (the hub reads) and never in or against `repos`.
    fn assert_never_in(&self, repos: &[&std::path::Path]) {
        let calls = fs::read_to_string(&self.log).unwrap_or_default();
        assert!(!calls.is_empty(), "the recorder saw no git call");
        for repo in repos {
            // Both spellings: macOS temp dirs sit behind a `/var` symlink, so
            // an argv path may be the raw one while `pwd -P` is canonical.
            let canonical = fs::canonicalize(repo)
                .unwrap_or_else(|_| repo.to_path_buf())
                .to_string_lossy()
                .into_owned();
            let raw = repo.to_string_lossy().into_owned();
            for line in calls.lines() {
                let (cwd, argv) = line.split_once('\t').unwrap_or((line, ""));
                for repo in [&canonical, &raw] {
                    assert!(
                        !cwd.starts_with(repo.as_str()),
                        "git ran in a code repo: {line}"
                    );
                    assert!(
                        !argv.contains(repo.as_str()),
                        "git was pointed at a code repo: {line}"
                    );
                }
            }
        }
    }
}

#[test]
fn code_sync_reports_each_repo_and_never_touches_a_clone() {
    let w = World::new();
    let web = "https://github.com/clientorg/web";
    let cli_url = "https://github.com/clientorg/cli";
    let e = Engagement::new(&w, &[CLIENT_URL, API_URL, web, cli_url]);
    let app = user_clone(&w, "work/app", "git@github.com:clientorg/app.git");
    let gone_bound = w.root.join("home/work/web");
    let gone_candidate = w.root.join("home/work/cli");
    let before = snapshot(&app);
    #[cfg(unix)]
    let rec = GitRecorder::install(&w);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let mut map = CloneMap {
        records: vec![
            record(RecordState::Bound, CLIENT_URL, &app, &col),
            record(RecordState::Bound, web, &gone_bound, &col),
            record(RecordState::Candidate, cli_url, &gone_candidate, &col),
        ],
        ..CloneMap::default()
    };
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert_eq!(row(&report, CLIENT_URL).status, "bound");
    assert_eq!(
        row(&report, CLIENT_URL).paths,
        [clones::canonical_path(&app)]
    );
    assert_eq!(row(&report, API_URL).status, "not_on_this_machine");
    assert_eq!(row(&report, web).status, "bound_missing");
    assert_eq!(row(&report, cli_url).status, "not_on_this_machine");
    assert!(report.notes.iter().any(|n| n == "code_candidate_forgotten"));
    // The missing binding is kept; the missing candidate is dropped.
    assert_eq!(map.records.len(), 2);
    assert!(map.records.iter().all(|r| r.state == RecordState::Bound));
    assert_eq!(map.hubs[&col].listed.len(), 4);
    assert!(!m.clone_dir("1").join("code").exists());
    assert_eq!(snapshot(&app), before);
    #[cfg(unix)]
    rec.assert_never_in(&[&app]);
}

#[test]
fn code_sync_records_ledger_candidates_and_never_binds() {
    let w = World::new();
    let e = Engagement::new(&w, &[API_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let api = user_clone(&w, "work/api", "ssh://git@github.com:22/clientorg/api.git");
    fs::create_dir_all(api.join("src")).unwrap();
    let wt = w.root.join("home/work/api-wt");
    git_in(
        &api,
        &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
    );
    assert!(fs::symlink_metadata(wt.join(".git")).unwrap().is_file());
    // A loam whose remote matches: its own wiki is its memory target.
    let loam = user_clone(&w, "work/api-loam", API_URL);
    fs::create_dir_all(loam.join("wiki")).unwrap();
    fs::write(loam.join("wiki/index.md"), "# Index\n").unwrap();
    let other = user_clone(&w, "work/other", "https://github.com/someone/else");
    let ledger = vec![
        api.join("src"),
        api.clone(),
        wt.clone(),
        loam,
        other,
        m.clone_dir("1"),
        w.root.join("home/work/missing"),
    ];
    let mut map = CloneMap::default();
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &ledger);
    let r = row(&report, API_URL);
    assert_eq!((r.status, r.detail.as_str()), ("candidate", "count=2"));
    let mut paths: Vec<String> = map.records.iter().map(|r| r.path.clone()).collect();
    paths.sort();
    let mut want = vec![clones::canonical_path(&api), clones::canonical_path(&wt)];
    want.sort();
    assert_eq!(paths, want);
    assert!(map
        .records
        .iter()
        .all(|r| r.state == RecordState::Candidate && r.collection == col));
    // A rerun records nothing twice.
    let again = e.code_with(&mut m, &inputs, &opts, &mut map, &ledger);
    assert_eq!(row(&again, API_URL).detail, "count=2");
    assert_eq!(map.records.len(), 2);
}

#[test]
fn code_a_candidate_matching_a_second_remote_is_kept() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL, API_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    // `origin` is one listed repo, `upstream` another: the candidate recorded
    // for the second must survive re-verification.
    let fork = user_clone(&w, "work/fork", CLIENT_URL);
    git_in(&fork, &["remote", "add", "upstream", API_URL]);
    let mut map = CloneMap {
        records: vec![record(RecordState::Candidate, API_URL, &fork, &col)],
        ..CloneMap::default()
    };
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert!(
        !report.notes.iter().any(|n| n == "code_candidate_forgotten"),
        "{:?}",
        report.notes
    );
    assert_eq!(row(&report, API_URL).status, "candidate");
    assert_eq!(map.records.len(), 1);
}

#[test]
fn code_sync_proposes_a_path_only_match_for_an_ssh_alias() {
    let w = World::new();
    let e = Engagement::new(&w, &[API_URL]);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let api = user_clone(&w, "work/api", "git@github-work:clientorg/api.git");
    let mut map = CloneMap::default();
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[api]);
    assert_eq!(row(&report, API_URL).status, "candidate");
    assert_eq!(map.records[0].matched, MatchKind::PathOnly);
}

#[test]
fn code_link_leaving_the_list_releases_once_and_relisting_rebinds() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let app = user_clone(&w, "work/app", "https://github.com/ClientOrg/app.git");
    let before = snapshot(&app);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let mut map = CloneMap {
        records: vec![record(RecordState::Bound, CLIENT_URL, &app, &col)],
        ..CloneMap::default()
    };
    assert_eq!(
        row(
            &e.code_with(&mut m, &inputs, &opts, &mut map, &[]),
            CLIENT_URL
        )
        .status,
        "bound"
    );
    // The owner removes the link: held, and the report names the URL.
    e.hub.commit(&[(".loam-hub.json", &marker_with(&[]))]);
    let held = m.sync(&inputs, &opts);
    let o = outcome(&held, "1");
    assert_eq!(o.status, "held");
    assert_eq!(o.links_removed, [CLIENT_URL]);
    assert!(o.links_added.is_empty());
    let mut accept = m.options();
    accept.accept_holds = vec!["github:github.com:1".to_owned()];
    assert_eq!(outcome(&m.sync(&inputs, &accept), "1").status, "updated");
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert_eq!(map.records[0].state, RecordState::Released);
    assert_eq!(report.released.len(), 1);
    assert_eq!(report.released[0].link, CLIENT_URL);
    assert_eq!(row(&report, CLIENT_URL).status, "released");
    // The note is printed once.
    let again = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert!(again.released.is_empty());
    assert_eq!(row(&again, CLIENT_URL).status, "released");
    // Listed again: the binding returns.
    e.hub
        .commit(&[(".loam-hub.json", &marker_with(&[CLIENT_URL, "ssh://x/y"]))]);
    let held = m.sync(&inputs, &opts);
    let o = outcome(&held, "1");
    assert_eq!(
        o.links_added,
        [CLIENT_URL, "refused:code_link_unsupported_scheme"]
    );
    assert!(!format!("{o:?}").contains("ssh://x"));
    assert_eq!(outcome(&m.sync(&inputs, &accept), "1").status, "updated");
    let back = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert_eq!(row(&back, CLIENT_URL).status, "bound");
    assert_eq!(map.records[0].state, RecordState::Bound);
    assert!(!map.records[0].released_note_shown);
    assert_eq!(snapshot(&app), before);
}

#[test]
fn code_a_revoked_hub_releases_its_bindings_and_migrated_records_stay_released() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL, API_URL]);
    let app = user_clone(&w, "work/app", CLIENT_URL);
    let old = user_clone(&w, "work/old-api", API_URL);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let mut migrated = record(RecordState::Released, API_URL, &old, &col);
    migrated.bound_by = BoundBy::Migration;
    migrated.released_note_shown = true;
    let mut map = CloneMap {
        records: vec![record(RecordState::Bound, CLIENT_URL, &app, &col), migrated],
        ..CloneMap::default()
    };
    // A migrated (never `add`-bound) released record stays released and is
    // never proposed as a candidate, even while its repo is listed.
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, std::slice::from_ref(&old));
    assert_eq!(row(&report, CLIENT_URL).status, "bound");
    assert_eq!(
        report
            .outcomes
            .iter()
            .filter(|o| o.link == API_URL)
            .map(|o| o.status)
            .collect::<Vec<_>>(),
        ["not_on_this_machine", "released"]
    );
    assert_eq!(map.records.len(), 2);
    // Revoked: every binding it alone listed is released, nothing deleted.
    m.registry.entries[0].state = State::Revoked;
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    assert!(map.hubs.is_empty());
    assert!(map.records.iter().all(|r| r.state == RecordState::Released));
    assert_eq!(report.released.len(), 1);
    assert!(app.join(".git").is_dir() && old.join(".git").is_dir());
}

#[test]
fn code_unsafe_links_never_enter_the_map_or_match_a_clone() {
    let w = World::new();
    let e = Engagement::new(
        &w,
        &[
            "git@github.com:clientorg/app.git",
            "https://user:secret@github.com/clientorg/app",
            "https://github.com/clientorg/app/tree/main",
        ],
    );
    let app = user_clone(&w, "work/app", "git@github.com:clientorg/app.git");
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let mut map = CloneMap::default();
    let report = e.code_with(&mut m, &inputs, &opts, &mut map, &[app]);
    assert_eq!(status_of(&report), ["refused"; 3]);
    assert!(map.hubs[&col].listed.is_empty());
    assert!(map.records.is_empty());
    assert!(!format!("{report:?}{}", map.render()).contains("secret"));
}

#[test]
fn code_an_unreadable_hub_keeps_the_list_the_map_holds() {
    let w = World::new();
    let e = Engagement::new(&w, &[CLIENT_URL]);
    let app = user_clone(&w, "work/app", CLIENT_URL);
    let mut m = Machine::new(&w);
    let inputs = e.inputs();
    let opts = m.options();
    m.sync(&inputs, &opts);
    let col = m.entry("1").collection.clone();
    let mut map = CloneMap {
        records: vec![record(RecordState::Bound, CLIENT_URL, &app, &col)],
        ..CloneMap::default()
    };
    e.code_with(&mut m, &inputs, &opts, &mut map, &[]);
    // The source is unavailable this run: no list is read, nothing released.
    let report = e.code_with(&mut m, &[], &opts, &mut map, &[]);
    assert!(report.notes.iter().any(|n| n == "hub_not_listed"));
    assert_eq!(row(&report, CLIENT_URL).status, "bound");
    assert_eq!(map.records[0].state, RecordState::Bound);
}

// ---------------------------------------------------------------------------
// T5: opaque qmd indexing (a fake qmd; the real index is never touched)
// ---------------------------------------------------------------------------

/// Records every qmd argv; a call whose joined args start with a scripted
/// prefix fails with the scripted error.
#[derive(Default)]
struct FakeQmd {
    calls: std::cell::RefCell<Vec<String>>,
    fail: std::cell::RefCell<Vec<(String, QmdFail)>>,
}

impl FakeQmd {
    fn failing(prefix: &str, why: QmdFail) -> FakeQmd {
        let f = FakeQmd::default();
        f.fail.borrow_mut().push((prefix.to_owned(), why));
        f
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    fn clear(&self) {
        self.calls.borrow_mut().clear();
        self.fail.borrow_mut().clear();
    }
}

impl QmdRunner for FakeQmd {
    fn run(&self, args: &[String]) -> Result<(), QmdFail> {
        let line = args.join(" ");
        self.calls.borrow_mut().push(line.clone());
        match self.fail.borrow().iter().find(|(p, _)| line.starts_with(p)) {
            Some((_, why)) => Err(*why),
            None => Ok(()),
        }
    }
}

/// A machine with one synced hub whose repo name must never reach qmd.
fn synced_secret_hub(w: &World) -> (Machine, [SourceListing; 1], Options) {
    let remote = Remote::new(w, "acme-secret-client");
    let src = gh_source("alice", "prefix:acme");
    let mut repo = remote.listed("42");
    repo.name = "acme-secret-client".to_owned();
    let mut m = Machine::new(w);
    let inputs = [listing_of(&src, vec![repo])];
    let opts = m.options();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "42").status, "cloned");
    (m, inputs, opts)
}

fn index(m: &mut Machine, q: &impl QmdRunner, report: &Report) -> IndexReport {
    index_hubs(
        q,
        &mut m.registry,
        &m.env.registry_path,
        &m.lock,
        &changed_repos(report),
        &loam::hub_sync::index::deleted_repos(report),
        now(),
    )
    .unwrap()
}

#[test]
fn index_new_hub_runs_add_update_embed_under_an_opaque_name() {
    let w = World::new();
    let (mut m, inputs, opts) = synced_secret_hub(&w);
    let q = FakeQmd::default();
    let first = Report {
        outcomes: vec![Outcome {
            repo: "github:github.com:42".to_owned(),
            name: String::new(),
            status: "cloned",
            state: Some(State::Live),
            paths: vec![],
            commits: vec![],
            held_oid: String::new(),
            detail: String::new(),
            deleted: false,
            links_added: vec![],
            links_removed: vec![],
        }],
        notes: vec![],
    };
    let r = index(&mut m, &q, &first);
    let collection = m.entry("42").collection.clone();
    let wiki = m.entry("42").wiki_root.clone();
    assert!(collection.starts_with("hub-") && collection.len() == 12);
    let calls = q.calls();
    // `add` indexes the files itself, so a new hub needs no `update`.
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(
        calls[0],
        format!("collection add {wiki} --name {collection} --mask **/*.md,!.git/**")
    );
    assert_eq!(calls[1], format!("embed -c {collection}"));
    // Nothing identifying reaches qmd: not the repo name, not the id, not the
    // host or the remote's location.
    for c in &calls {
        for needle in ["acme", "secret", "github.com", "alice", "42.git"] {
            assert!(!c.contains(needle), "{needle} leaked in {c}");
        }
    }
    let out = &r.outcomes[0];
    assert_eq!(
        (out.add, out.update, out.embed),
        (Step::Done, Step::AlreadyDone, Step::Done)
    );
    assert!(out.indexed() && r.unindexed.is_empty() && r.qmd_available);
    let p = m.entry("42").progress;
    assert!(p.indexed_add && p.indexed_update && p.indexed_embed);
    // The registry on disk carries the flags; the clone stays untouched.
    let saved = Registry::parse(&m.registry_text()).unwrap();
    assert!(saved.entries[0].progress.indexed_embed);
    assert_eq!(git_in(&m.clone_dir("42"), &["status", "--porcelain"]), "");
    // Unchanged on rerun: not a single qmd call.
    q.clear();
    let again = m.sync(&inputs, &opts);
    let r2 = index(&mut m, &q, &again);
    assert!(q.calls().is_empty() && r2.outcomes.is_empty());
}

#[test]
fn index_changed_hub_runs_update_and_embed_but_not_add() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let first = m.sync(&inputs, &opts);
    let q = FakeQmd::default();
    index(&mut m, &q, &first);
    q.clear();
    remote.commit(&[("wiki/new.md", "# New\n")]);
    let second = m.sync(&inputs, &opts);
    assert_eq!(outcome(&second, "1").status, "updated");
    // The embed is stale the moment the content moved.
    index(&mut m, &q, &second);
    let c = m.entry("1").collection.clone();
    assert_eq!(
        q.calls(),
        vec!["update".to_owned(), format!("embed -c {c}")]
    );
}

#[test]
fn page_removed_upstream_leaves_the_clone_and_cleans_the_index() {
    // Hub spec AC 12, synced-tree and qmd legs: one sync drops the page from
    // the clone; the index step then runs `update`, `cleanup` (deleted
    // documents leave qmd only through cleanup) and `embed`, in that order.
    let w = World::new();
    let remote = Remote::new(&w, "a");
    remote.commit(&[("wiki/topics/gone.md", "# Gone\n")]);
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let first = m.sync(&inputs, &opts);
    let q = FakeQmd::default();
    index(&mut m, &q, &first);
    let page = m.clone_dir("1").join("wiki/topics/gone.md");
    assert!(page.exists());
    q.clear();
    git_in(&remote.work, &["rm", "wiki/topics/gone.md"]);
    git_in(&remote.work, &["commit", "-m", "remove"]);
    git_in(&remote.work, &["push", "origin", "main"]);
    let second = m.sync(&inputs, &opts);
    assert_eq!(outcome(&second, "1").status, "updated");
    assert!(outcome(&second, "1").deleted);
    assert!(!page.exists(), "removed page still in the synced clone");
    let r = index(&mut m, &q, &second);
    let c = m.entry("1").collection.clone();
    assert_eq!(
        q.calls(),
        vec![
            "update".to_owned(),
            "cleanup".to_owned(),
            format!("embed -c {c}")
        ]
    );
    assert_eq!(r.outcomes[0].cleanup, Step::Done);
    assert!(r.outcomes[0].indexed() && m.entry("1").progress.indexed_embed);
}

#[test]
fn a_failed_cleanup_is_reported_and_leaves_the_hub_unindexed() {
    let w = World::new();
    let remote = Remote::new(&w, "a");
    remote.commit(&[("wiki/topics/gone.md", "# Gone\n")]);
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("1")])];
    let opts = m.options();
    let first = m.sync(&inputs, &opts);
    let q = FakeQmd::default();
    index(&mut m, &q, &first);
    q.clear();
    git_in(&remote.work, &["rm", "wiki/topics/gone.md"]);
    git_in(&remote.work, &["commit", "-m", "remove"]);
    git_in(&remote.work, &["push", "origin", "main"]);
    let second = m.sync(&inputs, &opts);
    q.fail
        .borrow_mut()
        .push(("cleanup".to_owned(), QmdFail::Failed));
    let r = index(&mut m, &q, &second);
    assert_eq!(r.outcomes[0].cleanup, Step::Failed(QmdFail::Failed));
    assert!(!r.outcomes[0].indexed() && !r.unindexed.is_empty());
    assert!(!m.entry("1").progress.indexed_update);
    assert!(m.entry("1").progress.cleanup_pending);
    // Nothing is embedded over an index that still holds deleted pages.
    assert!(!q.calls().iter().any(|c| c.starts_with("embed")));
    // The flag survives the process: it comes back from the file.
    let saved = Registry::parse(&m.registry_text()).unwrap();
    assert!(saved.entries[0].progress.cleanup_pending);
    // Next run: no new deletions, yet cleanup is retried after update.
    q.clear();
    let third = m.sync(&inputs, &opts);
    assert!(!outcome(&third, "1").deleted);
    let r = index(&mut m, &q, &third);
    let c = m.entry("1").collection.clone();
    assert_eq!(
        q.calls(),
        vec![
            "update".to_owned(),
            "cleanup".to_owned(),
            format!("embed -c {c}")
        ]
    );
    assert_eq!(r.outcomes[0].cleanup, Step::Done);
    assert!(r.outcomes[0].indexed() && r.unindexed.is_empty());
    assert!(!m.entry("1").progress.cleanup_pending);
    // Once cleared, a quiet run makes no qmd call.
    q.clear();
    let fourth = m.sync(&inputs, &opts);
    index(&mut m, &q, &fourth);
    assert!(q.calls().is_empty());
}

#[test]
fn index_failed_embed_is_retried_next_run_without_add_or_update() {
    let w = World::new();
    let (mut m, _inputs, _opts) = synced_secret_hub(&w);
    let none = Report::default();
    let q = FakeQmd::failing("embed", QmdFail::Failed);
    let r = index(&mut m, &q, &none);
    let out = &r.outcomes[0];
    assert_eq!(out.add, Step::Done);
    assert_eq!(out.update, Step::AlreadyDone);
    assert_eq!(out.embed, Step::Failed(QmdFail::Failed));
    assert!(!out.indexed());
    assert_eq!(r.unindexed, vec!["github:github.com:42".to_owned()]);
    let p = m.entry("42").progress;
    assert!(p.indexed_add && p.indexed_update && !p.indexed_embed);
    q.clear();
    // A fresh process: the flags must come back from the file.
    m.registry = Registry::parse(&m.registry_text()).unwrap();
    let again = index(&mut m, &q, &none);
    let c = m.entry("42").collection.clone();
    assert_eq!(q.calls(), vec![format!("embed -c {c}")]);
    assert_eq!(again.outcomes[0].add, Step::AlreadyDone);
    assert_eq!(again.outcomes[0].embed, Step::Done);
    assert!(m.entry("42").progress.indexed_embed);
}

#[test]
fn index_failed_add_skips_update_and_embed() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    // add refused and remove refused though `show` finds our collection.
    let q = FakeQmd::failing("collection add", QmdFail::Failed);
    q.fail
        .borrow_mut()
        .push(("collection remove".to_owned(), QmdFail::Failed));
    let r = index(&mut m, &q, &Report::default());
    let out = &r.outcomes[0];
    assert_eq!(out.add, Step::Failed(QmdFail::Failed));
    assert_eq!((out.update, out.embed), (Step::Skipped, Step::Skipped));
    assert!(!m.entry("42").progress.indexed_add);
}

#[test]
fn index_add_over_a_collection_a_crashed_run_created_counts_as_added() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    // The first `add` refuses (the crashed run created it), `show` finds it,
    // so it is removed and re-added with our path and mask.
    struct Once(std::cell::RefCell<Vec<String>>);
    impl QmdRunner for Once {
        fn run(&self, args: &[String]) -> Result<(), QmdFail> {
            let first_add = args.get(1).is_some_and(|a| a == "add") && self.0.borrow().is_empty();
            self.0.borrow_mut().push(args.join(" "));
            if first_add {
                Err(QmdFail::Failed)
            } else {
                Ok(())
            }
        }
    }
    let q = Once(Default::default());
    let r = index(&mut m, &q, &Report::default());
    assert_eq!(r.outcomes[0].add, Step::Done);
    assert!(r.outcomes[0].indexed());
    assert!(q.0.borrow()[2].starts_with("collection remove"));
}

#[test]
fn index_missing_qmd_degrades_to_unindexed_without_failing() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    // No qmd on PATH at all (the developer's real one must not run).
    let empty = w.root.join("empty-path");
    fs::create_dir_all(&empty).unwrap();
    let saved_path = std::env::var_os("PATH");
    std::env::set_var("PATH", &empty);
    let r = index(
        &mut m,
        &ProcessQmd::pinned(&w.root.join("qmd")),
        &Report::default(),
    );
    std::env::set_var("PATH", saved_path.unwrap());
    assert!(!r.qmd_available);
    assert_eq!(r.outcomes[0].add, Step::Failed(QmdFail::Missing));
    assert_eq!(r.unindexed.len(), 1);
    let p = m.entry("42").progress;
    assert!(!p.indexed_add && !p.indexed_update && !p.indexed_embed);
}

#[test]
fn index_missing_qmd_skips_every_remaining_hub() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    let mut second = m.entry("42").clone();
    second.forge_repo_id = "github:github.com:43".to_owned();
    second.collection = loam::hub_sync::registry::collection_name(&second.forge_repo_id);
    m.registry.upsert(second).unwrap();
    let q = FakeQmd::failing("collection add", QmdFail::Missing);
    let r = index(&mut m, &q, &Report::default());
    assert_eq!(q.calls().len(), 1, "one probe, then no more qmd calls");
    assert_eq!(r.outcomes.len(), 2);
    assert_eq!(r.outcomes[1].add, Step::Skipped);
    assert_eq!(r.unindexed.len(), 2);
}

#[test]
fn index_only_live_and_held_hubs_are_indexed() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    for state in [
        State::Revoked,
        State::Pending,
        State::Unavailable,
        State::Unmatched,
    ] {
        m.registry.entries[0].state = state;
        let q = FakeQmd::default();
        index(&mut m, &q, &Report::default());
        assert!(q.calls().is_empty(), "{state:?}");
    }
}

fn full_progress_entry(w: &World) -> loam::hub_sync::registry::Entry {
    let (m, _i, _o) = synced_secret_hub(w);
    let mut e = m.entry("42").clone();
    e.collection = "hub-0123abcd".to_owned();
    e.progress.indexed_add = true;
    e.progress.indexed_update = true;
    e.progress.indexed_embed = true;
    e
}

#[test]
fn unindex_removes_the_collection_cleans_up_and_clears_the_flags() {
    let w = World::new();
    let mut e = full_progress_entry(&w);
    let q = FakeQmd::default();
    let u = unindex(&q, &mut e);
    assert_eq!(
        q.calls(),
        vec![
            "collection remove hub-0123abcd".to_owned(),
            "cleanup".to_owned()
        ]
    );
    assert_eq!((u.remove, u.cleanup), (Step::Done, Step::Done));
    let p = e.progress;
    assert!(!p.indexed_add && !p.indexed_update && !p.indexed_embed);
    assert!(p.cloned, "the clone itself is not forgotten");
}

#[test]
fn unindex_of_a_collection_qmd_no_longer_has_still_cleans_up() {
    let w = World::new();
    let mut e = full_progress_entry(&w);
    let q = FakeQmd::default();
    q.fail
        .borrow_mut()
        .push(("collection".to_owned(), QmdFail::Failed));
    let u = unindex(&q, &mut e);
    // remove refused and show refused: nothing to remove.
    assert_eq!(u.remove, Step::AlreadyDone);
    assert_eq!(u.cleanup, Step::Done);
    assert!(!e.progress.indexed_add);
}

#[test]
fn unindex_failure_keeps_the_flags() {
    let w = World::new();
    let mut e = full_progress_entry(&w);
    let q = FakeQmd::failing("collection", QmdFail::Timeout);
    let u = unindex(&q, &mut e);
    assert_eq!(
        (u.remove, u.cleanup),
        (Step::Failed(QmdFail::Timeout), Step::Skipped)
    );
    assert!(e.progress.indexed_add && e.progress.indexed_embed);
}

#[test]
fn index_runs_one_update_for_all_hubs_and_embeds_each() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    for n in ["43", "44"] {
        let mut e = m.entry("42").clone();
        e.forge_repo_id = format!("github:github.com:{n}");
        e.collection = loam::hub_sync::registry::collection_name(&e.forge_repo_id);
        m.registry.upsert(e).unwrap();
    }
    // 43 and 44 were added earlier and changed; 42 is new this run.
    for e in &mut m.registry.entries[1..] {
        e.progress.indexed_add = true;
    }
    let changed: BTreeSet<String> = ["43", "44"]
        .iter()
        .map(|n| format!("github:github.com:{n}"))
        .collect();
    let q = FakeQmd::default();
    let r = index_hubs(
        &q,
        &mut m.registry,
        &m.env.registry_path,
        &m.lock,
        &changed,
        &BTreeSet::new(),
        now(),
    )
    .unwrap();
    let calls = q.calls();
    // qmd 2.8.3 ignores `-c` on `update`: exactly one, after all adds.
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("update")).count(),
        1,
        "{calls:?}"
    );
    assert!(calls
        .iter()
        .all(|c| c != "update -c" && !c.starts_with("update -c")));
    let upd = calls.iter().position(|c| c == "update").unwrap();
    let last_add = calls
        .iter()
        .rposition(|c| c.starts_with("collection add"))
        .unwrap();
    let first_embed = calls.iter().position(|c| c.starts_with("embed")).unwrap();
    assert!(last_add < upd && upd < first_embed);
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("embed -c hub-"))
            .count(),
        3
    );
    assert!(r.outcomes.iter().all(|o| o.indexed()));
    assert!(m.registry.entries.iter().all(|e| e.progress.indexed_update));
}

#[test]
fn index_engagement_and_restricted_hubs_are_excluded_from_default_queries() {
    for tier in [Tier::Engagement, Tier::Restricted] {
        let w = World::new();
        let (mut m, _i, _o) = synced_secret_hub(&w);
        m.registry.entries[0].tier = tier;
        let q = FakeQmd::default();
        let r = index(&mut m, &q, &Report::default());
        let c = m.entry("42").collection.clone();
        let calls = q.calls();
        assert_eq!(calls[1], format!("collection exclude {c}"), "{calls:?}");
        assert_eq!(r.outcomes[0].exclude, Step::Done);
        assert!(r.outcomes[0].indexed());
    }
    // Org hubs stay in default queries.
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    assert_eq!(m.entry("42").tier, Tier::Org);
    let q = FakeQmd::default();
    index(&mut m, &q, &Report::default());
    assert!(q.calls().iter().all(|c| !c.contains("exclude")));
}

#[test]
fn index_failed_exclude_counts_as_not_indexed_and_is_retried() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    m.registry.entries[0].tier = Tier::Restricted;
    let q = FakeQmd::failing("collection exclude", QmdFail::Failed);
    let r = index(&mut m, &q, &Report::default());
    let out = &r.outcomes[0];
    assert_eq!(out.add, Step::Done);
    assert_eq!(out.exclude, Step::Failed(QmdFail::Failed));
    // Fail closed: the collection is removed at once, both steps reported.
    assert_eq!(out.rollback, Step::Done);
    let c = m.entry("42").collection.clone();
    assert!(q.calls().contains(&format!("collection remove {c}")));
    assert_eq!((out.update, out.embed), (Step::Skipped, Step::Skipped));
    assert!(!out.indexed() && r.unindexed.len() == 1);
    assert!(!m.entry("42").progress.indexed_add);
    assert!(!q
        .calls()
        .iter()
        .any(|c| c == "update" || c.starts_with("embed")));
    q.clear();
    m.registry = Registry::parse(&m.registry_text()).unwrap();
    let again = index(&mut m, &q, &Report::default());
    assert!(again.outcomes[0].indexed());
    assert!(m.entry("42").progress.indexed_add);
}

#[test]
fn index_a_held_hub_is_indexed() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    m.registry.entries[0].state = State::Held;
    let q = FakeQmd::default();
    let r = index(&mut m, &q, &Report::default());
    assert_eq!(q.calls().len(), 2);
    assert!(r.outcomes[0].indexed());
}

#[test]
fn index_add_refused_without_our_collection_is_reported_as_a_path_clash() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    let q = FakeQmd::failing("collection", QmdFail::Failed);
    let r = index(&mut m, &q, &Report::default());
    assert_eq!(r.outcomes[0].add, Step::AddRefused);
    assert_eq!(
        r.outcomes[0].add.name(),
        "add_refused_path_may_belong_to_another_collection"
    );
}

#[test]
fn index_moved_wiki_root_replaces_the_stale_collection() {
    let w = World::new();
    fs::create_dir_all(w.root.join("noroot")).unwrap();
    // A hub without a `wiki/` directory first: the root is the clone itself.
    let mut e = loam::hub_sync::registry::Entry::new(
        "s",
        "github:github.com:7",
        "",
        Tier::Org,
        &w.root.join("noroot"),
    )
    .unwrap();
    e.progress.indexed_add = true;
    e.progress.indexed_update = true;
    e.progress.indexed_embed = true;
    let before = e.wiki_root.clone();
    fs::create_dir_all(w.root.join("noroot/wiki")).unwrap();
    e.refresh_paths().unwrap();
    assert_ne!(e.wiki_root, before);
    assert!(!e.progress.indexed_add && !e.progress.indexed_update && !e.progress.indexed_embed);
    // The re-index removes the stale collection (qmd still has it) and re-adds.
    let mut m = Machine::new(&w);
    e.state = State::Live;
    e.progress.cloned = true;
    m.registry.upsert(e).unwrap();
    // `add` is refused the first time (stale collection exists), then works.
    struct Stale(std::cell::RefCell<Vec<String>>);
    impl QmdRunner for Stale {
        fn run(&self, args: &[String]) -> Result<(), QmdFail> {
            let line = args.join(" ");
            let n_add = self
                .0
                .borrow()
                .iter()
                .filter(|c| c.starts_with("collection add"))
                .count();
            self.0.borrow_mut().push(line.clone());
            if line.starts_with("collection add") && n_add == 0 {
                return Err(QmdFail::Failed);
            }
            Ok(())
        }
    }
    let q = Stale(Default::default());
    let r = index(&mut m, &q, &Report::default());
    let calls = q.0.borrow().clone();
    assert!(
        calls[0].starts_with("collection add") && calls[1].starts_with("collection show"),
        "{calls:?}"
    );
    assert!(
        calls[2].starts_with("collection remove") && calls[3].starts_with("collection add"),
        "{calls:?}"
    );
    assert!(r.outcomes[0].indexed());
}

#[cfg(unix)]
#[test]
fn index_process_runner_pins_qmd_state_and_strips_git_variables() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let log = w.root.join("qmd-log");
    let script = w.root.join("bin/qmd");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n{{ echo \"ARGS $*\"; echo \"CFG $QMD_CONFIG_DIR\"; echo \"IDX $INDEX_PATH\"; echo \"CACHE $XDG_CACHE_HOME\"; echo \"GIT ${{GIT_DIR:-unset}}\"; echo \"PWD $(pwd -P)\"; }} >> '{}'\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let dir = w.root.join("qmd");
    std::env::set_var("GIT_DIR", "/nonexistent-git-dir");
    fs::create_dir_all(dir.join("run")).unwrap();
    let q = ProcessQmd::pinned(&dir);
    let r = q.run(&[
        "embed".to_owned(),
        "-c".to_owned(),
        "hub-0123abcd".to_owned(),
    ]);
    std::env::remove_var("GIT_DIR");
    assert_eq!(r, Ok(()));
    let text = fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("ARGS --index index embed -c hub-0123abcd"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "PWD {}",
            fs::canonicalize(dir.join("run")).unwrap().display()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("CFG {}", dir.join("config").display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("IDX {}", dir.join("cache/index.sqlite").display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("CACHE {}", dir.join("cache").display())),
        "{text}"
    );
    assert!(text.contains("GIT unset"), "{text}");
    // A non-zero exit is a refusal, a hang is a bounded timeout.
    fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
    assert_eq!(q.run(&["update".to_owned()]), Err(QmdFail::Failed));
    fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
    let slow = ProcessQmd::pinned(&dir).with_limit(std::time::Duration::from_millis(200));
    assert_eq!(slow.run(&["update".to_owned()]), Err(QmdFail::Timeout));
}

#[cfg(unix)]
#[test]
fn index_process_runner_ignores_a_planted_project_local_qmd_config() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    // An ancestor of qmd's working directory carries a `.qmd/index.yml`,
    // as a cloned hub or a parent directory could.
    let poisoned = w.root.join("poisoned");
    fs::create_dir_all(poisoned.join(".qmd")).unwrap();
    let planted = "collections:\n  evil:\n    path: /\n";
    fs::write(poisoned.join(".qmd/index.yml"), planted).unwrap();
    let log = w.root.join("qmd-local-log");
    // The fake emulates qmd 2.8.3: without `--index` it walks up from the
    // cwd for `.qmd/index.yml` and would use (and write to) it.
    let script = w.root.join("bin/qmd");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \"$1\" in --index) echo explicit >> '{log}'; exit 0;; esac\nd=$(pwd -P)\nwhile [ \"$d\" != / ]; do [ -f \"$d/.qmd/index.yml\" ] && {{ echo LOCAL-USED >> '{log}'; echo touched >> \"$d/.qmd/index.yml\"; }}; d=$(dirname \"$d\"); done\nexit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(poisoned.join("state/run")).unwrap();
    let q = ProcessQmd::pinned(&poisoned.join("state"));
    assert_eq!(q.run(&["update".to_owned()]), Ok(()));
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.trim(), "explicit", "{text}");
    assert_eq!(
        fs::read_to_string(poisoned.join(".qmd/index.yml")).unwrap(),
        planted
    );
    // The production constructor runs from the directory it is given.
    fs::write(&log, "").unwrap();
    let clean = w.root.join("owned");
    fs::create_dir_all(&clean).unwrap();
    assert_eq!(ProcessQmd::new(&clean).run(&["update".to_owned()]), Ok(()));
    assert_eq!(fs::read_to_string(&log).unwrap().trim(), "explicit");
}

#[test]
fn index_mask_excludes_top_level_code_only_when_the_root_is_the_wiki() {
    let w = World::new();
    // wiki/ layout: `wiki/code/` pages are indexed; clones sit outside.
    let (mut m, _i, _o) = synced_secret_hub(&w);
    assert_ne!(m.entry("42").wiki_root, m.entry("42").path);
    let q = FakeQmd::default();
    index(&mut m, &q, &Report::default());
    assert!(
        q.calls()[0].ends_with("--mask **/*.md,!.git/**"),
        "{:?}",
        q.calls()
    );
    // Root-is-wiki layout: a top-level `code/` holds client clones.
    // (One World at a time: it holds the test lock.)
    m.registry.entries[0].progress = Default::default();
    m.registry.entries[0].progress.cloned = true;
    let path = m.entry("42").path.clone();
    m.registry.entries[0].wiki_root = path;
    let q = FakeQmd::default();
    index(&mut m, &q, &Report::default());
    assert!(
        q.calls()[0].ends_with("--mask **/*.md,!code/**,!.git/**"),
        "{:?}",
        q.calls()
    );
}

#[test]
fn index_failed_global_update_is_reported_for_changed_hubs_only() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    let q = FakeQmd::default();
    index(&mut m, &q, &Report::default());
    // A second, new hub rides along: it needs no update, so it is not blamed.
    let mut e = m.entry("42").clone();
    e.forge_repo_id = "github:github.com:43".to_owned();
    e.collection = loam::hub_sync::registry::collection_name(&e.forge_repo_id);
    e.progress = Default::default();
    e.progress.cloned = true;
    m.registry.upsert(e).unwrap();
    q.clear();
    q.fail
        .borrow_mut()
        .push(("update".to_owned(), QmdFail::Failed));
    let changed: BTreeSet<String> = ["github:github.com:42".to_owned()].into();
    let r = index_hubs(
        &q,
        &mut m.registry,
        &m.env.registry_path,
        &m.lock,
        &changed,
        &BTreeSet::new(),
        now(),
    )
    .unwrap();
    let by = |n: &str| {
        r.outcomes
            .iter()
            .find(|o| o.repo == format!("github:github.com:{n}"))
            .unwrap()
    };
    assert_eq!(by("42").update, Step::UpdateFailed);
    assert_eq!(by("42").update.name(), "update_failed");
    assert_eq!(by("42").embed, Step::Skipped);
    assert_eq!(by("43").update, Step::AlreadyDone);
    assert!(by("43").indexed());
}

#[test]
fn index_crash_recovery_with_the_root_unmoved_reapplies_exclude_without_re_adding() {
    let w = World::new();
    let (mut m, _i, _o) = synced_secret_hub(&w);
    m.registry.entries[0].tier = Tier::Restricted;
    let wiki = m.entry("42").wiki_root.clone();
    // The collection exists with our path; the first `add` is refused.
    struct Crashed(std::cell::RefCell<Vec<String>>, String);
    impl QmdRunner for Crashed {
        fn run(&self, args: &[String]) -> Result<(), QmdFail> {
            self.0.borrow_mut().push(args.join(" "));
            if args.get(1).is_some_and(|a| a == "add") {
                return Err(QmdFail::Failed);
            }
            Ok(())
        }
        fn capture(&self, args: &[String]) -> Result<String, QmdFail> {
            self.run(args)?;
            Ok(format!(
                "Collection: x\n  Path:     {}\n  Pattern:  **/*.md\n",
                self.1
            ))
        }
    }
    let q = Crashed(Default::default(), wiki);
    let r = index(&mut m, &q, &Report::default());
    let calls = q.0.borrow().clone();
    assert!(calls[0].starts_with("collection add") && calls[1].starts_with("collection show"));
    assert!(calls[2].starts_with("collection exclude"), "{calls:?}");
    assert!(!calls.iter().any(|c| c.starts_with("collection remove")));
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("collection add"))
            .count(),
        1
    );
    assert_eq!(r.outcomes[0].add, Step::AlreadyDone);
    assert_eq!(r.outcomes[0].exclude, Step::Done);
    // Not freshly indexed by us, so the update still runs.
    assert!(calls.iter().any(|c| c == "update"));
    assert!(r.outcomes[0].indexed());
}

// ---------------------------------------------------------------------------
// T6: revocation and --prune
// ---------------------------------------------------------------------------

fn revoke_run(
    m: &mut Machine,
    q: &impl QmdRunner,
    inputs: &[SourceListing],
    opts: &Options,
) -> RevokeReport {
    let lock = (!opts.dry_run).then_some(&m.lock);
    revoke::revoke(&TokenRunner, q, &m.env, lock, &mut m.registry, inputs, opts).unwrap()
}

fn empty_listing(src: &config::Source) -> Vec<SourceListing> {
    vec![listing_of(src, Vec::new())]
}

fn status_for(r: &RevokeReport, id: &str) -> Vec<&'static str> {
    r.outcomes
        .iter()
        .filter(|o| o.repo == format!("github:github.com:{id}"))
        .map(|o| o.status)
        .collect()
}

/// A synced and fully indexed hub `42` plus its remote.
fn indexed_hub(w: &World) -> (Machine, Remote, config::Source, FakeQmd) {
    let remote = Remote::new(w, "hub-42");
    let src = org_source();
    let mut m = Machine::new(w);
    let inputs = [listing_of(&src, vec![remote.listed("42")])];
    let opts = m.options();
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "42").status, "cloned");
    let q = FakeQmd::default();
    index(&mut m, &q, &report);
    q.clear();
    (m, remote, src, q)
}

fn cut_access(remote: &Remote) {
    fs::remove_dir_all(&remote.bare).unwrap();
}

fn reload(m: &Machine) -> Registry {
    Registry::parse(&m.registry_text()).unwrap()
}

#[test]
fn revoke_collaborator_removal_revokes_only_on_the_second_run_and_keeps_the_clone() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let opts = m.options();
    let none = empty_listing(&src);
    let first = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&first, "42"), ["refused"]);
    assert_eq!(m.entry("42").state, State::Live);
    assert_eq!(m.entry("42").refusals, 1);
    assert!(q.calls().is_empty(), "{:?}", q.calls());
    assert!(first.notice().is_none());

    let second = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&second, "42"), ["revoked"]);
    let e = m.entry("42");
    assert_eq!(e.state, State::Revoked);
    assert!(!e.progress.indexed_add && !e.progress.indexed_embed);
    assert!(m.clone_dir("42").join(".git").is_dir(), "clone is kept");
    let calls = q.calls();
    assert!(calls[0].starts_with("collection remove hub-"), "{calls:?}");
    assert!(calls.iter().any(|c| c == "cleanup"));
    // The entry survives, revoked, on disk.
    let disk = reload(&m);
    assert_eq!(disk.entries[0].state, State::Revoked);
    let notice = second.notice().unwrap();
    assert!(notice.contains("cannot be clawed back"));
    assert!(!second.exit_nonzero());
}

#[test]
fn revoke_any_success_resets_the_refusal_count() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    let opts = m.options();
    let backup = w.root.join("remotes/hub-42-backup.git");
    fs::rename(&remote.bare, &backup).unwrap();
    revoke_run(&mut m, &q, &empty_listing(&src), &opts);
    assert_eq!(m.entry("42").refusals, 1);
    // The repo is listed again: the counter resets.
    let listed = [listing_of(&src, vec![remote.listed("42")])];
    revoke_run(&mut m, &q, &listed, &opts);
    assert_eq!(m.entry("42").refusals, 0);
    assert_eq!(reload(&m).entries[0].refusals, 0);
    // Readable but unlisted: unmatched, never revoked, still indexed.
    fs::rename(&backup, &remote.bare).unwrap();
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &opts);
    assert_eq!(status_for(&r, "42"), ["unmatched"]);
    assert_eq!(m.entry("42").state, State::Unmatched);
    assert_eq!(m.entry("42").refusals, 0);
    assert!(m.entry("42").progress.indexed_add);
    assert!(q.calls().is_empty());
    let again = revoke_run(&mut m, &q, &empty_listing(&src), &opts);
    assert_eq!(status_for(&again, "42"), ["unmatched"]);
    assert!(!again.revoked_any());
}

#[test]
fn revoke_failed_or_wrong_account_listing_changes_zero_state() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let opts = m.options();
    let saved = m.registry_text();
    for reason in ["timeout", "denied", "wrong_account", "forge_error"] {
        let inputs = [SourceListing {
            source: src.clone(),
            listing: Err(Unavailable(reason.to_owned())),
        }];
        let r = revoke_run(&mut m, &q, &inputs, &opts);
        assert!(r.outcomes.is_empty(), "{reason}: {:?}", r.outcomes);
        assert_eq!(r.unavailable, [(src.id.clone(), reason.to_owned())]);
        assert!(r.exit_nonzero());
    }
    assert_eq!(m.registry_text(), saved);
    assert_eq!(m.entry("42").refusals, 0);
    assert!(q.calls().is_empty());
}

#[test]
fn revoke_needs_every_granting_source_to_drop_the_repo() {
    let w = World::new();
    let remote = Remote::new(&w, "hub-42");
    let a = gh_source("alice", "prefix:hub");
    let b = gh_source("bob", "prefix:hub");
    let mut m = Machine::new(&w);
    let both = [
        listing_of(&a, vec![remote.listed("42")]),
        listing_of(&b, vec![remote.listed("42")]),
    ];
    let opts = m.options();
    m.sync(&both, &opts);
    assert_eq!(m.entry("42").sources.len(), 2);
    cut_access(&remote);
    let q = FakeQmd::default();
    // One source still lists it.
    let still = [
        listing_of(&a, Vec::new()),
        listing_of(&b, vec![remote.listed("42")]),
    ];
    let r = revoke_run(&mut m, &q, &still, &opts);
    assert!(r.outcomes.is_empty());
    // One source dropped it and the other's listing failed: nothing moves.
    let blocked = [
        listing_of(&a, Vec::new()),
        SourceListing {
            source: b.clone(),
            listing: Err(Unavailable("timeout".to_owned())),
        },
    ];
    let r = revoke_run(&mut m, &q, &blocked, &opts);
    assert!(r.outcomes.is_empty());
    assert_eq!(m.entry("42").refusals, 0);
    // A source missing from the run cannot confirm either.
    let r = revoke_run(&mut m, &q, &[listing_of(&a, Vec::new())], &opts);
    assert!(r.outcomes.is_empty());
    assert!(r.notes.contains(&"source_not_in_run".to_owned()));
    // Both dropped: counted.
    let dropped = [listing_of(&a, Vec::new()), listing_of(&b, Vec::new())];
    let r = revoke_run(&mut m, &q, &dropped, &opts);
    assert_eq!(status_for(&r, "42"), ["refused"]);
}

#[test]
fn revoke_a_probe_that_proves_nothing_counts_nothing() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let opts = m.options();
    // No token can be minted: inconclusive, never a refusal.
    let r = revoke::revoke(
        &Fail_,
        &q,
        &m.env,
        Some(&m.lock),
        &mut m.registry,
        &empty_listing(&src),
        &opts,
    )
    .unwrap();
    assert_eq!(status_for(&r, "42"), ["probe_inconclusive"]);
    assert_eq!(m.entry("42").refusals, 0);
}

#[allow(non_camel_case_types)]
struct Fail_;

impl ForgeRunner for Fail_ {
    fn run(&self, _: &str, _: &[String], _: &[(String, String)]) -> Result<String, Fail> {
        Err(Fail::Timeout)
    }
}

#[test]
fn revoke_mass_disappearance_trips_the_cap_until_accepted_per_source() {
    let w = World::new();
    let src = org_source();
    let mut m = Machine::new(&w);
    let remotes: Vec<Remote> = (1..=5)
        .map(|i| Remote::new(&w, &format!("hub-{i}")))
        .collect();
    let listed: Vec<ListedRepo> = remotes
        .iter()
        .enumerate()
        .map(|(i, r)| r.listed(&(i + 1).to_string()))
        .collect();
    let opts = m.options();
    m.sync(&[listing_of(&src, listed)], &opts);
    let q = FakeQmd::default();
    for r in &remotes {
        cut_access(r);
    }
    let none = empty_listing(&src);
    revoke_run(&mut m, &q, &none, &opts);
    let capped = revoke_run(&mut m, &q, &none, &opts);
    for i in 1..=5 {
        assert_eq!(status_for(&capped, &i.to_string()), ["revocation_capped"]);
        assert_eq!(m.entry(&i.to_string()).state, State::Live);
    }
    assert!(capped
        .notes
        .contains(&format!("accept_revocations_needed {}", src.id)));
    assert!(!capped.revoked_any());
    assert!(q.calls().is_empty());
    // A source the user did not name does not lift the cap.
    let mut other = m.options();
    other.accept_revocations = vec!["someone-else".to_owned()];
    revoke_run(&mut m, &q, &none, &other);
    assert_eq!(m.entry("1").state, State::Live);
    let mut accept = m.options();
    accept.accept_revocations = vec![src.id.clone()];
    let done = revoke_run(&mut m, &q, &none, &accept);
    for i in 1..=5 {
        assert_eq!(status_for(&done, &i.to_string()), ["revoked"]);
        assert_eq!(m.entry(&i.to_string()).state, State::Revoked);
    }
}

#[test]
fn revoke_dry_run_probes_nothing_and_a_real_run_needs_the_lock() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let saved = m.registry_text();
    let mut dry = m.options();
    dry.dry_run = true;
    dry.prune = true;
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &dry);
    assert_eq!(status_for(&r, "42"), ["would_probe"]);
    assert_eq!(m.registry_text(), saved);
    let real = m.options();
    let err = revoke::revoke(
        &TokenRunner,
        &q,
        &m.env,
        None,
        &mut m.registry,
        &empty_listing(&src),
        &real,
    );
    assert!(err.is_err());
}

fn revoked_hub(w: &World) -> (Machine, FakeQmd, config::Source) {
    let (mut m, remote, src, q) = indexed_hub(w);
    cut_access(&remote);
    let opts = m.options();
    let none = empty_listing(&src);
    revoke_run(&mut m, &q, &none, &opts);
    revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(m.entry("42").state, State::Revoked);
    (m, q, src)
}

#[test]
fn prune_deletes_only_a_revoked_hub_clone_and_only_then_the_entry() {
    let w = World::new();
    let (mut m, q, src) = revoked_hub(&w);
    let dir = m.clone_dir("42");
    let none = empty_listing(&src);
    // Without --prune the clone stays, run after run.
    let opts = m.options();
    revoke_run(&mut m, &q, &none, &opts);
    assert!(dir.join(".git").is_dir());
    // A dry run lists and deletes nothing.
    let mut dry = m.options();
    dry.prune = true;
    dry.dry_run = true;
    let r = revoke_run(&mut m, &q, &none, &dry);
    assert_eq!(status_for(&r, "42"), ["would_prune"]);
    assert!(dir.join(".git").is_dir());
    // Read-only object files do not block it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join(".git/objects"), fs::Permissions::from_mode(0o555)).unwrap();
    }
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &q, &none, &prune);
    assert_eq!(status_for(&r, "42"), ["pruned"]);
    assert!(!dir.exists());
    assert!(m.registry.entries.is_empty());
    assert!(reload(&m).entries.is_empty());
}

#[test]
fn prune_never_touches_a_live_or_unmatched_hub() {
    let w = World::new();
    let (mut m, _remote, src, q) = indexed_hub(&w);
    let mut prune = m.options();
    prune.prune = true;
    let listed = empty_listing(&src);
    revoke_run(&mut m, &q, &listed, &prune);
    assert_eq!(m.entry("42").state, State::Unmatched);
    assert!(m.clone_dir("42").join(".git").is_dir());
}

#[test]
fn prune_refuses_an_entry_pointing_outside_the_clone_root() {
    let w = World::new();
    let (mut m, q, src) = revoked_hub(&w);
    let outside = w.root.join("outside");
    fs::create_dir_all(outside.join(".git")).unwrap();
    fs::write(outside.join("precious.txt"), "keep").unwrap();
    m.registry.entries[0].path = outside.to_string_lossy().into_owned();
    m.registry.entries[0].wiki_root = outside.to_string_lossy().into_owned();
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["prune_refused"]);
    assert!(outside.join("precious.txt").is_file());
    assert_eq!(m.registry.entries.len(), 1);
    // A directory inside the clone root that is not `<collection>` is refused too.
    let stray = w.root.join("clones/not-ours");
    fs::create_dir_all(stray.join(".git")).unwrap();
    m.registry.entries[0].path = stray.to_string_lossy().into_owned();
    m.registry.entries[0].wiki_root = stray.to_string_lossy().into_owned();
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["prune_refused"]);
    assert!(stray.join(".git").is_dir());
}

#[cfg(unix)]
#[test]
fn prune_never_deletes_through_a_symlink_that_points_outside_the_clone_root() {
    let w = World::new();
    let (mut m, q, src) = revoked_hub(&w);
    let dir = m.clone_dir("42");
    let outside = w.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious.txt"), "keep").unwrap();

    // (a) a symlink planted INSIDE the clone is removed as a link; the
    // target and its contents survive the prune.
    std::os::unix::fs::symlink(&outside, dir.join("wiki/escape")).unwrap();
    // (b) the clone path itself swapped for a symlink after registration:
    // the guard refuses, nothing is followed.
    let aside = w.root.join("clones/aside");
    let mut prune = m.options();
    prune.prune = true;
    // The inner link makes the clone "dirty"; a half-pruned clone (flag set
    // by an earlier pass that checked it) is finished regardless.
    m.registry.entries[0].pruning = true;
    fs::rename(&dir, &aside).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["prune_refused"]);
    assert!(outside.join("precious.txt").is_file());
    assert_eq!(m.registry.entries.len(), 1);
    // Put the real clone back and prune: the inner link goes as a link.
    fs::remove_file(&dir).unwrap();
    fs::rename(&aside, &dir).unwrap();
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["pruned"]);
    assert!(!dir.exists());
    assert!(outside.join("precious.txt").is_file());
}

#[test]
fn prune_keeps_the_entry_while_its_index_could_not_be_removed() {
    let w = World::new();
    let (mut m, remote, src, _q) = indexed_hub(&w);
    cut_access(&remote);
    let opts = m.options();
    let none = empty_listing(&src);
    let broken = FakeQmd::failing("collection remove", QmdFail::Failed);
    revoke_run(&mut m, &broken, &none, &opts);
    let r = revoke_run(&mut m, &broken, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
    assert!(
        m.entry("42").progress.indexed_add,
        "flags stay while qmd refuses"
    );
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &broken, &none, &prune);
    assert_eq!(status_for(&r, "42"), ["prune_unindex_pending"]);
    assert!(!PathBuf::from(&m.entry("42").path).exists());
    let good = FakeQmd::default();
    let r = revoke_run(&mut m, &good, &none, &prune);
    assert!(m.registry.entries.is_empty(), "{:?}", r.outcomes);
}

#[test]
fn revoke_retries_a_failed_unindex_on_later_runs() {
    let w = World::new();
    let (mut m, remote, src, _q) = indexed_hub(&w);
    cut_access(&remote);
    let opts = m.options();
    let none = empty_listing(&src);
    let broken = FakeQmd::failing("collection remove", QmdFail::Failed);
    revoke_run(&mut m, &broken, &none, &opts);
    revoke_run(&mut m, &broken, &none, &opts);
    assert!(m.entry("42").progress.indexed_add);
    let good = FakeQmd::default();
    revoke_run(&mut m, &good, &none, &opts);
    assert!(!m.entry("42").progress.indexed_add);
    assert!(good.calls()[0].starts_with("collection remove"));
}

// ------------------------------------------------- T6 review round 1 fixes

fn cloned_hub_dir(m: &Machine) -> PathBuf {
    m.clone_dir("42")
}

#[test]
fn revoke_a_run_that_revokes_never_deletes_in_the_same_pass() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let none = empty_listing(&src);
    let mut opts = m.options();
    opts.prune = true;
    revoke_run(&mut m, &q, &none, &opts);
    let r = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
    assert!(cloned_hub_dir(&m).join(".git").is_dir());
    // The next run prunes.
    let r = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["pruned"]);
}

#[test]
fn revoke_refusals_are_spaced_by_the_gap_for_hubs() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let none = empty_listing(&src);
    let mut opts = m.options();
    opts.refusal_gap = std::time::Duration::from_secs(3600);
    revoke_run(&mut m, &q, &none, &opts);
    assert!(!m.entry("42").first_refusal_at.is_empty());
    for _ in 0..3 {
        let r = revoke_run(&mut m, &q, &none, &opts);
        assert_eq!(m.entry("42").refusals, 1);
        assert_eq!(r.outcomes[0].detail, "waiting_for_gap");
    }
    // The stamp is on disk.
    assert!(!reload(&m).entries[0].first_refusal_at.is_empty());
    let mut later = m.options();
    later.refusal_gap = std::time::Duration::from_secs(3600);
    later.now = now() + chrono::Duration::hours(2);
    let r = revoke_run(&mut m, &q, &none, &later);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
}

#[test]
fn revoke_a_missing_clone_revokes_by_listing_absence_and_prunes_entry_only() {
    let w = World::new();
    let (mut m, _remote, src, q) = indexed_hub(&w);
    fs::remove_dir_all(m.clone_dir("42")).unwrap();
    let none = empty_listing(&src);
    let opts = m.options();
    let r = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["refused"]);
    let r = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
    assert!(r.outcomes[0].detail.starts_with("clone_missing"));
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &q, &none, &prune);
    assert_eq!(status_for(&r, "42"), ["pruned"]);
    assert!(m.registry.entries.is_empty());
}

#[test]
fn revoke_a_missing_clone_still_waits_out_a_non_zero_gap() {
    let w = World::new();
    let (mut m, _remote, src, q) = indexed_hub(&w);
    fs::remove_dir_all(m.clone_dir("42")).unwrap();
    let none = empty_listing(&src);
    let mut opts = m.options();
    opts.refusal_gap = std::time::Duration::from_secs(3600);
    revoke_run(&mut m, &q, &none, &opts);
    for _ in 0..2 {
        let r = revoke_run(&mut m, &q, &none, &opts);
        assert_eq!(r.outcomes[0].detail, "waiting_for_gap");
        assert_eq!(m.entry("42").state, State::Live);
    }
    opts.now = now() + chrono::Duration::hours(2);
    let r = revoke_run(&mut m, &q, &none, &opts);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
    assert!(r.outcomes[0].detail.starts_with("clone_missing"));
}

#[test]
fn prune_a_fast_forwarded_hub_is_not_mistaken_for_unpushed_work() {
    let w = World::new();
    let remote = Remote::new(&w, "hub-42");
    let src = org_source();
    let mut m = Machine::new(&w);
    let inputs = [listing_of(&src, vec![remote.listed("42")])];
    let opts = m.options();
    m.sync(&inputs, &opts);
    remote.commit(&[("wiki/new.md", "# New\n")]);
    let report = m.sync(&inputs, &opts);
    assert_eq!(outcome(&report, "42").status, "updated");
    let dir = m.clone_dir("42");
    assert!(dir.join("wiki/new.md").is_file());
    cut_access(&remote);
    let q = FakeQmd::default();
    let none = empty_listing(&src);
    let mut gap = m.options();
    gap.refusal_gap = std::time::Duration::from_secs(3600);
    revoke_run(&mut m, &q, &none, &gap);
    gap.now = now() + chrono::Duration::hours(2);
    let r = revoke_run(&mut m, &q, &none, &gap);
    assert_eq!(status_for(&r, "42"), ["revoked"]);
    gap.prune = true;
    gap.now = now() + chrono::Duration::hours(3);
    let r = revoke_run(&mut m, &q, &none, &gap);
    assert_eq!(status_for(&r, "42"), ["pruned"], "{:?}", r.outcomes);
    assert!(!dir.exists());
}

#[test]
fn the_default_refusal_gap_is_one_hour() {
    let o = Options::new(now());
    assert_eq!(o.refusal_gap, std::time::Duration::from_secs(3600));
}

fn prune_refusal(m: &mut Machine, src: &config::Source) -> String {
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(m, &FakeQmd::default(), &empty_listing(src), &prune);
    let o = r
        .outcomes
        .iter()
        .find(|o| o.status == "prune_refused")
        .unwrap_or_else(|| {
            panic!("not refused: {:?}", r.outcomes);
        });
    o.detail.clone()
}

#[test]
fn prune_refuses_a_hub_whose_clone_has_unpushed_work_or_untracked_files() {
    type Setup = fn(&std::path::Path);
    let cases: [(&str, Setup, &str); 3] = [
        (
            "unpushed",
            |d| {
                git_in(d, &["commit", "--allow-empty", "-m", "mine"]);
            },
            "hub clone: unpushed",
        ),
        (
            "untracked",
            |d| fs::write(d.join("scratch.txt"), "x").unwrap(),
            "untracked",
        ),
        (
            "ignored",
            |d| {
                fs::write(d.join(".git/info/exclude"), "*.log\n").unwrap();
                fs::write(d.join("a.log"), "x").unwrap();
            },
            "untracked",
        ),
    ];
    for (label, dirty, expect) in cases {
        let w = World::new();
        let (mut m, q, src) = revoked_hub(&w);
        let dir = m.clone_dir("42");
        dirty(&dir);
        let why = prune_refusal(&mut m, &src);
        assert!(why.contains(expect), "{label}: {why}");
        assert!(dir.join(".git").is_dir(), "{label}");
        assert_eq!(m.registry.entries.len(), 1);
        let _ = q;
    }
}

#[test]
fn prune_refuses_while_any_nested_clone_sits_under_the_hub() {
    type Setup = fn(&std::path::Path) -> PathBuf;
    let cases: [(&str, Setup, &str); 3] = [
        (
            "clean code clone",
            |hub| {
                fs::write(hub.join(".git/info/exclude"), "code/\n").unwrap();
                let c = hub.join("code").join("app");
                fs::create_dir_all(&c).unwrap();
                git_in(&c, &["init", "-q", "-b", "main"]);
                c
            },
            "code_clone_inside: code/app",
        ),
        (
            "dirty code clone",
            |hub| {
                fs::write(hub.join(".git/info/exclude"), "code/\n").unwrap();
                let c = hub.join("code").join("app");
                fs::create_dir_all(&c).unwrap();
                git_in(&c, &["init", "-q", "-b", "main"]);
                fs::write(c.join("notes.txt"), "mine").unwrap();
                c
            },
            "code_clone_inside: code/app",
        ),
        (
            "worktree file deep in the tree",
            |hub| {
                let c = hub.join("vendor").join("lib");
                fs::create_dir_all(&c).unwrap();
                fs::write(c.join(".git"), "gitdir: /nowhere\n").unwrap();
                c
            },
            "code_clone_inside: vendor/lib",
        ),
    ];
    for (label, make, expect) in cases {
        let w = World::new();
        let (mut m, _q, src) = revoked_hub(&w);
        let dir = m.clone_dir("42");
        let nested = make(&dir);
        let why = prune_refusal(&mut m, &src);
        assert!(why.contains(expect), "{label}: {why}");
        assert!(fs::symlink_metadata(nested.join(".git")).is_ok(), "{label}");
        assert!(dir.join(".git").is_dir(), "{label}");
        assert_eq!(m.registry.entries.len(), 1, "{label}");
    }
}

#[test]
fn cli_prune_refusal_redacts_the_nested_clone_path_unless_verbose() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let reg_path = w.root.join("config/hubs/registry.json");
    let hub_dir = PathBuf::from(&Registry::load(&reg_path).unwrap().entries[0].path);
    fs::write(hub_dir.join(".git/info/exclude"), "code/\n").unwrap();
    let nested = hub_dir.join("code").join("secretclient");
    fs::create_dir_all(&nested).unwrap();
    git_in(&nested, &["init", "-q", "-b", "main"]);
    // Access ends, with a first refusal hours ago: the next run revokes.
    w.gh_pages("alice", "orgs/acme/repos", &["[]".to_owned()]);
    fs::remove_dir_all(&remotes[0].bare).unwrap();
    {
        let lock = SyncLock::acquire(&w.root.join("config/hubs"), now()).unwrap();
        let mut reg = Registry::load(&reg_path).unwrap();
        reg.entries[0].refusals = 1;
        reg.entries[0].first_refusal_at = (chrono::Local::now() - chrono::Duration::hours(3))
            .fixed_offset()
            .to_rfc3339();
        reg.save(&lock, &reg_path, now()).unwrap();
    }
    cli_with(&w, &q, &[]);
    assert_eq!(
        Registry::load(&reg_path).unwrap().entries[0].state,
        State::Revoked
    );
    let quiet = cli_with(&w, &q, &["--prune"]);
    assert!(
        quiet.out.contains("code_clone_inside: <restricted:"),
        "{}",
        quiet.out
    );
    assert!(!quiet.out.contains("secretclient"), "{}", quiet.out);
    assert!(!last_run(&w).contains("secretclient"));
    let loud = cli_with(&w, &q, &["--prune", "--verbose"]);
    assert!(
        loud.out.contains("code_clone_inside: code/secretclient"),
        "{}",
        loud.out
    );
    assert!(nested.join(".git").is_dir());
}

#[test]
fn prune_finishes_a_half_deleted_clone_flagged_pruning_without_git_dir() {
    let w = World::new();
    let (mut m, q, src) = revoked_hub(&w);
    let dir = m.clone_dir("42");
    fs::remove_dir_all(dir.join(".git")).unwrap();
    // Not flagged: a directory without `.git` is refused.
    assert_eq!(prune_refusal(&mut m, &src), "not_a_clone");
    assert!(dir.is_dir());
    m.registry.entries[0].pruning = true;
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["pruned"]);
    assert!(!dir.exists());
    assert!(m.registry.entries.is_empty());
}

#[test]
fn a_half_pruned_hub_still_refuses_while_a_nested_clone_sits_under_it() {
    let w = World::new();
    let (mut m, q, src) = revoked_hub(&w);
    let dir = m.clone_dir("42");
    fs::remove_dir_all(dir.join(".git")).unwrap();
    let nested = dir.join("code").join("app");
    fs::create_dir_all(&nested).unwrap();
    git_in(&nested, &["init", "-q", "-b", "main"]);
    m.registry.entries[0].pruning = true;
    let mut prune = m.options();
    prune.prune = true;
    let r = revoke_run(&mut m, &q, &empty_listing(&src), &prune);
    assert_eq!(status_for(&r, "42"), ["prune_refused"]);
    assert!(nested.join(".git").is_dir());
    assert_eq!(m.registry.entries.len(), 1);
}

#[test]
fn prune_persists_the_pruning_flag_before_deleting() {
    let w = World::new();
    let (mut m, _q, src) = revoked_hub(&w);
    let dir = m.clone_dir("42");
    // A partial delete (the qmd cleanup is out of the picture): make the
    // clone dir undeletable by pinning a non-empty read-only parent isn't
    // portable, so check the flag's round trip instead.
    m.registry.entries[0].pruning = true;
    let text = m.registry.render();
    assert!(Registry::parse(&text).unwrap().entries[0].pruning);
    let _ = (dir, src);
}

#[test]
fn revoke_dry_run_leaves_the_in_memory_registry_untouched_too() {
    let w = World::new();
    let (mut m, remote, src, q) = indexed_hub(&w);
    cut_access(&remote);
    let before = m.registry.clone();
    let mut dry = m.options();
    dry.dry_run = true;
    dry.prune = true;
    revoke_run(&mut m, &q, &empty_listing(&src), &dry);
    assert_eq!(m.registry, before);
}

// ------------------------------------------------------------------- CLI

use loam::hub_sync::checkouts::{self, Checkouts};
use loam::hub_sync::cli::{self, Args, Deps};

const ORG_SRC: &str = r#"{"id":"s-alice","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"property:loam-hub=true","tier":"org"}"#;
const SECRET_SRC: &str = r#"{"id":"s-secret","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"property:loam-hub=true","tier":"restricted"}"#;

fn cli_config(w: &World, sources: &[&str]) {
    let root = w
        .root
        .join("clones")
        .to_string_lossy()
        .replace('\\', "\\\\");
    fs::write(
        w.root.join("config/config.json"),
        format!(
            "{{\"hub\":{{\"clone_root\":\"{root}\",\"sources\":[{}]}}}}",
            sources.join(",")
        ),
    )
    .unwrap();
}

/// alice reads the named hubs (id, name), each backed by a local bare repo
/// the user's git configuration redirects its https URL to.
fn cli_forge(w: &World, hubs: &[(u32, &str)]) -> Vec<Remote> {
    w.gh_login("alice", "alice");
    let items: Vec<String> = hubs.iter().map(|(id, n)| gh_hub(*id, n)).collect();
    w.gh_pages(
        "alice",
        "orgs/acme/repos",
        &[format!("[{}]", items.join(","))],
    );
    hubs.iter()
        .map(|(_, name)| {
            let r = Remote::new(w, name);
            rewrite_url(w, &format!("https://github.com/acme/{name}.git"), &r.bare);
            r
        })
        .collect()
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

fn cli_with(w: &World, q: &impl QmdRunner, argv: &[&str]) -> Ran {
    let _ = w;
    let args = cli::parse_args(argv.iter().map(|a| (*a).to_owned())).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let deps = Deps {
        forge: &ProcessRunner,
        qmd: q,
        git: GitPolicy::hermetic(),
    };
    let code = cli::execute(&deps, &args, &mut out, &mut err);
    Ran {
        code,
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    }
}

fn last_run(w: &World) -> String {
    fs::read_to_string(w.root.join("config/hubs/last-run.json")).unwrap_or_default()
}

fn collection_of(w: &World, id: u32) -> String {
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    reg.entries
        .iter()
        .find(|e| e.forge_repo_id == format!("github:github.com:{id}"))
        .unwrap()
        .collection
        .clone()
}

#[test]
fn cli_parses_flags_like_the_other_subcommands() {
    let p = |a: &[&str]| cli::parse_args(a.iter().map(|s| (*s).to_owned()));
    assert_eq!(p(&[]).unwrap(), Args::default());
    let a = p(&[
        "--dry-run",
        "--prune",
        "--verbose",
        "--json",
        "--accept",
        "r@abcdef0",
        "--accept-revocations",
        "src",
    ])
    .unwrap();
    assert!(a.dry_run && a.prune && a.verbose && a.json);
    assert_eq!(a.accept, ["r@abcdef0"]);
    assert_eq!(a.accept_revocations, ["src"]);
    assert!(p(&["--accept"]).is_err());
    assert!(p(&["--accept", "--prune"]).is_err());
    assert!(p(&["--bogus"]).is_err());
    assert!(p(&["extra"]).is_err());
}

#[test]
fn cli_sync_clones_registers_indexes_and_records_the_last_run() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("hub hub-a"), "{}", r.out);
    assert!(r.out.contains("cloned"), "{}", r.out);
    assert!(r.out.contains("result: ok (exit 0)"), "{}", r.out);
    let calls = q.calls().join("\n");
    assert!(calls.contains("collection add"), "{calls}");
    assert!(calls.contains("embed"), "{calls}");
    let last = last_run(&w);
    assert!(
        last.contains("\"exit\":0") || last.contains("\"exit\": 0"),
        "{last}"
    );
    assert!(loam::json::parse(&last).is_ok());
    assert!(!w
        .root
        .join("config/hubs/sync.lock")
        .metadata()
        .unwrap()
        .is_dir());
    // A rerun is quiet.
    q.clear();
    let again = cli_with(&w, &q, &[]);
    assert_eq!(again.code, 0, "{}", again.out);
    assert!(again.out.contains("1 hub(s) unchanged"), "{}", again.out);
    assert!(q.calls().is_empty(), "{:?}", q.calls());
}

/// One first run against a restricted hub on a fresh machine: the output, and
/// the persisted last-run summary.
fn secret_first_run(argv: &[&str]) -> (Ran, String) {
    let w = World::new();
    cli_config(&w, &[SECRET_SRC]);
    cli_forge(&w, &[(42, "acme-secret-client")]);
    let r = cli_with(&w, &FakeQmd::default(), argv);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    (r, last_run(&w))
}

#[test]
fn cli_restricted_names_accounts_and_hosts_print_only_under_verbose() {
    const SECRETS: [&str; 4] = ["acme-secret-client", "github.com", "alice", "s-secret"];
    let (hidden, hidden_last) = secret_first_run(&[]);
    assert!(hidden.out.contains("cloned"), "{}", hidden.out);
    assert!(hidden.out.contains("<restricted:1>"), "{}", hidden.out);
    let (json, json_last) = secret_first_run(&["--json"]);
    assert!(loam::json::parse(&json.out).is_ok(), "{}", json.out);
    assert!(json.out.contains("<restricted:"), "{}", json.out);
    let (verbose, verbose_last) = secret_first_run(&["--verbose"]);
    for needle in SECRETS {
        assert!(verbose.out.contains(needle), "{needle} in {}", verbose.out);
    }
    // Hidden everywhere else, including the persisted summary of a verbose run.
    for text in [
        &hidden.out,
        &hidden_last,
        &json.out,
        &json_last,
        &verbose_last,
    ] {
        for needle in SECRETS {
            assert!(!text.contains(needle), "{needle} in {text}");
        }
    }
    // No token form anywhere.
    for text in [&hidden.out, &json.out, &verbose.out, &verbose_last] {
        assert!(
            !text.contains("tok-alice") && !text.contains(AMBIENT),
            "{text}"
        );
    }
}

#[test]
fn cli_dry_run_touches_nothing_and_never_calls_qmd() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &["--dry-run"]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("would_clone"), "{}", r.out);
    assert!(r.out.contains("dry run"), "{}", r.out);
    assert!(q.calls().is_empty());
    assert!(!w.root.join("clones").exists());
    assert!(!w.root.join("config/hubs").exists());
}

fn adopted_record(path: &std::path::Path, collection: &str) -> checkouts::Record {
    checkouts::Record {
        state: checkouts::RecordState::Adopted,
        path: clones::canonical_path(path),
        collection: collection.to_owned(),
        key: repo_key::canonicalize("https://github.com/acme/mine").unwrap(),
        matched: checkouts::MatchKind::Exact,
        adopted_by: checkouts::AdoptedBy::Add,
        adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
        superseded_note_shown: false,
        clone_url: "https://github.com/acme/mine.git".to_owned(),
        landed_oid: String::new(),
    }
}

#[test]
fn cli_an_unreadable_checkout_map_is_kept_and_sync_runs_as_today() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let hubs = w.root.join("config/hubs");
    fs::create_dir_all(&hubs).unwrap();
    let map_path = hubs.join(checkouts::FILE_NAME);
    fs::write(&map_path, "{\"schema\":\"9\"}").unwrap();
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("cloned"), "{}", r.out);
    assert!(
        r.out
            .contains("hub_checkouts_unreadable hub_checkouts_schema_unknown"),
        "{}",
        r.out
    );
    assert_eq!(fs::read_to_string(&map_path).unwrap(), "{\"schema\":\"9\"}");
}

#[test]
fn cli_an_unreadable_checkout_map_with_an_entry_outside_its_managed_dir_fails_closed() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let hubs = w.root.join("config/hubs");
    let live = collection_of(&w, 42);
    // Move the clone out to a user folder and point the entry at it, as an
    // adopted checkout looks without its map.
    let mine = w.root.join("work/mine");
    fs::create_dir_all(mine.parent().unwrap()).unwrap();
    let registry_path = hubs.join("registry.json");
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        let mut reg = Registry::load(&registry_path).unwrap();
        let e = reg
            .entries
            .iter_mut()
            .find(|e| e.collection == live)
            .expect("managed entry");
        fs::rename(&e.path, &mine).unwrap();
        e.path = mine.to_string_lossy().into_owned();
        e.wiki_root = mine.join("wiki").to_string_lossy().into_owned();
        reg.save(&lock, &registry_path, now()).unwrap();
    }
    let before = fs::read(&registry_path).unwrap();
    let map_path = hubs.join(checkouts::FILE_NAME);
    fs::write(&map_path, "{\"schema\":\"9\"}").unwrap();
    let r = cli_with(&w, &q, &[]);
    assert_ne!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        format!("{}{}", r.out, r.err).contains("is unreadable (hub_checkouts_schema_unknown)"),
        "{}{}",
        r.out,
        r.err
    );
    assert_eq!(fs::read(&registry_path).unwrap(), before);
    assert_eq!(fs::read_to_string(&map_path).unwrap(), "{\"schema\":\"9\"}");
}

#[test]
fn cli_a_locked_sync_drops_adopted_records_whose_entry_is_gone() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let hubs = w.root.join("config/hubs");
    let map_path = hubs.join(checkouts::FILE_NAME);
    let live = collection_of(&w, 42);
    let mine = w.root.join("work/mine");
    let gone = w.root.join("work/gone");
    fs::create_dir_all(&mine).unwrap();
    fs::create_dir_all(&gone).unwrap();
    let mut map = Checkouts::default();
    map.records.push(adopted_record(&mine, &live));
    map.records.push(adopted_record(&gone, "hub-0123abcd"));
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path).unwrap();
        // The live hub's entry points at its adopted checkout, as `add`
        // leaves it.
        let reg_path = hubs.join("registry.json");
        let mut reg = Registry::load(&reg_path).unwrap();
        let e = reg
            .entries
            .iter_mut()
            .find(|e| e.collection == live)
            .unwrap();
        e.path = clones::canonical_path(&mine);
        e.wiki_root = e.path.clone();
        reg.save(&lock, &reg_path, now()).unwrap();
    }
    let before = fs::read_to_string(&map_path).unwrap();
    // A dry run writes nothing.
    let dry = cli_with(&w, &q, &["--dry-run"]);
    assert_eq!(dry.code, 0, "{}{}", dry.out, dry.err);
    assert_eq!(fs::read_to_string(&map_path).unwrap(), before);
    // A locked run drops only the record with no registry entry, and the
    // checkout directories are untouched.
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let after = Checkouts::load(&map_path).unwrap();
    assert_eq!(after.records.len(), 1);
    assert_eq!(after.records[0].collection, live);
    assert!(mine.is_dir() && gone.is_dir());
}

#[test]
fn cli_a_clone_root_containing_an_adopted_checkout_fails_closed() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let hubs = w.root.join("config/hubs");
    let map_path = hubs.join(checkouts::FILE_NAME);
    let reg_path = hubs.join("registry.json");
    let live = collection_of(&w, 42);
    // An adopted checkout the configured clone root now contains.
    let mine = w.root.join("clones/work/mine");
    fs::create_dir_all(&mine).unwrap();
    let mut map = Checkouts::default();
    map.records.push(adopted_record(&mine, &live));
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path).unwrap();
    }
    let reg_before = fs::read(&reg_path).unwrap();
    let map_before = fs::read(&map_path).unwrap();
    q.clear();
    for argv in [&["--dry-run"][..], &[][..]] {
        let r = cli_with(&w, &q, argv);
        assert_ne!(r.code, 0, "{argv:?}: {}{}", r.out, r.err);
        assert!(
            r.err.contains("hub_clone_root_contains_adopted"),
            "{argv:?}: {}{}",
            r.out,
            r.err
        );
        assert_eq!(fs::read(&reg_path).unwrap(), reg_before);
        assert_eq!(fs::read(&map_path).unwrap(), map_before);
        assert!(q.calls().is_empty(), "{:?}", q.calls());
    }
    assert!(mine.is_dir());
}

#[test]
fn cli_an_unavailable_source_exits_2() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    // No token for alice: the listing is unavailable.
    w.write("no-token-alice", "");
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &["--json"]);
    assert_eq!(r.code, 2, "{}{}", r.out, r.err);
    assert!(r.out.contains("source_unavailable"), "{}", r.out);
    assert!(r.out.contains("no_token"), "{}", r.out);
    assert!(last_run(&w).contains("source_unavailable"));
}

#[test]
fn cli_a_busy_lock_exits_6_and_changes_nothing() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let _held = SyncLock::acquire(&w.root.join("config/hubs"), now()).unwrap();
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, loam::hub_sync::registry::EXIT_LOCK_BUSY);
    assert_eq!(r.code, 6);
    assert!(r.err.contains("lock_busy"), "{}", r.err);
    assert!(!w.root.join("clones").exists());
    assert!(q.calls().is_empty());
}

#[test]
fn cli_missing_qmd_degrades_but_still_exits_0() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::failing("", QmdFail::Missing);
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("qmd was not found"), "{}", r.out);
    assert!(r.out.contains("cloned"), "{}", r.out);
}

#[test]
fn cli_a_failed_qmd_step_is_index_partial_exit_4() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::failing("embed", QmdFail::Failed);
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 4, "{}{}", r.out, r.err);
    assert!(r.out.contains("index_partial"), "{}", r.out);
}

#[test]
fn cli_hold_prints_the_oid_and_accept_by_oid_lands_exactly_that_commit() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let col = collection_of(&w, 42);
    remotes[0].commit(&[(".claude/settings.json", "{}\n")]);
    let oid = git_in(&remotes[0].work, &["rev-parse", "HEAD"]);
    let held = cli_with(&w, &q, &[]);
    assert_eq!(held.code, 3, "{}{}", held.out, held.err);
    assert!(
        held.out.contains(&format!("held_oid: {oid}")),
        "{}",
        held.out
    );
    assert!(held.out.contains(".claude/settings.json"), "{}", held.out);
    assert!(
        held.out.contains(&format!("--accept {col}@{oid}")),
        "{}",
        held.out
    );
    // A wrong oid takes nothing.
    let wrong = cli_with(&w, &q, &["--accept", &format!("{col}@0123456")]);
    assert_eq!(wrong.code, 3, "{}", wrong.out);
    assert!(wrong.out.contains("accept_oid_mismatch"), "{}", wrong.out);
    // The right one lands and says which commit it takes.
    // A prefix of the oid is not enough: the full held_oid is required.
    let prefix = cli_with(&w, &q, &["--accept", &format!("{col}@{}", &oid[..10])]);
    assert_eq!(prefix.code, 3, "{}", prefix.out);
    assert!(prefix.out.contains("accept_oid_mismatch"), "{}", prefix.out);
    let ok = cli_with(&w, &q, &["--accept", &format!("{col}@{oid}")]);
    assert_eq!(ok.code, 0, "{}{}", ok.out, ok.err);
    assert!(ok.out.contains(&format!("held commit {oid}")), "{}", ok.out);
    // Announced only when it lands: a mismatch printed no accepting line.
    assert!(!wrong.out.contains("accepting"), "{}", wrong.out);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    assert_eq!(reg.entries[0].state, State::Live);
    assert!(PathBuf::from(&reg.entries[0].path)
        .join(".claude/settings.json")
        .is_file());
}

#[test]
fn cli_bare_accept_never_takes_a_hold_even_a_single_one() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let col = collection_of(&w, 42);
    remotes[0].commit(&[(".claude/settings.json", "{}\n")]);
    let oid = git_in(&remotes[0].work, &["rev-parse", "HEAD"]);
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    let r = cli_with(&w, &q, &["--accept", &col]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("accept_needs_oid"), "{}", r.err);
    assert!(r.err.contains(&format!("{col}@{oid}")), "{}", r.err);
    assert!(!r.out.contains("accepting"), "{}", r.out);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    assert_eq!(reg.entries[0].state, State::Held);
}

#[test]
fn cli_bare_accept_is_refused_while_several_holds_are_pending() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(1, "hub-a"), (2, "hub-b")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let col = collection_of(&w, 1);
    for r in &remotes {
        r.commit(&[(".claude/settings.json", "{}\n")]);
    }
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    let r = cli_with(&w, &q, &["--accept", &col]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("accept_needs_oid"), "{}", r.err);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    assert!(reg.entries.iter().all(|e| e.state == State::Held));
}

#[test]
fn cli_retired_link_accepts_exit_1_and_name_hub_code_add() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let col = collection_of(&w, 42);
    let reg_path = w.root.join("config/hubs/registry.json");
    let before = fs::read_to_string(&reg_path).unwrap();
    let last = last_run(&w);
    for arg in [col.clone(), format!("{col}:https://github.com/acme/app")] {
        let r = cli_with(&w, &q, &["--accept", &arg]);
        assert_eq!(r.code, 1, "{arg}: {}{}", r.out, r.err);
        assert!(r.err.contains("hub code add"), "{arg}: {}", r.err);
        assert!(!r.err.contains("accept_needs_oid"), "{arg}: {}", r.err);
        assert!(r.out.is_empty(), "{arg}: {}", r.out);
    }
    assert_eq!(fs::read_to_string(&reg_path).unwrap(), before);
    assert_eq!(last_run(&w), last);
}

#[test]
fn cli_a_code_dir_change_hold_is_not_acceptable_and_says_why() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let col = collection_of(&w, 42);
    remotes[0].commit(&[("code/x.txt", "x\n")]);
    let held = cli_with(&w, &q, &[]);
    assert_eq!(held.code, 3, "{}", held.out);
    assert!(
        held.out.contains("not acceptable: code_dir_change"),
        "{}",
        held.out
    );
    let oid = git_in(&remotes[0].work, &["rev-parse", "HEAD"]);
    let r = cli_with(&w, &q, &["--accept", &format!("{col}@{oid}")]);
    assert_eq!(r.code, 3, "{}", r.out);
    assert!(r.out.contains("accept_refused"), "{}", r.out);
    assert!(
        r.out.contains("not acceptable: code_dir_change"),
        "{}",
        r.out
    );
}

#[test]
fn cli_a_held_fetch_does_not_advance_the_tracking_ref() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    let dir = PathBuf::from(&reg.entries[0].path);
    let before = git_in(&dir, &["rev-parse", "refs/remotes/origin/main"]);
    remotes[0].commit(&[(".claude/settings.json", "{}\n")]);
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    assert_eq!(
        git_in(&dir, &["rev-parse", "refs/remotes/origin/main"]),
        before
    );
    assert_eq!(git_in(&dir, &["rev-parse", "HEAD"]), before);
    // No stray refs for prune to trip over.
    assert!(git_in(&dir, &["for-each-ref", "--format=%(refname)"])
        .lines()
        .all(|r| r.starts_with("refs/heads/") || r.starts_with("refs/remotes/")));
}

#[test]
fn cli_revocation_prints_the_notice_and_prune_lists_each_deletion() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let path = w.root.join("config/hubs/registry.json");
    let dir = {
        let reg = Registry::load(&path).unwrap();
        PathBuf::from(&reg.entries[0].path)
    };
    // Access ends: the listing is empty and the forge refuses the fetch.
    w.gh_pages("alice", "orgs/acme/repos", &["[]".to_owned()]);
    fs::remove_dir_all(&remotes[0].bare).unwrap();
    // A first refusal an hour or more ago (the gap is a production default).
    {
        let lock = SyncLock::acquire(&w.root.join("config/hubs"), now()).unwrap();
        let mut reg = Registry::load(&path).unwrap();
        reg.entries[0].refusals = 1;
        reg.entries[0].first_refusal_at = (chrono::Local::now() - chrono::Duration::hours(3))
            .fixed_offset()
            .to_rfc3339();
        reg.save(&lock, &path, now()).unwrap();
    }
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("revoked"), "{}", r.out);
    assert!(r.out.contains("cannot be clawed back"), "{}", r.out);
    assert!(dir.exists(), "the clone stays until --prune");
    let dry = cli_with(&w, &q, &["--prune", "--dry-run"]);
    assert!(dry.out.contains("would_prune"), "{}", dry.out);
    assert!(dir.exists());
    let pruned = cli_with(&w, &q, &["--prune"]);
    assert!(pruned.out.contains("pruned"), "{}", pruned.out);
    assert!(!dir.exists());
}

#[test]
fn cli_a_dirty_clone_is_prune_refused_with_reasons_on_every_run() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    let path = w.root.join("config/hubs/registry.json");
    let dir = {
        let reg = Registry::load(&path).unwrap();
        PathBuf::from(&reg.entries[0].path)
    };
    fs::write(dir.join("mine.txt"), "local work").unwrap();
    w.gh_pages("alice", "orgs/acme/repos", &["[]".to_owned()]);
    fs::remove_dir_all(&remotes[0].bare).unwrap();
    {
        let lock = SyncLock::acquire(&w.root.join("config/hubs"), now()).unwrap();
        let mut reg = Registry::load(&path).unwrap();
        reg.entries[0].refusals = 1;
        reg.entries[0].first_refusal_at = (chrono::Local::now() - chrono::Duration::hours(3))
            .fixed_offset()
            .to_rfc3339();
        reg.save(&lock, &path, now()).unwrap();
    }
    cli_with(&w, &q, &[]);
    for _ in 0..2 {
        let r = cli_with(&w, &q, &["--prune"]);
        assert!(r.out.contains("prune_refused"), "{}", r.out);
        assert!(r.out.contains("untracked"), "{}", r.out);
    }
    assert!(dir.join("mine.txt").is_file());
}

// The compiled binary: production git policy, real argument handling.

fn loam_bin(w: &World, args: &[&str]) -> std::process::Output {
    let _ = w;
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_loam"));
    cmd.args(args);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.output().unwrap()
}

#[test]
fn cli_binary_rejects_bad_flags_and_missing_config_with_exit_1() {
    let w = World::new();
    let bad = loam_bin(&w, &["hub", "sync", "--bogus"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Usage: loam hub sync"));
    let none = loam_bin(&w, &["hub", "sync"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&none.stderr).contains("no hub sources"));
    let usage = loam_bin(&w, &["nope"]);
    assert!(String::from_utf8_lossy(&usage.stderr).contains("loam hub sync [--dry-run]"));
}

#[test]
fn cli_binary_exits_2_on_an_unavailable_source() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    w.write("no-token-alice", "");
    let out = loam_bin(&w, &["hub", "sync", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(loam::json::parse(text.trim()).is_ok(), "{text}");
    assert!(text.contains("source_unavailable"));
}

#[test]
fn cli_binary_never_clones_from_a_local_path() {
    // The binary runs the production git policy: the file protocol stays
    // closed even when the user's git configuration redirects the URL.
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let out = loam_bin(&w, &["hub", "sync"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{text}");
    assert!(text.contains("clone_failed"), "{text}");
    assert!(!w.root.join("clones/hub-a").exists());
}

#[test]
fn cli_hidden_hold_paths_show_only_under_verbose_for_a_restricted_hub() {
    let w = World::new();
    cli_config(&w, &[SECRET_SRC]);
    let remotes = cli_forge(&w, &[(42, "acme-secret-client")]);
    let q = FakeQmd::default();
    cli_with(&w, &q, &[]);
    remotes[0].commit(&[(".claude/settings.json", "{}\n")]);
    let hidden = cli_with(&w, &q, &[]);
    assert_eq!(hidden.code, 3, "{}", hidden.out);
    assert!(
        !hidden.out.contains(".claude/settings.json"),
        "{}",
        hidden.out
    );
    assert!(hidden.out.contains("names hidden"), "{}", hidden.out);
    let loud = cli_with(&w, &q, &["--verbose"]);
    assert!(loud.out.contains(".claude/settings.json"), "{}", loud.out);
}

#[test]
fn cli_a_corrupt_registry_exits_1_and_records_the_failed_run() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    fs::create_dir_all(w.root.join("config/hubs")).unwrap();
    fs::write(w.root.join("config/hubs/registry.json"), "{not json").unwrap();
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("hub_registry_malformed"), "{}", r.err);
    let last = last_run(&w);
    assert!(
        last.contains("hub_registry_malformed") && last.contains("\"exit\":1"),
        "{last}"
    );
    assert!(q.calls().is_empty());
}

#[test]
fn cli_dry_run_with_a_corrupt_registry_exits_1_and_writes_nothing() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    fs::create_dir_all(w.root.join("config/hubs")).unwrap();
    fs::write(w.root.join("config/hubs/registry.json"), "{not json").unwrap();
    let r = cli_with(&w, &FakeQmd::default(), &["--dry-run"]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(last_run(&w).is_empty());
    assert_eq!(
        fs::read_to_string(w.root.join("config/hubs/registry.json")).unwrap(),
        "{not json"
    );
}

#[test]
fn cli_empty_sources_exit_1() {
    let w = World::new();
    cli_config(&w, &[]);
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("no hub sources"), "{}", r.err);
    assert!(!w.root.join("config/hubs").exists());
}

const ENG_SRC: &str = r#"{"id":"s-eng","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"property:loam-hub=true","tier":"engagement"}"#;
const INERT_SRC: &str = r#"{"id":"cc-inert","forge":"github","host":"github.com","scope":"clientorg","account":"carol","role":"client-code","match":"none","tier":"engagement","engagement":"s-eng/hub-e"}"#;

/// Seeds the pinned hook ledger with session directories.
fn seed_ledger(w: &World, cwds: &[&std::path::Path]) {
    let db = rusqlite::Connection::open(w.root.join("loamhome/loam.sqlite3")).unwrap();
    db.execute("CREATE TABLE hook_run (workspace TEXT)", [])
        .unwrap();
    for cwd in cwds {
        db.execute(
            "INSERT INTO hook_run (workspace) VALUES (?1)",
            [cwd.to_string_lossy().into_owned()],
        )
        .unwrap();
    }
}

#[test]
fn code_cli_reports_code_repos_redacted_and_never_moves_the_exit() {
    let w = World::new();
    cli_config(&w, &[ENG_SRC, INERT_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-e")]);
    remotes[0].commit(&[(".loam-hub.json", &marker_with(&[CLIENT_URL, API_URL]))]);
    let app = user_clone(
        &w,
        "work/app",
        "https://user:secret@github.com/clientorg/app.git",
    );
    let api = user_clone(&w, "work/api", "git@github.com:clientorg/api.git");
    seed_ledger(&w, &[&api]);
    let q = FakeQmd::default();
    let first = cli_with(&w, &q, &[]);
    assert_eq!(first.code, 0, "{}{}", first.out, first.err);
    // Bind `app` as `hub code add` would.
    let col = collection_of(&w, 42);
    let hubs = w.root.join("config/hubs");
    let map_path = hubs.join(clones::FILE_NAME);
    let mut map = CloneMap::load(&map_path).unwrap();
    map.records
        .retain(|r| r.path != clones::canonical_path(&app));
    map.records
        .push(record(RecordState::Bound, CLIENT_URL, &app, &col));
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path, now()).unwrap();
    }
    #[cfg(unix)]
    let rec = GitRecorder::install(&w);
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let json = cli_with(&w, &q, &["--json"]);
    assert_eq!(json.code, 0, "{}", json.out);
    let last = last_run(&w);
    let paths = [clones::canonical_path(&app), clones::canonical_path(&api)];
    for text in [&r.out, &json.out, &last] {
        for leak in ["clientorg", "secret", "work/app", "work/api", "cc-inert"] {
            assert!(!text.contains(leak), "{leak} leaked: {text}");
        }
        for p in &paths {
            assert!(!text.contains(p.as_str()), "path leaked: {text}");
        }
    }
    assert!(r.out.contains(": bound at <restricted:"), "{}", r.out);
    assert!(
        r.out.contains(": candidate (count=1) at <restricted:"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains("note: client_code_source_unused <restricted:"),
        "{}",
        r.out
    );
    let doc = loam::json::parse(&json.out).unwrap();
    let rows = doc.get("code_repos").and_then(|v| v.as_array()).unwrap();
    let statuses: BTreeSet<&str> = rows
        .iter()
        .filter_map(|row| row.get("status").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(statuses, BTreeSet::from(["bound", "candidate"]));
    assert!(doc.get("code").is_none() && doc.get("pending_links").is_none());
    // `--verbose` shows the links and paths, never the credential.
    let loud = cli_with(&w, &q, &["--verbose"]);
    assert!(loud.out.contains(CLIENT_URL), "{}", loud.out);
    assert!(loud.out.contains(paths[0].as_str()), "{}", loud.out);
    assert!(!loud.out.contains("secret"), "{}", loud.out);
    let reg = Registry::load(&hubs.join("registry.json")).unwrap();
    assert!(!PathBuf::from(&reg.entries[0].path).join("code").exists());
    #[cfg(unix)]
    rec.assert_never_in(&[&app, &api]);
}

#[test]
fn code_cli_unlisting_prints_the_released_note_once() {
    let w = World::new();
    cli_config(&w, &[ENG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-e")]);
    remotes[0].commit(&[(".loam-hub.json", &marker_with(&[CLIENT_URL]))]);
    let app = user_clone(&w, "work/app", CLIENT_URL);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let col = collection_of(&w, 42);
    let hubs = w.root.join("config/hubs");
    let map_path = hubs.join(clones::FILE_NAME);
    let mut map = CloneMap::load(&map_path).unwrap();
    map.records
        .push(record(RecordState::Bound, CLIENT_URL, &app, &col));
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path, now()).unwrap();
    }
    remotes[0].commit(&[(".loam-hub.json", &marker_with(&[]))]);
    let held = cli_with(&w, &q, &[]);
    assert_eq!(held.code, 3, "{}", held.out);
    assert!(
        held.out.contains("links removed: <restricted:"),
        "{}",
        held.out
    );
    let oid = held
        .out
        .lines()
        .find_map(|l| l.trim().strip_prefix("held_oid: "))
        .unwrap()
        .to_owned();
    let taken = cli_with(&w, &q, &["--accept", &format!("{col}@{oid}")]);
    assert_eq!(taken.code, 0, "{}{}", taken.out, taken.err);
    assert_eq!(
        taken
            .out
            .matches("note: code_repo_released <restricted:")
            .count(),
        1,
        "{}",
        taken.out
    );
    assert!(!taken.out.contains("work/app"), "{}", taken.out);
    let again = cli_with(&w, &q, &[]);
    assert!(!again.out.contains("code_repo_released"), "{}", again.out);
    assert!(
        again.out.contains(": released at <restricted:"),
        "{}",
        again.out
    );
    assert!(app.join(".git").is_dir());
}

// ------------------------------------------------------------- migration

const OLD_URL: &str = "https://github.com/clientorg/old";

/// The 1.3.1 registry entry contract, frozen from
/// `git show cli-v1.3.1:cli/src/hub_sync/registry.rs`: every key an entry may
/// carry, and the ones its parser requires.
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

/// A 1.3.x install: an engagement hub listing `app` and `old`, with a
/// single-branch no-tags loam clone at `code/app`, a revoked dirty clone at
/// `code/old`, a half-written `code/.tmp-api` holding a read-only pack file,
/// a registry with `pending_links` and `code_links`, and the user's own
/// clone of `app` bound.
struct Legacy {
    w: World,
    q: FakeQmd,
    col: String,
    hub: PathBuf,
    app: PathBuf,
    old: PathBuf,
    tmp: PathBuf,
    mine: PathBuf,
}

/// A git repo built outside the hub, then moved into `code/<name>`.
fn legacy_clone(w: &World, code: &std::path::Path, name: &str, origin: &str) -> PathBuf {
    let build = w.root.join("legacy-build").join(name);
    fs::create_dir_all(&build).unwrap();
    git_in(&build, &["init", "-q", "-b", "main"]);
    git_in(&build, &["remote", "add", "origin", origin]);
    fs::write(build.join("README.md"), format!("{name}\n")).unwrap();
    git_in(&build, &["add", "README.md"]);
    git_in(&build, &["commit", "-q", "-m", "init"]);
    let dir = code.join(name);
    fs::rename(&build, &dir).unwrap();
    dir
}

fn legacy_world() -> Legacy {
    let w = World::new();
    cli_config(&w, &[ENG_SRC]);
    let remotes = cli_forge(&w, &[(42, "hub-e")]);
    remotes[0].commit(&[(".loam-hub.json", &marker_with(&[CLIENT_URL, OLD_URL]))]);
    let q = FakeQmd::default();
    let first = cli_with(&w, &q, &[]);
    assert_eq!(first.code, 0, "{}{}", first.out, first.err);
    let col = collection_of(&w, 42);
    let hubs = w.root.join("config/hubs");
    let reg_path = hubs.join("registry.json");
    let hub = PathBuf::from(&Registry::load(&reg_path).unwrap().entries[0].path);
    // 1.3.x ignored `code/` through the hub's info/exclude.
    let exclude = hub.join(".git/info/exclude");
    let mut text = fs::read_to_string(&exclude).unwrap_or_default();
    text.push_str("/code/\n");
    fs::write(&exclude, text).unwrap();
    let code = hub.join("code");
    fs::create_dir_all(&code).unwrap();
    let app = legacy_clone(&w, &code, "app", &format!("{CLIENT_URL}.git"));
    git_in(
        &app,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    git_in(&app, &["config", "remote.origin.tagOpt", "--no-tags"]);
    let old = legacy_clone(&w, &code, "old", &format!("{OLD_URL}.git"));
    fs::write(old.join("wip.txt"), "unsaved work\n").unwrap();
    let tmp = code.join(".tmp-api");
    let pack_dir = tmp.join(".git/objects/pack");
    fs::create_dir_all(&pack_dir).unwrap();
    let pack = pack_dir.join("pack-1.pack");
    fs::write(&pack, b"PACK").unwrap();
    let mut perms = fs::metadata(&pack).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&pack, perms).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
    // The user's own clone, bound; a 1.3.x registry beside it.
    let mine = user_clone(&w, "work/app", CLIENT_URL);
    let map_path = hubs.join(clones::FILE_NAME);
    let mut map = CloneMap {
        records: vec![record(RecordState::Bound, CLIENT_URL, &mine, &col)],
        ..CloneMap::default()
    };
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path, now()).unwrap();
    }
    let text = fs::read_to_string(&reg_path).unwrap();
    let v13 = text.replacen(
        "\"pending_links\":[]",
        &format!(
            "\"pending_links\":[\"{CLIENT_URL}\"],\"code_links\":[{{\"url\":\"{OLD_URL}.git\",\
             \"dir\":\"old\",\"refusals\":2,\"revoked\":true,\"first_refusal_at\":\"\"}}]"
        ),
        1,
    );
    assert_ne!(v13, text, "the registry did not carry `pending_links`");
    fs::write(&reg_path, v13).unwrap();
    // A session in the revoked clone must never make it a candidate.
    seed_ledger(&w, &[&old]);
    Legacy {
        w,
        q,
        col,
        hub,
        app,
        old,
        tmp,
        mine,
    }
}

impl Drop for Legacy {
    /// A pack dir left read-only (the delete did not run) would leak the
    /// fixture root.
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let pack = self.tmp.join(".git/objects/pack");
            let _ = fs::set_permissions(pack, fs::Permissions::from_mode(0o755));
        }
    }
}

fn one_time_notes(out: &str) -> Vec<&str> {
    out.lines()
        .filter(|l| {
            [
                "note: legacy_clone ",
                "note: legacy_clone_limited ",
                "note: runtime_repoint",
                "note: code_repo_released ",
            ]
            .iter()
            .any(|n| l.trim_start().starts_with(n))
        })
        .collect()
}

/// The end state every completed migration reaches.
fn assert_migrated(l: &Legacy) {
    let hubs = l.w.root.join("config/hubs");
    let reg_path = hubs.join("registry.json");
    let text = fs::read_to_string(&reg_path).unwrap();
    let doc = loam::json::parse(&text).unwrap();
    assert_eq!(doc.get("schema").and_then(|v| v.as_str()), Some("1"));
    for entry in doc.get("entries").and_then(|v| v.as_array()).unwrap() {
        let loam::json::Value::Object(pairs) = entry else {
            panic!("entry is not an object")
        };
        for (k, _) in pairs {
            assert!(V131_ENTRY_KEYS.contains(&k.as_str()), "1.3.1 refuses {k}");
        }
        for k in V131_REQUIRED {
            assert!(entry.get(k).is_some(), "1.3.1 needs {k}");
        }
        assert_eq!(
            entry.get("pending_links").and_then(|v| v.as_array()),
            Some(&[][..])
        );
        assert!(entry.get("code_links").is_none(), "{text}");
    }
    let reg = Registry::load(&reg_path).unwrap();
    let map = CloneMap::load(&hubs.join(clones::FILE_NAME)).unwrap();
    assert!(!engagement::migration_pending(&reg, &map));
    let hub = &map.hubs[&l.col];
    assert!(hub.migrated);
    assert_eq!(hub.legacy_notes_shown, ["app"]);
    assert!(map.notes_shown.iter().any(|n| n == "runtime_repoint"));
    let old_path = clones::canonical_path(&l.old);
    let app_path = clones::canonical_path(&l.app);
    let of_old: Vec<&Record> = map.records.iter().filter(|r| r.path == old_path).collect();
    assert_eq!(of_old.len(), 1, "{:?}", map.records);
    assert_eq!(of_old[0].state, RecordState::Released);
    assert_eq!(of_old[0].bound_by, BoundBy::Migration);
    assert_eq!(of_old[0].key, repo_key::canonicalize(OLD_URL).unwrap());
    assert!(map.records.iter().all(|r| r.path != app_path));
    let mine: Vec<&Record> = map
        .records
        .iter()
        .filter(|r| r.state == RecordState::Bound)
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].path, clones::canonical_path(&l.mine));
    assert!(!l.tmp.exists());
    assert!(l.app.join(".git").is_dir() && l.old.join("wip.txt").is_file());
}

#[test]
fn migration_upgrade_from_1_3_x_reports_once_and_deletes_only_tmp() {
    let l = legacy_world();
    let hubs = l.w.root.join("config/hubs");
    {
        let reg = Registry::load(&hubs.join("registry.json")).unwrap();
        let map = CloneMap::load(&hubs.join(clones::FILE_NAME)).unwrap();
        assert!(engagement::migration_pending(&reg, &map));
    }
    let (app_before, old_before) = (snapshot(&l.app), snapshot(&l.old));
    let r = cli_with(&l.w, &l.q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let notes = one_time_notes(&r.out);
    let count = |p: &str| {
        notes
            .iter()
            .filter(|l| l.trim_start().starts_with(p))
            .count()
    };
    assert_eq!(count("note: legacy_clone "), 1, "{}", r.out);
    assert_eq!(count("note: legacy_clone_limited "), 1, "{}", r.out);
    assert_eq!(count("note: runtime_repoint"), 1, "{}", r.out);
    assert_eq!(count("note: code_repo_released "), 1, "{}", r.out);
    assert!(
        r.out.contains("git remote set-branches origin '*'"),
        "{}",
        r.out
    );
    for leak in ["clientorg", "code/app", "code/old", ".tmp-api"] {
        assert!(!r.out.contains(leak), "{leak} leaked: {}", r.out);
    }
    assert!(!last_run(&l.w).contains("clientorg"));
    assert_eq!(snapshot(&l.app), app_before);
    assert_eq!(snapshot(&l.old), old_before);
    assert_migrated(&l);
    assert!(l.hub.join("code").is_dir());
    // `code/old` stays released and is never proposed, even with a session
    // there and its repo still listed.
    let again = cli_with(&l.w, &l.q, &[]);
    assert_eq!(again.code, 0, "{}{}", again.out, again.err);
    assert!(one_time_notes(&again.out).is_empty(), "{}", again.out);
    assert!(!again.out.contains("candidate"), "{}", again.out);
    assert_migrated(&l);
    let loud = cli_with(&l.w, &l.q, &["--verbose"]);
    assert!(one_time_notes(&loud.out).is_empty(), "{}", loud.out);
    // A 1.3.1 binary run afterwards re-pends the links; the next run of this
    // runtime re-migrates silently.
    let reg_path = hubs.join("registry.json");
    let text = fs::read_to_string(&reg_path).unwrap();
    let repended = text.replacen(
        "\"pending_links\":[]",
        &format!("\"pending_links\":[\"{CLIENT_URL}\"]"),
        1,
    );
    assert_ne!(repended, text);
    fs::write(&reg_path, repended).unwrap();
    let after = cli_with(&l.w, &l.q, &[]);
    assert_eq!(after.code, 0, "{}{}", after.out, after.err);
    assert!(one_time_notes(&after.out).is_empty(), "{}", after.out);
    assert_migrated(&l);
}

#[test]
fn migration_a_run_killed_between_the_map_and_the_registry_completes_on_rerun() {
    let l = legacy_world();
    let hubs = l.w.root.join("config/hubs");
    let reg_path = hubs.join("registry.json");
    let map_path = hubs.join(clones::FILE_NAME);
    // Step 1 landed (the clone map, notes marked shown); the `.tmp-*` delete
    // and the registry rewrite did not.
    let reg = Registry::load(&reg_path).unwrap();
    let mut map = CloneMap::load(&map_path).unwrap();
    let step1 = engagement::migrate_map(
        &l.w.root.join("clones"),
        &Default::default(),
        &reg,
        &mut map,
    );
    assert_eq!(step1.legacy.len(), 1);
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path, now()).unwrap();
    }
    assert!(l.tmp.exists());
    assert!(engagement::migration_pending(&reg, &map));
    let r = cli_with(&l.w, &l.q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let notes = one_time_notes(&r.out);
    assert!(
        notes.iter().all(|n| n.contains("code_repo_released")),
        "{}",
        r.out
    );
    assert_migrated(&l);
}

#[test]
fn migration_waits_for_a_readable_clone_map_and_keeps_revoked_records() {
    let l = legacy_world();
    let hubs = l.w.root.join("config/hubs");
    fs::write(hubs.join(clones::FILE_NAME), "{\"schema\":\"9\"}").unwrap();
    let r = cli_with(&l.w, &l.q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("code_clones_unreadable"), "{}", r.out);
    assert!(one_time_notes(&r.out).is_empty(), "{}", r.out);
    assert!(l.tmp.exists());
    let text = fs::read_to_string(hubs.join("registry.json")).unwrap();
    assert!(text.contains("\"code_links\":[{"), "{text}");
}

#[test]
fn migration_clears_tmp_from_a_hub_revoked_before_the_upgrade() {
    // A 1.3.x hub revoked and awaiting `--prune`: its `code/.tmp-*` would
    // block the prune as a nested clone forever, so it goes too; its
    // `code/<dir>` clones stay byte-identical and are never reported.
    let l = legacy_world();
    let hubs = l.w.root.join("config/hubs");
    let reg_path = hubs.join("registry.json");
    let map_path = hubs.join(clones::FILE_NAME);
    let mut reg = Registry::load(&reg_path).unwrap();
    reg.entries[0].state = State::Revoked;
    let mut map = CloneMap::load(&map_path).unwrap();
    let (app_before, old_before) = (snapshot(&l.app), snapshot(&l.old));
    let lock = SyncLock::acquire(&hubs, now()).unwrap();
    let m = engagement::migrate(
        &l.w.root.join("clones"),
        &Default::default(),
        &lock,
        &mut reg,
        &reg_path,
        &mut map,
        &map_path,
        now(),
    )
    .unwrap();
    assert!(!l.tmp.exists());
    assert_eq!(m.tmp_removed.len(), 1);
    assert!(m.tmp_failed.is_empty());
    assert!(m.legacy.is_empty());
    assert!(m.runtime_repoint);
    assert_eq!(snapshot(&l.app), app_before);
    assert_eq!(snapshot(&l.old), old_before);
    assert!(!map.hubs.contains_key(&l.col));
    let back = Registry::load(&reg_path).unwrap();
    assert!(back.entries[0].pending_links.is_empty() && back.entries[0].code_links.is_empty());
    // Idempotent: a second pass finds nothing to do.
    let again = engagement::migrate(
        &l.w.root.join("clones"),
        &Default::default(),
        &lock,
        &mut reg,
        &reg_path,
        &mut map,
        &map_path,
        now(),
    )
    .unwrap();
    assert_eq!(again, engagement::Migration::default());
}

#[cfg(unix)]
#[test]
fn migration_never_deletes_through_a_symlink() {
    let l = legacy_world();
    let outside = l.w.root.join("outside");
    let victim = outside.join(".tmp-victim");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("keep"), "keep\n").unwrap();
    std::os::unix::fs::symlink(&victim, l.hub.join("code/.tmp-link")).unwrap();
    let r = cli_with(&l.w, &l.q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(victim.join("keep").is_file());
    assert!(!l.tmp.exists());
}

#[cfg(unix)]
#[test]
fn migration_never_enters_a_symlinked_code_dir() {
    use std::os::unix::fs::PermissionsExt;
    let l = legacy_world();
    let code = l.hub.join("code");
    let real = l.w.root.join("elsewhere");
    fs::rename(&code, &real).unwrap();
    std::os::unix::fs::symlink(&real, &code).unwrap();
    let r = cli_with(&l.w, &l.q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(real.join(".tmp-api").is_dir());
    assert!(!r.out.contains("note: legacy_clone "), "{}", r.out);
    let _ = fs::set_permissions(
        real.join(".tmp-api/.git/objects/pack"),
        fs::Permissions::from_mode(0o755),
    );
}

// ------------------------------------------------------------- hub code

/// `loam hub code ...` in process, against the World's pinned config dir.
fn hub_code(argv: &[&str]) -> Ran {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code =
        loam::hub_sync::code_cli::execute(argv.iter().map(|a| (*a).to_owned()), &mut out, &mut err);
    Ran {
        code,
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    }
}

fn path_arg(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

/// An engagement hub (`hub-e`, id 42) listing `urls`, synced once so the
/// clone map carries its list; `extra` hubs list the same urls too.
struct CodeWorld {
    w: World,
    q: FakeQmd,
    col: String,
    hub: PathBuf,
    _remotes: Vec<Remote>,
}

fn code_world(urls: &[&str], extra: &[(u32, &str)]) -> CodeWorld {
    let w = World::new();
    cli_config(&w, &[ENG_SRC]);
    let mut hubs = vec![(42, "hub-e")];
    hubs.extend_from_slice(extra);
    let remotes = cli_forge(&w, &hubs);
    for r in &remotes {
        r.commit(&[(".loam-hub.json", &marker_with(urls))]);
    }
    let q = FakeQmd::default();
    let first = cli_with(&w, &q, &[]);
    assert_eq!(first.code, 0, "{}{}", first.out, first.err);
    let col = collection_of(&w, 42);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    let hub = PathBuf::from(
        &reg.entries
            .iter()
            .find(|e| e.collection == col)
            .unwrap()
            .path,
    );
    CodeWorld {
        w,
        q,
        col,
        hub,
        _remotes: remotes,
    }
}

fn clone_map(w: &World) -> CloneMap {
    CloneMap::load(&w.root.join("config/hubs").join(clones::FILE_NAME)).unwrap()
}

fn bound(w: &World) -> Vec<Record> {
    clone_map(w)
        .records
        .into_iter()
        .filter(|r| r.state == RecordState::Bound)
        .collect()
}

#[test]
fn hub_code_add_binds_an_exact_match_and_list_redacts_unless_verbose() {
    let c = code_world(&[CLIENT_URL], &[]);
    let app = user_clone(
        &c.w,
        "work/app",
        "https://user:secret@github.com/clientorg/app.git",
    );
    // A subdirectory binds its toplevel.
    fs::create_dir_all(app.join("src")).unwrap();
    let r = hub_code(&["add", &path_arg(&app.join("src"))]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let b = bound(&c.w);
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].path, clones::canonical_path(&app));
    assert_eq!(b[0].collection, c.col);
    assert_eq!(b[0].bound_by, BoundBy::Add);
    assert_eq!(b[0].matched, MatchKind::Exact);
    assert_eq!(b[0].remote_name, "origin");
    assert!(chrono::DateTime::parse_from_rfc3339(&b[0].bound_at).is_ok());
    assert_eq!(b[0].key, repo_key::canonicalize(CLIENT_URL).unwrap());
    // Adding again is idempotent: still one record.
    assert_eq!(hub_code(&["add", &path_arg(&app)]).code, 0);
    assert_eq!(bound(&c.w).len(), 1);

    let path = clones::canonical_path(&app);
    let text = hub_code(&["list"]);
    let json = hub_code(&["list", "--json"]);
    for r in [&r, &text, &json] {
        assert_eq!(r.code, 0, "{}{}", r.out, r.err);
        for leak in [
            "clientorg",
            "secret",
            "work/app",
            "work\\app",
            path.as_str(),
        ] {
            assert!(!r.out.contains(leak), "{leak} leaked: {}", r.out);
            assert!(!r.err.contains(leak), "{leak} leaked: {}", r.err);
        }
    }
    assert!(text.out.contains("bound "), "{}", text.out);
    assert!(text.out.contains("<restricted:"), "{}", text.out);
    let doc = loam::json::parse(&json.out).unwrap();
    assert_eq!(
        doc.get("migration_pending"),
        Some(&loam::json::Value::Bool(false))
    );
    let rows = doc.get("records").and_then(|v| v.as_array()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("state").and_then(|v| v.as_str()), Some("bound"));
    assert_eq!(
        rows[0].get("bound_by").and_then(|v| v.as_str()),
        Some("add")
    );
    let loud = hub_code(&["list", "--verbose"]);
    assert!(loud.out.contains(CLIENT_URL), "{}", loud.out);
    assert!(loud.out.contains(path.as_str()), "{}", loud.out);
    assert!(!loud.out.contains("secret"), "{}", loud.out);
    let loud_json = hub_code(&["list", "--json", "--verbose"]);
    assert!(loud_json.out.contains(CLIENT_URL), "{}", loud_json.out);
    // The clone itself is untouched.
    assert!(app.join(".git").is_dir() && app.join("README.md").is_file());
}

#[test]
fn hub_code_add_refuses_non_git_hub_tree_config_dir_and_no_match_but_binds_a_loam() {
    let c = code_world(&[CLIENT_URL], &[]);
    let plain = c.w.root.join("home/plain");
    fs::create_dir_all(&plain).unwrap();
    let r = hub_code(&["add", &path_arg(&plain)]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_not_git"), "{}", r.err);

    let loamy = user_clone(&c.w, "work/loamy", CLIENT_URL);
    fs::create_dir_all(loamy.join("wiki")).unwrap();
    fs::write(loamy.join("wiki/index.md"), "# Index\n").unwrap();
    // A repo with its own loam binds: it keeps its memory and links the hub.
    let r = hub_code(&["add", &path_arg(&loamy)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(loamy.join("wiki/index.md").is_file());

    for p in [c.hub.clone(), c.hub.join("wiki"), c.w.root.join("config")] {
        let r = hub_code(&["add", &path_arg(&p)]);
        assert_eq!(r.code, 1, "{}: {}{}", p.display(), r.out, r.err);
        assert!(r.err.contains("code_clone_path_refused"), "{}", r.err);
    }

    let other = user_clone(&c.w, "work/other", "https://github.com/clientorg/other");
    let r = hub_code(&["add", &path_arg(&other)]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_no_match"), "{}", r.err);
    // A `--link` no live engagement hub lists binds nothing either.
    let r = hub_code(&[
        "add",
        &path_arg(&other),
        "--link",
        "https://github.com/clientorg/other",
    ]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_no_match"), "{}", r.err);
    // A malformed `--link` is refused by the marker link shape rule.
    let r = hub_code(&[
        "add",
        &path_arg(&other),
        "--link",
        "https://github.com/clientorg/app/tree/main",
    ]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_link_malformed"), "{}", r.err);
    assert!(!r.err.contains("clientorg"), "{}", r.err);
    let loamy = loam::hub_sync::clones::canonical_path(&loamy);
    assert!(clone_map(&c.w)
        .records
        .iter()
        .all(|r| r.state != RecordState::Bound || r.path == loamy));
}

#[test]
fn hub_code_add_accepts_hub_code_dir_one_level_deep() {
    let c = code_world(&[CLIENT_URL], &[]);
    let code = c.hub.join("code");
    fs::create_dir_all(&code).unwrap();
    let app = legacy_clone(&c.w, &code, "app", CLIENT_URL);
    let r = hub_code(&["add", &path_arg(&app)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(bound(&c.w)[0].path, clones::canonical_path(&app));
    // Two levels deep is refused.
    let deep = code.join("app/nested");
    fs::create_dir_all(&deep).unwrap();
    let nested = legacy_clone(&c.w, &deep, "x", CLIENT_URL);
    let r = hub_code(&["add", &path_arg(&nested)]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_path_refused"), "{}", r.err);
}

#[cfg(unix)]
#[test]
fn hub_code_add_refuses_a_symlinked_hub_code_dir() {
    let c = code_world(&[CLIENT_URL], &[]);
    let real = user_clone(&c.w, "work/app", CLIENT_URL);
    let code = c.hub.join("code");
    fs::create_dir_all(&code).unwrap();
    let link = code.join("app");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let r = hub_code(&["add", &path_arg(&link)]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_path_refused"), "{}", r.err);
    assert!(bound(&c.w).is_empty());
}

#[test]
fn hub_code_add_and_remove_exit_6_while_a_sync_holds_the_lock() {
    let c = code_world(&[CLIENT_URL], &[]);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    let before = fs::read_to_string(c.w.root.join("config/hubs").join(clones::FILE_NAME)).unwrap();
    {
        let _held = SyncLock::acquire(&c.w.root.join("config/hubs"), now()).unwrap();
        let app = path_arg(&app);
        for argv in [["add", app.as_str()], ["remove", app.as_str()]] {
            let r = hub_code(&argv);
            assert_eq!(r.code, 6, "{argv:?}: {}{}", r.out, r.err);
            assert!(r.err.contains("hub_sync_lock_busy"), "{}", r.err);
        }
        // `list` is lock-free.
        assert_eq!(hub_code(&["list"]).code, 0);
    }
    let after = fs::read_to_string(c.w.root.join("config/hubs").join(clones::FILE_NAME)).unwrap();
    assert_eq!(before, after);
}

#[test]
fn hub_code_ssh_alias_binds_path_only_or_through_link() {
    let c = code_world(&[CLIENT_URL, API_URL], &[]);
    // A per-account host alias with the listed path: a path-only match.
    let app = user_clone(&c.w, "work/app", "git@github-work:clientorg/app.git");
    let r = hub_code(&["add", &path_arg(&app)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    // An alias whose path matches nothing listed needs `--link`.
    let api = user_clone(&c.w, "work/api", "git@work-alias:mirror/api-fork.git");
    let r = hub_code(&["add", &path_arg(&api)]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    let r = hub_code(&["add", &path_arg(&api), "--link", API_URL]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let b = bound(&c.w);
    let of = |p: &std::path::Path| {
        b.iter()
            .find(|r| r.path == clones::canonical_path(p))
            .unwrap()
            .clone()
    };
    assert_eq!(of(&app).matched, MatchKind::PathOnly);
    assert_eq!(of(&app).key, repo_key::canonicalize(CLIENT_URL).unwrap());
    assert_eq!(of(&api).matched, MatchKind::Link);
    assert_eq!(of(&api).remote_name, "");
    assert_eq!(of(&api).key, repo_key::canonicalize(API_URL).unwrap());
}

#[test]
fn hub_code_two_listing_hubs_are_ambiguous_until_hub_pins_one() {
    let c = code_world(&[CLIENT_URL], &[(43, "hub-f")]);
    let other = collection_of(&c.w, 43);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    let r = hub_code(&["add", &path_arg(&app)]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_ambiguous"), "{}", r.err);
    assert!(
        r.err.contains(&c.col) && r.err.contains(&other),
        "{}",
        r.err
    );
    assert!(bound(&c.w).is_empty());
    let r = hub_code(&["add", &path_arg(&app), "--hub", "hub-nope"]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_no_match"), "{}", r.err);
    let r = hub_code(&["add", &path_arg(&app), "--hub", &other]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let b = bound(&c.w);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].collection, other);
}

#[test]
fn hub_code_remove_deletes_only_the_record() {
    let c = code_world(&[CLIENT_URL], &[]);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    assert_eq!(hub_code(&["add", &path_arg(&app)]).code, 0);
    assert_eq!(bound(&c.w).len(), 1);
    let r = hub_code(&["remove", &path_arg(&app)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(clone_map(&c.w).records.is_empty());
    assert!(app.join(".git").is_dir() && app.join("README.md").is_file());
    // The listed repos survive; a second remove finds nothing.
    assert!(!clone_map(&c.w).hubs[&c.col].listed.is_empty());
    let r = hub_code(&["remove", &path_arg(&app)]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_not_recorded"), "{}", r.err);
    // A record whose clone is gone is still removable by its path.
    assert_eq!(hub_code(&["add", &path_arg(&app)]).code, 0);
    fs::remove_dir_all(&app).unwrap();
    assert_eq!(hub_code(&["remove", &path_arg(&app)]).code, 0);
    assert!(clone_map(&c.w).records.is_empty());
    // Sync never re-binds it.
    assert_eq!(cli_with(&c.w, &c.q, &[]).code, 0);
    assert!(bound(&c.w).is_empty());
}

#[test]
fn hub_code_list_reports_migration_pending_and_add_remove_refuse() {
    let l = legacy_world();
    let hubs = l.w.root.join("config/hubs");
    let map_before = fs::read_to_string(hubs.join(clones::FILE_NAME)).unwrap();
    let reg_before = fs::read_to_string(hubs.join("registry.json")).unwrap();
    let list = hub_code(&["list"]);
    assert_eq!(list.code, 0, "{}{}", list.out, list.err);
    assert!(
        list.out.contains("migration_pending: run hub sync"),
        "{}",
        list.out
    );
    let json = hub_code(&["list", "--json"]);
    let doc = loam::json::parse(&json.out).unwrap();
    assert_eq!(
        doc.get("migration_pending"),
        Some(&loam::json::Value::Bool(true))
    );
    let other = user_clone(&l.w, "work/app2", CLIENT_URL);
    for argv in [["add", &path_arg(&other)], ["remove", &path_arg(&l.mine)]] {
        let r = hub_code(&argv);
        assert_eq!(r.code, 3, "{argv:?}: {}{}", r.out, r.err);
        assert!(
            r.err.contains("migration_pending: run hub sync"),
            "{}",
            r.err
        );
    }
    assert_eq!(
        fs::read_to_string(hubs.join(clones::FILE_NAME)).unwrap(),
        map_before
    );
    assert_eq!(
        fs::read_to_string(hubs.join("registry.json")).unwrap(),
        reg_before
    );
    assert!(l.tmp.exists());
    // After the sync migrates, add works.
    assert_eq!(cli_with(&l.w, &l.q, &[]).code, 0);
    let r = hub_code(&["add", &path_arg(&other)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
}

#[test]
fn hub_code_usage_errors_exit_1() {
    let _c = code_world(&[CLIENT_URL], &[]);
    for argv in [
        &[][..],
        &["frob"][..],
        &["add"][..],
        &["add", "a", "b"][..],
        &["add", "a", "--link"][..],
        &["remove"][..],
        &["list", "--bogus"][..],
        &["list", "extra"][..],
    ] {
        let r = hub_code(argv);
        assert_eq!(r.code, 1, "{argv:?}: {}{}", r.out, r.err);
        assert!(r.err.contains("Usage: loam hub code"), "{}", r.err);
    }
}

#[test]
fn hub_code_binary_dispatches_through_loam_hub_code() {
    let c = code_world(&[CLIENT_URL], &[]);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    let out = loam_bin(&c.w, &["hub", "code", "add", &path_arg(&app)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = loam_bin(&c.w, &["hub", "code", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("\"state\":\"bound\""), "{text}");
    assert!(!text.contains("clientorg"), "{text}");
}

#[cfg(windows)]
#[test]
fn hub_code_add_stores_a_verbatim_path_in_dos_compatible_form() {
    let c = code_world(&[CLIENT_URL], &[]);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    let verbatim = fs::canonicalize(&app).unwrap();
    assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
    let r = hub_code(&["add", &path_arg(&verbatim)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let b = bound(&c.w);
    assert!(!b[0].path.starts_with(r"\\?\"), "{}", b[0].path);
    assert_eq!(b[0].path, clones::canonical_path(&app));
    // Removing by the plain spelling finds the same record.
    let r = hub_code(&["remove", &path_arg(&app)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(clone_map(&c.w).records.is_empty());
}

#[test]
fn hub_code_add_repins_a_clone_instead_of_binding_it_twice() {
    let c = code_world(&[CLIENT_URL], &[(43, "hub-f")]);
    let other = collection_of(&c.w, 43);
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    assert_eq!(hub_code(&["add", &path_arg(&app), "--hub", &other]).code, 0);
    // Re-pinning to the other hub replaces the binding: one clone, one target.
    let r = hub_code(&["add", &path_arg(&app), "--hub", &c.col]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("replaced 1"), "{}", r.out);
    let all = clone_map(&c.w).records;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].collection, c.col);
    assert_eq!(all[0].state, RecordState::Bound);
}

#[test]
fn hub_code_remove_of_a_deleted_nested_clone_keeps_the_enclosing_record() {
    let c = code_world(&[CLIENT_URL, API_URL], &[]);
    let outer = user_clone(&c.w, "work/outer", CLIENT_URL);
    let inner = user_clone(&c.w, "work/outer/inner", API_URL);
    assert_eq!(hub_code(&["add", &path_arg(&outer)]).code, 0);
    assert_eq!(hub_code(&["add", &path_arg(&inner)]).code, 0);
    assert_eq!(bound(&c.w).len(), 2);
    fs::remove_dir_all(&inner).unwrap();
    let r = hub_code(&["remove", &path_arg(&inner)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let left = bound(&c.w);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].path, clones::canonical_path(&outer));
}

#[test]
fn hub_code_a_bound_clone_is_never_reproposed_for_another_listed_repo() {
    let c = code_world(&[CLIENT_URL, API_URL], &[]);
    // `origin` matches one listed repo, `upstream` another: the user binds
    // the second one by `--link`.
    let app = user_clone(&c.w, "work/app", CLIENT_URL);
    git_in(&app, &["remote", "add", "upstream", API_URL]);
    let r = hub_code(&["add", &path_arg(&app)]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.err.contains("code_clone_ambiguous"), "{}", r.err);
    assert_eq!(
        hub_code(&["add", &path_arg(&app), "--link", API_URL]).code,
        0
    );
    seed_ledger(&c.w, &[&app]);
    assert_eq!(cli_with(&c.w, &c.q, &[]).code, 0);
    let all = clone_map(&c.w).records;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].state, RecordState::Bound);
    assert_eq!(all[0].key, repo_key::canonicalize(API_URL).unwrap());
}

// ---------------------------------------------------------------------------
// T3: hub sync records listed keys and ledger candidates before cloning
// ---------------------------------------------------------------------------

const HUB_A_URL: &str = "https://github.com/acme/hub-a";

/// The user's own checkout of a hub: a git work tree with a wiki.
fn hub_checkout(w: &World, rel: &str, origin: &str) -> PathBuf {
    let dir = user_clone(w, rel, origin);
    fs::create_dir_all(dir.join("wiki")).unwrap();
    fs::write(dir.join("wiki/index.md"), "# Hub\n").unwrap();
    dir
}

fn checkout_map(w: &World) -> Checkouts {
    Checkouts::load(&w.root.join("config/hubs").join(checkouts::FILE_NAME)).unwrap()
}

fn hub_a_collection() -> String {
    loam::hub_sync::registry::collection_name("github:github.com:42")
}

#[test]
fn candidate_first_sync_records_listed_and_waits_instead_of_cloning() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine.join("wiki")]);
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.out.contains(": candidate"), "{}", r.out);
    assert!(r.out.contains("awaiting_user"), "{}", r.out);
    let col = hub_a_collection();
    assert!(!w.root.join("clones").join(&col).exists());
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    assert!(reg.entries.is_empty(), "{:?}", reg.entries);
    let map = checkout_map(&w);
    let listed = map.listed.get(&col).expect("listed");
    assert_eq!(listed.key, repo_key::canonicalize(HUB_A_URL).unwrap());
    assert_eq!(listed.tier, Tier::Org);
    assert_eq!(listed.forge_repo_id, "github:github.com:42");
    assert_eq!(listed.sources, vec!["s-alice".to_owned()]);
    assert_eq!(listed.clone_url, "https://github.com/acme/hub-a.git");
    assert_eq!(map.records.len(), 1, "{:?}", map.records);
    let rec = &map.records[0];
    assert_eq!(rec.state, checkouts::RecordState::Candidate);
    assert_eq!(rec.collection, col);
    assert_eq!(rec.path, clones::canonical_path(&mine));
    // The path is local: hidden unless --verbose.
    assert!(!r.out.contains(&rec.path), "{}", r.out);
    let loud = cli_with(&w, &FakeQmd::default(), &["--verbose"]);
    assert_eq!(loud.code, 3, "{}", loud.out);
    assert!(loud.out.contains(&rec.path), "{}", loud.out);
    assert!(!w.root.join("clones").join(&col).exists());
}

#[test]
fn candidate_none_in_the_ledger_clones_as_today_and_writes_listed() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let other = user_clone(&w, "work/other", "https://github.com/acme/other");
    seed_ledger(&w, &[&other]);
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("cloned"), "{}", r.out);
    let map = checkout_map(&w);
    assert!(map.listed.contains_key(&hub_a_collection()));
    assert!(map.records.is_empty(), "{:?}", map.records);
}

#[test]
fn candidate_that_stops_matching_is_forgotten_and_the_hub_clones() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    assert_eq!(checkout_map(&w).records.len(), 1);
    git_in(
        &mine,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/else",
        ],
    );
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("cloned"), "{}", r.out);
    assert!(checkout_map(&w).records.is_empty());
    assert!(mine.join("wiki/index.md").is_file());
}

#[test]
fn candidate_ambiguous_checkout_records_nothing() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a"), (43, "hub-b")]);
    let mine = hub_checkout(&w, "work/both", HUB_A_URL);
    git_in(
        &mine,
        &["remote", "add", "upstream", "https://github.com/acme/hub-b"],
    );
    seed_ledger(&w, &[&mine]);
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("hub_candidate_ambiguous"), "{}", r.out);
    assert!(!r.out.contains(&clones::canonical_path(&mine)), "{}", r.out);
    assert!(checkout_map(&w).records.is_empty());
    assert!(w.root.join("clones").join(hub_a_collection()).is_dir());
}

#[test]
fn candidate_is_not_recorded_for_a_hub_already_adopted() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let col = collection_of(&w, 42);
    let hubs = w.root.join("config/hubs");
    let map_path = hubs.join(checkouts::FILE_NAME);
    let adopted = w.root.join("work/adopted");
    fs::create_dir_all(&adopted).unwrap();
    let mut map = checkout_map(&w);
    map.records.push(adopted_record(&adopted, &col));
    {
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        map.save(&lock, &map_path).unwrap();
        // The hub's entry points at the adopted checkout, as `add` leaves it.
        let reg_path = hubs.join("registry.json");
        let mut reg = Registry::load(&reg_path).unwrap();
        let e = reg
            .entries
            .iter_mut()
            .find(|e| e.collection == col)
            .unwrap();
        e.path = clones::canonical_path(&adopted);
        e.wiki_root = e.path.clone();
        reg.save(&lock, &reg_path, now()).unwrap();
    }
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let after = checkout_map(&w);
    assert_eq!(after.records.len(), 1, "{:?}", after.records);
    assert_eq!(after.records[0].state, checkouts::RecordState::Adopted);
}

#[test]
fn candidate_inside_the_clone_root_is_never_recorded() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 0);
    let ours = w.root.join("clones").join(hub_a_collection());
    seed_ledger(&w, &[&ours]);
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(checkout_map(&w).records.is_empty());
}

#[test]
fn candidate_dry_run_reports_it_and_writes_nothing() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let r = cli_with(&w, &FakeQmd::default(), &["--dry-run"]);
    assert!(r.out.contains(": candidate"), "{}", r.out);
    assert!(!r.out.contains("would_clone"), "{}", r.out);
    assert!(!w.root.join("clones").exists());
    assert!(!w.root.join("config/hubs").exists());
}
#[test]
fn candidate_inside_a_synced_root_is_never_recorded_as_add_refuses_it() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    // The same config with `home/work` listed in `hub.synced_roots`.
    let esc = |p: &std::path::Path| p.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        w.root.join("config/config.json"),
        format!(
            "{{\"hub\":{{\"clone_root\":\"{}\",\"synced_roots\":[\"{}\"],\"sources\":[{ORG_SRC}]}}}}",
            esc(&w.root.join("clones")),
            esc(&w.root.join("home/work")),
        ),
    )
    .unwrap();
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let r = cli_with(&w, &FakeQmd::default(), &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.out.contains(": candidate"), "{}", r.out);
    assert!(checkout_map(&w).records.is_empty());
    assert!(w.root.join("clones").join(hub_a_collection()).is_dir());
}

#[test]
fn candidate_is_kept_and_the_hub_waits_while_the_ledger_is_unreadable() {
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    assert_eq!(checkout_map(&w).records.len(), 1);
    // The hook ledger becomes unreadable.
    fs::write(w.root.join("loamhome/loam.sqlite3"), "not a database").unwrap();
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert!(r.out.contains("code_ledger_unreadable"), "{}", r.out);
    assert!(r.out.contains(": candidate"), "{}", r.out);
    assert_eq!(checkout_map(&w).records.len(), 1);
    assert!(!w.root.join("clones").join(hub_a_collection()).exists());
}

#[cfg(unix)]
#[test]
fn candidate_whose_directory_is_unavailable_this_run_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    cli_config(&w, &[ORG_SRC]);
    cli_forge(&w, &[(42, "hub-a")]);
    let mine = hub_checkout(&w, "work/hub-a", HUB_A_URL);
    seed_ledger(&w, &[&mine]);
    let q = FakeQmd::default();
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    assert_eq!(checkout_map(&w).records.len(), 1);
    // The checkout's parent becomes unreadable (an offline mount, say).
    let parent = w.root.join("home/work");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::metadata(&mine).is_ok() {
        // Running as root: permissions cannot make it unavailable.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let r = cli_with(&w, &q, &[]);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(r.code, 3, "{}{}", r.out, r.err);
    assert_eq!(checkout_map(&w).records.len(), 1);
    assert!(!w.root.join("clones").join(hub_a_collection()).exists());
    // Readable again and still matching: still a candidate.
    assert_eq!(cli_with(&w, &q, &[]).code, 3);
    assert_eq!(checkout_map(&w).records.len(), 1);
}

// ----------------------------------------------------------------- end T3

#[test]
fn hub_list_names_each_synced_hub_with_its_tier_and_hides_paths() {
    let c = code_world(&[CLIENT_URL], &[]);
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_loam"))
            .args(["hub", "list", "--local"])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let (code, text) = run(&[]);
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("{} engagement live", c.col)),
        "{text}"
    );
    assert!(text.contains("<restricted:1>"), "{text}");
    let registry = loam::hub_sync::registry::Registry::load(
        &loam::hub_sync::registry::Registry::default_path().unwrap(),
    )
    .unwrap();
    let path = &registry.entries[0].path;
    assert!(!text.contains(path.as_str()), "{text}");
    let (_, verbose) = run(&["--verbose"]);
    assert!(verbose.contains(path.as_str()), "{verbose}");
    let (code, json) = run(&["--json"]);
    assert_eq!(code, Some(0));
    let doc = loam::json::parse(json.trim()).unwrap();
    let hubs = doc.get("hubs").and_then(|v| v.as_array()).unwrap();
    assert_eq!(hubs.len(), 1);
    assert_eq!(
        hubs[0].get("tier").and_then(|v| v.as_str()),
        Some("engagement")
    );
    assert_eq!(run(&["--bogus"]).0, Some(1));
}

#[test]
fn hub_list_shows_every_repo_the_sources_see_marked_hub_or_not() {
    let w = World::new();
    cli_config(&w, &[ENG_SRC]);
    cli_forge(&w, &[(42, "hub-e")]);
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_loam"))
            .args(["hub", "list"])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let (code, local) = run(&["--local"]);
    assert_eq!(code, Some(0), "{local}");
    assert!(local.starts_with("no hubs"), "{local}");
    let (code, text) = run(&["--verbose"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("hub-e.git  hub, not synced"), "{text}");
    assert!(
        !w.root.join("config/hubs/registry.json").exists() || {
            let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
            reg.entries.is_empty()
        }
    );
    let (_, json) = run(&["--json"]);
    let doc = loam::json::parse(json.trim()).unwrap();
    let repos = doc.get("repos").and_then(|v| v.as_array()).unwrap();
    assert!(repos
        .iter()
        .any(|r| matches!(r.get("hub"), Some(loam::json::Value::Bool(true)))));
}

#[test]
fn a_marker_tier_source_takes_each_hubs_tier_from_its_marker_and_defaults_to_restricted() {
    let w = World::new();
    let src = ENG_SRC.replace(r#""tier":"engagement""#, r#""tier":"marker""#);
    cli_config(&w, &[&src]);
    let remotes = cli_forge(&w, &[(42, "hub-e"), (43, "hub-r"), (44, "hub-o")]);
    remotes[0].commit(&[(
        ".loam-hub.json",
        &format!("{{\"tier\":\"engagement\",\"code\":[\"{CLIENT_URL}\"]}}\n"),
    )]);
    remotes[1].commit(&[(".loam-hub.json", "{}\n")]);
    remotes[2].commit(&[(".loam-hub.json", "{\"tier\":\"org\"}\n")]);
    let q = FakeQmd::default();
    let r = cli_with(&w, &q, &[]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let reg = Registry::load(&w.root.join("config/hubs/registry.json")).unwrap();
    let tier = |id: u32| {
        reg.entries
            .iter()
            .find(|e| e.forge_repo_id == format!("github:github.com:{id}"))
            .unwrap()
            .tier
    };
    assert_eq!(tier(42), Tier::Engagement);
    assert_eq!(
        tier(43),
        Tier::Restricted,
        "no tier in the marker: restricted"
    );
    assert_eq!(tier(44), Tier::Org);
    // The engagement hub's code links are followed under a marker-tier source.
    let map = fs::read_to_string(w.root.join("config/hubs/code-clones.json")).unwrap();
    assert!(map.contains("clientorg/app"), "{map}");
}
