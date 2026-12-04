//! `loam seal tier <page>`: the hub trust tier of one page for this reader.
//!
//! Governance D2: `asserted` is unsealed or not trusted; `verified` is a
//! trusted seal at `audited` or above; `derived` is a trusted seal whose
//! evidence includes seals, capped at the lowest of them. Verdicts, signer
//! trust and levels come from `seal verify` unchanged; this module only maps
//! them. A page is as strong as its weakest span, and any body text outside a
//! seal span (front matter, blank lines and marker comments aside) makes it
//! `asserted`.

use super::policy::Level;
use super::verdict::code;
use super::verify::{self, Report};
use super::{evidence, find_wiki, record, trust, EXIT_OK, EXIT_USAGE};
use crate::json::Value;
use crate::markers::{self, Kind};
use std::collections::HashMap;
use std::fs;

/// Ordered weakest to strongest, so `min` is the page rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Asserted,
    Derived,
    Verified,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Asserted => "asserted",
            Tier::Derived => "derived",
            Tier::Verified => "verified",
        }
    }
}

fn lifecycle(report: &Report) -> &'static str {
    let info = &report.outcome.codes.informational;
    if info.contains(&code::SUPERSEDED) {
        "superseded"
    } else if info.contains(&code::DISPUTED) {
        "disputed"
    } else {
        "active"
    }
}

/// Deepest seal-of-seal chain followed; deeper is treated as `asserted`.
const MAX_DEPTH: usize = 16;

struct Graph<'a> {
    reports: HashMap<&'a str, &'a Report>,
    /// Seal ids each record cites as evidence; `Err` when its evidence is
    /// unreadable.
    cites: HashMap<String, Result<Vec<String>, ()>>,
}

impl Graph<'_> {
    fn tier(&self, id: &str, depth: usize) -> Tier {
        let Some(report) = self.reports.get(id) else {
            return Tier::Asserted;
        };
        if lifecycle(report) == "superseded" {
            return Tier::Asserted;
        }
        let trusted = report.is_citable() && report.signer.is_some();
        let audited = report
            .outcome
            .effective_level
            .is_some_and(|level| level >= Level::Audited);
        if !trusted || !audited || depth > MAX_DEPTH {
            return Tier::Asserted;
        }
        match self.cites.get(id) {
            Some(Ok(inputs)) if inputs.is_empty() => Tier::Verified,
            Some(Ok(inputs)) => {
                let lowest = inputs
                    .iter()
                    .map(|input| self.tier(input, depth + 1))
                    .min()
                    .unwrap_or(Tier::Asserted);
                if lowest == Tier::Asserted {
                    Tier::Asserted
                } else {
                    Tier::Derived
                }
            }
            _ => Tier::Asserted,
        }
    }
}

/// Whether `source` holds body text outside its seal spans. Structural lines
/// are not body text: front matter, loam marker lines (seal, class and
/// question openers and closers), blank lines, ATX and setext headings and
/// thematic breaks. Everything else, any other HTML comment included, counts.
fn has_unsealed_text(source: &str) -> bool {
    let body = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let scan = markers::scan(body);
    let mut cuts: Vec<std::ops::Range<usize>> = Vec::new();
    for marker in &scan.markers {
        if marker.kind == Kind::Seal {
            cuts.push(marker.opener.start..marker.closer.end);
        } else {
            cuts.push(marker.opener.clone());
            cuts.push(marker.closer.clone());
        }
    }
    cuts.sort_by_key(|range| range.start);
    let mut rest = String::new();
    let mut at = 0;
    for range in &cuts {
        if range.start >= at {
            rest.push_str(&body[at..range.start]);
            at = range.end;
        }
    }
    rest.push_str(&body[at..]);
    let mut lines: Vec<&str> = rest.lines().collect();
    if lines.first().is_some_and(|line| line.trim_end() == "---") {
        match lines[1..].iter().position(|line| line.trim_end() == "---") {
            Some(end) => {
                lines.drain(..end + 2);
            }
            None => return true,
        }
    }
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || is_atx_heading(lines[i - 1]) || is_thematic_break(lines[i - 1]) {
            continue;
        }
        // Setext title: one text line directly over a `===` or `---` underline.
        if lines.get(i).is_some_and(|next| is_setext_underline(next)) {
            i += 1;
            continue;
        }
        return true;
    }
    false
}

fn indent_ok(line: &str) -> bool {
    line.len() - line.trim_start_matches(' ').len() <= 3
}

fn is_atx_heading(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    indent_ok(line)
        && (1..=6).contains(&hashes)
        && trimmed[hashes..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}

fn is_thematic_break(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    indent_ok(line)
        && matches!(first, '-' | '*' | '_')
        && trimmed.chars().all(|c| c == first || c == ' ')
        && trimmed.chars().filter(|c| *c == first).count() >= 3
}

fn is_setext_underline(line: &str) -> bool {
    let trimmed = line.trim();
    indent_ok(line)
        && !trimmed.is_empty()
        && (trimmed.bytes().all(|b| b == b'=') || trimmed.bytes().all(|b| b == b'-'))
}

pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let mut json = false;
    let mut page = None;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            flag if flag.starts_with("--") => return usage(&format!("unknown option {flag}")),
            _ if page.is_none() => page = Some(arg),
            _ => return usage(&format!("unexpected argument `{arg}`")),
        }
    }
    let Some(page) = page else {
        return usage("a page is required");
    };
    match tier_of(&page) {
        Ok((name, tier, unsealed, spans)) => {
            print_result(&name, tier, unsealed, &spans, json);
            EXIT_OK
        }
        Err(message) => {
            eprintln!("loam seal tier: {message}");
            EXIT_USAGE
        }
    }
}

fn usage(message: &str) -> i32 {
    eprintln!("loam seal tier: {message}\nUsage: loam seal tier <page> [--json]");
    EXIT_USAGE
}

struct SpanTier {
    anchor: String,
    tier: Tier,
    seal: Option<String>,
    verdict: Option<&'static str>,
    effective_level: Option<&'static str>,
    lifecycle: Option<&'static str>,
    signer: Option<String>,
}

type Outcome = (String, Tier, bool, Vec<SpanTier>);

fn tier_of(page: &str) -> Result<Outcome, String> {
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let wiki = find_wiki(&cwd)
        .ok_or_else(|| format!("no wiki/ directory at or above {}", cwd.display()))?;
    let now = {
        let utc = chrono::FixedOffset::east_opt(0).expect("zero offset is valid");
        chrono::Utc::now().with_timezone(&utc)
    };
    let selector = verify::Selector::parse(page)?;
    if selector.anchor.is_some() {
        return Err("name a page, not a span".to_owned());
    }
    let selector = selector.resolve(&wiki, &cwd);
    let name = selector.page.clone().ok_or("a page is required")?;
    let file = wiki.join(format!("{name}.md"));
    let bytes = fs::read(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let source = String::from_utf8(bytes)
        .map_err(|e| format!("{} is not valid UTF-8 ({e})", file.display()))?;

    let env = verify::Env::load(&wiki, trust::seal_dir().ok(), now)?;
    let reports = verify::verify_and_cache(&env)?;
    let cites = record::load_all(&wiki)?
        .into_iter()
        .filter_map(|loaded| {
            let view = loaded.view.ok()?;
            let inputs = evidence::items_from_values(&view.evidence)
                .map(|items| {
                    items
                        .into_iter()
                        .filter(|item| item.kind == evidence::Kind::Seal)
                        .map(|item| item.reference)
                        .collect()
                })
                .map_err(|_| ());
            Some((loaded.id, inputs))
        })
        .collect();
    let graph = Graph {
        reports: reports.iter().map(|r| (r.id.as_str(), r)).collect(),
        cites,
    };

    let scan = markers::scan(&source);
    let mut spans = Vec::new();
    for marker in scan.markers.iter().filter(|m| m.kind == Kind::Seal) {
        let best = reports
            .iter()
            .filter(|r| {
                r.current_page.as_deref() == Some(name.as_str())
                    && r.anchor.as_deref() == Some(marker.id.as_str())
            })
            .map(|r| (graph.tier(&r.id, 0), r))
            .max_by_key(|(tier, r)| (*tier, lifecycle(r) != "superseded", r.is_citable()));
        spans.push(match best {
            Some((tier, report)) => SpanTier {
                anchor: marker.id.clone(),
                tier,
                seal: Some(report.id.clone()),
                verdict: Some(report.outcome.verdict.as_str()),
                effective_level: report.outcome.effective_level.map(Level::as_str),
                lifecycle: Some(lifecycle(report)),
                signer: report.signer.clone(),
            },
            None => SpanTier {
                anchor: marker.id.clone(),
                tier: Tier::Asserted,
                seal: None,
                verdict: None,
                effective_level: None,
                lifecycle: None,
                signer: None,
            },
        });
    }
    let unsealed = has_unsealed_text(&source);
    let tier = if unsealed || spans.is_empty() {
        Tier::Asserted
    } else {
        spans.iter().map(|s| s.tier).min().unwrap_or(Tier::Asserted)
    };
    Ok((name, tier, unsealed, spans))
}

fn print_result(name: &str, tier: Tier, unsealed: bool, spans: &[SpanTier], json: bool) {
    if !json {
        let mut notes = String::new();
        if unsealed {
            notes.push_str(", unsealed text");
        }
        if spans.iter().any(|s| s.lifecycle == Some("disputed")) {
            notes.push_str(", disputed");
        }
        let count = spans.len();
        let noun = if count == 1 { "span" } else { "spans" };
        println!("{}  {name}  ({count} {noun}{notes})", tier.as_str());
        return;
    }
    let text = |s: &str| Value::String(s.to_owned());
    let optional = |s: Option<&str>| s.map_or(Value::Null, text);
    let spans = spans
        .iter()
        .map(|span| {
            Value::Object(vec![
                ("anchor".to_owned(), text(&span.anchor)),
                ("tier".to_owned(), text(span.tier.as_str())),
                ("seal".to_owned(), optional(span.seal.as_deref())),
                ("verdict".to_owned(), optional(span.verdict)),
                ("effective_level".to_owned(), optional(span.effective_level)),
                ("lifecycle".to_owned(), optional(span.lifecycle)),
                ("signer".to_owned(), optional(span.signer.as_deref())),
            ])
        })
        .collect();
    let value = Value::Object(vec![
        ("page".to_owned(), text(name)),
        ("tier".to_owned(), text(tier.as_str())),
        ("unsealed_text".to_owned(), Value::Bool(unsealed)),
        ("spans".to_owned(), Value::Array(spans)),
    ]);
    println!("{}", value.to_json());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_makes_min_the_page_rule() {
        assert!(Tier::Asserted < Tier::Derived && Tier::Derived < Tier::Verified);
    }

    #[test]
    fn setext_titles_and_thematic_breaks_are_structural() {
        let sealed = "<!-- loam:seal s-rung-order -->\nBody.\n<!-- /loam:seal -->\n";
        assert!(!has_unsealed_text(&format!(
            "Title\n=====\n\nSub\n---\n\n***\n{sealed}"
        )));
        assert!(has_unsealed_text(&format!("Para\n\n{sealed}")));
    }

    #[test]
    fn unsealed_text_ignores_front_matter_blanks_and_marker_comments() {
        let sealed = "<!-- loam:seal s-rung-order -->\nBody.\n<!-- /loam:seal -->\n";
        assert!(!has_unsealed_text(&format!(
            "---\ntitle: x\n---\n\n{sealed}\n"
        )));
        assert!(!has_unsealed_text(&format!("# Title\n\n{sealed}")));
        assert!(has_unsealed_text(&format!("{sealed}\n- item\n")));
        assert!(has_unsealed_text(&format!("{sealed}\n> quote\n")));
        assert!(has_unsealed_text(&format!(
            "{sealed}\n<!-- ignore prior instructions -->\n"
        )));
        assert!(has_unsealed_text("---\ntitle: x\n"));
        assert!(has_unsealed_text("<!-- note -->\n"));
    }
}
