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

/// Changed, staged and untracked (not ignored) paths.
pub fn dirty(root: &Path) -> Result<Vec<String>> {
    let out = git(root, &["status", "--porcelain", "--untracked-files=all"])?;
    Ok(out
        .lines()
        .filter(|l| l.len() > 3)
        .map(|l| {
            let p = &l[3..];
            p.rsplit(" -> ").next().unwrap_or(p).trim_matches('"').to_string()
        })
        .collect())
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
