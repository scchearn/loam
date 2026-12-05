//! The `.loam-hub.json` marker (`code`, `client_shared`, optional narrowing
//! `tier`) and the code-link validator. A code link is followed only when it
//! is an `https://` URL without userinfo whose normalized host and org/project
//! equal a client-code source bound to the engagement. SSH and scp-style links
//! authenticate with the user's agent key, not the source's account, so the
//! account binding would not hold; they are refused with everything else.
//!
//! Strict and fail closed: anything ambiguous is refused, and no refusal
//! carries the link text (it may embed a credential).
use super::config::{safe_segment, valid_host, ForgeKind, HubConfig, Role, Source};
use crate::hub_check::Tier;
use crate::json::{self, Value};
use std::fmt;

const MAX_LINKS: usize = 256;
const MAX_URL_LEN: usize = 2048;
/// Largest marker text `parse_marker` accepts; readers (T4) must not read
/// more than this from a clone before parsing.
pub const MAX_MARKER_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkerError {
    /// Larger than [`MAX_MARKER_BYTES`].
    TooLarge,
    /// Not JSON, not an object, or a field of the wrong shape.
    Malformed(String),
    UnknownTier,
}

impl MarkerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooLarge => "hub_marker_too_large",
            Self::Malformed(_) => "hub_marker_malformed",
            Self::UnknownTier => "hub_marker_unknown_tier",
        }
    }
}

impl fmt::Display for MarkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "{}: {why}", self.code()),
            Self::UnknownTier => write!(f, "{}: `tier` is not a known tier", self.code()),
            Self::TooLarge => write!(
                f,
                "{}: marker exceeds {MAX_MARKER_BYTES} bytes",
                self.code()
            ),
        }
    }
}

/// The advisory marker. `derived_summaries` and any other key are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Marker {
    pub code: Vec<String>,
    pub client_shared: Vec<String>,
    pub tier: Option<Tier>,
}

fn link_list(value: &Value, key: &str) -> Result<Vec<String>, MarkerError> {
    let bad = |why: &str| MarkerError::Malformed(format!("`{key}` {why}"));
    match value.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > MAX_LINKS {
                return Err(bad("has too many entries"));
            }
            items
                .iter()
                .map(|item| match item {
                    Value::String(s) => Ok(s.clone()),
                    _ => Err(bad("must be an array of strings")),
                })
                .collect()
        }
        Some(_) => Err(bad("must be an array of strings")),
    }
}

/// Parses marker text with the crate's JSON reader.
pub fn parse_marker(text: &str) -> Result<Marker, MarkerError> {
    if text.len() > MAX_MARKER_BYTES {
        return Err(MarkerError::TooLarge);
    }
    let value =
        json::parse(text).map_err(|_| MarkerError::Malformed("not valid JSON".to_owned()))?;
    let Value::Object(entries) = &value else {
        return Err(MarkerError::Malformed("must be a JSON object".to_owned()));
    };
    for (i, (key, _)) in entries.iter().enumerate() {
        if entries[..i].iter().any(|(earlier, _)| earlier == key) {
            return Err(MarkerError::Malformed("duplicate key".to_owned()));
        }
    }
    let tier = match value.get("tier") {
        None => None,
        Some(Value::String(s)) => Some(match s.as_str() {
            "org" => Tier::Org,
            "engagement" => Tier::Engagement,
            "restricted" => Tier::Restricted,
            _ => return Err(MarkerError::UnknownTier),
        }),
        Some(_) => return Err(MarkerError::UnknownTier),
    };
    Ok(Marker {
        code: link_list(&value, "code")?,
        client_shared: link_list(&value, "client_shared")?,
        tier,
    })
}

pub(crate) fn breadth(tier: Tier) -> u8 {
    match tier {
        Tier::Org => 0,
        Tier::Engagement => 1,
        Tier::Restricted => 2,
    }
}

/// What happened to a marker `tier` against the source tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierNote {
    /// The marker narrowed the source tier; the narrower tier applies.
    Narrowed(Tier),
    /// The marker would widen the source tier; ignored (report it).
    WideningIgnored(Tier),
}

/// The source tier, narrowed (never widened) by the marker. A widening marker
/// tier is reported and ignored.
pub fn effective_tier(source: Tier, marker: Option<Tier>) -> (Tier, Option<TierNote>) {
    match marker {
        Some(m) if breadth(m) > breadth(source) => (m, Some(TierNote::Narrowed(m))),
        Some(m) if breadth(m) < breadth(source) => (source, Some(TierNote::WideningIgnored(m))),
        _ => (source, None),
    }
}

/// Links a hub's marker contributes, validated. `refused` lists why each
/// dropped link was dropped (never the link text).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Followable {
    pub code: Vec<CodeLink>,
    pub client_shared: Vec<CodeLink>,
    pub refused: Vec<LinkRefusal>,
}

/// Only a hub whose source tier and effective tier are both Engagement
/// contributes links, and every link is validated against `bound` first.
pub fn followable(
    source_tier: Tier,
    effective: Tier,
    marker: &Marker,
    bound: &[&Source],
) -> Followable {
    let mut out = Followable::default();
    if source_tier != Tier::Engagement || effective != Tier::Engagement {
        return out;
    }
    for (urls, dest) in [
        (&marker.code, &mut out.code),
        (&marker.client_shared, &mut out.client_shared),
    ] {
        for url in urls {
            match validate_marker_link(url, bound) {
                Ok(link) => dest.push(link),
                Err(why) => out.refused.push(why),
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkRefusal {
    /// Anything but `https://`: ssh, scp-style, file, ext::, git, local paths.
    UnsupportedScheme,
    /// Credentials in the authority.
    Userinfo,
    /// Ambiguous or unparseable.
    Malformed,
    /// Well formed but no bound source holds that host and org/project.
    Unbound,
}

impl LinkRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedScheme => "code_link_unsupported_scheme",
            Self::Userinfo => "code_link_userinfo",
            Self::Malformed => "code_link_malformed",
            Self::Unbound => "code_link_unbound",
        }
    }
}

impl fmt::Display for LinkRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// A validated, fully qualified code link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeLink {
    pub forge: ForgeKind,
    /// Normalized host (default port dropped, ADO aliases unified).
    pub host: String,
    /// Org or org/project (ADO: org/project; GitLab: group path).
    pub scope: String,
    pub repo: String,
    /// The bound source that accepted the link.
    pub source_id: String,
    /// Canonical `https://` clone URL, no credentials.
    pub url: String,
}

/// Lower-cases the host, drops `:443`, and unifies the ADO legacy alias
/// `<org>.visualstudio.com` into `dev.azure.com` (returning the org it named).
fn canonical_host(kind: ForgeKind, host: &str) -> (String, Option<String>) {
    let mut host = host.to_ascii_lowercase();
    if let Some(bare) = host.strip_suffix(":443") {
        host = bare.to_owned();
    }
    if kind == ForgeKind::AzureDevops {
        if let Some(org) = host.strip_suffix(".visualstudio.com") {
            if !org.is_empty() && !org.contains('.') {
                let org = org.to_owned();
                return ("dev.azure.com".to_owned(), Some(org));
            }
        }
    }
    (host, None)
}

/// Percent-decodes one path segment; `None` when it is not clean UTF-8 or
/// decodes to something that is not a plain segment (`/`, `\`, `%`, control).
fn decode_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | '%'))
    {
        return None;
    }
    (safe_segment(&decoded) && !decoded.ends_with('.')).then_some(decoded)
}

struct Parsed {
    host: String,
    segments: Vec<String>,
}

fn parse_https(url: &str) -> Result<Parsed, LinkRefusal> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(LinkRefusal::UnsupportedScheme);
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(LinkRefusal::UnsupportedScheme);
    }
    if crate::enrollment::url_has_userinfo(url) {
        return Err(LinkRefusal::Userinfo);
    }
    if url.len() > MAX_URL_LEN
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '?' | '#'))
    {
        return Err(LinkRefusal::Malformed);
    }
    let (authority, path) = rest.split_once('/').ok_or(LinkRefusal::Malformed)?;
    // `@` anywhere in the authority was caught above; `%` is never valid in a
    // host here.
    if authority.contains('%') || authority.contains('@') || !valid_host(authority) {
        return Err(LinkRefusal::Malformed);
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = Vec::new();
    for raw in path.split('/') {
        segments.push(decode_segment(raw).ok_or(LinkRefusal::Malformed)?);
    }
    let last = segments.last_mut().ok_or(LinkRefusal::Malformed)?;
    if let Some(stem) = last.strip_suffix(".git") {
        if !safe_segment(stem) || stem.ends_with('.') || stem.ends_with(".git") {
            return Err(LinkRefusal::Malformed);
        }
        *last = stem.to_owned();
    }
    Ok(Parsed {
        host: authority.to_owned(),
        segments,
    })
}

struct Located {
    host: String,
    scope: String,
    repo: String,
    url: String,
}

/// Interprets the path under `source`'s forge; `None` when the host differs or
/// the shape is not that forge's repo URL.
fn locate(source: &Source, parsed: &Parsed) -> Option<Located> {
    let kind = source.forge.kind;
    let (link_host, legacy_org) = canonical_host(kind, &parsed.host);
    let (source_host, source_legacy_org) = canonical_host(kind, &source.forge.host);
    if link_host != source_host {
        return None;
    }
    let segs = &parsed.segments;
    let (scope, repo, path) = match kind {
        ForgeKind::AzureDevops => {
            let rest: &[String] = match (&legacy_org, segs.as_slice()) {
                (None, [_org, rest @ ..]) => rest,
                (Some(_), [first, rest @ ..]) if first == "DefaultCollection" => rest,
                (Some(_), rest) => rest,
                _ => return None,
            };
            let org = match &legacy_org {
                Some(org) => org.clone(),
                None => segs[0].clone(),
            };
            let [project, git, repo] = rest else {
                return None;
            };
            if git != "_git" {
                return None;
            }
            // A legacy-host source names its org in the host; its scope must
            // agree.
            let source_org = source.scope.split('/').next().unwrap_or_default();
            if let Some(host_org) = &source_legacy_org {
                if !host_org.eq_ignore_ascii_case(source_org) {
                    return None;
                }
            }
            let source_project = source.scope.split('/').nth(1);
            if !org.eq_ignore_ascii_case(source_org) || source_project.is_some_and(|p| p != project)
            {
                return None;
            }
            (
                format!("{org}/{project}"),
                repo.clone(),
                format!("{org}/{project}/_git/{repo}"),
            )
        }
        ForgeKind::Github | ForgeKind::Gitlab | ForgeKind::Gitea => {
            if segs.len() < 2 || (kind != ForgeKind::Gitlab && segs.len() != 2) {
                return None;
            }
            let (scope_segs, repo) = segs.split_at(segs.len() - 1);
            let scope = scope_segs.join("/");
            if scope != source.scope {
                return None;
            }
            (scope, repo[0].clone(), segs.join("/"))
        }
    };
    Some(Located {
        url: format!("https://{link_host}/{path}"),
        host: link_host,
        scope,
        repo,
    })
}

/// The client-code sources bound to `engagement`, spelled
/// `<ours-source-id>/<repo-name>`.
pub fn bound_sources<'a>(config: &'a HubConfig, engagement: &str) -> Vec<&'a Source> {
    config
        .sources
        .iter()
        .filter(|s| s.role == Role::ClientCode && s.engagement.as_deref() == Some(engagement))
        .collect()
}

/// Validates one marker link (`code` or `client_shared`) against the sources bound to the engagement.
/// The first bound source (config order) that accepts it is recorded.
pub fn validate_marker_link(url: &str, bound: &[&Source]) -> Result<CodeLink, LinkRefusal> {
    let parsed = parse_https(url)?;
    for source in bound {
        if source.role != Role::ClientCode {
            continue;
        }
        if let Some(found) = locate(source, &parsed) {
            return Ok(CodeLink {
                forge: source.forge.kind,
                host: found.host,
                scope: found.scope,
                repo: found.repo,
                source_id: source.id.clone(),
                url: found.url,
            });
        }
    }
    Err(LinkRefusal::Unbound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_sync::config::{ForgeRef, Match};

    fn src(id: &str, kind: ForgeKind, host: &str, scope: &str) -> Source {
        Source {
            id: id.to_owned(),
            forge: ForgeRef {
                kind,
                host: host.to_owned(),
            },
            scope: scope.to_owned(),
            account: "me".to_owned(),
            role: Role::ClientCode,
            match_rule: Match::None,
            tier: Tier::Engagement,
            engagement: Some("o/eng".to_owned()),
        }
    }

    fn ok(url: &str, sources: &[Source]) -> CodeLink {
        let bound: Vec<&Source> = sources.iter().collect();
        validate_marker_link(url, &bound).unwrap_or_else(|e| panic!("{e} for {url}"))
    }

    fn refused(url: &str, sources: &[Source]) -> LinkRefusal {
        let bound: Vec<&Source> = sources.iter().collect();
        validate_marker_link(url, &bound).expect_err(url)
    }

    fn gh() -> Vec<Source> {
        vec![src("c", ForgeKind::Github, "github.com", "acme")]
    }

    fn ado(scope: &str) -> Vec<Source> {
        vec![src("a", ForgeKind::AzureDevops, "dev.azure.com", scope)]
    }

    #[test]
    fn marker_parses_links_and_ignores_unknown_keys() {
        let m = parse_marker(
            r#"{"code":["https://github.com/acme/a"],"client_shared":["x"],"tier":"restricted","derived_summaries":{"allowed":true},"stop_words":["a"]}"#,
        )
        .unwrap();
        assert_eq!(m.code, ["https://github.com/acme/a"]);
        assert_eq!(m.client_shared, ["x"]);
        assert_eq!(m.tier, Some(Tier::Restricted));
        assert_eq!(parse_marker("{}").unwrap(), Marker::default());
    }

    #[test]
    fn marker_is_strict() {
        for bad in [
            "",
            "[]",
            "nope",
            r#"{"code":"x"}"#,
            r#"{"code":[1]}"#,
            r#"{"client_shared":{}}"#,
        ] {
            assert_eq!(
                parse_marker(bad).expect_err(bad).code(),
                "hub_marker_malformed",
                "{bad}"
            );
        }
        for bad in [r#"{"tier":"public"}"#, r#"{"tier":3}"#] {
            assert_eq!(parse_marker(bad), Err(MarkerError::UnknownTier));
        }
        let many = format!(r#"{{"code":[{}]}}"#, vec!["\"a\""; MAX_LINKS + 1].join(","));
        assert!(parse_marker(&many).is_err());
    }

    #[test]
    fn tier_only_narrows() {
        use Tier::*;
        assert_eq!(
            effective_tier(Engagement, Some(Restricted)),
            (Restricted, Some(TierNote::Narrowed(Restricted)))
        );
        assert_eq!(
            effective_tier(Engagement, Some(Org)),
            (Engagement, Some(TierNote::WideningIgnored(Org)))
        );
        assert_eq!(
            effective_tier(Restricted, Some(Engagement)),
            (Restricted, Some(TierNote::WideningIgnored(Engagement)))
        );
        assert_eq!(effective_tier(Org, Some(Org)), (Org, None));
        assert_eq!(effective_tier(Engagement, None), (Engagement, None));
    }

    #[test]
    fn only_engagement_markers_are_followed() {
        let sources = gh();
        let bound: Vec<&Source> = sources.iter().collect();
        let m = parse_marker(
            r#"{"code":["https://github.com/acme/a","ssh://git@github.com/acme/b"],"client_shared":["https://github.com/acme/c","https://github.com/other/d"]}"#,
        )
        .unwrap();
        for (src, eff) in [
            (Tier::Org, Tier::Org),
            (Tier::Org, Tier::Engagement),
            (Tier::Restricted, Tier::Restricted),
            (Tier::Engagement, Tier::Restricted),
        ] {
            assert_eq!(followable(src, eff, &m, &bound), Followable::default());
        }
        let f = followable(Tier::Engagement, Tier::Engagement, &m, &bound);
        assert_eq!(f.code.len(), 1);
        assert_eq!(f.code[0].repo, "a");
        assert_eq!(f.client_shared.len(), 1);
        assert_eq!(f.client_shared[0].repo, "c");
        assert_eq!(
            f.refused,
            [LinkRefusal::UnsupportedScheme, LinkRefusal::Unbound]
        );
    }

    #[test]
    fn client_shared_refusals_match_code_rules() {
        let sources = gh();
        let bound: Vec<&Source> = sources.iter().collect();
        for url in [
            "git@github.com:acme/r.git",
            "https://u:p@github.com/acme/r",
            "file:///srv/r",
            "https://github.com/acme/..git",
        ] {
            let m = Marker {
                client_shared: vec![url.to_owned()],
                ..Marker::default()
            };
            let f = followable(Tier::Engagement, Tier::Engagement, &m, &bound);
            assert!(f.client_shared.is_empty() && f.code.is_empty(), "{url}");
            assert_eq!(f.refused.len(), 1, "{url}");
        }
    }

    #[test]
    fn marker_rejects_null_duplicates_and_oversize() {
        for bad in [
            r#"{"tier":null}"#,
            r#"{"code":null}"#,
            r#"{"client_shared":null}"#,
            r#"{"code":[],"code":[]}"#,
            r#"{"tier":"org","tier":"org"}"#,
        ] {
            assert!(parse_marker(bad).is_err(), "{bad}");
        }
        let big = format!(r#"{{"x":"{}"}}"#, "a".repeat(MAX_MARKER_BYTES));
        assert_eq!(parse_marker(&big), Err(MarkerError::TooLarge));
    }

    #[test]
    fn github_forms_normalize_equal() {
        let s = gh();
        let base = ok("https://github.com/acme/repo", &s);
        for url in [
            "https://github.com/acme/repo.git",
            "https://github.com/acme/repo/",
            "https://github.com/acme/repo.git/",
            "https://GitHub.COM/acme/repo",
            "HTTPS://github.com/acme/repo",
            "https://github.com:443/acme/repo",
            "https://github.com/acme/%72epo",
        ] {
            assert_eq!(ok(url, &s), base, "{url}");
        }
        assert_eq!(base.url, "https://github.com/acme/repo");
        assert_eq!(base.scope, "acme");
        assert_eq!(base.repo, "repo");
        assert_eq!(base.source_id, "c");
    }

    #[test]
    fn ghe_host_and_port_must_match() {
        let s = vec![src("g", ForgeKind::Github, "ghe.example.com:8443", "acme")];
        ok("https://GHE.example.com:8443/acme/r", &s);
        assert_eq!(
            refused("https://ghe.example.com/acme/r", &s),
            LinkRefusal::Unbound
        );
        assert_eq!(
            refused("https://github.com/acme/r", &gh_other()),
            LinkRefusal::Unbound
        );
    }

    fn gh_other() -> Vec<Source> {
        vec![src("g", ForgeKind::Github, "ghe.example.com", "acme")]
    }

    #[test]
    fn ado_aliases_are_one_forge() {
        for scope in ["acme", "acme/proj"] {
            let s = ado(scope);
            let a = ok("https://dev.azure.com/acme/proj/_git/repo", &s);
            let b = ok("https://acme.visualstudio.com/proj/_git/repo", &s);
            let c = ok(
                "https://ACME.visualstudio.com/DefaultCollection/proj/_git/repo.git/",
                &s,
            );
            assert_eq!(a, b);
            assert_eq!(a, c);
            assert_eq!(a.url, "https://dev.azure.com/acme/proj/_git/repo");
            assert_eq!(a.scope, "acme/proj");
        }
        // Mixed-case org over the path equals the folded legacy host.
        let s = ado("Acme");
        assert_eq!(
            ok("https://dev.azure.com/Acme/p/_git/r", &s).repo,
            ok("https://acme.visualstudio.com/p/_git/r", &s).repo
        );
    }

    #[test]
    fn ado_legacy_host_source_agrees_with_dev_azure() {
        let s = vec![src(
            "a",
            ForgeKind::AzureDevops,
            "acme.visualstudio.com",
            "acme/proj",
        )];
        ok("https://dev.azure.com/acme/proj/_git/r", &s);
        ok("https://acme.visualstudio.com/proj/_git/r", &s);
        let bad = vec![src(
            "a",
            ForgeKind::AzureDevops,
            "acme.visualstudio.com",
            "other/proj",
        )];
        assert_eq!(
            refused("https://dev.azure.com/other/proj/_git/r", &bad),
            LinkRefusal::Unbound
        );
    }

    #[test]
    fn ado_scope_binding() {
        let s = ado("acme/proj");
        assert_eq!(
            refused("https://dev.azure.com/acme/other/_git/r", &s),
            LinkRefusal::Unbound
        );
        assert_eq!(
            refused("https://dev.azure.com/evil/proj/_git/r", &s),
            LinkRefusal::Unbound
        );
        // Project-less, extra-segment and non-`_git` shapes are ambiguous.
        for url in [
            "https://dev.azure.com/acme/_git/r",
            "https://dev.azure.com/acme/proj/_git/r/extra",
            "https://dev.azure.com/acme/proj/repo",
            "https://dev.azure.com/acme/proj/_GIT/r",
        ] {
            assert_eq!(refused(url, &s), LinkRefusal::Unbound, "{url}");
        }
    }

    #[test]
    fn refuses_every_non_https_form() {
        let s = gh();
        for url in [
            "ssh://git@github.com/acme/repo.git",
            "git@github.com:acme/repo.git",
            "github.com:acme/repo",
            "ssh.dev.azure.com:v3/acme/proj/repo",
            "git@ssh.dev.azure.com:v3/acme/proj/repo",
            "ssh://git@ssh.dev.azure.com/v3/acme/proj/repo",
            "file:///srv/repo",
            "file://github.com/acme/repo",
            "ext::sh -c touch% /tmp/x",
            "git://github.com/acme/repo.git",
            "http://github.com/acme/repo",
            "/srv/repo",
            "./repo",
            "../repo",
            "C:\\repo",
            "",
        ] {
            assert_eq!(refused(url, &s), LinkRefusal::UnsupportedScheme, "{url}");
        }
        assert_eq!(
            refused("ssh.dev.azure.com:v3/acme/proj/repo", &ado("acme")),
            LinkRefusal::UnsupportedScheme
        );
    }

    #[test]
    fn refuses_userinfo_without_echoing_it() {
        let s = gh();
        for url in [
            "https://user:hunter2@github.com/acme/repo",
            "https://tok@github.com/acme/repo",
            "https://@github.com/acme/repo",
            "https://acme@dev.azure.com/acme/p/_git/r",
        ] {
            let r = refused(url, &s);
            assert_eq!(r, LinkRefusal::Userinfo, "{url}");
            assert!(!r.to_string().contains("hunter2"));
        }
    }

    #[test]
    fn refuses_ambiguous_and_hostile_shapes() {
        let s = gh();
        for url in [
            "https://github.com",
            "https://github.com/",
            "https://github.com/acme",
            "https://github.com/acme/",
            "https://github.com//acme/repo",
            "https://github.com/acme//repo",
            "https://github.com/acme/repo/tree/main",
            "https://github.com/acme/repo?x=1",
            "https://github.com/acme/repo#frag",
            "https://github.com/acme/repo\\x",
            "https://github.com/acme/re po",
            "https://github.com/acme/repo\n",
            "https://github.com/acme/%2e%2e",
            "https://github.com/acme/..",
            "https://github.com/acme/%2Frepo",
            "https://github.com/acme/re%5Cpo",
            "https://github.com/acme/%252e",
            "https://github.com/acme/%zz",
            "https://github.com/acme/%ff",
            "https://github.com/acme/%00",
            "https://github.com/acme/.git",
            "https://github.com/acme/repo.git.git",
            "https://github.com/-acme/repo",
            "https://github.com%2eevil.com/acme/repo",
            "https://github.com:/acme/repo",
            "https://github.com:99999/acme/repo",
            "https://[::1]/acme/repo",
            "https://github.com./acme/repo",
            "https://github.com/acme/..git",
            "https://github.com/acme/...git",
            "https://github.com/acme/%2e%2e%2e",
            "https://github.com/acme/a.",
            "https://github.com/acme/a..git",
        ] {
            let r = refused(url, &s);
            assert!(
                matches!(r, LinkRefusal::Malformed | LinkRefusal::Unbound),
                "{url}: {r}"
            );
        }
        // No `/` after the host at all.
        assert_eq!(refused("https://github.com", &s), LinkRefusal::Malformed);
        let long = format!("https://github.com/acme/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(refused(&long, &s), LinkRefusal::Malformed);
    }

    #[test]
    fn unbound_host_org_or_no_sources() {
        let s = gh();
        assert_eq!(
            refused("https://github.com/other/repo", &s),
            LinkRefusal::Unbound
        );
        assert_eq!(
            refused("https://gitlab.com/acme/repo", &s),
            LinkRefusal::Unbound
        );
        assert_eq!(
            refused("https://github.com/Acme/repo", &s),
            LinkRefusal::Unbound
        );
        assert_eq!(
            validate_marker_link("https://github.com/acme/r", &[]),
            Err(LinkRefusal::Unbound)
        );
    }

    #[test]
    fn gitlab_subgroups_and_gitea() {
        let s = vec![src("l", ForgeKind::Gitlab, "gitlab.com", "grp/sub")];
        let l = ok("https://gitlab.com/grp/sub/proj.git", &s);
        assert_eq!((l.scope.as_str(), l.repo.as_str()), ("grp/sub", "proj"));
        assert_eq!(
            refused("https://gitlab.com/grp/other/proj", &s),
            LinkRefusal::Unbound
        );
        let t = vec![src("t", ForgeKind::Gitea, "git.example.org", "own")];
        ok("https://git.example.org/own/r", &t);
        assert_eq!(
            refused("https://git.example.org/own/r/x", &t),
            LinkRefusal::Unbound
        );
    }

    #[test]
    fn only_client_code_sources_bind() {
        let mut ours = src("o", ForgeKind::Github, "github.com", "acme");
        ours.role = Role::Ours;
        ours.engagement = None;
        assert_eq!(
            refused("https://github.com/acme/r", &[ours.clone()]),
            LinkRefusal::Unbound
        );
        let other = {
            let mut s = src("x", ForgeKind::Github, "github.com", "acme");
            s.engagement = Some("o/other".to_owned());
            s
        };
        let cfg = HubConfig {
            sources: vec![
                ours,
                other,
                src("c", ForgeKind::Github, "github.com", "acme"),
            ],
            ..HubConfig::default()
        };
        let bound = bound_sources(&cfg, "o/eng");
        assert_eq!(bound.len(), 1);
        assert_eq!(ok_with(&bound, "https://github.com/acme/r").source_id, "c");
        assert!(bound_sources(&cfg, "none").is_empty());
    }

    fn ok_with(bound: &[&Source], url: &str) -> CodeLink {
        validate_marker_link(url, bound).unwrap()
    }
}
