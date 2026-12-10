//! `loam hub list [--remote] [--json] [--verbose]`: the hubs this machine
//! syncs, read from the registry (one file read, no network, no write).
//! `--remote` adds the hubs the configured sources can see that are not
//! synced here yet, from a `hub sync --dry-run` (forge listing, no write).
//! Paths and repo names are restricted tags unless `--verbose`.

use super::cli::{self, Deps, Redactor};
use super::registry::{self, Registry};
use crate::json::Value;

struct Row {
    collection: String,
    tier: String,
    state: String,
    from: String,
    path: String,
}

pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let (mut json, mut verbose, mut remote) = (false, false, false);
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--verbose" => verbose = true,
            "--remote" => remote = true,
            _ => {
                eprintln!("loam hub list: unknown argument; usage: loam hub list [--remote] [--json] [--verbose]");
                return 1;
            }
        }
    }
    let registry = match Registry::default_path().and_then(|path| Registry::load(&path)) {
        Ok(registry) => registry,
        Err(error) => {
            eprintln!("loam hub list: {error}");
            return 1;
        }
    };
    let mut red = Redactor::new(verbose);
    let mut rows: Vec<Row> = registry
        .entries
        .iter()
        .map(|e| Row {
            collection: e.collection.clone(),
            tier: e.tier.name().to_owned(),
            state: e.state.name().to_owned(),
            from: e.sources.join(","),
            path: red.hide(&format!("path:{}", e.path), &e.path),
        })
        .collect();
    let mut notes = Vec::new();
    if remote {
        match remote_hubs(verbose) {
            Ok((found, unavailable)) => {
                notes = unavailable;
                for (collection, tier, status, hub) in found {
                    if rows.iter().all(|r| r.collection != collection) {
                        rows.push(Row {
                            collection,
                            tier,
                            state: format!("not synced ({status})"),
                            from: hub,
                            path: String::new(),
                        });
                    }
                }
            }
            Err(why) => {
                eprintln!("loam hub list: --remote: {why}");
                return 2;
            }
        }
    }
    rows.sort_by(|a, b| a.collection.cmp(&b.collection));
    if json {
        let s = |v: &str| Value::String(v.to_owned());
        let items = rows
            .iter()
            .map(|r| {
                Value::Object(vec![
                    ("collection".to_owned(), s(&r.collection)),
                    ("tier".to_owned(), s(&r.tier)),
                    ("state".to_owned(), s(&r.state)),
                    ("from".to_owned(), s(&r.from)),
                    ("path".to_owned(), s(&r.path)),
                ])
            })
            .collect();
        let notes = notes.iter().map(|n| s(n)).collect();
        let doc = Value::Object(vec![
            ("hubs".to_owned(), Value::Array(items)),
            ("unavailable".to_owned(), Value::Array(notes)),
        ]);
        println!("{}", doc.to_json());
        return 0;
    }
    if rows.is_empty() {
        println!("no hubs; add a source under hub.sources, then run hub sync");
    }
    for r in &rows {
        let at = if r.path.is_empty() {
            String::new()
        } else {
            format!(" at {}", r.path)
        };
        println!(
            "{} {} {} from {}{at}",
            r.collection, r.tier, r.state, r.from
        );
    }
    for note in &notes {
        println!("source {note}: unavailable; its hubs are not listed");
    }
    0
}

/// `(collection, tier, status, hub)` for every hub a dry-run sync lists, and
/// the sources it could not read.
type Remote = (Vec<(String, String, String, String)>, Vec<String>);

fn remote_hubs(verbose: bool) -> Result<Remote, String> {
    let hubs = registry::hubs_dir().map_err(|e| e.to_string())?;
    let deps = Deps {
        forge: &super::forge::ProcessRunner,
        qmd: &super::index::ProcessQmd::new(&hubs),
        git: super::engine::GitPolicy::production(),
    };
    let args = cli::Args {
        dry_run: true,
        json: true,
        verbose,
        ..cli::Args::default()
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = cli::execute(&deps, &args, &mut out, &mut err);
    let text = String::from_utf8_lossy(&out);
    let doc = crate::json::parse(text.trim()).map_err(|_| {
        format!(
            "hub sync --dry-run exited {code}: {}",
            String::from_utf8_lossy(&err).trim()
        )
    })?;
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let found = doc
        .get("hubs")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .map(|h| {
            (
                field(h, "collection"),
                field(h, "tier"),
                field(h, "status"),
                field(h, "hub"),
            )
        })
        .collect();
    let unavailable = doc
        .get("sources")
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter(|s| field(s, "status") == "unavailable")
        .map(|s| field(s, "source"))
        .collect();
    Ok((found, unavailable))
}
