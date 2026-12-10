//! The `.loam-hub.json` marker (`code`, `client_shared`, optional narrowing
//! `tier`) and the source-free code-link shape rule. A link is followed only
//! from a hub whose source tier and effective tier are both engagement, and
//! only when it is an `https://` URL without userinfo whose path has a repo
//! shape: Azure DevOps (`_git`) or a plain `<owner…>/<repo>` path. SSH and
//! scp-style links are refused with everything else; a user's own clone may
//! use them, and its remote is matched by repo key, not by this rule.
//!
//! Strict and fail closed: anything ambiguous is refused, and no refusal
//! carries the link text (it may embed a credential).
use super::clones::Shape;
use super::config::valid_host;
use super::repo_key::{self, RepoKey};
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

/// The tier a hub gets from its granting sources and its marker. `cap` is the
/// narrowest tier any source assigns (`Org` for a `tier: "marker"` source,
/// which caps nothing). When any granting source delegates to the marker, a
/// marker that names no tier makes the hub restricted.
pub fn hub_tier(cap: Tier, delegated: bool, marker: Option<Tier>) -> Tier {
    let marker = if delegated {
        Some(marker.unwrap_or(Tier::Restricted))
    } else {
        marker
    };
    effective_tier(cap, marker).0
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
/// contributes links, and every link must pass the shape rule. A hub from a
/// `tier: "marker"` source passes its effective tier as `source_tier`.
pub fn followable(source_tier: Tier, effective: Tier, marker: &Marker) -> Followable {
    let mut out = Followable::default();
    if source_tier != Tier::Engagement || effective != Tier::Engagement {
        return out;
    }
    for (urls, dest) in [
        (&marker.code, &mut out.code),
        (&marker.client_shared, &mut out.client_shared),
    ] {
        for url in urls {
            match validate_marker_link(url) {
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
    /// Ambiguous, unparseable, or not a repo shape (browse URLs included).
    Malformed,
}

impl LinkRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedScheme => "code_link_unsupported_scheme",
            Self::Userinfo => "code_link_userinfo",
            Self::Malformed => "code_link_malformed",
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
    /// Canonical `https://` URL, no credentials: host lower-cased, `:443`
    /// dropped, `<org>.visualstudio.com` unified into `dev.azure.com`, `.git`
    /// and a trailing `/` stripped, segments re-encoded.
    pub url: String,
    pub key: RepoKey,
    pub shape: Shape,
}

/// Segments that, after the first two, mark a browse URL rather than a repo.
const BROWSE: [&str; 8] = [
    "tree",
    "blob",
    "src",
    "commit",
    "commits",
    "merge_requests",
    "pulls",
    "issues",
];

/// Percent-decodes one path segment; `None` when it is not clean UTF-8 or
/// decodes to something that is not a plain segment.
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
    let plain = decoded.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '_' | '-' | '~' | ' ')
            || (!c.is_ascii() && c.is_alphanumeric())
    });
    let ok = plain
        && !decoded.is_empty()
        && !decoded.starts_with(['-', ' '])
        && !decoded.ends_with(['.', ' '])
        && decoded != "."
        && decoded != "..";
    ok.then_some(decoded)
}

/// Re-encodes a decoded segment: RFC 3986 unreserved bytes stay, the rest
/// become `%XX`.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `(host, segments)` of an `https://` link, `.git` stripped from the last
/// segment. The host is lower-cased with `:443` dropped.
fn parse_https(url: &str) -> Result<(String, Vec<String>), LinkRefusal> {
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
    if let Some((_, port)) = authority.split_once(':') {
        if !port.parse::<u16>().is_ok_and(|p| p > 0) {
            return Err(LinkRefusal::Malformed);
        }
    }
    let mut host = authority.to_ascii_lowercase();
    if let Some(bare) = host.strip_suffix(":443") {
        host = bare.to_owned();
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut segments = Vec::new();
    for raw in path.split('/') {
        segments.push(decode_segment(raw).ok_or(LinkRefusal::Malformed)?);
    }
    let last = segments.last_mut().ok_or(LinkRefusal::Malformed)?;
    if let Some(stem) = last.strip_suffix(".git") {
        if decode_segment(stem).is_none() || stem.ends_with(".git") {
            return Err(LinkRefusal::Malformed);
        }
        *last = stem.to_owned();
    }
    Ok((host, segments))
}

/// The org a `<org>.visualstudio.com` host names, if it is one.
fn visualstudio_org(host: &str) -> Option<&str> {
    let org = host.strip_suffix(".visualstudio.com")?;
    (!org.is_empty() && !org.contains('.') && !org.contains(':') && org != "vs-ssh").then_some(org)
}

/// Applies the source-free shape rule; returns the (possibly unified) host,
/// segments and shape.
fn shape_of(host: String, segs: Vec<String>) -> Result<(String, Vec<String>, Shape), LinkRefusal> {
    let malformed = Err(LinkRefusal::Malformed);
    let git_at: Vec<usize> = segs
        .iter()
        .enumerate()
        .filter(|(_, s)| s.eq_ignore_ascii_case("_git"))
        .map(|(i, _)| i)
        .collect();
    // Host classes ignore a non-default port: `github.com:8443` is still
    // github.com to the shape rule (the key drops the port anyway).
    let bare = host.split(':').next().unwrap_or_default();
    let ado_host = bare == "dev.azure.com" || visualstudio_org(bare).is_some();
    if git_at.is_empty() {
        if ado_host {
            // Azure DevOps Services repos always carry `_git`.
            return malformed;
        }
        let ok = if bare == "github.com" {
            segs.len() == 2
        } else {
            segs.len() >= 2
                && !segs.iter().any(|s| s == "-")
                && !segs[2..]
                    .iter()
                    .any(|s| BROWSE.iter().any(|b| s.eq_ignore_ascii_case(b)))
        };
        return if ok {
            Ok((host, segs, Shape::Path))
        } else {
            malformed
        };
    }
    // Exactly one `_git`, spelled exactly, directly before the repo.
    if git_at.len() != 1 || segs[git_at[0]] != "_git" || git_at[0] + 2 != segs.len() {
        return malformed;
    }
    if bare == "dev.azure.com" {
        // <org>/<project>/_git/<repo>
        return if segs.len() == 4 {
            Ok(("dev.azure.com".to_owned(), segs, Shape::Ado))
        } else {
            malformed
        };
    }
    if let Some(org) = visualstudio_org(bare) {
        // [DefaultCollection/]<project>/_git/<repo>
        let mut rest = segs.clone();
        if rest.len() == 4 && rest[0].eq_ignore_ascii_case("DefaultCollection") {
            rest.remove(0);
        }
        if rest.len() != 3 {
            return malformed;
        }
        rest.insert(0, org.to_owned());
        return Ok(("dev.azure.com".to_owned(), rest, Shape::Ado));
    }
    if bare == "github.com" {
        return malformed;
    }
    // Azure DevOps Server: <prefix…>/<collection>/<project>/_git/<repo>.
    if segs.len() >= 4 {
        Ok((host, segs, Shape::Ado))
    } else {
        malformed
    }
}

/// Validates one marker link (`code` or `client_shared`) by shape alone.
pub fn validate_marker_link(url: &str) -> Result<CodeLink, LinkRefusal> {
    let (host, segs) = parse_https(url)?;
    let (host, segs, shape) = shape_of(host, segs)?;
    let path: Vec<String> = segs.iter().map(|s| encode_segment(s)).collect();
    let url = format!("https://{host}/{}", path.join("/"));
    let key = repo_key::canonicalize(&url).map_err(|_| LinkRefusal::Malformed)?;
    Ok(CodeLink { url, key, shape })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(url: &str) -> CodeLink {
        validate_marker_link(url).unwrap_or_else(|e| panic!("{e} for {url}"))
    }

    fn refused(url: &str) -> LinkRefusal {
        let r = validate_marker_link(url).expect_err(url);
        // No refusal carries link text.
        assert!(!format!("{r} {r:?}").contains("://"), "{url}");
        r
    }

    fn malformed(url: &str) {
        assert_eq!(refused(url), LinkRefusal::Malformed, "{url}");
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
    fn a_delegated_tier_comes_from_the_marker_and_defaults_to_restricted() {
        use Tier::*;
        assert_eq!(hub_tier(Org, true, None), Restricted);
        assert_eq!(hub_tier(Org, true, Some(Engagement)), Engagement);
        assert_eq!(hub_tier(Org, true, Some(Org)), Org);
        // An explicit cap still holds when another source delegates.
        assert_eq!(hub_tier(Engagement, true, Some(Org)), Engagement);
        assert_eq!(hub_tier(Engagement, false, None), Engagement);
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
        let m = parse_marker(
            r#"{"code":["https://github.com/acme/a","ssh://git@github.com/acme/b"],"client_shared":["https://github.com/acme/c","https://github.com/acme/d/tree/main"]}"#,
        )
        .unwrap();
        for (src, eff) in [
            (Tier::Org, Tier::Org),
            (Tier::Org, Tier::Engagement),
            (Tier::Restricted, Tier::Restricted),
            (Tier::Engagement, Tier::Restricted),
        ] {
            assert_eq!(followable(src, eff, &m), Followable::default());
        }
        let f = followable(Tier::Engagement, Tier::Engagement, &m);
        assert_eq!(f.code.len(), 1);
        assert_eq!(f.code[0].url, "https://github.com/acme/a");
        assert_eq!(f.client_shared.len(), 1);
        assert_eq!(f.client_shared[0].url, "https://github.com/acme/c");
        assert_eq!(
            f.refused,
            [LinkRefusal::UnsupportedScheme, LinkRefusal::Malformed]
        );
    }

    #[test]
    fn client_shared_refusals_match_code_rules() {
        for url in [
            "git@github.com:acme/r.git",
            "https://u:p@github.com/acme/r",
            "file:///srv/r",
            "https://github.com/acme/..git",
            "https://github.com/acme/r/blob/main/x",
        ] {
            let m = Marker {
                client_shared: vec![url.to_owned()],
                ..Marker::default()
            };
            let f = followable(Tier::Engagement, Tier::Engagement, &m);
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
        let base = ok("https://github.com/acme/repo");
        for url in [
            "https://github.com/acme/repo.git",
            "https://github.com/acme/repo/",
            "https://github.com/acme/repo.git/",
            "https://GitHub.COM/acme/repo",
            "HTTPS://github.com/acme/repo",
            "https://github.com:443/acme/repo",
            "https://github.com/acme/%72epo",
        ] {
            assert_eq!(ok(url), base, "{url}");
        }
        assert_eq!(base.url, "https://github.com/acme/repo");
        assert_eq!(base.shape, Shape::Path);
        assert_eq!(
            base.key,
            repo_key::canonicalize("git@github.com:acme/repo.git").unwrap()
        );
        // Case differs in the URL but not in the key.
        let upper = ok("https://github.com/Acme/Repo");
        assert_eq!(upper.url, "https://github.com/Acme/Repo");
        assert_eq!(upper.key, base.key);
    }

    #[test]
    fn github_is_exactly_owner_and_repo() {
        for url in [
            "https://github.com/acme",
            "https://github.com/acme/repo/tree/main",
            "https://github.com/acme/repo/pulls",
            "https://github.com/acme/repo/extra",
            "https://github.com/acme/proj/_git/r",
        ] {
            malformed(url);
        }
    }

    #[test]
    fn other_hosts_take_nested_paths_but_not_browse_urls() {
        let l = ok("https://gitlab.com/grp/sub/proj.git");
        assert_eq!(l.url, "https://gitlab.com/grp/sub/proj");
        assert_eq!(l.shape, Shape::Path);
        assert_eq!(l.key.path, "grp/sub/proj");
        let t = ok("https://git.example.org/own/r");
        assert_eq!(t.key.host, "git.example.org");
        // A non-default port is kept in the URL and dropped from the key.
        let p = ok("https://GHE.example.com:8443/acme/r");
        assert_eq!(p.url, "https://ghe.example.com:8443/acme/r");
        assert_eq!(p.key.host, "ghe.example.com");
        // `tree` etc. as the first two segments are names, not browse paths.
        ok("https://gitlab.example.com/tree/src");
        // Host classes ignore a port; browse segments compare case-insensitively.
        for url in [
            "https://github.com:8443/acme/app/extra",
            "https://dev.azure.com:8443/o/r",
            "https://o.visualstudio.com:8443/p/r",
            "https://git.example.org/own/r/Tree/main",
            "https://git.example.org/own/r/PULLS",
        ] {
            malformed(url);
        }
        let ado = ok("https://o.visualstudio.com:8443/p/_git/r");
        assert_eq!(ado.key.host, "dev.azure.com");
        assert_eq!(ado.key.path, "o/p/_git/r");
        for url in [
            "https://gitlab.com/grp",
            "https://gitlab.com/grp/app/-/tree/main",
            "https://gitlab.com/grp/app/-/merge_requests/3",
            "https://gitlab.com/grp/app/merge_requests",
            "https://git.example.org/own/r/src/branch/main",
            "https://git.example.org/own/r/commit/abc",
            "https://git.example.org/own/r/commits",
            "https://git.example.org/own/r/issues",
            "https://git.example.org/own/r/blob/main/x",
            "https://git.example.org/own/r/pulls",
        ] {
            malformed(url);
        }
    }

    #[test]
    fn ado_aliases_are_one_shape() {
        let a = ok("https://dev.azure.com/acme/proj/_git/repo");
        assert_eq!(a.shape, Shape::Ado);
        assert_eq!(a.url, "https://dev.azure.com/acme/proj/_git/repo");
        for url in [
            "https://acme.visualstudio.com/proj/_git/repo",
            "https://ACME.visualstudio.com/DefaultCollection/proj/_git/repo.git/",
            "https://acme.visualstudio.com/defaultcollection/proj/_git/repo",
        ] {
            let b = ok(url);
            assert_eq!(b, a, "{url}");
        }
        assert_eq!(
            a.key,
            repo_key::canonicalize("git@ssh.dev.azure.com:v3/acme/proj/repo").unwrap()
        );
        // Spaces in a project name are re-encoded.
        let s = ok("https://dev.azure.com/acme/My%20Project/_git/r");
        assert_eq!(s.url, "https://dev.azure.com/acme/My%20Project/_git/r");
        assert_eq!(s.key.path, "acme/my project/_git/r");
    }

    #[test]
    fn ado_server_takes_a_prefix() {
        let l = ok("https://tfs.acme.com/tfs/Coll/Proj/_git/Repo");
        assert_eq!(l.shape, Shape::Ado);
        assert_eq!(l.key.path, "tfs/coll/proj/_git/repo");
        ok("https://ado.acme.com/Coll/Proj/_git/Repo");
    }

    #[test]
    fn malformed_ado_paths_are_refused() {
        for url in [
            "https://dev.azure.com/acme/_git/r",
            "https://dev.azure.com/acme/proj/_git/r/extra",
            "https://dev.azure.com/x/acme/proj/_git/r",
            "https://dev.azure.com/acme/proj/repo",
            "https://dev.azure.com/acme/proj/_GIT/r",
            "https://dev.azure.com/acme/proj/_git",
            "https://dev.azure.com/acme/_git/_git/r",
            "https://acme.visualstudio.com/_git/r",
            "https://acme.visualstudio.com/Other/proj/_git/r",
            "https://acme.visualstudio.com/proj/repo",
            "https://tfs.acme.com/Proj/_git/Repo",
            "https://tfs.acme.com/tfs/Coll/Proj/_git/Repo/x",
            "https://tfs.acme.com/_git/Coll/Proj/_git/Repo",
        ] {
            malformed(url);
        }
    }

    #[test]
    fn refuses_every_non_https_form() {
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
            assert_eq!(refused(url), LinkRefusal::UnsupportedScheme, "{url}");
        }
    }

    #[test]
    fn refuses_userinfo_without_echoing_it() {
        for url in [
            "https://user:hunter2@github.com/acme/repo",
            "https://tok@github.com/acme/repo",
            "https://@github.com/acme/repo",
            "https://acme@dev.azure.com/acme/p/_git/r",
        ] {
            let r = refused(url);
            assert_eq!(r, LinkRefusal::Userinfo, "{url}");
            assert!(!format!("{r} {r:?}").contains("hunter2"));
        }
    }

    #[test]
    fn refuses_ambiguous_and_hostile_shapes() {
        for url in [
            "https://github.com",
            "https://github.com/",
            "https://github.com/acme/",
            "https://github.com//acme/repo",
            "https://github.com/acme//repo",
            "https://github.com/acme/repo?x=1",
            "https://github.com/acme/repo#frag",
            "https://github.com/acme/repo\\x",
            "https://github.com/acme/re po",
            "https://github.com/acme/repo\n",
            "https://github.com/acme/%2e%2e",
            "https://github.com/acme/..",
            "https://github.com/acme/.",
            "https://github.com/acme/%2Frepo",
            "https://github.com/acme/re%5Cpo",
            "https://github.com/acme/re%25po",
            "https://github.com/acme/%252e",
            "https://github.com/acme/%zz",
            "https://github.com/acme/%ff",
            "https://github.com/acme/%00",
            "https://github.com/acme/%20repo",
            "https://github.com/acme/repo%20",
            "https://github.com/acme/re%3Apo",
            "https://github.com/acme/.git",
            "https://github.com/acme/repo.git.git",
            "https://github.com/-acme/repo",
            "https://github.com/acme/-",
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
            malformed(url);
        }
        let long = format!("https://github.com/acme/{}", "a".repeat(MAX_URL_LEN));
        malformed(&long);
    }

    #[test]
    fn any_owner_is_accepted_without_a_source() {
        // Source-free: the shape alone decides; consent is per binding.
        for url in [
            "https://github.com/other/repo",
            "https://gitlab.com/acme/repo",
            "https://bitbucket.org/acme/repo",
        ] {
            ok(url);
        }
    }
}
