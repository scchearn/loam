//! `loam hub checkout add|remove|list`: binding the user's own working copy
//! of a listed hub in place. Fixtures write the config, registry and hub
//! checkout map directly; checkouts are work trees whose `.git/config` is
//! written by hand (the verbs never run git). qmd is a fake.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use loam::hub_check::Tier;
use loam::hub_sync::checkout_cli;
use loam::hub_sync::checkouts::{self, Checkouts, ListedHub, MatchKind, RecordState};
use loam::hub_sync::clones;
use loam::hub_sync::index::{QmdFail, QmdRunner};
use loam::hub_sync::registry::{collection_name, Entry, Registry, State, SyncLock};
use loam::hub_sync::repo_key;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static LOCK: Mutex<()> = Mutex::new(());

const HUB_ID: &str = "github:github.com:101";
const OTHER_ID: &str = "github:github.com:202";
const HUB_URL: &str = "https://github.com/acme/hub-commercial.git";
const OTHER_URL: &str = "https://github.com/acme/hub-org.git";
/// A remote with userinfo: matches the hub, must never be printed.
const SECRET_REMOTE: &str = "https://sam:tok3nSecret@github.com/acme/hub-commercial.git";
const LEAKS: [&str; 3] = ["tok3nSecret", "sam:", "sam@"];

fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339("2026-12-09T12:00:00+02:00").unwrap()
}

struct World {
    root: PathBuf,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _guard: MutexGuard<'static, ()>,
}

impl World {
    fn new() -> World {
        Self::with_config(&[])
    }

    /// `synced` are paths (relative to the world root) for `hub.synced_roots`.
    fn with_config(synced: &[&str]) -> World {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("loam-hub-checkout-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&raw);
        for dir in ["cfgbox/config/hubs", "clones", "work", "home", "loamhome"] {
            fs::create_dir_all(raw.join(dir)).unwrap();
        }
        let root = PathBuf::from(clones::canonical_path(&raw));
        let vars: Vec<(&'static str, String)> = vec![
            (
                "LOAM_CONFIG_DIR",
                root.join("cfgbox/config").to_string_lossy().into_owned(),
            ),
            (
                "LOAM_HOME",
                root.join("loamhome").to_string_lossy().into_owned(),
            ),
            ("LOAM_WORKSPACES", "off".to_owned()),
        ];
        let mut saved = Vec::new();
        for (k, v) in vars {
            saved.push((k, std::env::var_os(k)));
            std::env::set_var(k, v);
        }
        let esc = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
        let synced: Vec<String> = synced
            .iter()
            .map(|s| format!("\"{}\"", esc(&root.join(s))))
            .collect();
        fs::write(
            root.join("cfgbox/config/config.json"),
            format!(
                "{{\"hub\":{{\"clone_root\":\"{}\",\"synced_roots\":[{}]}}}}",
                esc(&root.join("clones")),
                synced.join(",")
            ),
        )
        .unwrap();
        World {
            root,
            saved,
            _guard: guard,
        }
    }

    fn hubs(&self) -> PathBuf {
        self.root.join("cfgbox/config/hubs")
    }

    fn reg_path(&self) -> PathBuf {
        self.hubs().join("registry.json")
    }

    fn map_path(&self) -> PathBuf {
        self.hubs().join(checkouts::FILE_NAME)
    }

    fn registry(&self) -> Registry {
        Registry::load(&self.reg_path()).unwrap()
    }

    fn checkouts(&self) -> Checkouts {
        Checkouts::load(&self.map_path()).unwrap()
    }

    /// The registry and map bytes (None when absent), to prove nothing changed.
    fn snapshot(&self) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        (
            fs::read(self.reg_path()).ok(),
            fs::read(self.map_path()).ok(),
        )
    }

    fn save_map(&self, map: &Checkouts) {
        let lock = SyncLock::acquire(&self.hubs(), now()).unwrap();
        map.save(&lock, &self.map_path()).unwrap();
    }

    fn save_registry(&self, mut reg: Registry) {
        let lock = SyncLock::acquire(&self.hubs(), now()).unwrap();
        reg.save(&lock, &self.reg_path(), now()).unwrap();
    }

    /// Lists `HUB_ID` (restricted) and `OTHER_ID` (org) in the map.
    fn list_hubs(&self, tier: Tier) {
        let mut map = Checkouts::load(&self.map_path()).unwrap();
        map.set_listed(&collection_name(HUB_ID), listed(HUB_ID, HUB_URL, tier));
        map.set_listed(
            &collection_name(OTHER_ID),
            listed(OTHER_ID, OTHER_URL, Tier::Org),
        );
        self.save_map(&map);
    }

    /// A work tree at `rel` with the given remotes and a `wiki/`.
    fn checkout(&self, rel: &str, remotes: &[(&str, &str)]) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("wiki")).unwrap();
        fs::write(dir.join("wiki/index.md"), "# Index\n").unwrap();
        let mut config = String::from("[core]\n\tbare = false\n");
        for (name, url) in remotes {
            config.push_str(&format!("[remote \"{name}\"]\n\turl = {url}\n"));
        }
        fs::write(dir.join(".git/config"), config).unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        dir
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

fn listed(id: &str, url: &str, tier: Tier) -> ListedHub {
    ListedHub {
        key: repo_key::canonicalize(url).unwrap(),
        tier,
        forge_repo_id: id.to_owned(),
        sources: vec!["acme-gh".to_owned()],
        clone_url: url.to_owned(),
    }
}

/// qmd with a fixed set of `(name, path)` collections; `None` = not installed.
#[derive(Default)]
struct FakeQmd {
    collections: Option<Vec<(String, String)>>,
    calls: RefCell<Vec<Vec<String>>>,
}

impl FakeQmd {
    fn with(collections: &[(&str, &Path)]) -> Self {
        Self {
            collections: Some(
                collections
                    .iter()
                    .map(|(n, p)| ((*n).to_owned(), p.to_string_lossy().into_owned()))
                    .collect(),
            ),
            calls: RefCell::default(),
        }
    }
}

impl QmdRunner for FakeQmd {
    fn run(&self, args: &[String]) -> Result<(), QmdFail> {
        self.calls.borrow_mut().push(args.to_vec());
        Err(QmdFail::Failed)
    }

    fn capture(&self, args: &[String]) -> Result<String, QmdFail> {
        self.calls.borrow_mut().push(args.to_vec());
        let Some(cols) = &self.collections else {
            return Err(QmdFail::Missing);
        };
        match args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["collection", "list"] => {
                let mut out = format!("Collections ({}):\n\n", cols.len());
                for (n, _) in cols {
                    out.push_str(&format!(
                        "{n} (qmd://{n}/)\n  Pattern:  **/*.md\n  Files:    3\n\n"
                    ));
                }
                Ok(out)
            }
            ["collection", "show", name] => cols
                .iter()
                .find(|(n, _)| n == name)
                .map(|(n, p)| format!("Collection: {n}\n  Path:     {p}\n  Pattern:  **/*.md\n"))
                .ok_or(QmdFail::Failed),
            _ => Err(QmdFail::Failed),
        }
    }
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

fn hub_checkout_with(qmd: &FakeQmd, argv: &[&str]) -> Ran {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = checkout_cli::execute_with(
        qmd,
        argv.iter().map(|a| (*a).to_owned()),
        &mut out,
        &mut err,
    );
    let ran = Ran {
        code,
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    };
    for leak in LEAKS {
        assert!(!ran.out.contains(leak), "{leak} leaked: {}", ran.out);
        assert!(!ran.err.contains(leak), "{leak} leaked: {}", ran.err);
    }
    ran
}

fn hub_checkout(argv: &[&str]) -> Ran {
    hub_checkout_with(&FakeQmd::default(), argv)
}

fn arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn assert_refused(w: &World, qmd: &FakeQmd, argv: &[&str], exit: i32, code: &str) -> Ran {
    let before = w.snapshot();
    let r = hub_checkout_with(qmd, argv);
    assert_eq!(r.code, exit, "{argv:?}: {}{}", r.out, r.err);
    assert!(r.err.contains(code), "{argv:?} wanted {code}: {}", r.err);
    assert_eq!(w.snapshot(), before, "{argv:?} wrote on refusal");
    r
}

// ------------------------------------------------------------------- add

#[test]
fn checkout_add_binds_in_place_and_writes_a_live_cloned_entry() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", SECRET_REMOTE)]);
    fs::create_dir_all(co.join("wiki/sub")).unwrap();
    // A subdirectory binds its toplevel.
    let r = hub_checkout(&["add", &arg(&co.join("wiki/sub"))]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let col = collection_name(HUB_ID);
    assert!(r.out.contains(&col), "{}", r.out);
    assert!(r.out.contains("tier=restricted"), "{}", r.out);
    assert!(!r.out.contains("superseded_clone"), "{}", r.out);
    let canonical = clones::canonical_path(&co);
    assert!(!r.out.contains(&canonical), "path leaked: {}", r.out);

    let reg = w.registry();
    assert_eq!(reg.entries.len(), 1);
    let e = &reg.entries[0];
    assert_eq!(e.collection, col);
    assert_eq!(e.forge_repo_id, HUB_ID);
    assert_eq!(e.path, canonical);
    assert_eq!(e.wiki_root, clones::canonical_path(&co.join("wiki")));
    assert_eq!(e.state, State::Live);
    assert!(e.progress.cloned);
    assert!(!e.progress.indexed_add);
    assert_eq!(e.tier, Tier::Restricted);
    assert_eq!(e.sources, vec!["acme-gh".to_owned()]);
    assert_eq!(
        e.remote_digest,
        format!("sha256:{}", loam::sha256::hex(HUB_URL.as_bytes()))
    );
    assert!(e.held_oid.is_empty());

    let map = w.checkouts();
    let rec = map.adopted_for(&col).expect("adopted record");
    assert_eq!(rec.path, canonical);
    assert_eq!(rec.matched, MatchKind::Exact);
    assert_eq!(rec.clone_url, HUB_URL);
    assert!(chrono::DateTime::parse_from_rfc3339(&rec.adopted_at).is_ok());
    assert_eq!(map.records.len(), 1);

    // Re-adding is idempotent.
    let again = hub_checkout(&["add", &arg(&co)]);
    assert_eq!(again.code, 0, "{}{}", again.out, again.err);
    assert_eq!(w.checkouts().records.len(), 1);
    assert_eq!(w.registry().entries.len(), 1);
    // The checkout itself is untouched.
    assert_eq!(
        fs::read_to_string(co.join("wiki/index.md")).unwrap(),
        "# Index\n"
    );
}

#[test]
fn checkout_add_repoints_an_existing_entry_and_notes_the_superseded_clone_once() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let col = collection_name(HUB_ID);
    let managed = w.root.join("clones").join(&col);
    fs::create_dir_all(managed.join(".git")).unwrap();
    fs::create_dir_all(managed.join("wiki")).unwrap();
    fs::write(managed.join("wiki/page.md"), "managed\n").unwrap();
    let mut entry = Entry::new(
        "acme-gh",
        HUB_ID,
        "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        Tier::Restricted,
        &managed,
    )
    .unwrap();
    entry.state = State::Held;
    entry.held_oid = "a".repeat(40);
    entry.progress.cloned = true;
    entry.progress.indexed_add = true;
    entry.progress.indexed_update = true;
    entry.progress.indexed_embed = true;
    let mut reg = Registry::default();
    reg.upsert(entry).unwrap();
    w.save_registry(reg);

    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let r = hub_checkout(&["add", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("superseded_clone"), "{}", r.out);
    assert!(!r.out.contains(&arg(&managed)), "{}", r.out);
    let e = &w.registry().entries[0];
    assert_eq!(e.path, clones::canonical_path(&co));
    assert_eq!(e.wiki_root, clones::canonical_path(&co.join("wiki")));
    assert_eq!(e.state, State::Live);
    assert!(e.held_oid.is_empty());
    assert!(e.progress.cloned);
    assert!(!e.progress.indexed_add && !e.progress.indexed_update && !e.progress.indexed_embed);
    // The digest is the listed URL's, so revoke's digest check matches.
    assert_eq!(
        e.remote_digest,
        format!("sha256:{}", loam::sha256::hex(HUB_URL.as_bytes()))
    );
    assert!(
        w.checkouts()
            .adopted_for(&col)
            .unwrap()
            .superseded_note_shown
    );
    // The managed clone is left exactly as it was.
    assert_eq!(
        fs::read_to_string(managed.join("wiki/page.md")).unwrap(),
        "managed\n"
    );
    // The note is one-time.
    let again = hub_checkout(&["add", &arg(&co)]);
    assert_eq!(again.code, 0, "{}{}", again.out, again.err);
    assert!(!again.out.contains("superseded_clone"), "{}", again.out);
}

#[test]
fn checkout_add_narrows_the_tier_by_the_checkout_marker_and_never_widens() {
    for (marker, want) in [
        (r#"{"tier":"restricted"}"#, Tier::Restricted),
        (r#"{"tier":"org"}"#, Tier::Engagement),
        ("not json", Tier::Engagement),
    ] {
        let w = World::new();
        w.list_hubs(Tier::Engagement);
        let co = w.checkout("work/eng", &[("origin", HUB_URL)]);
        fs::write(co.join(".loam-hub.json"), marker).unwrap();
        let r = hub_checkout(&["add", &arg(&co)]);
        assert_eq!(r.code, 0, "{marker}: {}{}", r.out, r.err);
        assert_eq!(w.registry().entries[0].tier, want, "{marker}");
    }
}

#[test]
fn checkout_add_hub_flag_picks_one_of_several_matches() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/both", &[("origin", HUB_URL), ("upstream", OTHER_URL)]);
    let r = assert_refused(
        &w,
        &FakeQmd::default(),
        &["add", &arg(&co)],
        3,
        "checkout_ambiguous",
    );
    assert!(r.err.contains("--hub"), "{}", r.err);
    let other = collection_name(OTHER_ID);
    let r = hub_checkout(&["add", &arg(&co), "--hub", &other]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(w.registry().entries[0].collection, other);
    assert_eq!(w.registry().entries[0].tier, Tier::Org);
}

// -------------------------------------------------------------- refusals

#[test]
fn checkout_add_refuses_non_git_no_match_and_unlisted_hub_writing_nothing() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let q = FakeQmd::default();
    let plain = w.root.join("work/plain");
    fs::create_dir_all(&plain).unwrap();
    assert_refused(&w, &q, &["add", &arg(&plain)], 1, "checkout_not_git");
    let missing = w.root.join("work/missing");
    assert_refused(&w, &q, &["add", &arg(&missing)], 1, "checkout_not_git");
    let other = w.checkout(
        "work/other",
        &[(
            "origin",
            "https://sam:tok3nSecret@github.com/acme/unrelated.git",
        )],
    );
    assert_refused(&w, &q, &["add", &arg(&other)], 3, "checkout_no_match");
    let co = w.checkout("work/commercial", &[("origin", SECRET_REMOTE)]);
    assert_refused(
        &w,
        &q,
        &["add", &arg(&co), "--hub", &collection_name(OTHER_ID)],
        3,
        "checkout_no_match",
    );
    drop(w);
    // Nothing listed yet (no sync has run): no match, no map written.
    let fresh = World::new();
    let co = fresh.checkout("work/commercial", &[("origin", HUB_URL)]);
    let r = assert_refused(&fresh, &q, &["add", &arg(&co)], 3, "checkout_no_match");
    assert!(r.err.contains("a --dry-run records no hubs"), "{}", r.err);
    assert!(!fresh.map_path().exists() && !fresh.reg_path().exists());
}

#[test]
fn checkout_add_refuses_paths_inside_or_containing_protected_roots() {
    let w = World::with_config(&["work/synced"]);
    w.list_hubs(Tier::Restricted);
    let q = FakeQmd::default();
    // Another hub's entry (managed clone).
    let other_dir = w.root.join("clones").join(collection_name(OTHER_ID));
    fs::create_dir_all(other_dir.join(".git")).unwrap();
    let mut reg = Registry::default();
    reg.upsert(Entry::new("acme-gh", OTHER_ID, "", Tier::Org, &other_dir).unwrap())
        .unwrap();
    w.save_registry(reg);
    let elsewhere = w.root.join("outer/hub");
    fs::create_dir_all(elsewhere.join(".git")).unwrap();
    let mut reg = w.registry();
    let mut e = reg.entries[0].clone();
    e.path = clones::canonical_path(&elsewhere);
    e.wiki_root = e.path.clone();
    reg.entries[0] = e;
    w.save_registry(reg);

    let cases = [
        w.checkout("clones/inside", &[("origin", HUB_URL)]),
        w.checkout("cfgbox/config/inside", &[("origin", HUB_URL)]),
        w.checkout("work/synced/inside", &[("origin", HUB_URL)]),
        w.checkout("outer/hub/nested", &[("origin", HUB_URL)]),
        // Containing the config dir, a hub entry, a synced root.
        w.checkout("cfgbox", &[("origin", HUB_URL)]),
        w.checkout("outer", &[("origin", HUB_URL)]),
        w.checkout("work", &[("origin", HUB_URL)]),
    ];
    for co in &cases {
        assert_refused(&w, &q, &["add", &arg(co)], 1, "checkout_path_refused");
    }
    // A folder merely named like a sync client is fine.
    let named = w.checkout("work/Nextcloud/commercial", &[("origin", HUB_URL)]);
    let r = hub_checkout(&["add", &arg(&named)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
}

#[test]
fn checkout_add_refuses_a_path_bound_to_another_hub_and_a_hub_adopted_elsewhere() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let q = FakeQmd::default();
    let first = w.checkout("work/first", &[("origin", HUB_URL)]);
    assert_eq!(hub_checkout(&["add", &arg(&first)]).code, 0);
    let second = w.checkout("work/second", &[("origin", HUB_URL)]);
    let r = assert_refused(
        &w,
        &q,
        &["add", &arg(&second)],
        1,
        "checkout_hub_already_adopted",
    );
    assert!(!r.err.contains(&arg(&first)), "{}", r.err);

    // `first` now also lists the other hub; binding it there is refused.
    fs::write(
        first.join(".git/config"),
        format!("[remote \"origin\"]\n\turl = {OTHER_URL}\n"),
    )
    .unwrap();
    assert_refused(&w, &q, &["add", &arg(&first)], 1, "checkout_already_bound");
}

#[test]
fn checkout_add_refuses_a_checkout_indexed_under_another_qmd_collection() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let col = collection_name(HUB_ID);
    for (name, path) in [
        ("my-wiki", co.join("wiki")),
        ("my-work", w.root.join("work")),
        ("my-sub", co.join("wiki/deeper")),
    ] {
        let q = FakeQmd::with(&[("unrelated", &w.root.join("home")), (name, &path)]);
        let r = assert_refused(&w, &q, &["add", &arg(&co)], 1, "checkout_indexed_elsewhere");
        assert!(
            r.err.contains(&format!("qmd collection remove {name}")),
            "{}",
            r.err
        );
        assert!(
            r.err
                .contains(&format!("searches using `-c {name}` stop finding it")),
            "{}",
            r.err
        );
        assert!(!r.err.contains(&arg(&path)), "{}", r.err);
        assert!(
            q.calls
                .borrow()
                .iter()
                .all(|c| c[0] == "collection" && (c[1] == "list" || c[1] == "show")),
            "{:?}",
            q.calls.borrow()
        );
    }
    // The hub's own collection and unrelated ones do not refuse.
    let q = FakeQmd::with(&[
        (col.as_str(), &co.join("wiki")),
        ("other", &w.root.join("home")),
    ]);
    let r = hub_checkout_with(&q, &["add", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
}

#[test]
fn checkout_add_and_remove_exit_6_while_a_sync_holds_the_lock() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let held = SyncLock::acquire(&w.hubs(), now()).unwrap();
    let q = FakeQmd::default();
    assert_refused(&w, &q, &["add", &arg(&co)], 6, "hub_sync_lock_busy");
    assert_refused(&w, &q, &["remove", &arg(&co)], 6, "hub_sync_lock_busy");
    drop(held);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn checkout_a_differently_cased_path_names_the_same_record() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/Commercial", &[("origin", HUB_URL)]);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let upper = arg(&co).replace("Commercial", "COMMERCIAL");
    let r = hub_checkout(&["add", &upper]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(w.checkouts().records.len(), 1);
    let lower = arg(&co).replace("Commercial", "commercial");
    let r = hub_checkout(&["remove", &lower]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(w.checkouts().records.is_empty());
}

/// A managed entry for `HUB_ID` at `<clones>/<collection>`, saved.
fn managed_entry(w: &World) -> PathBuf {
    let managed = w.root.join("clones").join(collection_name(HUB_ID));
    fs::create_dir_all(managed.join(".git")).unwrap();
    let mut entry = Entry::new("acme-gh", HUB_ID, "", Tier::Restricted, &managed).unwrap();
    entry.state = State::Live;
    entry.progress.cloned = true;
    let mut reg = Registry::default();
    reg.upsert(entry).unwrap();
    w.save_registry(reg);
    managed
}

/// What the next locked sync does first: drop adopted records whose entry
/// does not point at them. Returns how many it dropped.
fn next_sync_drops_orphans(w: &World) -> usize {
    let mut map = w.checkouts();
    let dropped = map.drop_orphans(&w.registry()).len();
    w.save_map(&map);
    dropped
}

#[test]
fn checkout_add_saves_the_record_before_the_registry_and_a_crash_between_is_recovered() {
    for (existing, rerun) in [(false, true), (false, false), (true, true), (true, false)] {
        let w = World::new();
        w.list_hubs(Tier::Restricted);
        if existing {
            managed_entry(&w);
        }
        let reg_before = fs::read(w.reg_path()).ok();
        let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
        let col = collection_name(HUB_ID);

        // The crash: the record is saved, the registry is not.
        checkout_cli::fail_before_save_for_test(Some("registry"));
        let r = hub_checkout(&["add", &arg(&co)]);
        checkout_cli::fail_before_save_for_test(None);
        assert_eq!(r.code, 1, "{}{}", r.out, r.err);
        // Fail-safe: the protecting record is on disk; the registry is not
        // repointed at the checkout.
        let rec = w
            .checkouts()
            .adopted_for(&col)
            .cloned()
            .expect("record saved first");
        assert_eq!(rec.path, clones::canonical_path(&co));
        assert_eq!(
            fs::read(w.reg_path()).ok(),
            reg_before,
            "existing={existing}"
        );

        if rerun {
            // Re-running `add` repairs it; the next sync keeps the record.
            let again = hub_checkout(&["add", &arg(&co)]);
            assert_eq!(again.code, 0, "{}{}", again.out, again.err);
            assert_eq!(w.registry().entries[0].path, clones::canonical_path(&co));
            assert_eq!(next_sync_drops_orphans(&w), 0, "existing={existing}");
            assert!(w.checkouts().adopted_for(&col).is_some());
        } else {
            // The next sync drops the half-written record.
            assert_eq!(next_sync_drops_orphans(&w), 1, "existing={existing}");
            assert!(w.checkouts().records.is_empty());
        }
    }
}

#[test]
fn checkout_remove_repoints_the_registry_before_dropping_the_record_and_a_rerun_finishes() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let col = collection_name(HUB_ID);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let managed = clones::canonical_path(&w.root.join("clones").join(&col));

    // The crash: the registry is repointed, the record is not dropped.
    checkout_cli::fail_before_save_for_test(Some("record"));
    let r = hub_checkout(&["remove", &arg(&co)]);
    checkout_cli::fail_before_save_for_test(None);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    // Fail-safe: the protecting record is still there.
    assert!(w.checkouts().adopted_for(&col).is_some());
    assert_eq!(w.registry().entries[0].path, managed);

    // Re-running `remove` finishes the job.
    let again = hub_checkout(&["remove", &arg(&co)]);
    assert_eq!(again.code, 0, "{}{}", again.out, again.err);
    assert!(w.checkouts().records.is_empty());
    let e = &w.registry().entries[0];
    assert_eq!(e.path, managed);
    assert_eq!(e.state, State::Pending);

    // Without a re-run, the next sync drops the record instead.
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    checkout_cli::fail_before_save_for_test(Some("record"));
    assert_eq!(hub_checkout(&["remove", &arg(&co)]).code, 1);
    checkout_cli::fail_before_save_for_test(None);
    assert_eq!(next_sync_drops_orphans(&w), 1);
    assert!(w.checkouts().records.is_empty());
}

// ---------------------------------------------------------------- remove

#[test]
fn checkout_remove_restores_managed_placement_without_touching_the_checkout() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", SECRET_REMOTE)]);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let mut reg = w.registry();
    reg.entries[0].progress.indexed_add = true;
    reg.entries[0].progress.indexed_update = true;
    w.save_registry(reg);
    let config_before = fs::read(co.join(".git/config")).unwrap();

    let r = hub_checkout(&["remove", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.out.contains(&arg(&co)), "{}", r.out);
    assert!(w.checkouts().records.is_empty());
    let e = &w.registry().entries[0];
    let managed = w.root.join("clones").join(collection_name(HUB_ID));
    assert_eq!(e.path, clones::canonical_path(&managed));
    assert_eq!(e.state, State::Pending);
    assert!(!e.progress.cloned);
    assert!(!e.progress.indexed_add && !e.progress.indexed_update);
    // The checkout is byte-identical.
    assert_eq!(fs::read(co.join(".git/config")).unwrap(), config_before);
    assert_eq!(
        fs::read_to_string(co.join("wiki/index.md")).unwrap(),
        "# Index\n"
    );
    // Removing again: nothing is adopted there.
    assert_refused(
        &w,
        &FakeQmd::default(),
        &["remove", &arg(&co)],
        1,
        "checkout_not_adopted",
    );
}

#[test]
fn checkout_remove_refuses_a_candidate_or_unknown_path() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let mut map = w.checkouts();
    map.set_candidate(
        &co,
        &collection_name(HUB_ID),
        repo_key::canonicalize(HUB_URL).unwrap(),
        MatchKind::Exact,
        HUB_URL,
    );
    w.save_map(&map);
    let q = FakeQmd::default();
    assert_refused(&w, &q, &["remove", &arg(&co)], 1, "checkout_not_adopted");
    assert_refused(
        &w,
        &q,
        &["remove", &arg(&w.root.join("work/nowhere"))],
        1,
        "checkout_not_adopted",
    );
}

// ------------------------------------------------------------------ list

#[test]
fn checkout_list_redacts_paths_unless_verbose_and_never_prints_a_clone_url() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", SECRET_REMOTE)]);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let cand = w.checkout("work/candidate", &[("origin", OTHER_URL)]);
    let mut map = w.checkouts();
    map.set_candidate(
        &cand,
        &collection_name(OTHER_ID),
        repo_key::canonicalize(OTHER_URL).unwrap(),
        MatchKind::Exact,
        OTHER_URL,
    );
    w.save_map(&map);
    let path = clones::canonical_path(&co);

    let text = hub_checkout(&["list"]);
    let json = hub_checkout(&["list", "--json"]);
    for r in [&text, &json] {
        assert_eq!(r.code, 0, "{}{}", r.out, r.err);
        for leak in [path.as_str(), "acme", "work/commercial", "work\\commercial"] {
            assert!(!r.out.contains(leak), "{leak} leaked: {}", r.out);
        }
    }
    assert!(text.out.contains("adopted "), "{}", text.out);
    assert!(text.out.contains("candidate "), "{}", text.out);
    assert!(text.out.contains("<restricted:"), "{}", text.out);
    let doc = loam::json::parse(&json.out).unwrap();
    let rows = doc.get("records").and_then(|v| v.as_array()).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].get("state").and_then(|v| v.as_str()),
        Some("adopted")
    );
    assert_eq!(
        rows[0].get("collection").and_then(|v| v.as_str()),
        Some(collection_name(HUB_ID).as_str())
    );
    assert_eq!(
        rows[0].get("tier").and_then(|v| v.as_str()),
        Some("restricted")
    );
    assert_eq!(rows[0].get("exists"), Some(&loam::json::Value::Bool(true)));
    assert_eq!(
        rows[1].get("state").and_then(|v| v.as_str()),
        Some("candidate")
    );

    let loud = hub_checkout(&["list", "--verbose"]);
    assert!(loud.out.contains(&path), "{}", loud.out);
    assert!(
        loud.out.contains("github.com/acme/hub-commercial"),
        "{}",
        loud.out
    );
    assert!(
        !loud.out.contains(".git"),
        "clone URL printed: {}",
        loud.out
    );

    drop(w);
    let _empty = World::new();
    let r = hub_checkout(&["list"]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("no hub checkouts"), "{}", r.out);
}

#[test]
fn checkout_list_and_add_refuse_an_unreadable_map() {
    let w = World::new();
    fs::write(w.map_path(), "{\"schema\":\"9\"}").unwrap();
    let r = hub_checkout(&["list"]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("hub_checkouts_schema_unknown"), "{}", r.err);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    assert_refused(
        &w,
        &FakeQmd::default(),
        &["add", &arg(&co)],
        1,
        "hub_checkouts_schema_unknown",
    );
}

#[test]
fn checkout_rejects_bad_arguments_with_exit_1() {
    let _w = World::new();
    for argv in [
        &[][..],
        &["bogus"],
        &["add"],
        &["add", "a", "b"],
        &["add", "a", "--hub"],
        &["remove"],
        &["list", "--hub", "x"],
        &["add", "a", "--json"],
    ] {
        let r = hub_checkout(argv);
        assert_eq!(r.code, 1, "{argv:?}: {}{}", r.out, r.err);
        assert!(r.err.contains("Usage: loam hub checkout"), "{}", r.err);
    }
}

#[test]
fn checkout_is_wired_into_the_binary() {
    let w = World::new();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_loam"))
            .args(args)
            .output()
            .unwrap()
    };
    let bad = run(&["hub", "checkout", "--bogus"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Usage: loam hub checkout"));
    let list = run(&["hub", "checkout", "list", "--json"]);
    assert_eq!(list.status.code(), Some(0), "{:?}", list);
    assert!(String::from_utf8_lossy(&list.stdout).contains("\"records\":[]"));
    let usage = run(&["nope"]);
    let usage = String::from_utf8_lossy(&usage.stderr);
    assert!(usage.contains("loam hub checkout add <path>"), "{usage}");
    assert!(usage.contains("hub checkout exits"), "{usage}");
    drop(w);
}

#[test]
fn checkout_record_state_and_registry_stay_strict() {
    // The registry the verb writes parses with the strict key set and the
    // map round-trips through its own parser.
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let text = fs::read_to_string(w.reg_path()).unwrap();
    let reg = Registry::parse(&text).unwrap();
    assert_eq!(reg.entries.len(), 1);
    let map = Checkouts::parse(&fs::read_to_string(w.map_path()).unwrap()).unwrap();
    assert!(map.records.iter().all(|r| r.state == RecordState::Adopted));
}

#[test]
fn checkout_a_revoked_hub_is_never_re_granted_by_add_or_remove() {
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    assert_eq!(hub_checkout(&["add", &arg(&co)]).code, 0);
    let mut reg = w.registry();
    reg.entries[0].state = State::Revoked;
    w.save_registry(reg);
    // Re-adding a revoked hub is refused, writing nothing.
    assert_refused(
        &w,
        &FakeQmd::default(),
        &["add", &arg(&co)],
        1,
        "checkout_hub_revoked",
    );
    // Releasing keeps it revoked.
    let r = hub_checkout(&["remove", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(w.registry().entries[0].state, State::Revoked);
    assert!(!w.registry().entries[0].progress.cloned);
}

// ------------------------------------------------------------- mixed version

/// The registry entry contract every 1.3.1/1.4.0 runtime parses, frozen from
/// `git show cli-v1.3.1:cli/src/hub_sync/registry.rs` (unchanged in
/// cli-v1.4.0; mirrors `V131_ENTRY_KEYS`/`V131_REQUIRED` in hub_sync.rs).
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
/// `ROOT_KEYS` in `git show cli-v1.4.0:cli/src/hub_sync/registry.rs`.
const V140_ROOT_KEYS: [&str; 4] = ["schema", "updated_at", "entries", "marker_cache"];
const V131_STATES: [&str; 7] = [
    "live",
    "held",
    "pending",
    "diverged",
    "unmatched",
    "revoked",
    "unavailable",
];

/// The written registry is one an older runtime still reads: schema "1",
/// no entry key outside the 1.3.1 set, every required key present.
fn assert_older_runtime_reads(w: &World) {
    let text = fs::read_to_string(w.reg_path()).unwrap();
    let doc = loam::json::parse(&text).unwrap();
    assert_eq!(
        doc.get("schema").and_then(|v| v.as_str()),
        Some("1"),
        "{text}"
    );
    let loam::json::Value::Object(top) = &doc else {
        panic!("registry is not an object: {text}")
    };
    for (k, _) in top {
        assert!(
            V140_ROOT_KEYS.contains(&k.as_str()),
            "1.4.0 refuses top-level {k}: {text}"
        );
    }
    let entries = doc.get("entries").and_then(|v| v.as_array()).unwrap();
    assert!(!entries.is_empty(), "{text}");
    for entry in entries {
        let loam::json::Value::Object(pairs) = entry else {
            panic!("entry is not an object: {text}")
        };
        for (k, _) in pairs {
            assert!(
                V131_ENTRY_KEYS.contains(&k.as_str()),
                "1.4.0 refuses {k}: {text}"
            );
        }
        for k in V131_REQUIRED {
            assert!(entry.get(k).is_some(), "1.4.0 needs {k}: {text}");
        }
        let state = entry.get("state").and_then(|v| v.as_str()).unwrap();
        assert!(V131_STATES.contains(&state), "1.4.0 refuses state {state}");
    }
}

#[test]
fn mixed_version_checkout_add_keeps_the_1_4_0_registry_contract() {
    // Onto a fresh hub (no registry yet).
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let r = hub_checkout(&["add", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_older_runtime_reads(&w);
    // The binding lives only in the new map, never in the registry.
    let text = fs::read_to_string(w.reg_path()).unwrap();
    assert!(!text.contains("adopted"), "{text}");
    drop(w);

    // Onto an existing managed entry carrying every optional 1.4.0 key.
    let w = World::new();
    w.list_hubs(Tier::Restricted);
    let col = collection_name(HUB_ID);
    let managed = w.root.join("clones").join(&col);
    fs::create_dir_all(managed.join(".git")).unwrap();
    fs::create_dir_all(managed.join("wiki")).unwrap();
    let mut entry = Entry::new(
        "acme-gh",
        HUB_ID,
        "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        Tier::Restricted,
        &managed,
    )
    .unwrap();
    entry.state = State::Held;
    entry.held_oid = "a".repeat(40);
    entry.progress.cloned = true;
    entry.progress.indexed_add = true;
    let mut reg = Registry::default();
    reg.upsert(entry).unwrap();
    w.save_registry(reg);
    assert_older_runtime_reads(&w);
    let co = w.checkout("work/commercial", &[("origin", HUB_URL)]);
    let r = hub_checkout(&["add", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_older_runtime_reads(&w);
    assert_eq!(w.registry().entries[0].path, clones::canonical_path(&co));
    // Releasing it writes the same contract.
    let r = hub_checkout(&["remove", &arg(&co)]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_older_runtime_reads(&w);
}
