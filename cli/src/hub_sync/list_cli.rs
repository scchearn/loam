//! `loam hub list [--local] [--json] [--verbose]`. By default it asks each
//! configured source's forge for every repo it can read and marks each one
//! hub or not (by the source's match rule), with its collection when synced
//! here; forge reads only, nothing written. `--local` lists the hubs this
//! machine syncs from the registry alone (no network). Repo URLs and paths
//! are restricted tags unless `--verbose`.

use super::cli::Redactor;
use super::registry::Registry;
use crate::json::Value;

struct Row {
    collection: String,
    tier: String,
    state: String,
    from: String,
    path: String,
}

pub fn run(args: impl Iterator<Item = String>) -> i32 {
    let (mut json, mut verbose, mut local) = (false, false, false);
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--verbose" => verbose = true,
            "--local" => local = true,
            _ => {
                eprintln!("loam hub list: unknown argument; usage: loam hub list [--local] [--json] [--verbose]");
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
    if local {
        list_local(&registry, json, verbose)
    } else {
        list_repos(&registry, json, verbose)
    }
}

/// `--local`: the hubs this machine syncs, from the registry alone.
fn list_local(registry: &Registry, json: bool, verbose: bool) -> i32 {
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
        println!(
            "{}",
            Value::Object(vec![("hubs".to_owned(), Value::Array(items))]).to_json()
        );
        return 0;
    }
    if rows.is_empty() {
        println!("no hubs synced here; run hub sync");
    }
    for r in &rows {
        println!(
            "{} {} {} from {} at {}",
            r.collection, r.tier, r.state, r.from, r.path
        );
    }
    0
}

/// The default: every repo each configured source can read, marked hub or not
/// (by the source's match rule), with its collection when synced here.
/// Forge reads only; nothing is written.
fn list_repos(registry: &Registry, json: bool, verbose: bool) -> i32 {
    use super::config::{self, Match, Role};
    use super::forge::{self, MarkerCache, ProcessRunner};
    let sources = match config::load() {
        Ok(c) => c.sources,
        Err(e) => {
            eprintln!("loam hub list: {e}");
            return 1;
        }
    };
    let mut red = Redactor::new(verbose);
    let mut rows = Vec::new();
    let mut unavailable = Vec::new();
    for source in sources.iter().filter(|s| s.role == Role::Ours) {
        let _progress = Progress::start(&source.id);
        let mut cache = MarkerCache::new();
        let all = forge::list(
            &ProcessRunner,
            &config::Source {
                match_rule: Match::None,
                ..source.clone()
            },
            &mut cache,
        );
        let hubs = forge::list(&ProcessRunner, source, &mut cache);
        let (Ok(all), Ok(hubs)) = (all, hubs) else {
            unavailable.push(source.id.clone());
            continue;
        };
        for repo in &all.repos {
            let is_hub = hubs
                .repos
                .iter()
                .any(|h| h.forge_repo_id == repo.forge_repo_id);
            let collection = registry
                .entries
                .iter()
                .find(|e| e.forge_repo_id == repo.forge_repo_id)
                .map_or("", |e| e.collection.as_str());
            let url = red.hide(&format!("repo:{}", repo.clone_url), &repo.clone_url);
            let kind = if is_hub { "hub" } else { "not_a_hub" };
            rows.push((url, kind, collection.to_owned(), source.id.clone()));
        }
        for repo in &all.empty {
            let url = red.hide(&format!("repo:{}", repo.clone_url), &repo.clone_url);
            rows.push((url, "empty", String::new(), source.id.clone()));
        }
    }
    rows.sort();
    rows.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    if json {
        let s = |v: &str| Value::String(v.to_owned());
        let items = rows
            .iter()
            .map(|(url, hub, col, src)| {
                Value::Object(vec![
                    ("repo".to_owned(), s(url)),
                    ("hub".to_owned(), Value::Bool(*hub == "hub")),
                    ("kind".to_owned(), s(hub)),
                    ("collection".to_owned(), s(col)),
                    ("source".to_owned(), s(src)),
                ])
            })
            .collect();
        let notes = unavailable.iter().map(|n| s(n)).collect();
        let doc = Value::Object(vec![
            ("repos".to_owned(), Value::Array(items)),
            ("unavailable".to_owned(), Value::Array(notes)),
        ]);
        println!("{}", doc.to_json());
        return 0;
    }
    for (url, hub, col, src) in &rows {
        let mark = match (*hub, col.is_empty()) {
            ("hub", false) => format!("hub {col}"),
            ("hub", true) => "hub, not synced".to_owned(),
            ("empty", _) => "empty (no default branch)".to_owned(),
            _ => "not a hub".to_owned(),
        };
        println!("{url}  {mark}  (source {src})");
    }
    for id in &unavailable {
        println!("source {id}: unavailable; its repos are not listed");
    }
    0
}

/// A stderr "reading <source>… Ns" ticker while a source is listed, only on a
/// terminal; cleared when dropped. The forge listing has no per-repo hook.
struct Progress {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Progress {
    fn start(source: &str) -> Progress {
        use std::io::{IsTerminal, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        if !std::io::stderr().is_terminal() {
            return Progress { stop, handle: None };
        }
        let (flag, source) = (stop.clone(), source.to_owned());
        let handle = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            while !flag.load(Ordering::Relaxed) {
                let mut err = std::io::stderr();
                let _ = write!(
                    err,
                    "\rreading source {source} (checking each repo for a hub marker)… {}s",
                    started.elapsed().as_secs()
                );
                let _ = err.flush();
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            let _ = write!(std::io::stderr(), "\r\x1b[2K");
        });
        Progress {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
