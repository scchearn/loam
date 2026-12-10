use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn temporary_workspace() -> std::path::PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("loam-state-{nonce}-{serial}"));
    fs::create_dir(&path).expect("temporary workspace should be created");
    path
}

/// A `loam state` invocation with every hcom detection site neutralised: no
/// launcher env marker, no PATH, and a HOME that holds no `.local/bin`. Without
/// this the probe would answer from the *developer's* machine and the pinned
/// aggregates would flip depending on who ran the suite.
fn state_command(workspace: &std::path::Path) -> Command {
    let binary = std::env::var("CARGO_BIN_EXE_loam").expect("cargo should provide the loam binary");
    let mut command = Command::new(binary);
    command
        .args(["state", "--fast", workspace.to_str().unwrap()])
        .env_remove("HCOM_TOOL")
        .env_remove("HCOM_INSTALL_DIR")
        .env("PATH", "")
        .env("HOME", workspace)
        .env("USERPROFILE", workspace)
        .env("LOAM_CONFIG_DIR", workspace.join(".loam-config"))
        .env("LOAM_WORKSPACES", "off");
    command
}

fn plan_with(criteria: &str) -> String {
    format!(
        "---\nstatus: in-progress\n---\n\n## Acceptance criteria\n\n{criteria}\n\n## Tasks\n\n### T1\n\n- **Status:** [x]\n"
    )
}

fn state_hints(plan: &str) -> String {
    let workspace = temporary_workspace();
    // Without a resolvable wiki root `aggregate` short-circuits to minimal
    // state and no workflow hint is reached at all.
    fs::create_dir(workspace.join("wiki")).expect("wiki directory should be created");
    fs::write(workspace.join("wiki/index.md"), "# Index\n").expect("index should be written");
    fs::create_dir(workspace.join("plans")).expect("plans directory should be created");
    fs::write(workspace.join("plans/demo.md"), plan).expect("plan should be written");
    let binary = std::env::var("CARGO_BIN_EXE_loam").expect("cargo should provide the loam binary");
    let output = Command::new(binary)
        .args(["state", "--fast", workspace.to_str().unwrap()])
        .output()
        .expect("loam should run");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");
    String::from_utf8(output.stdout).expect("state output should be UTF-8")
}

#[test]
fn a_wiki_without_an_agents_md_memory_map_surfaces_a_guidance_hint() {
    // state_hints writes a wiki but no AGENTS.md, so the guidance lint's
    // GDN001 must reach the session-start signals as a maintenance hint.
    let stdout = state_hints(&plan_with("- [ ] pending."));
    assert!(
        stdout.contains(r#""kind":"guidance_map_missing","group":"maintenance","severity":"info","message":"AGENTS.md has no loam memory map; regenerate it so agents learn the wiki exists.","command":"/loam::linting-memory","evidence":{"finding":"`AGENTS.md` does not exist"}"#),
        "expected guidance_map_missing hint, got {stdout}"
    );
}

#[test]
fn plan_with_complete_tasks_and_open_criteria_is_reconcilable() {
    // [>] and the unrecognized [~] count as open; [-] counts as resolved.
    let stdout = state_hints(&plan_with(
        "- [x] met. Evidence: tests.\n- [-] superseded.\n- [ ] pending.\n- [>] needs re-check.\n- [~] unrecognized.",
    ));
    assert!(
        stdout.contains(r#""kind":"plan_reconcilable""#),
        "expected reconcilable hint, got {stdout}"
    );
    assert!(
        stdout.contains(r#""kind":"plan_reconcilable","group":"workflow","severity":"info","message":"Every task is complete but acceptance criteria are unresolved.","command":"/loam::amending-plan","evidence":{"plans":["plans/demo.md"]}"#),
        "unexpected hint shape in {stdout}"
    );
}

#[test]
fn many_reconcilable_plans_collapse_into_one_hint() {
    let workspace = temporary_workspace();
    fs::create_dir(workspace.join("wiki")).expect("wiki directory should be created");
    fs::write(workspace.join("wiki/index.md"), "# Index\n").expect("index should be written");
    fs::create_dir(workspace.join("plans")).expect("plans directory should be created");
    for name in ["alpha.md", "beta.md", "gamma.md"] {
        fs::write(
            workspace.join("plans").join(name),
            plan_with("- [ ] pending."),
        )
        .expect("plan should be written");
    }
    let binary = std::env::var("CARGO_BIN_EXE_loam").expect("cargo should provide the loam binary");
    let output = Command::new(binary)
        .args(["state", "--fast", workspace.to_str().unwrap()])
        .output()
        .expect("loam should run");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");

    assert_eq!(
        stdout.matches("plan_reconcilable").count(),
        1,
        "three drifting plans must produce one hint, got {stdout}"
    );
    assert!(
        stdout.contains(r#""plans":["plans/alpha.md","plans/beta.md","plans/gamma.md"]"#),
        "every affected plan must be listed, got {stdout}"
    );
}

#[test]
fn plan_with_all_criteria_resolved_is_not_reconcilable() {
    let stdout = state_hints(&plan_with("- [x] met. Evidence: tests.\n- [-] superseded."));
    assert!(
        !stdout.contains("plan_reconcilable"),
        "resolved plan should emit no hint, got {stdout}"
    );
}

#[test]
fn plan_with_pending_tasks_is_not_reconcilable() {
    let plan = plan_with("- [ ] pending.").replace("- **Status:** [x]", "- **Status:** [ ]");
    let stdout = state_hints(&plan);
    assert!(
        !stdout.contains("plan_reconcilable"),
        "unfinished plan should emit no hint, got {stdout}"
    );
}

#[test]
fn state_fast_without_wiki_returns_minimal_fallback() {
    let workspace = temporary_workspace();
    let output = state_command(&workspace).output().expect("loam should run");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(
        output.status.success(),
        "loam failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The runtime self-reports its compiled version as the first key (T1); derive
    // it from the crate version rather than hard-coding, so a bump stays green.
    let body = r#"{"wiki_root":"","exists":false,"qmd_ready":false,"hcom_ready":false,"latest_checkpoint":null,"recent_checkpoints":[],"checkpoint_count":0,"git_status":null,"drift_count":null,"seals":null,"hints":[{"kind":"memory_missing","group":"maintenance","severity":"info","message":"No memory substrate found; scaffold a wiki to begin.","command":"/loam::scaffolding-wiki <goal>","evidence":{}}]}"#;
    let expected = format!(
        "{{\"version\":\"{}\",{}",
        env!("CARGO_PKG_VERSION"),
        &body[1..]
    );
    assert_eq!(
        String::from_utf8(output.stdout)
            .expect("state output should be UTF-8")
            .trim(),
        expected
    );
}

#[test]
fn full_state_pending_hint_uses_stable_content_identity() {
    let workspace = temporary_workspace();
    fs::create_dir_all(workspace.join("src")).expect("src should be created");
    fs::create_dir_all(workspace.join("wiki/code")).expect("code graph should be created");
    fs::write(workspace.join("wiki/index.md"), "# Index\n").expect("index should be written");
    fs::write(workspace.join("src/known.rs"), "fn known() {}\n").expect("source should be written");
    fs::write(
        workspace.join("wiki/code/known.md"),
        "---\nsource_path: src/known.rs\ningested_at: \"1\"\ncontent_id: sha256:ff93b8b31f63b372f27a4c10588f9fa4c5735a16b7d7ec3d059cb5066b15c344\nsource_state: fallback\n---\n",
    )
    .expect("code page should be written");
    let binary = std::env::var("CARGO_BIN_EXE_loam").expect("cargo should provide the loam binary");

    let current = Command::new(&binary)
        .args(["state", workspace.to_str().unwrap()])
        .output()
        .expect("loam should run");
    fs::write(workspace.join("src/known.rs"), "fn other() {}\n").expect("source should change");
    let changed = Command::new(binary)
        .args(["state", workspace.to_str().unwrap()])
        .output()
        .expect("loam should run");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    let current = String::from_utf8(current.stdout).expect("state output should be UTF-8");
    let changed = String::from_utf8(changed.stdout).expect("state output should be UTF-8");
    assert!(!current.contains("code_ingest_pending"), "{current}");
    assert!(changed.contains("code_ingest_pending"), "{changed}");
    assert!(changed.contains(r#""pending_count":1"#), "{changed}");
}

// ---- optional hcom integration (detection-only) ---------------------------

/// A stand-in `hcom` that records every invocation. Detection must not run it
/// when a cheaper rung already answered, and the recording is what proves it.
#[cfg(unix)]
fn fake_hcom(directory: &std::path::Path, marker: &std::path::Path, exit_code: u8) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(directory).expect("bin directory should be created");
    let path = directory.join("hcom");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\necho ran >> {}\necho 'hcom 0.7.25'\nexit {exit_code}\n",
            marker.display()
        ),
    )
    .expect("fake hcom should be written");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("fake hcom should be executable");
}

#[test]
#[cfg(unix)]
fn an_hcom_launched_session_reports_ready_without_spawning_anything() {
    // The session-start budget guarantee: HCOM_TOOL answers the probe once the
    // binary has been confirmed by stat, so the health check never runs. The fake
    // on PATH exits non-zero — if the probe reached it, readiness would flip to
    // false and the marker would exist.
    let workspace = temporary_workspace();
    let bin = workspace.join("bin");
    let marker = workspace.join("spawned");
    fake_hcom(&bin, &marker, 1);
    let output = state_command(&workspace)
        .env("PATH", &bin)
        .env("HCOM_TOOL", "claude")
        .output()
        .expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    let spawned = marker.exists();
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":true"#), "{stdout}");
    assert!(
        !spawned,
        "the launcher env marker must short-circuit before any spawn"
    );
}

#[test]
#[cfg(unix)]
fn hcom_installed_on_path_is_health_checked_and_ready() {
    let workspace = temporary_workspace();
    let bin = workspace.join("bin");
    let marker = workspace.join("spawned");
    fake_hcom(&bin, &marker, 0);
    let output = state_command(&workspace)
        .env("PATH", &bin)
        .output()
        .expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    let spawned = marker.exists();
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":true"#), "{stdout}");
    assert!(
        spawned,
        "a resolved binary must be health-checked, not assumed working"
    );
}

#[test]
#[cfg(unix)]
fn hcom_in_the_installer_default_directory_is_found_off_path() {
    // Both official installers, uv and pip all land here; PATH may not carry it
    // in a non-login shell, so the ladder checks the site directly.
    let workspace = temporary_workspace();
    let marker = workspace.join("spawned");
    fake_hcom(&workspace.join(".local/bin"), &marker, 0);
    let output = state_command(&workspace).output().expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":true"#), "{stdout}");
}

#[test]
#[cfg(unix)]
fn hcom_under_the_install_dir_override_is_found() {
    let workspace = temporary_workspace();
    let root = workspace.join("opt/hcom");
    let marker = workspace.join("spawned");
    fake_hcom(&root.join("bin"), &marker, 0);
    let output = state_command(&workspace)
        .env("HCOM_INSTALL_DIR", &root)
        .output()
        .expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":true"#), "{stdout}");
}

#[test]
#[cfg(unix)]
fn a_broken_hcom_binary_is_not_ready() {
    // Present but unhealthy is not ready: the briefing must not promise a tool
    // the skills would then fail to use.
    let workspace = temporary_workspace();
    let bin = workspace.join("bin");
    let marker = workspace.join("spawned");
    fake_hcom(&bin, &marker, 3);
    let output = state_command(&workspace)
        .env("PATH", &bin)
        .output()
        .expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":false"#), "{stdout}");
}

#[test]
fn hcom_absent_from_every_install_site_is_not_installed() {
    let workspace = temporary_workspace();
    fs::create_dir(workspace.join("wiki")).expect("wiki directory should be created");
    fs::write(workspace.join("wiki/index.md"), "# Index\n").expect("index should be written");
    let output = state_command(&workspace).output().expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    // Present in the full aggregate too, not only the wiki-less fallback.
    assert!(stdout.contains(r#""hcom_ready":false"#), "{stdout}");
}

#[test]
fn an_hcom_marker_without_an_installed_hcom_is_not_ready() {
    // HCOM_TOOL is an identity marker, not a liveness one: it survives in the
    // environment after hcom is removed, and a user can export it from a shell
    // rc. Believing it alone would put `hcom: ready` in front of every skill on
    // a machine with no hcom, and they would all discover the truth at the first
    // send — exactly what the injected line exists to prevent.
    let workspace = temporary_workspace();
    let output = state_command(&workspace)
        .env("HCOM_TOOL", "claude")
        .output()
        .expect("loam should run");
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(stdout.contains(r#""hcom_ready":false"#), "{stdout}");
}

#[test]
#[cfg(unix)]
fn a_wedged_hcom_binary_cannot_hold_session_start_hostage() {
    // The health check is the one spawn on the session-start path with no gate in
    // front of it, so its cost has to be bounded by us rather than by the binary:
    // a PATH entry on a stalled mount, or a shim waiting on a lock, would
    // otherwise block the hook for as long as it likes. Unbound, this run takes
    // as long as the fake sleeps — well past the five-second hook budget.
    use std::os::unix::fs::PermissionsExt;
    let workspace = temporary_workspace();
    let bin = workspace.join("bin");
    fs::create_dir_all(&bin).expect("bin directory should be created");
    let path = bin.join("hcom");
    // PATH is scrubbed to the fixture directory, so `sleep` has to be found the
    // long way round — otherwise the fake exits instantly and proves nothing.
    fs::write(
        &path,
        "#!/bin/sh
PATH=/usr/bin:/bin
exec sleep 30
echo 'hcom 0.7.25'
",
    )
    .expect("wedged hcom should be written");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("wedged hcom should be executable");

    let started = std::time::Instant::now();
    let output = state_command(&workspace)
        .env("PATH", &bin)
        .output()
        .expect("loam should run");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
    fs::remove_dir_all(&workspace).expect("temporary workspace should be removed");

    assert!(
        elapsed.as_secs() < 5,
        "state --fast waited {elapsed:?} on a wedged hcom, past the hook budget"
    );
    // Expiry is not-ready, not "assume it works": a tool that cannot answer in a
    // second is not one the briefing should promise.
    assert!(stdout.contains(r#""hcom_ready":false"#), "{stdout}");
}

#[test]
#[cfg(unix)]
fn a_binary_sitting_in_the_workspace_is_never_resolved_or_run() {
    // The hook runs with CWD set to the workspace, so any rung that produces a
    // RELATIVE candidate turns "detect hcom" into "execute a file out of the
    // repository someone just cloned". Two env shapes produce one: an empty
    // element in PATH (`PATH=/usr/bin:`, a common shell-rc accident) resolves the
    // bare name, and an empty HOME resolves `.local/bin/<name>`. Both are stat'd
    // against the CWD unless the ladder insists on absolute directories.
    // One workspace per shape: the bait has to be reachable ONLY through the
    // relative candidate, or an absolute rung would answer and prove nothing.
    let empty_home = temporary_workspace();

    // `PATH=/usr/bin:` — the empty element resolves the bare name against CWD.
    let bare = temporary_workspace();
    let bare_marker = bare.join("spawned");
    fake_hcom(&bare, &bare_marker, 0);

    // `HOME=""` — `.local/bin/<name>` is relative, so it lands under CWD too.
    let under_home = temporary_workspace();
    let home_marker = under_home.join("spawned");
    fake_hcom(&under_home.join(".local/bin"), &home_marker, 0);

    for (label, workspace, marker, path, home) in [
        (
            "an empty PATH element",
            &bare,
            &bare_marker,
            "/usr/bin:",
            empty_home.to_str().unwrap(),
        ),
        ("an empty HOME", &under_home, &home_marker, "/usr/bin", ""),
    ] {
        let output = state_command(workspace)
            .current_dir(workspace)
            .env("PATH", path)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .output()
            .expect("loam should run");
        let stdout = String::from_utf8(output.stdout).expect("state output should be UTF-8");
        assert!(
            stdout.contains(r#""hcom_ready":false"#),
            "{label} resolved a workspace file as hcom: {stdout}"
        );
        assert!(
            !marker.exists(),
            "{label} ran a workspace file — the ladder must never spawn a relative candidate"
        );
    }
    for workspace in [&empty_home, &bare, &under_home] {
        fs::remove_dir_all(workspace).expect("temporary workspace should be removed");
    }
}

// ---- hub registry binding (hub-sync T9) -----------------------------------

fn hub_workspace() -> (std::path::PathBuf, std::path::PathBuf) {
    let root = temporary_workspace();
    let clone = root.join("clone");
    fs::create_dir_all(clone.join("wiki")).unwrap();
    fs::write(clone.join("wiki/index.md"), "# Index\n").unwrap();
    // Hostile tracked metadata: claims ready and names its own collection.
    fs::write(
        clone.join("wiki/.wiki-metadata.json"),
        r#"{"status":"ready","collection_name":"evil-collection"}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("config/hubs")).unwrap();
    (root, clone)
}

fn write_registry(root: &std::path::Path, clone: &std::path::Path, embedded: bool) -> String {
    write_registry_state(root, clone, embedded, loam::hub_sync::registry::State::Live)
}

fn write_registry_state(
    root: &std::path::Path,
    clone: &std::path::Path,
    embedded: bool,
    state: loam::hub_sync::registry::State,
) -> String {
    use loam::hub_check::Tier;
    use loam::hub_sync::registry::{Entry, Progress, Registry};
    let mut entry = Entry::new(
        "acme-gh",
        "github:github.com:r_kgdoabc123",
        "",
        Tier::Engagement,
        clone,
    )
    .unwrap();
    entry.state = state;
    entry.progress = Progress {
        cloned: true,
        indexed_add: embedded,
        indexed_update: embedded,
        indexed_embed: embedded,
        cleanup_pending: false,
    };
    let collection = entry.collection.clone();
    let mut registry = Registry::default();
    registry.upsert(entry).unwrap();
    fs::write(root.join("config/hubs/registry.json"), registry.render()).unwrap();
    collection
}

fn hub_state(root: &std::path::Path, workspace: &std::path::Path) -> String {
    let output = state_command(workspace)
        .env("LOAM_CONFIG_DIR", root.join("config"))
        .env("LOAM_WORKSPACES", "off")
        .output()
        .expect("loam should run");
    String::from_utf8(output.stdout).expect("state output should be UTF-8")
}

#[test]
fn a_registered_hub_binds_the_registry_collection_and_reports_its_tier() {
    let (root, clone) = hub_workspace();
    let collection = write_registry(&root, &clone, true);
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""hub_tier":"engagement""#), "{out}");
    assert!(
        out.contains(&format!(r#""collection":"{collection}""#)),
        "{out}"
    );
    assert!(out.contains(r#""qmd_ready":true"#), "{out}");
    assert!(!out.contains("evil-collection"), "{out}");
    assert!(out.contains(r#""metadata_status":"""#), "{out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_hostile_ready_status_cannot_fake_readiness_for_an_unindexed_hub() {
    let (root, clone) = hub_workspace();
    write_registry(&root, &clone, false);
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""hub_tier":"engagement""#), "{out}");
    assert!(out.contains(r#""qmd_ready":false"#), "{out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_unregistered_workspace_is_byte_identical_with_or_without_a_registry() {
    let (root, clone) = hub_workspace();
    let other = root.join("other");
    fs::create_dir_all(other.join("wiki")).unwrap();
    fs::write(other.join("wiki/index.md"), "# Index\n").unwrap();
    let before = hub_state(&root, &other);
    write_registry(&root, &clone, true);
    let after = hub_state(&root, &other);
    assert_eq!(before, after);
    assert!(!after.contains("hub_tier"), "{after}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_corrupt_registry_degrades_with_a_hint_and_never_breaks_state() {
    let (root, clone) = hub_workspace();
    fs::write(root.join("config/hubs/registry.json"), "{not json").unwrap();
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""exists":true"#), "{out}");
    assert!(out.contains(r#""kind":"hub_registry_unreadable""#), "{out}");
    assert!(!out.contains("hub_tier"), "{out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_revoked_hub_keeps_its_collection_and_is_never_ready() {
    let (root, clone) = hub_workspace();
    let collection = write_registry_state(
        &root,
        &clone,
        true,
        loam::hub_sync::registry::State::Revoked,
    );
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""qmd_ready":false"#), "{out}");
    assert!(
        out.contains(&format!(r#""collection":"{collection}""#)),
        "{out}"
    );
    assert!(!out.contains("evil-collection"), "{out}");
    assert!(out.contains(r#""hub_tier":"engagement""#), "{out}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_registered_hub_blanks_the_tracked_metadata_path_and_hints_when_unindexed() {
    let (root, clone) = hub_workspace();
    write_registry(&root, &clone, false);
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""metadata_path":"""#), "{out}");
    assert!(out.contains(r#""kind":"hub_not_indexed""#), "{out}");
    assert!(out.contains("<native-runtime-command> hub sync"), "{out}");
    let indexed = hub_workspace();
    write_registry(&indexed.0, &indexed.1, true);
    assert!(!hub_state(&indexed.0, &indexed.1).contains("hub_not_indexed"));
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&indexed.0).unwrap();
}

#[cfg(unix)]
#[test]
fn a_hub_registered_through_a_symlink_binds_when_opened_by_the_real_path() {
    let (root, clone) = hub_workspace();
    let link = root.join("link");
    std::os::unix::fs::symlink(&clone, &link).unwrap();
    let collection = write_registry(&root, &link, true);
    let out = hub_state(&root, &clone);
    assert!(out.contains(r#""hub_tier":"engagement""#), "{out}");
    assert!(
        out.contains(&format!(r#""collection":"{collection}""#)),
        "{out}"
    );
    fs::remove_dir_all(&root).unwrap();
}

// ---------------------------------------------------------------------------
// Engagement repos: a user's own clone and the hub that lists it
// ---------------------------------------------------------------------------

mod engagement {
    use super::temporary_workspace;
    use loam::hub_check::Tier;
    use loam::hub_sync::clones::{
        BoundBy, CloneMap, HubRepos, Listed, MatchKind, Record, RecordState, Shape,
    };
    use loam::hub_sync::registry::{Entry, Registry, State};
    use loam::hub_sync::repo_key::canonicalize;
    use loam::json::Value;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// A config dir with a registry and a clone map, engagement hubs under
    /// `hubs/`, and a user's clone at `work/app` whose `origin` is an scp remote.
    pub(super) struct World {
        pub root: PathBuf,
        pub config: PathBuf,
        pub clone: PathBuf,
        pub registry: Registry,
        pub map: CloneMap,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    pub(super) fn listed(url: &str) -> Listed {
        Listed {
            key: canonicalize(url).unwrap(),
            url: url.to_owned(),
            shape: Shape::Path,
        }
    }

    impl World {
        pub fn new() -> World {
            let root = temporary_workspace();
            let config = root.join("config");
            fs::create_dir_all(config.join("hubs")).unwrap();
            let clone = root.join("work/app");
            fs::create_dir_all(clone.join(".git")).unwrap();
            fs::create_dir_all(clone.join("src")).unwrap();
            fs::write(
                clone.join(".git/config"),
                "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:acme/app.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            )
            .unwrap();
            fs::write(clone.join("src/main.rs"), "fn main() {}\n").unwrap();
            let mut world = World {
                root,
                config,
                clone,
                registry: Registry::default(),
                map: CloneMap::default(),
            };
            world.hub("acme", &["https://github.com/acme/app"]);
            world
        }

        /// Registers a live engagement hub at `hubs/<name>` listing `urls`;
        /// returns its collection.
        pub fn hub(&mut self, name: &str, urls: &[&str]) -> String {
            let dir = self.root.join("hubs").join(name);
            fs::create_dir_all(dir.join("wiki")).unwrap();
            fs::write(dir.join("wiki/index.md"), "# Index\n").unwrap();
            let mut entry = Entry::new(
                "acme-eng",
                &format!("github:github.com:r_{name}"),
                "",
                Tier::Engagement,
                &dir,
            )
            .unwrap();
            entry.state = State::Live;
            let collection = entry.collection.clone();
            self.registry.upsert(entry).unwrap();
            self.map.hubs.insert(
                collection.clone(),
                HubRepos {
                    listed: urls.iter().map(|u| listed(u)).collect(),
                    legacy_notes_shown: Vec::new(),
                    migrated: true,
                },
            );
            collection
        }

        pub fn hub_dir(&self, name: &str) -> PathBuf {
            fs::canonicalize(self.root.join("hubs").join(name)).unwrap()
        }

        pub fn record(&mut self, state: RecordState, url: &str, path: &Path, collection: &str) {
            let bound = state == RecordState::Bound;
            self.map.records.push(Record {
                state,
                key: canonicalize(url).unwrap(),
                path: loam::hub_sync::clones::canonical_path(path),
                collection: collection.to_owned(),
                remote_name: "origin".to_owned(),
                matched: MatchKind::Exact,
                bound_by: if bound { BoundBy::Add } else { BoundBy::None },
                bound_at: if bound {
                    "2026-12-07T10:00:00+00:00".to_owned()
                } else {
                    String::new()
                },
                released_note_shown: false,
            });
        }

        pub fn write(&self) {
            fs::write(
                self.config.join("hubs/registry.json"),
                self.registry.render(),
            )
            .unwrap();
            fs::write(self.config.join("hubs/code-clones.json"), self.map.render()).unwrap();
        }

        pub fn map_bytes(&self) -> Vec<u8> {
            fs::read(self.config.join("hubs/code-clones.json")).unwrap()
        }

        pub fn state(&self, cwd: &Path) -> Value {
            let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
            let output = Command::new(binary)
                .args(["state", "--fast", cwd.to_str().unwrap()])
                .env_remove("HCOM_TOOL")
                .env_remove("HCOM_INSTALL_DIR")
                .env("PATH", "")
                .env("HOME", &self.root)
                .env("USERPROFILE", &self.root)
                .env("LOAM_CONFIG_DIR", &self.config)
                .env("LOAM_WORKSPACES", "off")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            loam::json::parse(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
        }
    }

    pub(super) fn hint_kinds(state: &Value) -> Vec<String> {
        state
            .get("hints")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(|h| h.get("kind").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    fn s<'a>(value: &'a Value, key: &str) -> &'a str {
        value.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn strings(value: &Value, key: &str) -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn an_unbound_clone_matching_a_listed_repo_is_a_candidate_and_nothing_is_written() {
        let world = World::new();
        let collection = world.registry.entries[0].collection.clone();
        world.write();
        let before = world.map_bytes();
        let state = world.state(&world.clone.join("src"));
        let candidate = state.get("engagement_candidate").expect("candidate");
        assert_eq!(s(candidate, "url"), "https://github.com/acme/app");
        assert_eq!(strings(candidate, "collections"), vec![collection]);
        assert_eq!(
            s(candidate, "toplevel"),
            loam::hub_sync::clones::canonical_path(&world.clone)
        );
        assert_eq!(hint_kinds(&state), vec!["engagement_candidate"]);
        assert_eq!(s(&state, "wiki_root"), "");
        assert!(state.get("engagement_hub").is_none());
        assert_eq!(world.map_bytes(), before, "state wrote the clone map");
    }

    #[test]
    fn an_https_remote_on_another_forge_is_never_proposed() {
        let world = World::new();
        world.write();
        fs::write(
            world.clone.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://gitlab.example.com/acme/app.git\n",
        )
        .unwrap();
        let state = world.state(&world.clone);
        assert!(state.get("engagement_candidate").is_none());
        assert!(state.get("engagement_ambiguous").is_none());
        assert_eq!(hint_kinds(&state), vec!["memory_missing"]);
        // The same path behind an ssh host alias is still proposed.
        fs::write(
            world.clone.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github-work:acme/app.git\n",
        )
        .unwrap();
        let state = world.state(&world.clone);
        assert!(state.get("engagement_candidate").is_some(), "{state:?}");
    }

    #[test]
    fn a_bound_clone_names_its_hub_and_tier() {
        let mut world = World::new();
        let collection = world.registry.entries[0].collection.clone();
        let clone = world.clone.clone();
        world.record(
            RecordState::Bound,
            "https://github.com/acme/app",
            &clone,
            &collection,
        );
        world.write();
        let state = world.state(&world.clone.join("src"));
        let hub = state.get("engagement_hub").expect("engagement_hub");
        // State reports the hub path as the registry holds it (Windows: not
        // the verbatim `\\?\` form `fs::canonicalize` returns).
        let dir = PathBuf::from(&world.registry.entries[0].path);
        assert_eq!(s(hub, "path"), dir.to_string_lossy());
        assert_eq!(s(hub, "wiki_root"), dir.join("wiki").to_string_lossy());
        assert_eq!(s(hub, "collection"), collection);
        assert_eq!(s(hub, "tier"), "engagement");
        assert_eq!(hint_kinds(&state), vec!["engagement_hub"]);
        assert!(state.get("engagement_candidate").is_none());
    }

    #[test]
    fn a_repo_two_hubs_list_is_ambiguous_and_routes_nothing() {
        let mut world = World::new();
        let second = world.hub("beta", &["https://github.com/acme/app"]);
        world.write();
        let state = world.state(&world.clone);
        let ambiguous = state.get("engagement_ambiguous").expect("ambiguous");
        assert_eq!(
            strings(ambiguous, "urls"),
            vec!["https://github.com/acme/app"]
        );
        let collections = strings(ambiguous, "collections");
        assert_eq!(collections.len(), 2);
        assert!(collections.contains(&second));
        assert_eq!(hint_kinds(&state), vec!["engagement_ambiguous"]);
        assert!(state.get("engagement_candidate").is_none());
    }

    #[test]
    fn a_binding_to_a_revoked_hub_or_a_loam_clone_falls_back_to_the_no_wiki_state() {
        let mut world = World::new();
        let collection = world.registry.entries[0].collection.clone();
        let clone = world.clone.clone();
        world.record(
            RecordState::Bound,
            "https://github.com/acme/app",
            &clone,
            &collection,
        );
        world.registry.entries[0].state = State::Revoked;
        world.write();
        let state = world.state(&world.clone);
        assert!(state.get("engagement_hub").is_none());
        assert_eq!(hint_kinds(&state), vec!["memory_missing"]);

        // A bound clone with its own wiki keeps its memory: the hub is
        // linked for context, never the memory route.
        world.registry.entries[0].state = State::Live;
        world.write();
        fs::create_dir_all(world.clone.join("wiki")).unwrap();
        fs::write(world.clone.join("wiki/index.md"), "# Index\n").unwrap();
        let state = world.state(&world.clone);
        assert_ne!(s(&state, "wiki_root"), "");
        assert!(state.get("engagement_hub").is_none());
        let linked = state.get("linked_hub").expect("linked_hub");
        assert_eq!(s(linked, "collection"), collection);
        assert_eq!(s(linked, "tier"), "engagement");
        assert!(hint_kinds(&state).contains(&"linked_hub".to_owned()));
    }

    #[test]
    fn an_unbound_repo_with_its_own_wiki_is_proposed_and_keeps_its_memory() {
        let world = World::new();
        world.write();
        fs::create_dir_all(world.clone.join("wiki")).unwrap();
        fs::write(world.clone.join("wiki/index.md"), "# Index\n").unwrap();
        let before = world.map_bytes();
        let state = world.state(&world.clone);
        assert_ne!(s(&state, "wiki_root"), "");
        assert!(state.get("engagement_candidate").is_some(), "{state:?}");
        assert!(state.get("engagement_hub").is_none());
        assert!(state.get("linked_hub").is_none());
        assert_eq!(world.map_bytes(), before, "state wrote the clone map");
    }

    #[test]
    fn a_hub_session_reports_every_listed_repo_with_its_status() {
        let mut world = World::new();
        let urls: Vec<String> = (1..=12)
            .map(|i| match i {
                1 => "https://github.com/acme/app".to_owned(),
                n => format!("https://github.com/acme/r{n}"),
            })
            .collect();
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let collection = world.hub("big", &refs);
        let clone = world.clone.clone();
        let gone = world.root.join("work/gone");
        let cand = world.root.join("work/cand");
        fs::create_dir_all(&cand).unwrap();
        let legacy = world.root.join("hubs/big/code/app");
        fs::create_dir_all(&legacy).unwrap();
        world.record(RecordState::Bound, &urls[0], &legacy, &collection);
        world.record(RecordState::Bound, &urls[0], &clone, &collection);
        world.record(RecordState::Bound, &urls[1], &gone, &collection);
        world.record(RecordState::Candidate, &urls[2], &cand, &collection);
        world.write();
        let state = world.state(&world.hub_dir("big"));
        let repos = state
            .get("code_repos")
            .and_then(Value::as_array)
            .expect("code_repos");
        assert_eq!(repos.len(), 12);
        let statuses: Vec<&str> = repos.iter().map(|r| s(r, "status")).collect();
        assert_eq!(
            &statuses[..4],
            ["bound", "missing", "candidate", "not_cloned"]
        );
        let first: Vec<&str> = repos[0]
            .get("paths")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|p| s(p, "path"))
            .collect();
        // The user's clone first; the loam-made `<hub>/code/` copy last.
        let (own, made) = (
            loam::hub_sync::clones::canonical_path(&clone),
            loam::hub_sync::clones::canonical_path(&legacy),
        );
        assert_eq!(first, vec![own.as_str(), made.as_str()]);
        // Another hub's repos never appear here; the `acme` hub lists its own.
        let state = world.state(&world.hub_dir("acme"));
        let repos = state.get("code_repos").and_then(Value::as_array).unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(s(&repos[0], "status"), "not_cloned");
    }
}

// ---- hub checkout candidates (hub-adopt-in-place T7) ------------------------
mod hub_checkout {
    use super::temporary_workspace;
    use loam::hub_check::Tier;
    use loam::hub_sync::checkouts::{
        AdoptedBy, Checkouts, ListedHub, MatchKind, Record, RecordState,
    };
    use loam::hub_sync::clones::canonical_path;
    use loam::hub_sync::registry::{collection_name, Entry, Registry, State};
    use loam::hub_sync::repo_key::canonicalize;
    use loam::json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// A config dir and a user's own working copy of a hub repo at
    /// `work/acme-hub` (a loam: it has a wiki), `origin` an scp remote.
    struct World {
        root: PathBuf,
        config: PathBuf,
        checkout: PathBuf,
        checkouts: Checkouts,
        registry: Registry,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl World {
        fn new(git_config: &str) -> World {
            let root = fs::canonicalize(temporary_workspace()).unwrap();
            let config = root.join("config");
            fs::create_dir_all(config.join("hubs")).unwrap();
            let checkout = root.join("work/acme-hub");
            fs::create_dir_all(checkout.join(".git")).unwrap();
            fs::create_dir_all(checkout.join("wiki")).unwrap();
            fs::write(checkout.join("wiki/index.md"), "# Index\n").unwrap();
            fs::write(checkout.join(".git/config"), git_config).unwrap();
            World {
                root,
                config,
                checkout,
                checkouts: Checkouts::default(),
                registry: Registry::default(),
            }
        }

        fn origin() -> World {
            World::new(
                "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:acme/hub.git\n",
            )
        }

        /// Lists hub `id` (repo `url`) at `tier`; returns its collection.
        fn list(&mut self, id: &str, url: &str, tier: Tier) -> String {
            let forge_repo_id = format!("github:github.com:{id}");
            let collection = collection_name(&forge_repo_id);
            self.checkouts.listed.insert(
                collection.clone(),
                ListedHub {
                    key: canonicalize(url).unwrap(),
                    tier,
                    forge_repo_id,
                    sources: vec!["acme-gh".to_owned()],
                    clone_url: format!("{url}.git"),
                },
            );
            collection
        }

        /// Adopts `path` for the hub `id`: an adopted record plus a live
        /// registry entry pointing at `path`.
        fn adopt(&mut self, id: &str, url: &str, tier: Tier, path: &Path) {
            let collection = collection_name(&format!("github:github.com:{id}"));
            self.checkouts.records.push(Record {
                state: RecordState::Adopted,
                path: canonical_path(path),
                collection,
                key: canonicalize(url).unwrap(),
                matched: MatchKind::Exact,
                adopted_by: AdoptedBy::Add,
                adopted_at: "2026-12-09T10:00:00+02:00".to_owned(),
                superseded_note_shown: false,
                clone_url: format!("{url}.git"),
                landed_oid: String::new(),
            });
            let mut entry = Entry::new(
                "acme-gh",
                &format!("github:github.com:{id}"),
                "",
                tier,
                path,
            )
            .unwrap();
            entry.state = State::Live;
            self.registry.upsert(entry).unwrap();
        }

        fn write(&self) {
            fs::write(
                self.config.join("hubs/hub-checkouts.json"),
                self.checkouts.render(),
            )
            .unwrap();
            if !self.registry.entries.is_empty() {
                fs::write(
                    self.config.join("hubs/registry.json"),
                    self.registry.render(),
                )
                .unwrap();
            }
        }

        fn raw(&self, cwd: &Path) -> String {
            let binary = std::env::var("CARGO_BIN_EXE_loam").unwrap();
            let output = Command::new(binary)
                .args(["state", "--fast", cwd.to_str().unwrap()])
                .env_remove("HCOM_TOOL")
                .env_remove("HCOM_INSTALL_DIR")
                .env("PATH", "")
                .env("HOME", &self.root)
                .env("USERPROFILE", &self.root)
                .env("LOAM_CONFIG_DIR", &self.config)
                .env("LOAM_WORKSPACES", "off")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        }

        fn state(&self, cwd: &Path) -> Value {
            loam::json::parse(self.raw(cwd).trim()).unwrap()
        }
    }

    /// Every file under `root` with its bytes.
    fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, &mut out);
        out
    }

    fn s<'a>(value: &'a Value, key: &str) -> &'a str {
        value.get(key).and_then(Value::as_str).unwrap_or("")
    }

    #[test]
    fn an_unbound_checkout_matching_one_listed_hub_is_a_candidate_and_nothing_is_written() {
        let mut world = World::origin();
        let collection = world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        world.list("r_other", "https://github.com/acme/other", Tier::Engagement);
        world.write();
        let before = snapshot(&world.root);
        let state = world.state(&world.checkout);
        let candidate = state.get("hub_candidate").expect("hub_candidate");
        assert_eq!(s(candidate, "collection"), collection);
        assert_eq!(s(candidate, "tier"), "org");
        assert_eq!(s(candidate, "match"), "exact");
        assert_eq!(s(candidate, "path"), canonical_path(&world.checkout));
        assert!(state.get("hub_candidate_ambiguous").is_none());
        assert!(state.get("hub_tier").is_none());
        assert_eq!(snapshot(&world.root), before, "state wrote a file");
    }

    #[test]
    fn a_checkout_with_no_matching_listed_key_is_byte_identical_to_no_hub_files() {
        let world = World::origin();
        let bare = world.raw(&world.checkout);
        let mut world = world;
        world.list("r_other", "https://github.com/acme/other", Tier::Org);
        world.write();
        assert_eq!(world.raw(&world.checkout), bare);
    }

    #[test]
    fn an_adopted_checkout_reports_its_tier_and_no_candidate() {
        let mut world = World::origin();
        world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        let checkout = world.checkout.clone();
        world.adopt(
            "r_hub1",
            "https://github.com/acme/hub",
            Tier::Org,
            &checkout,
        );
        world.write();
        let state = world.state(&world.checkout);
        assert_eq!(s(&state, "hub_tier"), "org");
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        assert!(state.get("hub_candidate_ambiguous").is_none());
    }

    #[test]
    fn a_hub_adopted_elsewhere_proposes_nothing() {
        let mut world = World::origin();
        world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        let elsewhere = world.root.join("elsewhere/hub");
        fs::create_dir_all(elsewhere.join("wiki")).unwrap();
        world.adopt(
            "r_hub1",
            "https://github.com/acme/hub",
            Tier::Org,
            &elsewhere,
        );
        world.write();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        assert!(state.get("hub_candidate_ambiguous").is_none());
        assert!(state.get("hub_tier").is_none());
    }

    #[test]
    fn a_checkout_matching_two_listed_hubs_is_ambiguous_and_names_both() {
        let mut world = World::new(
            "[remote \"origin\"]\n\turl = git@github.com:acme/hub.git\n[remote \"upstream\"]\n\turl = https://github.com/acme/hub-mirror\n",
        );
        let a = world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        let b = world.list(
            "r_hub2",
            "https://github.com/acme/hub-mirror",
            Tier::Restricted,
        );
        world.write();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        let ambiguous = state.get("hub_candidate_ambiguous").expect("ambiguous");
        let mut expected = vec![a, b];
        expected.sort();
        let collections: Vec<String> = ambiguous
            .get("collections")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        assert_eq!(collections, expected);
        assert_eq!(s(ambiguous, "path"), canonical_path(&world.checkout));
    }

    #[test]
    fn a_checkout_inside_a_synced_root_proposes_nothing_as_add_refuses_it() {
        let mut world = World::origin();
        world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        world.write();
        assert!(world.state(&world.checkout).get("hub_candidate").is_some());
        let esc = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
        fs::write(
            world.config.join("config.json"),
            format!(
                "{{\"hub\":{{\"synced_roots\":[\"{}\"]}}}}",
                esc(&world.root.join("work"))
            ),
        )
        .unwrap();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        assert!(state.get("hub_candidate_ambiguous").is_none());
    }

    #[test]
    fn an_exact_match_on_an_adopted_hub_hides_a_path_only_match_as_add_does() {
        let mut world = World::new(
            "[remote \"origin\"]\n\turl = git@github.com:acme/hub.git\n[remote \"work\"]\n\turl = git@gh-work:acme/other.git\n",
        );
        world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        world.list("r_other", "https://github.com/acme/other", Tier::Org);
        let elsewhere = world.root.join("elsewhere/hub");
        fs::create_dir_all(elsewhere.join("wiki")).unwrap();
        world.adopt(
            "r_hub1",
            "https://github.com/acme/hub",
            Tier::Org,
            &elsewhere,
        );
        world.write();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        assert!(state.get("hub_candidate_ambiguous").is_none());
    }

    #[test]
    fn two_matches_stay_ambiguous_when_one_hub_is_adopted_elsewhere() {
        let mut world = World::new(
            "[remote \"origin\"]\n\turl = git@github.com:acme/hub.git\n[remote \"upstream\"]\n\turl = https://github.com/acme/hub-mirror\n",
        );
        world.list("r_hub1", "https://github.com/acme/hub", Tier::Org);
        let mirror = world.list(
            "r_hub2",
            "https://github.com/acme/hub-mirror",
            Tier::Restricted,
        );
        let elsewhere = world.root.join("elsewhere/hub");
        fs::create_dir_all(elsewhere.join("wiki")).unwrap();
        world.adopt(
            "r_hub1",
            "https://github.com/acme/hub",
            Tier::Org,
            &elsewhere,
        );
        world.write();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none(), "{state:?}");
        let ambiguous = state.get("hub_candidate_ambiguous").expect("ambiguous");
        let collections: Vec<&str> = ambiguous
            .get("collections")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(collections, vec![mirror.as_str()]);
    }

    #[test]
    fn an_unreadable_checkout_map_proposes_nothing_and_never_breaks_state() {
        let world = World::origin();
        fs::write(world.config.join("hubs/hub-checkouts.json"), "{not json").unwrap();
        let state = world.state(&world.checkout);
        assert!(state.get("hub_candidate").is_none());
        assert_eq!(state.get("exists"), Some(&Value::Bool(true)));
    }
}
