//! `hub sync` against an adopted hub checkout (the user's own working copy,
//! bound in `hub-checkouts.json`): fetch, then a race-safe guarded
//! fast-forward or a report. Every case runs against a real local bare
//! remote. Every non-fast-forward case snapshots the checkout (HEAD, refs/,
//! packed-refs, config, index and working files; only the object store and
//! `FETCH_HEAD` may change) and asserts it byte-identical, and the entry
//! state unchanged (except `held`).
//!
//! Race seam: a `git` wrapper first on PATH (see `mod race`) that runs a
//! test's script right before the engine re-checks the branch and HEAD and
//! runs `merge --ff-only <oid>`. No production hook.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use loam::hub_check::{Fail, Tier};
use loam::hub_sync::checkouts::{self, AdoptedBy, Checkouts, MatchKind, Record, RecordState};
use loam::hub_sync::clones::{self, CloneMap};
use loam::hub_sync::config;
use loam::hub_sync::engagement;
use loam::hub_sync::engine::{self, Env, GitPolicy, Options, Outcome, SourceListing};
use loam::hub_sync::forge::{ForgeRunner, ListedRepo, Listing, MarkerCache};
use loam::hub_sync::registry::{Entry, Registry, State, SyncLock};
use loam::hub_sync::repo_key;

static COUNTER: AtomicU64 = AtomicU64::new(0);

const ID: &str = "github:github.com:42";
const HUB_URL: &str = "https://github.com/acme/hub-42.git";

struct TokenRunner;

impl ForgeRunner for TokenRunner {
    fn run(&self, program: &str, args: &[String], _: &[(String, String)]) -> Result<String, Fail> {
        if program == "gh" && args.first().map(String::as_str) == Some("auth") {
            Ok("ghs_token\n".to_owned())
        } else {
            Err(Fail::Unavailable("not faked"))
        }
    }
}

fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00+00:00").unwrap()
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

/// Every file, directory and symlink under `dir` with its bytes (or
/// target), skipping the object store and `FETCH_HEAD` (the fetch may write
/// those) at any depth.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for item in fs::read_dir(dir).unwrap() {
            let path = item.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name == "objects" || name == "FETCH_HEAD" {
                continue;
            }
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

/// A hub "forge" (bare repo plus a work tree that pushes to it), a user's
/// checkout of it outside the clone root, adopted, with `origin` set to the
/// hub's https URL and `main` tracking `origin/main`.
struct Setup {
    root: PathBuf,
    home: PathBuf,
    env: Env,
    lock: SyncLock,
    registry: Registry,
    bare: PathBuf,
    work: PathBuf,
    checkout: PathBuf,
    src: config::Source,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn source(tier: &str) -> config::Source {
    let text = format!(
        r#"{{"hub":{{"sources":[{{"id":"s-alice","forge":"github","host":"github.com","scope":"acme","account":"alice","role":"ours","match":"prefix:hub","tier":"{tier}"}}]}}}}"#
    );
    config::parse(&text).unwrap().sources.remove(0)
}

fn digest_of(url: &str) -> String {
    format!("sha256:{}", loam::sha256::hex(url.as_bytes()))
}

impl Setup {
    fn new() -> Setup {
        Self::with(Tier::Org, &[])
    }

    /// `base` files go into the hub's first commit beside README and wiki.
    fn with(tier: Tier, base: &[(&str, &str)]) -> Setup {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let raw =
            std::env::temp_dir().join(format!("loam-adopted-sync-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&raw);
        fs::create_dir_all(raw.join("home")).unwrap();
        let root = PathBuf::from(clones::canonical_path(&raw));
        let home = root.join("home");
        let hubs = root.join("config/hubs");
        let lock = SyncLock::acquire(&hubs, now()).unwrap();
        let bare = root.join("remotes/hub.git");
        let work = root.join("remotes/hub-work");
        fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &home, &["init", "--bare", "-b", "main"]);
        fs::create_dir_all(work.join("wiki")).unwrap();
        git_in(&work, &home, &["init", "-b", "main"]);
        fs::write(work.join("README.md"), "hello\n").unwrap();
        fs::write(work.join("wiki/index.md"), "# Hub\n").unwrap();
        for (path, body) in base {
            let p = work.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        git_in(&work, &home, &["add", "."]);
        git_in(&work, &home, &["commit", "-m", "init"]);
        git_in(
            &work,
            &home,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        git_in(&work, &home, &["push", "origin", "main"]);

        let checkout = root.join("work/acme-hub");
        fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        git_in(
            checkout.parent().unwrap(),
            &home,
            &["clone", bare.to_str().unwrap(), "acme-hub"],
        );
        git_in(&checkout, &home, &["remote", "set-url", "origin", HUB_URL]);
        fs::write(checkout.join("notes.txt"), "untracked\n").unwrap();
        let tier_name = match tier {
            Tier::Org => "org",
            Tier::Engagement => "engagement",
            Tier::Restricted => "restricted",
        };
        let mut s = Setup {
            env: Env {
                clone_root: root.join("clones"),
                registry_path: hubs.join("registry.json"),
                ..Env::default()
            },
            root,
            home,
            lock,
            registry: Registry::default(),
            bare,
            work,
            checkout: checkout.clone(),
            src: source(tier_name),
        };
        s.adopt(&checkout, tier);
        s
    }

    /// Binds `path` as the hub's adopted checkout (what `hub checkout add`
    /// writes): a Live, cloned registry entry pointing there and the record.
    fn adopt(&mut self, path: &Path, tier: Tier) {
        let clone_url = self.bare.to_string_lossy().into_owned();
        let mut entry = Entry::new(&self.src.id, ID, &digest_of(&clone_url), tier, path).unwrap();
        entry.state = State::Live;
        entry.progress.cloned = true;
        let record = Record {
            state: RecordState::Adopted,
            path: entry.path.clone(),
            collection: entry.collection.clone(),
            key: repo_key::canonicalize(HUB_URL).unwrap(),
            matched: MatchKind::Exact,
            adopted_by: AdoptedBy::Add,
            adopted_at: "2026-12-09T09:00:00+02:00".to_owned(),
            superseded_note_shown: false,
            clone_url,
            landed_oid: String::new(),
        };
        self.registry.entries.retain(|e| e.forge_repo_id != ID);
        self.registry.entries.push(entry);
        self.registry
            .save(&self.lock, &self.env.registry_path, now())
            .unwrap();
        let mut map = Checkouts::default();
        map.adopt(record).unwrap();
        map.save(&self.lock, &self.env.checkouts_path()).unwrap();
        self.env.adopted = map.adopted_map();
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        git_in(dir, &self.home, args)
    }

    /// Commits `files` (`None` deletes) in the forge work tree and pushes.
    fn push(&self, files: &[(&str, Option<&str>)]) -> String {
        for (path, body) in files {
            let p = self.work.join(path);
            match body {
                Some(b) => {
                    fs::create_dir_all(p.parent().unwrap()).unwrap();
                    fs::write(&p, b).unwrap();
                }
                None => {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        self.git(&self.work, &["add", "-A"]);
        self.git(&self.work, &["commit", "-m", "change"]);
        self.git(&self.work, &["push", "origin", "main"]);
        self.git(&self.work, &["rev-parse", "HEAD"])
    }

    /// Pushes a commit that adds a symlink (made with plumbing, so it works
    /// where the filesystem has no symlinks).
    fn push_symlink(&self, path: &str, target: &str) -> String {
        let blob_file = self.root.join("blob");
        fs::write(&blob_file, target).unwrap();
        let blob = self.git(
            &self.work,
            &["hash-object", "-w", blob_file.to_str().unwrap()],
        );
        self.git(
            &self.work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{blob},{path}"),
            ],
        );
        self.git(&self.work, &["commit", "-m", "symlink"]);
        self.git(&self.work, &["push", "origin", "main"]);
        self.git(&self.work, &["rev-parse", "HEAD"])
    }

    fn options(&self) -> Options {
        let mut o = Options::new(now());
        o.git = GitPolicy::hermetic();
        o.git_timeout = std::time::Duration::from_secs(60);
        o
    }

    fn inputs(&self) -> Vec<SourceListing> {
        vec![SourceListing {
            source: self.src.clone(),
            listing: Ok(Listing {
                source: self.src.id.clone(),
                repos: vec![ListedRepo {
                    forge_repo_id: ID.to_owned(),
                    name: "hub".to_owned(),
                    clone_url: self.bare.to_string_lossy().into_owned(),
                    default_branch: "main".to_owned(),
                }],
                checked: BTreeSet::new(),
                empty: Vec::new(),
            }),
        }]
    }

    fn sync_report(&mut self, opts: &Options) -> engine::Report {
        let inputs = self.inputs();
        engine::sync(
            &TokenRunner,
            &self.env,
            Some(&self.lock),
            &mut self.registry,
            &inputs,
            MarkerCache::new(),
            opts,
        )
        .unwrap()
    }

    fn sync_with(&mut self, opts: &Options) -> Outcome {
        self.sync_report(opts)
            .outcomes
            .into_iter()
            .find(|o| o.repo == ID)
            .expect("an outcome for the hub")
    }

    fn sync(&mut self) -> Outcome {
        let opts = self.options();
        self.sync_with(&opts)
    }

    fn head(&self, dir: &Path) -> String {
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn disk_state(&self) -> State {
        let reg = Registry::load(&self.env.registry_path).unwrap();
        reg.entries
            .iter()
            .find(|e| e.forge_repo_id == ID)
            .unwrap()
            .state
    }

    fn landed(&self) -> String {
        let map = Checkouts::load(&self.env.checkouts_path()).unwrap();
        let collection = &self.registry.entries[0].collection;
        map.adopted_for(collection).unwrap().landed_oid.clone()
    }

    /// Runs sync and asserts a report-only outcome: the checkout is
    /// byte-identical, the entry state is unchanged on disk, nothing landed.
    fn assert_report_only(&mut self, status: &str) -> Outcome {
        let before = snapshot(&self.checkout);
        let state = self.disk_state();
        let landed = self.landed();
        let o = self.sync();
        assert_eq!(o.status, status, "{o:?}");
        assert_eq!(
            snapshot(&self.checkout),
            before,
            "{status}: checkout changed"
        );
        assert_eq!(self.disk_state(), state, "{status}: state changed");
        assert_eq!(self.landed(), landed, "{status}: landed_oid changed");
        o
    }
}

// --------------------------------------------------------------- outcomes

#[test]
fn adopted_behind_clean_on_default_is_fast_forwarded_and_landed() {
    let mut s = Setup::new();
    let target = s.push(&[("wiki/new.md", Some("# New\n"))]);
    let o = s.sync();
    assert_eq!(o.status, "updated", "{o:?}");
    assert_eq!(s.head(&s.checkout), target);
    assert!(s.checkout.join("wiki/new.md").is_file());
    // Untracked files survive; the branch is still main.
    assert_eq!(
        fs::read_to_string(s.checkout.join("notes.txt")).unwrap(),
        "untracked\n"
    );
    assert_eq!(
        s.git(&s.checkout, &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
    // The tracking remote's ref advances; landed_oid is recorded.
    assert_eq!(
        s.git(&s.checkout, &["rev-parse", "refs/remotes/origin/main"]),
        target
    );
    assert_eq!(s.landed(), target);
    assert_eq!(s.disk_state(), State::Live);
    // The user's config is untouched (no core.symlinks or other rewrite).
    let config = fs::read_to_string(s.checkout.join(".git/config")).unwrap();
    assert!(
        !config.contains("symlinks = false") || cfg!(windows),
        "{config}"
    );
    // Nothing new: unchanged.
    let again = s.sync();
    assert_eq!(again.status, "unchanged", "{again:?}");
    assert_eq!(s.landed(), target);
}

#[test]
fn adopted_up_to_date_records_landed_oid() {
    let mut s = Setup::new();
    let head = s.head(&s.checkout);
    let o = s.sync();
    assert_eq!(o.status, "unchanged", "{o:?}");
    assert_eq!(s.landed(), head);
}

#[test]
fn adopted_on_a_feature_branch_or_detached_is_not_on_default_branch() {
    let mut s = Setup::new();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    s.git(&s.checkout, &["switch", "-q", "-c", "feature"]);
    let o = s.assert_report_only("not_on_default_branch");
    assert!(o.commits.is_empty());
    s.git(&s.checkout, &["switch", "-q", "--detach", "main"]);
    s.assert_report_only("not_on_default_branch");
}

#[test]
fn adopted_default_tracking_another_remote_is_not_tracking_hub() {
    let mut s = Setup::new();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    s.git(
        &s.checkout,
        &[
            "remote",
            "add",
            "fork",
            "https://github.com/someone/hub-fork.git",
        ],
    );
    s.git(&s.checkout, &["config", "branch.main.remote", "fork"]);
    s.assert_report_only("not_tracking_hub");
    // Tracking origin but another branch of it.
    s.git(&s.checkout, &["config", "branch.main.remote", "origin"]);
    s.git(
        &s.checkout,
        &["config", "branch.main.merge", "refs/heads/dev"],
    );
    s.assert_report_only("not_tracking_hub");
    // No upstream at all.
    s.git(&s.checkout, &["config", "--unset", "branch.main.merge"]);
    s.git(&s.checkout, &["config", "--unset", "branch.main.remote"]);
    s.assert_report_only("not_tracking_hub");
}

#[test]
fn adopted_dirty_checkout_is_reported_dirty() {
    let mut s = Setup::new();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    fs::write(s.checkout.join("README.md"), "local edit\n").unwrap();
    s.assert_report_only("dirty");
}

#[test]
fn adopted_with_local_commits_is_ahead() {
    let mut s = Setup::new();
    fs::write(s.checkout.join("wiki/mine.md"), "mine\n").unwrap();
    s.git(&s.checkout, &["add", "wiki/mine.md"]);
    s.git(&s.checkout, &["commit", "-q", "-m", "mine"]);
    s.assert_report_only("ahead");
}

#[test]
fn adopted_diverged_is_reported_and_state_is_kept() {
    let mut s = Setup::new();
    fs::write(s.checkout.join("wiki/mine.md"), "mine\n").unwrap();
    s.git(&s.checkout, &["add", "wiki/mine.md"]);
    s.git(&s.checkout, &["commit", "-q", "-m", "mine"]);
    s.push(&[("wiki/theirs.md", Some("theirs\n"))]);
    s.assert_report_only("diverged");
    assert_eq!(s.disk_state(), State::Live);
}

#[test]
fn adopted_protected_path_is_held_and_can_be_accepted() {
    let mut s = Setup::new();
    let before = snapshot(&s.checkout);
    let target = s.push(&[(".claude/settings.json", Some("{}\n"))]);
    let o = s.sync();
    assert_eq!(o.status, "held", "{o:?}");
    assert_eq!(o.held_oid, target);
    assert_eq!(snapshot(&s.checkout), before);
    assert_eq!(s.disk_state(), State::Held);
    assert!(s.landed().is_empty());
    // Accepting lands exactly the held commit.
    let mut opts = s.options();
    opts.accept_holds = vec![s.registry.entries[0].collection.clone()];
    let o = s.sync_with(&opts);
    assert_eq!(o.status, "updated", "{o:?}");
    assert_eq!(s.head(&s.checkout), target);
    assert_eq!(s.disk_state(), State::Live);
    assert_eq!(s.landed(), target);
}

#[test]
fn adopted_symlink_in_range_is_reported_not_held() {
    let mut s = Setup::new();
    s.push_symlink("wiki/link.md", "../README.md");
    let o = s.assert_report_only("symlink_in_update");
    assert!(o.held_oid.is_empty());
}

#[test]
fn adopted_lfs_path_in_range_is_reported() {
    // The attribute already in the checkout.
    let mut s = Setup::with(
        Tier::Org,
        &[(
            ".gitattributes",
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )],
    );
    s.push(&[(
        "wiki/blob.bin",
        Some("version https://git-lfs.github.com/spec/v1\n"),
    )]);
    s.assert_report_only("lfs_in_update");
    // The attribute arriving in the same range.
    let mut s = Setup::new();
    s.push(&[
        (".gitattributes", Some("*.bin filter=lfs -text\n")),
        ("wiki/blob.bin", Some("pointer\n")),
    ]);
    s.assert_report_only("lfs_in_update");
}

// ----------------------------------------------------------------- races
//
// Seam: a `git` wrapper first on PATH (installed once for this test
// binary). It passes every call straight to the real git, except in the
// one checkout a race test names: there, on the second `symbolic-ref`
// call (the engine's re-check right before `merge --ff-only <oid>`; the
// first is the branch gate before the fetch), it first runs the test's
// race script. Unix only: Windows resolves `git.exe`, not a script.

#[cfg(unix)]
mod race {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static SERIAL: Mutex<()> = Mutex::new(());
    static DIR: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

    /// The race directory and the real git, installing the wrapper once.
    fn setup() -> &'static (PathBuf, PathBuf) {
        DIR.get_or_init(|| {
            use std::os::unix::fs::PermissionsExt;
            let path = std::env::var_os("PATH").unwrap_or_default();
            let real = std::env::split_paths(&path)
                .map(|d| d.join("git"))
                .find(|g| g.is_file())
                .expect("git on PATH");
            let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("adopted-race");
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("bin")).unwrap();
            let script = format!(
                r#"#!/bin/sh
race='{race}'
if [ -f "$race/target" ] && [ "$(pwd -P)" = "$(cat "$race/target")" ]; then
  sub=
  skip=0
  for a in "$@"; do
    if [ "$skip" = 1 ]; then skip=0; continue; fi
    if [ "$a" = "-c" ]; then skip=1; continue; fi
    sub=$a
    break
  done
  if [ -n "$sub" ] && [ -f "$race/on-$sub" ]; then
    sh "$race/on-$sub" >>"$race/on.log" 2>&1
  fi
  if [ "$sub" = symbolic-ref ]; then
    n=$(( $(cat "$race/count" 2>/dev/null || echo 0) + 1 ))
    echo "$n" > "$race/count"
    if [ "$n" = 2 ] && [ -f "$race/action" ]; then
      sh "$race/action" >"$race/action.log" 2>&1
    fi
  fi
fi
exec '{git}' "$@"
"#,
                race = dir.display(),
                git = real.display()
            );
            let wrapper = dir.join("bin/git");
            fs::write(&wrapper, script).unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            let mut paths = vec![dir.join("bin")];
            paths.extend(std::env::split_paths(&path));
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            (dir, real)
        })
    }

    /// While held, the wrapper runs `action` (a sh script; `$G` is the real
    /// git) in `target` right before the engine's pre-merge re-check.
    pub struct Race {
        pub dir: PathBuf,
        _serial: MutexGuard<'static, ()>,
    }

    impl Race {
        pub fn arm(target: &Path, home: &Path, action: &str) -> Race {
            let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let (dir, real) = setup();
            let _ = fs::remove_file(dir.join("count"));
            let script = format!(
                "set -e\nG='{}'\nexport HOME='{}' GIT_CONFIG_GLOBAL='{}' GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file\nexport GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com\n{action}\n",
                real.display(),
                home.display(),
                home.join("gitconfig").display(),
            );
            fs::write(dir.join("action"), script).unwrap();
            let canonical = fs::canonicalize(target).unwrap();
            fs::write(dir.join("target"), canonical.to_string_lossy().as_bytes()).unwrap();
            Race {
                dir: dir.clone(),
                _serial: serial,
            }
        }
    }

    impl Race {
        /// Also runs `script` (plain sh) on every `git <sub>` in the target.
        pub fn on(&self, sub: &str, script: &str) {
            fs::write(self.dir.join(format!("on-{sub}")), script).unwrap();
        }
    }

    impl Drop for Race {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.dir.join("target"));
            let _ = fs::remove_file(self.dir.join("action"));
            for item in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
                if item.file_name().to_string_lossy().starts_with("on-") {
                    let _ = fs::remove_file(item.path());
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn adopted_fetch_head_rewritten_before_merge_lands_the_checked_oid() {
    let mut s = Setup::new();
    let checked = s.push(&[("wiki/one.md", Some("one\n"))]);
    // Another process pushes and fetches between check and merge:
    // FETCH_HEAD now names a commit nobody checked.
    let action = format!(
        "cd '{work}'\necho two > wiki/two.md\n\"$G\" add -A\n\"$G\" commit -q -m two\n\"$G\" push -q origin main\ncd '{co}'\n\"$G\" fetch -q '{bare}' main\n\"$G\" rev-parse FETCH_HEAD > \"$(dirname \"$0\")/newer\"\n",
        work = s.work.display(),
        co = s.checkout.display(),
        bare = s.bare.display(),
    );
    let race = race::Race::arm(&s.checkout, &s.home, &action);
    let o = s.sync();
    let newer = fs::read_to_string(race.dir.join("newer")).unwrap_or_default();
    drop(race);
    let newer = newer.trim();
    assert!(!newer.is_empty() && newer != checked, "race did not run");
    assert_eq!(o.status, "updated", "{o:?}");
    assert_eq!(s.head(&s.checkout), checked);
    assert!(!s.checkout.join("wiki/two.md").exists());
    assert_eq!(s.landed(), checked);
}

#[cfg(unix)]
#[test]
fn adopted_branch_switched_before_merge_is_not_merged() {
    let mut s = Setup::new();
    let old = s.head(&s.checkout);
    s.push(&[("wiki/one.md", Some("one\n"))]);
    let state = s.disk_state();
    let race = race::Race::arm(&s.checkout, &s.home, "\"$G\" switch -q -c feature\n");
    let o = s.sync();
    drop(race);
    assert_eq!(o.status, "not_on_default_branch", "{o:?}");
    assert_eq!(
        s.git(&s.checkout, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(s.git(&s.checkout, &["rev-parse", "refs/heads/main"]), old);
    assert_eq!(
        s.git(&s.checkout, &["rev-parse", "refs/heads/feature"]),
        old
    );
    assert_eq!(
        s.git(&s.checkout, &["rev-parse", "refs/remotes/origin/main"]),
        old
    );
    assert!(!s.checkout.join("wiki/one.md").exists());
    assert_eq!(s.disk_state(), state);
    assert!(s.landed().is_empty());
}

#[cfg(unix)]
#[test]
fn adopted_head_moved_before_merge_is_not_merged() {
    let mut s = Setup::new();
    s.push(&[("wiki/one.md", Some("one\n"))]);
    let race = race::Race::arm(
        &s.checkout,
        &s.home,
        "echo mine > wiki/mine.md\n\"$G\" add wiki/mine.md\n\"$G\" commit -q -m mine\n",
    );
    let o = s.sync();
    drop(race);
    assert_eq!(o.status, "merge_failed", "{o:?}");
    assert_eq!(o.detail, "head_changed");
    assert!(!s.checkout.join("wiki/one.md").exists());
    assert!(s.landed().is_empty());
}

// ------------------------------------------------------- worktree, guards

#[test]
fn adopted_linked_worktree_is_fast_forwarded() {
    let mut s = Setup::new();
    // The main checkout moves to another branch; `main` lives in a linked
    // worktree, which is the adopted path.
    s.git(&s.checkout, &["switch", "-q", "-c", "work"]);
    let wt = s.root.join("work/acme-hub-main");
    s.git(
        &s.checkout,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
    );
    let wt = PathBuf::from(clones::canonical_path(&wt));
    s.adopt(&wt, Tier::Org);
    let main_before = snapshot(&s.checkout.join("wiki"));
    let target = s.push(&[("wiki/new.md", Some("# New\n"))]);
    let o = s.sync();
    assert_eq!(o.status, "updated", "{o:?}");
    assert_eq!(s.head(&wt), target);
    assert!(wt.join("wiki/new.md").is_file());
    // The other worktree's files are untouched.
    assert_eq!(snapshot(&s.checkout.join("wiki")), main_before);
    assert_eq!(s.landed(), target);
}

#[test]
fn adopted_record_elsewhere_still_refuses_an_entry_outside_the_clone_root() {
    let mut s = Setup::new();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    // The record names another path: this entry is not the adopted one.
    let collection = s.registry.entries[0].collection.clone();
    let mut rec = s.env.adopted.get(&collection).unwrap().clone();
    rec.path = clones::canonical_path(&s.root.join("elsewhere"));
    s.env.adopted.insert(collection, rec);
    let before = snapshot(&s.checkout);
    let o = s.sync();
    assert_eq!(o.status, "path_outside_clone_root", "{o:?}");
    assert_eq!(snapshot(&s.checkout), before);
}

#[test]
fn adopted_missing_checkout_is_never_cloned_into() {
    let mut s = Setup::new();
    fs::remove_dir_all(&s.checkout).unwrap();
    let o = s.sync();
    assert_eq!(o.status, "checkout_missing", "{o:?}");
    assert!(!s.checkout.exists());
    assert!(!s
        .env
        .clone_root
        .join(&s.registry.entries[0].collection)
        .exists());
}

// ------------------------------------------------------------- engagement

fn code_marker(links: &[&str]) -> String {
    let list: Vec<String> = links.iter().map(|l| format!("\"{l}\"")).collect();
    format!(
        "{{\"tier\":\"engagement\",\"code\":[{}]}}\n",
        list.join(",")
    )
}

#[test]
fn adopted_engagement_lists_code_at_landed_oid_and_keeps_tmp_dirs() {
    let mut s = Setup::with(
        Tier::Engagement,
        &[(
            ".loam-hub.json",
            &code_marker(&["https://github.com/client/app-a"]),
        )],
    );
    // A leftover `code/.tmp-x` in the user's checkout (ignored by the hub).
    fs::create_dir_all(s.checkout.join("code/.tmp-x")).unwrap();
    fs::write(s.checkout.join("code/.tmp-x/file"), "keep\n").unwrap();
    // Before anything landed, no list is read from the checkout.
    let code = engagement::sync_code(
        &s.env,
        Some(&s.lock),
        &s.registry,
        &s.inputs(),
        &s.options(),
    )
    .unwrap();
    assert!(code.lists.is_empty(), "{code:?}");
    let landed = s.head(&s.checkout);
    assert_eq!(s.sync().status, "unchanged");
    assert_eq!(s.landed(), landed);
    s.env.adopted = Checkouts::load(&s.env.checkouts_path())
        .unwrap()
        .adopted_map();
    // The user commits a marker change locally: HEAD is not what landed.
    fs::write(
        s.checkout.join(".loam-hub.json"),
        code_marker(&[
            "https://github.com/client/app-a",
            "https://github.com/client/app-b",
        ]),
    )
    .unwrap();
    s.git(&s.checkout, &["add", ".loam-hub.json"]);
    s.git(&s.checkout, &["commit", "-q", "-m", "local marker"]);
    let before = snapshot(&s.checkout);

    let code = engagement::sync_code(
        &s.env,
        Some(&s.lock),
        &s.registry,
        &s.inputs(),
        &s.options(),
    )
    .unwrap();
    let urls: Vec<&str> = code
        .lists
        .iter()
        .flat_map(|l| l.links.iter().map(|k| k.url.as_str()))
        .collect();
    assert_eq!(urls, ["https://github.com/client/app-a"], "{code:?}");

    // The migration marks the adopted hub migrated and deletes nothing.
    let map_path = s.env.registry_path.with_file_name(clones::FILE_NAME);
    let mut map = CloneMap::default();
    let mut registry = s.registry.clone();
    engagement::migrate(
        &s.env.clone_root,
        &s.env.adopted,
        &s.lock,
        &mut registry,
        &s.env.registry_path,
        &mut map,
        &map_path,
        now(),
    )
    .unwrap();
    let collection = &s.registry.entries[0].collection;
    assert!(map.hubs.get(collection).is_some_and(|h| h.migrated));
    assert!(s.checkout.join("code/.tmp-x/file").is_file());
    assert_eq!(snapshot(&s.checkout), before);
    let _ = checkouts::FILE_NAME;
}

#[test]
fn adopted_checkout_under_a_later_clone_root_takes_only_the_adopted_path() {
    let mut s = Setup::with(
        Tier::Engagement,
        &[(
            ".loam-hub.json",
            &code_marker(&["https://github.com/client/app-a"]),
        )],
    );
    // The user later sets the clone root to the checkout's parent.
    s.env.clone_root = s.checkout.parent().unwrap().to_path_buf();
    assert!(s.registry.entries[0].path_is_under(&s.env.clone_root));
    fs::create_dir_all(s.checkout.join("code/.tmp-x")).unwrap();
    fs::write(s.checkout.join("code/.tmp-x/file"), "keep\n").unwrap();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    s.git(&s.checkout, &["switch", "-q", "-c", "feature"]);

    // Not on the default branch: reported, the checkout byte-identical (a
    // managed update would have fetched and fast-forwarded it).
    s.assert_report_only("not_on_default_branch");
    let before = snapshot(&s.checkout);
    let code = engagement::sync_code(
        &s.env,
        Some(&s.lock),
        &s.registry,
        &s.inputs(),
        &s.options(),
    )
    .unwrap();
    assert!(code.lists.is_empty(), "{code:?}");
    let map_path = s.env.registry_path.with_file_name(clones::FILE_NAME);
    let mut map = CloneMap::default();
    let mut registry = s.registry.clone();
    let m = engagement::migrate(
        &s.env.clone_root,
        &s.env.adopted,
        &s.lock,
        &mut registry,
        &s.env.registry_path,
        &mut map,
        &map_path,
        now(),
    )
    .unwrap();
    assert!(m.tmp_removed.is_empty() && m.legacy.is_empty(), "{m:?}");
    let collection = s.registry.entries[0].collection.clone();
    assert!(map.hubs.get(&collection).is_some_and(|h| h.migrated));
    assert_eq!(snapshot(&s.checkout), before);

    // Back on main: the adopted fast-forward, still sparing `code/.tmp-x`.
    s.git(&s.checkout, &["switch", "-q", "main"]);
    let o = s.sync();
    assert_eq!(o.status, "updated", "{o:?}");
    assert!(s.checkout.join("code/.tmp-x/file").is_file());
    assert!(s.checkout.join("wiki/new.md").is_file());
}

// ------------------------------------------------ accept, then the rest

/// Points the checkout's `origin/main` at the bare remote's `main`, as a
/// user's own `git fetch` would.
fn user_fetch(s: &Setup) -> String {
    s.git(
        &s.checkout,
        &[
            "fetch",
            "-q",
            s.bare.to_str().unwrap(),
            "+main:refs/remotes/origin/main",
        ],
    );
    s.git(&s.checkout, &["rev-parse", "refs/remotes/origin/main"])
}

#[test]
fn adopted_accept_then_a_symlink_in_the_rest_keeps_the_landed_accept() {
    let mut s = Setup::new();
    let held = s.push(&[(".claude/settings.json", Some("{}\n"))]);
    assert_eq!(s.sync().status, "held");
    s.push_symlink("wiki/link.md", "../README.md");
    {
        let p = &mut s.registry.entries[0].progress;
        p.indexed_add = true;
        p.indexed_update = true;
        p.indexed_embed = true;
    }
    let mut opts = s.options();
    opts.accept_holds = vec![s.registry.entries[0].collection.clone()];
    let o = s.sync_with(&opts);
    assert_eq!(o.status, "symlink_in_update", "{o:?}");
    assert_eq!(s.head(&s.checkout), held);
    assert_eq!(s.landed(), held);
    // The accepted hold is gone, in memory and on disk, and the moved
    // checkout is re-indexed.
    let disk = Registry::load(&s.env.registry_path).unwrap();
    for e in [&s.registry.entries[0], &disk.entries[0]] {
        assert_eq!(e.state, State::Live, "{e:?}");
        assert!(e.held_oid.is_empty(), "{e:?}");
        assert!(!e.progress.indexed_update, "{e:?}");
    }
    assert!(!o.deleted);
}

#[test]
fn adopted_accept_with_a_deletion_then_a_symlink_arms_cleanup() {
    let mut s = Setup::with(Tier::Org, &[("wiki/gone.md", "x\n")]);
    let held = s.push(&[
        (".claude/settings.json", Some("{}\n")),
        ("wiki/gone.md", None),
    ]);
    assert_eq!(s.sync().status, "held");
    s.push_symlink("wiki/link.md", "../README.md");
    let mut opts = s.options();
    opts.accept_holds = vec![s.registry.entries[0].collection.clone()];
    let o = s.sync_with(&opts);
    assert_eq!(o.status, "symlink_in_update", "{o:?}");
    assert_eq!(s.head(&s.checkout), held);
    assert!(o.deleted, "{o:?}");
    let disk = Registry::load(&s.env.registry_path).unwrap();
    for e in [&s.registry.entries[0], &disk.entries[0]] {
        assert!(e.progress.cleanup_pending, "{e:?}");
        assert!(!e.progress.indexed_update, "{e:?}");
    }
}

#[test]
fn adopted_accept_never_moves_the_tracking_ref_backward() {
    let mut s = Setup::new();
    let held = s.push(&[(".claude/settings.json", Some("{}\n"))]);
    assert_eq!(s.sync().status, "held");
    let newer = s.push(&[(".claude/other.json", Some("{}\n"))]);
    // The user fetched the newer commit themselves.
    assert_eq!(user_fetch(&s), newer);
    let mut opts = s.options();
    opts.accept_holds = vec![s.registry.entries[0].collection.clone()];
    let o = s.sync_with(&opts);
    assert_eq!(o.status, "held", "{o:?}");
    assert_eq!(o.held_oid, newer);
    assert_eq!(s.head(&s.checkout), held);
    assert_eq!(
        s.git(&s.checkout, &["rev-parse", "refs/remotes/origin/main"]),
        newer
    );
}

#[test]
fn adopted_default_tracking_a_same_path_mirror_is_not_tracking_hub() {
    let mut s = Setup::new();
    s.push(&[("wiki/new.md", Some("# New\n"))]);
    s.git(&s.checkout, &["config", "branch.main.remote", "mirror"]);
    s.git(
        &s.checkout,
        &["remote", "add", "mirror", "git@mirror.corp:acme/hub-42.git"],
    );
    s.assert_report_only("not_tracking_hub");
    s.git(
        &s.checkout,
        &[
            "remote",
            "set-url",
            "mirror",
            "ssh://git@mirror.corp:2222/acme/hub-42.git",
        ],
    );
    s.assert_report_only("not_tracking_hub");
    // A per-account SSH host alias for the hub's forge still tracks it.
    s.git(
        &s.checkout,
        &[
            "remote",
            "set-url",
            "mirror",
            "git@github-work:acme/hub-42.git",
        ],
    );
    let o = s.sync();
    assert_eq!(o.status, "updated", "{o:?}");
}

#[cfg(unix)]
#[test]
fn adopted_landed_oid_save_failure_is_a_note_and_the_sync_finishes() {
    let mut s = Setup::new();
    let target = s.push(&[("wiki/new.md", Some("# New\n"))]);
    let hubs = s.env.registry_path.parent().unwrap().to_path_buf();
    let race = race::Race::arm(&s.checkout, &s.home, "true\n");
    // The map's directory turns read-only right as the tracking ref lands
    // (just before `landed_oid` is saved) and writable again at the next
    // git call.
    race.on("update-ref", &format!("chmod 500 '{}'\n", hubs.display()));
    race.on("rev-parse", &format!("chmod 700 '{}'\n", hubs.display()));
    let opts = s.options();
    let report = s.sync_report(&opts);
    drop(race);
    let o = report.outcomes.iter().find(|o| o.repo == ID).unwrap();
    assert_eq!(o.status, "updated", "{o:?}");
    assert_eq!(s.head(&s.checkout), target);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.starts_with("landed_oid_unsaved ")),
        "{:?}",
        report.notes
    );
    assert!(s.landed().is_empty());
    // The next sync re-derives it.
    assert_eq!(s.sync().status, "unchanged");
    assert_eq!(s.landed(), target);
}
