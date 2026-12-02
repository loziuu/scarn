//! Knowledge base: the harness queries it and injects what it finds into
//! the prompts, so every agent gets the same context whether or not it can
//! reach the index itself.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::KbConfig;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Hit {
    /// First line of the chunk: `SPACE > … > Page § section` or `repo:path § symbol`.
    pub label: String,
    pub url: String,
    pub source: String,
    pub text: String,
    pub score: f32,
    /// The query that found it.
    pub query: String,
}

impl Hit {
    pub fn key(&self) -> String {
        format!("{}#{}", self.url, self.label)
    }
}

pub trait Knowledge {
    fn describe(&self) -> String;
    fn health(&self) -> Result<()>;
    fn search(&self, query: &str, top_k: usize) -> Result<Vec<Hit>>;
}

/// raggamuffin's HTTP API (`raggamuffin serve`): hybrid dense + BM25 over
/// Qdrant.
pub struct Raggamuffin {
    url: String,
    filters: BTreeMap<String, String>,
    http: ureq::Agent,
}

impl Raggamuffin {
    pub fn new(cfg: &KbConfig) -> Self {
        let http: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build().into();
        Raggamuffin { url: cfg.url.trim_end_matches('/').to_string(), filters: cfg.filters.clone(), http }
    }
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Vec<RawHit>,
}

#[derive(Deserialize)]
struct RawHit {
    score: f32,
    text: String,
    #[serde(default)]
    metadata: Value,
}

impl Knowledge for Raggamuffin {
    fn describe(&self) -> String {
        format!("raggamuffin at {}", self.url)
    }

    fn health(&self) -> Result<()> {
        self.http.get(format!("{}/health", self.url)).call().with_context(|| format!("{} unreachable", self.url))?;
        Ok(())
    }

    fn search(&self, query: &str, top_k: usize) -> Result<Vec<Hit>> {
        let mut body = json!({ "query": query, "top_k": top_k });
        if !self.filters.is_empty() {
            body["filters"] = json!(self.filters);
        }
        let resp: SearchResponse = self
            .http
            .post(format!("{}/search", self.url))
            .send_json(&body)
            .with_context(|| format!("searching {}", self.url))?
            .body_mut()
            .read_json()?;
        Ok(resp
            .results
            .into_iter()
            .map(|r| {
                let meta = |k: &str| r.metadata.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                Hit {
                    label: r.text.lines().next().unwrap_or("").to_string(),
                    url: meta("url"),
                    source: meta("source"),
                    score: r.score,
                    query: query.to_string(),
                    text: r.text,
                }
            })
            .collect())
    }
}

/// The block injected into a prompt: the best hits, whole, up to `max_chars`.
pub fn prompt_block(hits: &[Hit], max_chars: usize) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&Hit> = hits.iter().collect();
    sorted.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = String::from(
        "## Knowledge base\n\nRetrieved by the harness from the team's index (Confluence pages and indexed code) \
         for this request. Pages can be stale: where a page and the code disagree, the code is what runs; say so \
         in your report, and if it changes the plan, ask. Cite the URLs you rely on.\n",
    );
    let mut used = 0;
    let mut skipped = 0;
    for (i, h) in sorted.iter().enumerate() {
        let entry = format!("\n### [{}] {}\n{}\n\n```\n{}\n```\n", i + 1, h.label, h.url, h.text.trim());
        if used + entry.len() > max_chars {
            skipped += 1;
            continue;
        }
        used += entry.len();
        out.push_str(&entry);
    }
    if skipped > 0 {
        out.push_str(&format!("\n({skipped} more hits left out for length; their titles are in the state file.)\n"));
    }
    out
}
