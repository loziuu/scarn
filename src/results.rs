//! What each step returns. The agent's final message is its report and
//! ends with a fenced JSON block in one of these shapes.

use anyhow::{Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Ask {
    pub question: String,
    pub options: Vec<String>,
    pub recommendation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Common {
    pub summary: String,
    pub asks: Vec<Ask>,
    pub escalate: Option<String>,
}

pub trait HasCommon {
    fn common(&self) -> &Common;
    /// Checks beyond the JSON's shape; an error is handled like a block
    /// that doesn't parse.
    fn validate(&self) -> Result<()> {
        Ok(())
    }
}

macro_rules! result {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Debug, Clone, Serialize, Deserialize, Default)]
        #[serde(default)]
        pub struct $name {
            #[serde(flatten)]
            pub common: Common,
            $(pub $field: $ty,)*
        }
        impl HasCommon for $name {
            fn common(&self) -> &Common { &self.common }
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Missing {
    pub what: String,
    pub check: String,
    pub start_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FixOption {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Suite {
    pub name: String,
    pub command: String,
    pub passed: u32,
    pub failed: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Fix {
    pub file: String,
    pub problem: String,
    pub fix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DropNote {
    pub finding: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Check {
    pub criterion: String,
    pub steps: String,
    pub screenshot: String,
    pub ok: bool,
    pub note: String,
}

result!(ProfileResult { profile_path: String });
result!(TriageResult {
    workflow: String,
    evidence: String,
    touches: Vec<String>,
    criteria: Vec<String>,
    kb_queries: Vec<String>,
});
result!(EnvResult { ok: bool, missing: Vec<Missing>, started: Vec<String> });
result!(DesignResult { design_doc: String, decisions: Vec<String>, criteria: Vec<String> });
result!(DiagnoseResult {
    test: String,
    failing_output: String,
    root_cause: String,
    options: Vec<FixOption>,
    recommendation: String,
    same_mistake_elsewhere: Vec<String>,
});
result!(ImplementResult { changed_files: Vec<String> });
result!(TestResult {
    ran: Vec<String>,
    suites: Vec<Suite>,
    code_failures: Vec<String>,
    proof: Vec<crate::state::ProofLine>,
    env_down: Vec<Missing>,
    changed_files: Vec<String>,
});
result!(ReviewResult {
    verdict: String,
    how_ran: String,
    fixes: Vec<Fix>,
    drops: Vec<DropNote>,
    unrelated_files: Vec<String>,
});
result!(FireDrillResult { checks: Vec<Check> });
// The thread's discussion agent: what it proposes to settle. Not a step
// contract; lenient like the rest, and no block means no proposals.
result!(DiscussResult { proposals: Vec<crate::thread::Proposal> });

/// The `generic` contract, for any user step.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GenericResult {
    #[serde(flatten)]
    pub common: Common,
    /// pass | fail
    pub status: String,
    /// For fail: what is wrong, for the step it goes back to.
    pub notes: Vec<String>,
}

impl HasCommon for GenericResult {
    fn common(&self) -> &Common {
        &self.common
    }
    fn validate(&self) -> Result<()> {
        match self.status.trim() {
            "pass" | "fail" => Ok(()),
            // A step that only asks hasn't decided yet.
            _ if !self.common.asks.is_empty() => Ok(()),
            s => bail!("`status` must be `pass` or `fail`, not `{s}`"),
        }
    }
}

/// The last ```json fenced block in the output, or the whole output if it
/// is JSON.
pub fn extract_json(out: &str) -> Option<&str> {
    if let Some(start) = out.rfind("```json") {
        let body = &out[start + 7..];
        // The block closes at a line starting with a fence; JSON strings can't
        // hold a raw newline, so a ``` inside a value never starts a line.
        let end = body.match_indices('\n').map(|(i, _)| i + 1).find(|&i| body[i..].trim_start().starts_with("```")).unwrap_or(body.len());
        return Some(body[..end].trim());
    }
    let t = out.trim();
    if t.starts_with('{') && t.ends_with('}') { Some(t) } else { None }
}

pub fn parse<T: DeserializeOwned>(out: &str) -> Result<T> {
    let Some(json) = extract_json(out) else {
        bail!("the agent's output has no ```json result block");
    };
    serde_json::from_str(json).map_err(|e| anyhow::anyhow!("the result block isn't valid: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_last_json_block() {
        let out = "report\n```json\n{\"summary\":\"old\"}\n```\nmore\n```json\n{\"summary\":\"new\",\"verdict\":\"clean\"}\n```\n";
        let r: ReviewResult = parse(out).unwrap();
        assert_eq!(r.common.summary, "new");
        assert_eq!(r.verdict, "clean");
        assert!(r.fixes.is_empty());
    }

    #[test]
    fn fences_inside_values_dont_close_the_block() {
        let out = "report\n```json\n{\"summary\":\"pipes inside a ``` fence\",\n \"verdict\":\"clean\"}\n```\n";
        let r: ReviewResult = parse(out).unwrap();
        assert_eq!(r.common.summary, "pipes inside a ``` fence");
        assert_eq!(r.verdict, "clean");
    }

    #[test]
    fn missing_fields_default() {
        let r: TriageResult = parse("```json\n{\"workflow\":\"bug\",\"asks\":[{\"question\":\"q?\"}]}\n```").unwrap();
        assert_eq!(r.workflow, "bug");
        assert_eq!(r.common.asks.len(), 1);
        assert!(r.criteria.is_empty());
    }

    #[test]
    fn no_block_is_an_error() {
        assert!(parse::<ReviewResult>("all good, nothing to report").is_err());
    }
}
