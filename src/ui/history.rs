//! The dashboard's step history (`docs/step-history.md`): which runs a
//! pipeline row has, in the order the engine recorded them, and the lines of
//! a run that isn't in memory, read back from the work dir. Pure functions
//! over the state and files, so they're tested without a terminal.

use std::path::Path;

use super::dashboard::{MAX_LINES, shown};
use super::strip_ansi;
use crate::config::ToolCalls;
use crate::state::State;

/// The runs of a row, as indexes into `st.runs`, oldest first.
pub fn runs_of(st: &State, row: &str) -> Vec<usize> {
    st.runs.iter().enumerate().filter(|(_, r)| r.step == row).map(|(i, _)| i).collect()
}

pub fn newest(st: &State, row: &str) -> Option<usize> {
    runs_of(st, row).last().copied()
}

/// The run an agent label belongs to: the newest that lists it (a name is
/// used once per work, but a resumed pass can't hurt to look from the end).
pub fn run_of(st: &State, label: &str) -> Option<usize> {
    st.runs.iter().rposition(|r| r.agents.iter().any(|a| a.name == label))
}

/// The run before (`older`) or after `run` among its row's runs; None at
/// either end.
pub fn step(st: &State, run: usize, older: bool) -> Option<usize> {
    let rs = runs_of(st, &st.runs.get(run)?.step);
    let k = rs.iter().position(|&r| r == run)?;
    if older { k.checked_sub(1).map(|k| rs[k]) } else { rs.get(k + 1).copied() }
}

/// `(k, n)`: the run is the k-th (from 1) of its row's n.
pub fn position(st: &State, run: usize) -> Option<(usize, usize)> {
    let rs = runs_of(st, &st.runs.get(run)?.step);
    Some((rs.iter().position(|&r| r == run)? + 1, rs.len()))
}

/// What a run agent showed live, from its files under the work dir: the
/// Claude stream replayed through the live parser when it was saved, else
/// the report (a text agent's stdout as it streamed), then its stderr. The
/// same `tool_calls` filter, ANSI stripping and line cap as the live pane.
/// None when neither the stream nor the report is there.
pub fn output(dir: &Path, name: &str, tool_calls: ToolCalls) -> Option<Vec<String>> {
    let reports = dir.join("reports");
    let read = |ext: &str| std::fs::read_to_string(reports.join(format!("{name}.{ext}"))).ok();
    let mut lines = match (read("stream.jsonl"), read("md")) {
        (Some(jsonl), _) => crate::agent::replay(&jsonl),
        (None, Some(md)) => md.lines().map(String::from).collect(),
        (None, None) => return None,
    };
    // Live, stderr was interleaved with stdout; on disk that order is lost.
    if let Some(err) = read("stderr.log") {
        lines.extend(err.lines().map(|l| format!("stderr: {l}")));
    }
    let mut lines: Vec<String> = lines.into_iter().filter(|l| shown(tool_calls, l)).map(|l| strip_ansi(&l)).collect();
    if lines.len() > MAX_LINES {
        lines.drain(..lines.len() - MAX_LINES);
    }
    Some(lines)
}

/// The prompt the run agent was given, as written.
pub fn prompt(dir: &Path, name: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(dir.join("prompts").join(format!("{name}.md"))).ok()?;
    Some(text.lines().map(String::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{RunAgent, StepRun};

    fn run(step: &str, pass: u32, names: &[&str]) -> StepRun {
        StepRun { step: step.into(), round: 1, pass, agents: names.iter().map(|n| RunAgent { name: n.to_string(), agent: "fake".into() }).collect() }
    }

    #[test]
    fn runs_of_a_row_step_in_recorded_order() {
        let st = State {
            runs: vec![run("test", 1, &["r1p1-test-area"]), run("review", 1, &["r1p1-review-pass"]), run("test", 1, &["r1p1-test-area-a2"]), run("test", 2, &["r2p2-test-area"])],
            ..Default::default()
        };
        assert_eq!(runs_of(&st, "test"), vec![0, 2, 3]);
        assert_eq!(newest(&st, "test"), Some(3));
        assert_eq!(newest(&st, "design"), None);
        assert_eq!((step(&st, 2, true), step(&st, 2, false)), (Some(0), Some(3)));
        assert_eq!((step(&st, 0, true), step(&st, 3, false)), (None, None), "no further than the ends");
        assert_eq!(position(&st, 2), Some((2, 3)));
        assert_eq!(run_of(&st, "r1p1-review-pass"), Some(1));
        assert_eq!(run_of(&st, "nope"), None);
    }

    #[test]
    fn loads_a_stream_its_stderr_or_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        // What `run_full` saves for a Claude agent: its raw stdout, a line per event.
        let jsonl = [
            r#"{"type":"system","subtype":"init","model":"m","session_id":"s1"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking.\nAt the tests."},{"type":"tool_use","name":"Read","input":{"file_path":"a.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"exit 101"}]}}"#,
            r#"{"type":"rate_limit_event"}"#,
            r#"{"type":"result","is_error":false,"result":"done","num_turns":2}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(reports.join("r1p1-test.stream.jsonl"), &jsonl).unwrap();
        std::fs::write(reports.join("r1p1-test.md"), "done\n").unwrap();
        std::fs::write(reports.join("r1p1-test.stderr.log"), "warn: \x1b[33mx\x1b[0m\n").unwrap();
        // The lines the live pane showed for this stream (parser, then filter).
        let live = ["↳ session started (m)", "Looking.", "At the tests.", "⚙ Read a.rs", "↳ error: exit 101", "■ done after 2 turns", "stderr: warn: x"];
        assert_eq!(output(dir.path(), "r1p1-test", ToolCalls::All).unwrap(), live);
        let errors = output(dir.path(), "r1p1-test", ToolCalls::Errors).unwrap();
        assert_eq!(errors, live.iter().filter(|l| !l.starts_with('⚙')).copied().collect::<Vec<_>>());
        let none = output(dir.path(), "r1p1-test", ToolCalls::None).unwrap();
        assert_eq!(none, ["Looking.", "At the tests.", "■ done after 2 turns", "stderr: warn: x"]);
        // The same filter the live pane applies.
        for tc in [ToolCalls::All, ToolCalls::Errors, ToolCalls::None] {
            let want: Vec<String> = crate::agent::replay(&jsonl).into_iter().chain(["stderr: warn: x".to_string()]).filter(|l| shown(tc, l)).collect();
            assert_eq!(output(dir.path(), "r1p1-test", tc).unwrap(), want);
        }

        std::fs::write(reports.join("r1p1-review.md"), "line one\n\x1b[31mred\x1b[0m\n").unwrap();
        assert_eq!(output(dir.path(), "r1p1-review", ToolCalls::All).unwrap(), vec!["line one", "red"]);
        assert_eq!(output(dir.path(), "r1p1-gone", ToolCalls::All), None);
        assert_eq!(prompt(dir.path(), "r1p1-review"), None);
    }

    #[test]
    fn a_saved_pi_stream_shows_the_lines_it_showed_live() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        let jsonl = [
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-12-11T12:00:00Z","cwd":"/r"}"#,
            r#"{"type":"message_update","message":{"role":"assistant","content":[{"type":"text","text":"Look"}]}}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Looking.\nAt the tests."}],"stopReason":"toolUse"}}"#,
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"ls -la"}}"#,
            r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"bash","result":{"content":[{"type":"text","text":"exit 2"}]},"isError":true}"#,
            r#"{"type":"turn_end","message":{"role":"assistant"}}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}}"#,
            r#"{"type":"turn_end","message":{"role":"assistant"}}"#,
            r#"{"type":"agent_end","messages":[]}"#,
            r#"{"type":"agent_settled","aborted":false}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(reports.join("r1p1-implement.stream.jsonl"), &jsonl).unwrap();
        std::fs::write(reports.join("r1p1-implement.md"), "done\n").unwrap();
        let live = ["↳ session started", "Looking.", "At the tests.", "⚙ bash ls -la", "↳ error: exit 2", "done", "■ done after 2 turns"];
        assert_eq!(output(dir.path(), "r1p1-implement", ToolCalls::All).unwrap(), live);
        assert_eq!(output(dir.path(), "r1p1-implement", ToolCalls::None).unwrap(), ["Looking.", "At the tests.", "done", "■ done after 2 turns"]);
    }

    #[test]
    fn a_long_report_keeps_its_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("reports")).unwrap();
        let text: String = (0..MAX_LINES + 10).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.path().join("reports/r1p1-x.md"), text).unwrap();
        let lines = output(dir.path(), "r1p1-x", ToolCalls::All).unwrap();
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!((lines[0].as_str(), lines.last().unwrap().as_str()), ("line 10", format!("line {}", MAX_LINES + 9).as_str()));
    }
}
