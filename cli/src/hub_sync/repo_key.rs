//! Repo keys: the canonical identity of a code repo, `(host, path)`, shared by
//! marker links, the clone map, state detection and codegraph naming.
//!
//! Canonicalization: host lower-cased; port and userinfo dropped; scp
//! `host:path` read as `host/path`; `<org>.visualstudio.com[/DefaultCollection]`
//! and ADO SSH `ssh.dev.azure.com:v3/o/p/r` unified into
//! `dev.azure.com/o/p/_git/r`; `.git` and trailing `/` stripped; segments
//! percent-decoded; the path case-folded (GitHub, ADO and GitLab treat repo
//! paths case-insensitively).
//!
//! Pure: no I/O, no dependencies. Errors and `Debug` output never carry the
//! raw URL, so a userinfo password cannot leak through them.
use std::fmt;

/// `(host, path)`: `host` lower-case without port or userinfo, `path` the
/// decoded, case-folded segments joined by `/` (no leading or trailing `/`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoKey {
    pub host: String,
    pub path: String,
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.host, self.path)
    }
}

/// Why a URL has no repo key. Carries no URL text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// A scheme other than http(s), ssh or git, or a local path.
    UnsupportedScheme,
    /// No host, no path, or a segment that is not clean UTF-8.
    Malformed,
}

impl KeyError {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedScheme => "repo_key_unsupported_scheme",
            Self::Malformed => "repo_key_malformed",
        }
    }
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// How a remote's key matched a listed key (index into the listed slice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    Exact(usize),
    /// The remote's host matches no listed key and its path matches exactly
    /// one listed key's path (per-account SSH host aliases).
    PathOnly(usize),
    None,
}

const SCHEMES: [&str; 6] = ["https", "http", "ssh", "git", "git+ssh", "ssh+git"];

/// Turns a remote or link URL into its repo key.
pub fn canonicalize(raw: &str) -> Result<RepoKey, KeyError> {
    let raw = raw.trim();
    let (authority, path) = match raw.split_once("://") {
        Some((scheme, rest)) => {
            if !SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) {
                return Err(KeyError::UnsupportedScheme);
            }
            let rest = rest.split(['?', '#']).next().unwrap_or("");
            rest.split_once('/').unwrap_or((rest, ""))
        }
        None => scp(raw)?,
    };
    let host = host_of(authority)?;
    let mut segments = Vec::new();
    for raw_segment in path.split('/').filter(|s| !s.is_empty()) {
        segments.push(decode(raw_segment)?.to_lowercase());
    }
    if let Some(last) = segments.last_mut() {
        if let Some(bare) = last.strip_suffix(".git") {
            *last = bare.to_owned();
        }
    }
    // `.` and `..` (raw or percent-encoded) would let a key's repo segment,
    // which later names a page directory, step outside its parent; a bare
    // `.git` leaf names no repo.
    if segments
        .iter()
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(KeyError::Malformed);
    }
    let (host, segments) = unify_ado(host, segments);
    if segments.is_empty() {
        return Err(KeyError::Malformed);
    }
    Ok(RepoKey {
        host,
        path: segments.join("/"),
    })
}

/// scp-style `[user@]host:path`. A local path (`/x`, `./x`, `C:\x`) and a
/// transport helper (`ext::cmd`) are not remotes.
fn scp(raw: &str) -> Result<(&str, &str), KeyError> {
    let Some((authority, path)) = raw.split_once(':') else {
        return Err(KeyError::UnsupportedScheme);
    };
    let host_part = authority.rsplit('@').next().unwrap_or(authority);
    if authority.contains(['/', '\\', ' '])
        || host_part.len() < 2
        || path.starts_with(['\\', ':'])
        || raw.starts_with(['/', '.'])
    {
        return Err(KeyError::UnsupportedScheme);
    }
    Ok((authority, path))
}

/// Lower-cased host with userinfo and any port dropped.
fn host_of(authority: &str) -> Result<String, KeyError> {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = host.strip_prefix('[') {
        let (inner, _) = v6.split_once(']').ok_or(KeyError::Malformed)?;
        inner
    } else {
        host.split(':').next().unwrap_or("")
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        return Err(KeyError::Malformed);
    }
    Ok(host)
}

/// Percent-decodes one segment; refuses invalid UTF-8, control characters and
/// a decoded `/` or `\` (which would change the segment structure).
fn decode(raw: &str) -> Result<String, KeyError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| raw.get(i + 1..i + 3))
            .flatten()
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| KeyError::Malformed)?;
    if decoded
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(KeyError::Malformed);
    }
    Ok(decoded)
}

/// Rewrites the Azure DevOps aliases into `dev.azure.com/<org>/<project>/_git/<repo>`.
fn unify_ado(host: String, mut segments: Vec<String>) -> (String, Vec<String>) {
    const ADO: &str = "dev.azure.com";
    if matches!(
        host.as_str(),
        "ssh.dev.azure.com" | "vs-ssh.visualstudio.com"
    ) && segments.len() == 4
        && segments[0] == "v3"
    {
        let repo = segments.pop().unwrap_or_default();
        segments.remove(0);
        segments.push("_git".to_owned());
        segments.push(repo);
        return (ADO.to_owned(), segments);
    }
    if let Some(org) = host.strip_suffix(".visualstudio.com") {
        if !org.is_empty() && !org.contains('.') && org != "vs-ssh" {
            if segments.first().is_some_and(|s| s == "defaultcollection") {
                segments.remove(0);
            }
            segments.insert(0, org.to_owned());
            return (ADO.to_owned(), segments);
        }
    }
    (host, segments)
}

/// Matches a remote's key against a hub's listed keys: exact first, then a
/// path-only match when the remote's host is unknown to every listed key and
/// exactly one listed key has its path.
pub fn matches(listed: &[RepoKey], remote: &RepoKey) -> Match {
    if let Some(idx) = listed.iter().position(|k| k == remote) {
        return Match::Exact(idx);
    }
    if listed.iter().any(|k| k.host == remote.host) {
        return Match::None;
    }
    let mut hits = listed
        .iter()
        .enumerate()
        .filter(|(_, k)| k.path == remote.path);
    match (hits.next(), hits.next()) {
        (Some((idx, _)), None) => Match::PathOnly(idx),
        _ => Match::None,
    }
}

/// [`matches`] for a raw remote URL: canonicalizes it first (an unusable URL
/// matches nothing) and allows a path-only match only for an ssh or scp-style
/// remote, where a per-account host alias (`git@github-work:acme/app.git`)
/// explains the unknown host. An `http(s)` remote names its real host, so a
/// same path on another forge is a different repo, never a proposal.
pub fn matches_url(listed: &[RepoKey], raw: &str) -> Match {
    let Ok(key) = canonicalize(raw) else {
        return Match::None;
    };
    match matches(listed, &key) {
        Match::PathOnly(_) if is_http(raw) => Match::None,
        found => found,
    }
}

fn is_http(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(raw: &str) -> RepoKey {
        canonicalize(raw).expect("canonicalizes")
    }

    fn k(host: &str, path: &str) -> RepoKey {
        RepoKey {
            host: host.to_owned(),
            path: path.to_owned(),
        }
    }

    #[test]
    fn github_https_ssh_and_scp_share_one_key() {
        let want = k("github.com", "acme/app");
        for raw in [
            "https://github.com/acme/app",
            "https://github.com/acme/app.git",
            "https://github.com/acme/app/",
            "https://GitHub.com/Acme/App.git/",
            "https://github.com:443/acme/app",
            "ssh://git@github.com/acme/app.git",
            "git@github.com:acme/app.git",
            "github.com:acme/app",
        ] {
            assert_eq!(key(raw), want, "{raw}");
        }
    }

    #[test]
    fn dev_azure_com_https_drops_the_org_userinfo() {
        assert_eq!(
            key("https://o@dev.azure.com/o/p/_git/r"),
            k("dev.azure.com", "o/p/_git/r")
        );
    }

    #[test]
    fn visualstudio_com_with_and_without_default_collection_unify() {
        let want = k("dev.azure.com", "o/p/_git/r");
        assert_eq!(key("https://o.visualstudio.com/p/_git/r"), want);
        assert_eq!(
            key("https://o.visualstudio.com/DefaultCollection/p/_git/r"),
            want
        );
        assert_eq!(
            key("https://O.VisualStudio.com/defaultcollection/p/_git/r.git"),
            want
        );
    }

    #[test]
    fn ado_ssh_v3_unifies_with_https() {
        let want = k("dev.azure.com", "o/p/_git/r");
        assert_eq!(key("git@ssh.dev.azure.com:v3/o/p/r"), want);
        assert_eq!(key("ssh://git@ssh.dev.azure.com/v3/o/p/r"), want);
        assert_eq!(key("ssh://git@ssh.dev.azure.com:22/v3/o/p/r"), want);
        assert_eq!(key("o@vs-ssh.visualstudio.com:v3/o/p/r"), want);
    }

    #[test]
    fn ado_server_tfs_path_is_kept() {
        assert_eq!(
            key("https://tfs.acme.com/tfs/Coll/Proj/_git/Repo"),
            k("tfs.acme.com", "tfs/coll/proj/_git/repo")
        );
    }

    #[test]
    fn nested_gitlab_groups_and_generic_hosts() {
        assert_eq!(
            key("https://gitlab.acme.com/grp/sub/deeper/app.git"),
            k("gitlab.acme.com", "grp/sub/deeper/app")
        );
        assert_eq!(
            key("https://git.example.org/team/app"),
            k("git.example.org", "team/app")
        );
    }

    #[test]
    fn ssh_port_is_dropped() {
        assert_eq!(
            key("ssh://git@gitlab.acme.com:2222/grp/app.git"),
            k("gitlab.acme.com", "grp/app")
        );
    }

    #[test]
    fn percent_encoded_segments_decode() {
        assert_eq!(
            key("https://dev.azure.com/o/My%20Project/_git/r"),
            k("dev.azure.com", "o/my project/_git/r")
        );
    }

    #[test]
    fn userinfo_with_a_password_is_dropped_and_never_echoed() {
        let raw = "https://user:secret@gitlab.acme.com/grp/app.git";
        let got = key(raw);
        assert_eq!(got, k("gitlab.acme.com", "grp/app"));
        let debug = format!("{got:?} {got}");
        assert!(
            !debug.contains("secret") && !debug.contains("user"),
            "{debug}"
        );
    }

    #[test]
    fn errors_never_carry_the_url() {
        for raw in [
            "file:///home/secret/app",
            "ext::sh -c secret",
            "https://user:secret@/",
            "https://user:secret@host.example",
            "/srv/secret/app.git",
            "C:\\secret\\app",
            "",
            "https://host.example/%ff%fesecret",
            "https://github.com/secret/..",
            "https://github.com/secret/%2e%2e/app",
            "https://github.com/secret/./app",
            "https://github.com/secret/.git",
        ] {
            let err = canonicalize(raw).expect_err(raw);
            let text = format!("{err:?} {err}");
            assert!(!text.contains("secret"), "{raw}: {text}");
            assert!(!err.code().is_empty());
        }
    }

    #[test]
    fn spec_remote_shapes_match_their_listed_key() {
        let listed = [
            key("https://gitlab.acme.com/grp/app"),
            key("https://dev.azure.com/o/p/_git/r"),
        ];
        assert_eq!(
            matches(&listed, &key("ssh://git@gitlab.acme.com:2222/grp/app.git")),
            Match::Exact(0)
        );
        assert_eq!(
            matches(&listed, &key("git@ssh.dev.azure.com:v3/o/p/r")),
            Match::Exact(1)
        );
        assert_eq!(
            matches(&listed, &key("https://o.visualstudio.com/p/_git/r")),
            Match::Exact(1)
        );
        assert_eq!(
            matches(
                &listed,
                &key("https://user:secret@gitlab.acme.com/grp/app.git")
            ),
            Match::Exact(0)
        );
        assert_eq!(
            matches(&listed, &key("git@gitlab-work:grp/app.git")),
            Match::PathOnly(0)
        );
    }

    #[test]
    fn path_only_needs_an_unknown_host_and_a_unique_path() {
        let listed = [
            key("https://github.com/acme/app"),
            key("https://gitlab.acme.com/acme/app"),
            key("https://github.com/acme/other"),
        ];
        // Ambiguous path across two listed keys: no match.
        assert_eq!(
            matches(&listed, &key("git@alias:acme/app.git")),
            Match::None
        );
        // Known host, different path: never path-only.
        assert_eq!(
            matches(&listed, &key("https://github.com/acme/nope")),
            Match::None
        );
        // Host known (github.com) but path listed only under gitlab: no match.
        assert_eq!(
            matches(
                &[
                    key("https://gitlab.acme.com/x/y"),
                    key("https://github.com/a/b")
                ],
                &key("https://github.com/x/y")
            ),
            Match::None
        );
        assert_eq!(
            matches(&listed, &key("git@gh-work:acme/other.git")),
            Match::PathOnly(2)
        );
        assert_eq!(
            matches(&[], &key("https://github.com/acme/app")),
            Match::None
        );
    }

    #[test]
    fn path_only_from_a_raw_url_needs_an_ssh_or_scp_remote() {
        let listed = [key("https://github.com/acme/app")];
        for alias in [
            "git@github-work:acme/app.git",
            "ssh://git@github-work/acme/app.git",
        ] {
            assert_eq!(matches_url(&listed, alias), Match::PathOnly(0), "{alias}");
        }
        // An https remote on another forge is another repo, not an alias.
        for other in [
            "https://gitlab.example.com/acme/app.git",
            "HTTP://bitbucket.example.org/acme/app",
        ] {
            assert_eq!(matches_url(&listed, other), Match::None, "{other}");
        }
        assert_eq!(
            matches_url(&listed, "https://github.com/acme/app.git"),
            Match::Exact(0)
        );
        assert_eq!(matches_url(&listed, "not a url"), Match::None);
    }
}
