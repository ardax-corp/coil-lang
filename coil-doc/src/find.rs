//! Finding items by name (`coil doc show`) and by words (`coil doc search`).

use crate::markup;
use crate::model::{DocSet, Item};

/// Every name an item answers to, with its id and label.
struct Entry {
    id: String,
    label: String,
    kind: String,
    summary: String,
    names: Vec<String>,
}

fn display(it: &Item) -> String {
    if it.kind == "macro" { format!("{}!", it.name) } else { it.name.clone() }
}

fn entries(set: &DocSet) -> Vec<Entry> {
    let mut out = Vec::new();
    for lib in &set.libraries {
        for m in &lib.modules {
            if m.has_page {
                out.push(Entry {
                    id: format!("{}/{}", lib.key, m.path),
                    label: m.path.clone(),
                    kind: "module".into(),
                    summary: m.description.clone().unwrap_or_else(|| markup::plain(&m.docs.summary)),
                    names: vec![m.path.clone(), format!("{}::{}", lib.key, m.path)],
                });
            }
            for it in &m.items {
                let mut names = vec![format!("{}::{}", m.path, it.name), format!("{}::{}", m.path, display(it)), display(it), it.name.clone()];
                names.dedup();
                let label = if m.auto { display(it) } else { format!("{}::{}", m.path, display(it)) };
                out.push(Entry {
                    id: it.id.clone(),
                    label: label.clone(),
                    kind: it.kind.clone(),
                    summary: markup::plain(&markup::first_sentence(&it.docs.summary)),
                    names,
                });
                for mem in &it.members {
                    let names = vec![
                        format!("{}::{}::{}", m.path, it.name, mem.name),
                        format!("{}::{}.{}", m.path, it.name, mem.name),
                        format!("{}::{}", it.name, mem.name),
                        format!("{}.{}", it.name, mem.name),
                        mem.name.clone(),
                    ];
                    out.push(Entry {
                        id: mem.id.clone(),
                        label: format!("{label}::{}", mem.name),
                        kind: mem.kind.clone(),
                        summary: markup::plain(&markup::first_sentence(&mem.docs.summary)),
                        names,
                    });
                }
            }
        }
    }
    out
}

/// Ids of what `name` names: an exact qualified match wins; otherwise every
/// item whose short name it is.
pub fn find(set: &DocSet, name: &str) -> Vec<String> {
    let name = name.trim().trim_end_matches("()");
    let all = entries(set);
    // Try the most qualified spelling first: names[0] of each entry.
    for depth in 0..5 {
        let hits: Vec<String> = all.iter().filter(|e| e.names.get(depth).is_some_and(|n| n == name)).map(|e| e.id.clone()).collect();
        if !hits.is_empty() {
            let mut hits = hits;
            hits.dedup();
            return hits;
        }
    }
    Vec::new()
}

/// An item's label (`io::fs::File::read`).
pub fn label(set: &DocSet, id: &str) -> String {
    entries(set).into_iter().find(|e| e.id == id).map(|e| e.label).unwrap_or_else(|| id.to_owned())
}

/// One search result.
pub struct Hit {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub summary: String,
}

/// Items whose name or summary contains every word of `query`, best first.
pub fn search(set: &DocSet, query: &str, limit: usize) -> Vec<Hit> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, Entry)> = Vec::new();
    for e in entries(set) {
        let label = e.label.to_lowercase();
        let last = label.rsplit("::").next().unwrap_or(&label).to_owned();
        let summary = e.summary.to_lowercase();
        let mut score = 0;
        let mut ok = true;
        for w in &words {
            score += if last == *w {
                0
            } else if last.starts_with(w.as_str()) {
                1
            } else if label.contains(w.as_str()) {
                2
            } else if summary.contains(w.as_str()) {
                4
            } else {
                ok = false;
                break;
            };
        }
        if ok {
            scored.push((score, e));
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.label.len().cmp(&b.1.label.len())).then(a.1.label.cmp(&b.1.label)));
    scored.into_iter().take(limit).map(|(_, e)| Hit { id: e.id, label: e.label, kind: e.kind, summary: e.summary }).collect()
}
