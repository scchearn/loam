//! `hub.sources` / `hub.clone_root` / `hub.synced_roots` from the config-dir
//! `config.json`, and the clone-root rules. Strict: unknown keys, tokens and
//! repo names are refused with typed errors, never skipped.
use crate::hub_check::Tier;
use crate::json::{self, Value};
use std::fmt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// `config.json` is unreadable or not shaped as documented.
    Malformed(String),
    UnknownKey(String),
    UnknownRole(String),
    UnknownTier(String),
    UnknownForge(String),
    BadMatch(String),
    TopicAloneOnGithub(String),
    NoneRequiresClientCode(String),
    EngagementMismatch(String),
    TokenRefused(String),
    RepoNameRefused(String),
    BadField(String),
    DuplicateSource(String),
}

impl ConfigError {
    /// Stable machine-readable name.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "hub_config_malformed",
            Self::UnknownKey(_) => "hub_config_unknown_key",
            Self::UnknownRole(_) => "hub_config_unknown_role",
            Self::UnknownTier(_) => "hub_config_unknown_tier",
            Self::UnknownForge(_) => "hub_config_unknown_forge",
            Self::BadMatch(_) => "hub_config_bad_match",
            Self::TopicAloneOnGithub(_) => "hub_config_topic_alone_on_github",
            Self::NoneRequiresClientCode(_) => "hub_config_none_requires_client_code",
            Self::EngagementMismatch(_) => "hub_config_engagement_mismatch",
            Self::TokenRefused(_) => "hub_config_token_refused",
            Self::RepoNameRefused(_) => "hub_config_repo_name_refused",
            Self::BadField(_) => "hub_config_bad_field",
            Self::DuplicateSource(_) => "hub_config_duplicate_source",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Malformed(d)
            | Self::UnknownKey(d)
            | Self::UnknownRole(d)
            | Self::UnknownTier(d)
            | Self::UnknownForge(d)
            | Self::BadMatch(d)
            | Self::TopicAloneOnGithub(d)
            | Self::NoneRequiresClientCode(d)
            | Self::EngagementMismatch(d)
            | Self::TokenRefused(d)
            | Self::RepoNameRefused(d)
            | Self::BadField(d)
            | Self::DuplicateSource(d) => d,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgeKind {
    Github,
    AzureDevops,
    Gitlab,
    Gitea,
}

impl ForgeKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::AzureDevops => "azure-devops",
            Self::Gitlab => "gitlab",
            Self::Gitea => "gitea",
        }
    }
}

/// A forge type plus a host: github.com and a GitHub Enterprise host are
/// different forges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForgeRef {
    pub kind: ForgeKind,
    pub host: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Ours,
    ClientCode,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::ClientCode => "client-code",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Match {
    Property { name: String, value: String },
    Topic(String),
    Marker,
    Prefix(String),
    None,
}

impl Match {
    /// The config spelling; `parse_match(m.render())` is the identity.
    pub fn render(&self) -> String {
        match self {
            Self::Property { name, value } => format!("property:{name}={value}"),
            Self::Topic(t) => format!("topic:{t}"),
            Self::Marker => "marker".to_owned(),
            Self::Prefix(p) => format!("prefix:{p}"),
            Self::None => "none".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub id: String,
    pub forge: ForgeRef,
    pub scope: String,
    pub account: String,
    pub role: Role,
    pub match_rule: Match,
    pub tier: Tier,
    pub engagement: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HubConfig {
    pub sources: Vec<Source>,
    pub clone_root: Option<String>,
    pub synced_roots: Vec<String>,
}

impl HubConfig {
    /// Ids of 1.3.x `role: client-code` sources. They still parse but are
    /// inert: never listed, never token-minted (sync notes each one as
    /// `client_code_source_unused <id>`).
    pub fn client_code_source_ids(&self) -> Vec<&str> {
        self.sources
            .iter()
            .filter(|s| s.role == Role::ClientCode)
            .map(|s| s.id.as_str())
            .collect()
    }
}

const HUB_KEYS: [&str; 5] = ["sources", "clone_root", "synced_roots", "local", "org"];
const SOURCE_KEYS: [&str; 9] = [
    "id",
    "forge",
    "host",
    "scope",
    "account",
    "role",
    "match",
    "tier",
    "engagement",
];

/// Echoes a user-supplied value only when it is short and plainly safe; a
/// mistyped secret must never reach a log line.
fn echo(value: &str) -> String {
    if value.chars().count() <= 32
        && safe_segment(value)
        && !looks_like_token(value, ForgeKind::Gitea)
    {
        format!("`{value}`")
    } else {
        "<redacted>".to_owned()
    }
}

fn is_token_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "pat"
        || k == "key"
        || [
            "token",
            "secret",
            "password",
            "credential",
            "apikey",
            "api_key",
        ]
        .iter()
        .any(|needle| k.contains(needle))
}

fn is_repo_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "repo" | "repos" | "repository" | "repositories" | "repo_name" | "repo_names"
    )
}

fn looks_like_token(value: &str, kind: ForgeKind) -> bool {
    let prefixed = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "eyJ",
    ]
    .iter()
    .any(|p| value.starts_with(p));
    prefixed
        || match kind {
            // A GitHub login is at most 39 characters.
            ForgeKind::Github => value.chars().count() > 39,
            // An Azure DevOps account is an email/UPN; a long run with no `@`
            // is a PAT.
            ForgeKind::AzureDevops => {
                !value.contains('@')
                    && value.len() >= 40
                    && value.chars().all(|c| c.is_ascii_alphanumeric())
            }
            ForgeKind::Gitlab | ForgeKind::Gitea => false,
        }
}

fn check_keys(value: &Value, allowed: &[&str]) -> Result<(), ConfigError> {
    if let Value::Object(entries) = value {
        for (key, _) in entries {
            if is_token_key(key) {
                return Err(ConfigError::TokenRefused(format!(
                    "{}: a source holds no secrets; use the forge CLI's own login",
                    echo(key)
                )));
            }
            if is_repo_key(key) {
                return Err(ConfigError::RepoNameRefused(format!(
                    "{}: a source names no repos; the forge listing is the catalog",
                    echo(key)
                )));
            }
            if !allowed.contains(&key.as_str()) {
                return Err(ConfigError::UnknownKey(echo(key)));
            }
        }
    }
    Ok(())
}

pub(crate) fn safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn bad(field: &str, why: &str) -> ConfigError {
    ConfigError::BadField(format!("`{field}` {why}"))
}

fn req_str<'a>(obj: &'a Value, key: &str) -> Result<&'a str, ConfigError> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s),
        _ => Err(bad(key, "is required and must be a non-empty string")),
    }
}

/// Dot-separated alphanumeric/hyphen labels with an optional `:port`.
pub(crate) fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    if let Some(p) = port {
        if p.is_empty() || p.len() > 5 || !p.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

pub fn parse_match(text: &str) -> Result<Match, ConfigError> {
    let refuse = || ConfigError::BadMatch(echo(text));
    if text == "marker" {
        return Ok(Match::Marker);
    }
    if text == "none" {
        return Ok(Match::None);
    }
    if let Some(rest) = text.strip_prefix("property:") {
        let (name, value) = rest.split_once('=').ok_or_else(refuse)?;
        if !safe_segment(name)
            || value.is_empty()
            || value.trim() != value
            || value.chars().any(char::is_control)
        {
            return Err(refuse());
        }
        return Ok(Match::Property {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    if let Some(topic) = text.strip_prefix("topic:") {
        if !safe_segment(topic) {
            return Err(refuse());
        }
        return Ok(Match::Topic(topic.to_owned()));
    }
    if let Some(prefix) = text.strip_prefix("prefix:") {
        if !safe_segment(prefix) {
            return Err(refuse());
        }
        return Ok(Match::Prefix(prefix.to_owned()));
    }
    Err(refuse())
}

fn parse_source(value: &Value) -> Result<Source, ConfigError> {
    if !matches!(value, Value::Object(_)) {
        return Err(ConfigError::Malformed(
            "every `hub.sources` entry must be an object".to_owned(),
        ));
    }
    check_keys(value, &SOURCE_KEYS)?;
    let id = req_str(value, "id")?;
    if !safe_segment(id) {
        return Err(bad("id", "must be letters, digits, `.`, `_` or `-`"));
    }
    let kind = match req_str(value, "forge")? {
        "github" => ForgeKind::Github,
        "azure-devops" => ForgeKind::AzureDevops,
        "gitlab" => ForgeKind::Gitlab,
        "gitea" => ForgeKind::Gitea,
        other => return Err(ConfigError::UnknownForge(echo(other))),
    };
    let host = match value.get("host") {
        None | Some(Value::Null) => match kind {
            ForgeKind::Github => "github.com".to_owned(),
            ForgeKind::AzureDevops => "dev.azure.com".to_owned(),
            ForgeKind::Gitlab => "gitlab.com".to_owned(),
            ForgeKind::Gitea => return Err(bad("host", "is required for gitea")),
        },
        Some(Value::String(h)) => h.to_ascii_lowercase(),
        Some(_) => return Err(bad("host", "must be a string")),
    };
    if !valid_host(&host) {
        return Err(bad(
            "host",
            "must be a bare host name with an optional port",
        ));
    }
    if kind == ForgeKind::AzureDevops && host.ends_with(".visualstudio.com") {
        return Err(bad(
            "host",
            "the `<org>.visualstudio.com` form is not supported for listing; use `dev.azure.com`",
        ));
    }
    let scope = req_str(value, "scope")?;
    let segments: Vec<&str> = scope.split('/').collect();
    let count_ok = match kind {
        ForgeKind::Github => segments.len() == 1,
        ForgeKind::AzureDevops => (1..=2).contains(&segments.len()),
        ForgeKind::Gitlab | ForgeKind::Gitea => !segments.is_empty(),
    };
    if !count_ok || !segments.iter().all(|s| safe_segment(s)) {
        return Err(bad("scope", "is not a valid org, group or org/project"));
    }
    let account = req_str(value, "account")?;
    if looks_like_token(account, kind) {
        return Err(ConfigError::TokenRefused(
            "`account` looks like a token; it names a login the forge CLI already holds".to_owned(),
        ));
    }
    if account.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("account", "must be a login name"));
    }
    let role = match req_str(value, "role")? {
        "ours" => Role::Ours,
        "client-code" => Role::ClientCode,
        other => return Err(ConfigError::UnknownRole(echo(other))),
    };
    let match_rule = parse_match(req_str(value, "match")?)?;
    let tier = match req_str(value, "tier")? {
        "org" => Tier::Org,
        "engagement" => Tier::Engagement,
        "restricted" => Tier::Restricted,
        other => return Err(ConfigError::UnknownTier(echo(other))),
    };
    let engagement = match value.get("engagement") {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) if !e.is_empty() => {
            // `<ours-source-id>/<repo-name>`: the same repo name under two
            // sources is two engagements.
            if !e
                .split_once('/')
                .is_some_and(|(src, repo)| safe_segment(src) && safe_segment(repo))
            {
                return Err(bad("engagement", "must be `<ours-source-id>/<repo-name>`"));
            }
            Some(e.clone())
        }
        Some(_) => return Err(bad("engagement", "must be a non-empty string")),
    };
    if kind == ForgeKind::Github && match_rule == Match::Marker {
        return Err(bad(
            "match",
            "`marker` is an Azure DevOps match; use a property or prefix on GitHub",
        ));
    }
    if kind == ForgeKind::Github && matches!(match_rule, Match::Topic(_)) {
        return Err(ConfigError::TopicAloneOnGithub(format!("source `{id}`")));
    }
    if match_rule == Match::None && (role != Role::ClientCode || engagement.is_none()) {
        return Err(ConfigError::NoneRequiresClientCode(format!(
            "source `{id}`"
        )));
    }
    match (role, &engagement) {
        (Role::ClientCode, None) => {
            return Err(ConfigError::EngagementMismatch(format!(
                "source `{id}`: a client-code source needs an `engagement`"
            )))
        }
        (Role::Ours, Some(_)) => {
            return Err(ConfigError::EngagementMismatch(format!(
                "source `{id}`: `engagement` belongs to client-code sources only"
            )))
        }
        _ => {}
    }
    Ok(Source {
        id: id.to_owned(),
        forge: ForgeRef { kind, host },
        scope: scope.to_owned(),
        account: account.to_owned(),
        role,
        match_rule,
        tier,
        engagement,
    })
}

/// Parses the `hub` section of a whole `config.json`. Other top-level keys
/// belong to other features and are ignored; an absent `hub` is empty.
pub fn parse(text: &str) -> Result<HubConfig, ConfigError> {
    if text.trim().is_empty() {
        return Ok(HubConfig::default());
    }
    let doc =
        json::parse(text).map_err(|e| ConfigError::Malformed(format!("invalid JSON: {e}")))?;
    if !matches!(doc, Value::Object(_)) {
        return Err(ConfigError::Malformed(
            "config.json must be an object".to_owned(),
        ));
    }
    let Some(hub) = doc.get("hub") else {
        return Ok(HubConfig::default());
    };
    if !matches!(hub, Value::Object(_)) {
        return Err(ConfigError::Malformed("`hub` must be an object".to_owned()));
    }
    check_keys(hub, &HUB_KEYS)?;
    let clone_root = match hub.get("clone_root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => return Err(bad("clone_root", "must be a non-empty string")),
    };
    let synced_roots = match hub.get("synced_roots") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| match i {
                Value::String(s) if !s.trim().is_empty() => Ok(s.clone()),
                _ => Err(bad("synced_roots", "must be non-empty strings")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(bad("synced_roots", "must be an array")),
    };
    let mut sources = Vec::new();
    match hub.get("sources") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let source = parse_source(item)?;
                if sources.iter().any(|s: &Source| {
                    s.id == source.id
                        || (s.forge == source.forge
                            && s.scope == source.scope
                            && s.account == source.account
                            && s.role == source.role
                            && s.match_rule == source.match_rule)
                }) {
                    return Err(ConfigError::DuplicateSource(format!("`{}`", source.id)));
                }
                sources.push(source);
            }
        }
        Some(_) => return Err(bad("sources", "must be an array")),
    }
    // A client-code source binds to `<ours-source-id>/<repo-name>`; the id
    // must name a configured `ours` source.
    for source in &sources {
        let named = source.engagement.as_deref().and_then(|e| e.split_once('/'));
        if let Some((ours, _)) = named {
            if !sources.iter().any(|s| s.role == Role::Ours && s.id == ours) {
                return Err(ConfigError::EngagementMismatch(format!(
                    "source `{}`: `engagement` names no configured `ours` source",
                    source.id
                )));
            }
        }
    }
    Ok(HubConfig {
        sources,
        clone_root,
        synced_roots,
    })
}

/// Renders the `hub` section (not a whole `config.json`); `parse` of a
/// document wrapping it returns the same `HubConfig`.
pub fn render(config: &HubConfig) -> String {
    let s = |v: &str| Value::String(v.to_owned());
    let sources = config
        .sources
        .iter()
        .map(|src| {
            let mut e = vec![
                ("id".to_owned(), s(&src.id)),
                ("forge".to_owned(), s(src.forge.kind.name())),
                ("host".to_owned(), s(&src.forge.host)),
                ("scope".to_owned(), s(&src.scope)),
                ("account".to_owned(), s(&src.account)),
                ("role".to_owned(), s(src.role.name())),
                ("match".to_owned(), s(&src.match_rule.render())),
                ("tier".to_owned(), s(src.tier.name())),
            ];
            if let Some(eng) = &src.engagement {
                e.push(("engagement".to_owned(), s(eng)));
            }
            Value::Object(e)
        })
        .collect();
    let mut hub = vec![("sources".to_owned(), Value::Array(sources))];
    if let Some(root) = &config.clone_root {
        hub.push(("clone_root".to_owned(), s(root)));
    }
    if !config.synced_roots.is_empty() {
        hub.push((
            "synced_roots".to_owned(),
            Value::Array(config.synced_roots.iter().map(|r| s(r)).collect()),
        ));
    }
    Value::Object(vec![("hub".to_owned(), Value::Object(hub))]).to_json()
}

/// Reads `config.json` through the profile ladder. Absent is empty.
pub fn load() -> Result<HubConfig, ConfigError> {
    let path = crate::provisioning::configured_config_path()
        .map_err(|r| ConfigError::Malformed(format!("config directory unresolved ({r})")))?;
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HubConfig::default()),
        Err(e) => Err(ConfigError::Malformed(format!(
            "cannot read config.json: {e}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Clone root
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloneRootError {
    Unresolved,
    NotAbsolute(String),
    InsideProtectedRoot(String),
    InsideSyncedFolder(String),
    InsideGitWorkTree(String),
}

impl CloneRootError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unresolved => "hub_clone_root_unresolved",
            Self::NotAbsolute(_) => "hub_clone_root_not_absolute",
            Self::InsideProtectedRoot(_) => "hub_clone_root_inside_install_root",
            Self::InsideSyncedFolder(_) => "hub_clone_root_inside_synced_folder",
            Self::InsideGitWorkTree(_) => "hub_clone_root_inside_git_work_tree",
        }
    }
}

impl fmt::Display for CloneRootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unresolved => write!(f, "{}: no clone root resolves", self.code()),
            Self::NotAbsolute(d)
            | Self::InsideProtectedRoot(d)
            | Self::InsideSyncedFolder(d)
            | Self::InsideGitWorkTree(d) => {
                write!(f, "{}: {d}", self.code())
            }
        }
    }
}

/// Environment inputs of the clone-root decision, injectable for tests.
#[derive(Clone, Debug, Default)]
pub struct CloneRootEnv {
    pub xdg_data_home: Option<String>,
    pub local_app_data: Option<String>,
    pub home: Option<String>,
    /// Install/global roots (and the config root) a clone must stay out of.
    pub protected_roots: Vec<PathBuf>,
}

impl CloneRootEnv {
    pub fn from_process() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        let home = var("HOME").or_else(|| var("USERPROFILE"));
        let mut protected = Vec::new();
        if let Some(root) = crate::provisioning::configured_config_root() {
            protected.push(root);
        }
        if let Some(loam_home) = var("LOAM_HOME").filter(|v| !v.trim().is_empty()) {
            protected.push(PathBuf::from(loam_home));
        }
        if let Some(h) = &home {
            protected.push(PathBuf::from(h).join(".agents"));
        }
        Self {
            xdg_data_home: var("XDG_DATA_HOME"),
            local_app_data: var("LOCALAPPDATA"),
            home,
            protected_roots: protected,
        }
    }
}

fn present(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

/// Canonicalizes the deepest existing ancestor and appends the rest, so a
/// not-yet-created clone root still resolves symlinks (macOS `/var`).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(c) => {
                let mut r = crate::enrollment::dos_compatible(c);
                for t in tail.iter().rev() {
                    r.push(t);
                }
                return r;
            }
            Err(_) => match (cur.file_name().map(|n| n.to_owned()), cur.parent()) {
                (Some(n), Some(p)) => {
                    tail.push(n);
                    cur = p.to_path_buf();
                }
                _ => return path.to_path_buf(),
            },
        }
    }
}

fn lower_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

pub(crate) fn is_inside(path: &Path, root: &Path) -> bool {
    let (p, r) = (lower_components(path), lower_components(root));
    p.len() >= r.len() && p[..r.len()] == r[..]
}

/// Syncthing has no recognizable path marker; list its folders in
/// `hub.synced_roots`.
fn synced_default(component: &str) -> Option<&'static str> {
    let c = component.to_lowercase();
    let hit =
        |s: &str| c == s || c.starts_with(&format!("{s} -")) || c.starts_with(&format!("{s}-"));
    if hit("nextcloud") {
        Some("Nextcloud")
    } else if hit("onedrive") {
        Some("OneDrive")
    } else if hit("dropbox") {
        Some("Dropbox")
    } else if c == "box" || c == "box sync" {
        Some("Box")
    } else if c == "cloudstorage" {
        // macOS File Provider root: Google Drive, OneDrive, Dropbox, Box.
        Some("CloudStorage")
    } else if c == "icloud drive"
        || c == "iclouddrive"
        || c == "mobile documents"
        || c == "com~apple~clouddocs"
    {
        Some("iCloud Drive")
    } else if c == "google drive" || c == "googledrive" || c.starts_with("googledrive-") {
        Some("Google Drive")
    } else {
        None
    }
}

/// Resolves the clone root and enforces the placement rules.
pub fn resolve_clone_root(
    config: &HubConfig,
    env: &CloneRootEnv,
) -> Result<PathBuf, CloneRootError> {
    let root = if let Some(configured) = &config.clone_root {
        PathBuf::from(configured.trim())
    } else if cfg!(windows) {
        PathBuf::from(present(&env.local_app_data).ok_or(CloneRootError::Unresolved)?)
            .join("loam")
            .join("hubs")
    } else if let Some(xdg) = present(&env.xdg_data_home) {
        PathBuf::from(xdg).join("loam").join("hubs")
    } else {
        PathBuf::from(present(&env.home).ok_or(CloneRootError::Unresolved)?)
            .join(".local")
            .join("share")
            .join("loam")
            .join("hubs")
    };
    if !root.is_absolute() {
        return Err(CloneRootError::NotAbsolute(
            "the clone root must be an absolute path".to_owned(),
        ));
    }
    if root.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(CloneRootError::NotAbsolute(
            "the clone root must not contain `..`".to_owned(),
        ));
    }
    let resolved = normalize(&root);
    // $HOME is a normal place to live under, but a root equal to or
    // containing it (`~`, `/`) would sweep in everything.
    let home = present(&env.home).map(PathBuf::from);
    let mut refused = false;
    for protected in &env.protected_roots {
        let norm = normalize(protected);
        refused |= is_inside(&resolved, &norm)
            || is_inside(&root, protected)
            || is_inside(&norm, &resolved)
            || is_inside(protected, &root);
    }
    if let Some(home) = &home {
        refused |= is_inside(&normalize(home), &resolved) || is_inside(home, &root);
    }
    if refused {
        return Err(CloneRootError::InsideProtectedRoot(
            "the clone root is, contains or sits inside the install, config or home root"
                .to_owned(),
        ));
    }
    for listed in &config.synced_roots {
        let listed = Path::new(listed.trim());
        if is_inside(&resolved, &normalize(listed)) || is_inside(&root, listed) {
            return Err(CloneRootError::InsideSyncedFolder(
                "the clone root is inside a folder listed in `hub.synced_roots`".to_owned(),
            ));
        }
    }
    for candidate in [&root, &resolved] {
        for component in candidate.components() {
            if let Some(name) = synced_default(&component.as_os_str().to_string_lossy()) {
                return Err(CloneRootError::InsideSyncedFolder(format!(
                    "the clone root is inside a {name} folder"
                )));
            }
        }
    }
    for ancestor in resolved.ancestors() {
        if ancestor.join(".git").exists() {
            return Err(CloneRootError::InsideGitWorkTree(
                "the clone root is inside a git work tree; set `hub.clone_root` to a directory outside it"
                    .to_owned(),
            ));
        }
    }
    Ok(resolved)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use std::fs;

    fn wrap(source: &str) -> String {
        format!(r#"{{"other":1,"hub":{{"sources":[{source}]}}}}"#)
    }

    const GOOD: &str = r#"{"id":"acme-gh","forge":"github","host":"github.com","scope":"acme","account":"sam","role":"ours","match":"property:loam-hub=true","tier":"org"}"#;

    fn err_code(source: &str) -> &'static str {
        parse(&wrap(source)).unwrap_err().code()
    }

    fn with(from: &str, to: &str) -> String {
        GOOD.replace(from, to)
    }

    #[test]
    fn client_code_sources_still_load_and_are_named_as_unused() {
        let code = r#"{"id":"cc","forge":"github","host":"github.com","scope":"clientorg","account":"carol","role":"client-code","match":"none","tier":"engagement","engagement":"acme-gh/hub-1"}"#;
        let cfg = parse(&wrap(&format!("{GOOD},{code}"))).unwrap();
        assert_eq!(cfg.sources.len(), 2);
        assert_eq!(cfg.client_code_source_ids(), ["cc"]);
        assert!(parse(&wrap(GOOD))
            .unwrap()
            .client_code_source_ids()
            .is_empty());
    }

    #[test]
    fn absent_empty_and_hubless_configs_are_empty() {
        assert_eq!(parse("").unwrap(), HubConfig::default());
        assert_eq!(parse(r#"{"broker":"x"}"#).unwrap(), HubConfig::default());
    }

    #[test]
    fn valid_sources_round_trip_through_the_real_parser() {
        let ado = r#"{"id":"ado","forge":"azure-devops","scope":"org/proj","account":"me@x.com","role":"ours","match":"prefix:hub-","tier":"restricted"}"#;
        let code = r#"{"id":"cc","forge":"gitlab","scope":"grp/sub","account":"sam","role":"client-code","match":"none","tier":"engagement","engagement":"acme-gh/acme-x"}"#;
        let text = wrap(&format!("{GOOD},{ado},{code}"));
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.sources.len(), 3);
        assert_eq!(parsed.sources[1].forge.host, "dev.azure.com");
        assert_eq!(parsed.sources[2].match_rule, Match::None);
        let mut full = parsed.clone();
        full.clone_root = Some("/srv/hubs".to_owned());
        full.synced_roots = vec!["/a/b".to_owned()];
        assert_eq!(parse(&render(&full)).unwrap(), full);
        assert_eq!(parse(&render(&parsed)).unwrap(), parsed);
    }

    #[test]
    fn every_match_form_round_trips_its_spelling() {
        for form in [
            "property:a-b=x y",
            "topic:loam",
            "marker",
            "prefix:hub-",
            "none",
        ] {
            assert_eq!(parse_match(form).unwrap().render(), form);
        }
    }

    #[test]
    fn malformed_json_and_shapes_are_hub_config_malformed() {
        for text in ["{", "[]", r#"{"hub":3}"#] {
            assert_eq!(
                parse(text).unwrap_err().code(),
                "hub_config_malformed",
                "{text}"
            );
        }
        assert_eq!(err_code("7"), "hub_config_malformed");
    }

    #[test]
    fn unknown_role_tier_forge_and_match_forms_are_refused() {
        assert_eq!(
            err_code(&with("\"ours\"", "\"admin\"")),
            "hub_config_unknown_role"
        );
        assert_eq!(
            err_code(&with("\"org\"", "\"public\"")),
            "hub_config_unknown_tier"
        );
        assert_eq!(
            err_code(&with("\"github\"", "\"bitbucket\"")),
            "hub_config_unknown_forge"
        );
        for m in [
            "glob:*",
            "property:x",
            "property:=v",
            "topic:",
            "prefix:a/b",
            "Marker",
            "property:a=",
            "property:a b=c",
        ] {
            assert_eq!(
                err_code(&with("property:loam-hub=true", m)),
                "hub_config_bad_match",
                "{m}"
            );
        }
    }

    #[test]
    fn unknown_keys_tokens_and_repo_names_are_refused() {
        assert_eq!(
            err_code(&with("\"tier\":\"org\"", "\"tier\":\"org\",\"extra\":1")),
            "hub_config_unknown_key"
        );
        for key in [
            "token",
            "GH_TOKEN",
            "password",
            "client_secret",
            "pat",
            "api_key",
        ] {
            let src = with(
                "\"tier\":\"org\"",
                &format!("\"tier\":\"org\",\"{key}\":\"x\""),
            );
            assert_eq!(err_code(&src), "hub_config_token_refused", "{key}");
        }
        for key in ["repo", "repos", "repositories"] {
            let src = with(
                "\"tier\":\"org\"",
                &format!("\"tier\":\"org\",\"{key}\":[\"a/b\"]"),
            );
            assert_eq!(err_code(&src), "hub_config_repo_name_refused", "{key}");
        }
        assert_eq!(
            err_code(&with("\"sam\"", "\"ghp_abcdef\"")),
            "hub_config_token_refused"
        );
        let hub_level = r#"{"hub":{"token":"x"}}"#;
        assert_eq!(
            parse(hub_level).unwrap_err().code(),
            "hub_config_token_refused"
        );
        let hub_unknown = r#"{"hub":{"nope":1}}"#;
        assert_eq!(
            parse(hub_unknown).unwrap_err().code(),
            "hub_config_unknown_key"
        );
    }

    #[test]
    fn topic_alone_is_refused_on_github_only() {
        assert_eq!(
            err_code(&with("property:loam-hub=true", "topic:loam")),
            "hub_config_topic_alone_on_github"
        );
        let gitlab =
            with("property:loam-hub=true", "topic:loam").replace("\"github\"", "\"gitlab\"");
        assert!(parse(&wrap(&gitlab)).is_ok());
    }

    #[test]
    fn marker_is_an_ado_match_and_legacy_ado_hosts_are_refused() {
        assert_eq!(
            err_code(&with("property:loam-hub=true", "marker")),
            "hub_config_bad_field"
        );
        let ado = with("property:loam-hub=true", "marker")
            .replace("\"github\"", "\"azure-devops\"")
            .replace("\"scope\":\"acme\"", "\"scope\":\"acme/proj\"");
        let ok = parse(&wrap(&ado));
        assert!(ok.is_ok(), "{ok:?}");
        let legacy = ado.replace("github.com", "acme.visualstudio.com");
        let e = parse(&wrap(&legacy)).unwrap_err();
        assert_eq!(e.code(), "hub_config_bad_field");
        assert!(e.to_string().contains("dev.azure.com"));
    }

    #[test]
    fn none_needs_client_code_and_an_engagement() {
        let none_ours = with("property:loam-hub=true", "none");
        assert_eq!(err_code(&none_ours), "hub_config_none_requires_client_code");
        let none_no_eng = none_ours.replace("\"ours\"", "\"client-code\"");
        assert_eq!(
            err_code(&none_no_eng),
            "hub_config_none_requires_client_code"
        );
        let ok = none_no_eng.replace(
            "\"tier\":\"org\"",
            "\"tier\":\"engagement\",\"engagement\":\"acme-gh/e1\"",
        );
        let ok = ok.replace("\"id\":\"acme-gh\"", "\"id\":\"cc\"");
        assert!(parse(&wrap(&format!("{GOOD},{ok}"))).is_ok());
        // The ours-source id must name a configured `ours` source.
        assert_eq!(err_code(&ok), "hub_config_engagement_mismatch");
        let other = ok.replace("acme-gh/e1", "nope/e1");
        assert_eq!(
            err_code(&format!("{GOOD},{other}")),
            "hub_config_engagement_mismatch"
        );
        let client_named = ok
            .replace("acme-gh/e1", "cc/e1")
            .replace("\"id\":\"acme-gh\"", "\"id\":\"cc\"");
        assert_eq!(
            err_code(&format!("{GOOD},{client_named}")),
            "hub_config_engagement_mismatch"
        );
        let empty_eng = ok.replace("\"acme-gh/e1\"", "\"\"");
        assert!(parse(&wrap(&format!("{GOOD},{empty_eng}"))).is_err());
        for unqualified in ["e1", "/e1", "acme-gh/", "a/b/c", "a b/c", "../e1"] {
            let bad = ok.replace("acme-gh/e1", unqualified);
            assert_eq!(
                err_code(&format!("{GOOD},{bad}")),
                "hub_config_bad_field",
                "{unqualified}"
            );
        }
        let ours_with_eng = with(
            "\"tier\":\"org\"",
            "\"tier\":\"org\",\"engagement\":\"acme-gh/e1\"",
        );
        assert_eq!(err_code(&ours_with_eng), "hub_config_engagement_mismatch");
    }

    #[test]
    fn bad_fields_and_duplicates_are_refused() {
        for src in [
            with("\"acme\"", "\"a/b\""),
            with("\"acme\"", "\"-x\""),
            with("\"github.com\"", "\"https://github.com\""),
            with("\"acme-gh\"", "\"a b\""),
            with("\"sam\"", "\"two words\""),
        ] {
            assert_eq!(err_code(&src), "hub_config_bad_field", "{src}");
        }
        let two = wrap(&format!("{GOOD},{GOOD}"));
        assert_eq!(
            parse(&two).unwrap_err().code(),
            "hub_config_duplicate_source"
        );
    }

    // -- clone root --------------------------------------------------------

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "loam-hubsync-{tag}-{}-{}",
                std::process::id(),
                crate::workspaces::unique_suffix()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn env_with(xdg: &Path) -> CloneRootEnv {
        CloneRootEnv {
            xdg_data_home: Some(xdg.to_string_lossy().into_owned()),
            local_app_data: Some(xdg.to_string_lossy().into_owned()),
            home: Some(xdg.to_string_lossy().into_owned()),
            protected_roots: Vec::new(),
        }
    }

    #[test]
    fn default_root_is_under_the_platform_data_dir() {
        let s = Scratch::new("default");
        let root = resolve_clone_root(&HubConfig::default(), &env_with(&s.0)).unwrap();
        assert!(root.ends_with(Path::new("loam").join("hubs")));
        assert!(root.is_absolute());
    }

    #[test]
    fn home_fallback_uses_local_share_on_unix() {
        if cfg!(windows) {
            return;
        }
        let s = Scratch::new("home");
        let mut env = env_with(&s.0);
        env.xdg_data_home = None;
        let root = resolve_clone_root(&HubConfig::default(), &env).unwrap();
        assert!(root.ends_with(Path::new(".local/share/loam/hubs")));
        let none = CloneRootEnv::default();
        assert_eq!(
            resolve_clone_root(&HubConfig::default(), &none),
            Err(CloneRootError::Unresolved)
        );
    }

    #[test]
    fn configured_root_wins_but_must_be_absolute_and_clean() {
        let s = Scratch::new("cfg");
        let mut cfg = HubConfig::default();
        cfg.clone_root = Some(s.0.join("mine").to_string_lossy().into_owned());
        assert!(resolve_clone_root(&cfg, &CloneRootEnv::default())
            .unwrap()
            .ends_with("mine"));
        cfg.clone_root = Some("relative/hubs".to_owned());
        assert_eq!(
            resolve_clone_root(&cfg, &CloneRootEnv::default())
                .unwrap_err()
                .code(),
            "hub_clone_root_not_absolute"
        );
        cfg.clone_root = Some(
            s.0.join("a")
                .join("..")
                .join("b")
                .to_string_lossy()
                .into_owned(),
        );
        assert_eq!(
            resolve_clone_root(&cfg, &CloneRootEnv::default())
                .unwrap_err()
                .code(),
            "hub_clone_root_not_absolute"
        );
    }

    #[test]
    fn a_root_inside_the_install_or_config_root_is_refused() {
        let s = Scratch::new("prot");
        let install = s.0.join("install");
        std::fs::create_dir_all(&install).unwrap();
        let mut env = env_with(&s.0);
        env.protected_roots = vec![install.clone()];
        let mut cfg = HubConfig::default();
        cfg.clone_root = Some(install.join("hubs").to_string_lossy().into_owned());
        assert_eq!(
            resolve_clone_root(&cfg, &env).unwrap_err().code(),
            "hub_clone_root_inside_install_root"
        );
        cfg.clone_root = Some(install.to_string_lossy().into_owned());
        assert!(resolve_clone_root(&cfg, &env).is_err());
        cfg.clone_root = Some(s.0.join("install-sibling").to_string_lossy().into_owned());
        assert!(resolve_clone_root(&cfg, &env).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_protected_root_is_refused() {
        let s = Scratch::new("link");
        let install = s.0.join("install");
        std::fs::create_dir_all(&install).unwrap();
        let link = s.0.join("link");
        std::os::unix::fs::symlink(&install, &link).unwrap();
        let mut env = env_with(&s.0);
        env.protected_roots = vec![install];
        let mut cfg = HubConfig::default();
        cfg.clone_root = Some(link.join("hubs").to_string_lossy().into_owned());
        assert_eq!(
            resolve_clone_root(&cfg, &env).unwrap_err().code(),
            "hub_clone_root_inside_install_root"
        );
    }

    #[test]
    fn user_listed_and_default_synced_folders_are_refused() {
        let s = Scratch::new("sync");
        let mut cfg = HubConfig::default();
        let shared = s.0.join("shared");
        cfg.synced_roots = vec![shared.to_string_lossy().into_owned()];
        cfg.clone_root = Some(shared.join("hubs").to_string_lossy().into_owned());
        assert_eq!(
            resolve_clone_root(&cfg, &CloneRootEnv::default())
                .unwrap_err()
                .code(),
            "hub_clone_root_inside_synced_folder"
        );
        cfg.synced_roots.clear();
        for name in [
            "Nextcloud",
            "nextcloud-work",
            "OneDrive",
            "OneDrive - Acme",
            "Dropbox",
            "iCloud Drive",
            "Mobile Documents",
            "Google Drive",
            "GoogleDrive-me@x.com",
        ] {
            cfg.clone_root = Some(s.0.join(name).join("hubs").to_string_lossy().into_owned());
            assert_eq!(
                resolve_clone_root(&cfg, &CloneRootEnv::default())
                    .unwrap_err()
                    .code(),
                "hub_clone_root_inside_synced_folder",
                "{name}"
            );
        }
        cfg.clone_root = Some(
            s.0.join("Nextcloudy")
                .join("hubs")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(resolve_clone_root(&cfg, &CloneRootEnv::default()).is_ok());
    }

    #[test]
    fn errors_never_echo_unsafe_or_long_values() {
        let secret = "hunter2 with spaces & ghp_SECRET";
        for src in [
            with("\"ours\"", &format!("\"{secret}\"")),
            with("\"org\"", &format!("\"{secret}\"")),
            with("\"github\"", &format!("\"{secret}\"")),
            with("property:loam-hub=true", secret),
            with(
                "\"tier\":\"org\"",
                &format!("\"tier\":\"org\",\"{secret}\":1"),
            ),
        ] {
            let message = parse(&wrap(&src)).unwrap_err().to_string();
            assert!(message.contains("<redacted>"), "{message}");
            assert!(
                !message.contains("SECRET") && !message.contains("hunter2"),
                "{message}"
            );
        }
        let long = "a".repeat(40);
        let message = parse(&wrap(&with("\"ours\"", &format!("\"{long}\""))))
            .unwrap_err()
            .to_string();
        assert!(message.contains("<redacted>"));
        let short = parse(&wrap(&with("\"ours\"", "\"admin\"")))
            .unwrap_err()
            .to_string();
        assert!(short.contains("`admin`"));
    }

    #[test]
    fn token_shaped_accounts_are_refused_per_forge() {
        let gh_long = "a".repeat(40);
        assert_eq!(
            err_code(&with("\"sam\"", &format!("\"{gh_long}\""))),
            "hub_config_token_refused"
        );
        assert_eq!(
            err_code(&with("\"sam\"", "\"eyJhbGciOi\"")),
            "hub_config_token_refused"
        );
        let ado = |account: &str| {
            format!(
                r#"{{"id":"a","forge":"azure-devops","scope":"org","account":"{account}","role":"ours","match":"marker","tier":"org"}}"#
            )
        };
        let pat = "a2b4".repeat(13);
        assert_eq!(err_code(&ado(&pat)), "hub_config_token_refused");
        assert!(parse(&wrap(&ado("sam@example.com"))).is_ok());
        assert!(parse(&wrap(&ado("sam"))).is_ok());
        let gitlab_long = with("\"github\"", "\"gitlab\"")
            .replace("property:loam-hub=true", "topic:x")
            .replace("\"sam\"", &format!("\"{gh_long}\""));
        assert!(parse(&wrap(&gitlab_long)).is_ok());
    }

    #[test]
    fn hosts_are_case_folded_validated_and_duplicates_detected() {
        let upper = with("\"github.com\"", "\"GitHub.Example.COM\"");
        assert_eq!(
            parse(&wrap(&upper)).unwrap().sources[0].forge.host,
            "github.example.com"
        );
        for host in [
            "a..b",
            "-a.com",
            "a-.com",
            "a.com:",
            "a.com:99999x",
            "a_b.com",
            "a b",
        ] {
            assert_eq!(
                err_code(&with("\"github.com\"", &format!("\"{host}\""))),
                "hub_config_bad_field",
                "{host}"
            );
        }
        assert!(parse(&wrap(&with("\"github.com\"", "\"ghe.local:8443\""))).is_ok());
        // Same listing under another id is a duplicate source.
        let twin = with("\"acme-gh\"", "\"twin\"").replace("github.com", "GITHUB.com");
        assert_eq!(
            parse(&wrap(&format!("{GOOD},{twin}"))).unwrap_err().code(),
            "hub_config_duplicate_source"
        );
    }

    #[test]
    fn a_root_equal_to_or_containing_home_or_a_protected_root_is_refused() {
        let s = Scratch::new("home");
        let home = s.0.join("home");
        let agents = home.join(".agents");
        fs::create_dir_all(&agents).unwrap();
        let mut env = env_with(&home);
        env.home = Some(home.to_string_lossy().into_owned());
        env.protected_roots = vec![agents.clone(), home.join(".config").join("loam")];
        let at = |p: &Path| HubConfig {
            clone_root: Some(p.to_string_lossy().into_owned()),
            ..HubConfig::default()
        };
        // equal to home, containing home, equal to / containing a protected root
        for root in [
            home.clone(),
            s.0.clone(),
            // The filesystem root: `/` is not absolute on Windows.
            s.0.ancestors().last().unwrap().to_path_buf(),
            home.join(".config"),
            agents.clone(),
            agents.join("skills").join("hubs"),
        ] {
            assert_eq!(
                resolve_clone_root(&at(&root), &env).unwrap_err().code(),
                "hub_clone_root_inside_install_root",
                "{root:?}"
            );
        }
        // under home is the normal place
        assert!(resolve_clone_root(&at(&home.join("work").join("hubs")), &env).is_ok());
    }

    #[test]
    fn a_root_inside_a_git_work_tree_is_refused() {
        let s = Scratch::new("git");
        fs::create_dir_all(s.0.join("repo").join(".git")).unwrap();
        let cfg = HubConfig {
            clone_root: Some(
                s.0.join("repo")
                    .join("sub")
                    .join("hubs")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..HubConfig::default()
        };
        assert_eq!(
            resolve_clone_root(&cfg, &CloneRootEnv::default())
                .unwrap_err()
                .code(),
            "hub_clone_root_inside_git_work_tree"
        );
    }

    #[test]
    fn more_synced_folder_markers_are_refused() {
        let s = Scratch::new("more");
        for parts in [
            vec!["Library", "CloudStorage", "GoogleDrive-me", "hubs"],
            vec!["Library", "Mobile Documents", "com~apple~CloudDocs", "hubs"],
            vec!["com~apple~CloudDocs", "hubs"],
            vec!["Box", "hubs"],
            vec!["Box Sync", "hubs"],
        ] {
            let root: PathBuf = parts.iter().fold(s.0.clone(), |p, c| p.join(c));
            let cfg = HubConfig {
                clone_root: Some(root.to_string_lossy().into_owned()),
                ..HubConfig::default()
            };
            assert_eq!(
                resolve_clone_root(&cfg, &CloneRootEnv::default())
                    .unwrap_err()
                    .code(),
                "hub_clone_root_inside_synced_folder",
                "{parts:?}"
            );
        }
    }

    #[test]
    fn load_reads_through_the_profile_ladder_and_nothing_else() {
        let _guard = crate::env_lock();
        let s = Scratch::new("load");
        let previous = std::env::var("LOAM_CONFIG_DIR").ok();
        std::env::set_var("LOAM_CONFIG_DIR", &s.0);
        let absent = load();
        std::fs::write(s.0.join("config.json"), wrap(GOOD)).unwrap();
        let present = load();
        std::fs::write(s.0.join("config.json"), "{oops").unwrap();
        let broken = load();
        match previous {
            Some(v) => std::env::set_var("LOAM_CONFIG_DIR", v),
            None => std::env::remove_var("LOAM_CONFIG_DIR"),
        }
        assert_eq!(absent.unwrap(), HubConfig::default());
        assert_eq!(present.unwrap().sources.len(), 1);
        assert_eq!(broken.unwrap_err().code(), "hub_config_malformed");
    }
}
