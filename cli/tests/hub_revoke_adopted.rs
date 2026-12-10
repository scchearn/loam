//! Revoke and `--prune` against an adopted hub checkout (the user's own
//! working copy, bound in `hub-checkouts.json`). Revoke probes the record's
//! clone URL, marks the entry revoked and unindexes it; prune drops the
//! registry entry, then the record, and never deletes, moves or rewrites the
//! checkout. Every case snapshots the whole checkout (HEAD, refs,
//! packed-refs, config, index, working files) and asserts it byte-identical.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loam::hub_check::{Fail, Tier};
use loam::hub_sync::checkouts::{self, AdoptedBy, Checkouts, MatchKind, Record, RecordState};
use loam::hub_sync::config;
use loam::hub_sync::engine::{self, Env, GitPolicy, Options, SourceListing};
use loam::hub_sync::forge::{ForgeRunner, ListedRepo, Listing, MarkerCache};
use loam::hub_sync::index::{QmdFail, QmdRunner};
use loam::hub_sync::registry::{Entry, Registry, State, SyncLock};
use loam::hub_sync::repo_key;
use loam::hub_sync::revoke::{self, RevokeReport};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const TOKEN: &str = "ghs_TopSecretTokenValue";
const ADOPTED_ID: &str = "github:github.com:42";
const MANAGED_ID: &str = "github:github.com:7";

struct TokenRunner;

impl ForgeRunner for TokenRunner {
    fn run(&self, program: &str, args: &[String], _: &[(String, String)]) -> Result<String, Fail> {
        if program == "gh" && args.first().map(String::as_str) == Some("auth") {
            Ok(format!("{TOKEN}\n"))
        } else {
            Err(Fail::Unavailable("not faked"))
        }
    }
}

#[derive(Default)]
struct FakeQmd {
    calls: std::cell::RefCell<Vec<String>>,
}

impl QmdRunner for FakeQmd {
    fn run(&self, args: &[String]) -> Result<(), QmdFail> {
        self.calls.borrow_mut().push(args.join(" "));
        Ok(())
    }
}

fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00+00:00").unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "loam-revoke-adopted-{}-{nonce}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home")).unwrap();
        Scratch(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_in(dir: &Path, home: &Path, args: &[&str]) -> String {
    let empty = home.join("gitconfig");
    let _ = fs::write(&empty, "");
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", home)
        // No detached auto-maintenance writing into a snapshotted repo.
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

/// A bare "forge" repo with one commit.
fn bare_remote(root: &Path, name: &str) -> PathBuf {
    let home = root.join("home");
    let bare = root.join("remotes").join(format!("{name}.git"));
    let work = root.join("remotes").join(format!("{name}-work"));
    fs::create_dir_all(&bare).unwrap();
    git_in(&bare, &home, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(work.join("wiki")).unwrap();
    git_in(&work, &home, &["init", "-b", "main"]);
    fs::write(work.join("README.md"), "hello\n").unwrap();
    fs::write(work.join("wiki/index.md"), "# Hub\n").unwrap();
    git_in(&work, &home, &["add", "."]);
    git_in(&work, &home, &["commit", "-m", "init"]);
    git_in(
        &work,
        &home,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git_in(&work, &home, &["push", "origin", "main"]);
    bare
}

fn source() -> config::Source {
    let text = r#"{"hub":{"sources":[{"id":"s-alice","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"prefix:hub","tier":"org"}]}}"#;
    config::parse(text).unwrap().sources.remove(0)
}

fn listing(src: &config::Source, repos: Vec<ListedRepo>) -> Vec<SourceListing> {
    vec![SourceListing {
        source: src.clone(),
        listing: Ok(Listing {
            source: src.id.clone(),
            repos,
            checked: BTreeSet::new(),
            empty: Vec::new(),
        }),
    }]
}

fn listed(id: &str, bare: &Path) -> ListedRepo {
    ListedRepo {
        forge_repo_id: id.to_owned(),
        name: "hub".to_owned(),
        clone_url: bare.to_string_lossy().into_owned(),
        default_branch: "main".to_owned(),
    }
}

fn digest_of(url: &str) -> String {
    format!("sha256:{}", loam::sha256::hex(url.as_bytes()))
}

/// Every file, directory and symlink under `dir` with its bytes (or target).
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for item in fs::read_dir(dir).unwrap() {
            let path = item.unwrap().path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(
                    format!("L {rel}"),
                    target.to_string_lossy().into_owned().into_bytes(),
                );
            } else if meta.is_dir() {
                out.insert(format!("D {rel}"), Vec::new());
                walk(base, &path, out);
            } else {
                out.insert(format!("F {rel}"), fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A machine with a user's checkout of hub 42 adopted (its registry entry
/// points at the checkout, indexed, Live) and a managed loam clone of hub 7.
struct Setup {
    _root: Scratch,
    env: Env,
    lock: SyncLock,
    registry: Registry,
    checkout: PathBuf,
    adopted_bare: PathBuf,
    managed_bare: PathBuf,
    src: config::Source,
}

impl Setup {
    fn new() -> Setup {
        let root = Scratch::new();
        let r = root.0.clone();
        let home = r.join("home");
        let hubs = r.join("config/hubs");
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        let env = Env {
            clone_root: r.join("clones"),
            registry_path: hubs.join("registry.json"),
            ..Env::default()
        };
        let adopted_bare = bare_remote(&r, "hub-42");
        let managed_bare = bare_remote(&r, "hub-7");
        let src = source();

        // The managed hub: cloned by the engine, as today.
        let mut registry = Registry::default();
        let mut opts = options();
        opts.dry_run = false;
        let report = engine::sync(
            &TokenRunner,
            &env,
            Some(&lock),
            &mut registry,
            &listing(&src, vec![listed(MANAGED_ID, &managed_bare)]),
            MarkerCache::new(),
            &opts,
        )
        .unwrap();
        assert_eq!(report.outcomes[0].status, "cloned");

        // The user's own checkout, outside the clone root, with an SSH-alias
        // origin (not the listing URL), local edits and untracked files.
        let checkout = r.join("work/acme-hub");
        fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        git_in(
            checkout.parent().unwrap(),
            &home,
            &["clone", adopted_bare.to_str().unwrap(), "acme-hub"],
        );
        git_in(
            &checkout,
            &home,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github-alias:acme/hub-42.git",
            ],
        );
        git_in(&checkout, &home, &["pack-refs", "--all"]);
        fs::write(checkout.join("README.md"), "local edit\n").unwrap();
        fs::write(checkout.join("notes.txt"), "untracked\n").unwrap();
        let clone_url = adopted_bare.to_string_lossy().into_owned();
        let mut entry = Entry::new(
            &src.id,
            ADOPTED_ID,
            &digest_of(&clone_url),
            Tier::Org,
            &checkout,
        )
        .unwrap();
        entry.state = State::Live;
        entry.progress.cloned = true;
        entry.progress.indexed_add = true;
        entry.progress.indexed_update = true;
        entry.progress.indexed_embed = true;
        let record = Record {
            state: RecordState::Adopted,
            path: entry.path.clone(),
            collection: entry.collection.clone(),
            key: repo_key::canonicalize("https://github.com/acme/hub-42").unwrap(),
            matched: MatchKind::PathOnly,
            adopted_by: AdoptedBy::Add,
            adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
            superseded_note_shown: false,
            clone_url,
            landed_oid: String::new(),
        };
        registry.entries.push(entry);
        registry.save(&lock, &env.registry_path, now()).unwrap();
        let mut map = Checkouts::default();
        map.adopt(record).unwrap();
        map.save(
            &lock,
            &env.registry_path.with_file_name(checkouts::FILE_NAME),
        )
        .unwrap();
        let mut env = env;
        env.adopted = map.adopted_map();
        Setup {
            _root: root,
            env,
            lock,
            registry,
            checkout,
            adopted_bare,
            managed_bare,
            src,
        }
    }

    fn revoke(&mut self, q: &FakeQmd, inputs: &[SourceListing], opts: &Options) -> RevokeReport {
        let lock = (!opts.dry_run).then_some(&self.lock);
        revoke::revoke(
            &TokenRunner,
            q,
            &self.env,
            lock,
            &mut self.registry,
            inputs,
            opts,
        )
        .unwrap()
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.registry.entries.iter().find(|e| e.forge_repo_id == id)
    }

    fn disk(&self) -> Registry {
        Registry::parse(&fs::read_to_string(&self.env.registry_path).unwrap()).unwrap()
    }

    fn map(&self) -> Checkouts {
        Checkouts::load(&self.env.checkouts_path()).unwrap()
    }

    /// Cuts access to both hubs and revokes them (two refused runs).
    fn revoke_both(&mut self, q: &FakeQmd) {
        fs::remove_dir_all(&self.adopted_bare).unwrap();
        fs::remove_dir_all(&self.managed_bare).unwrap();
        let none = listing(&self.src, Vec::new());
        // Two of two repos trips the blast-radius cap: accept it.
        let mut opts = options();
        opts.accept_revocations = vec![self.src.id.clone()];
        let first = self.revoke(q, &none, &opts);
        assert_eq!(status(&first, ADOPTED_ID), ["refused"], "{first:?}");
        assert_eq!(status(&first, MANAGED_ID), ["refused"], "{first:?}");
        let second = self.revoke(q, &none, &opts);
        assert_eq!(status(&second, ADOPTED_ID), ["revoked"], "{second:?}");
        assert_eq!(status(&second, MANAGED_ID), ["revoked"], "{second:?}");
    }
}

fn options() -> Options {
    let mut o = Options::new(now());
    o.git = GitPolicy::hermetic();
    o.git_timeout = std::time::Duration::from_secs(60);
    o.refusal_gap = std::time::Duration::ZERO;
    o
}

fn status(r: &RevokeReport, id: &str) -> Vec<&'static str> {
    r.outcomes
        .iter()
        .filter(|o| o.repo == id)
        .map(|o| o.status)
        .collect()
}

#[test]
fn adopted_revoke_probes_the_record_url_and_keeps_the_checkout() {
    let mut s = Setup::new();
    let before = snapshot(&s.checkout);
    let q = FakeQmd::default();

    // Still readable but unlisted: probed through the record URL (the
    // checkout's own origin is an alias that would prove nothing).
    let none = listing(&s.src, Vec::new());
    let r = s.revoke(&q, &none, &options());
    assert_eq!(status(&r, ADOPTED_ID), ["unmatched"], "{r:?}");
    assert_eq!(s.entry(ADOPTED_ID).unwrap().state, State::Unmatched);

    s.revoke_both(&q);
    let e = s.entry(ADOPTED_ID).unwrap();
    assert_eq!(e.state, State::Revoked);
    assert!(!e.progress.indexed_add && !e.progress.indexed_update && !e.progress.indexed_embed);
    let collection = e.collection.clone();
    assert!(
        q.calls
            .borrow()
            .iter()
            .any(|c| c == &format!("collection remove {collection}")),
        "{:?}",
        q.calls.borrow()
    );
    assert_eq!(
        s.disk()
            .entries
            .iter()
            .find(|e| e.forge_repo_id == ADOPTED_ID)
            .unwrap()
            .state,
        State::Revoked
    );
    // The record stays until prune; the checkout is byte-identical.
    assert!(s.map().adopted_for(&collection).is_some());
    assert_eq!(snapshot(&s.checkout), before);
}

#[test]
fn adopted_revoke_skips_a_probe_when_the_record_url_does_not_match_the_entry() {
    let mut s = Setup::new();
    let before = snapshot(&s.checkout);
    let collection = s.entry(ADOPTED_ID).unwrap().collection.clone();
    let mut changed = s.env.adopted.get(&collection).unwrap().clone();
    changed.clone_url = "https://github.com/someone/else".to_owned();
    s.env.adopted.insert(collection, changed);
    let q = FakeQmd::default();
    let r = s.revoke(&q, &listing(&s.src, Vec::new()), &options());
    let o = r.outcomes.iter().find(|o| o.repo == ADOPTED_ID).unwrap();
    assert_eq!(
        (o.status, o.detail.as_str()),
        ("probe_skipped", "remote_changed")
    );
    assert_eq!(s.entry(ADOPTED_ID).unwrap().refusals, 0);
    assert_eq!(snapshot(&s.checkout), before);
}

#[test]
fn adopted_prune_drops_entry_then_record_and_never_deletes_the_checkout() {
    let mut s = Setup::new();
    let before = snapshot(&s.checkout);
    let q = FakeQmd::default();
    s.revoke_both(&q);
    let collection = s.entry(ADOPTED_ID).unwrap().collection.clone();
    let managed_dir = PathBuf::from(&s.entry(MANAGED_ID).unwrap().path);
    let none = listing(&s.src, Vec::new());

    // A dry run reports and changes nothing.
    let mut dry = options();
    dry.dry_run = true;
    dry.prune = true;
    let r = s.revoke(&q, &none, &dry);
    let o = r.outcomes.iter().find(|o| o.repo == ADOPTED_ID).unwrap();
    assert_eq!(
        (o.status, o.detail.as_str()),
        ("would_prune", "adopted_checkout_kept")
    );
    assert!(s.entry(ADOPTED_ID).is_some());
    assert!(s.map().adopted_for(&collection).is_some());

    let mut prune = options();
    prune.prune = true;
    let r = s.revoke(&q, &none, &prune);
    assert_eq!(status(&r, ADOPTED_ID), ["adopted_checkout_kept"], "{r:?}");
    // The managed clone is pruned exactly as before.
    assert_eq!(status(&r, MANAGED_ID), ["pruned"], "{r:?}");
    assert!(!managed_dir.exists());
    // Entry and record are gone, in memory and on disk.
    assert!(s.entry(ADOPTED_ID).is_none());
    assert!(s.disk().entries.is_empty());
    assert!(s.map().adopted_for(&collection).is_none());
    assert!(s.map().records.is_empty());
    // The user's checkout is untouched, dirty files and all.
    assert_eq!(snapshot(&s.checkout), before);
    // A later prune finds nothing to do.
    let r = s.revoke(&q, &none, &prune);
    assert!(r.outcomes.is_empty(), "{r:?}");
    assert_eq!(snapshot(&s.checkout), before);
}

#[test]
fn adopted_prune_crash_after_the_entry_leaves_an_orphan_the_next_sync_drops() {
    let mut s = Setup::new();
    let before = snapshot(&s.checkout);
    let q = FakeQmd::default();
    s.revoke_both(&q);
    let collection = s.entry(ADOPTED_ID).unwrap().collection.clone();
    // The crash: the entry is dropped and saved, the record is not.
    s.registry.entries.retain(|e| e.forge_repo_id != ADOPTED_ID);
    s.registry
        .save(&s.lock, &s.env.registry_path, now())
        .unwrap();
    assert!(s.map().adopted_for(&collection).is_some());
    // What the next locked sync does before anything else.
    let mut map = s.map();
    let dropped = map.drop_orphans(&s.disk());
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].collection, collection);
    map.save(&s.lock, &s.env.checkouts_path()).unwrap();
    assert!(s.map().records.is_empty());
    assert_eq!(snapshot(&s.checkout), before);
}
