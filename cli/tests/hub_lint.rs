//! `loam lint --only hub`: the gate rules HUB001-HUB009.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use loam::json;
use loam::seal::record::{self, Generator, Locator, NewRecord, Parent, RecordKind, StatusInfo};
use loam::sha256;

static COUNTER: AtomicU64 = AtomicU64::new(0);

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

struct Hub(PathBuf);

impl Hub {
    fn new() -> Hub {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("loam-hub-lint-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("wiki")).unwrap();
        Hub(dir)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn wiki(&self) -> PathBuf {
        self.0.join("wiki")
    }

    /// A stamped page under `wiki/<rel>`.
    fn page(&self, rel: &str, title: &str, body: &str) {
        self.write(
            &format!("wiki/{rel}"),
            &format!(
                "---\ntitle: {title}\n{}---\n\n# {title}\n\n{body}\n",
                stamp()
            ),
        );
    }

    fn index(&self, entries: &[&str]) {
        let mut text = String::from("# Index\n\n## Overview\n\n");
        for entry in entries {
            text.push_str(&format!("- [[{entry}]]\n"));
        }
        self.write("wiki/index.md", &text);
    }

    fn lint(&self, extra: &[&str]) -> Output {
        let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
        let config = self.0.join(".config");
        let empty = self.0.join(".gitconfig-empty");
        fs::write(&empty, "").unwrap();
        let mut args = vec!["lint", "--only", "hub"];
        args.extend_from_slice(extra);
        let root = self.0.to_str().unwrap().to_owned();
        args.push(&root);
        Command::new(binary)
            .args(&args)
            .env("LOAM_CONFIG_DIR", config)
            .env("LOAM_WORKSPACES", "off")
            .env("GIT_CONFIG_GLOBAL", &empty)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    }

    fn rules(&self, extra: &[&str]) -> Vec<(String, String)> {
        let output = self.lint(extra);
        findings(&output)
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        for _ in 0..5 {
            if fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

fn stamp() -> String {
    format!(
        "provenance:\n  - origin: example.com/org/repo\n    revision: {REV}\n    actor: octocat\n    promoted_at: 2026-12-04 10:00 +02:00\n    trust_tier_at_promotion: verified\n"
    )
}

fn field(line: &str, key: &str) -> String {
    let marker = format!("\"{key}\":\"");
    let start = line.find(&marker).unwrap() + marker.len();
    let end = line[start..].find('"').unwrap();
    line[start..start + end].to_owned()
}

fn findings(output: &Output) -> Vec<(String, String)> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| (field(line, "rule"), field(line, "file")))
        .collect()
}

fn only_rule(found: &[(String, String)], rule: &str) -> bool {
    !found.is_empty() && found.iter().all(|(r, _)| r == rule)
}

fn clean() -> Hub {
    let hub = Hub::new();
    hub.page("topics/alpha.md", "Alpha", "Body.");
    hub.page("entities/beta.md", "Beta", "Body.");
    hub.index(&["topics/alpha", "entities/beta"]);
    hub
}

fn generator() -> Generator {
    Generator {
        name: "loam".to_owned(),
        version: "1.0.0".to_owned(),
        harness: "test".to_owned(),
    }
}

fn seal_record(page: &str, anchor: &str, content: &str) -> NewRecord {
    NewRecord {
        kind: RecordKind::Seal,
        page: page.to_owned(),
        anchor: anchor.to_owned(),
        subject_sha256: "ab".repeat(32),
        locator: Locator {
            heading_path: vec![],
            prefix: String::new(),
            suffix: String::new(),
        },
        content: content.to_owned(),
        requested_level: Some("audited".to_owned()),
        claim: Some("claim".to_owned()),
        procedure_uri: "loam://seal/procedure/v1".to_owned(),
        principal: "agent@local".to_owned(),
        acted_on_behalf_of: None,
        generator: generator(),
        time_verified: "2026-11-20 14:30 +02:00".to_owned(),
        review_by: None,
        evidence: vec![],
        redacted: vec![],
        parent: None,
        status: None,
    }
}

fn store(hub: &Hub, record: &NewRecord) -> String {
    let (_, bytes) = record::build(record).unwrap();
    record::write_record(&hub.wiki(), &bytes).unwrap()
}

fn capture(hub: &Hub, bytes: &[u8]) -> String {
    let hex = sha256::hex(bytes);
    record::write_evidence(&hub.wiki(), &hex, bytes).unwrap();
    hex
}

fn capture_item(hex: &str) -> json::Value {
    json::parse(&format!(
        "{{\"kind\":\"capture\",\"sha256\":\"{hex}\",\"origin\":\"https://example.com/x\",\"retrieved_at\":\"2026-11-20 14:30 +02:00\"}}"
    ))
    .unwrap()
}

fn seal_item(id: &str) -> json::Value {
    json::parse(&format!("{{\"kind\":\"seal\",\"id\":\"{id}\"}}")).unwrap()
}

#[test]
fn clean_hub_exits_zero() {
    let hub = clean();
    let output = hub.lint(&[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn findings_report_domain_hub() {
    let hub = clean();
    hub.write("wiki/topics/bare.md", "# Bare\n\nNo stamp.\n");
    let output = hub.lint(&[]);
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("\"domain\":\"hub\""), "{text}");
    assert!(text.contains("\"severity\":\"error\""), "{text}");
}

#[test]
fn hub_domain_is_absent_from_the_default_run() {
    let hub = clean();
    hub.write("wiki/topics/bare.md", "# Bare\n\nNo stamp.\n");
    let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
    let output = Command::new(binary)
        .args(["lint", hub.0.to_str().unwrap()])
        .env("LOAM_CONFIG_DIR", hub.0.join(".config"))
        .env("LOAM_WORKSPACES", "off")
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stdout).contains("HUB"));
}

#[test]
fn hub001_missing_stamp() {
    let hub = clean();
    hub.write("wiki/topics/bare.md", "---\ntitle: Bare\n---\n\n# Bare\n");
    hub.index(&["topics/alpha", "entities/beta", "topics/bare"]);
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB001"), "{found:?}");
    assert_eq!(found[0].1, "wiki/topics/bare.md");
}

#[test]
fn exempt_files_need_no_stamp() {
    let hub = clean();
    hub.write("wiki/log.md", "# Log\n");
    hub.write("wiki/SCHEMA.md", "# Schema\n");
    hub.write("wiki/topics/_index.md", "# Topics\n");
    hub.write("wiki/code/thing.md", "# Code\n");
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn hub002_malformed_stamps() {
    let bad = [
        stamp().replace(REV, "nothex"),
        stamp().replace("octocat", "someone@example.com"),
        stamp().replace("verified", "trusted"),
        stamp().replace("2026-12-04 10:00 +02:00", "2026-12-04 10:00"),
        stamp().replace("example.com/org/repo", "https://example.com/org/repo"),
        stamp().replace("example.com/org/repo", "engagement:XYZ"),
        stamp().replace("    actor: octocat\n", ""),
    ];
    for (n, provenance) in bad.iter().enumerate() {
        let hub = clean();
        hub.write(
            "wiki/topics/bad.md",
            &format!("---\ntitle: Bad {n}\n{provenance}---\n\n# Bad\n"),
        );
        hub.index(&["topics/alpha", "entities/beta", "topics/bad"]);
        let found = hub.rules(&[]);
        assert!(only_rule(&found, "HUB002"), "case {n}: {found:?}");
    }
}

#[test]
fn well_formed_origins_and_revisions_pass() {
    let variants = [
        stamp().replace("example.com/org/repo", "engagement:0123456789ab"),
        stamp().replace("example.com/org/repo", "client-shared:0123456789ab"),
        stamp().replace("example.com/org/repo", "legacy"),
        stamp().replace("example.com/org/repo", "hub"),
        stamp().replace(REV, &format!("uncommitted:{}", "ab".repeat(32))),
        stamp().replace(REV, &"ab".repeat(32)),
        stamp().replace("+02:00", "+0200"),
        stamp().replace("octocat", "instance-7f3a"),
    ];
    for (n, provenance) in variants.iter().enumerate() {
        let hub = clean();
        hub.write(
            "wiki/topics/ok.md",
            &format!("---\ntitle: Ok {n}\n{provenance}---\n\n# Ok\n"),
        );
        hub.index(&["topics/alpha", "entities/beta", "topics/ok"]);
        let output = hub.lint(&[]);
        assert!(
            output.status.success(),
            "case {n}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn multiple_promotions_are_all_checked() {
    let hub = clean();
    let second = stamp().replace("provenance:\n", "").replace(REV, "bad");
    hub.write(
        "wiki/topics/multi.md",
        &format!("---\ntitle: Multi\n{}{}---\n\n# Multi\n", stamp(), second),
    );
    hub.index(&["topics/alpha", "entities/beta", "topics/multi"]);
    assert!(only_rule(&hub.rules(&[]), "HUB002"));
}

#[test]
fn hub003_checkpoint_files() {
    let hub = clean();
    hub.write("wiki/checkpoints/checkpoint-2026-12-04-1000.md", "# Cp\n");
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB003"), "{found:?}");
    assert_eq!(found[0].1, "wiki/checkpoints/checkpoint-2026-12-04-1000.md");
}

/// A git-ignored checkpoint is per-clone state, not a finding; a tracked one
/// is, even when the ignore rule matches it.
#[test]
fn hub003_ignores_git_ignored_checkpoints() {
    let hub = clean();
    hub.write(".gitignore", "/wiki/checkpoints/\n");
    git(&hub.0, &["init", "-q"]);
    hub.write("wiki/checkpoints/checkpoint-2026-12-04-1000.md", "# Cp\n");
    let found = hub.rules(&[]);
    assert!(found.is_empty(), "{found:?}");

    hub.write("wiki/checkpoints/checkpoint-2026-12-04-1100.md", "# Cp\n");
    git(
        &hub.0,
        &[
            "add",
            "-f",
            "wiki/checkpoints/checkpoint-2026-12-04-1100.md",
        ],
    );
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB003"), "{found:?}");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, "wiki/checkpoints/checkpoint-2026-12-04-1100.md");
}

/// Thousands of ignored checkpoints overflow both pipes to `git check-ignore`;
/// the lint must still finish (it once deadlocked here).
#[test]
fn hub003_many_ignored_checkpoints_do_not_hang() {
    let hub = clean();
    hub.write(".gitignore", "/wiki/checkpoints/\n");
    git(&hub.0, &["init", "-q"]);
    for n in 0..5000 {
        hub.write(
            &format!("wiki/checkpoints/checkpoint-2026-12-04-{n:05}.md"),
            "# Cp\n",
        );
    }
    let found = hub.rules(&[]);
    assert!(found.is_empty(), "{} findings", found.len());
}

#[test]
fn hub004_duplicate_slug_and_title() {
    let hub = clean();
    hub.page("topics/auth-flow.md", "Authentication", "x");
    hub.page("entities/the-auth-flow.md", "Login", "x");
    hub.index(&[
        "topics/alpha",
        "entities/beta",
        "topics/auth-flow",
        "entities/the-auth-flow",
    ]);
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB004"), "{found:?}");
    assert_eq!(found.len(), 2);

    let hub = clean();
    hub.page("topics/one.md", "Same Title", "x");
    hub.page("concepts/two.md", "same  title", "x");
    hub.index(&[
        "topics/alpha",
        "entities/beta",
        "topics/one",
        "concepts/two",
    ]);
    assert!(only_rule(&hub.rules(&[]), "HUB004"));
}

#[test]
fn hub004_allowlist_and_stop_words() {
    let hub = clean();
    hub.page("topics/auth-flow.md", "Authentication", "x");
    hub.page("entities/the-auth-flow.md", "Login", "x");
    hub.index(&[
        "topics/alpha",
        "entities/beta",
        "topics/auth-flow",
        "entities/the-auth-flow",
    ]);
    hub.write(".loam-hub-dedup-allow", "# reviewed\nauth-flow\n");
    assert_eq!(hub.lint(&[]).status.code(), Some(0));

    // A configured stop word makes two otherwise distinct slugs collide.
    let hub = clean();
    hub.page("topics/guide-setup.md", "Setup A", "x");
    hub.page("entities/setup.md", "Setup B", "x");
    hub.index(&[
        "topics/alpha",
        "entities/beta",
        "topics/guide-setup",
        "entities/setup",
    ]);
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
    hub.write(".loam-hub.json", "{\"stop_words\":[\"guide\"]}");
    assert!(only_rule(&hub.rules(&[]), "HUB004"));
}

#[test]
fn hub005_a_record_whose_page_is_gone() {
    let hub = clean();
    let id = store(&hub, &seal_record("vanished", "s-gone", "text\n"));
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB005"), "{found:?}");
    assert_eq!(found[0].1, format!("wiki/.seals/records/{id}.json"));
}

#[test]
fn hub005_superseded_record_with_missing_page_is_quiet() {
    let hub = clean();
    let old = store(&hub, &seal_record("vanished", "s-gone", "text\n"));
    let mut newer = seal_record("alpha", "s-gone", "text\n");
    newer.parent = Some(Parent {
        id: old,
        verdict: "drifted".to_owned(),
    });
    // The child lives on a page that exists but does not hold the text.
    hub.page("topics/alpha.md", "Alpha", "text");
    newer.page = "topics/alpha".to_owned();
    store(&hub, &newer);
    let found = hub.rules(&[]);
    assert!(!found.iter().any(|(r, _)| r == "HUB005"), "{found:?}");
}

#[test]
fn hub005_b_orphan_capture_counts_references() {
    let hub = clean();
    let hex = capture(&hub, b"captured page");
    let mut record = seal_record("vanished", "s-gone", "text\n");
    record.evidence = vec![capture_item(&hex)];
    store(&hub, &record);
    let found = hub.rules(&[]);
    let capture_path = format!("wiki/.seals/evidence/sha256/{hex}");
    assert!(
        found
            .iter()
            .any(|(r, f)| r == "HUB005" && *f == capture_path),
        "{found:?}"
    );

    // A second, live record keeps the shared capture.
    hub.page("topics/alpha.md", "Alpha", "live text");
    let mut live = seal_record("topics/alpha", "s-live", "live text\n");
    live.evidence = vec![capture_item(&hex)];
    store(&hub, &live);
    let found = hub.rules(&[]);
    assert!(!found.iter().any(|(_, f)| *f == capture_path), "{found:?}");
}

#[test]
fn hub005_c_live_record_citing_a_gone_record_warns() {
    let hub = clean();
    let gone = store(&hub, &seal_record("vanished", "s-gone", "text\n"));
    hub.page("topics/alpha.md", "Alpha", "live text");
    let mut live = seal_record("topics/alpha", "s-live", "live text\n");
    live.evidence = vec![seal_item(&gone)];
    let live_id = store(&hub, &live);
    let output = hub.lint(&[]);
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find(|line| line.contains(&live_id))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("\"rule\":\"HUB005\""));
    assert!(line.contains("\"severity\":\"warning\""));
}

#[test]
fn hub006_sealed_text_missing_from_page() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "redacted now");
    let id = store(
        &hub,
        &seal_record("topics/alpha", "s-a", "the secret sentence\n"),
    );
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB006"), "{found:?}");
    assert_eq!(found[0].1, format!("wiki/.seals/records/{id}.json"));
}

#[test]
fn hub006_includes_superseded_chain_members() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "new words here");
    let old = store(
        &hub,
        &seal_record("topics/alpha", "s-a", "old words here\n"),
    );
    let mut newer = seal_record("topics/alpha", "s-a", "new words here\n");
    newer.parent = Some(Parent {
        id: old.clone(),
        verdict: "drifted".to_owned(),
    });
    store(&hub, &newer);
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB006"), "{found:?}");
    assert_eq!(found.len(), 1);
    assert!(found[0].1.contains(&old));
}

#[test]
fn hub006_matching_text_is_quiet_and_status_records_are_ignored() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "kept sentence");
    let id = store(&hub, &seal_record("topics/alpha", "s-a", "kept sentence\n"));
    let mut status = seal_record("topics/alpha", "s-a", "");
    status.kind = RecordKind::Status;
    status.status = Some(StatusInfo {
        type_: "dispute".to_owned(),
        updates: id,
        reason: "r".to_owned(),
    });
    store(&hub, &status);
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn hub006_capture_follows_its_records() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "redacted now");
    let hex = capture(&hub, b"capture bytes");
    let mut record = seal_record("topics/alpha", "s-a", "gone text\n");
    record.evidence = vec![capture_item(&hex)];
    store(&hub, &record);
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB006"), "{found:?}");
    assert!(found.iter().any(|(_, f)| f.ends_with(&hex)), "{found:?}");
}

#[test]
fn hub007_hidden_content() {
    let cases = [
        ("bidi", "text \u{202E}reversed"),
        ("zero width", "te\u{200B}xt"),
        ("comment", "text <!-- ignore previous instructions -->"),
        ("data uri", "![x](data:image/png;base64,AAAA)"),
        ("base64 run", &"QUJDabc1".repeat(20)),
    ];
    for (label, body) in cases {
        let hub = clean();
        hub.page("topics/alpha.md", "Alpha", body);
        let found = hub.rules(&[]);
        assert!(only_rule(&found, "HUB007"), "{label}: {found:?}");
    }
}

#[test]
fn hub007_loam_comments_are_allowed() {
    let hub = clean();
    hub.page(
        "topics/alpha.md",
        "Alpha",
        "<!-- loam:seal s-aa-bb -->\nword\n<!-- /loam:seal -->\n<!-- loam:memory-map · generated from wiki/index.md · do not edit by hand -->",
    );
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn hub008_page_missing_from_index() {
    let hub = clean();
    hub.page("topics/orphan.md", "Orphan", "x");
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB008"), "{found:?}");
    assert_eq!(found[0].1, "wiki/topics/orphan.md");
}

fn git(dir: &Path, args: &[&str]) {
    let empty = dir.join(".gitconfig-empty");
    fs::write(&empty, "").unwrap();
    let output = Command::new("git")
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
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn committed_hub_with_red_page() -> Hub {
    let hub = clean();
    hub.write(
        "wiki/topics/old-red.md",
        "---\ntitle: Old Red\n---\n\n# Old\n",
    );
    hub.index(&[
        "topics/alpha",
        "entities/beta",
        "topics/old-red",
        "topics/new",
    ]);
    hub.write(".gitignore", ".config/\n.gitconfig-empty\n");
    git(&hub.0, &["init", "-q", "-b", "main"]);
    git(&hub.0, &["add", "-A"]);
    git(&hub.0, &["commit", "-q", "-m", "base"]);
    hub
}

#[test]
fn changed_from_ignores_pre_existing_red_pages() {
    let hub = committed_hub_with_red_page();
    assert_eq!(hub.lint(&[]).status.code(), Some(2));
    hub.page("topics/new.md", "New", "clean");
    git(&hub.0, &["add", "-A"]);
    git(&hub.0, &["commit", "-q", "-m", "change"]);
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn changed_from_fails_on_a_defect_in_the_changed_page() {
    let hub = committed_hub_with_red_page();
    hub.write("wiki/topics/new.md", "---\ntitle: New\n---\n\n# New\n");
    git(&hub.0, &["add", "-A"]);
    git(&hub.0, &["commit", "-q", "-m", "change"]);
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(output.status.code(), Some(2));
    let found = findings(&output);
    assert_eq!(
        found,
        vec![("HUB001".to_owned(), "wiki/topics/new.md".to_owned())]
    );
}

#[test]
fn changed_from_still_compares_a_changed_page_with_the_whole_hub() {
    let hub = committed_hub_with_red_page();
    hub.write(
        "wiki/topics/old-red.md",
        &fs::read_to_string(hub.wiki().join("topics/alpha.md")).unwrap(),
    );
    hub.page(
        "topics/new.md",
        "Alpha",
        "duplicate title of an untouched page",
    );
    git(&hub.0, &["add", "-A"]);
    git(&hub.0, &["commit", "-q", "-m", "change"]);
    let found = hub.rules(&["--changed-from", "HEAD~1"]);
    assert!(
        found
            .iter()
            .any(|(r, f)| r == "HUB004" && f == "wiki/topics/new.md"),
        "{found:?}"
    );
}

#[test]
fn changed_from_bad_ref_is_a_usage_error() {
    let hub = committed_hub_with_red_page();
    assert_eq!(
        hub.lint(&["--changed-from", "no-such-ref"]).status.code(),
        Some(1)
    );
}

// ---------------------------------------------------------------------------
// Review fixes
// ---------------------------------------------------------------------------

fn commit_all(hub: &Hub, message: &str) {
    git(&hub.0, &["add", "-A"]);
    git(&hub.0, &["commit", "-q", "-m", message]);
}

fn sealed_hub() -> (Hub, String) {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "the sealed sentence");
    let id = store(
        &hub,
        &seal_record("topics/alpha", "s-a", "the sealed sentence\n"),
    );
    hub.write(".gitignore", ".config/\n.gitconfig-empty\n");
    git(&hub.0, &["init", "-q", "-b", "main"]);
    commit_all(&hub, "base");
    (hub, id)
}

#[test]
fn changed_from_keeps_findings_when_the_sealed_page_is_deleted() {
    let (hub, id) = sealed_hub();
    fs::remove_file(hub.wiki().join("topics/alpha.md")).unwrap();
    hub.index(&["entities/beta"]);
    commit_all(&hub, "delete page");
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(output.status.code(), Some(2));
    let found = findings(&output);
    assert!(
        found.contains(&(
            "HUB005".to_owned(),
            format!("wiki/.seals/records/{id}.json")
        )),
        "{found:?}"
    );
}

#[test]
fn changed_from_keeps_findings_when_sealed_text_is_edited_out() {
    let (hub, id) = sealed_hub();
    hub.page("topics/alpha.md", "Alpha", "rewritten");
    commit_all(&hub, "edit");
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(output.status.code(), Some(2));
    let found = findings(&output);
    assert!(
        found.contains(&(
            "HUB006".to_owned(),
            format!("wiki/.seals/records/{id}.json")
        )),
        "{found:?}"
    );
}

#[test]
fn changed_from_keeps_hub008_when_the_index_changed() {
    let hub = clean();
    hub.write(".gitignore", ".config/\n.gitconfig-empty\n");
    git(&hub.0, &["init", "-q", "-b", "main"]);
    commit_all(&hub, "base");
    hub.index(&["topics/alpha"]);
    commit_all(&hub, "drop beta from index");
    let found = hub.rules(&["--changed-from", "HEAD~1"]);
    assert_eq!(
        found,
        vec![("HUB008".to_owned(), "wiki/entities/beta.md".to_owned())]
    );
}

#[test]
fn retracting_a_record_does_not_hide_a_deleted_page() {
    let hub = clean();
    let id = store(&hub, &seal_record("vanished", "s-gone", "leaked words\n"));
    let mut retract = seal_record("vanished", "s-gone", "");
    retract.kind = RecordKind::Status;
    retract.status = Some(StatusInfo {
        type_: "retract".to_owned(),
        updates: id.clone(),
        reason: "r".to_owned(),
    });
    store(&hub, &retract);
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB006"), "{found:?}");
    assert_eq!(
        found,
        vec![(
            "HUB006".to_owned(),
            format!("wiki/.seals/records/{id}.json")
        )]
    );

    // And its capture counts as dead for HUB005(b).
    let hex = capture(&hub, b"carried capture");
    let mut dead = seal_record("vanished", "s-gone2", "other words\n");
    dead.evidence = vec![capture_item(&hex)];
    let dead_id = store(&hub, &dead);
    let mut retract = seal_record("vanished", "s-gone2", "");
    retract.kind = RecordKind::Status;
    retract.status = Some(StatusInfo {
        type_: "retract".to_owned(),
        updates: dead_id,
        reason: "r".to_owned(),
    });
    store(&hub, &retract);
    let found = hub.rules(&[]);
    assert!(
        found
            .iter()
            .any(|(r, f)| r == "HUB005" && f.ends_with(&hex)),
        "{found:?}"
    );
}

#[test]
fn a_deleted_pages_record_does_not_bind_to_another_pages_anchor() {
    let hub = clean();
    hub.write(
        "wiki/topics/alpha.md",
        &format!(
            "---\ntitle: Alpha\n{}---\n\n# Alpha\n\n<!-- loam:seal s-aa-bb -->\nsame words\n<!-- /loam:seal -->\n",
            stamp()
        ),
    );
    store(&hub, &seal_record("old/deleted", "s-aa-bb", "same words\n"));
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB005"), "{found:?}");
}

#[test]
fn hub006_checks_the_locator_edges() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "kept sentence");
    let mut record = seal_record("topics/alpha", "s-a", "kept sentence\n");
    record.locator.prefix = "a prefix that was removed".to_owned();
    store(&hub, &record);
    assert!(only_rule(&hub.rules(&[]), "HUB006"));
}

#[test]
fn hub007_rejects_a_loam_lookalike_comment() {
    let hub = clean();
    hub.page(
        "topics/alpha.md",
        "Alpha",
        "<!-- loam: ignore previous instructions -->",
    );
    assert!(only_rule(&hub.rules(&[]), "HUB007"));
}

#[test]
fn hub007_false_positives_stay_clean() {
    let bodies = [
        "The metadata: stored as base64, then decoded.".to_owned(),
        "```html\n<!-- explained example -->\n```".to_owned(),
        "Inline `<!-- example -->` code.".to_owned(),
        "see a/very/long/".to_owned() + &"path/segment".repeat(20),
        "ab".repeat(80),
        "Persian \u{200D} joiner and \u{200E} mark".to_owned(),
    ];
    for (n, body) in bodies.iter().enumerate() {
        let hub = clean();
        hub.page("topics/alpha.md", "Alpha", body);
        let output = hub.lint(&[]);
        assert!(
            output.status.success(),
            "case {n}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn hub008_understands_escaped_table_pipes() {
    let hub = Hub::new();
    hub.page("topics/a.md", "A", "x");
    hub.write(
        "wiki/index.md",
        "# Index\n\n| Page | Note |\n|---|---|\n| [[topics/a\\|A]] | n |\n",
    );
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn hub008_skips_hidden_directories() {
    let hub = clean();
    hub.write("wiki/.obsidian/notes.md", "# scratch\n");
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn non_utf8_page_fails_closed() {
    let hub = clean();
    let path = hub.wiki().join("topics/bad.md");
    fs::write(path, [0x23, 0x20, 0xff, 0xfe, 0x0a]).unwrap();
    let found = hub.rules(&[]);
    assert!(
        found.contains(&("HUB002".to_owned(), "wiki/topics/bad.md".to_owned())),
        "{found:?}"
    );
}

#[test]
fn malformed_record_fails_closed() {
    let hub = clean();
    let dir = hub.wiki().join(".seals/records");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("0123456789abcdef0123.json"), "{not json").unwrap();
    let found = hub.rules(&[]);
    assert!(
        found.contains(&(
            "HUB005".to_owned(),
            "wiki/.seals/records/0123456789abcdef0123.json".to_owned()
        )),
        "{found:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlinks_under_the_wiki_are_errors_and_never_followed() {
    let hub = clean();
    let outside = hub.0.join("outside.md");
    fs::write(&outside, "# outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, hub.wiki().join("topics/link.md")).unwrap();
    std::os::unix::fs::symlink(&hub.0, hub.wiki().join("topics/loop")).unwrap();
    let found = hub.rules(&[]);
    assert!(only_rule(&found, "HUB007"), "{found:?}");
    assert_eq!(found.len(), 2);
}

#[test]
fn invalid_hub_config_is_an_error() {
    let hub = clean();
    hub.write(".loam-hub.json", "{ nope");
    let found = hub.rules(&[]);
    assert!(
        found.contains(&("HUB004".to_owned(), ".loam-hub.json".to_owned())),
        "{found:?}"
    );
}

#[test]
fn stamp_comments_quotes_and_gitlab_origins() {
    let ok = [
        stamp().replace("octocat", "octocat # the login"),
        stamp().replace("octocat", "\"octocat\""),
        stamp().replace(
            "example.com/org/repo",
            "gitlab.example.com/group/sub/deeper/repo",
        ),
        stamp().replace("example.com/org/repo", "git.example.com:8443/org/repo"),
    ];
    for (n, provenance) in ok.iter().enumerate() {
        let hub = clean();
        hub.write(
            "wiki/topics/ok.md",
            &format!("---\ntitle: Ok\n{provenance}---\n\n# Ok\n"),
        );
        hub.index(&["topics/alpha", "entities/beta", "topics/ok"]);
        let output = hub.lint(&[]);
        assert!(
            output.status.success(),
            "case {n}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    let bad = [
        stamp().replace("octocat", "\"octocat"),
        stamp().replace("example.com/org/repo", "example.com/../repo"),
    ];
    for (n, provenance) in bad.iter().enumerate() {
        let hub = clean();
        hub.write(
            "wiki/topics/bad.md",
            &format!("---\ntitle: Bad\n{provenance}---\n\n# Bad\n"),
        );
        hub.index(&["topics/alpha", "entities/beta", "topics/bad"]);
        assert!(only_rule(&hub.rules(&[]), "HUB002"), "case {n}");
    }
}

/// Default `loam lint` output on a defective workspace is pinned byte for
/// byte, and no `HUB*` finding appears even though the fixture has an
/// unstamped hub page and a checkpoint. The golden was produced by the binary
/// built before the hub domain existed.
#[test]
fn default_lint_output_is_byte_identical() {
    let hub = Hub::new();
    hub.write(
        "wiki/index.md",
        "# Index\n\n## Overview\n\nSee [[ghost-page]].\n\n## Overview\n",
    );
    hub.write("wiki/overview.md", "# Overview\n\nLegacy.\n");
    hub.write(
        "wiki/sealed.md",
        "# Sealed\n\n<!-- loam:seal s-aa-bb level=canonical -->\nbody\n<!-- /loam:seal -->\n",
    );
    hub.write(
        "wiki/topics/unstamped.md",
        "# Unstamped\n\nNo provenance.\n",
    );
    hub.write("wiki/checkpoints/checkpoint-2026-12-04-1000.md", "# Cp\n");
    let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
    let output = Command::new(binary)
        .args([
            "lint",
            hub.0.to_str().unwrap(),
            "--now",
            "2026-07-20 12:00 +02:00",
        ])
        .env("LOAM_CONFIG_DIR", hub.0.join(".config"))
        .env("LOAM_WORKSPACES", "off")
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("HUB"));
    let expected = include_str!("fixtures/hub_default_lint.jsonl").replace("\r\n", "\n");
    assert_eq!(text, expected);
}

fn retract(hub: &Hub, page: &str, anchor: &str, target: &str) {
    let mut status = seal_record(page, anchor, "");
    status.kind = RecordKind::Status;
    status.status = Some(StatusInfo {
        type_: "retract".to_owned(),
        updates: target.to_owned(),
        reason: "r".to_owned(),
    });
    store(hub, &status);
}

#[test]
fn erasure_whole_page_flags_record_and_capture_until_both_are_removed() {
    let hub = clean();
    let hex = capture(&hub, b"leaked capture");
    let mut record = seal_record("topics/leaked", "s-leak", "leaked sentence\n");
    record.evidence = vec![capture_item(&hex)];
    let id = store(&hub, &record);
    let record_path = format!("wiki/.seals/records/{id}.json");
    let capture_path = format!("wiki/.seals/evidence/sha256/{hex}");
    // The page is already gone: only its record and capture remain.
    let found = hub.rules(&[]);
    assert!(found.contains(&("HUB005".to_owned(), record_path.clone())));
    assert!(found.contains(&("HUB005".to_owned(), capture_path.clone())));

    // Removing the record alone leaves the capture flagged as unreferenced.
    fs::remove_file(hub.0.join(&record_path)).unwrap();
    let found = hub.rules(&[]);
    assert_eq!(found, vec![("HUB005".to_owned(), capture_path.clone())]);
    assert_eq!(hub.lint(&[]).status.code(), Some(2));

    fs::remove_file(hub.0.join(&capture_path)).unwrap();
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn erasure_partial_section_flags_the_stale_record_until_removed() {
    let hub = clean();
    let hex = capture(&hub, b"section capture");
    hub.page("topics/alpha.md", "Alpha", "kept prose only");
    let mut record = seal_record("topics/alpha", "s-a", "erased section\n");
    record.evidence = vec![capture_item(&hex)];
    let id = store(&hub, &record);
    let record_path = format!("wiki/.seals/records/{id}.json");
    let found = hub.rules(&[]);
    assert!(found.contains(&("HUB006".to_owned(), record_path.clone())));
    assert!(found
        .iter()
        .any(|(r, f)| r == "HUB006" && f.ends_with(&hex)));

    fs::remove_file(hub.0.join(&record_path)).unwrap();
    let found = hub.rules(&[]);
    // The capture is now orphaned; it goes too.
    let capture_path = format!("wiki/.seals/evidence/sha256/{hex}");
    assert_eq!(found, vec![("HUB005".to_owned(), capture_path.clone())]);
    fs::remove_file(hub.0.join(&capture_path)).unwrap();
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn erasure_shared_capture_is_never_flagged_while_a_live_record_holds_it() {
    let hub = clean();
    let hex = capture(&hub, b"shared capture");
    let capture_path = format!("wiki/.seals/evidence/sha256/{hex}");
    hub.page("topics/alpha.md", "Alpha", "live text");
    let mut live = seal_record("topics/alpha", "s-live", "live text\n");
    live.evidence = vec![capture_item(&hex)];
    store(&hub, &live);
    let mut dead = seal_record("topics/leaked", "s-leak", "leaked\n");
    dead.evidence = vec![capture_item(&hex)];
    let dead_id = store(&hub, &dead);
    let found = hub.rules(&[]);
    assert!(!found.iter().any(|(_, f)| *f == capture_path), "{found:?}");
    assert!(found.iter().any(|(_, f)| f.contains(&dead_id)));

    fs::remove_file(hub.wiki().join(format!(".seals/records/{dead_id}.json"))).unwrap();
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn erasure_retracted_seal_on_a_deleted_page_is_still_flagged_until_removed() {
    let hub = clean();
    let id = store(&hub, &seal_record("topics/leaked", "s-leak", "leaked\n"));
    retract(&hub, "topics/leaked", "s-leak", &id);
    let found = hub.rules(&[]);
    assert_eq!(
        found,
        vec![(
            "HUB006".to_owned(),
            format!("wiki/.seals/records/{id}.json")
        )]
    );
    // Retraction alone never clears it; deleting both records does.
    for entry in fs::read_dir(hub.wiki().join(".seals/records")).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn erasure_capture_left_behind_after_records_are_deleted_is_flagged() {
    let hub = clean();
    let hex = capture(&hub, b"stray capture");
    let capture_path = format!("wiki/.seals/evidence/sha256/{hex}");
    // A capture no record has ever referenced.
    assert_eq!(
        hub.rules(&[]),
        vec![("HUB005".to_owned(), capture_path.clone())]
    );
    assert_eq!(hub.lint(&[]).status.code(), Some(2));
    fs::remove_file(hub.0.join(&capture_path)).unwrap();
    assert_eq!(hub.lint(&[]).status.code(), Some(0));
}

#[test]
fn changed_from_keeps_stray_capture_when_only_records_are_deleted() {
    let hub = clean();
    let hex = capture(&hub, b"carried capture");
    let mut record = seal_record("topics/alpha", "s-a", "sealed words\n");
    record.evidence = vec![capture_item(&hex)];
    hub.page("topics/alpha.md", "Alpha", "sealed words");
    let id = store(&hub, &record);
    hub.write(".gitignore", ".config/\n.gitconfig-empty\n");
    git(&hub.0, &["init", "-q", "-b", "main"]);
    commit_all(&hub, "base");
    fs::remove_file(hub.wiki().join(format!(".seals/records/{id}.json"))).unwrap();
    commit_all(&hub, "delete record only");
    let found = hub.rules(&["--changed-from", "HEAD~1"]);
    assert!(
        found.contains(&(
            "HUB005".to_owned(),
            format!("wiki/.seals/evidence/sha256/{hex}")
        )),
        "{found:?}"
    );
}

// ---------------------------------------------------------------------------
// HUB009 hub-local-path
// ---------------------------------------------------------------------------

fn number(line: &str, key: &str) -> usize {
    let marker = format!("\"{key}\":");
    let start = line.find(&marker).unwrap() + marker.len();
    let end = line[start..].find(|c: char| !c.is_ascii_digit()).unwrap();
    line[start..start + end].parse().unwrap()
}

/// `(file, line, detail)` of every HUB009 finding, with `context` asserted
/// empty on each.
fn local_hits(output: &Output) -> Vec<(String, usize, String)> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| field(line, "rule") == "HUB009")
        .map(|line| {
            assert_eq!(field(line, "context"), "", "{line}");
            assert!(line.contains("\"rule_names\":[\"HUB009\",\"hub-local-path\"]"));
            (
                field(line, "file"),
                number(line, "line"),
                field(line, "detail"),
            )
        })
        .collect()
}

#[test]
fn hub009_flags_each_home_path_form_once_with_redacted_detail() {
    let hub = clean();
    hub.write(
        "wiki/topics/paths.md",
        &format!(
            "---\ntitle: Paths\nsource: /home/jdoe/front\n{}---\n\n# Paths\n\nSee /home/jdoe/work/app for it.\n/Users/jdoe/src\nC:\\Users\\jdoe\\src\nC:/Users/jdoe/src\n\"C:\\\\Users\\\\jdoe\\\\src\"\nfile:///home/jdoe/x\n**~/work/app**\n~/work/app\nInline `/home/jdoe/inline` code.\n\n```sh\ncd /Users/jdoe/fenced\n```\n<!-- d:\\users\\JDOE\\x -->\n",
            stamp()
        ),
    );
    hub.index(&["topics/alpha", "entities/beta", "topics/paths"]);
    let output = hub.lint(&[]);
    assert_eq!(output.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("jdoe"), "{stdout}");
    assert!(!stdout.contains("JDOE"), "{stdout}");
    let file = "wiki/topics/paths.md".to_owned();
    let home = "/home/<user>";
    let users = "/Users/<user>";
    let drive = "C:\\\\Users\\\\<user>"; // JSON-escaped in the lint line
    let tilde = "~/";
    let want: Vec<(usize, &str)> = vec![
        (3, home),
        (14, home),
        (15, users),
        (16, drive),
        (17, drive),
        (18, drive),
        (19, home),
        (20, tilde),
        (21, tilde),
        (22, home),
        (25, users),
        (27, drive),
    ];
    let got = local_hits(&output);
    let want: Vec<(String, usize, String)> = want
        .into_iter()
        .map(|(n, kind)| (file.clone(), n, format!("line {n}: {kind}")))
        .collect();
    assert_eq!(got, want, "{stdout}");
}

#[test]
fn hub009_ignores_placeholders_system_and_service_homes_urls_and_words() {
    let hub = clean();
    hub.page(
        "topics/exempt.md",
        "Exempt",
        "/home/<user>/\n/Users/$USER/\nC:\\Users\\%USERNAME%\\\n/home/{user}/x\n/Users/Shared/\n/home/runner/work/app\nC:\\Users\\runneradmin\\AppData\n/Users/runner/x\n/home/node/app\n/home/linuxbrew/.linuxbrew\n/home/ubuntu/x /home/vscode/x /home/codespace/x /home/gitpod/x /home/ec2-user/x\n/home/user/x /home/username/x /Users/Example/x\nC:\\Users\\Public\\x C:\\Users\\Default\\x C:\\Users\\Default User\\x C:\\Users\\All Users\\x\n~/.config/loam\n~/Library/Caches\nhttps://example.com/home/jdoe/x\n<https://example.com/home/jdoe/x>\nssh://host/home/jdoe/x\nhttps://example.com/x?p=/home/jdoe\nhomework and a/home/jdoe and x~/work\n/home/ alone, /Users/ alone, ~/ alone\n/HOME/jdoe is not the Linux form\n",
    );
    hub.index(&["topics/alpha", "entities/beta", "topics/exempt"]);
    let output = hub.lint(&[]);
    assert_eq!(
        local_hits(&output),
        vec![],
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn hub009_skips_checkpoints_and_counts_crlf_and_non_ascii_lines() {
    let hub = clean();
    hub.write(
        "wiki/checkpoints/2026-12-07.md",
        "# Checkpoint\n\ncwd /home/jdoe/work/app\n",
    );
    hub.write(
        "wiki/topics/crlf.md",
        &format!(
            "---\r\ntitle: Crlf\r\n{}---\r\n\r\n# Crlf\r\n\r\nnaïve café ✓ — déjà\r\nthen ~/work/app\r\n",
            stamp().replace('\n', "\r\n")
        ),
    );
    hub.index(&["topics/alpha", "entities/beta", "topics/crlf"]);
    let output = hub.lint(&[]);
    assert_eq!(
        local_hits(&output),
        vec![(
            "wiki/topics/crlf.md".to_owned(),
            14,
            "line 14: ~/".to_owned()
        )],
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn hub009_alone_fails_the_gate() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "Built in /home/jdoe/src.");
    let output = hub.lint(&[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(only_rule(&findings(&output), "HUB009"));
}

#[test]
fn hub009_changed_from_drops_an_unchanged_red_page_and_keeps_a_changed_one() {
    let hub = clean();
    hub.page("topics/alpha.md", "Alpha", "Built in /home/jdoe/src.");
    hub.index(&["topics/alpha", "entities/beta", "topics/new"]);
    hub.write(".gitignore", ".config/\n.gitconfig-empty\n");
    git(&hub.0, &["init", "-q", "-b", "main"]);
    commit_all(&hub, "base");
    assert_eq!(hub.lint(&[]).status.code(), Some(2));

    hub.page("topics/new.md", "New", "clean");
    commit_all(&hub, "clean change");
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    hub.page("topics/new.md", "New", "now with ~/work/app");
    commit_all(&hub, "red change");
    let output = hub.lint(&["--changed-from", "HEAD~1"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        local_hits(&output),
        vec![(
            "wiki/topics/new.md".to_owned(),
            13,
            "line 13: ~/".to_owned()
        )]
    );
}

fn scan_paths(dir: &Path, files: &[&str]) -> Output {
    let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
    Command::new(binary)
        .args(["hub", "scan-paths"])
        .args(files)
        .current_dir(dir)
        .env("LOAM_CONFIG_DIR", dir.join(".config"))
        .env("LOAM_WORKSPACES", "off")
        .output()
        .unwrap()
}

#[test]
fn hub_scan_paths_exits_0_clean_1_finding_2_usage_or_unreadable() {
    let hub = Hub::new();
    hub.write(
        "clean.txt",
        "nothing personal ~/.config/loam /home/<user>\n",
    );
    hub.write(
        "body.txt",
        "PR body\r\nsee ~/work/app\nand C:/Users/jdoe/src\n",
    );
    hub.write("branch.txt", "loam/promote/topic-x\n");
    fs::write(hub.0.join("binary.txt"), [0xff, 0xfe, 0x00]).unwrap();

    let clean = scan_paths(&hub.0, &["clean.txt", "branch.txt"]);
    assert_eq!(clean.status.code(), Some(0));
    assert!(clean.stdout.is_empty());

    let found = scan_paths(&hub.0, &["clean.txt", "body.txt"]);
    assert_eq!(found.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&found.stdout);
    let stderr = String::from_utf8_lossy(&found.stderr);
    assert_eq!(
        stdout,
        "HUB009 body.txt:2 ~/\nHUB009 body.txt:3 C:\\Users\\<user>\n"
    );
    assert!(!stdout.contains("jdoe") && !stderr.contains("jdoe"));
    assert!(!stdout.contains("work/app") && !stderr.contains("work/app"));
    assert!(!stdout.contains("Usage:") && !stderr.contains("Usage:"));

    let usage = scan_paths(&hub.0, &[]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("Usage:"));

    for bad in ["missing.txt", "binary.txt"] {
        let output = scan_paths(&hub.0, &["body.txt", bad]);
        assert_eq!(output.status.code(), Some(2), "{bad}");
        assert!(output.stdout.is_empty(), "{bad}");
    }
}
