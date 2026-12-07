// An engagement hub builds code pages for client clones it must never write to.
// `diff` publishes page bodies into a store; for a client clone that store must
// live in the hub, not under the clone's `.git`.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct Temp(PathBuf);

impl Temp {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        // A per-process counter as well: macOS clocks tick in microseconds, so two
        // parallel tests could otherwise share a directory and its git index lock.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("loam-{label}-{}-{seq}-{nonce}", std::process::id()));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Hermetic env lives in the hub's own Temp, so it is removed with it.
fn env_dir(from: &Path) -> PathBuf {
    from.ancestors()
        .map(|dir| dir.join(".testenv"))
        .find(|dir| dir.is_dir())
        .expect("test env dir")
}

fn empty_gitconfig(from: &Path) -> PathBuf {
    env_dir(from).join("gitconfig")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig(dir))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?} failed");
}

fn loam(hub: &Path, args: &[&str]) -> Output {
    let binary = std::env::var("CARGO_BIN_EXE_loam").expect("loam binary");
    Command::new(binary)
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig(hub))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LOAM_CONFIG_DIR", env_dir(hub).join("config"))
        .env("LOAM_WORKSPACES", "off")
        .args(args)
        .output()
        .expect("loam runs")
}

/// Bytes and, for files, modification times (as nanoseconds): a rewritten-but-identical
/// `.git/index` would change its mtime even when its bytes survive.
///
/// Git's own transient lock files (`index.lock`, `objects/maintenance.lock`, ...) come and go
/// when git runs auto-maintenance, even for read-only commands, so they are not state: skipped,
/// and a file that vanishes mid-walk is skipped too. Everything else stays strict.
type Snapshot = BTreeMap<String, (Vec<u8>, Option<u128>)>;

fn snapshot(root: &Path) -> Snapshot {
    fn walk(root: &Path, dir: &Path, out: &mut Snapshot) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.extension().is_some_and(|ext| ext == "lock") {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                out.insert(format!("{rel}/"), (Vec::new(), None));
                walk(root, &path, out);
            } else {
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let mtime = fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos());
                out.insert(rel, (bytes, mtime));
            }
        }
    }
    let mut out = Snapshot::new();
    walk(root, root, &mut out);
    out
}

fn client_repo(hub: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = hub.join("code").join(name);
    fs::create_dir_all(&root).expect("client dir");
    for (path, body) in files {
        let target = root.join(path);
        fs::create_dir_all(target.parent().unwrap()).expect("parent");
        fs::write(target, body).expect("file");
    }
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    // A dirty clone: modified tracked file, untracked file, ignored file.
    fs::write(root.join(".gitignore"), "ignored.log\n").expect("gitignore");
    fs::write(root.join("ignored.log"), "noise\n").expect("ignored");
    fs::write(root.join("untracked.txt"), "new\n").expect("untracked");
    if let Some((path, _)) = files.first() {
        fs::write(root.join(path), "// modified\nfn changed() {}\n").expect("modify");
    }
    root
}

fn page(hub: &Path, repo: Option<&str>, slug: &str, source: &str, content_id: &str) {
    let dir = match repo {
        Some(repo) => hub.join("wiki/code").join(repo),
        None => hub.join("wiki/code"),
    };
    fs::create_dir_all(&dir).expect("page dir");
    fs::write(
        dir.join(format!("{slug}.md")),
        format!(
            "---\nsource_path: {source}\ningested_at: \"1700000000\"\ncontent_id: {content_id}\ngenerator_version: g1\n---\n\n# {slug}\n\nsummary body\n"
        ),
    )
    .expect("page");
}

fn hub() -> Temp {
    let hub = Temp::new("hub");
    fs::create_dir_all(hub.0.join(".testenv/config")).expect("env");
    fs::write(hub.0.join(".testenv/gitconfig"), "").expect("gitconfig");
    fs::create_dir_all(hub.0.join("wiki")).expect("wiki");
    fs::write(hub.0.join("wiki/SCHEMA.md"), "# schema\n").expect("schema");
    hub
}

fn text(output: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn index_walk_diff_leave_client_clone_untouched() {
    let hub = hub();
    let client = client_repo(&hub.0, "alpha", &[("src/main.rs", "fn main() {}\n")]);
    // Flat layout: the pre-hub behaviour would publish into the clone's .git.
    page(
        &hub.0,
        None,
        "src-main-rs",
        "src/main.rs",
        "sha256:aaaa1111",
    );
    let before = snapshot(&client);
    let wiki = hub.0.join("wiki");
    let client_s = client.to_str().unwrap();
    let wiki_s = wiki.to_str().unwrap();

    let index = loam(
        &hub.0,
        &["codegraph", "index", wiki_s, "--codebase-root", client_s],
    );
    assert!(index.status.success(), "{}", text(&index));
    let walk = loam(&hub.0, &["codegraph", "walk", client_s]);
    assert!(walk.status.success(), "{}", text(&walk));
    let diff = loam(&hub.0, &["codegraph", "diff", client_s, wiki_s]);
    assert!(diff.status.success(), "{}", text(&diff));

    assert_eq!(before, snapshot(&client), "client clone changed");
    // The body went to the hub's own git store instead (hub is not a git repo
    // here, so no store at all is also acceptable) - never the client's.
    assert!(!client.join(".git/loam").exists());
}

#[test]
fn body_store_flag_directs_bodies_and_default_stays_in_hub_git() {
    let hub = hub();
    git(&hub.0, &["init", "-q"]);
    let client = client_repo(&hub.0, "alpha", &[("src/main.rs", "fn main() {}\n")]);
    page(
        &hub.0,
        Some("alpha"),
        "src-main-rs",
        "src/main.rs",
        "sha256:aaaa1111",
    );
    let wiki = hub.0.join("wiki");
    let before = snapshot(&client);

    let diff = loam(
        &hub.0,
        &[
            "codegraph",
            "diff",
            client.to_str().unwrap(),
            wiki.to_str().unwrap(),
        ],
    );
    assert!(diff.status.success(), "{}", text(&diff));
    assert_eq!(before, snapshot(&client));
    let default_store = hub.0.join(".git/loam/code-bodies/alpha");
    assert!(
        default_store.join("aa/sha256-aaaa1111.md").is_file(),
        "default store should sit in the hub git dir"
    );

    let explicit = Temp::new("store");
    let diff = loam(
        &hub.0,
        &[
            "codegraph",
            "diff",
            client.to_str().unwrap(),
            wiki.to_str().unwrap(),
            "--body-store",
            explicit.0.to_str().unwrap(),
        ],
    );
    assert!(diff.status.success(), "{}", text(&diff));
    assert!(explicit.0.join("aa/sha256-aaaa1111.md").is_file());
    assert_eq!(before, snapshot(&client));
}

#[test]
fn two_repos_sharing_a_relative_path_do_not_collide() {
    let hub = hub();
    git(&hub.0, &["init", "-q"]);
    let alpha = client_repo(&hub.0, "alpha", &[("src/main.rs", "fn a() {}\n")]);
    let beta = client_repo(&hub.0, "beta", &[("src/main.rs", "fn b() {}\n")]);
    page(
        &hub.0,
        Some("alpha"),
        "src-main-rs",
        "src/main.rs",
        "sha256:aaaa1111",
    );
    page(
        &hub.0,
        Some("beta"),
        "src-main-rs",
        "src/main.rs",
        "sha256:bbbb2222",
    );
    let wiki = hub.0.join("wiki");
    let wiki_s = wiki.to_str().unwrap();

    for (repo, root, id) in [
        ("alpha", &alpha, "sha256:aaaa1111"),
        ("beta", &beta, "sha256:bbbb2222"),
    ] {
        let index = loam(
            &hub.0,
            &[
                "codegraph",
                "index",
                wiki_s,
                "--codebase-root",
                root.to_str().unwrap(),
            ],
        );
        assert!(index.status.success(), "{}", text(&index));
        let out = String::from_utf8_lossy(&index.stdout).into_owned();
        assert!(
            out.contains(id),
            "{repo} index should carry its own page: {out}"
        );
        let other = if repo == "alpha" {
            "bbbb2222"
        } else {
            "aaaa1111"
        };
        assert!(
            !out.contains(other),
            "{repo} index leaked the other repo: {out}"
        );

        let diff = loam(
            &hub.0,
            &["codegraph", "diff", root.to_str().unwrap(), wiki_s],
        );
        assert!(diff.status.success(), "{}", text(&diff));
        assert!(
            hub.0
                .join(".git/loam/code-bodies")
                .join(repo)
                .join(format!("{}/{}.md", &id[7..9], id.replace(':', "-")))
                .is_file(),
            "{repo} body missing from its own store"
        );
    }
}

#[test]
fn diff_without_a_wiki_root_refuses_inside_a_hub() {
    let hub = hub();
    fs::write(hub.0.join(".loam-hub.json"), "{}\n").expect("marker");
    git(&hub.0, &["init", "-q"]);
    let client = client_repo(&hub.0, "alpha", &[("src/main.rs", "fn main() {}\n")]);
    // A root index.md would otherwise let the wiki auto-resolve under the client clone.
    fs::write(client.join("index.md"), "# index\n").expect("index");
    let before = snapshot(&client);

    let diff = loam(&hub.0, &["codegraph", "diff", client.to_str().unwrap()]);
    assert_eq!(diff.status.code(), Some(2), "{}", text(&diff));
    assert!(String::from_utf8_lossy(&diff.stderr).contains("Pass the wiki root explicitly"));
    assert_eq!(before, snapshot(&client), "client clone changed");
}

// ---------------------------------------------------------------------------
// Clones bound with `hub code add`, anywhere on disk
// ---------------------------------------------------------------------------

/// The spelling the clone map stores: symlinks resolved, Windows verbatim prefix dropped.
fn map_path(path: &Path) -> String {
    let canonical = fs::canonicalize(path)
        .expect("canonical")
        .to_string_lossy()
        .into_owned();
    match canonical.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => rest.to_owned(),
        _ => canonical,
    }
}

fn json_str(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Writes `<config>/hubs/code-clones.json`: `listed` is the hub's repo list in marker order
/// (url, key host, key path), `bound` the clones bound to it (path, key host, key path).
fn write_clone_map(hub: &Path, listed: &[(&str, &str, &str)], bound: &[(&Path, &str, &str)]) {
    let listed: Vec<String> = listed
        .iter()
        .map(|(url, host, path)| {
            let shape = if url.contains("/_git/") {
                "ado"
            } else {
                "path"
            };
            format!(
                "{{\"key\":{{\"host\":{},\"path\":{}}},\"url\":{},\"shape\":\"{shape}\"}}",
                json_str(host),
                json_str(path),
                json_str(url)
            )
        })
        .collect();
    let records: Vec<String> = bound
        .iter()
        .map(|(clone, host, path)| {
            format!(
                "{{\"state\":\"bound\",\"key\":{{\"host\":{},\"path\":{}}},\"path\":{},\"collection\":\"hub-0123abcd\",\"remote_name\":\"origin\",\"match\":\"exact\",\"bound_by\":\"add\",\"bound_at\":\"2026-12-07T10:00:00+00:00\",\"released_note_shown\":false}}",
                json_str(host),
                json_str(path),
                json_str(&map_path(clone))
            )
        })
        .collect();
    let dir = env_dir(hub).join("config/hubs");
    fs::create_dir_all(&dir).expect("hubs dir");
    fs::write(
        dir.join("code-clones.json"),
        format!(
            "{{\"schema\":\"1\",\"updated_at\":\"2026-12-07T10:00:00+00:00\",\"hubs\":{{\"hub-0123abcd\":{{\"listed\":[{}],\"legacy_notes_shown\":[],\"migrated\":true}}}},\"records\":[{}],\"notes_shown\":[]}}\n",
            listed.join(","),
            records.join(",")
        ),
    )
    .expect("clone map");
}

/// A user's own clone outside any hub, under `<work>/<name>`.
fn own_clone(work: &Path, name: &str, body: &str) -> PathBuf {
    let root = work.join(name);
    fs::create_dir_all(root.join("src")).expect("clone dir");
    fs::write(root.join("src/main.rs"), body).expect("file");
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    root
}

/// `hub()` plus a git repo, a work dir for the user's clones under the same Temp (so the
/// hermetic env resolves) but outside the hub's tracked tree.
fn hub_with_work() -> (Temp, PathBuf) {
    let hub = hub();
    git(&hub.0, &["init", "-q"]);
    let work = hub.0.join(".testenv/work");
    fs::create_dir_all(&work).expect("work");
    (hub, work)
}

#[test]
fn a_bound_clone_outside_the_hub_takes_its_name_from_the_link_and_refuses_auto_resolution() {
    let (hub, work) = hub_with_work();
    // Folder named differently from the repo; link spelled in mixed case; 1.3.x page dir.
    let clone = own_clone(&work, "App-Main", "fn main() {}\n");
    page(
        &hub.0,
        Some("app"),
        "src-main-rs",
        "src/main.rs",
        "sha256:aaaa1111",
    );
    write_clone_map(
        &hub.0,
        &[("https://github.com/acme/App", "github.com", "acme/app")],
        &[(&clone, "github.com", "acme/app")],
    );
    // A root index.md would otherwise let the wiki auto-resolve inside the clone.
    fs::write(clone.join("index.md"), "# index\n").expect("index");
    let before = snapshot(&clone);
    let (clone_s, wiki) = (clone.to_str().unwrap(), hub.0.join("wiki"));
    let wiki_s = wiki.to_str().unwrap();

    let refused = loam(&hub.0, &["codegraph", "diff", clone_s]);
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Pass the wiki root explicitly"));

    let index = loam(
        &hub.0,
        &["codegraph", "index", wiki_s, "--codebase-root", clone_s],
    );
    assert!(index.status.success(), "{}", text(&index));
    assert!(
        String::from_utf8_lossy(&index.stdout).contains("aaaa1111"),
        "the 1.3.x `code/app/` pages are read: {}",
        text(&index)
    );

    let diff = loam(&hub.0, &["codegraph", "diff", clone_s, wiki_s]);
    assert!(diff.status.success(), "{}", text(&diff));
    assert!(
        hub.0
            .join(".git/loam/code-bodies/app/aa/sha256-aaaa1111.md")
            .is_file(),
        "the body store is named from the link, not the folder"
    );
    assert!(!hub.0.join(".git/loam/code-bodies/App-Main").exists());
    assert_eq!(before, snapshot(&clone), "client clone changed");
}

#[test]
fn same_leaf_repos_in_one_hub_keep_first_name_and_suffix_the_later_one() {
    let (hub, work) = hub_with_work();
    let first = own_clone(&work, "a", "fn a() {}\n");
    let second = own_clone(&work, "b", "fn b() {}\n");
    let suffix = &loam::sha256::hex(b"dev.azure.com/org/projb/_git/app")[..8];
    let second_name = format!("app--{suffix}");
    page(
        &hub.0,
        Some("app"),
        "src-main-rs",
        "src/main.rs",
        "sha256:aaaa1111",
    );
    page(
        &hub.0,
        Some(&second_name),
        "src-main-rs",
        "src/main.rs",
        "sha256:bbbb2222",
    );
    write_clone_map(
        &hub.0,
        &[
            (
                "https://dev.azure.com/org/projA/_git/app",
                "dev.azure.com",
                "org/proja/_git/app",
            ),
            (
                "https://dev.azure.com/org/projB/_git/app",
                "dev.azure.com",
                "org/projb/_git/app",
            ),
        ],
        &[
            (&second, "dev.azure.com", "org/projb/_git/app"),
            (&first, "dev.azure.com", "org/proja/_git/app"),
        ],
    );
    let wiki = hub.0.join("wiki");
    let wiki_s = wiki.to_str().unwrap();
    for (clone, name, id, other) in [
        (&first, "app".to_owned(), "aaaa1111", "bbbb2222"),
        (&second, second_name.clone(), "bbbb2222", "aaaa1111"),
    ] {
        let before = snapshot(clone);
        let clone_s = clone.to_str().unwrap();
        let index = loam(
            &hub.0,
            &["codegraph", "index", wiki_s, "--codebase-root", clone_s],
        );
        assert!(index.status.success(), "{}", text(&index));
        let out = String::from_utf8_lossy(&index.stdout).into_owned();
        assert!(out.contains(id) && !out.contains(other), "{name}: {out}");
        let diff = loam(&hub.0, &["codegraph", "diff", clone_s, wiki_s]);
        assert!(diff.status.success(), "{}", text(&diff));
        assert!(
            hub.0
                .join(".git/loam/code-bodies")
                .join(&name)
                .join(format!("{}/sha256-{id}.md", &id[..2]))
                .is_file(),
            "{name} body missing from its own store"
        );
        assert_eq!(before, snapshot(clone), "client clone changed");
    }
}
