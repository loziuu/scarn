//! The harness's own prompts (common, profile, triage, environment, chat,
//! compact, discuss, tools): embedded defaults, overridable per file from
//! `~/.config/scarn/prompts/`. Workflow steps are step files instead
//! (`workflow::defs`).

use std::collections::HashMap;

use anyhow::{Result, anyhow};

use crate::config::config_dir;

const EMBEDDED: &[(&str, &str)] = &[
    ("common.md", include_str!("../prompts/common.md")),
    ("profile.md", include_str!("../prompts/profile.md")),
    ("triage.md", include_str!("../prompts/triage.md")),
    ("environment.md", include_str!("../prompts/environment.md")),
    ("chat.md", include_str!("../prompts/chat.md")),
    ("compact.md", include_str!("../prompts/compact.md")),
    ("discuss.md", include_str!("../prompts/discuss.md")),
    ("tools.md", include_str!("../prompts/tools.md")),
];

pub fn names() -> impl Iterator<Item = &'static str> {
    EMBEDDED.iter().map(|(n, _)| *n)
}

pub fn template(name: &str) -> Result<String> {
    let custom = config_dir().join("prompts").join(name);
    if custom.exists() {
        return Ok(std::fs::read_to_string(custom)?);
    }
    EMBEDDED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, t)| t.to_string())
        .ok_or_else(|| anyhow!("no prompt template {name}"))
}

pub fn embedded(name: &str) -> Option<&'static str> {
    EMBEDDED.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

/// Replaces `{{name}}` in one pass: substituted text is never re-scanned,
/// so retrieved pages can't inject placeholders. Unknown names stay as is.
pub fn render(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find("}}") {
            Some(j) if after[..j].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                let key = &after[..j];
                match vars.get(key) {
                    Some(v) => out.push_str(v),
                    None => {
                        out.push_str("{{");
                        out.push_str(key);
                        out.push_str("}}");
                    }
                }
                rest = &after[j + 2..];
            }
            _ => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pass() {
        let mut v = HashMap::new();
        v.insert("a".to_string(), "{{b}}".to_string());
        v.insert("b".to_string(), "B".to_string());
        assert_eq!(render("x {{a}} {{b}} {{c}} {{ not }}", &v), "x {{b}} B {{c}} {{ not }}");
    }

    #[test]
    fn all_templates_embedded() {
        for n in names() {
            assert!(!template(n).unwrap().is_empty());
        }
    }

    #[test]
    fn every_prompt_file_is_embedded() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("prompts");
        for f in std::fs::read_dir(dir).unwrap() {
            let name = f.unwrap().file_name().to_string_lossy().to_string();
            assert!(names().any(|n| n == name), "prompts/{name} isn't in EMBEDDED");
        }
    }
}
