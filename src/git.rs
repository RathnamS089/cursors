//! Git: one worktree and branch per fix, kept outside the person's repo in ~/.halo/worktrees.

use crate::util::{find_on_path, hide_console, state_dir, sub_dir};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_cmd() -> Command {
    let bin = if cfg!(windows) {
        find_on_path("git").unwrap_or_else(|| PathBuf::from("git"))
    } else if Path::new("/usr/bin/git").is_file() {
        PathBuf::from("/usr/bin/git")
    } else {
        find_on_path("git").unwrap_or_else(|| PathBuf::from("git"))
    };
    let mut c = Command::new(bin);
    hide_console(&mut c);
    c
}

pub fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_cmd()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Like `git`, but preserves exact raw stdout (critical for unified diffs so `git apply`
/// never fails with "corrupt patch" from trimmed trailing newlines or blank context lines).
pub fn git_raw(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_cmd()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// The top folder of the repo that holds `path`, if it is a git repo with at least one commit.
pub fn repo_root(path: &Path) -> Result<PathBuf, String> {
    let top = git(path, &["rev-parse", "--show-toplevel"]).map_err(|_| "That folder is not in a git repo.".to_string())?;
    git(Path::new(&top), &["rev-parse", "HEAD"]).map_err(|_| "That repo has no commits yet.".to_string())?;
    Ok(PathBuf::from(top))
}

pub fn current_branch(repo: &Path) -> Result<String, String> {
    git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
}

pub fn worktree_path(repo: &Path, job: &str, agent: &str) -> PathBuf {
    let name = repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into());
    sub_dir("worktrees").join(format!("{name}-{job}-{agent}"))
}

pub fn branch_name(job: &str, agent: &str) -> String {
    format!("halo/{job}-{agent}")
}

/// A new worktree on a new branch from `base` for one agent's fix.
pub fn add_worktree(repo: &Path, wt: &Path, branch: &str, base: &str) -> Result<(), String> {
    let _ = std::fs::create_dir_all(state_dir().join("worktrees"));
    git(repo, &["worktree", "add", "-q", "-b", branch, &wt.to_string_lossy(), base]).map(|_| ())
}

/// Commit everything the agent changed (excluding `.halo/` scratch state). Returns the new commit, or None.
pub fn commit_all(wt: &Path, agent_label: &str, agent: &str, title: &str) -> Result<Option<String>, String> {
    git(wt, &["add", "-A", "--", ".", ":!.halo"])?;
    if git(wt, &["diff", "--cached", "--name-only"])?.is_empty() {
        return Ok(None);
    }
    let name = format!("user.name={agent_label} via Halo");
    let email = format!("user.email={agent}@halo.local");
    git(wt, &["-c", &name, "-c", &email, "commit", "-q", "-m", title])?;
    git(wt, &["rev-parse", "HEAD"]).map(Some)
}

pub fn changed_files(wt: &Path, base_commit: &str) -> Vec<String> {
    git(wt, &["diff", "--name-only", &format!("{base_commit}..HEAD")])
        .map(|s| s.lines().filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

pub fn diff(wt: &Path, base_commit: &str) -> String {
    git_raw(wt, &["diff", "--binary", &format!("{base_commit}..HEAD")]).unwrap_or_default()
}

pub fn shortstat(wt: &Path, base_commit: &str) -> String {
    git(wt, &["diff", "--shortstat", &format!("{base_commit}..HEAD")]).unwrap_or_default()
}

/// Drop anything left uncommitted in a worktree (after a read-only review).
pub fn reset_clean(wt: &Path) {
    let _ = git(wt, &["reset", "-q", "--hard", "HEAD"]);
    let _ = git(wt, &["clean", "-qfd"]);
}

pub fn remove_worktree(repo: &Path, wt: &Path, branch: &str) {
    let _ = git(repo, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
    let _ = git(repo, &["branch", "-D", branch]);
    let _ = git(repo, &["worktree", "prune"]);
}

/// Merge an accepted fix into the branch the person is on. Aborts cleanly on a conflict.
pub fn merge(repo: &Path, branch: &str, base: &str, message: &str) -> Result<(), String> {
    let cur = current_branch(repo)?;
    if cur != base {
        return Err(format!("Your repo is on {cur}, but this fix was made from {base}. Switch back to {base} to accept it."));
    }
    match git(repo, &["merge", "--no-ff", "-m", message, branch]) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = git(repo, &["merge", "--abort"]);
            Err(format!("The fix did not merge cleanly, so nothing changed. {e}"))
        }
    }
}
