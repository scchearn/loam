//! `loam hub check`: forge-configuration audit against fake `gh` and `az`.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use loam::hub_check::{self, Config, Forge, Hub, Mode, Tier};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const GH_TOKEN: &str = "ghp_secretTokenValue123";
const AZ_TOKEN: &str = "azpat_secretTokenValue456";
const PROTECTED: &str = include_str!("../../skills/loam-using/references/protected-paths.txt");

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

struct World {
    root: PathBuf,
}

impl World {
    fn new() -> World {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("loam-hub-check-{}-{nonce}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["bin", "data", "config/hubs"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let world = World { root };
        world.install_fakes();
        world
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    #[cfg(unix)]
    fn install_fakes(&self) {
        use std::os::unix::fs::PermissionsExt;
        let common = r#"d="$FAKE_FORGE_DIR"
echo "$*" >> "$d/calls.log"
env | grep -E '^(GIT_|GH_HOST)' >> "$d/env.log"
cat > /dev/null
[ -f "$d/hang" ] && exec sleep 30
if [ -f "$d/hang-tree" ]; then sleep 60 & echo $! > "$d/grandchild.pid"; wait; fi
"#;
        let tail = r#"if [ -f "$d/$key.json" ]; then
  cat "$d/$key.json"
  if [ -f "$d/$key.fail" ]; then echo "error (HTTP 502)" >&2; exit 1; fi
  exit 0
fi
if [ -f "$d/$key.status" ]; then echo "error $(cat "$d/$key.msg" 2>/dev/null) (HTTP $(cat "$d/$key.status"))" >&2; exit 1; fi
if [ -f "$d/default.status" ]; then echo "error (HTTP $(cat "$d/default.status"))" >&2; exit 1; fi
echo "Not Found (HTTP 404)" >&2
exit 1
"#;
        let gh = format!(
            "#!/bin/sh\n{common}[ \"$1\" = api ] || exit 2\nkey=$(printf '%s' \"$2\" | sed 's/[^A-Za-z0-9]/_/g')\n{tail}"
        );
        let az_key = r#"[ "$1" = rest ] || exit 2
url="$7"; q=""
# Like the live service: a batched ExpandedDown identities read is a 500.
case "$url" in *_apis/identities\?*escriptors=*%2C*queryMembership=ExpandedDown*) echo "TF400898: An Internal Error Occurred (HTTP 500)" >&2; exit 1 ;; esac
case "$url" in *\?*) q="${url#*\?}";; esac
p="${url#*_apis/}"; p="${p%%\?*}"
case "$p" in git/*|policy/*|build/*|graph/*) p=$(printf '%s' "$p" | cut -d/ -f1-2);; *) p="${p%%/*}";; esac
t=""; case "$q" in *token=*) t="${q#*token=}"; t="_${t%%&*}";; esac
key=$(printf '%s%s' "$p" "$t" | sed 's/[^A-Za-z0-9]/_/g')
# A per-descriptor identities reply, when the test supplies one.
case "$q" in *escriptors=*) k2="${q#*escriptors=}"; k2=$(printf 'identities_%s' "${k2%%&*}" | sed 's/[^A-Za-z0-9]/_/g'); [ -f "$d/$k2.json" ] && key="$k2" ;; esac
"#;
        let az = format!("#!/bin/sh\n{common}{az_key}{tail}");
        for (name, body) in [("gh", gh), ("az", az)] {
            let path = self.root.join("bin").join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(windows)]
    fn install_fakes(&self) {
        let ps1 = r#"param([Parameter(ValueFromRemainingArguments=$true)]$a)
$d = $env:FAKE_FORGE_DIR
Add-Content -Path "$d\calls.log" -Value ($a -join ' ')
if ($a[0] -eq 'api') { $key = ($a[1] -replace '[^A-Za-z0-9]', '_') }
elseif ($a[0] -eq 'rest') {
  $url = $a[6]; $q = ''
  if ($url -match '_apis/identities\?.*escriptors=[^&]*%2C.*queryMembership=ExpandedDown') { [Console]::Error.WriteLine('TF400898: An Internal Error Occurred (HTTP 500)'); exit 1 }
  if ($url.Contains('?')) { $q = $url.Substring($url.IndexOf('?') + 1) }
  $p = $url.Substring($url.IndexOf('_apis/') + 6).Split('?')[0]
  $seg = $p.Split('/')
  if (@('git','policy','build','graph') -contains $seg[0]) { $p = $seg[0] + '/' + $seg[1] } else { $p = $seg[0] }
  $t = ''
  if ($q -match '(^|&)token=([^&]*)') { $t = '_' + $Matches[2] }
  $key = (($p + $t) -replace '[^A-Za-z0-9]', '_')
  if ($q -match '(^|&)(subjectD|d)escriptors=([^&]*)') { $k2 = ('identities_' + $Matches[3]) -replace '[^A-Za-z0-9]', '_'; if (Test-Path "$d\$k2.json") { $key = $k2 } }
}
else { exit 2 }
if (Test-Path "$d\$key.json") {
  Get-Content -Raw "$d\$key.json"
  if (Test-Path "$d\$key.fail") { [Console]::Error.WriteLine("error (HTTP 502)"); exit 1 }
  exit 0
}
foreach ($f in @("$d\$key.status", "$d\default.status")) {
  if (Test-Path $f) {
    $m = ''
    if (Test-Path "$d\$key.msg") { $m = (Get-Content -Raw "$d\$key.msg").Trim() }
    [Console]::Error.WriteLine("error $m (HTTP " + (Get-Content -Raw $f).Trim() + ")")
    exit 1
  }
}
[Console]::Error.WriteLine("Not Found (HTTP 404)")
exit 1
"#;
        fs::write(self.root.join("bin").join("fake-forge.ps1"), ps1).unwrap();
        let shim = "@echo off\r\npowershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%~dp0fake-forge.ps1\" %*\r\n";
        for name in ["gh.cmd", "az.cmd"] {
            fs::write(self.root.join("bin").join(name), shim).unwrap();
        }
    }

    fn gh(&self, path: &str, body: &str) {
        fs::write(self.data().join(format!("{}.json", sanitize(path))), body).unwrap();
    }

    fn gh_fail_after(&self, path: &str, partial: &str) {
        self.gh(path, partial);
        fs::write(self.data().join(format!("{}.fail", sanitize(path))), "").unwrap();
    }

    /// The 403 GitHub returns for a feature the organization's plan lacks.
    fn gh_plan_gated(&self, path: &str) {
        self.gh_status(path, 403);
        fs::write(
            self.data().join(format!("{}.msg", sanitize(path))),
            "Upgrade to GitHub Pro or make this repository public to enable this feature.",
        )
        .unwrap();
    }

    fn gh_status(&self, path: &str, code: u16) {
        let _ = fs::remove_file(self.data().join(format!("{}.json", sanitize(path))));
        fs::write(
            self.data().join(format!("{}.status", sanitize(path))),
            code.to_string(),
        )
        .unwrap();
    }

    /// Fakes `az rest` for an `_apis/` path key: its first segment (two for
    /// git, policy, build and graph), plus `_<token>` for an ACL query.
    fn az(&self, key: &str, body: &str) {
        fs::write(self.data().join(format!("{}.json", sanitize(key))), body).unwrap();
    }

    fn az_status(&self, key: &str, code: u16) {
        let key = sanitize(key);
        let _ = fs::remove_file(self.data().join(format!("{key}.json")));
        fs::write(self.data().join(format!("{key}.status")), code.to_string()).unwrap();
    }

    fn config(&self, hubs: &str) {
        fs::write(
            self.root.join("config/hubs/check.json"),
            format!("{{\"schema\":\"1\",\"hubs\":[{hubs}]}}"),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut cmd = Command::new(std::env::var("CARGO_BIN_EXE_loam").unwrap());
        cmd.arg("hub")
            .args(args)
            .env("PATH", path)
            .env("LOAM_CONFIG_DIR", self.root.join("config"))
            .env("LOAM_WORKSPACES", "off")
            .env("FAKE_FORGE_DIR", self.data())
            .env("GH_TOKEN", GH_TOKEN)
            .env("AZURE_DEVOPS_EXT_PAT", AZ_TOKEN)
            .env("GIT_DIR", self.root.join("nonexistent-git-dir"))
            .env("GIT_INDEX_FILE", self.root.join("nonexistent-index"));
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.data().join("calls.log")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn actions_ok(w: &World, org: &str, repo: &str) {
    let ok = r#"{"default_workflow_permissions":"read","can_approve_pull_request_reviews":false}"#;
    w.gh(
        &format!("repos/{org}/{repo}/actions/permissions/workflow"),
        ok,
    );
    w.gh(&format!("orgs/{org}/actions/permissions/workflow"), ok);
}

fn no_secrets(w: &World, repo: &str) {
    w.gh(
        &format!("repos/{repo}/actions/secrets"),
        r#"{"secrets":[]}"#,
    );
    w.gh(
        &format!("repos/{repo}/actions/organization-secrets"),
        r#"{"secrets":[]}"#,
    );
}

fn protected_entries() -> Vec<&'static str> {
    PROTECTED
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// One CODEOWNERS rule per protected path, in the template's pattern form.
fn codeowners_rules(owner: &str) -> String {
    let mut text = String::new();
    for line in protected_entries() {
        let pattern = if line.contains('/') {
            format!("/{line}")
        } else {
            line.to_owned()
        };
        text.push_str(&format!("{pattern} {owner}\n"));
    }
    text
}

// ---------------------------------------------------------------- GitHub org

const PROTECTION: &str = r#"{
 "enforce_admins":{"enabled":true},
 "required_pull_request_reviews":{"require_code_owner_reviews":true,"dismiss_stale_reviews":true,"require_last_push_approval":true,"required_approving_review_count":1,"bypass_pull_request_allowances":{"users":[],"teams":[],"apps":[]}},
 "required_status_checks":{"strict":true,"checks":[{"context":"loam-hub-gate","app_id":15368}]},
 "allow_force_pushes":{"enabled":false},
 "allow_deletions":{"enabled":false}
}"#;

const RULESET: &str = r#"{"target":"branch","enforcement":"active","conditions":{"ref_name":{"include":["~DEFAULT_BRANCH"],"exclude":[]}},"bypass_actors":[]}"#;

const ORG_CONFIG: &str = r#"{"id":"org","tier":"org","forge":"github","repo":"orgx/hub","readers":[],"break_glass":[],"admin_account":"admin1","owners":"@orgx/owners"}"#;

const CODEOWNERS_PATH: &str = "repos/orgx/hub/contents/.github/CODEOWNERS?ref=main";
const ERRORS_PATH: &str = "repos/orgx/hub/codeowners/errors?ref=main";

fn github_org(w: &World) {
    w.config(ORG_CONFIG);
    w.gh("user", r#"{"login":"admin1"}"#);
    w.gh(
        "repos/orgx/hub",
        r#"{"private":true,"default_branch":"main","allow_forking":false,"delete_branch_on_merge":true,"permissions":{"admin":true}}"#,
    );
    w.gh("repos/orgx/hub/branches/main/protection", PROTECTION);
    w.gh(
        "repos/orgx/hub/rules/branches/main",
        r#"[{"ruleset_id":7,"ruleset_source_type":"Repository"}]"#,
    );
    w.gh("repos/orgx/hub/rulesets/7", RULESET);
    actions_ok(w, "orgx", "hub");
    w.gh(ERRORS_PATH, r#"{"errors":[]}"#);
    w.gh(
        CODEOWNERS_PATH,
        &format!(
            "# owners\n* @orgx/owners\n{}",
            codeowners_rules("@orgx/owners")
        ),
    );
    no_secrets(w, "orgx/hub");
}

#[test]
fn clean_github_org_hub_passes_is_read_only_and_never_leaks_the_token() {
    let w = World::new();
    github_org(&w);
    let o = w.run(&["check"]);
    let stdout = out(&o);
    assert_eq!(code(&o), 0, "{stdout}");
    assert!(stdout.contains("result: ok"), "{stdout}");
    assert!(!stdout.contains("[drift]") && !stdout.contains("[unknown]"));
    let everything = format!("{stdout}{}", String::from_utf8_lossy(&o.stderr));
    assert!(!everything.contains(GH_TOKEN));
    let calls = w.calls();
    assert!(!calls.is_empty());
    for line in calls.lines() {
        assert!(line.starts_with("api "), "{line}");
        assert!(
            !line.contains("auth") && !line.contains("--method"),
            "{line}"
        );
        assert!(line.contains("--hostname github.com"), "{line}");
    }
}

#[cfg(unix)]
#[test]
fn children_get_a_scrubbed_environment() {
    let w = World::new();
    github_org(&w);
    assert_eq!(
        code(&w.run_env(&["check"], &[("GH_HOST", "evil.example.invalid")])),
        0
    );
    let env = fs::read_to_string(w.data().join("env.log")).unwrap();
    assert!(
        !env.contains("GIT_DIR") && !env.contains("GIT_INDEX_FILE"),
        "{env}"
    );
    assert!(!env.contains("GH_HOST"), "{env}");
    assert!(env.contains("GIT_CONFIG_NOSYSTEM=1"), "{env}");
    assert!(env.contains("GIT_TERMINAL_PROMPT=0"), "{env}");
}

fn ruleset_with(extra_actor: &str) -> String {
    RULESET.replace(
        r#""bypass_actors":[]"#,
        &format!(r#""bypass_actors":[{extra_actor}]"#),
    )
}

#[test]
fn github_org_drift_is_reported_with_its_fix() {
    let team = r#"{"actor_id":1,"actor_type":"Team"}"#;
    let cases: Vec<(&str, String, &str)> = vec![
        ("enforce-admins", PROTECTION.replace(r#""enforce_admins":{"enabled":true}"#, r#""enforce_admins":{"enabled":false}"#), "protection"),
        ("code-owner-review", PROTECTION.replace(r#""require_code_owner_reviews":true"#, r#""require_code_owner_reviews":false"#), "protection"),
        ("dismiss-stale-approvals", PROTECTION.replace(r#""dismiss_stale_reviews":true"#, r#""dismiss_stale_reviews":false"#), "protection"),
        ("last-push-approval", PROTECTION.replace(r#""require_last_push_approval":true"#, r#""require_last_push_approval":false"#), "protection"),
        ("strict-up-to-date", PROTECTION.replace(r#""strict":true"#, r#""strict":false"#), "protection"),
        ("no-force-push", PROTECTION.replace(r#""allow_force_pushes":{"enabled":false}"#, r#""allow_force_pushes":{"enabled":true}"#), "protection"),
        ("no-deletion", PROTECTION.replace(r#""allow_deletions":{"enabled":false}"#, r#""allow_deletions":{"enabled":true}"#), "protection"),
        ("required-approvals", PROTECTION.replace(r#""required_approving_review_count":1"#, r#""required_approving_review_count":0"#), "protection"),
        ("required-checks", PROTECTION.replace(r#""app_id":15368"#, r#""app_id":99"#), "protection"),
        ("required-checks", PROTECTION.replace("loam-hub-gate", "loam-hub-full-history-scan"), "protection"),
        ("required-checks", PROTECTION.replace(r#""required_status_checks":{"strict":true,"checks":[{"context":"loam-hub-gate","app_id":15368}]},"#, ""), "protection"),
        ("no-pr-bypass", PROTECTION.replace(r#""users":[]"#, r#""users":[{"login":"someone"}]"#), "protection"),
        ("ruleset-bypass", ruleset_with(team), "ruleset"),
        ("ruleset-bypass", ruleset_with(r#"{"actor_id":5,"actor_type":"RepositoryRole"}"#), "ruleset"),
        ("ruleset-bypass", ruleset_with(r#"{"actor_id":1,"actor_type":"DeployKey"}"#), "ruleset"),
        ("ruleset-bypass", ruleset_with(r#"{"actor_id":1,"actor_type":"Integration"}"#), "ruleset"),
        ("ruleset-bypass", RULESET.replace("active", "evaluate"), "ruleset"),
        ("ruleset-target", RULESET.replace("~DEFAULT_BRANCH", "refs/heads/other"), "ruleset"),
        ("ruleset-target", RULESET.replace(r#""target":"branch""#, r#""target":"tag""#), "ruleset"),
        ("actions-read-only/repo", r#"{"default_workflow_permissions":"write","can_approve_pull_request_reviews":false}"#.to_owned(), "actions-repo"),
        ("actions-no-pr-approve/repo", r#"{"default_workflow_permissions":"read","can_approve_pull_request_reviews":true}"#.to_owned(), "actions-repo"),
        ("actions-read-only/org", r#"{"default_workflow_permissions":"write","can_approve_pull_request_reviews":false}"#.to_owned(), "actions-org"),
        ("actions-no-pr-approve/org", r#"{"default_workflow_permissions":"read","can_approve_pull_request_reviews":true}"#.to_owned(), "actions-org"),
        ("codeowners-valid", r#"{"errors":[{"line":1}]}"#.to_owned(), "errors"),
        ("codeowners-rules", "/.claude/ @orgx/owners\n".to_owned(), "codeowners"),
        ("codeowners-rules", "* @orgx/owners\n/.claude/ @someone-else\n".to_owned(), "codeowners"),
        ("codeowners-rules", "* @someone-else\n".to_owned(), "codeowners"),
    ];
    for (name, body, kind) in cases {
        let w = World::new();
        github_org(&w);
        match kind {
            "protection" => w.gh("repos/orgx/hub/branches/main/protection", &body),
            "ruleset" => w.gh("repos/orgx/hub/rulesets/7", &body),
            "errors" => w.gh(ERRORS_PATH, &body),
            "actions-repo" => w.gh("repos/orgx/hub/actions/permissions/workflow", &body),
            "actions-org" => w.gh("orgs/orgx/actions/permissions/workflow", &body),
            _ => w.gh(CODEOWNERS_PATH, &body),
        }
        let o = w.run(&["check"]);
        let stdout = out(&o);
        assert_eq!(code(&o), 2, "{name}: {stdout}");
        assert!(
            stdout.contains(&format!("[drift] {name}")),
            "{name}: {stdout}"
        );
        assert!(stdout.contains("fix: "), "{name}: {stdout}");
    }
}

#[test]
fn a_scan_check_is_not_required_and_the_app_id_is_configurable() {
    // The clean fixture requires only the gate: no full-history scan check.
    let w = World::new();
    github_org(&w);
    assert!(!PROTECTION.contains("full-history"));
    assert_eq!(code(&w.run(&["check"])), 0);
    // A GitHub Enterprise Server app id.
    let w = World::new();
    github_org(&w);
    w.config(&ORG_CONFIG.replace(
        r#""admin_account""#,
        r#""actions_app_id":4242,"admin_account""#,
    ));
    w.gh(
        "repos/orgx/hub/branches/main/protection",
        &PROTECTION.replace("15368", "4242"),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
}

#[test]
fn ruleset_visibility_and_presence_are_not_assumed() {
    // Hidden bypass_actors is unknown, never an empty list.
    let w = World::new();
    github_org(&w);
    w.gh(
        "repos/orgx/hub/rulesets/7",
        &RULESET.replace(r#","bypass_actors":[]"#, ""),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] ruleset-bypass"));
    // No active ruleset applies: drift.
    let w = World::new();
    github_org(&w);
    w.gh("repos/orgx/hub/rules/branches/main", "[]");
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] ruleset-bypass"));
}

#[test]
fn github_repo_flags_and_protection_404_depend_on_admin_rights() {
    for (name, body) in [
        (
            "forks-disabled",
            r#"{"private":true,"default_branch":"main","allow_forking":true,"delete_branch_on_merge":true,"permissions":{"admin":true}}"#,
        ),
        (
            "delete-branch-on-merge",
            r#"{"private":true,"default_branch":"main","allow_forking":false,"delete_branch_on_merge":false,"permissions":{"admin":true}}"#,
        ),
    ] {
        let w = World::new();
        github_org(&w);
        w.gh("repos/orgx/hub", body);
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{name}");
        assert!(out(&o).contains(&format!("[drift] {name}")), "{name}");
    }
    let remove = |w: &World| {
        fs::remove_file(w.data().join(format!(
            "{}.json",
            sanitize("repos/orgx/hub/branches/main/protection")
        )))
        .unwrap();
    };
    let w = World::new();
    github_org(&w);
    remove(&w);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] branch-protection"));
    // A non-admin token cannot tell unprotected from hidden.
    let w = World::new();
    github_org(&w);
    remove(&w);
    w.gh("repos/orgx/hub", r#"{"private":true,"default_branch":"main","allow_forking":false,"delete_branch_on_merge":true,"permissions":{"admin":false}}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] branch-protection"));
    assert!(!out(&o).contains("[drift]"));
}

#[test]
fn branches_with_a_slash_are_encoded_and_bad_branches_are_refused() {
    let w = World::new();
    github_org(&w);
    w.config(&ORG_CONFIG.replace(
        r#""admin_account""#,
        r#""branch":"release/1","admin_account""#,
    ));
    w.gh("repos/orgx/hub/branches/release%2F1/protection", PROTECTION);
    w.gh(
        "repos/orgx/hub/rules/branches/release%2F1",
        r#"[{"ruleset_id":7}]"#,
    );
    w.gh(
        "repos/orgx/hub/rulesets/7",
        &RULESET.replace("~DEFAULT_BRANCH", "refs/heads/release/1"),
    );
    w.gh(
        "repos/orgx/hub/codeowners/errors?ref=release%2F1",
        r#"{"errors":[]}"#,
    );
    w.gh(
        "repos/orgx/hub/contents/.github/CODEOWNERS?ref=release%2F1",
        &format!("* @orgx/owners\n{}", codeowners_rules("@orgx/owners")),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    for bad in ["a..b", "a?b", "a#b"] {
        w.config(&ORG_CONFIG.replace(
            r#""admin_account""#,
            &format!(r#""branch":"{bad}","admin_account""#),
        ));
        assert_eq!(code(&w.run(&["check"])), 1, "{bad}");
    }
}

#[test]
fn identity_mismatch_drifts_and_stops_and_unreadable_identity_is_unknown() {
    let w = World::new();
    github_org(&w);
    w.gh("user", r#"{"login":"someone-else"}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] identity"));
    assert!(
        !w.calls().contains("protection"),
        "no read after a wrong identity"
    );

    let w = World::new();
    github_org(&w);
    w.gh_status("user", 403);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] identity"));
}

#[test]
fn all_unknown_never_passes_silently_and_allow_unknown_downgrades_only_unknown() {
    let w = World::new();
    github_org(&w);
    for entry in fs::read_dir(w.data()).unwrap() {
        let p = entry.unwrap().path();
        if p.file_name().unwrap().to_string_lossy() != "user.json" {
            fs::remove_file(p).unwrap();
        }
    }
    fs::write(w.data().join("default.status"), "403").unwrap();
    let o = w.run(&["check"]);
    let stdout = out(&o);
    assert_eq!(code(&o), 3, "{stdout}");
    assert!(stdout.contains("result: unknown"));
    assert!(!stdout.contains("[drift]"), "{stdout}");
    assert_eq!(
        stdout.matches("[ok]").count(),
        1,
        "only identity is ok: {stdout}"
    );
    let o = w.run(&["check", "--allow-unknown"]);
    assert_eq!(code(&o), 0);
    assert!(out(&o).contains("(allowed)"));

    let w = World::new();
    github_org(&w);
    w.gh(ERRORS_PATH, r#"{"errors":[{"line":1}]}"#);
    w.gh_status("repos/orgx/hub/actions/secrets", 403);
    assert_eq!(code(&w.run(&["check", "--allow-unknown"])), 2);
}

#[test]
fn missing_token_is_unknown_and_spawns_nothing() {
    let w = World::new();
    github_org(&w);
    let o = w.run_env(&["check"], &[("GH_TOKEN", "")]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] credentials"));
    assert!(w.calls().is_empty());
}

#[cfg(unix)]
#[test]
fn a_hung_forge_call_times_out_to_unknown_and_its_whole_tree_dies() {
    let w = World::new();
    github_org(&w);
    fs::write(w.data().join("hang"), "").unwrap();
    let started = std::time::Instant::now();
    let o = w.run_env(&["check"], &[("LOAM_HUB_CHECK_TIMEOUT_MS", "300")]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("timed out"));
    assert!(started.elapsed().as_secs() < 20);

    // A grandchild must not outlive the check.
    let w = World::new();
    github_org(&w);
    fs::write(w.data().join("hang-tree"), "").unwrap();
    let o = w.run_env(&["check"], &[("LOAM_HUB_CHECK_TIMEOUT_MS", "400")]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    let pid = fs::read_to_string(w.data().join("grandchild.pid")).unwrap();
    let pid = pid.trim();
    let mut alive = true;
    for _ in 0..50 {
        alive = Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        if !alive {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(!alive, "the grandchild {pid} survived the timeout");
}

// ------------------------------------------------------------- CODEOWNERS

#[test]
fn codeowners_are_read_in_githubs_order_and_an_error_stops_the_search() {
    // .github/ wins over the root file.
    let w = World::new();
    github_org(&w);
    w.gh(
        "repos/orgx/hub/contents/CODEOWNERS?ref=main",
        "* @someone-else\n",
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // Only a root file: used.
    let w = World::new();
    github_org(&w);
    fs::remove_file(w.data().join(format!("{}.json", sanitize(CODEOWNERS_PATH)))).unwrap();
    w.gh(
        "repos/orgx/hub/contents/CODEOWNERS?ref=main",
        &format!("* @orgx/owners\n{}", codeowners_rules("@orgx/owners")),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // A non-404 error on the first location is unknown, not a fall-through.
    let w = World::new();
    github_org(&w);
    w.gh_status(CODEOWNERS_PATH, 403);
    w.gh(
        "repos/orgx/hub/contents/CODEOWNERS?ref=main",
        &format!("* @orgx/owners\n{}", codeowners_rules("@orgx/owners")),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] codeowners-rules"));
    // None at all: drift. No owners configured: unknown.
    let w = World::new();
    github_org(&w);
    fs::remove_file(w.data().join(format!("{}.json", sanitize(CODEOWNERS_PATH)))).unwrap();
    assert_eq!(code(&w.run(&["check"])), 2);
    let w = World::new();
    github_org(&w);
    w.config(&ORG_CONFIG.replace(r#","owners":"@orgx/owners""#, ""));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] codeowners-rules"));
}

#[test]
fn stakes_line_mode_asserts_owner_rules_on_protected_and_high_stakes_paths() {
    let stakes = ORG_CONFIG.replace(
        r#""owners":"@orgx/owners""#,
        r#""owners":"@orgx/owners","mode":"stakes-line","high_stakes_paths":["/wiki/policies/","/wiki/finance.md"]"#,
    );
    let rules = codeowners_rules("@orgx/owners");
    let full = format!("{rules}/wiki/policies/ @orgx/owners\n/wiki/finance.md @orgx/owners\n");
    let w = World::new();
    github_org(&w);
    w.config(&stakes);
    w.gh(CODEOWNERS_PATH, &full);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));

    // The same file under the default full-review mode fails (no `*` rule).
    let w = World::new();
    github_org(&w);
    w.gh(CODEOWNERS_PATH, &full);
    assert!(out(&w.run(&["check"])).contains("[drift] codeowners-rules"));

    for (label, body) in [
        ("missing high-stakes path", rules.clone()),
        (
            "wrong owners",
            full.replace("/wiki/finance.md @orgx/owners", "/wiki/finance.md @someone"),
        ),
        (
            "missing protected path",
            full.replace("AGENTS.md @orgx/owners\n", ""),
        ),
        // A later rule overrides the owners rule for a protected path.
        (
            "later override of a protected path",
            format!("{full}/.claude/ @someone\n"),
        ),
        (
            "a narrower rule under an owned directory",
            format!("{full}/.claude/settings.json @x\n"),
        ),
        (
            "later override of a nested file",
            format!("{full}nested/ @someone\n"),
        ),
        (
            "later override of a high-stakes dir",
            format!("{full}/wiki/ @someone\n"),
        ),
    ] {
        let w = World::new();
        github_org(&w);
        w.config(&stakes);
        w.gh(CODEOWNERS_PATH, &body);
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{label}: {}", out(&o));
        assert!(out(&o).contains("[drift] codeowners-rules"), "{label}");
    }
}

// ----------------------------------------------------- GitHub restricted hub

const RESTRICTED_CONFIG: &str = r#"{"id":"client-secret-name","tier":"restricted","forge":"github","repo":"orgx/restricted","readers":["Alice"],"break_glass":["admin1"],"admin_account":"admin1"}"#;
const NO_ENTERPRISE: &str = r#"{"data":{"organization":{"enterpriseOwners":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}"#;

fn team(w: &World, slug: &str, members: &str, invitations: &str, children: &str) {
    w.gh(&format!("orgs/orgx/teams/{slug}/members"), members);
    w.gh(&format!("orgs/orgx/teams/{slug}/invitations"), invitations);
    w.gh(&format!("orgs/orgx/teams/{slug}/teams"), children);
}

fn github_restricted(w: &World) {
    w.config(RESTRICTED_CONFIG);
    w.gh("user", r#"{"login":"admin1"}"#);
    w.gh(
        "repos/orgx/restricted",
        r#"{"private":true,"visibility":"private","permissions":{"admin":true}}"#,
    );
    w.gh("orgs/orgx", r#"{"default_repository_permission":"none"}"#);
    w.gh("orgs/orgx/members?role=admin", r#"[{"login":"admin1"}]"#);
    w.gh("graphql", NO_ENTERPRISE);
    w.gh("orgs/orgx/security-managers", "[]");
    w.gh("orgs/orgx/organization-roles", r#"{"roles":[]}"#);
    w.gh(
        "repos/orgx/restricted/collaborators?affiliation=direct",
        r#"[{"login":"alice"}]"#,
    );
    w.gh(
        "repos/orgx/restricted/collaborators?affiliation=outside",
        "[]",
    );
    w.gh("repos/orgx/restricted/teams", "[]");
    w.gh("repos/orgx/restricted/invitations", "[]");
    w.gh("repos/orgx/restricted/keys", "[]");
    w.gh("orgs/orgx/installations", r#"{"installations":[]}"#);
    actions_ok(w, "orgx", "restricted");
    no_secrets(w, "orgx/restricted");
}

#[test]
fn clean_restricted_hub_passes_and_decoys_do_not_count() {
    let w = World::new();
    github_restricted(&w);
    w.gh(
        "orgs/orgx/installations",
        r#"{"installations":[
          {"id":1,"app_slug":"meta-app","repository_selection":"all","permissions":{"metadata":"read"}},
          {"id":2,"app_slug":"other-app","repository_selection":"selected","permissions":{"contents":"read"}}]}"#,
    );
    w.gh(
        "user/installations/2/repositories",
        r#"{"repositories":[{"full_name":"orgx/elsewhere"}]}"#,
    );
    let o = w.run(&["check", "--verbose"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    assert!(out(&o).contains("[ok] reader-set"));
}

#[test]
fn every_principal_class_that_extends_the_reader_set_is_drift_and_redacted() {
    let app = |id: u32, slug: &str, selection: &str, perms: &str| {
        format!(
            r#"{{"installations":[{{"id":{id},"app_slug":"{slug}","repository_selection":"{selection}","permissions":{perms}}}]}}"#
        )
    };
    let cases: Vec<(&str, String, String)> = vec![
        ("org-owners", "orgs/orgx/members?role=admin".into(), r#"[{"login":"admin1"},{"login":"owner-zed"}]"#.into()),
        ("enterprise", "graphql".into(), r#"{"data":{"organization":{"enterpriseOwners":{"nodes":[{"login":"ent-ed"}],"pageInfo":{"hasNextPage":false}}}}}"#.into()),
        ("org-roles", "orgs/orgx/organization-roles".into(), r#"{"roles":[{"id":5}]}"#.into()),
        ("collaborators", "repos/orgx/restricted/collaborators?affiliation=direct".into(), r#"[{"login":"alice"},{"login":"direct-dan"}]"#.into()),
        ("outside-collaborators", "repos/orgx/restricted/collaborators?affiliation=outside".into(), r#"[{"login":"outside-olly"}]"#.into()),
        ("teams", "repos/orgx/restricted/teams".into(), r#"[{"slug":"t1"}]"#.into()),
        ("security-managers", "orgs/orgx/security-managers".into(), r#"[{"slug":"sec"}]"#.into()),
        ("invitations", "repos/orgx/restricted/invitations".into(), r#"[{"invitee":{"login":"invited-ivy"}}]"#.into()),
        ("deploy-keys", "repos/orgx/restricted/keys".into(), r#"[{"title":"ci-key"}]"#.into()),
        ("app-all", "orgs/orgx/installations".into(), app(3, "bot-allrepo", "all", r#"{"contents":"read"}"#)),
        ("app-selected", "orgs/orgx/installations".into(), app(4, "bot-selected", "selected", r#"{"contents":"write"}"#)),
        ("app-pr-only", "orgs/orgx/installations".into(), app(3, "bot-pr", "all", r#"{"metadata":"read","pull_requests":"read"}"#)),
        ("app-issues-only", "orgs/orgx/installations".into(), app(3, "bot-issues", "all", r#"{"issues":"write"}"#)),
    ];
    let leaked = [
        ("org-owners", "owner-zed"),
        ("enterprise", "ent-ed"),
        ("org-roles", "role-user"),
        ("collaborators", "direct-dan"),
        ("outside-collaborators", "outside-olly"),
        ("teams", "nested-nina"),
        ("security-managers", "sec-sam"),
        ("invitations", "invited-ivy"),
        ("deploy-keys", "key:ci-key"),
        ("app-all", "app:bot-allrepo"),
        ("app-selected", "app:bot-selected"),
        ("app-pr-only", "app:bot-pr"),
        ("app-issues-only", "app:bot-issues"),
    ];
    for (class, path, body) in cases {
        let name = leaked.iter().find(|(c, _)| *c == class).unwrap().1;
        let w = World::new();
        github_restricted(&w);
        w.gh(&path, &body);
        w.gh(
            "orgs/orgx/organization-roles/5/users",
            r#"[{"login":"role-user"}]"#,
        );
        w.gh("orgs/orgx/organization-roles/5/teams", "[]");
        team(&w, "t1", "[]", "[]", r#"[{"slug":"t2"}]"#);
        team(&w, "t2", r#"[{"login":"nested-nina"}]"#, "[]", "[]");
        team(&w, "sec", r#"[{"login":"sec-sam"}]"#, "[]", "[]");
        w.gh(
            "user/installations/4/repositories",
            r#"{"repositories":[{"full_name":"orgx/restricted"}]}"#,
        );
        let o = w.run(&["check"]);
        let stdout = out(&o);
        assert_eq!(code(&o), 2, "{class}: {stdout}");
        assert!(stdout.contains("[drift] reader-set"), "{class}: {stdout}");
        assert!(stdout.contains("<restricted:1>"), "{class}: {stdout}");
        assert!(
            !stdout.contains(name),
            "{class} leaked by default: {stdout}"
        );
        assert!(
            !stdout.contains("client-secret-name") && !stdout.contains("alice"),
            "{stdout}"
        );
        let v = out(&w.run(&["check", "--verbose"]));
        assert!(v.contains(name), "{class} not named with --verbose: {v}");
    }
    // Pending team invitations count as readers.
    let w = World::new();
    github_restricted(&w);
    w.gh("repos/orgx/restricted/teams", r#"[{"slug":"t1"}]"#);
    team(&w, "t1", "[]", r#"[{"login":"pending-pat"}]"#, "[]");
    let o = w.run(&["check", "--verbose"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("pending-pat"));
}

#[test]
fn restricted_github_settings_and_unknowns() {
    let w = World::new();
    github_restricted(&w);
    w.gh("orgs/orgx", r#"{"default_repository_permission":"read"}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] base-permission"));

    let w = World::new();
    github_restricted(&w);
    w.gh(
        "repos/orgx/restricted",
        r#"{"private":true,"visibility":"internal","permissions":{"admin":true}}"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] private-repo"));

    let w = World::new();
    github_restricted(&w);
    w.gh(
        "repos/orgx/restricted/collaborators?affiliation=direct",
        "[]",
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("intended reader(s) cannot read"));

    let w = World::new();
    github_restricted(&w);
    w.gh_status("repos/orgx/restricted/keys", 403);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] readers/deploy-keys"));
    assert!(out(&o).contains("[unknown] reader-set"));

    // Enterprise owners: a failed or truncated query is unknown, and an
    // absent enterprise is read from the API, never assumed.
    for (label, body) in [
        ("errors", r#"{"errors":[{"message":"x"}],"data":null}"#),
        (
            "truncated",
            r#"{"data":{"organization":{"enterpriseOwners":{"nodes":[],"pageInfo":{"hasNextPage":true}}}}}"#,
        ),
        (
            "no page info",
            r#"{"data":{"organization":{"enterpriseOwners":{"nodes":[]}}}}"#,
        ),
    ] {
        let w = World::new();
        github_restricted(&w);
        w.gh("graphql", body);
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 3, "{label}: {}", out(&o));
        assert!(
            out(&o).contains("[unknown] readers/enterprise-owners"),
            "{label}"
        );
    }
    let w = World::new();
    github_restricted(&w);
    w.gh_status("graphql", 403);
    assert_eq!(code(&w.run(&["check"])), 3);
    // The query is a GraphQL read.
    let w = World::new();
    github_restricted(&w);
    assert_eq!(code(&w.run(&["check"])), 0);
    assert!(w.calls().contains("api graphql"));

    // An entry without a name is an error, not a silent drop.
    let w = World::new();
    github_restricted(&w);
    w.gh(
        "repos/orgx/restricted/collaborators?affiliation=direct",
        r#"[{"login":"alice"},{"id":7}]"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));

    let w = World::new();
    github_restricted(&w);
    w.gh(
        "repos/orgx/restricted/actions/secrets",
        r#"{"secrets":[{"name":"MANAGER_TOKEN"}]}"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] actions-secrets"));
    assert!(out(&o).contains("Attest by hand"));
    assert!(!out(&o).contains("MANAGER_TOKEN"));
    assert!(out(&w.run(&["check", "--verbose"])).contains("MANAGER_TOKEN"));
}

#[test]
fn paginated_replies_are_merged_and_a_mid_pagination_failure_is_unknown() {
    // Concatenated array pages.
    let w = World::new();
    github_restricted(&w);
    w.gh(
        "orgs/orgx/members?role=admin",
        r#"[{"login":"admin1"}][{"login":"page-two-pete"}]"#,
    );
    let o = w.run(&["check", "--verbose"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("page-two-pete"));
    // Concatenated object pages.
    let w = World::new();
    github_restricted(&w);
    w.gh(
        "repos/orgx/restricted/actions/secrets",
        r#"{"secrets":[]}{"secrets":[{"name":"LATE"}]}"#,
    );
    let o = w.run(&["check", "--verbose"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("LATE"));
    // The second page fails: nothing partial is trusted.
    let w = World::new();
    github_restricted(&w);
    w.gh_fail_after("orgs/orgx/members?role=admin", r#"[{"login":"admin1"}]"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] readers/org-owners"));
    assert!(out(&o).contains("[unknown] reader-set"));
}

#[test]
fn json_output_redacts_unless_verbose() {
    let w = World::new();
    github_restricted(&w);
    w.gh(
        "orgs/orgx/members?role=admin",
        r#"[{"login":"admin1"},{"login":"owner-zed"}]"#,
    );
    let o = w.run(&["check", "--json"]);
    assert_eq!(code(&o), 2);
    let text = out(&o);
    assert!(
        !text.contains("owner-zed") && !text.contains("client-secret-name"),
        "{text}"
    );
    let doc = loam::json::parse(&text).unwrap();
    assert_eq!(doc.get("status").and_then(|v| v.as_str()), Some("drift"));
    assert_eq!(
        doc.get("hubs")
            .unwrap()
            .at(0)
            .unwrap()
            .get("hub")
            .and_then(|v| v.as_str()),
        Some("<restricted:1>")
    );
    let verbose = out(&w.run(&["check", "--json", "--verbose"]));
    assert!(verbose.contains("owner-zed") && verbose.contains("client-secret-name"));
}

// ------------------------------------------------------ GitHub engagement hub

fn restricted_paths_json() -> String {
    let list: Vec<String> = protected_entries()
        .into_iter()
        .map(|l| {
            format!(
                "\"{}\"",
                if l.contains('/') {
                    format!("/{l}")
                } else {
                    l.to_owned()
                }
            )
        })
        .collect();
    format!("[{}]", list.join(","))
}

fn push_ruleset(paths: &str, enforcement: &str, bypass: &str) -> String {
    format!(
        r#"{{"target":"push","enforcement":"{enforcement}","rules":[{{"type":"file_path_restriction","parameters":{{"restricted_file_paths":{paths}}}}}],"bypass_actors":{bypass}}}"#
    )
}

const ENG_CONFIG: &str = r#"{"id":"eng","tier":"engagement","forge":"github","repo":"orgx/eng","owners":"@orgx/eng-owners","admin_account":"admin1"}"#;
const TEAM_BYPASS: &str = r#"[{"actor_id":42,"actor_type":"Team","bypass_mode":"always"}]"#;

fn github_engagement(w: &World, ruleset: &str) {
    w.config(ENG_CONFIG);
    w.gh("user", r#"{"login":"admin1"}"#);
    w.gh(
        "repos/orgx/eng",
        r#"{"private":true,"permissions":{"admin":true}}"#,
    );
    w.gh(
        "repos/orgx/eng/rulesets",
        r#"[{"id":3,"target":"push"},{"id":4,"target":"branch"}]"#,
    );
    w.gh("repos/orgx/eng/rulesets/3", ruleset);
    w.gh("orgs/orgx/teams/eng-owners", r#"{"id":42}"#);
    actions_ok(w, "orgx", "eng");
    no_secrets(w, "orgx/eng");
}

#[test]
fn engagement_hub_needs_a_push_ruleset_with_only_the_owners_team_bypassing() {
    let w = World::new();
    github_engagement(
        &w,
        &push_ruleset(&restricted_paths_json(), "active", TEAM_BYPASS),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));

    for (name, ruleset) in [
        (
            "protected-path-ruleset",
            push_ruleset(r#"["/.claude/"]"#, "active", TEAM_BYPASS),
        ),
        (
            "protected-path-ruleset",
            push_ruleset(&restricted_paths_json(), "evaluate", TEAM_BYPASS),
        ),
        (
            "protected-path-bypass",
            push_ruleset(
                &restricted_paths_json(),
                "active",
                r#"[{"actor_id":42,"actor_type":"Team"},{"actor_id":1,"actor_type":"RepositoryRole"}]"#,
            ),
        ),
        (
            "protected-path-bypass",
            push_ruleset(
                &restricted_paths_json(),
                "active",
                r#"[{"actor_id":7,"actor_type":"Team"}]"#,
            ),
        ),
        (
            "protected-path-bypass",
            push_ruleset(&restricted_paths_json(), "active", "[]"),
        ),
    ] {
        let w = World::new();
        github_engagement(&w, &ruleset);
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{name}: {}", out(&o));
        assert!(
            out(&o).contains(&format!("[drift] {name}")),
            "{name}: {}",
            out(&o)
        );
    }
    // Hidden bypass actors are unknown.
    let w = World::new();
    github_engagement(
        &w,
        &push_ruleset(&restricted_paths_json(), "active", "[]")
            .replace(r#","bypass_actors":[]"#, ""),
    );
    assert_eq!(code(&w.run(&["check"])), 3);
    // No owners team configured: the bypass cannot be verified.
    let w = World::new();
    github_engagement(
        &w,
        &push_ruleset(&restricted_paths_json(), "active", TEAM_BYPASS),
    );
    w.config(&ENG_CONFIG.replace(r#""owners":"@orgx/eng-owners","#, ""));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] protected-path-bypass"));
}

// ------------------------------------------------------------- Azure DevOps

const G1: &str = "Microsoft.TeamFoundation.Identity;g1";
const U1: &str = "Microsoft.TeamFoundation.Identity;u1";
const AZ_ORG_CONFIG: &str = r#"{"id":"ado-org","tier":"org","forge":"azure-devops","repo":"orgz/projz/hubrepo","owners":"Hub Owners","admin_account":"admin@example.invalid"}"#;
const MIN_ID: &str = "fa4e907d-c16b-4a4c-9dfa-4906e5d171dd";
const BUILD_ID: &str = "0609b952-1397-4640-95ec-e00a01b2c241";
const REQ_ID: &str = "fd2167ab-b0be-447a-8ec8-39368250530e";

fn patterns_json() -> String {
    let list: Vec<String> = protected_entries()
        .iter()
        .map(|l| format!("\"/{l}\""))
        .collect();
    format!("[{}]", list.join(","))
}

fn policies(min: &str, build: &str, reqs: &[String]) -> String {
    let scope = r#""scope":[{"repositoryId":"R1","refName":"refs/heads/main"}]"#;
    let mut list = vec![
        format!(
            r#"{{"isEnabled":true,"isBlocking":true,"type":{{"id":"{MIN_ID}"}},"settings":{{{min},{scope}}}}}"#
        ),
        format!(
            r#"{{"isEnabled":true,"isBlocking":true,"type":{{"id":"{BUILD_ID}"}},"settings":{{{build},{scope}}}}}"#
        ),
    ];
    for req in reqs {
        list.push(format!(r#"{{"isEnabled":true,"isBlocking":true,"type":{{"id":"{REQ_ID}"}},"settings":{{{req},{scope}}}}}"#));
    }
    format!(r#"{{"value":[{}]}}"#, list.join(","))
}

const MIN_OK: &str = r#""minimumApproverCount":1,"creatorVoteCounts":false,"resetOnSourcePush":true,"blockLastPusherVote":true,"requireVoteOnLastIteration":true,"allowDownvotes":false"#;
const BUILD_OK: &str =
    r#""buildDefinitionId":3,"validDuration":0.0,"queueOnSourceUpdateOnly":false"#;
const REQ_ALL: &str = r#""requiredReviewerIds":["rev1"],"creatorVoteCounts":false"#;

fn req_paths() -> String {
    format!(
        r#""requiredReviewerIds":["rev1"],"creatorVoteCounts":false,"filenamePatterns":{}"#,
        patterns_json()
    )
}

fn ace(descriptor: &str, allow: i64, deny: i64) -> String {
    format!(r#""{descriptor}":{{"descriptor":"{descriptor}","allow":{allow},"deny":{deny}}}"#)
}

fn acl(token: &str, inherit: Option<bool>, aces: &[String]) -> String {
    let inherit = inherit
        .map(|b| format!(r#""inheritPermissions":{b},"#))
        .unwrap_or_default();
    format!(
        r#"{{"token":"{token}",{inherit}"acesDictionary":{{{}}}}}"#,
        aces.join(",")
    )
}

fn acls(list: &[String]) -> String {
    format!(r#"{{"value":[{}]}}"#, list.join(","))
}

fn identity(descriptor: &str, account: &str) -> String {
    let account = account.replace('\\', "\\\\");
    format!(
        r#"{{"descriptor":"{descriptor}","isContainer":false,"properties":{{"Account":{{"$value":"{account}"}}}}}}"#
    )
}

fn group(descriptor: &str, name: &str, members: &[&str]) -> String {
    let name = name.replace('\\', "\\\\");
    let members: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
    format!(
        r#"{{"descriptor":"{descriptor}","isContainer":true,"providerDisplayName":"{name}","members":[{}]}}"#,
        members.join(",")
    )
}

fn ims(entries: &[String]) -> String {
    format!(r#"{{"value":[{}]}}"#, entries.join(","))
}

fn azure_common(w: &World, config: &str) {
    w.config(config);
    w.az(
        "connectionData",
        r#"{"authenticatedUser":{"properties":{"Account":{"$value":"admin@example.invalid"}}}}"#,
    );
    w.az("projects", r#"{"id":"P1","visibility":"private"}"#);
    w.az(
        "git_repositories",
        r#"{"id":"R1","defaultBranch":"refs/heads/main"}"#,
    );
}

const SETTINGS_OK: &str = r#"{"enforceJobAuthScope":true,"enforceJobAuthScopeForReleases":true,"enforceReferencedRepoScopedToken":true,"disableClassicBuildPipelineCreation":true,"disableClassicReleasePipelineCreation":true}"#;

fn azure_org(w: &World) {
    azure_common(w, AZ_ORG_CONFIG);
    w.az(
        "policy_configurations",
        &policies(MIN_OK, BUILD_OK, &[REQ_ALL.to_owned()]),
    );
    w.az(
        "build_definitions",
        r#"{"value":[{"id":3,"name":"loam-hub-gate","repository":{"id":"R1"}}]}"#,
    );
    w.az("build_generalsettings", SETTINGS_OK);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R1", Some(false), &[ace(G1, 2, 0)])]),
    );
    w.az(
        "identities",
        &ims(&[
            r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned(),
            r#"{"id":"rev2","providerDisplayName":"[projz]\\Somebody Else"}"#.to_owned(),
        ]),
    );
}

#[test]
fn clean_azure_org_hub_passes_and_uses_only_get() {
    let w = World::new();
    azure_org(&w);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    let calls = w.calls();
    assert!(calls.contains("rest --method get"));
    assert!(!calls.contains("devops invoke"));
    assert!(!calls.contains("login") && !calls.contains("post") && !calls.contains("patch"));
    assert!(!out(&o).contains(AZ_TOKEN));
}

#[test]
fn azure_org_drift_is_reported() {
    let cases: Vec<(&str, String, &str)> = vec![
        ("min-reviewers", policies(&MIN_OK.replace(r#""minimumApproverCount":1"#, r#""minimumApproverCount":0"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        ("reset-votes-on-push", policies(&MIN_OK.replace(r#""resetOnSourcePush":true"#, r#""resetOnSourcePush":false"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        ("creator-vote", policies(&MIN_OK.replace(r#""creatorVoteCounts":false"#, r#""creatorVoteCounts":true"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        ("last-pusher-vote", policies(&MIN_OK.replace(r#""blockLastPusherVote":true"#, r#""blockLastPusherVote":false"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        ("last-iteration-vote", policies(&MIN_OK.replace(r#""requireVoteOnLastIteration":true"#, r#""requireVoteOnLastIteration":false"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        ("no-downvote-completion", policies(&MIN_OK.replace(r#""allowDownvotes":false"#, r#""allowDownvotes":true"#), BUILD_OK, &[REQ_ALL.into()]), "policy"),
        // Every automatically-included-reviewers policy is checked.
        ("creator-vote/auto-reviewers", policies(MIN_OK, BUILD_OK, &[REQ_ALL.into(), req_paths().replace(r#""creatorVoteCounts":false"#, r#""creatorVoteCounts":true"#)]), "policy"),
        ("build-immediate", policies(MIN_OK, r#""buildDefinitionId":3,"validDuration":720.0,"queueOnSourceUpdateOnly":false"#, &[REQ_ALL.into()]), "policy"),
        ("build-immediate", policies(MIN_OK, r#""buildDefinitionId":3,"validDuration":0.0,"queueOnSourceUpdateOnly":true"#, &[REQ_ALL.into()]), "policy"),
        ("required-build", policies(MIN_OK, r#""buildDefinitionId":99,"validDuration":0,"queueOnSourceUpdateOnly":false"#, &[REQ_ALL.into()]), "policy"),
        ("protected-path-policy", policies(MIN_OK, BUILD_OK, &[r#""requiredReviewerIds":["rev1"],"creatorVoteCounts":false,"filenamePatterns":["/.claude/*"]"#.into()]), "policy"),
        ("all-paths-owners-policy", policies(MIN_OK, BUILD_OK, &[req_paths()]), "policy"),
        ("protected-path-policy", policies(MIN_OK, BUILD_OK, &[r#""requiredReviewerIds":[],"creatorVoteCounts":false"#.into()]), "policy"),
        ("all-paths-owners-policy", policies(MIN_OK, BUILD_OK, &[REQ_ALL.replace("rev1", "rev2")]), "policy"),
        ("no-bypass", acls(&[acl("repoV2/P1/R1", Some(true), &[ace(G1, 32770, 0)])]), "acl"),
        ("no-bypass", acls(&[acl("repoV2/P1", None, &[ace(G1, 130, 0)])]), "acl"),
        ("no-bypass", acls(&[acl("repoV2", None, &[ace(G1, 128, 0)])]), "acl"),
        ("no-bypass", acls(&[acl("repoV2/P1/R1/refs/heads/6d00610069006e00", None, &[ace(G1, 128, 0)])]), "acl"),
        ("no-force-push", acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 8, 0)])]), "acl"),
    ];
    for (name, body, kind) in cases {
        let w = World::new();
        azure_org(&w);
        if kind == "policy" {
            w.az("policy_configurations", &body);
        } else {
            w.az("accesscontrollists_repoV2", &body);
        }
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{name}: {}", out(&o));
        assert!(
            out(&o).contains(&format!("[drift] {name}")),
            "{name}: {}",
            out(&o)
        );
    }
    // Definition built from another repository; missing repository is unknown.
    let w = World::new();
    azure_org(&w);
    w.az(
        "build_definitions",
        r#"{"value":[{"id":3,"name":"loam-hub-gate","repository":{"id":"R9"}}]}"#,
    );
    assert!(out(&w.run(&["check"])).contains("[drift] required-build-repo"));
    w.az(
        "build_definitions",
        r#"{"value":[{"id":3,"name":"loam-hub-gate"}]}"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3);
    assert!(out(&o).contains("[unknown] required-build-repo"));
    // A policy missing entirely is drift, and so is a wrong identity.
    let w = World::new();
    azure_org(&w);
    w.az("policy_configurations", r#"{"value":[]}"#);
    assert_eq!(code(&w.run(&["check"])), 2);
    let w = World::new();
    azure_org(&w);
    w.az(
        "connectionData",
        r#"{"authenticatedUser":{"properties":{"Account":{"$value":"x@example.invalid"}}}}"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] identity"));
    // No owners configured: the reviewers cannot be verified.
    let w = World::new();
    azure_org(&w);
    w.config(&AZ_ORG_CONFIG.replace(r#""owners":"Hub Owners","#, ""));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] all-paths-owners-policy"));
}

#[test]
fn azure_acl_chain_model_inheritance_deny_and_other_repos() {
    // Another repo's token never counts.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R2", None, &[ace(G1, 32768 | 128 | 8, 0)])]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // An explicit Allow on the repo beats a Deny inherited from the project.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1", None, &[ace(G1, 0, 128)]),
            acl("repoV2/P1/R1", Some(true), &[ace(G1, 128, 0)]),
        ]),
    );
    assert!(out(&w.run(&["check"])).contains("[drift] no-bypass"));
    // A Deny at the same token as an Allow wins.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 128, 128)])]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // A child Deny beats an inherited Allow.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1", None, &[ace(G1, 128, 0)]),
            acl("repoV2/P1/R1", Some(true), &[ace(G1, 0, 128)]),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // Breaking inheritance drops the ancestor's grant.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2", None, &[ace(G1, 128, 0)]),
            acl("repoV2/P1/R1", Some(false), &[ace(U1, 2, 0)]),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // Another branch's Deny or inheritance-off never clears a repo-level grant.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R1", None, &[ace(G1, 8, 0)]),
            acl(
                "repoV2/P1/R1/refs/heads/6f007400680065007200",
                Some(false),
                &[ace(G1, 0, 8)],
            ),
        ]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("[drift] no-force-push"));
    // The hub branch's own token is part of the chain: a Deny there wins.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R1", None, &[ace(G1, 8, 0)]),
            acl(
                "repoV2/P1/R1/refs/heads/6d00610069006e00",
                None,
                &[ace(G1, 0, 8)],
            ),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // A branch with a slash is hex-encoded segment by segment.
    w.config(&AZ_ORG_CONFIG.replace(
        r#""admin_account""#,
        r#""branch":"release/1","admin_account""#,
    ));
    w.az(
        "policy_configurations",
        &policies(MIN_OK, BUILD_OK, &[REQ_ALL.to_owned()])
            .replace("refs/heads/main", "refs/heads/release/1"),
    );
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R1", None, &[ace(G1, 8, 0)]),
            acl(
                "repoV2/P1/R1/refs/heads/720065006c006500610073006500/3100",
                None,
                &[ace(G1, 0, 8)],
            ),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
}

#[test]
fn azure_path_policy_exclusions_and_scoped_owners() {
    // `/*` with an exclusion that drops a protected path does not cover it.
    let w = World::new();
    azure_org(&w);
    w.az(
"policy_configurations",
        &policies(
            MIN_OK,
            BUILD_OK,
            &[r#""requiredReviewerIds":["rev1"],"creatorVoteCounts":false,"filenamePatterns":["/*","!/.claude/*"]"#.to_owned()],
        ),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("[drift] protected-path-policy"));
    assert!(out(&o).contains("[drift] all-paths-owners-policy"));
    // An exclusion of something unprotected is fine for the protected paths
    // (but the policy no longer covers all paths).
    w.az(
"policy_configurations",
        &policies(
            MIN_OK,
            BUILD_OK,
            &[
                REQ_ALL.to_owned(),
                r#""requiredReviewerIds":["rev1"],"creatorVoteCounts":false,"filenamePatterns":["/*","!/docs/*"]"#.to_owned(),
            ],
        ),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // An owners value with a scope must match the whole name.
    let w = World::new();
    azure_org(&w);
    w.config(&AZ_ORG_CONFIG.replace(
        r#""owners":"Hub Owners""#,
        r#""owners":"[projz]\\Hub Owners""#,
    ));
    assert_eq!(code(&w.run(&["check"])), 0);
    w.config(&AZ_ORG_CONFIG.replace(
        r#""owners":"Hub Owners""#,
        r#""owners":"[elsewhere]\\Hub Owners""#,
    ));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("[drift] all-paths-owners-policy"));
}

#[test]
fn ghe_cloud_hosts_use_gh_token() {
    let w = World::new();
    github_org(&w);
    w.config(&ORG_CONFIG.replace(
        r#""repo":"orgx/hub""#,
        r#""host":"acme.ghe.com","repo":"orgx/hub""#,
    ));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    assert!(w.calls().contains("--hostname acme.ghe.com"));
}

#[test]
fn azure_edit_policies_and_build_service_and_ci_settings_on_the_org_hub() {
    // Edit policies belongs to the owners group alone.
    let owners = group(G1, "[projz]\\Hub Owners", &[]);
    let other = group(
        "Microsoft.TeamFoundation.Identity;g2",
        "[projz]\\Contributors",
        &[],
    );
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 2048, 0)])]),
    );
    w.az(
        "identities",
        &ims(&[
            owners.clone(),
            r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned(),
        ]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            None,
            &[
                ace(G1, 2048, 0),
                ace("Microsoft.TeamFoundation.Identity;g2", 2048, 0),
            ],
        )]),
    );
    w.az(
        "identities",
        &ims(&[
            owners,
            other,
            r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned(),
        ]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] edit-policies"));

    // Build Service identities: by descriptor type and by `Build\` prefix.
    for (label, entry) in [
        ("service identity", r#"{"descriptor":"Microsoft.TeamFoundation.ServiceIdentity;b1","isContainer":false,"providerDisplayName":"Project Build Service (orgz)"}"#.to_owned()),
        ("account prefix", r#"{"descriptor":"Microsoft.TeamFoundation.Identity;b1","isContainer":false,"properties":{"Account":{"$value":"Build\\0000"}}}"#.to_owned()),
        ("display prefix", r#"{"descriptor":"Microsoft.TeamFoundation.Identity;b1","isContainer":false,"providerDisplayName":"Build\\0001"}"#.to_owned()),
    ] {
        let member = if label == "service identity" {
            "Microsoft.TeamFoundation.ServiceIdentity;b1"
        } else {
            "Microsoft.TeamFoundation.Identity;b1"
        };
        let w = World::new();
        azure_org(&w);
        w.az(
"accesscontrollists_repoV2", &acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 16384, 0)])]));
        w.az(
"identities", &ims(&[
            group(G1, "[projz]\\Pr Contributors", &[member]),
            entry,
            r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned(),
        ]));
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{label}: {}", out(&o));
        assert!(out(&o).contains("[drift] build-service-no-pr-contribute"), "{label}");
    }
    // A plain user whose name merely says "Build Service" is not one.
    let w = World::new();
    azure_org(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R1", None, &[ace(U1, 16384, 0)])]),
    );
    w.az(
        "identities",
        &ims(&[
            identity(U1, "build.service@example.invalid"),
            r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned(),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);

    // CI-pivot settings are checked on the org hub too.
    for (name, from, to) in [
        (
            "job-scope-build",
            r#""enforceJobAuthScope":true"#,
            r#""enforceJobAuthScope":false"#,
        ),
        (
            "job-scope-release",
            r#""enforceJobAuthScopeForReleases":true"#,
            r#""enforceJobAuthScopeForReleases":false"#,
        ),
        (
            "protect-yaml-repos",
            r#""enforceReferencedRepoScopedToken":true"#,
            r#""enforceReferencedRepoScopedToken":false"#,
        ),
        (
            "no-classic-build",
            r#""disableClassicBuildPipelineCreation":true"#,
            r#""disableClassicBuildPipelineCreation":false"#,
        ),
        (
            "no-classic-release",
            r#""disableClassicReleasePipelineCreation":true"#,
            r#""disableClassicReleasePipelineCreation":false"#,
        ),
    ] {
        let w = World::new();
        azure_org(&w);
        w.az("build_generalsettings", &SETTINGS_OK.replace(from, to));
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{name}");
        assert!(out(&o).contains(&format!("[drift] {name}")), "{name}");
    }
}

const AZ_RESTRICTED_CONFIG: &str = r#"{"id":"ado-r","tier":"restricted","forge":"azure-devops","repo":"orgz/projr/restrepo","readers":["alice@example.invalid"],"break_glass":["admin@example.invalid"],"admin_account":"admin@example.invalid"}"#;
const PCA_ID: &str = "Microsoft.TeamFoundation.Identity;pca";
const U0: &str = "Microsoft.TeamFoundation.Identity;u0";

fn identities(extra: &[String]) -> String {
    let mut all = vec![
        group(G1, "[projr]\\Restricted Readers", &[U1]),
        identity(U1, "alice@example.invalid"),
        format!(
            r#"{{"descriptor":"{PCA_ID}","subjectDescriptor":"vssgp.pca","isContainer":true,"providerDisplayName":"[orgz]\\Project Collection Administrators","members":["{U0}"]}}"#
        ),
        identity(U0, "admin@example.invalid"),
    ];
    all.extend(extra.iter().cloned());
    ims(&all)
}

const GRAPH_GROUPS: &str = r#"{"value":[{"principalName":"[orgz2]\\Project Collection Administrators","descriptor":"vssgp.decoy"},{"principalName":"[orgz]\\Project Collection Administrators","descriptor":"vssgp.pca"}]}"#;

fn azure_restricted(w: &World) {
    azure_common(w, AZ_RESTRICTED_CONFIG);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl("repoV2/P1/R1", Some(false), &[ace(G1, 2, 0)])]),
    );
    w.az("identities", &identities(&[]));
    w.az("graph_groups", GRAPH_GROUPS);
    w.az("build_generalsettings", SETTINGS_OK);
    w.az("build_definitions", r#"{"value":[]}"#);
}

#[test]
fn clean_azure_restricted_hub_passes_and_uses_the_right_descriptor_parameters() {
    let w = World::new();
    azure_restricted(&w);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    let calls = w.calls();
    // Identity descriptors in `descriptors=`, graph descriptors in
    // `subjectDescriptors=`, and the PCA group matched exactly by org.
    assert!(
        calls.contains("descriptors=Microsoft.TeamFoundation.Identity%3Bg1"),
        "{calls}"
    );
    assert!(calls.contains("subjectDescriptors=vssgp.pca"), "{calls}");
    assert!(!calls.contains("vssgp.decoy"), "{calls}");
    assert!(!calls.contains("descriptors=vssgp"), "{calls}");
}

#[test]
fn azure_restricted_drift_and_unknown_classes() {
    // Extra member through a group, redacted by default.
    let w = World::new();
    azure_restricted(&w);
    w.az(
        "identities",
        &identities(&[identity(
            "Microsoft.TeamFoundation.Identity;ux",
            "extra-eve@example.invalid",
        )])
        .replace(
            &format!(r#""members":["{U1}"]"#),
            &format!(r#""members":["{U1}","Microsoft.TeamFoundation.Identity;ux"]"#),
        ),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("<restricted:1>") && !out(&o).contains("extra-eve"));
    assert!(out(&w.run(&["check", "--verbose"])).contains("extra-eve"));

    // Project Readers inherited into the repo, with a collection-level grant too.
    let w = World::new();
    azure_restricted(&w);
    let g2 = "Microsoft.TeamFoundation.Identity;g2";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1", None, &[ace(g2, 2, 0)]),
            acl("repoV2/P1/R1", Some(true), &[ace(G1, 2, 0)]),
        ]),
    );
    w.az(
        "identities",
        &identities(&[
            group(
                g2,
                "[projr]\\Readers",
                &["Microsoft.TeamFoundation.Identity;u2"],
            ),
            identity(
                "Microsoft.TeamFoundation.Identity;u2",
                "reader-rita@example.invalid",
            ),
        ]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] inheritance") && out(&o).contains("[drift] reader-set"));
    // A collection-level grant reaches the repo while inheritance is on.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2", None, &[ace(g2, 2, 0)]),
            acl("repoV2/P1/R1", Some(true), &[ace(G1, 2, 0)]),
        ]),
    );
    assert!(out(&w.run(&["check"])).contains("[drift] reader-set"));
    // Another repo's grants are not this repo's readers.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R2", None, &[ace(g2, 2, 0)]),
            acl("repoV2/P1/R1", Some(false), &[ace(G1, 2, 0)]),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);

    // A Deny removes a member that a group would otherwise grant.
    let w = World::new();
    azure_restricted(&w);
    let g3 = "Microsoft.TeamFoundation.Identity;g3";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(g3, 0, 2)],
        )]),
    );
    w.az("identities", &identities(&[group(g3, "deny", &[U1])]));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("intended reader(s) cannot read"));
    // An explicit child Allow beats a Deny inherited from the project.
    let w = World::new();
    azure_restricted(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1", None, &[ace(G1, 0, 2)]),
            acl("repoV2/P1/R1", Some(true), &[ace(G1, 2, 0)]),
        ]),
    );
    assert_eq!(
        code(&w.run(&["check"])),
        0,
        "alice keeps Read through the child Allow"
    );

    // Deny is judged per user over the user and every group they are in: a
    // Deny on a group at the project does not beat the user's own repo Allow.
    let w = World::new();
    azure_restricted(&w);
    let g3 = "Microsoft.TeamFoundation.Identity;g3";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1", None, &[ace(g3, 0, 2)]),
            acl("repoV2/P1/R1", Some(true), &[ace(U1, 2, 0)]),
        ]),
    );
    w.az("identities", &identities(&[group(g3, "denied", &[U1])]));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    // The same Deny at the same token as the user's Allow does win.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(U1, 2, 0), ace(g3, 0, 2)],
        )]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    assert!(out(&o).contains("intended reader(s) cannot read"));
    // Another branch's inheritance-off does not touch Read at the repo.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R1", Some(false), &[ace(G1, 2, 0)]),
            acl(
                "repoV2/P1/R1/refs/heads/6f007400680065007200",
                Some(false),
                &[ace(g3, 0, 2)],
            ),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);

    // PCA members read regardless of any Deny: an extra PCA member is drift,
    // and a Deny on the PCA group does not remove the admin from R.
    let w = World::new();
    azure_restricted(&w);
    let ux = "Microsoft.TeamFoundation.Identity;u9";
    w.az(
        "identities",
        &identities(&[identity(ux, "pca-pete@example.invalid")]).replace(
            &format!(r#""members":["{U0}"]"#),
            &format!(r#""members":["{U0}","{ux}"]"#),
        ),
    );
    assert!(out(&w.run(&["check"])).contains("[drift] reader-set"));
    let w = World::new();
    azure_restricted(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(PCA_ID, 0, 2)],
        )]),
    );
    assert_eq!(code(&w.run(&["check"])), 0, "PCA cannot be denied");

    // Build Service identity with Read (descriptor type, then Build\ prefix).
    for entry in [
        r#"{"descriptor":"Microsoft.TeamFoundation.ServiceIdentity;b1","isContainer":false,"providerDisplayName":"Project Build Service (orgz)"}"#.to_owned(),
        r#"{"descriptor":"Microsoft.TeamFoundation.ServiceIdentity;b1","isContainer":false,"properties":{"Account":{"$value":"Build\\0000"}}}"#.to_owned(),
    ] {
        let w = World::new();
        azure_restricted(&w);
        w.az(
"identities", &identities(&[entry]).replace(&format!(r#""members":["{U1}"]"#), &format!(r#""members":["{U1}","Microsoft.TeamFoundation.ServiceIdentity;b1"]"#)));
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{}", out(&o));
        assert!(out(&o).contains("[drift] build-service-denied"));
    }

    // Unresolvable group: unknown, never ok.
    let w = World::new();
    azure_restricted(&w);
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[
                ace(G1, 2, 0),
                ace("Microsoft.TeamFoundation.Identity;zzz", 2, 0),
            ],
        )]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(
        out(&o).contains("[unknown] readers/unresolved-groups")
            && out(&o).contains("[unknown] reader-set")
    );
    // An Entra-backed group is unresolved even with `members: []`.
    let w = World::new();
    azure_restricted(&w);
    let entra = "Microsoft.TeamFoundation.Identity;entra1";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(entra, 2, 0)],
        )]),
    );
    w.az(
"identities", &identities(&[format!(r#"{{"descriptor":"{entra}","subjectDescriptor":"aadgp.entra1","isContainer":true,"providerDisplayName":"[TEAM FOUNDATION]\\Entra group","members":[]}}"#)]));
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] readers/unresolved-groups"));

    // CI-pivot and project settings.
    for (name, from, to) in [
        (
            "job-scope-build",
            r#""enforceJobAuthScope":true"#,
            r#""enforceJobAuthScope":false"#,
        ),
        (
            "protect-yaml-repos",
            r#""enforceReferencedRepoScopedToken":true"#,
            r#""enforceReferencedRepoScopedToken":false"#,
        ),
        (
            "no-classic-release",
            r#""disableClassicReleasePipelineCreation":true"#,
            r#""disableClassicReleasePipelineCreation":false"#,
        ),
    ] {
        let w = World::new();
        azure_restricted(&w);
        w.az("build_generalsettings", &SETTINGS_OK.replace(from, to));
        let o = w.run(&["check"]);
        assert_eq!(code(&o), 2, "{name}");
        assert!(out(&o).contains(&format!("[drift] {name}")), "{name}");
    }
    let w = World::new();
    azure_restricted(&w);
    w.az("build_definitions", r#"{"value":[{"id":1,"name":"p"}]}"#);
    assert!(out(&w.run(&["check"])).contains("[drift] no-pipelines"));
    let w = World::new();
    azure_restricted(&w);
    w.az("projects", r#"{"id":"P1","visibility":"public"}"#);
    assert!(out(&w.run(&["check"])).contains("[drift] private-project"));
}

#[test]
fn azure_engagement_is_unknown_unless_it_opts_into_required_prs() {
    let eng = r#"{"id":"ado-eng","tier":"engagement","forge":"azure-devops","repo":"orgz/projz/engrepo","owners":"Hub Owners","admin_account":"admin@example.invalid"}"#;
    let w = World::new();
    azure_common(&w, eng);
    w.az("accesscontrollists_repoV2", r#"{"value":[]}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] protected-path-rule"));
    assert!(out(&o).contains("cannot restrict direct pushes by path"));
    assert_eq!(code(&w.run(&["check", "--allow-unknown"])), 0);

    let with_pr = eng.replace(
        r#""admin_account""#,
        r#""engagement_requires_pr":true,"admin_account""#,
    );
    let w = World::new();
    azure_common(&w, &with_pr);
    w.az(
        "policy_configurations",
        &policies(MIN_OK, BUILD_OK, &[req_paths()]),
    );
    w.az(
        "identities",
        &ims(&[r#"{"id":"rev1","providerDisplayName":"[projz]\\Hub Owners"}"#.to_owned()]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    assert!(out(&o).contains("[ok] pr-required"));

    let w = World::new();
    azure_common(&w, &with_pr);
    w.az("policy_configurations", r#"{"value":[]}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] pr-required"));
}

// ------------------------------------------- plan-gated features, default branch

#[test]
fn plan_gated_protection_and_rulesets_are_drift_but_other_403s_stay_unknown() {
    let w = World::new();
    github_org(&w);
    w.gh_plan_gated("repos/orgx/hub/branches/main/protection");
    w.gh_plan_gated("repos/orgx/hub/rules/branches/main");
    let o = w.run(&["check"]);
    let stdout = out(&o);
    assert_eq!(code(&o), 2, "{stdout}");
    for name in [
        "enforce-admins",
        "code-owner-review",
        "dismiss-stale-approvals",
        "last-push-approval",
        "strict-up-to-date",
        "no-force-push",
        "no-deletion",
        "required-approvals",
        "required-checks",
        "no-pr-bypass",
        "ruleset-bypass",
        "ruleset-target",
    ] {
        assert!(
            stdout.contains(&format!("[drift] {name}")),
            "{name}: {stdout}"
        );
    }
    assert!(
        stdout.contains("upgrade to GitHub Team or Enterprise"),
        "{stdout}"
    );
    assert!(!stdout.contains("[unknown]"), "{stdout}");
    // Rulesets alone can be the gated feature.
    let w = World::new();
    github_org(&w);
    w.gh_plan_gated("repos/orgx/hub/rules/branches/main");
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2);
    assert!(out(&o).contains("[drift] ruleset-bypass"));
    // A plain 403 is still a token problem, not a plan problem.
    let w = World::new();
    github_org(&w);
    w.gh_status("repos/orgx/hub/branches/main/protection", 403);
    w.gh_status("repos/orgx/hub/rules/branches/main", 403);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] enforce-admins"));
    assert!(!out(&o).contains("[drift]"));
}

#[test]
fn the_default_branch_comes_from_the_repo_when_not_configured() {
    // The repo's default is `trunk`: every branch-scoped read uses it.
    let w = World::new();
    github_org(&w);
    w.gh(
        "repos/orgx/hub",
        r#"{"private":true,"default_branch":"trunk","allow_forking":false,"delete_branch_on_merge":true,"permissions":{"admin":true}}"#,
    );
    w.gh("repos/orgx/hub/branches/trunk/protection", PROTECTION);
    w.gh(
        "repos/orgx/hub/rules/branches/trunk",
        r#"[{"ruleset_id":7}]"#,
    );
    w.gh(
        "repos/orgx/hub/codeowners/errors?ref=trunk",
        r#"{"errors":[]}"#,
    );
    w.gh(
        "repos/orgx/hub/contents/.github/CODEOWNERS?ref=trunk",
        &format!("* @orgx/owners\n{}", codeowners_rules("@orgx/owners")),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    assert!(!w.calls().contains("branches/main"), "{}", w.calls());
    // An explicit branch wins over the repo's default.
    w.config(&ORG_CONFIG.replace(r#""admin_account""#, r#""branch":"main","admin_account""#));
    assert_eq!(code(&w.run(&["check"])), 0);
    assert!(w.calls().contains("branches/main"));

    // No default_branch in the reply: unknown for every branch-scoped check,
    // while branch-independent settings are still judged.
    let w = World::new();
    github_org(&w);
    w.gh(
        "repos/orgx/hub",
        r#"{"private":true,"allow_forking":true,"delete_branch_on_merge":true,"permissions":{"admin":true}}"#,
    );
    let o = w.run(&["check"]);
    let stdout = out(&o);
    assert_eq!(code(&o), 2, "{stdout}");
    assert!(stdout.contains("[drift] forks-disabled"));
    for name in ["branch-protection", "ruleset-bypass", "codeowners-rules"] {
        assert!(
            stdout.contains(&format!("[unknown] {name}")),
            "{name}: {stdout}"
        );
    }
    assert!(!w.calls().contains("protection"));
    // The repo read itself failing is unknown too.
    let w = World::new();
    github_org(&w);
    w.gh_status("repos/orgx/hub", 403);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] branch-protection"));
}

#[test]
fn the_azure_default_branch_comes_from_the_repo() {
    let w = World::new();
    azure_org(&w);
    w.az(
        "git_repositories",
        r#"{"id":"R1","defaultBranch":"refs/heads/trunk"}"#,
    );
    // Policies scoped to `main` do not apply to the real default branch.
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 2, "{}", out(&o));
    w.az(
        "policy_configurations",
        &policies(MIN_OK, BUILD_OK, &[REQ_ALL.to_owned()])
            .replace("refs/heads/main", "refs/heads/trunk"),
    );
    // The branch ACL token is the hub branch's, not main's.
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[
            acl("repoV2/P1/R1", None, &[ace(G1, 8, 0)]),
            acl(
                "repoV2/P1/R1/refs/heads/7400720075006e006b00",
                None,
                &[ace(G1, 0, 8)],
            ),
        ]),
    );
    assert_eq!(code(&w.run(&["check"])), 0);
    // No default branch in the reply: unknown, and nothing else guessed.
    w.az("git_repositories", r#"{"id":"R1"}"#);
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 3, "{}", out(&o));
    assert!(out(&o).contains("[unknown] default-branch"));
    // A restricted hub does not need a branch.
    let w = World::new();
    azure_restricted(&w);
    w.az("git_repositories", r#"{"id":"R1"}"#);
    assert_eq!(code(&w.run(&["check"])), 0);
}

// -------------------------------------------------------------- config, CLI

#[test]
fn check_json_round_trips_through_the_real_parser() {
    let hub = |id: &str, tier, forge, repo: &str| Hub {
        id: id.to_owned(),
        tier,
        forge,
        host: if forge == Forge::Github {
            "github.com"
        } else {
            "dev.azure.com"
        }
        .to_owned(),
        repo: repo.to_owned(),
        readers: vec!["alice".to_owned(), "bob \"q\"".to_owned()],
        break_glass: vec!["root".to_owned()],
        admin_account: "admin".to_owned(),
        owners: Some("@o/owners".to_owned()),
        branch: Some("release/1".to_owned()),
        mode: Mode::FullReview,
        high_stakes_paths: Vec::new(),
        engagement_requires_pr: false,
        actions_app_id: 15368,
    };
    for stamp in [
        chrono::Utc::now().fixed_offset().to_rfc3339(),
        "2026-12-04T10:00:00+00:00".to_owned(),
        "2026-12-04T10:00:00+02:00".to_owned(),
    ] {
        let config = Config {
            hubs: vec![
                hub("a", Tier::Org, Forge::Github, "o/r"),
                hub("b", Tier::Restricted, Forge::AzureDevops, "org/proj/repo"),
                Hub {
                    branch: None,
                    ..hub("d", Tier::Org, Forge::Github, "o/r2")
                },
                Hub {
                    mode: Mode::StakesLine,
                    high_stakes_paths: vec!["/wiki/policies/".to_owned()],
                    engagement_requires_pr: true,
                    actions_app_id: 4242,
                    ..hub("c", Tier::Engagement, Forge::AzureDevops, "org/proj/eng")
                },
            ],
            updated_at: Some(stamp),
        };
        let text = hub_check::render_config(&config);
        assert_eq!(hub_check::parse_config(&text).unwrap(), config);
    }
}

#[test]
fn config_parser_rejects_bad_shapes_and_unknown_keys() {
    let hub = |extra: &str| {
        format!(
            r#"{{"schema":"1","hubs":[{{"id":"a","tier":"org","forge":"github","repo":"o/r","admin_account":"a"{extra}}}]}}"#
        )
    };
    for bad in [
        r#"{"schema":"2","hubs":[]}"#.to_owned(),
        r#"{"schema":"1"}"#.to_owned(),
        r#"{"schema":"1","updated_at":"yesterday","hubs":[]}"#.to_owned(),
        r#"{"schema":"1","hubs":[],"extra":1}"#.to_owned(),
        r#"{"schema":"1","hubs":[{"id":"a","tier":"x","forge":"github","repo":"o/r","admin_account":"a"}]}"#.to_owned(),
        r#"{"schema":"1","hubs":[{"id":"a","tier":"org","forge":"github","repo":"o/r/extra","admin_account":"a"}]}"#.to_owned(),
        r#"{"schema":"1","hubs":[{"id":"a","tier":"org","forge":"github","repo":"../r","admin_account":"a"}]}"#.to_owned(),
        r#"{"schema":"1","hubs":[{"id":"a","tier":"org","forge":"github","repo":"o/r"}]}"#.to_owned(),
        hub(r#","readers":"x""#),
        hub(r#","mode":"loose""#),
        hub(r#","engagement_requires_pr":"yes""#),
        hub(r#","enterprise":"ent""#),
        hub(r#","typo_key":true"#),
        hub(r#","branch":"a..b""#),
        hub(r#","branch":"a?b""#),
        hub(r#","branch":"a#b""#),
        hub(r#","actions_app_id":0"#),
    ] {
        assert!(hub_check::parse_config(&bad).is_err(), "{bad}");
    }
    assert!(hub_check::parse_config(&hub(r#","branch":"release/1","actions_app_id":9"#)).is_ok());
}

#[test]
fn dispatcher_and_usage_errors() {
    let w = World::new();
    let o = w.run(&["sync"]);
    assert_eq!(code(&o), 1);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no hub sources are configured"));
    assert_eq!(code(&w.run(&["bogus"])), 1);
    assert_eq!(code(&w.run(&["check", "--nope"])), 1);
    assert_eq!(code(&w.run(&["check"])), 1);
    github_org(&w);
    assert_eq!(code(&w.run(&["check", "--hub", "missing"])), 1);
    assert_eq!(code(&w.run(&["check", "--hub", "org"])), 0);
    // --config points at another file.
    let other = w.root.join("other-check.json");
    fs::copy(w.root.join("config/hubs/check.json"), &other).unwrap();
    fs::remove_file(w.root.join("config/hubs/check.json")).unwrap();
    assert_eq!(
        code(&w.run(&["check", "--config", other.to_str().unwrap()])),
        0
    );
}

/// A project admin is refused the collection-level ACL (403). The check
/// falls back to the project subtree: an unbroken chain makes the ACL
/// settings `unknown` with the reason, while the rest is still judged.
#[test]
fn azure_project_admin_reads_the_project_subtree() {
    let w = World::new();
    azure_org(&w);
    w.az_status("accesscontrollists_repoV2", 403);
    w.az(
        "accesscontrollists_repoV2%2FP1",
        &acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 2, 0)])]),
    );
    let o = w.run(&["check"]);
    let text = out(&o);
    assert_eq!(code(&o), 3, "{text}");
    for name in ["no-bypass", "no-force-push", "edit-policies"] {
        assert!(text.contains(&format!("[unknown] {name}")), "{text}");
    }
    assert!(text.contains("Project Collection Administrators"), "{text}");
    assert!(!text.contains("[unknown] min-reviewers"), "{text}");
    assert!(w.calls().contains("token=repoV2%2FP1"), "{}", w.calls());

    // Inheritance Off at the repo: the collection cannot reach it.
    let w = World::new();
    azure_org(&w);
    w.az_status("accesscontrollists_repoV2", 403);
    w.az(
        "accesscontrollists_repoV2%2FP1",
        &acls(&[acl("repoV2/P1/R1", Some(false), &[ace(G1, 2, 0)])]),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
}

#[test]
fn azure_restricted_project_admin_cannot_confirm_the_reader_set() {
    let w = World::new();
    azure_restricted(&w);
    w.az_status("accesscontrollists_repoV2", 403);
    w.az(
        "accesscontrollists_repoV2%2FP1",
        &acls(&[acl("repoV2/P1/R1", None, &[ace(G1, 2, 0)])]),
    );
    let o = w.run(&["check"]);
    let text = out(&o);
    assert_eq!(code(&o), 3, "{text}");
    assert!(text.contains("[unknown] readers/collection-acl"), "{text}");
    // reader-set names the gap instead of a generic reason.
    assert!(
        text.contains("unknown only because of readers/collection-acl"),
        "{text}"
    );
    // Inheritance names the one open part, not the generic reason.
    assert!(
        text.contains("only a collection-level grant to them is unchecked"),
        "{text}"
    );
}

/// The signed-in account comes from `connectionData`; an Entra descriptor
/// alone is enough.
#[test]
fn azure_identity_from_the_entra_descriptor() {
    let w = World::new();
    azure_org(&w);
    w.az(
        "connectionData",
        r#"{"authenticatedUser":{"descriptor":"Microsoft.IdentityModel.Claims.ClaimsIdentity;tenant\\admin@example.invalid"}}"#,
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
}

/// The identities reply for one descriptor, keyed as the fake sees the
/// percent-encoded query value.
fn az_identity(w: &World, descriptor: &str, body: &str) {
    let encoded: String = descriptor
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    w.az(&format!("identities_{encoded}"), body);
}

/// ACLs name collection groups by a short SID; the identities API answers
/// with the canonical long one. The lone reply entry is still that group.
#[test]
fn azure_short_collection_sid_resolves_to_its_long_form() {
    let w = World::new();
    azure_restricted(&w);
    let short = "Microsoft.TeamFoundation.Identity;S-1-9-1-2-3-4-5-0-0-0-0-1";
    let long = "Microsoft.TeamFoundation.Identity;S-1-9-1-2-3-4-5-6-0-0-0-0-1";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(short, 2, 0)],
        )]),
    );
    az_identity(
        &w,
        short,
        &format!(
            r#"{{"value":[{}]}}"#,
            group(long, "[orgz]\\Project Collection Service Accounts", &[U1])
        ),
    );
    let o = w.run(&["check"]);
    assert_eq!(code(&o), 0, "{}", out(&o));
    assert!(!out(&o).contains("unresolved"), "{}", out(&o));
}

/// A Build Service identity reads as its customDisplayName, not its GUID,
/// and is reported once, by build-service-denied, not again in reader-set.
#[test]
fn azure_build_service_is_named_and_reported_once() {
    let w = World::new();
    azure_restricted(&w);
    let b1 = "Microsoft.TeamFoundation.ServiceIdentity;b1";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(b1, 2, 0)],
        )]),
    );
    az_identity(
        &w,
        b1,
        &format!(
            r#"{{"value":[{{"descriptor":"{b1}","isContainer":false,"providerDisplayName":"0f0f0f0f-guid","customDisplayName":"projr Build Service (orgz)","properties":{{"Account":{{"$value":"0f0f0f0f-guid"}}}}}}]}}"#
        ),
    );
    let o = w.run(&["check", "--verbose"]);
    let text = out(&o);
    assert_eq!(code(&o), 2, "{text}");
    assert!(text.contains("[drift] build-service-denied"), "{text}");
    assert!(!text.contains("[drift] reader-set"), "{text}");
    assert!(text.contains("projr Build Service (orgz)"), "{text}");
    assert!(!text.contains("0f0f0f0f-guid"), "{text}");
    assert!(text.contains("judged under build-service-denied"), "{text}");
}

/// An unresolved principal is named, with the reason, so it can be
/// attested by hand.
#[test]
fn azure_unresolved_principals_are_named() {
    let w = World::new();
    azure_restricted(&w);
    let gone = "Microsoft.TeamFoundation.Identity;gone";
    w.az(
        "accesscontrollists_repoV2",
        &acls(&[acl(
            "repoV2/P1/R1",
            Some(false),
            &[ace(G1, 2, 0), ace(gone, 2, 0)],
        )]),
    );
    az_identity(&w, gone, r#"{"value":[]}"#);
    let o = w.run(&["check", "--verbose"]);
    let text = out(&o);
    assert_eq!(code(&o), 3, "{text}");
    assert!(
        text.contains("[unknown] readers/unresolved-groups"),
        "{text}"
    );
    assert!(
        text.contains("identity;gone (not returned by the identities api)")
            || text.contains("Identity;gone (not returned by the identities API)"),
        "{text}"
    );
}
