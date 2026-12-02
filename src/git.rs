//! Git plumbing. Every command runs from the git root, so repo-relative
//! pathspecs (the `excluded` list) mean what they say.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub fn git(root: &Path, args: &[&str]) -> Result<String> {
    git_env(root, args, &[])
}

fn git_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

pub fn root(cwd: &Path) -> Result<PathBuf> {
    let out = Command::new("git").current_dir(cwd).args(["rev-parse", "--show-toplevel"]).output()?;
    if !out.status.success() {
        bail!("not inside a git repository: {}", cwd.display());
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

pub fn head(root: &Path) -> Result<String> {
    git(root, &["rev-parse", "HEAD"]).context("the repository needs at least one commit")
}

/// Changed, staged and untracked (not ignored) paths. An untracked folder is
/// one entry (`target/`), not every file in it: a build folder the repo
/// forgot to ignore would otherwise be thousands of paths.
pub fn dirty(root: &Path) -> Result<Vec<String>> {
    let out = git(root, &["status", "--porcelain", "--untracked-files=normal"])?;
    Ok(out
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let p = &l[3..];
            p.rsplit(" -> ").next().unwrap_or(p).trim_matches('"').to_string()
        })
        .collect())
}

/// The paths in `paths` that git now ignores (tracked files never are).
pub fn ignored(root: &Path, paths: &[String]) -> Result<Vec<String>> {
    use std::io::Write;
    if paths.is_empty() {
        return Ok(vec![]);
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["check-ignore", "--stdin", "-z"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("running git")?;
    let mut input = Vec::new();
    for p in paths {
        input.extend_from_slice(p.as_bytes());
        input.push(0);
    }
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().context("running git")?;
    writer.join().expect("stdin writer").context("writing to git check-ignore")?;
    // 0: some ignored, 1: none ignored, anything else is an error.
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!("git check-ignore: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

pub fn is_ancestor(root: &Path, commit: &str) -> bool {
    Command::new("git")
        .current_dir(root)
        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// A commit holding the tree exactly as it is now, uncommitted and new
/// files included, without touching the branch, the index or the working
/// tree.
pub fn snapshot(root: &Path) -> Result<String> {
    let real_index = PathBuf::from(git(root, &["rev-parse", "--git-path", "index"])?);
    let real_index = if real_index.is_absolute() { real_index } else { root.join(real_index) };
    let tmp = std::env::temp_dir().join(format!("scarn-index-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    if real_index.exists() {
        std::fs::copy(&real_index, &tmp)?;
    }
    let tmp_s = tmp.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", tmp_s.as_str())];
    let result = (|| {
        git_env(root, &["add", "-A"], &env)?;
        let tree = git_env(root, &["write-tree"], &env)?;
        git_env(
            root,
            &["-c", "user.name=scarn", "-c", "user.email=scarn@local", "commit-tree", &tree, "-p", "HEAD", "-m", "scarn-snapshot"],
            &env,
        )
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// `-- . :(exclude)<path>…`
pub fn pathspec(excluded: &[String]) -> Vec<String> {
    let mut v = vec!["--".to_string(), ".".to_string()];
    v.extend(excluded.iter().map(|p| format!(":(exclude){p}")));
    v
}

pub fn diff_stat(root: &Path, from: &str, to: &str, excluded: &[String]) -> Result<String> {
    let mut args = vec!["diff".to_string(), "--stat".to_string(), from.to_string(), to.to_string()];
    args.extend(pathspec(excluded));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git(root, &refs)
}

pub fn worktree_add(root: &Path, path: &Path, commit: &str) -> Result<()> {
    worktree_remove(root, path);
    git(root, &["worktree", "add", "--detach", &path.to_string_lossy(), commit]).map(|_| ())
}

pub fn worktree_remove(root: &Path, path: &Path) {
    let _ = git(root, &["worktree", "remove", "--force", &path.to_string_lossy()]);
    let _ = git(root, &["worktree", "prune"]);
}

/// `path` relative to the git root, if it's inside it.
pub fn relative(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root).ok().map(|p| p.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]).unwrap();
        dir
    }

    #[test]
    fn dirty_lists_an_untracked_folder_once() {
        let dir = repo();
        let build = dir.path().join("target/debug/deps");
        std::fs::create_dir_all(&build).unwrap();
        for i in 0..20 {
            std::fs::write(build.join(format!("f{i}")), "x").unwrap();
        }
        std::fs::write(dir.path().join("notes.md"), "x").unwrap();
        let mut d = dirty(dir.path()).unwrap();
        d.sort();
        assert_eq!(d, ["notes.md", "target/"]);
    }

    #[test]
    fn ignored_names_only_the_ignored_paths() {
        let dir = repo();
        std::fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        let paths: Vec<String> = ["target/", "target/debug/x", "src/main.rs", "notes.md"].map(String::from).into();
        assert_eq!(ignored(dir.path(), &paths).unwrap(), ["target/", "target/debug/x"]);
        assert!(ignored(dir.path(), &["src/main.rs".to_string()]).unwrap().is_empty());
        assert!(ignored(dir.path(), &[]).unwrap().is_empty());
    }
}
