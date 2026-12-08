//! Knowledge base: the harness queries it and injects what it finds into
//! the prompts, so every agent gets the same context whether or not it can
//! reach the index itself.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{KbConfig, KbKind, KbSource};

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
    /// The configured knowledge base (`[kb.sources.<name>]`) that found it.
    pub kb: String,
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
    pub fn new(url: &str, filters: &BTreeMap<String, String>) -> Self {
        let http: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).build().into();
        Raggamuffin { url: url.trim_end_matches('/').to_string(), filters: filters.clone(), http }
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
                    kb: String::new(),
                }
            })
            .collect())
    }
}

/// The backend a source's `type` names.
fn backend(src: &KbSource) -> Box<dyn Knowledge + Send + Sync> {
    match src.kind {
        KbKind::Raggamuffin => Box::new(Raggamuffin::new(src.url.as_deref().unwrap_or_default(), &src.filters)),
    }
}

struct Source {
    name: String,
    kb: Box<dyn Knowledge + Send + Sync>,
    top_k: Option<usize>,
    min_score: f32,
}

/// Every enabled knowledge base in the config, searched together.
pub struct KnowledgeBases {
    sources: Vec<Source>,
    top_k: usize,
}

/// What a search across the knowledge bases found.
#[derive(Debug, Default)]
pub struct Found {
    /// Best first, each above its source's `min_score`, without duplicates.
    pub hits: Vec<Hit>,
    /// `` `name`: error `` for each source that failed.
    pub failed: Vec<String>,
}

impl KnowledgeBases {
    /// The knowledge bases to use, `None` when `[kb] enabled = false` or no
    /// source is enabled. A project's `[kb]` replaces the global one whole,
    /// so `enabled = false` there turns the knowledge base off for that
    /// project: `scarn kb`, the `kb` tool and injected context alike.
    pub fn from_config(cfg: &KbConfig) -> Option<Self> {
        if cfg.enabled { Self::build(cfg) } else { None }
    }

    fn build(cfg: &KbConfig) -> Option<Self> {
        let sources: Vec<Source> = cfg
            .sources()
            .into_iter()
            .filter(|(_, s)| s.enabled)
            .map(|(name, s)| Source { kb: backend(&s), top_k: s.top_k, min_score: s.min_score.unwrap_or(cfg.min_score), name })
            .collect();
        (!sources.is_empty()).then_some(KnowledgeBases { sources, top_k: cfg.top_k })
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Each source's name, description and health.
    pub fn health(&self) -> Vec<(String, String, Result<()>)> {
        self.sources.iter().map(|s| (s.name.clone(), s.kb.describe(), s.kb.health())).collect()
    }

    /// Runs every query on every source. `top_k` overrides each source's
    /// hits per query. A source that fails isn't asked again for the next
    /// queries.
    pub fn search(&self, queries: &[String], top_k: Option<usize>) -> Found {
        let mut found = Found::default();
        let mut down = vec![false; self.sources.len()];
        for q in queries {
            let mut batch = vec![];
            for (i, s) in self.sources.iter().enumerate() {
                if down[i] {
                    continue;
                }
                match s.kb.search(q, top_k.or(s.top_k).unwrap_or(self.top_k)) {
                    Ok(hits) => batch.extend(hits.into_iter().filter(|h| h.score >= s.min_score).map(|mut h| {
                        h.kb = s.name.clone();
                        h
                    })),
                    Err(e) => {
                        down[i] = true;
                        found.failed.push(format!("`{}`: {e:#}", s.name));
                    }
                }
            }
            batch.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
            for h in batch {
                if !found.hits.iter().any(|f| f.key() == h.key()) {
                    found.hits.push(h);
                }
            }
        }
        found
    }

    #[cfg(test)]
    fn with(sources: Vec<Source>, top_k: usize) -> Self {
        KnowledgeBases { sources, top_k }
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    type Asked = std::sync::Arc<std::sync::Mutex<Vec<usize>>>;

    /// Records the `top_k` of each search it gets.
    struct Fake {
        hits: Vec<(&'static str, f32)>,
        down: bool,
        asked: Asked,
    }

    fn fake(hits: Vec<(&'static str, f32)>, down: bool) -> Box<Fake> {
        Box::new(Fake { hits, down, asked: Asked::default() })
    }

    fn source(name: &str, kb: Box<Fake>, top_k: Option<usize>, min_score: f32) -> Source {
        Source { name: name.into(), kb, top_k, min_score }
    }

    impl Knowledge for Fake {
        fn describe(&self) -> String {
            "fake".into()
        }
        fn health(&self) -> Result<()> {
            if self.down { bail!("down") } else { Ok(()) }
        }
        fn search(&self, query: &str, top_k: usize) -> Result<Vec<Hit>> {
            self.asked.lock().unwrap().push(top_k);
            self.health()?;
            Ok(self
                .hits
                .iter()
                .take(top_k)
                .map(|(url, score)| Hit { label: "L".into(), url: url.to_string(), score: *score, query: query.into(), ..Default::default() })
                .collect())
        }
    }

    #[test]
    fn searches_every_source_and_merges_best_first() {
        let kbs = KnowledgeBases::with(
            vec![
                source("team", fake(vec![("a", 0.5), ("shared", 0.4), ("low", 0.1)], false), None, 0.2),
                source("payments", fake(vec![("b", 0.9), ("shared", 0.3)], false), Some(1), 0.0),
            ],
            6,
        );
        let found = kbs.search(&["q".into(), "q2".into()], None);
        assert!(found.failed.is_empty());
        let got: Vec<(&str, &str)> = found.hits.iter().map(|h| (h.url.as_str(), h.kb.as_str())).collect();
        // "low" is under team's min_score, payments only gives its top hit, "shared" once.
        assert_eq!(got, vec![("b", "payments"), ("a", "team"), ("shared", "team")]);
    }

    #[test]
    fn a_failing_source_is_reported_and_skipped_afterwards() {
        let (up, down) = (fake(vec![("a", 0.5)], false), fake(vec![], true));
        let (up_asked, down_asked) = (up.asked.clone(), down.asked.clone());
        let kbs = KnowledgeBases::with(vec![source("up", up, None, 0.0), source("down", down, None, 0.0)], 3);
        let found = kbs.search(&["q1".into(), "q2".into()], Some(2));
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.failed.len(), 1);
        assert!(found.failed[0].starts_with("`down`"), "{:?}", found.failed);
        assert_eq!(*up_asked.lock().unwrap(), vec![2, 2], "the override wins over the default");
        assert_eq!(*down_asked.lock().unwrap(), vec![2], "not asked again after failing");
    }
}
