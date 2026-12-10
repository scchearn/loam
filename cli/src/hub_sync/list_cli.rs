//! `loam hub list [--json] [--verbose]`: the hubs this machine syncs, read
//! from the registry. One file read, no network, no write. Paths are
//! restricted tags unless `--verbose`, like the other hub lists.

use super::cli::Redactor;
use super::registry::Registry;
use crate::json::Value;

pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let (mut json, mut verbose) = (false, false);
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--verbose" => verbose = true,
            _ => {
                eprintln!(
                    "loam hub list: unknown argument; usage: loam hub list [--json] [--verbose]"
                );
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
    let mut entries: Vec<_> = registry.entries.iter().collect();
    entries.sort_by(|a, b| a.collection.cmp(&b.collection));
    let mut red = Redactor::new(verbose);
    let rows: Vec<_> = entries
        .iter()
        .map(|e| (e, red.hide(&format!("path:{}", e.path), &e.path)))
        .collect();
    if json {
        let s = |v: &str| Value::String(v.to_owned());
        let items = rows
            .iter()
            .map(|(e, path)| {
                Value::Object(vec![
                    ("collection".to_owned(), s(&e.collection)),
                    ("tier".to_owned(), s(e.tier.name())),
                    ("state".to_owned(), s(e.state.name())),
                    (
                        "sources".to_owned(),
                        Value::Array(e.sources.iter().map(|v| s(v)).collect()),
                    ),
                    ("path".to_owned(), s(path)),
                ])
            })
            .collect();
        println!(
            "{}",
            Value::Object(vec![("hubs".to_owned(), Value::Array(items))]).to_json()
        );
        return 0;
    }
    if rows.is_empty() {
        println!("no hubs; add a source under hub.sources, then run hub sync");
    }
    for (e, path) in &rows {
        println!(
            "{} {} {} from {} at {}",
            e.collection,
            e.tier.name(),
            e.state.name(),
            e.sources.join(","),
            path
        );
    }
    0
}
