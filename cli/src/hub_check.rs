//! `loam hub check`: an admin-run, read-only audit of a hub's forge
//! configuration. It proves the gate (branch protection, rulesets, code
//! owners, policies) and the read boundaries (the computed reader set of a
//! restricted hub) against the intended readers in
//! `<configRoot>/hubs/check.json`.
//!
//! Rules this module keeps:
//! - Read-only: only reads, never a write, never `gh auth switch` or
//!   `az login`. The one non-GET call is a GraphQL query (a read-only POST).
//! - GitHub's token comes from the environment (`GH_TOKEN`, or
//!   `GH_ENTERPRISE_TOKEN` for a non-github.com host); Azure DevOps reads as
//!   the signed-in `az login` account through `az rest`. That identity is
//!   verified against the hub's `admin_account` before any other read.
//!   Token values are never printed.
//! - Every child is time-bounded (the whole process tree is killed on
//!   timeout), gets a null stdin, has every inherited `GIT_*` variable
//!   stripped and `GIT_CONFIG_NOSYSTEM=1` plus `GIT_TERMINAL_PROMPT=0` set.
//! - Anything that cannot be read is `unknown`, never silently ok.
//! - Restricted names are redacted as `<restricted:N>` unless `--verbose`.
//!
//! The runner (`Tool`, `Gh`, `Az`) is deliberately generic so the sync
//! command can reuse it for its listings.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::hub_sync::forge::{az_rest_args, encode};
use crate::json::{self, Value};

/// Exit codes: 0 all ok, 1 usage or configuration error, 2 drift, 3 unknown.
pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_DRIFT: i32 = 2;
pub const EXIT_UNKNOWN: i32 = 3;

const PROTECTED_PATHS: &str =
    include_str!("../../skills/loam-using/references/protected-paths.txt");

/// The only required pull-request check. The full-history scan is scheduled,
/// not a pull-request check, so it is never required.
const GATE_CHECK: &str = "loam-hub-gate";
/// The GitHub Actions app id on github.com; GitHub Enterprise Server needs
/// `actions_app_id` in `check.json`.
const DEFAULT_ACTIONS_APP_ID: i64 = 15368;
/// Fix text for a feature the plan does not offer.
const PLAN_FIX: &str = "The organization's plan cannot enforce branch protection on private repositories; upgrade to GitHub Team or Enterprise (see docs/hub-setup.md).";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Configuration: <configRoot>/hubs/check.json
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Org,
    Engagement,
    Restricted,
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Tier::Org => "org",
            Tier::Engagement => "engagement",
            Tier::Restricted => "restricted",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forge {
    Github,
    AzureDevops,
}

impl Forge {
    fn name(self) -> &'static str {
        match self {
            Forge::Github => "github",
            Forge::AzureDevops => "azure-devops",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    FullReview,
    StakesLine,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::FullReview => "full-review",
            Mode::StakesLine => "stakes-line",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hub {
    pub id: String,
    pub tier: Tier,
    pub forge: Forge,
    /// Forge host; `github.com` or `dev.azure.com` when absent.
    pub host: String,
    /// GitHub `owner/repo`; Azure DevOps `organization/project/repo`.
    pub repo: String,
    pub readers: Vec<String>,
    pub break_glass: Vec<String>,
    /// The account the token must authenticate as.
    pub admin_account: String,
    /// The owners: a GitHub `@org/team` handle in CODEOWNERS, or the Azure
    /// DevOps group that must be the required reviewer.
    pub owners: Option<String>,
    /// The branch to audit; `None` means the repo's own default branch,
    /// read from the forge at check time.
    pub branch: Option<String>,
    /// Org-hub review model. `full-review` (default) needs owners on every
    /// path; `stakes-line` needs owners on every protected and high-stakes
    /// path.
    pub mode: Mode,
    pub high_stakes_paths: Vec<String>,
    /// Azure DevOps engagement hubs: assert a PR-required policy.
    pub engagement_requires_pr: bool,
    /// App id the required check must be pinned to (GitHub).
    pub actions_app_id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Config {
    pub hubs: Vec<Hub>,
    /// RFC 3339 stamp; `+00:00` and `Z` both parse.
    pub updated_at: Option<String>,
}

pub fn config_path() -> Result<PathBuf, String> {
    let root = crate::provisioning::configured_config_root()
        .ok_or("the config directory cannot be resolved")?;
    if !root.is_absolute() {
        return Err("the config directory is not absolute".to_owned());
    }
    Ok(root.join("hubs").join("check.json"))
}

fn string_list(value: &Value, key: &str) -> Result<Vec<String>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`{key}` must hold strings"))
            })
            .collect(),
        Some(_) => Err(format!("`{key}` must be an array")),
    }
}

fn opt_string(value: &Value, key: &str) -> Result<Option<String>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(format!("`{key}` must be a non-empty string")),
    }
}

fn safe_segment(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.contains("..")
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("@{")
        && !branch
            .chars()
            .any(|c| c.is_control() || " ?#\\~^:[*".contains(c))
}

/// Percent-encodes everything but unreserved characters, so a branch with a
/// `/` stays one URL segment.
fn encode_segment(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

const ROOT_KEYS: [&str; 3] = ["schema", "updated_at", "hubs"];
const HUB_KEYS: [&str; 14] = [
    "id",
    "tier",
    "forge",
    "host",
    "repo",
    "branch",
    "readers",
    "break_glass",
    "admin_account",
    "owners",
    "mode",
    "high_stakes_paths",
    "engagement_requires_pr",
    "actions_app_id",
];

fn reject_unknown(value: &Value, allowed: &[&str]) -> Result<(), String> {
    if let Value::Object(entries) = value {
        for (key, _) in entries {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("unknown key `{key}`"));
            }
        }
    }
    Ok(())
}

/// Parses `check.json` (schema 1). Strict about shape and unknown keys.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let doc = json::parse(text).map_err(|e| format!("invalid JSON: {e}"))?;
    reject_unknown(&doc, &ROOT_KEYS)?;
    if doc.get("schema").and_then(Value::as_str) != Some("1") {
        return Err("`schema` must be \"1\"".to_owned());
    }
    let updated_at = opt_string(&doc, "updated_at")?;
    if let Some(stamp) = &updated_at {
        chrono::DateTime::parse_from_rfc3339(stamp)
            .map_err(|_| "`updated_at` must be an RFC 3339 timestamp".to_owned())?;
    }
    let hubs = doc
        .get("hubs")
        .and_then(Value::as_array)
        .ok_or("`hubs` must be an array")?;
    let mut parsed = Vec::new();
    let mut seen = BTreeSet::new();
    for hub in hubs {
        reject_unknown(hub, &HUB_KEYS)?;
        let id = opt_string(hub, "id")?.ok_or("every hub needs an `id`")?;
        if !seen.insert(id.clone()) {
            return Err("hub ids must be unique".to_owned());
        }
        let tier = match hub.get("tier").and_then(Value::as_str) {
            Some("org") => Tier::Org,
            Some("engagement") => Tier::Engagement,
            Some("restricted") => Tier::Restricted,
            _ => return Err("`tier` must be org, engagement or restricted".to_owned()),
        };
        let forge = match hub.get("forge").and_then(Value::as_str) {
            Some("github") => Forge::Github,
            Some("azure-devops") => Forge::AzureDevops,
            _ => return Err("`forge` must be github or azure-devops".to_owned()),
        };
        let repo = opt_string(hub, "repo")?.ok_or("every hub needs a `repo`")?;
        let parts: Vec<&str> = repo.split('/').collect();
        let wanted = if forge == Forge::Github { 2 } else { 3 };
        if parts.len() != wanted || !parts.iter().all(|p| safe_segment(p)) {
            return Err(match forge {
                Forge::Github => "a github `repo` is `owner/name`".to_owned(),
                Forge::AzureDevops => {
                    "an azure-devops `repo` is `organization/project/repo`".to_owned()
                }
            });
        }
        let host = opt_string(hub, "host")?.unwrap_or_else(|| match forge {
            Forge::Github => "github.com".to_owned(),
            Forge::AzureDevops => "dev.azure.com".to_owned(),
        });
        if host.contains('/') || host.contains(' ') || host.starts_with('-') {
            return Err("`host` must be a bare host name".to_owned());
        }
        let branch = opt_string(hub, "branch")?;
        if branch.as_deref().is_some_and(|b| !valid_branch(b)) {
            return Err("`branch` is not a valid branch name".to_owned());
        }
        let admin_account =
            opt_string(hub, "admin_account")?.ok_or("every hub needs an `admin_account`")?;
        let mode = match hub.get("mode") {
            None | Some(Value::Null) => Mode::FullReview,
            Some(Value::String(m)) if m == "full-review" => Mode::FullReview,
            Some(Value::String(m)) if m == "stakes-line" => Mode::StakesLine,
            Some(_) => return Err("`mode` must be full-review or stakes-line".to_owned()),
        };
        let engagement_requires_pr = match hub.get("engagement_requires_pr") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`engagement_requires_pr` must be a boolean".to_owned()),
        };
        let actions_app_id = match hub.get("actions_app_id") {
            None | Some(Value::Null) => DEFAULT_ACTIONS_APP_ID,
            Some(Value::Number(n)) => n
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("`actions_app_id` must be a positive integer")?,
            Some(_) => return Err("`actions_app_id` must be a positive integer".to_owned()),
        };
        parsed.push(Hub {
            id,
            tier,
            forge,
            host,
            repo,
            readers: string_list(hub, "readers")?,
            break_glass: string_list(hub, "break_glass")?,
            admin_account,
            owners: opt_string(hub, "owners")?,
            branch,
            mode,
            high_stakes_paths: string_list(hub, "high_stakes_paths")?,
            engagement_requires_pr,
            actions_app_id,
        });
    }
    Ok(Config {
        hubs: parsed,
        updated_at,
    })
}

/// The writer half of the round trip; its output must parse.
pub fn render_config(config: &Config) -> String {
    let strings =
        |items: &[String]| Value::Array(items.iter().map(|s| Value::String(s.clone())).collect());
    let string = |text: &str| Value::String(text.to_owned());
    let mut hubs = Vec::new();
    for hub in &config.hubs {
        let mut entry = vec![
            ("id".to_owned(), string(&hub.id)),
            ("tier".to_owned(), string(hub.tier.name())),
            ("forge".to_owned(), string(hub.forge.name())),
            ("host".to_owned(), string(&hub.host)),
            ("repo".to_owned(), string(&hub.repo)),
            ("readers".to_owned(), strings(&hub.readers)),
            ("break_glass".to_owned(), strings(&hub.break_glass)),
            ("mode".to_owned(), string(hub.mode.name())),
            (
                "high_stakes_paths".to_owned(),
                strings(&hub.high_stakes_paths),
            ),
            (
                "engagement_requires_pr".to_owned(),
                Value::Bool(hub.engagement_requires_pr),
            ),
            (
                "actions_app_id".to_owned(),
                Value::Number(hub.actions_app_id.to_string()),
            ),
            ("admin_account".to_owned(), string(&hub.admin_account)),
        ];
        if let Some(owners) = &hub.owners {
            entry.push(("owners".to_owned(), string(owners)));
        }
        if let Some(branch) = &hub.branch {
            entry.push(("branch".to_owned(), string(branch)));
        }
        hubs.push(Value::Object(entry));
    }
    let mut root = vec![("schema".to_owned(), string("1"))];
    if let Some(stamp) = &config.updated_at {
        root.push(("updated_at".to_owned(), string(stamp)));
    }
    root.push(("hubs".to_owned(), Value::Array(hubs)));
    Value::Object(root).to_json()
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Drift,
    Unknown,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Drift => "drift",
            Status::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub setting: String,
    pub fix: String,
    /// Safe text: never a principal, repo or hub name.
    pub detail: String,
    /// Restricted names; shown only with `--verbose`.
    pub names: Vec<String>,
}

#[derive(Default)]
struct Ctx {
    checks: Vec<Check>,
}

impl Ctx {
    fn push(&mut self, name: &str, status: Status, setting: &str, fix: &str, detail: &str) {
        self.checks.push(Check {
            name: name.to_owned(),
            status,
            setting: setting.to_owned(),
            fix: fix.to_owned(),
            detail: detail.to_owned(),
            names: Vec::new(),
        });
    }

    fn ok(&mut self, name: &str, setting: &str) {
        self.push(name, Status::Ok, setting, "", "");
    }

    fn drift(&mut self, name: &str, setting: &str, fix: &str) {
        self.push(name, Status::Drift, setting, fix, "");
    }

    fn drift_detail(&mut self, name: &str, setting: &str, fix: &str, detail: &str) {
        self.push(name, Status::Drift, setting, fix, detail);
    }

    fn unknown(&mut self, name: &str, setting: &str, why: &str) {
        self.push(
            name,
            Status::Unknown,
            setting,
            "Run the check with a token that can read this setting, or verify it by hand.",
            why,
        );
    }

    fn failed(&mut self, name: &str, setting: &str, fail: &Fail) {
        if *fail == Fail::PlanGated {
            // The setting cannot be enforced at all on this plan.
            self.drift(name, setting, PLAN_FIX);
        } else {
            self.unknown(name, setting, fail.reason());
        }
    }

    fn names(&mut self, names: Vec<String>) {
        if let Some(last) = self.checks.last_mut() {
            last.names = names;
        }
    }
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    NoTool(&'static str),
    NoToken(&'static str),
    Missing,
    Denied,
    Timeout,
    /// The forge refuses the feature on this plan (HTTP 403 with an
    /// upgrade message), as opposed to refusing this token.
    PlanGated,
    Unavailable(&'static str),
}

impl Fail {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Fail::NoTool(_) => "the forge command-line tool is not installed",
            Fail::NoToken(_) => "no token in the environment",
            Fail::Missing => "not found (HTTP 404)",
            Fail::Denied => "not readable with this token (HTTP 401 or 403)",
            Fail::Timeout => "the forge call timed out",
            Fail::PlanGated => "the organization's plan does not offer this feature",
            Fail::Unavailable(why) => why,
        }
    }
}

/// The per-call time limit: it bounds each single forge call, not a whole
/// listing or check, so a many-page listing can take pages x this long.
fn timeout() -> Duration {
    std::env::var("LOAM_HUB_CHECK_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(&paths) {
        for suffix in suffixes {
            let candidate = dir.join(format!("{name}{suffix}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Classifies a failed call from everything it printed. `gh api` writes its
/// summary to stderr and the forge's JSON error body to stdout, so both are
/// read; whitespace (including CRLF and wrapped lines) is collapsed first.
fn classify_output(stderr: &str, stdout: &str) -> Fail {
    classify(&format!("{stderr}\n{stdout}"))
}

fn classify(output: &str) -> Fail {
    let lower = output
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if lower.contains("upgrade to github")
        || lower.contains("to enable this feature")
        || lower.contains("upgrade your plan")
    {
        Fail::PlanGated
    } else if lower.contains("http 404") || lower.contains("(404)") || lower.contains("not found") {
        Fail::Missing
    } else if lower.contains("http 401")
        || lower.contains("http 403")
        || lower.contains("(401)")
        || lower.contains("(403)")
        || lower.contains("forbidden")
        || lower.contains("unauthorized")
        || lower.contains("tf400813")
        || lower.contains("tf401027")
    {
        Fail::Denied
    } else {
        Fail::Unavailable("the forge returned an error")
    }
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills the child and everything it started: a hung `gh` or `az` may have
/// children of its own that would otherwise outlive the check.
pub(crate) fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // The child leads its own process group (see `exec`), so -pid
        // reaches every descendant that did not leave it.
        // SAFETY: plain libc `kill(2)` with a pid we own and SIGKILL.
        unsafe {
            kill(-pid, 9);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// One external forge tool (`gh` or `az`) plus the environment it is allowed
/// to see.
pub struct Tool {
    program: PathBuf,
    env: Vec<(String, String)>,
    limit: Duration,
    cwd: Option<PathBuf>,
}

/// Credential variables the tools read. Removed from every child's inherited
/// environment, so only the token a caller passes explicitly is ever in play
/// (an ambient `GH_TOKEN` must never answer for a different account).
const AMBIENT_TOKENS: [&str; 5] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "AZURE_DEVOPS_EXT_PAT",
];

impl Tool {
    /// A tool with an explicit, possibly empty, environment. Shared with the
    /// hub-sync forge runner so both use one bounded, scrubbed spawn path.
    pub(crate) fn with_env(program: &str, env: Vec<(String, String)>) -> Result<Tool, Fail> {
        let path = find_on_path(program).ok_or(Fail::NoTool("tool"))?;
        Ok(Tool {
            program: path,
            env,
            limit: timeout(),
            cwd: None,
        })
    }

    /// Like [`Tool::with_env`] with an explicit time bound, for tools whose
    /// work legitimately outlasts a forge call (`qmd embed`).
    pub(crate) fn with_env_limit(
        program: &str,
        env: Vec<(String, String)>,
        limit: Duration,
    ) -> Result<Tool, Fail> {
        let mut tool = Tool::with_env(program, env)?;
        tool.limit = limit;
        Ok(tool)
    }

    /// Runs the child from `dir` instead of the caller's working directory.
    pub(crate) fn in_dir(mut self, dir: &Path) -> Tool {
        self.cwd = Some(dir.to_owned());
        self
    }

    fn new(program: &str, token_var: &str) -> Result<Tool, Fail> {
        let token = std::env::var(token_var)
            .ok()
            .filter(|t| !t.trim().is_empty());
        let Some(token) = token else {
            return Err(Fail::NoToken("token"));
        };
        let path = find_on_path(program).ok_or(Fail::NoTool("tool"))?;
        Ok(Tool {
            program: path,
            env: vec![(token_var.to_owned(), token)],
            limit: timeout(),
            cwd: None,
        })
    }

    /// Runs the tool; returns stdout. Stderr is classified, never returned.
    pub(crate) fn exec(&self, args: &[String]) -> Result<String, Fail> {
        String::from_utf8(self.exec_bytes(args)?)
            .map_err(|_| Fail::Unavailable("the forge reply was not UTF-8"))
    }

    /// Like [`Tool::exec`] but returns raw stdout, for callers that only need
    /// to know the call succeeded (a file body need not be UTF-8).
    pub(crate) fn exec_bytes(&self, args: &[String]) -> Result<Vec<u8>, Fail> {
        let (out, truncated) = self.run_capture(args)?;
        if truncated {
            // An oversized reply is never a usable one.
            return Err(Fail::Unavailable("the reply was too large"));
        }
        Ok(out)
    }

    /// Success is all that matters: stdout is drained but its size is
    /// irrelevant (`qmd embed` progress output).
    pub(crate) fn exec_status(&self, args: &[String]) -> Result<(), Fail> {
        self.run_capture(args).map(|_| ())
    }

    fn run_capture(&self, args: &[String]) -> Result<(Vec<u8>, bool), Fail> {
        let mut cmd = Command::new(&self.program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &self.cwd {
            let _ = std::fs::create_dir_all(dir);
            cmd.current_dir(dir);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        for (key, _) in std::env::vars_os() {
            let upper = key.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("GIT_")
                || upper == "GH_HOST"
                || AMBIENT_TOKENS.contains(&upper.as_str())
            {
                cmd.env_remove(&key);
            }
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| Fail::Unavailable("the forge tool could not be started"))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_reader = std::thread::spawn(move || read_bounded(stdout));
        let err_reader = std::thread::spawn(move || read_bounded(stderr));
        let deadline = Instant::now() + self.limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_tree(&mut child);
                        return Err(Fail::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    kill_tree(&mut child);
                    return Err(Fail::Unavailable("waiting for the forge tool failed"));
                }
            }
        };
        let (out, truncated) = out_reader.join().unwrap_or_default();
        let (err, _) = err_reader.join().unwrap_or_default();
        if status.success() {
            Ok((out, truncated))
        } else {
            Err(classify_output(
                &String::from_utf8_lossy(&err),
                &String::from_utf8_lossy(&out),
            ))
        }
    }
}

/// Reads up to `MAX_OUTPUT` bytes; the flag says whether more followed (the
/// excess is drained and dropped so the child never blocks on a full pipe).
fn read_bounded<R: Read>(stream: Option<R>) -> (Vec<u8>, bool) {
    let mut buffer = Vec::new();
    let mut truncated = false;
    if let Some(mut stream) = stream {
        let _ = (&mut stream).take(MAX_OUTPUT).read_to_end(&mut buffer);
        truncated = std::io::copy(&mut stream, &mut std::io::sink()).is_ok_and(|n| n > 0);
    }
    (buffer, truncated)
}

/// Flattens paginated output: arrays extend, objects contribute `key`'s array
/// (or themselves when `key` is `None`).
fn flatten_pages(text: &str, key: Option<&str>) -> Result<Vec<Value>, Fail> {
    let pages = json::parse_stream(text).map_err(|_| Fail::Unavailable("unparseable reply"))?;
    let mut items = Vec::new();
    for page in pages {
        match (&page, key) {
            (Value::Array(list), _) => items.extend(list.iter().cloned()),
            (Value::Object(_), Some(key)) => match page.get(key).and_then(Value::as_array) {
                Some(list) => items.extend(list.iter().cloned()),
                None => return Err(Fail::Unavailable("unexpected reply shape")),
            },
            (Value::Object(_), None) => items.push(page.clone()),
            _ => return Err(Fail::Unavailable("unexpected reply shape")),
        }
    }
    Ok(items)
}

/// The environment variable `gh` reads a token from for `host`.
pub(crate) fn gh_token_var(host: &str) -> &'static str {
    if host == "github.com" || host.ends_with(".ghe.com") {
        "GH_TOKEN"
    } else {
        "GH_ENTERPRISE_TOKEN"
    }
}

/// GitHub through `gh api`, read-only.
pub struct Gh {
    tool: Tool,
    host: String,
}

impl Gh {
    pub fn new(host: &str) -> Result<Gh, Fail> {
        Ok(Gh {
            tool: Tool::new("gh", gh_token_var(host))?,
            host: host.to_owned(),
        })
    }

    fn call(&self, path: &str, extra: &[&str]) -> Result<String, Fail> {
        let mut args = vec!["api".to_owned(), path.to_owned()];
        args.extend(["--hostname".to_owned(), self.host.clone()]);
        args.extend([
            "-H".to_owned(),
            "X-GitHub-Api-Version: 2022-11-28".to_owned(),
        ]);
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        self.tool.exec(&args)
    }

    pub fn get(&self, path: &str) -> Result<Value, Fail> {
        let text = self.call(path, &[])?;
        json::parse(&text).map_err(|_| Fail::Unavailable("unparseable reply"))
    }

    pub fn get_text(&self, path: &str) -> Result<String, Fail> {
        self.call(path, &["-H", "Accept: application/vnd.github.raw+json"])
    }

    pub fn list(&self, path: &str, key: Option<&str>) -> Result<Vec<Value>, Fail> {
        let text = self.call(path, &["--paginate"])?;
        flatten_pages(&text, key)
    }

    /// A GraphQL query (a read-only POST).
    pub fn graphql(&self, query: &str, vars: &[(&str, &str)]) -> Result<Value, Fail> {
        let mut extra: Vec<String> = vec!["-f".to_owned(), format!("query={query}")];
        for (k, v) in vars {
            extra.push("-f".to_owned());
            extra.push(format!("{k}={v}"));
        }
        let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
        let text = self.call("graphql", &refs)?;
        json::parse(&text).map_err(|_| Fail::Unavailable("unparseable reply"))
    }
}

/// Azure DevOps through `az rest`, read-only (`--method get`), as the
/// signed-in `az login` account. Not `az devops invoke`: it resolves each
/// area from the organization's area list, and cloud organizations omit
/// `Location` and `Security`, so identity and ACL reads always failed.
pub struct Az {
    tool: Tool,
    org_url: String,
    /// Identities and Graph live on the vssps host for cloud organizations.
    vssps_url: String,
}

/// The REST version every call pins, except Graph (preview only).
const AZ_API: &str = "7.1";
const AZ_GRAPH_API: &str = "7.1-preview.1";

impl Az {
    pub fn new(host: &str, organization: &str) -> Result<Az, Fail> {
        let vssps = if host.eq_ignore_ascii_case("dev.azure.com") {
            "vssps.dev.azure.com"
        } else {
            host
        };
        Ok(Az {
            // No credential in our environment: `az` mints the token for its
            // signed-in account, which `check_azure` verifies first.
            tool: Tool::with_env("az", Vec::new())?,
            org_url: format!("https://{host}/{}", encode(organization)),
            vssps_url: format!("https://{vssps}/{}", encode(organization)),
        })
    }

    /// GET `<org>/<path>` (`path` already encoded) with `query` encoded.
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, Fail> {
        self.fetch(&self.org_url, path, query)
    }

    /// GET on the vssps host (identities, Graph).
    fn get_vssps(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, Fail> {
        self.fetch(&self.vssps_url, path, query)
    }

    fn fetch(&self, base: &str, path: &str, query: &[(&str, &str)]) -> Result<Value, Fail> {
        let query: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect();
        let mut url = format!("{base}/{path}");
        if !query.is_empty() {
            url.push('?');
            url.push_str(&query.join("&"));
        }
        let text = self.tool.exec(&az_rest_args(&url))?;
        json::parse(&text).map_err(|_| Fail::Unavailable("unparseable reply"))
    }

    /// The Git namespace ACLs under `token`, recursively.
    fn acls(&self, token: &str) -> Result<Value, Fail> {
        self.get(
            &format!("_apis/accesscontrollists/{GIT_NAMESPACE}"),
            &[
                ("token", token),
                ("includeExtendedInfo", "True"),
                ("recurse", "True"),
                ("api-version", AZ_API),
            ],
        )
    }
}

// ---------------------------------------------------------------------------
// Small JSON helpers
// ---------------------------------------------------------------------------

fn val<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for key in path.split('.') {
        cur = cur.get(key)?;
    }
    Some(cur)
}

fn boolean(value: &Value, path: &str) -> Option<bool> {
    match val(value, path)? {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn number(value: &Value, path: &str) -> Option<i64> {
    match val(value, path)? {
        Value::Number(n) => n.parse().ok(),
        _ => None,
    }
}

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    val(value, path).and_then(Value::as_str)
}

fn items<'a>(value: &'a Value, path: &str) -> &'a [Value] {
    val(value, path).and_then(Value::as_array).unwrap_or(&[])
}

fn lower(text: &str) -> String {
    text.trim().to_ascii_lowercase()
}

/// A string at `path` from every entry; an entry without one is an error,
/// never a silent drop (a dropped principal would shrink the reader set).
fn names_of(list: &[Value], path: &str) -> Result<Vec<String>, Fail> {
    list.iter()
        .map(|v| {
            text(v, path)
                .map(str::to_owned)
                .ok_or(Fail::Unavailable("a listed entry has no name"))
        })
        .collect()
}

/// A boolean setting that must equal `want`; unreadable or missing is unknown.
#[allow(clippy::too_many_arguments)]
fn want_bool(
    ctx: &mut Ctx,
    name: &str,
    doc: &Result<Value, Fail>,
    path: &str,
    want: bool,
    setting: &str,
    fix: &str,
) {
    match doc {
        Err(fail) => ctx.failed(name, setting, fail),
        Ok(doc) => match boolean(doc, path) {
            Some(actual) if actual == want => ctx.ok(name, setting),
            Some(_) => ctx.drift(name, setting, fix),
            None => ctx.unknown(name, setting, "the field is absent from the reply"),
        },
    }
}

// ---------------------------------------------------------------------------
// Protected paths and CODEOWNERS
// ---------------------------------------------------------------------------

pub(crate) fn protected_paths() -> Vec<&'static str> {
    PROTECTED_PATHS
        .lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

struct OwnerRule {
    pattern: String,
    owners: BTreeSet<String>,
}

fn parse_codeowners(text: &str) -> Vec<OwnerRule> {
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or("").trim();
            let mut parts = line.split_whitespace();
            let pattern = parts.next()?.to_owned();
            let owners: BTreeSet<String> = parts.map(lower).collect();
            Some(OwnerRule { pattern, owners })
        })
        .collect()
}

/// Glob over one path: `*` stays inside a path segment, `**` crosses them.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') if pattern.get(1) == Some(&b'*') => {
            let rest = &pattern[2..];
            (0..=text.len()).any(|i| glob(rest, &text[i..]))
        }
        Some(b'*') => {
            let rest = &pattern[1..];
            for i in 0..=text.len() {
                if glob(rest, &text[i..]) {
                    return true;
                }
                if i == text.len() || text[i] == b'/' {
                    break;
                }
            }
            false
        }
        Some(c) => text.first() == Some(c) && glob(&pattern[1..], &text[1..]),
    }
}

/// Whether a CODEOWNERS pattern covers `path` (gitignore-style: a trailing
/// `/` is a directory, a leading or inner `/` anchors at the root, anything
/// else matches at any depth, and a matched directory covers its contents).
pub(crate) fn rule_matches(pattern: &str, path: &str) -> bool {
    let dir_only = pattern.ends_with('/');
    let trimmed = pattern.trim_end_matches('/');
    let anchored = trimmed.starts_with('/') || trimmed.trim_start_matches('/').contains('/');
    let trimmed = trimmed.trim_start_matches('/');
    let comps: Vec<&str> = path.split('/').collect();
    for end in 1..=comps.len() {
        let is_dir = end < comps.len();
        if dir_only && !is_dir {
            continue;
        }
        let hit = if anchored {
            glob(trimmed.as_bytes(), comps[..end].join("/").as_bytes())
        } else {
            glob(trimmed.as_bytes(), comps[end - 1].as_bytes())
        };
        if hit {
            return true;
        }
    }
    false
}

/// Concrete paths that represent a protected or high-stakes entry.
fn probes(entry: &str) -> Vec<String> {
    let entry = entry.trim_start_matches('/');
    if entry.ends_with('/') {
        vec![format!("{entry}x")]
    } else {
        let concrete = entry.replace('*', "x");
        if entry.contains('/') {
            vec![concrete]
        } else {
            vec![concrete.clone(), format!("nested/{concrete}")]
        }
    }
}

// ---------------------------------------------------------------------------
// GitHub
// ---------------------------------------------------------------------------

fn gh_org(repo: &str) -> &str {
    repo.split('/').next().unwrap_or("")
}

const ENTERPRISE_QUERY: &str = "query($login:String!){organization(login:$login){enterpriseOwners(first:100){nodes{login} pageInfo{hasNextPage}}}}";

fn check_github(hub: &Hub, ctx: &mut Ctx) {
    let gh = match Gh::new(&hub.host) {
        Ok(gh) => gh,
        Err(fail) => {
            ctx.failed(
                "credentials",
                "GH_TOKEN (GH_ENTERPRISE_TOKEN for a non-github.com host) and `gh` on PATH",
                &fail,
            );
            return;
        }
    };
    // Identity first: nothing else is trusted until the token is known.
    match gh.get("user") {
        Ok(user) => match text(&user, "login") {
            Some(login) if lower(login) == lower(&hub.admin_account) => {
                ctx.ok(
                    "identity",
                    "the token authenticates as the hub's admin_account",
                );
            }
            Some(_) => {
                ctx.drift(
                    "identity",
                    "the token authenticates as the hub's admin_account",
                    "Export a token for the admin_account named in check.json.",
                );
                return;
            }
            None => {
                ctx.unknown("identity", "the token's identity", "the reply has no login");
                return;
            }
        },
        Err(fail) => {
            ctx.failed("identity", "the token's identity", &fail);
            return;
        }
    }
    let repo = &hub.repo;
    let org = gh_org(repo);
    let repo_doc = gh.get(&format!("repos/{repo}"));
    let admin = repo_doc
        .as_ref()
        .ok()
        .and_then(|d| boolean(d, "permissions.admin"))
        == Some(true);
    if repo_doc.is_ok() && !admin {
        ctx.unknown(
            "admin-access",
            "the token holds admin on the hub repo",
            "without admin, protection, rulesets and secrets are not readable",
        );
    }
    // The branch to audit: configured, else the repo's own default branch.
    let branch: Result<String, Fail> = match &hub.branch {
        Some(b) => Ok(b.clone()),
        None => repo_doc.clone().and_then(|doc| {
            text(&doc, "default_branch")
                .filter(|b| valid_branch(b))
                .map(str::to_owned)
                .ok_or(Fail::Unavailable(
                    "the repository's default branch is not in the reply",
                ))
        }),
    };
    match hub.tier {
        Tier::Org => github_org_hub(hub, &gh, &repo_doc, &branch, admin, ctx),
        Tier::Engagement => github_engagement_hub(hub, &gh, ctx),
        Tier::Restricted => github_restricted_hub(hub, &gh, &repo_doc, org, ctx),
    }
    github_actions_permissions(&gh, org, repo, ctx);
    github_secrets(&gh, repo, ctx);
}

fn github_actions_permissions(gh: &Gh, org: &str, repo: &str, ctx: &mut Ctx) {
    for (scope, path) in [
        ("repo", format!("repos/{repo}/actions/permissions/workflow")),
        ("org", format!("orgs/{org}/actions/permissions/workflow")),
    ] {
        let doc = gh.get(&path);
        let name = format!("actions-read-only/{scope}");
        let setting = format!("{scope} default_workflow_permissions is read");
        match &doc {
            Err(fail) => ctx.failed(&name, &setting, fail),
            Ok(d) => match text(d, "default_workflow_permissions") {
                Some("read") => ctx.ok(&name, &setting),
                Some(_) => ctx.drift(
                    &name,
                    &setting,
                    "Set the default GITHUB_TOKEN permissions to read-only.",
                ),
                None => ctx.unknown(&name, &setting, "the field is absent from the reply"),
            },
        }
        want_bool(
            ctx,
            &format!("actions-no-pr-approve/{scope}"),
            &doc,
            "can_approve_pull_request_reviews",
            false,
            &format!("{scope} Actions cannot approve pull request reviews"),
            "Disable `Allow GitHub Actions to create and approve pull requests`.",
        );
    }
}

fn github_org_hub(
    hub: &Hub,
    gh: &Gh,
    repo_doc: &Result<Value, Fail>,
    branch: &Result<String, Fail>,
    admin: bool,
    ctx: &mut Ctx,
) {
    let repo = &hub.repo;
    want_bool(
        ctx,
        "forks-disabled",
        repo_doc,
        "allow_forking",
        false,
        "repository allow_forking is false",
        "Disable forking in the repository settings.",
    );
    want_bool(
        ctx,
        "delete-branch-on-merge",
        repo_doc,
        "delete_branch_on_merge",
        true,
        "repository delete_branch_on_merge is true",
        "Enable automatic deletion of head branches.",
    );
    let branch = match branch {
        Ok(branch) => branch,
        Err(fail) => {
            // Every branch-scoped check depends on knowing the branch.
            for name in [
                "branch-protection",
                "ruleset-bypass",
                "ruleset-target",
                "codeowners-valid",
                "codeowners-rules",
            ] {
                ctx.failed(name, "settings of the default branch", fail);
            }
            return;
        }
    };
    let protection = gh.get(&format!(
        "repos/{repo}/branches/{}/protection",
        encode_segment(branch)
    ));
    if protection == Err(Fail::Missing) {
        if admin {
            ctx.drift(
                "branch-protection",
                "classic branch protection exists on the default branch",
                "Protect the default branch (require PRs, code-owner review, the gate check).",
            );
        } else {
            ctx.unknown(
                "branch-protection",
                "classic branch protection exists on the default branch",
                "a non-admin token cannot tell an unprotected branch from a hidden one",
            );
        }
    } else {
        github_protection(hub, &protection, ctx);
    }
    github_rulesets(hub, gh, branch, ctx);
    github_codeowners(hub, gh, branch, ctx);
}

fn github_protection(hub: &Hub, protection: &Result<Value, Fail>, ctx: &mut Ctx) {
    let fixes = "Update branch protection to match docs/hub-setup.md.";
    want_bool(
        ctx,
        "enforce-admins",
        protection,
        "enforce_admins.enabled",
        true,
        "protection enforce_admins is on (no admin bypass)",
        "Turn on `Do not allow bypassing the above settings`.",
    );
    want_bool(
        ctx,
        "code-owner-review",
        protection,
        "required_pull_request_reviews.require_code_owner_reviews",
        true,
        "required_pull_request_reviews.require_code_owner_reviews",
        "Require review from Code Owners.",
    );
    want_bool(
        ctx,
        "dismiss-stale-approvals",
        protection,
        "required_pull_request_reviews.dismiss_stale_reviews",
        true,
        "required_pull_request_reviews.dismiss_stale_reviews",
        "Dismiss stale pull request approvals when new commits are pushed.",
    );
    want_bool(
        ctx,
        "last-push-approval",
        protection,
        "required_pull_request_reviews.require_last_push_approval",
        true,
        "required_pull_request_reviews.require_last_push_approval",
        "Require approval of the most recent reviewable push.",
    );
    want_bool(
        ctx,
        "strict-up-to-date",
        protection,
        "required_status_checks.strict",
        true,
        "required_status_checks.strict",
        "Require branches to be up to date before merging.",
    );
    want_bool(
        ctx,
        "no-force-push",
        protection,
        "allow_force_pushes.enabled",
        false,
        "allow_force_pushes.enabled is false",
        "Disallow force pushes.",
    );
    want_bool(
        ctx,
        "no-deletion",
        protection,
        "allow_deletions.enabled",
        false,
        "allow_deletions.enabled is false",
        "Disallow deletions of the protected branch.",
    );
    match protection {
        Err(fail) => {
            ctx.failed(
                "required-approvals",
                "required_approving_review_count >= 1",
                fail,
            );
            ctx.failed(
                "required-checks",
                "loam-hub-gate is required and pinned to the Actions app",
                fail,
            );
            ctx.failed(
                "no-pr-bypass",
                "bypass_pull_request_allowances is empty",
                fail,
            );
        }
        Ok(doc) => {
            match number(
                doc,
                "required_pull_request_reviews.required_approving_review_count",
            ) {
                Some(n) if n >= 1 => ctx.ok("required-approvals", "at least one approval"),
                Some(_) => ctx.drift("required-approvals", "at least one approval", fixes),
                None => ctx.unknown(
                    "required-approvals",
                    "required_approving_review_count",
                    "pull request reviews are not required or the field is hidden",
                ),
            }
            let setting = "loam-hub-gate is required and pinned to the Actions app";
            if val(doc, "required_status_checks").is_none() {
                ctx.drift(
                    "required-checks",
                    setting,
                    "Require the loam-hub-gate check, pinned to GitHub Actions.",
                );
            } else {
                let pinned = items(doc, "required_status_checks.checks").iter().any(|c| {
                    text(c, "context") == Some(GATE_CHECK)
                        && number(c, "app_id") == Some(hub.actions_app_id)
                });
                if pinned {
                    ctx.ok("required-checks", setting);
                } else {
                    ctx.drift(
                        "required-checks",
                        setting,
                        "Require loam-hub-gate and pin it to GitHub Actions (any source lets another app spoof it). On GitHub Enterprise Server set actions_app_id in check.json.",
                    );
                }
            }
            let allowances = ["users", "teams", "apps"]
                .iter()
                .map(|k| {
                    items(
                        doc,
                        &format!(
                            "required_pull_request_reviews.bypass_pull_request_allowances.{k}"
                        ),
                    )
                    .len()
                })
                .sum::<usize>();
            if allowances == 0 {
                ctx.ok("no-pr-bypass", "bypass_pull_request_allowances is empty");
            } else {
                ctx.drift_detail(
                    "no-pr-bypass",
                    "bypass_pull_request_allowances is empty",
                    "Remove every bypass allowance; the org hub has no bypass identities.",
                    &format!("{allowances} bypass allowance(s) are set"),
                );
            }
        }
    }
}

fn github_rulesets(hub: &Hub, gh: &Gh, branch: &str, ctx: &mut Ctx) {
    let repo = &hub.repo;
    let org = gh_org(repo);
    let setting = "an active ruleset applies to the default branch and has no bypass actors";
    let rules = match gh.list(
        &format!("repos/{repo}/rules/branches/{}", encode_segment(branch)),
        None,
    ) {
        Ok(rules) => rules,
        Err(fail) => {
            ctx.failed("ruleset-bypass", setting, &fail);
            ctx.failed("ruleset-target", setting, &fail);
            return;
        }
    };
    let mut ids: BTreeMap<i64, bool> = BTreeMap::new();
    for rule in &rules {
        if let Some(id) = number(rule, "ruleset_id") {
            let org_source = text(rule, "ruleset_source_type") == Some("Organization");
            ids.insert(id, org_source);
        }
    }
    if ids.is_empty() {
        ctx.drift(
            "ruleset-bypass",
            setting,
            "Add an active ruleset on the default branch with no bypass actors.",
        );
        ctx.drift(
            "ruleset-target",
            setting,
            "Add an active ruleset that targets the default branch.",
        );
        return;
    }
    let mut bypass = 0usize;
    let mut hidden = 0usize;
    let mut inactive = 0usize;
    let mut off_target = 0usize;
    let mut unreadable: Option<Fail> = None;
    for (id, org_source) in ids {
        let path = if org_source {
            format!("orgs/{org}/rulesets/{id}")
        } else {
            format!("repos/{repo}/rulesets/{id}")
        };
        match gh.get(&path) {
            Ok(doc) => {
                // Hidden from non-editors: a missing field is not an empty list.
                match val(&doc, "bypass_actors") {
                    Some(Value::Array(actors)) => bypass += actors.len(),
                    _ => hidden += 1,
                }
                if text(&doc, "enforcement") != Some("active") {
                    inactive += 1;
                }
                let include = items(&doc, "conditions.ref_name.include");
                let default_ref = format!("refs/heads/{branch}");
                let targets = text(&doc, "target").is_none_or(|t| t == "branch")
                    && include
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|r| r == "~DEFAULT_BRANCH" || r == "~ALL" || r == default_ref);
                if !targets {
                    off_target += 1;
                }
            }
            Err(fail) => unreadable = Some(fail),
        }
    }
    let target_setting = "every ruleset on the default branch is a branch ruleset that targets it";
    if off_target > 0 {
        ctx.drift_detail(
            "ruleset-target",
            target_setting,
            "Target the default branch (~DEFAULT_BRANCH) with the ruleset.",
            &format!("{off_target} ruleset(s) do not target the default branch"),
        );
    } else if unreadable.is_some() {
        ctx.unknown(
            "ruleset-target",
            target_setting,
            "a ruleset could not be read",
        );
    } else {
        ctx.ok("ruleset-target", target_setting);
    }
    if bypass > 0 {
        ctx.drift_detail(
            "ruleset-bypass",
            setting,
            "Remove every bypass actor from the ruleset (roles, deploy keys, integrations, teams).",
            &format!("{bypass} bypass actor(s)"),
        );
    } else if inactive > 0 {
        ctx.drift_detail(
            "ruleset-bypass",
            setting,
            "Set the ruleset enforcement to active.",
            &format!("{inactive} ruleset(s) are not active"),
        );
    } else if let Some(fail) = unreadable {
        ctx.failed("ruleset-bypass", setting, &fail);
    } else if hidden > 0 {
        ctx.unknown(
            "ruleset-bypass",
            setting,
            "bypass_actors is not visible to this token (needs a ruleset editor)",
        );
    } else {
        ctx.ok("ruleset-bypass", setting);
    }
}

/// CODEOWNERS locations in GitHub's own precedence order, read at the hub
/// branch. The first location that exists wins; any error other than a 404
/// stops the search (an unreadable file must not fall through to another).
fn read_codeowners(gh: &Gh, repo: &str, branch: &str) -> Result<String, Fail> {
    for location in [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"] {
        match gh.get_text(&format!(
            "repos/{repo}/contents/{location}?ref={}",
            encode_segment(branch)
        )) {
            Ok(text) => return Ok(text),
            Err(Fail::Missing) => {}
            Err(other) => return Err(other),
        }
    }
    Err(Fail::Missing)
}

fn github_codeowners(hub: &Hub, gh: &Gh, branch: &str, ctx: &mut Ctx) {
    let repo = &hub.repo;
    match gh.get(&format!(
        "repos/{repo}/codeowners/errors?ref={}",
        encode_segment(branch)
    )) {
        Ok(doc) => {
            if items(&doc, "errors").is_empty() {
                ctx.ok("codeowners-valid", "codeowners/errors is empty");
            } else {
                ctx.drift_detail(
                    "codeowners-valid",
                    "codeowners/errors is empty",
                    "Fix the CODEOWNERS syntax errors reported by the forge.",
                    &format!("{} error(s)", items(&doc, "errors").len()),
                );
            }
        }
        Err(fail) => ctx.failed("codeowners-valid", "codeowners/errors is empty", &fail),
    }
    let content = match read_codeowners(gh, repo, branch) {
        Ok(content) => content,
        Err(Fail::Missing) => {
            ctx.drift(
                "codeowners-rules",
                "a CODEOWNERS file exists",
                "Install the CODEOWNERS template from docs/hub/templates.",
            );
            return;
        }
        Err(fail) => {
            ctx.failed("codeowners-rules", "CODEOWNERS rules", &fail);
            return;
        }
    };
    let Some(owners) = hub.owners.as_deref().map(lower) else {
        ctx.unknown(
            "codeowners-rules",
            "CODEOWNERS names the hub owners",
            "set `owners` (the owners team, @org/team) in check.json",
        );
        return;
    };
    let rules = parse_codeowners(&content);
    let names_owners = |r: &OwnerRule| r.owners.contains(&owners);
    if hub.mode == Mode::StakesLine {
        let setting = "every protected and high-stakes path is owned (the last matching rule names the owners)";
        let fix = "Add an owners rule for each path and make sure no later rule overrides it (see the CODEOWNERS template and high_stakes_paths).";
        let wanted: Vec<String> = protected_paths()
            .into_iter()
            .map(str::to_owned)
            .chain(hub.high_stakes_paths.iter().cloned())
            .collect();
        let missing = wanted
            .iter()
            .filter(|entry| {
                probes(entry).iter().any(|probe| {
                    rules
                        .iter()
                        .rev()
                        .find(|r| rule_matches(&r.pattern, probe))
                        .is_none_or(|r| !names_owners(r))
                })
            })
            .count();
        if missing == 0 && rules.iter().all(names_owners) {
            ctx.ok("codeowners-rules", setting);
        } else {
            ctx.drift_detail(
                "codeowners-rules",
                setting,
                fix,
                &format!("{missing} path(s) not owned by the owners (every rule must name them)"),
            );
        }
        return;
    }
    let setting = "a `*` rule names the owners and no later rule drops them";
    let fix =
        "Add `* @<owners>` and make every other rule name the owners too (the last match wins).";
    let star_ok = rules
        .iter()
        .find(|r| r.pattern == "*")
        .is_some_and(names_owners);
    if star_ok && rules.iter().all(names_owners) {
        ctx.ok("codeowners-rules", setting);
    } else {
        ctx.drift("codeowners-rules", setting, fix);
    }
}

/// Engagement hubs: a push ruleset restricts the protected paths and only
/// the engagement owners team may bypass it; pages stay direct-commit.
fn github_engagement_hub(hub: &Hub, gh: &Gh, ctx: &mut Ctx) {
    let repo = &hub.repo;
    let org = gh_org(repo);
    let cover = "an active push ruleset restricts every protected path";
    let bypass = "only the engagement owners team may bypass the push ruleset";
    let list = match gh.list(&format!("repos/{repo}/rulesets"), None) {
        Ok(list) => list,
        Err(fail) => {
            ctx.failed("protected-path-ruleset", cover, &fail);
            ctx.failed("protected-path-bypass", bypass, &fail);
            return;
        }
    };
    let mut restricted: Vec<String> = Vec::new();
    let mut actors: Vec<Value> = Vec::new();
    let mut hidden = false;
    let mut unreadable: Option<Fail> = None;
    for summary in list.iter().filter(|r| text(r, "target") == Some("push")) {
        let Some(id) = number(summary, "id") else {
            unreadable = Some(Fail::Unavailable("a ruleset has no id"));
            continue;
        };
        match gh.get(&format!("repos/{repo}/rulesets/{id}")) {
            Ok(doc) => {
                if text(&doc, "enforcement") != Some("active") {
                    continue;
                }
                for rule in items(&doc, "rules") {
                    if text(rule, "type") == Some("file_path_restriction") {
                        restricted.extend(
                            items(rule, "parameters.restricted_file_paths")
                                .iter()
                                .filter_map(|p| p.as_str().map(norm_pattern)),
                        );
                        match val(&doc, "bypass_actors") {
                            Some(Value::Array(a)) => actors.extend(a.iter().cloned()),
                            _ => hidden = true,
                        }
                    }
                }
            }
            Err(fail) => unreadable = Some(fail),
        }
    }
    let uncovered = protected_paths()
        .into_iter()
        .filter(|entry| !restricted.contains(&norm_pattern(entry)))
        .count();
    if uncovered == 0 {
        ctx.ok("protected-path-ruleset", cover);
    } else if let Some(fail) = &unreadable {
        ctx.failed("protected-path-ruleset", cover, fail);
    } else {
        ctx.drift_detail(
            "protected-path-ruleset",
            cover,
            "Add an active push ruleset with a file path restriction listing every path in protected-paths.txt.",
            &format!("{uncovered} protected path(s) not restricted"),
        );
    }
    let Some(owners) = hub.owners.as_deref() else {
        ctx.unknown(
            "protected-path-bypass",
            bypass,
            "set `owners` (the engagement owners team, @org/team) in check.json",
        );
        return;
    };
    if hidden {
        ctx.unknown(
            "protected-path-bypass",
            bypass,
            "bypass_actors is not visible to this token",
        );
        return;
    }
    let slug = owners.rsplit('/').next().unwrap_or(owners);
    let team_id = match gh.get(&format!("orgs/{org}/teams/{}", encode_segment(slug))) {
        Ok(team) => number(&team, "id"),
        Err(fail) => {
            ctx.failed("protected-path-bypass", bypass, &fail);
            return;
        }
    };
    let foreign = actors
        .iter()
        .filter(|a| !(text(a, "actor_type") == Some("Team") && number(a, "actor_id") == team_id))
        .count();
    if actors.is_empty() {
        ctx.drift(
            "protected-path-bypass",
            bypass,
            "Let the engagement owners team bypass the push ruleset so protected paths can be changed.",
        );
    } else if foreign > 0 || team_id.is_none() {
        ctx.drift_detail(
            "protected-path-bypass",
            bypass,
            "Remove every bypass actor except the engagement owners team.",
            &format!("{foreign} other bypass actor(s)"),
        );
    } else {
        ctx.ok("protected-path-bypass", bypass);
    }
}

/// Reader classes of a restricted hub.
struct Readers {
    set: BTreeSet<String>,
    /// The rows whose reader class could not be enumerated.
    gaps: Vec<String>,
}

impl Readers {
    fn class(
        &mut self,
        ctx: &mut Ctx,
        class: &str,
        setting: &str,
        found: Result<Vec<String>, Fail>,
    ) {
        let name = format!("readers/{class}");
        match found {
            Ok(names) => {
                ctx.push(
                    &name,
                    Status::Ok,
                    setting,
                    "",
                    &format!("{} principal(s) enumerated", names.len()),
                );
                self.set.extend(names.iter().map(|n| lower(n)));
                ctx.names(names);
            }
            Err(fail) => {
                self.gaps.push(name.clone());
                ctx.failed(&name, setting, &fail);
            }
        }
    }

    /// Compares the computed set with the intended readers plus break-glass.
    fn verdict(&self, hub: &Hub, ctx: &mut Ctx) {
        let intended: BTreeSet<String> = hub
            .readers
            .iter()
            .chain(hub.break_glass.iter())
            .map(|n| lower(n))
            .collect();
        let extra: Vec<String> = self.set.difference(&intended).cloned().collect();
        let missing: Vec<String> = intended.difference(&self.set).cloned().collect();
        let setting = "R(restricted) equals the intended readers plus break-glass accounts";
        if !extra.is_empty() {
            ctx.drift_detail(
                "reader-set",
                setting,
                "Remove access for unexpected principals (or add them to check.json if intended).",
                &format!(
                    "<restricted:{}> principal(s) can read but are not intended",
                    extra.len()
                ),
            );
            ctx.names(extra);
        } else if !self.gaps.is_empty() {
            // Every enumerated reader is intended; only the gaps are open.
            ctx.unknown(
                "reader-set",
                setting,
                &format!(
                    "every enumerated reader is intended; unknown only because of {}",
                    self.gaps.join(", ")
                ),
            );
            let mut found: Vec<String> = self.set.iter().cloned().collect();
            found.sort();
            ctx.names(found);
        } else if !missing.is_empty() {
            ctx.drift_detail(
                "reader-set",
                setting,
                "Grant the intended readers access or correct check.json.",
                &format!(
                    "<restricted:{}> intended reader(s) cannot read",
                    missing.len()
                ),
            );
            ctx.names(missing);
        } else {
            ctx.ok("reader-set", setting);
        }
    }
}

fn logins(list: Result<Vec<Value>, Fail>) -> Result<Vec<String>, Fail> {
    names_of(&list?, "login")
}

fn team_members(
    gh: &Gh,
    org: &str,
    slug: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) -> Result<(), Fail> {
    if !seen.insert(slug.to_owned()) {
        return Ok(());
    }
    let team = encode_segment(slug);
    out.extend(logins(
        gh.list(&format!("orgs/{org}/teams/{team}/members"), None),
    )?);
    // Pending team invitations become readers on acceptance.
    for invite in gh.list(&format!("orgs/{org}/teams/{team}/invitations"), None)? {
        let who = text(&invite, "login")
            .or_else(|| text(&invite, "email"))
            .ok_or(Fail::Unavailable("an invitation has no invitee"))?;
        out.push(who.to_owned());
    }
    let children = gh.list(&format!("orgs/{org}/teams/{team}/teams"), None)?;
    for child in names_of(&children, "slug")? {
        team_members(gh, org, &child, seen, out)?;
    }
    Ok(())
}

fn expand_teams(gh: &Gh, org: &str, slugs: &[String]) -> Result<Vec<String>, Fail> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for slug in slugs {
        team_members(gh, org, slug, &mut seen, &mut out)?;
    }
    Ok(out)
}

fn github_restricted_hub(
    hub: &Hub,
    gh: &Gh,
    repo_doc: &Result<Value, Fail>,
    org: &str,
    ctx: &mut Ctx,
) {
    let repo = &hub.repo;
    match repo_doc {
        Err(fail) => ctx.failed("private-repo", "the repo is private (not internal)", fail),
        Ok(doc) => {
            let private = boolean(doc, "private") == Some(true)
                && text(doc, "visibility").is_none_or(|v| v == "private");
            if private {
                ctx.ok("private-repo", "the repo is private (not internal)");
            } else {
                ctx.drift(
                    "private-repo",
                    "the repo is private (not internal)",
                    "Make the repository private; internal repositories are readable by every org member.",
                );
            }
        }
    }
    let org_doc = gh.get(&format!("orgs/{org}"));
    match &org_doc {
        Err(fail) => ctx.failed(
            "base-permission",
            "org base permission is `No permission`",
            fail,
        ),
        Ok(doc) => match text(doc, "default_repository_permission") {
            Some("none") => ctx.ok("base-permission", "org base permission is `No permission`"),
            Some(_) => ctx.drift(
                "base-permission",
                "org base permission is `No permission`",
                "Set the organization's base permission to `No permission`.",
            ),
            None => ctx.unknown(
                "base-permission",
                "org base permission is `No permission`",
                "the field is hidden from this token (needs org owner)",
            ),
        },
    }

    let mut readers = Readers {
        set: BTreeSet::new(),
        gaps: Vec::new(),
    };
    readers.class(
        ctx,
        "org-owners",
        "organization owners",
        logins(gh.list(&format!("orgs/{org}/members?role=admin"), None)),
    );
    readers.class(
        ctx,
        "enterprise-owners",
        "enterprise owners (GraphQL)",
        enterprise_owners(gh, org),
    );
    let managers = gh
        .list(&format!("orgs/{org}/security-managers"), None)
        .and_then(|teams| names_of(&teams, "slug"))
        .and_then(|slugs| expand_teams(gh, org, &slugs));
    readers.class(ctx, "security-managers", "security manager teams", managers);
    readers.class(
        ctx,
        "org-roles",
        "custom organization roles",
        org_role_assignees(gh, org),
    );
    readers.class(
        ctx,
        "collaborators",
        "direct collaborators",
        logins(gh.list(
            &format!("repos/{repo}/collaborators?affiliation=direct"),
            None,
        )),
    );
    readers.class(
        ctx,
        "outside-collaborators",
        "outside collaborators",
        logins(gh.list(
            &format!("repos/{repo}/collaborators?affiliation=outside"),
            None,
        )),
    );
    let teams = gh
        .list(&format!("repos/{repo}/teams"), None)
        .and_then(|teams| names_of(&teams, "slug"))
        .and_then(|slugs| expand_teams(gh, org, &slugs));
    readers.class(
        ctx,
        "teams",
        "teams with repo access (nested teams and pending invitations expanded)",
        teams,
    );
    let invitations = gh
        .list(&format!("repos/{repo}/invitations"), None)
        .and_then(|list| {
            list.iter()
                .map(|i| {
                    text(i, "invitee.login")
                        .or_else(|| text(i, "email"))
                        .map(str::to_owned)
                        .ok_or(Fail::Unavailable("an invitation has no invitee"))
                })
                .collect()
        });
    readers.class(ctx, "invitations", "pending invitations", invitations);
    let keys = gh
        .list(&format!("repos/{repo}/keys"), None)
        .and_then(|list| {
            names_of(&list, "title").map(|t| t.into_iter().map(|t| format!("key:{t}")).collect())
        });
    readers.class(ctx, "deploy-keys", "deploy keys", keys);
    readers.class(ctx, "apps", "app installations", app_readers(gh, org, repo));
    readers.verdict(hub, ctx);
}

/// Enterprise owners through GraphQL. A standalone org returns an empty
/// list; any failure or truncation is unknown, never ok.
fn enterprise_owners(gh: &Gh, org: &str) -> Result<Vec<String>, Fail> {
    let doc = gh.graphql(ENTERPRISE_QUERY, &[("login", org)])?;
    if !items(&doc, "errors").is_empty() {
        return Err(Fail::Unavailable("the GraphQL query returned errors"));
    }
    let connection = val(&doc, "data.organization.enterpriseOwners")
        .ok_or(Fail::Unavailable("enterprise owners are not in the reply"))?;
    if boolean(connection, "pageInfo.hasNextPage") != Some(false) {
        return Err(Fail::Unavailable(
            "enterprise owners are truncated or the page info is missing",
        ));
    }
    names_of(items(connection, "nodes"), "login")
}

fn org_role_assignees(gh: &Gh, org: &str) -> Result<Vec<String>, Fail> {
    let roles = gh.list(&format!("orgs/{org}/organization-roles"), Some("roles"))?;
    let mut out = Vec::new();
    let mut teams = Vec::new();
    for role in &roles {
        let id = number(role, "id").ok_or(Fail::Unavailable("a role has no id"))?;
        out.extend(logins(
            gh.list(&format!("orgs/{org}/organization-roles/{id}/users"), None),
        )?);
        let role_teams = gh.list(&format!("orgs/{org}/organization-roles/{id}/teams"), None)?;
        teams.extend(names_of(&role_teams, "slug")?);
    }
    out.extend(expand_teams(gh, org, &teams)?);
    Ok(out)
}

/// Apps that can read the repo: any repository permission other than
/// `metadata` (contents, pull requests, issues and the rest all expose data).
fn app_readers(gh: &Gh, org: &str, repo: &str) -> Result<Vec<String>, Fail> {
    let installs = gh.list(&format!("orgs/{org}/installations"), Some("installations"))?;
    let mut out = Vec::new();
    for install in &installs {
        let Some(Value::Object(permissions)) = val(install, "permissions") else {
            return Err(Fail::Unavailable(
                "an installation's permissions are unreadable",
            ));
        };
        let reads = permissions
            .iter()
            .any(|(k, v)| k != "metadata" && v.as_str().is_some_and(|s| !s.is_empty()));
        if !reads {
            continue;
        }
        let slug = text(install, "app_slug").ok_or(Fail::Unavailable("an app has no slug"))?;
        match text(install, "repository_selection") {
            Some("all") => out.push(format!("app:{slug}")),
            Some("selected") => {
                let id =
                    number(install, "id").ok_or(Fail::Unavailable("an installation has no id"))?;
                let repos = gh.list(
                    &format!("user/installations/{id}/repositories"),
                    Some("repositories"),
                )?;
                if repos.iter().any(|r| text(r, "full_name") == Some(repo)) {
                    out.push(format!("app:{slug}"));
                }
            }
            _ => {
                return Err(Fail::Unavailable(
                    "an installation's repo scope is unreadable",
                ))
            }
        }
    }
    Ok(out)
}

/// Actions secrets visible to the hub: names only. Values are unreadable, so
/// any secret makes this unknown with an attestation line.
fn github_secrets(gh: &Gh, repo: &str, ctx: &mut Ctx) {
    let setting = "no cross-repo or manager token is stored as an Actions secret";
    let repo_secrets = gh.list(&format!("repos/{repo}/actions/secrets"), Some("secrets"));
    let org_secrets = gh.list(
        &format!("repos/{repo}/actions/organization-secrets"),
        Some("secrets"),
    );
    let mut names = Vec::new();
    for found in [&repo_secrets, &org_secrets] {
        match found {
            Ok(list) => match names_of(list, "name") {
                Ok(n) => names.extend(n),
                Err(fail) => {
                    ctx.failed("actions-secrets", setting, &fail);
                    return;
                }
            },
            Err(fail) => {
                ctx.failed("actions-secrets", setting, fail);
                return;
            }
        }
    }
    if names.is_empty() {
        ctx.ok("actions-secrets", setting);
    } else {
        let detail = format!(
            "<restricted:{}> secret(s) visible to the hub; values are unreadable. Attest by hand that none is a cross-repo or manager token",
            names.len()
        );
        ctx.unknown("actions-secrets", setting, &detail);
        ctx.names(names);
    }
}

fn norm_pattern(p: &str) -> String {
    p.trim_start_matches('/')
        .trim_end_matches('*')
        .trim_end_matches('/')
        .to_owned()
}

// ---------------------------------------------------------------------------
// Azure DevOps
// ---------------------------------------------------------------------------

const GIT_NAMESPACE: &str = "2e9eb7ed-3c0a-47d4-87c1-0ffdd275fd87";
const PERM_READ: i64 = 2;
const PERM_FORCE_PUSH: i64 = 8;
const PERM_POLICY_EXEMPT: i64 = 128;
const PERM_EDIT_POLICIES: i64 = 2048;
const PERM_PR_CONTRIBUTE: i64 = 16384;
const PERM_PR_BYPASS: i64 = 32768;
const POLICY_MIN_REVIEWERS: &str = "fa4e907d-c16b-4a4c-9dfa-4906e5d171dd";
const POLICY_BUILD: &str = "0609b952-1397-4640-95ec-e00a01b2c241";
const POLICY_REQUIRED_REVIEWERS: &str = "fd2167ab-b0be-447a-8ec8-39368250530e";

/// The ACLs that can affect the hub repo, root first: the collection
/// (`repoV2`), the project, the repo and anything under it (its branches).
/// Other repos' tokens are ignored.
fn relevant_acls<'a>(
    doc: &'a Value,
    project_id: &str,
    repo_id: &str,
    branch: Option<&str>,
) -> Vec<&'a Value> {
    token_chain(project_id, repo_id, branch)
        .iter()
        .filter_map(|token| {
            items(doc, "value")
                .iter()
                .find(|acl| text(acl, "token").is_some_and(|t| t.eq_ignore_ascii_case(token)))
        })
        .collect()
}

/// The tokens whose ACLs can reach the hub branch, root first: the
/// collection, the project, the repo and, when a branch is given, `refs`,
/// `refs/heads` and the branch itself. Azure DevOps hex-encodes each branch
/// name segment (UTF-16LE code units). Other branches and other repos are never part
/// of the chain.
fn token_chain(project_id: &str, repo_id: &str, branch: Option<&str>) -> Vec<String> {
    let repo = format!("repoV2/{project_id}/{repo_id}");
    let mut tokens = vec![
        "repoV2".to_owned(),
        format!("repoV2/{project_id}"),
        repo.clone(),
    ];
    if let Some(branch) = branch {
        let mut current = format!("{repo}/refs");
        tokens.push(current.clone());
        current.push_str("/heads");
        tokens.push(current.clone());
        for segment in branch.split('/') {
            let hex: String = segment
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .map(|b| format!("{b:02x}"))
                .collect();
            current.push('/');
            current.push_str(&hex);
            tokens.push(current.clone());
        }
    }
    tokens
}

fn ace_entries(acl: &Value) -> Vec<(String, &Value)> {
    match acl.get("acesDictionary") {
        Some(Value::Object(entries)) => entries
            .iter()
            .map(|(key, ace)| (text(ace, "descriptor").unwrap_or(key).to_owned(), ace))
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether a principal (a user's own descriptor plus every group they are
/// in) holds `bit` on the chain's leaf. Walking from the most specific token
/// up: a Deny on any of the principals wins at that token, else an Allow
/// wins, else the parent decides unless this ACL turned inheritance off. So
/// an explicit Allow on a child beats a Deny inherited from an ancestor.
fn effective(chain: &[&Value], principals: &BTreeSet<String>, bit: i64) -> bool {
    for acl in chain.iter().rev() {
        let (mut allow, mut deny) = (false, false);
        for (descriptor, ace) in ace_entries(acl) {
            if principals.contains(&descriptor) {
                deny |= number(ace, "deny").unwrap_or(0) & bit != 0;
                allow |= number(ace, "allow").unwrap_or(0) & bit != 0;
            }
        }
        if deny {
            return false;
        }
        if allow {
            return true;
        }
        if boolean(acl, "inheritPermissions") == Some(false) {
            return false;
        }
    }
    false
}
/// Descriptors allowed any permission bit in `mask`.
fn granted(chain: &[&Value], mask: i64) -> Vec<String> {
    let descriptors: BTreeSet<String> = chain
        .iter()
        .flat_map(|acl| ace_entries(acl).into_iter().map(|(d, _)| d))
        .collect();
    descriptors
        .into_iter()
        .filter(|d| {
            let own: BTreeSet<String> = std::iter::once(d.clone()).collect();
            (0..16)
                .map(|n| 1i64 << n)
                .filter(|b| mask & b != 0)
                .any(|bit| effective(chain, &own, bit))
        })
        .collect()
}

struct Expansion {
    users: BTreeSet<String>,
    /// Requested descriptor to display name.
    names: BTreeMap<String, String>,
    /// Principals that could not be expanded, each with the reason, so
    /// they can be attested by hand.
    unresolved: Vec<String>,
    build_services: BTreeSet<String>,
    /// Every resolved user: (name, requested descriptor, is a build service).
    leaves: Vec<(String, String, bool)>,
    /// Member descriptor to the groups that directly contain it.
    parents: BTreeMap<String, BTreeSet<String>>,
}

impl Expansion {
    /// The descriptor itself plus every group above it.
    fn principals_of(&self, descriptor: &str) -> BTreeSet<String> {
        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut queue = vec![descriptor.to_owned()];
        while let Some(next) = queue.pop() {
            if found.insert(next.clone()) {
                if let Some(groups) = self.parents.get(&next) {
                    queue.extend(groups.iter().cloned());
                }
            }
        }
        found
    }
}

fn account_of(identity: &Value) -> String {
    // A Build Service identity's account and providerDisplayName are a bare
    // GUID; customDisplayName ("<project> Build Service (<org>)") is readable.
    if is_build_service(identity) {
        if let Some(name) = text(identity, "customDisplayName").filter(|n| !n.is_empty()) {
            return name.to_owned();
        }
    }
    text(identity, "properties.Account.$value")
        .or_else(|| text(identity, "providerDisplayName"))
        .unwrap_or("")
        .to_owned()
}

/// A principal's name for a report line, falling back to its descriptor.
fn label<'a>(name: &'a str, descriptor: &'a str) -> &'a str {
    if name.is_empty() {
        descriptor
    } else {
        name
    }
}

/// A Build Service identity: a `ServiceIdentity` descriptor, or an account or
/// display name that starts with `Build\`.
fn is_build_service(identity: &Value) -> bool {
    let build_prefix = |s: Option<&str>| s.is_some_and(|s| lower(s).starts_with("build\\"));
    text(identity, "descriptor")
        .is_some_and(|d| d.starts_with("Microsoft.TeamFoundation.ServiceIdentity;"))
        || build_prefix(text(identity, "properties.Account.$value"))
        || build_prefix(text(identity, "providerDisplayName"))
}

/// Identity descriptors (`Microsoft.TeamFoundation.Identity;S-...`) and graph
/// subject descriptors (`vssgp.`, `aad.`, ...) go in different parameters.
fn is_identity_descriptor(descriptor: &str) -> bool {
    descriptor.contains(';')
}

/// Expands groups to users. Entra groups (`aadgp.`) cannot be expanded from
/// the identity service even when `members` is present and empty, and a
/// descriptor the service cannot resolve at all is the same: both count as
/// unresolved.
fn expand_identities(az: &Az, roots: &[String]) -> Result<Expansion, Fail> {
    let mut expansion = Expansion {
        users: BTreeSet::new(),
        names: BTreeMap::new(),
        unresolved: Vec::new(),
        build_services: BTreeSet::new(),
        leaves: Vec::new(),
        parents: BTreeMap::new(),
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = roots.to_vec();
    let mut rounds = 0;
    while !queue.is_empty() {
        rounds += 1;
        if rounds > 12 {
            return Err(Fail::Unavailable("group nesting is too deep to expand"));
        }
        queue.retain(|d| seen.insert(d.clone()));
        let (identity, graph): (Vec<String>, Vec<String>) = queue
            .iter()
            .cloned()
            .partition(|d| is_identity_descriptor(d));
        let mut next = Vec::new();
        for (param, batch) in [("descriptors", identity), ("subjectDescriptors", graph)] {
            if batch.is_empty() {
                continue;
            }
            for descriptor in &batch {
                // One descriptor per request: Azure DevOps answers a batched
                // `ExpandedDown` read with HTTP 500 (TF400898) even when every
                // descriptor alone succeeds.
                let reply = az.get_vssps(
                    "_apis/identities",
                    &[
                        (param, descriptor),
                        ("queryMembership", "ExpandedDown"),
                        ("api-version", AZ_API),
                    ],
                )?;
                // ACLs name collection groups by a short SID that the reply
                // returns in canonical long form, so with one descriptor per
                // request a lone reply entry is the answer.
                let value = items(&reply, "value");
                let found = value
                    .iter()
                    .find(|i| {
                        text(i, "descriptor") == Some(descriptor)
                            || text(i, "subjectDescriptor") == Some(descriptor)
                    })
                    .or_else(|| match value {
                        [only] if !only.is_null() => Some(only),
                        _ => None,
                    });
                let Some(identity) = found else {
                    expansion
                        .unresolved
                        .push(format!("{descriptor} (not returned by the identities API)"));
                    continue;
                };
                let name = account_of(identity);
                expansion.names.insert(descriptor.clone(), name.clone());
                if boolean(identity, "isContainer") == Some(true) {
                    let entra = [
                        text(identity, "subjectDescriptor"),
                        Some(descriptor.as_str()),
                    ]
                    .iter()
                    .flatten()
                    .any(|d| d.starts_with("aadgp."));
                    if entra {
                        expansion.unresolved.push(format!(
                            "{} (Entra group: members not expandable)",
                            label(&name, descriptor)
                        ));
                    }
                    match val(identity, "members").and_then(Value::as_array) {
                        Some(members) => {
                            for member in members.iter().filter_map(Value::as_str) {
                                expansion
                                    .parents
                                    .entry(member.to_owned())
                                    .or_default()
                                    .insert(descriptor.clone());
                                next.push(member.to_owned());
                            }
                        }
                        None => expansion.unresolved.push(format!(
                            "{} (group without a member list)",
                            label(&name, descriptor)
                        )),
                    }
                } else if name.is_empty() {
                    expansion
                        .unresolved
                        .push(format!("{descriptor} (identity without an account name)"));
                } else {
                    let build = is_build_service(identity);
                    if build {
                        expansion.build_services.insert(name.clone());
                    }
                    expansion
                        .leaves
                        .push((name.clone(), descriptor.clone(), build));
                    expansion.users.insert(name);
                }
            }
        }
        queue = next;
    }
    Ok(expansion)
}

fn check_azure(hub: &Hub, ctx: &mut Ctx) {
    let parts: Vec<&str> = hub.repo.split('/').collect();
    let (organization, project, repo_name) = (parts[0], parts[1], parts[2]);
    let az = match Az::new(&hub.host, organization) {
        Ok(az) => az,
        Err(fail) => {
            ctx.failed(
                "credentials",
                "`az` on PATH, signed in with `az login`",
                &fail,
            );
            return;
        }
    };
    // `connectionData` takes no api-version.
    match az.get("_apis/connectionData", &[]) {
        Ok(doc) => {
            // Entra descriptors end in `<tenant>\<account>`.
            let account = text(&doc, "authenticatedUser.properties.Account.$value")
                .or_else(|| {
                    text(&doc, "authenticatedUser.descriptor")
                        .and_then(|d| d.rsplit_once('\\'))
                        .map(|(_, a)| a)
                })
                .or_else(|| text(&doc, "authenticatedUser.providerDisplayName"));
            match account {
                Some(a) if lower(a) == lower(&hub.admin_account) => {
                    ctx.ok(
                        "identity",
                        "the token authenticates as the hub's admin_account",
                    );
                }
                Some(_) => {
                    ctx.drift(
                        "identity",
                        "the token authenticates as the hub's admin_account",
                        "Export a PAT for the admin_account named in check.json.",
                    );
                    return;
                }
                None => {
                    ctx.unknown(
                        "identity",
                        "the token's identity",
                        "the reply has no account",
                    );
                    return;
                }
            }
        }
        Err(fail) => {
            ctx.failed("identity", "the token's identity", &fail);
            return;
        }
    }
    let project_doc = az.get(
        &format!("_apis/projects/{}", encode(project)),
        &[("api-version", AZ_API)],
    );
    let repo_doc = az.get(
        &format!(
            "{}/_apis/git/repositories/{}",
            encode(project),
            encode(repo_name)
        ),
        &[("api-version", AZ_API)],
    );
    let ids = match (&project_doc, &repo_doc) {
        (Ok(p), Ok(r)) => text(p, "id")
            .zip(text(r, "id"))
            .map(|(a, b)| (a.to_owned(), b.to_owned())),
        _ => None,
    };
    let Some((project_id, repo_id)) = ids else {
        ctx.unknown(
            "repository",
            "the project and repository resolve to ids",
            "the project or repository could not be read",
        );
        return;
    };
    let acls = azure_acls(&az, &project_id);
    // The branch to audit: configured, else the repo's own default branch.
    let branch: Result<String, Fail> = match &hub.branch {
        Some(b) => Ok(b.clone()),
        None => repo_doc.clone().and_then(|doc| {
            text(&doc, "defaultBranch")
                .and_then(|b| b.strip_prefix("refs/heads/"))
                .filter(|b| valid_branch(b))
                .map(str::to_owned)
                .ok_or(Fail::Unavailable(
                    "the repository's default branch is not in the reply",
                ))
        }),
    };
    // Branch-scoped hubs cannot be judged without the branch; a restricted
    // hub's Read check is repo-level and does not need one.
    let branch = match (&branch, hub.tier) {
        (Ok(b), _) => b.clone(),
        (Err(_), Tier::Restricted) => String::new(),
        (Err(fail), _) => {
            ctx.failed("default-branch", "the branch to audit is known", fail);
            if hub.tier == Tier::Org {
                azure_ci_settings(&az, project, ctx);
            }
            return;
        }
    };
    let scope = AzScope {
        branch: &branch,
        organization,
        project,
        project_id: &project_id,
        repo_id: &repo_id,
    };
    match hub.tier {
        Tier::Org => azure_org_hub(hub, &az, &scope, &acls, ctx),
        Tier::Engagement => azure_engagement_hub(hub, &az, &scope, ctx),
        Tier::Restricted => azure_restricted_hub(hub, &az, &scope, &project_doc, &acls, ctx),
    }
}

/// The Git ACLs that reach the hub repo. `collection` is false when only the
/// project subtree could be read: the collection-level ACL (`repoV2`) needs
/// Project Collection Administrator rights, which a project admin lacks.
struct Acls {
    doc: Value,
    collection: bool,
}

const COLLECTION_UNREAD: &str = "the collection-level ACL is readable only by Project Collection Administrators, and a grant there could still allow this; everything below it was checked";

/// Reads from the collection down; a project admin refused there falls back
/// to the project subtree so the project and repo levels are still judged.
fn azure_acls(az: &Az, project_id: &str) -> Result<Acls, Fail> {
    match az.acls("repoV2") {
        Ok(doc) => Ok(Acls {
            doc,
            collection: true,
        }),
        Err(Fail::Denied) => az.acls(&format!("repoV2/{project_id}")).map(|doc| Acls {
            doc,
            collection: false,
        }),
        Err(fail) => Err(fail),
    }
}

/// Whether an unread collection ACL could still reach the chain's leaf:
/// only when no ACL below it turned inheritance off.
fn collection_blind(acls: &Acls, chain: &[&Value]) -> bool {
    !acls.collection
        && !chain
            .iter()
            .any(|a| boolean(a, "inheritPermissions") == Some(false))
}

/// `ok`, unless an unread collection ACL could still grant what the chain
/// denies: then the setting is `unknown`, not passed.
fn acl_ok(ctx: &mut Ctx, acls: &Acls, chain: &[&Value], name: &str, setting: &str) {
    if !collection_blind(acls, chain) {
        ctx.ok(name, setting);
    } else {
        ctx.unknown(name, setting, COLLECTION_UNREAD);
    }
}

struct AzScope<'a> {
    branch: &'a str,
    organization: &'a str,
    project: &'a str,
    project_id: &'a str,
    repo_id: &'a str,
}

fn azure_policies(az: &Az, scope: &AzScope, branch: &str) -> Result<Vec<Value>, Fail> {
    let reply = az.get(
        &format!("{}/_apis/policy/configurations", encode(scope.project)),
        &[("api-version", AZ_API)],
    )?;
    let ref_name = format!("refs/heads/{branch}");
    Ok(items(&reply, "value")
        .iter()
        .filter(|p| {
            boolean(p, "isEnabled") == Some(true)
                && boolean(p, "isBlocking") == Some(true)
                && items(p, "settings.scope").iter().any(|s| {
                    let repo_ok = text(s, "repositoryId").is_none_or(|r| r == scope.repo_id);
                    repo_ok && text(s, "refName") == Some(&ref_name)
                })
        })
        .cloned()
        .collect())
}

fn policies_of<'a>(policies: &'a [Value], type_id: &str) -> Vec<&'a Value> {
    policies
        .iter()
        .filter(|p| text(p, "type.id") == Some(type_id))
        .collect()
}

const VOTE_CHECKS: [(&str, &str); 5] = [
    ("reset-votes-on-push", "settings.resetOnSourcePush"),
    ("creator-vote", "settings.creatorVoteCounts"),
    ("last-pusher-vote", "settings.blockLastPusherVote"),
    ("last-iteration-vote", "settings.requireVoteOnLastIteration"),
    ("no-downvote-completion", "settings.allowDownvotes"),
];

/// Vote rules of the minimum-reviewers policy.
fn vote_checks(ctx: &mut Ctx, policy: &Value) {
    let doc = Ok(policy.clone());
    for (name, path) in VOTE_CHECKS {
        let (want, setting, fix) = match name {
            "reset-votes-on-push" => (
                true,
                "reset all approval votes on new pushes",
                "Enable `Reset all approval votes` on new changes.",
            ),
            "creator-vote" => (
                false,
                "requestors cannot approve their own changes",
                "Disallow requestors approving their own changes.",
            ),
            "last-pusher-vote" => (
                true,
                "the most recent pusher cannot approve",
                "Prohibit the most recent pusher from approving their own changes.",
            ),
            "last-iteration-vote" => (
                true,
                "approval is required on the most recent iteration",
                "Require approval on the most recent iteration.",
            ),
            _ => (
                false,
                "completion is blocked when a reviewer votes to wait or reject",
                "Disable `Allow completion even if some reviewers vote to wait or reject`.",
            ),
        };
        want_bool(ctx, name, &doc, path, want, setting, fix);
    }
}

fn tail(name: &str) -> String {
    lower(name.rsplit('\\').next().unwrap_or(name))
}

/// Whether an identity is the owners group. When `owners` carries a scope
/// (`[project]\name`) the whole name must match; a bare name matches by the
/// group name alone.
fn is_owners(name: &str, owners: &str) -> bool {
    if owners.contains('\\') {
        lower(name) == lower(owners)
    } else {
        tail(name) == lower(owners)
    }
}

/// Whether every required reviewer of every given policy is the owners group.
/// Reviewer ids are resolved through the identity service.
fn reviewers_are_owners(az: &Az, policies: &[&Value], owners: &str) -> Result<bool, Fail> {
    let mut ids: Vec<&str> = Vec::new();
    for policy in policies {
        let own = items(policy, "settings.requiredReviewerIds");
        if own.is_empty() {
            return Ok(false);
        }
        for id in own {
            ids.push(
                id.as_str()
                    .ok_or(Fail::Unavailable("a reviewer id is not text"))?,
            );
        }
    }
    let joined = ids.join(",");
    let reply = az.get_vssps(
        "_apis/identities",
        &[("identityIds", &joined), ("api-version", AZ_API)],
    )?;
    for id in ids {
        let entry = items(&reply, "value")
            .iter()
            .find(|i| text(i, "id") == Some(id))
            .ok_or(Fail::Unavailable(
                "a required reviewer could not be resolved",
            ))?;
        if !is_owners(&account_of(entry), owners) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn azure_org_hub(hub: &Hub, az: &Az, scope: &AzScope, acls: &Result<Acls, Fail>, ctx: &mut Ctx) {
    let policies = azure_policies(az, scope, scope.branch);
    match &policies {
        Err(fail) => {
            for name in [
                "min-reviewers",
                "reset-votes-on-push",
                "creator-vote",
                "last-pusher-vote",
                "last-iteration-vote",
                "no-downvote-completion",
                "creator-vote/auto-reviewers",
                "required-build",
                "required-build-repo",
                "build-immediate",
                "protected-path-policy",
            ] {
                ctx.failed(name, "branch policies", fail);
            }
        }
        Ok(list) => {
            let mins = policies_of(list, POLICY_MIN_REVIEWERS);
            match mins.first() {
                None => {
                    let fix = "Enable and require the `Minimum number of reviewers` branch policy.";
                    ctx.drift("min-reviewers", "minimum reviewers >= 1", fix);
                    for (name, _) in VOTE_CHECKS {
                        ctx.drift(name, "minimum-reviewers vote rules", fix);
                    }
                }
                Some(min) => {
                    match number(min, "settings.minimumApproverCount") {
                        Some(n) if n >= 1 => ctx.ok("min-reviewers", "minimum reviewers >= 1"),
                        Some(_) => ctx.drift(
                            "min-reviewers",
                            "minimum reviewers >= 1",
                            "Require at least one reviewer.",
                        ),
                        None => ctx.unknown("min-reviewers", "minimum reviewers", "field absent"),
                    }
                    vote_checks(ctx, min);
                }
            }
            // Automatically included reviewers: requestors may not approve
            // their own changes through any of these policies.
            let autos = policies_of(list, POLICY_REQUIRED_REVIEWERS);
            if !autos.is_empty() {
                let setting = "requestors cannot approve through automatically included reviewers";
                let flags: Vec<Option<bool>> = autos
                    .iter()
                    .map(|p| boolean(p, "settings.creatorVoteCounts"))
                    .collect();
                if flags.contains(&Some(true)) {
                    ctx.drift(
                        "creator-vote/auto-reviewers",
                        setting,
                        "Disable `Allow requestors to approve their own changes` on every automatically included reviewers policy.",
                    );
                } else if flags.contains(&None) {
                    ctx.unknown(
                        "creator-vote/auto-reviewers",
                        setting,
                        "creatorVoteCounts is absent from a policy",
                    );
                } else {
                    ctx.ok("creator-vote/auto-reviewers", setting);
                }
            }
            azure_build_policy(az, scope, list, ctx);
            azure_path_policy(hub, az, list, true, ctx);
        }
    }
    azure_bypass(acls, scope, ctx);
    azure_edit_policies(hub, az, acls, scope, ctx);
    azure_build_service(az, acls, scope, ctx);
    azure_ci_settings(az, scope.project, ctx);
}

fn azure_build_policy(az: &Az, scope: &AzScope, list: &[Value], ctx: &mut Ctx) {
    let setting = "a required build validation runs the loam-hub-gate pipeline";
    let Some(policy) = policies_of(list, POLICY_BUILD).first().copied() else {
        for name in ["required-build", "required-build-repo", "build-immediate"] {
            ctx.drift(
                name,
                setting,
                "Add a blocking build validation policy for the loam-hub-gate pipeline.",
            );
        }
        return;
    };
    let duration = match val(policy, "settings.validDuration") {
        Some(Value::Number(n)) => n.parse::<f64>().ok(),
        _ => None,
    };
    let immediate =
        "the build runs immediately when updated (validDuration 0, not queueOnSourceUpdateOnly)";
    let queue_only = boolean(policy, "settings.queueOnSourceUpdateOnly");
    match (duration, queue_only) {
        (Some(0.0), Some(false)) => ctx.ok("build-immediate", immediate),
        (Some(_), _) | (_, Some(true)) => ctx.drift(
            "build-immediate",
            immediate,
            "Set the build validation's expiry to `Immediately when main is updated` (validDuration 0) and turn off `queueOnSourceUpdateOnly`.",
        ),
        _ => ctx.unknown(
            "build-immediate",
            immediate,
            "validDuration or queueOnSourceUpdateOnly is absent",
        ),
    }
    let Some(def) = number(policy, "settings.buildDefinitionId") else {
        ctx.unknown("required-build", setting, "the policy names no pipeline");
        ctx.unknown(
            "required-build-repo",
            setting,
            "the policy names no pipeline",
        );
        return;
    };
    match az.get(
        &format!("{}/_apis/build/definitions", encode(scope.project)),
        &[("api-version", AZ_API)],
    ) {
        Ok(defs) => {
            let found = items(&defs, "value")
                .iter()
                .find(|d| number(d, "id") == Some(def));
            match found.and_then(|d| text(d, "name")) {
                Some(GATE_CHECK) => ctx.ok("required-build", setting),
                Some(_) => ctx.drift(
                    "required-build",
                    setting,
                    "Point the build validation at the loam-hub-gate pipeline.",
                ),
                None => ctx.drift(
                    "required-build",
                    setting,
                    "The build validation names a pipeline that does not exist; point it at loam-hub-gate.",
                ),
            }
            let repo_setting = "the gate pipeline's source repository is the hub repo";
            match found.and_then(|d| text(d, "repository.id")) {
                Some(id) if id == scope.repo_id => ctx.ok("required-build-repo", repo_setting),
                Some(_) => ctx.drift(
                    "required-build-repo",
                    repo_setting,
                    "The gate pipeline builds a different repository; a gate that checks out other code proves nothing.",
                ),
                None => ctx.unknown(
                    "required-build-repo",
                    repo_setting,
                    "the pipeline's repository is not in the reply",
                ),
            }
        }
        Err(fail) => {
            ctx.failed("required-build", setting, &fail);
            ctx.failed("required-build-repo", setting, &fail);
        }
    }
}

/// Required-reviewers policies: every protected path (and, in stakes-line
/// mode, every high-stakes path) is covered, the reviewers are the owners
/// group, and in full-review mode one policy covers all paths.
fn azure_path_policy(hub: &Hub, az: &Az, list: &[Value], org_hub: bool, ctx: &mut Ctx) {
    let setting =
        "required-reviewers policies cover every protected path with the owners as reviewers";
    let req = policies_of(list, POLICY_REQUIRED_REVIEWERS);
    let all_setting = "a required-reviewers policy covers all paths with the owners as reviewers";
    let need_all = org_hub && hub.mode == Mode::FullReview;
    if req.is_empty() {
        ctx.drift(
            "protected-path-policy",
            setting,
            "Add a required-reviewers policy naming the owners group.",
        );
        if need_all {
            ctx.drift(
                "all-paths-owners-policy",
                all_setting,
                "Add a required-reviewers policy with no path filter naming the owners group.",
            );
        }
        return;
    }
    // Per policy: include patterns (none means every path) and `!` exclusions.
    struct Filter {
        includes: Vec<String>,
        excludes: Vec<String>,
    }
    let filters: Vec<Filter> = req
        .iter()
        .map(|policy| {
            let raw: Vec<&str> = items(policy, "settings.filenamePatterns")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            Filter {
                includes: raw
                    .iter()
                    .filter(|p| !p.starts_with('!'))
                    .map(|p| norm_pattern(p))
                    .collect(),
                excludes: raw
                    .iter()
                    .filter_map(|p| p.strip_prefix('!'))
                    .map(norm_pattern)
                    .collect(),
            }
        })
        .collect();
    let covers_all = |f: &Filter| f.includes.is_empty() || f.includes.iter().any(String::is_empty);
    let all_paths = filters
        .iter()
        .any(|f| covers_all(f) && f.excludes.is_empty());
    let wanted: Vec<String> = protected_paths()
        .into_iter()
        .map(str::to_owned)
        .chain(if org_hub && hub.mode == Mode::StakesLine {
            hub.high_stakes_paths.clone()
        } else {
            Vec::new()
        })
        .collect();
    let uncovered = wanted
        .iter()
        .filter(|entry| {
            let want = norm_pattern(entry);
            !filters.iter().any(|f| {
                let excluded = f
                    .excludes
                    .iter()
                    .any(|e| e.is_empty() || want == *e || want.starts_with(&format!("{e}/")));
                let included = covers_all(f)
                    || f.includes
                        .iter()
                        .any(|p| *p == want || p.ends_with(&format!("/{want}")));
                included && !excluded
            })
        })
        .count();
    let owners_ok: Result<Option<bool>, Fail> = match hub.owners.as_deref() {
        None => Ok(None),
        Some(owners) => reviewers_are_owners(az, &req, owners).map(Some),
    };
    let verdict = |ctx: &mut Ctx, name: &str, setting: &str, covered: bool, detail: &str| {
        if !covered {
            ctx.drift_detail(
                name,
                setting,
                "List every path in the policy and name the owners group as the required reviewer.",
                detail,
            );
            return;
        }
        match &owners_ok {
            Ok(Some(true)) => ctx.ok(name, setting),
            Ok(Some(false)) => ctx.drift_detail(
                name,
                setting,
                "Name the owners group (and only it) as the required reviewer.",
                "a required reviewer is not the owners group",
            ),
            Ok(None) => ctx.unknown(
                name,
                setting,
                "set `owners` (the owners group) in check.json to verify the reviewers",
            ),
            Err(fail) => ctx.failed(name, setting, fail),
        }
    };
    verdict(
        ctx,
        "protected-path-policy",
        setting,
        uncovered == 0,
        &format!("{uncovered} path(s) uncovered"),
    );
    if need_all {
        verdict(
            ctx,
            "all-paths-owners-policy",
            all_setting,
            all_paths,
            "no policy covers all paths",
        );
    }
}

/// "Bypass policies" (push and PR completion) and force push must be denied
/// to every principal, resolved through the whole ACL chain.
fn azure_bypass(acls: &Result<Acls, Fail>, scope: &AzScope, ctx: &mut Ctx) {
    let setting = "no principal can bypass policies";
    let force = "no principal can force push";
    match acls {
        Err(fail) => {
            ctx.failed("no-bypass", setting, fail);
            ctx.failed("no-force-push", force, fail);
        }
        Ok(acls) => {
            let chain = relevant_acls(
                &acls.doc,
                scope.project_id,
                scope.repo_id,
                Some(scope.branch),
            );
            let forced = granted(&chain, PERM_FORCE_PUSH).len();
            if forced == 0 {
                acl_ok(ctx, acls, &chain, "no-force-push", force);
            } else {
                ctx.drift_detail(
                    "no-force-push",
                    force,
                    "Deny `Force push` to every group.",
                    &format!("{forced} principal grant(s) allow force push"),
                );
            }
            let bypass = granted(&chain, PERM_POLICY_EXEMPT | PERM_PR_BYPASS).len();
            if bypass == 0 {
                acl_ok(ctx, acls, &chain, "no-bypass", setting);
            } else {
                ctx.drift_detail(
                    "no-bypass",
                    setting,
                    "Deny `Bypass policies when pushing` and `Bypass policies when completing pull requests` to every group.",
                    &format!("{bypass} principal grant(s) allow a bypass"),
                );
            }
        }
    }
}

/// "Edit policies" belongs to the owners group alone (Project Collection
/// Administrators hold it unavoidably).
fn azure_edit_policies(
    hub: &Hub,
    az: &Az,
    acls: &Result<Acls, Fail>,
    scope: &AzScope,
    ctx: &mut Ctx,
) {
    let setting = "only the owners group can edit branch policies";
    let acls = match acls {
        Ok(acls) => acls,
        Err(fail) => {
            ctx.failed("edit-policies", setting, fail);
            return;
        }
    };
    let chain = relevant_acls(
        &acls.doc,
        scope.project_id,
        scope.repo_id,
        Some(scope.branch),
    );
    let roots = granted(&chain, PERM_EDIT_POLICIES);
    if roots.is_empty() {
        acl_ok(ctx, acls, &chain, "edit-policies", setting);
        return;
    }
    let Some(owners) = hub.owners.as_deref() else {
        ctx.unknown(
            "edit-policies",
            setting,
            "set `owners` (the owners group) in check.json to verify who can edit policies",
        );
        return;
    };
    match expand_identities(az, &roots) {
        Err(fail) => ctx.failed("edit-policies", setting, &fail),
        Ok(exp) => {
            let pca = format!(
                "[{}]\\project collection administrators",
                lower(scope.organization)
            );
            let foreign = roots
                .iter()
                .filter(|d| match exp.names.get(*d) {
                    Some(name) => lower(name) != pca && !is_owners(name, owners),
                    None => false,
                })
                .count();
            if foreign > 0 {
                ctx.drift_detail(
                    "edit-policies",
                    setting,
                    "Deny `Edit policies` to every group except the owners group.",
                    &format!("{foreign} principal(s) beyond the owners can edit policies"),
                );
            } else if !exp.unresolved.is_empty() {
                ctx.unknown(
                    "edit-policies",
                    setting,
                    "a principal holding Edit policies could not be resolved",
                );
                ctx.names(exp.unresolved.clone());
            } else {
                acl_ok(ctx, acls, &chain, "edit-policies", setting);
            }
        }
    }
}

/// Build Service identities must lack "Contribute to pull requests".
fn azure_build_service(az: &Az, acls: &Result<Acls, Fail>, scope: &AzScope, ctx: &mut Ctx) {
    let setting = "Build Service identities lack Contribute to pull requests";
    let acls = match acls {
        Ok(acls) => acls,
        Err(fail) => {
            ctx.failed("build-service-no-pr-contribute", setting, fail);
            return;
        }
    };
    let chain = relevant_acls(
        &acls.doc,
        scope.project_id,
        scope.repo_id,
        Some(scope.branch),
    );
    let roots = granted(&chain, PERM_PR_CONTRIBUTE);
    match expand_identities(az, &roots) {
        Err(fail) => ctx.failed("build-service-no-pr-contribute", setting, &fail),
        Ok(exp) => {
            let found = exp.build_services.len();
            if found > 0 {
                ctx.drift_detail(
                    "build-service-no-pr-contribute",
                    setting,
                    "Deny `Contribute to pull requests` to the project and collection Build Service identities.",
                    &format!("{found} Build Service identity(ies) can contribute"),
                );
            } else if !exp.unresolved.is_empty() {
                ctx.unknown(
                    "build-service-no-pr-contribute",
                    setting,
                    "a group with Contribute to pull requests could not be expanded",
                );
                ctx.names(exp.unresolved.clone());
            } else {
                acl_ok(ctx, acls, &chain, "build-service-no-pr-contribute", setting);
            }
        }
    }
}

/// Engagement hubs on Azure DevOps: direct pushes cannot be restricted by
/// path, so the path rule is unknown unless the hub opts into required PRs.
fn azure_engagement_hub(hub: &Hub, az: &Az, scope: &AzScope, ctx: &mut Ctx) {
    if !hub.engagement_requires_pr {
        ctx.unknown(
            "protected-path-rule",
            "protected paths need review while pages stay direct-commit",
            "Azure DevOps cannot restrict direct pushes by path; set engagement_requires_pr: true in check.json if this hub requires pull requests",
        );
        return;
    }
    match azure_policies(az, scope, scope.branch) {
        Ok(list) => {
            let setting = "a pull-request-required policy applies to the default branch";
            match policies_of(&list, POLICY_MIN_REVIEWERS)
                .first()
                .and_then(|p| number(p, "settings.minimumApproverCount"))
            {
                Some(n) if n >= 1 => ctx.ok("pr-required", setting),
                _ => ctx.drift(
                    "pr-required",
                    setting,
                    "Enable the `Minimum number of reviewers` policy (at least one) on the default branch.",
                ),
            }
            azure_path_policy(hub, az, &list, false, ctx);
        }
        Err(fail) => {
            ctx.failed(
                "pr-required",
                "a pull-request-required policy applies to the default branch",
                &fail,
            );
            ctx.failed(
                "protected-path-policy",
                "required-reviewers policies cover every protected path",
                &fail,
            );
        }
    }
}

fn azure_restricted_hub(
    hub: &Hub,
    az: &Az,
    scope: &AzScope,
    project_doc: &Result<Value, Fail>,
    acls: &Result<Acls, Fail>,
    ctx: &mut Ctx,
) {
    match project_doc {
        Ok(doc) => match text(doc, "visibility") {
            Some("private") => ctx.ok("private-project", "the project is private"),
            Some(_) => ctx.drift(
                "private-project",
                "the project is private",
                "Make the dedicated project private.",
            ),
            None => ctx.unknown("private-project", "the project is private", "field absent"),
        },
        Err(fail) => ctx.failed("private-project", "the project is private", fail),
    }
    azure_ci_settings(az, scope.project, ctx);
    azure_no_pipelines(az, scope.project, ctx);

    let mut readers = Readers {
        set: BTreeSet::new(),
        gaps: Vec::new(),
    };
    let acls = match acls {
        Ok(acls) => acls,
        Err(fail) => {
            ctx.failed("readers/repo-acl", "the repository ACL", fail);
            ctx.unknown(
                "reader-set",
                "R(restricted) equals the intended readers plus break-glass accounts",
                "the repository ACL could not be read",
            );
            return;
        }
    };
    // Read is a repo-level permission: the chain stops at the repo token.
    let chain = relevant_acls(&acls.doc, scope.project_id, scope.repo_id, None);

    // Inheritance Off, or the project's Readers/Contributors lack Read.
    let project_token = format!("repoV2/{}", scope.project_id);
    let repo_token = format!("{project_token}/{}", scope.repo_id);
    let inherit = chain
        .iter()
        .find(|a| text(a, "token") == Some(repo_token.as_str()))
        .and_then(|a| boolean(a, "inheritPermissions"))
        != Some(false);
    let ancestors: Vec<&Value> = chain
        .iter()
        .copied()
        .filter(|a| matches!(text(a, "token"), Some(t) if t == "repoV2" || t == project_token))
        .collect();
    // With inheritance on, an unread collection ACL could add readers.
    let blind = collection_blind(acls, &chain);
    if blind {
        readers.gaps.push("readers/collection-acl".to_owned());
        ctx.unknown(
            "readers/collection-acl",
            "the collection-level ACL adds no readers",
            COLLECTION_UNREAD,
        );
    }
    let broad_roots = granted(&ancestors, PERM_READ);
    let inheritance_setting =
        "repo inheritance is Off, or project Readers and Contributors lack Read";
    match expand_identities(az, &broad_roots) {
        Err(fail) => ctx.failed("inheritance", inheritance_setting, &fail),
        Ok(exp) => {
            let broad = exp.names.values().any(|n| {
                let n = n.to_ascii_lowercase();
                n.ends_with("\\readers") || n.ends_with("\\contributors")
            });
            if !inherit {
                ctx.ok("inheritance", inheritance_setting);
            } else if !broad && collection_blind(acls, &chain) {
                ctx.unknown(
                    "inheritance",
                    inheritance_setting,
                    "project Readers and Contributors lack Read at the project and repo; only a collection-level grant to them is unchecked (readable by Project Collection Administrators)",
                );
            } else if !broad {
                ctx.ok("inheritance", inheritance_setting);
            } else {
                ctx.drift(
                    "inheritance",
                    inheritance_setting,
                    "Turn repository permission inheritance Off, or remove Read from the project's Readers and Contributors.",
                );
            }
        }
    }
    // Every principal named in the chain, expanded; each user is then judged
    // on their own set of principals (themselves plus all their groups).
    let roots: Vec<String> = chain
        .iter()
        .flat_map(|acl| ace_entries(acl).into_iter().map(|(d, _)| d))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    match expand_identities(az, &roots) {
        Ok(exp) => {
            let mut users: BTreeSet<String> = BTreeSet::new();
            let mut builds: BTreeSet<String> = BTreeSet::new();
            for (name, descriptor, is_build) in &exp.leaves {
                if effective(&chain, &exp.principals_of(descriptor), PERM_READ) {
                    users.insert(name.clone());
                    if *is_build {
                        builds.insert(name.clone());
                    }
                }
            }
            let build = builds.len();
            let found: Vec<String> = users.iter().cloned().collect();
            ctx.push(
                "readers/repo-acl",
                Status::Ok,
                "the repository ACL expanded through groups, with Deny and inheritance applied per user",
                "",
                &if build == 0 {
                    format!("{} principal(s) enumerated", found.len())
                } else {
                    format!(
                        "{} principal(s) enumerated; {build} Build Service identity(ies) among them are judged under build-service-denied",
                        found.len()
                    )
                },
            );
            ctx.names(found);
            // Build Service identities are judged once, by build-service-denied.
            readers
                .set
                .extend(users.difference(&builds).map(|u| lower(u)));
            if !exp.unresolved.is_empty() {
                readers.gaps.push("readers/unresolved-groups".to_owned());
                ctx.unknown(
                    "readers/unresolved-groups",
                    "every group in the ACL resolves to members",
                    "these principals could not be expanded; attest their membership by hand",
                );
                ctx.names(exp.unresolved.clone());
            }
            if build == 0 && blind {
                ctx.unknown(
                    "build-service-denied",
                    "Build Service identities are denied Read",
                    COLLECTION_UNREAD,
                );
            } else if build == 0 {
                ctx.ok(
                    "build-service-denied",
                    "Build Service identities are denied Read",
                );
            } else {
                ctx.drift_detail(
                    "build-service-denied",
                    "Build Service identities are denied Read",
                    "Deny Read to the project and collection Build Service identities on the repository.",
                    &format!("{build} Build Service identity(ies) can read"),
                );
                ctx.names(builds.into_iter().collect());
            }
        }
        Err(fail) => {
            readers.gaps.push("readers/repo-acl".to_owned());
            ctx.failed("readers/repo-acl", "the repository ACL expansion", &fail);
        }
    }
    // Project Collection Administrators read everything and cannot be denied.
    let pca_name = format!(
        "[{}]\\project collection administrators",
        lower(scope.organization)
    );
    let pca = az
        .get_vssps("_apis/graph/groups", &[("api-version", AZ_GRAPH_API)])
        .and_then(|reply| {
            let descriptor = items(&reply, "value")
                .iter()
                .find(|g| text(g, "principalName").is_some_and(|n| lower(n) == pca_name))
                .and_then(|g| text(g, "descriptor").map(str::to_owned))
                .ok_or(Fail::Unavailable("the PCA group was not found"))?;
            expand_identities(az, &[descriptor])
        });
    match pca {
        Ok(exp) => {
            let mut names: Vec<String> = exp.users.iter().cloned().collect();
            names.sort();
            ctx.push(
                "readers/pca",
                Status::Ok,
                "Project Collection Administrators",
                "",
                &format!("{} principal(s) enumerated", names.len()),
            );
            ctx.names(names);
            readers.set.extend(exp.users.iter().map(|u| lower(u)));
            if !exp.unresolved.is_empty() {
                readers.gaps.push("readers/pca-unresolved".to_owned());
                ctx.unknown(
                    "readers/pca-unresolved",
                    "every PCA member resolves",
                    "a PCA member group could not be expanded",
                );
                ctx.names(exp.unresolved.clone());
            }
        }
        Err(fail) => {
            readers.gaps.push("readers/pca".to_owned());
            ctx.failed("readers/pca", "Project Collection Administrators", &fail);
        }
    }
    readers.verdict(hub, ctx);
}

/// CI-pivot settings of the project: job authorization scope, protected YAML
/// repository access, and classic pipelines disabled.
fn azure_ci_settings(az: &Az, project: &str, ctx: &mut Ctx) {
    match az.get(
        &format!("{}/_apis/build/generalsettings", encode(project)),
        &[("api-version", AZ_API)],
    ) {
        Ok(doc) => {
            let wanted = Ok(doc);
            for (name, path, setting, fix) in [
                (
                    "job-scope-build",
                    "enforceJobAuthScope",
                    "Limit job authorization scope to current project (non-release)",
                    "Turn on `Limit job authorization scope to current project for non-release pipelines`.",
                ),
                (
                    "job-scope-release",
                    "enforceJobAuthScopeForReleases",
                    "Limit job authorization scope to current project (release)",
                    "Turn on `Limit job authorization scope to current project for release pipelines`.",
                ),
                (
                    "protect-yaml-repos",
                    "enforceReferencedRepoScopedToken",
                    "Protect access to repositories in YAML pipelines",
                    "Turn on `Protect access to repositories in YAML pipelines`.",
                ),
                (
                    "no-classic-build",
                    "disableClassicBuildPipelineCreation",
                    "Disable creation of classic build pipelines",
                    "Turn on `Disable creation of classic build pipelines`.",
                ),
                (
                    "no-classic-release",
                    "disableClassicReleasePipelineCreation",
                    "Disable creation of classic release pipelines",
                    "Turn on `Disable creation of classic release pipelines`.",
                ),
            ] {
                want_bool(ctx, name, &wanted, path, true, setting, fix);
            }
        }
        Err(fail) => ctx.failed(
            "ci-pivot-settings",
            "pipeline job-scope and classic-pipeline settings",
            &fail,
        ),
    }
}

fn azure_no_pipelines(az: &Az, project: &str, ctx: &mut Ctx) {
    match az.get(
        &format!("{}/_apis/build/definitions", encode(project)),
        &[("api-version", AZ_API)],
    ) {
        Ok(defs) => {
            let n = items(&defs, "value").len();
            if n == 0 {
                ctx.ok("no-pipelines", "the restricted project has no pipelines");
            } else {
                ctx.drift_detail(
                    "no-pipelines",
                    "the restricted project has no pipelines",
                    "Delete the pipelines; a pipeline is a pivot to read the restricted repo.",
                    &format!("{n} pipeline(s) exist"),
                );
            }
        }
        Err(fail) => ctx.failed(
            "no-pipelines",
            "the restricted project has no pipelines",
            &fail,
        ),
    }
}

// ---------------------------------------------------------------------------
// Report and CLI
// ---------------------------------------------------------------------------

pub struct HubReport {
    pub hub: Hub,
    pub checks: Vec<Check>,
}

fn overall(reports: &[HubReport]) -> Status {
    let mut status = Status::Ok;
    for check in reports.iter().flat_map(|r| &r.checks) {
        match check.status {
            Status::Drift => return Status::Drift,
            Status::Unknown => status = Status::Unknown,
            Status::Ok => {}
        }
    }
    status
}

pub fn run_checks(config: &Config, only: Option<&str>) -> Vec<HubReport> {
    config
        .hubs
        .iter()
        .filter(|h| only.is_none_or(|id| h.id == id))
        .map(|hub| {
            let mut ctx = Ctx::default();
            match hub.forge {
                Forge::Github => check_github(hub, &mut ctx),
                Forge::AzureDevops => check_azure(hub, &mut ctx),
            }
            HubReport {
                hub: hub.clone(),
                checks: ctx.checks,
            }
        })
        .collect()
}

/// Hub label: org hubs show their id; every other hub is redacted unless
/// verbose, numbered in order.
fn labels(reports: &[HubReport], verbose: bool) -> Vec<String> {
    let mut n = 0;
    reports
        .iter()
        .map(|r| {
            if r.hub.tier == Tier::Org || verbose {
                r.hub.id.clone()
            } else {
                n += 1;
                format!("<restricted:{n}>")
            }
        })
        .collect()
}

pub fn render_text(reports: &[HubReport], verbose: bool, allow_unknown: bool) -> String {
    let mut out = String::new();
    for (report, label) in reports.iter().zip(labels(reports, verbose)) {
        out.push_str(&format!(
            "hub {label} ({}, {})\n",
            report.hub.tier.name(),
            report.hub.forge.name()
        ));
        for check in &report.checks {
            out.push_str(&format!("  [{}] {}\n", check.status.name(), check.name));
            if check.status != Status::Ok {
                out.push_str(&format!("      setting: {}\n", check.setting));
                if !check.detail.is_empty() {
                    out.push_str(&format!("      detail: {}\n", check.detail));
                }
                out.push_str(&format!("      fix: {}\n", check.fix));
            }
            if verbose && !check.names.is_empty() {
                // An ok row's detail says what its names are.
                if check.status == Status::Ok && !check.detail.is_empty() {
                    out.push_str(&format!("      detail: {}\n", check.detail));
                }
                out.push_str(&format!("      names: {}\n", check.names.join(", ")));
            }
        }
    }
    let summary = overall(reports);
    out.push_str(&format!(
        "result: {}{}\n",
        summary.name(),
        if allow_unknown && summary == Status::Unknown {
            " (allowed)"
        } else {
            ""
        }
    ));
    out
}

pub fn render_json(reports: &[HubReport], verbose: bool, allow_unknown: bool) -> String {
    let s = |t: &str| Value::String(t.to_owned());
    let mut hubs = Vec::new();
    for (report, label) in reports.iter().zip(labels(reports, verbose)) {
        let checks = report
            .checks
            .iter()
            .map(|c| {
                let mut fields = vec![
                    ("name".to_owned(), s(&c.name)),
                    ("status".to_owned(), s(c.status.name())),
                    ("setting".to_owned(), s(&c.setting)),
                    ("fix".to_owned(), s(&c.fix)),
                    ("detail".to_owned(), s(&c.detail)),
                    (
                        "restricted_count".to_owned(),
                        Value::Number(c.names.len().to_string()),
                    ),
                ];
                if verbose {
                    fields.push((
                        "names".to_owned(),
                        Value::Array(c.names.iter().map(|n| s(n)).collect()),
                    ));
                }
                Value::Object(fields)
            })
            .collect();
        hubs.push(Value::Object(vec![
            ("hub".to_owned(), s(&label)),
            ("tier".to_owned(), s(report.hub.tier.name())),
            ("forge".to_owned(), s(report.hub.forge.name())),
            ("checks".to_owned(), Value::Array(checks)),
        ]));
    }
    let summary = overall(reports);
    Value::Object(vec![
        ("schema".to_owned(), s("1")),
        ("status".to_owned(), s(summary.name())),
        ("allow_unknown".to_owned(), Value::Bool(allow_unknown)),
        ("hubs".to_owned(), Value::Array(hubs)),
    ])
    .to_json()
}

pub fn exit_code(reports: &[HubReport], allow_unknown: bool) -> i32 {
    match overall(reports) {
        Status::Ok => EXIT_OK,
        Status::Drift => EXIT_DRIFT,
        Status::Unknown if allow_unknown => EXIT_OK,
        Status::Unknown => EXIT_UNKNOWN,
    }
}

fn usage() -> i32 {
    eprintln!(
        "Usage: loam hub check [--hub <id>] [--json] [--verbose] [--allow-unknown] [--config <check.json>]"
    );
    EXIT_USAGE
}

pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let mut json_out = false;
    let mut verbose = false;
    let mut allow_unknown = false;
    let mut only: Option<String> = None;
    let mut config_override: Option<PathBuf> = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json_out = true,
            "--verbose" => verbose = true,
            "--allow-unknown" => allow_unknown = true,
            "--hub" => match args.next() {
                Some(id) => only = Some(id),
                None => return usage(),
            },
            "--config" => match args.next() {
                Some(path) => config_override = Some(PathBuf::from(path)),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    let path = match config_override.map(Ok).unwrap_or_else(config_path) {
        Ok(path) => path,
        Err(why) => {
            eprintln!("loam hub check: {why}");
            return EXIT_USAGE;
        }
    };
    let config = match read_config(&path) {
        Ok(config) => config,
        Err(why) => {
            eprintln!("loam hub check: {why}");
            return EXIT_USAGE;
        }
    };
    if let Some(id) = &only {
        if !config.hubs.iter().any(|h| &h.id == id) {
            eprintln!("loam hub check: no such hub in check.json");
            return EXIT_USAGE;
        }
    }
    if config.hubs.is_empty() {
        eprintln!("loam hub check: check.json lists no hubs");
        return EXIT_USAGE;
    }
    let reports = run_checks(&config, only.as_deref());
    if json_out {
        println!("{}", render_json(&reports, verbose, allow_unknown));
    } else {
        print!("{}", render_text(&reports, verbose, allow_unknown));
    }
    exit_code(&reports, allow_unknown)
}

fn read_config(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| "cannot read the hubs check.json (is it created?)".to_owned())?;
    parse_config(&text).map_err(|e| format!("check.json: {e}"))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn an_oversized_reply_fails_exec_bytes_but_not_exec_status() {
        use super::*;
        // `head` is on PATH everywhere these tests run; 17 MiB > MAX_OUTPUT.
        let tool = Tool::with_env("head", Vec::new()).unwrap();
        let args = [
            "-c".to_owned(),
            "17000000".to_owned(),
            "/dev/zero".to_owned(),
        ];
        assert!(tool.exec_bytes(&args).is_err());
        assert!(tool.exec_status(&args).is_ok());
        let small = ["-c".to_owned(), "10".to_owned(), "/dev/zero".to_owned()];
        assert_eq!(tool.exec_bytes(&small).unwrap().len(), 10);
    }

    use super::*;

    #[test]
    fn failures_classify_whatever_the_line_endings_or_stream() {
        let gated = "Upgrade to GitHub Pro or make this repository public to enable this feature.";
        // stderr, LF.
        assert_eq!(
            classify_output(&format!("gh: {gated} (HTTP 403)\n"), ""),
            Fail::PlanGated
        );
        // stderr, CRLF, message wrapped across lines.
        assert_eq!(
            classify_output(
                "gh: Upgrade to GitHub Pro or make this\r\nrepository public to enable this feature.\r\n(HTTP 403)\r\n",
                ""
            ),
            Fail::PlanGated
        );
        // Only the JSON body on stdout carries the message.
        assert_eq!(
            classify_output(
                "gh: HTTP 403\r\n",
                &format!("{{\"message\":\"{gated}\",\"status\":\"403\"}}\r\n")
            ),
            Fail::PlanGated
        );
        // Plain refusals stay token problems.
        assert_eq!(
            classify_output("gh: Resource not accessible (HTTP 403)\r\n", "{}"),
            Fail::Denied
        );
        assert_eq!(classify_output("HTTP 401\r\n", ""), Fail::Denied);
        assert_eq!(
            classify_output("gh: Not Found (HTTP 404)\r\n", ""),
            Fail::Missing
        );
        assert_eq!(
            classify_output("boom", ""),
            Fail::Unavailable("the forge returned an error")
        );
    }

    #[test]
    fn protected_paths_embed_is_not_empty() {
        assert!(protected_paths().contains(&"AGENTS.md"));
    }

    #[test]
    fn codeowners_rules_match_like_gitignore_and_the_last_match_wins() {
        assert!(rule_matches("/.claude/", ".claude/x"));
        assert!(rule_matches("AGENTS.md", "AGENTS.md"));
        assert!(rule_matches("AGENTS.md", "nested/AGENTS.md"));
        assert!(rule_matches("azure-pipelines*.yml", "azure-pipelinesx.yml"));
        assert!(rule_matches("*", "any/thing"));
        assert!(rule_matches("/docs/", "docs/a/b.md"));
        assert!(!rule_matches("/docs/", "other/docs/a.md"));
        assert!(!rule_matches("/AGENTS.md", "nested/AGENTS.md"));
        assert!(rule_matches(
            "/.github/copilot-instructions.md",
            ".github/copilot-instructions.md"
        ));
        assert!(!rule_matches("*.md", "dir/file.txt"));
    }

    #[test]
    fn branches_validate_and_encode() {
        assert!(valid_branch("main") && valid_branch("release/1.2"));
        for bad in ["", "a..b", "-x", "a?b", "a#b", "a b", "/x", "x/"] {
            assert!(!valid_branch(bad), "{bad}");
        }
        assert_eq!(encode_segment("release/1.2"), "release%2F1.2");
    }
}
