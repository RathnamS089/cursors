//! Git: one worktree and branch per fix, kept outside the person's repo in ~/.halo/worktrees,
//! plus full dirty-workspace sync (tracked, staged, untracked, deleted), shadow verification
//! worktrees with shared `CARGO_TARGET_DIR`, hidden git ref checkpoints, and stale worktree GC.

use crate::util::{find_on_path, fnv1a_hex, hide_console, now_ms, state_dir, sub_dir};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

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
    git(wt, &["add", "-A"])?;
    let _ = git(wt, &["rm", "-rf", "--cached", "--ignore-unmatch", "-q", ".halo"]);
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

// ---------------------------------------------------------------- Dirty workspace sync

/// Exact live workspace delta relative to `HEAD`, covering modified, staged, untracked, and deleted files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtyWorkspace {
    pub modified_or_added: Vec<String>,
    pub deleted: Vec<String>,
}

impl DirtyWorkspace {
    pub fn is_empty(&self) -> bool {
        self.modified_or_added.is_empty() && self.deleted.is_empty()
    }
}

fn should_skip_sync_path(rel: &str) -> bool {
    let r = rel.trim();
    r.is_empty()
        || r.starts_with(".halo/")
        || r == ".halo"
        || r.starts_with("target/")
        || r == "target"
        || r.starts_with(".git/")
        || r.contains("..")
}

/// Inspect all dirty files in `repo` (modified, staged, untracked, renamed, and deleted)
/// using `git status --porcelain=v1 -z --untracked-files=all`.
pub fn inspect_dirty_workspace(repo: &Path) -> DirtyWorkspace {
    let mut dirty = DirtyWorkspace::default();
    let Ok(out) = git_cmd()
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .current_dir(repo)
        .output()
    else {
        return dirty;
    };
    if !out.status.success() {
        return dirty;
    }
    let parts: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < parts.len() {
        let entry = parts[i];
        i += 1;
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let path = String::from_utf8_lossy(&entry[3..]).to_string();
        // In `-z` porcelain v1, renames/copies (`R`/`C` in X or Y) emit a second NUL-terminated original path.
        let orig_path = if x == 'R' || y == 'R' || x == 'C' || y == 'C' {
            let p = parts.get(i).map(|b| String::from_utf8_lossy(b).to_string());
            if p.is_some() {
                i += 1;
            }
            p
        } else {
            None
        };
        if let Some(orig) = orig_path {
            if (x == 'R' || y == 'R') && !should_skip_sync_path(&orig) && !dirty.deleted.contains(&orig) {
                dirty.deleted.push(orig);
            }
        }
        if should_skip_sync_path(&path) {
            continue;
        }
        let full = repo.join(&path);
        if x == 'D' || y == 'D' || !full.exists() {
            if !dirty.deleted.contains(&path) {
                dirty.deleted.push(path);
            }
        } else if full.is_file() {
            if !dirty.modified_or_added.contains(&path) {
                dirty.modified_or_added.push(path);
            }
        }
    }
    dirty
}

/// Apply `dirty` (modified, staged, untracked, and deleted files) from `repo` into `wt`,
/// then commit the synced live state as the worktree's clean base commit.
pub fn sync_dirty_workspace(repo: &Path, wt: &Path, dirty: &DirtyWorkspace) -> Result<Option<String>, String> {
    if dirty.is_empty() {
        return Ok(None);
    }
    for rel in &dirty.deleted {
        let dst = wt.join(rel);
        if dst.is_file() || dst.is_symlink() {
            let _ = std::fs::remove_file(&dst);
        } else if dst.is_dir() {
            let _ = std::fs::remove_dir_all(&dst);
        }
    }
    for rel in &dirty.modified_or_added {
        let src = repo.join(rel);
        let dst = wt.join(rel);
        if src.is_file() {
            if let Some(par) = dst.parent() {
                let _ = std::fs::create_dir_all(par);
            }
            std::fs::copy(&src, &dst).map_err(|e| format!("sync copy {rel}: {e}"))?;
        }
    }
    commit_all(wt, "Halo Base", "base", "Sync live workspace")
}

// ---------------------------------------------------------------- Hidden git ref checkpoints

fn git_with_index(cwd: &Path, index_file: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_cmd()
        .args(args)
        .env("GIT_INDEX_FILE", index_file)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Compute a content-addressed git tree OID of the live working tree (tracked + untracked,
/// excluding `.halo/`) using a throwaway `GIT_INDEX_FILE` — never touching `.git/index` or `HEAD`.
pub fn workspace_tree_oid(repo: &Path) -> Result<String, String> {
    let tmp_idx = std::env::temp_dir().join(format!(
        "halo-idx-{}-{}-{}.idx",
        std::process::id(),
        now_ms(),
        fnv1a_hex(repo.to_string_lossy().as_bytes())
    ));
    let _ = std::fs::remove_file(&tmp_idx);
    let res = (|| {
        git_with_index(repo, &tmp_idx, &["read-tree", "HEAD"])?;
        git_with_index(repo, &tmp_idx, &["add", "-A"])?;
        let _ = git_with_index(repo, &tmp_idx, &["rm", "-rf", "--cached", "--ignore-unmatch", "-q", ".halo"]);
        git_with_index(repo, &tmp_idx, &["write-tree"])
    })();
    let _ = std::fs::remove_file(&tmp_idx);
    res
}

/// Write a hidden git checkpoint commit at `refs/halo/checkpoints/<run_id>/<stage>` capturing
/// the exact live workspace without mutating `HEAD`, branches, stash, or `.git/index`.
pub fn create_checkpoint(repo: &Path, run_id: &str, stage: &str) -> Result<(String, String), String> {
    let head = git(repo, &["rev-parse", "HEAD"])?;
    let tree = workspace_tree_oid(repo)?;
    let msg = format!("halo checkpoint {run_id}/{stage}");
    let commit_out = git_cmd()
        .args([
            "-c",
            "user.name=Halo Checkpoint",
            "-c",
            "user.email=checkpoint@halo.local",
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            &msg,
        ])
        .current_dir(repo)
        .output()
        .map_err(|e| format!("git commit-tree: {e}"))?;
    if !commit_out.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&commit_out.stderr).trim()
        ));
    }
    let oid = String::from_utf8_lossy(&commit_out.stdout).trim().to_string();
    let safe_run: String = run_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let safe_stage: String = stage
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let ref_name = format!("refs/halo/checkpoints/{safe_run}/{safe_stage}");
    git(repo, &["update-ref", &ref_name, &oid])?;
    Ok((ref_name, oid))
}

/// Restore tracked/checkpointed files from a hidden checkpoint commit into `repo`'s working tree
/// without moving `HEAD` or mutating the user's git index.
pub fn restore_checkpoint(repo: &Path, ref_or_oid: &str) -> Result<(), String> {
    let files = git(repo, &["ls-tree", "-r", "--name-only", ref_or_oid])?;
    for rel in files.lines().filter(|l| !l.trim().is_empty() && !should_skip_sync_path(l)) {
        let blob = git_cmd()
            .args(["show", &format!("{ref_or_oid}:{rel}")])
            .current_dir(repo)
            .output()
            .map_err(|e| format!("git show: {e}"))?;
        if blob.status.success() {
            let dst = repo.join(rel);
            if let Some(par) = dst.parent() {
                let _ = std::fs::create_dir_all(par);
            }
            std::fs::write(&dst, &blob.stdout).map_err(|e| format!("restore {rel}: {e}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- Shadow verification worktree & GC

fn repo_hash(repo: &Path) -> String {
    let canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    fnv1a_hex(canon.to_string_lossy().as_bytes())
}

/// Shared incremental Cargo target directory for shadow verification of `repo`.
/// Keeps `cargo test` fast across runs AND prevents blocking the user's IDE `rust-analyzer`.
pub fn shared_cargo_target_dir(repo: &Path) -> PathBuf {
    let d = sub_dir("cargo-target").join(repo_hash(repo));
    let _ = std::fs::create_dir_all(&d);
    d
}

fn verify_locks() -> &'static Mutex<HashMap<String, Arc<Mutex<()>>>> {
    static L: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

fn verify_lock_for(repo: &Path) -> Arc<Mutex<()>> {
    let key = repo_hash(repo);
    let mut map = verify_locks().lock().unwrap();
    map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

fn is_temp_repo(repo: &Path) -> bool {
    let tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let r = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    r.starts_with(&tmp)
}

/// Run `f(shadow_wt)` inside an isolated shadow verification worktree (`wt-verify`) synced to
/// `repo`'s exact live dirty state (`base_commit` + `dirty`). The live `repo` working tree is
/// NEVER touched during verification!
pub fn with_shadow_worktree<T, F>(
    repo: &Path,
    base_commit: &str,
    dirty: &DirtyWorkspace,
    f: F,
) -> Result<T, String>
where
    F: FnOnce(&Path) -> T,
{
    let lock = verify_lock_for(repo);
    let _guard = lock.lock().unwrap();

    let hash = repo_hash(repo);
    let pooled = !is_temp_repo(repo);
    let wt = if pooled {
        sub_dir("worktrees").join(format!("wt-verify-{hash}"))
    } else {
        sub_dir("worktrees").join(format!("wt-verify-{hash}-{}-{}", std::process::id(), now_ms()))
    };

    let wt_str = wt.to_string_lossy().to_string();
    let ready = if wt.join(".git").exists() {
        git(&wt, &["reset", "-q", "--hard", base_commit]).is_ok()
            && git(&wt, &["clean", "-qfd"]).is_ok()
    } else {
        false
    };

    if !ready {
        if wt.exists() {
            let _ = git(repo, &["worktree", "remove", "--force", &wt_str]);
            let _ = std::fs::remove_dir_all(&wt);
            let _ = git(repo, &["worktree", "prune"]);
        }
        let _ = std::fs::create_dir_all(state_dir().join("worktrees"));
        git(repo, &["worktree", "add", "--detach", "-q", &wt_str, base_commit])?;
    }

    // Sync exact live dirty state (modified, staged, untracked, deleted) into shadow worktree.
    let sync_res = sync_dirty_workspace(repo, &wt, dirty);
    if let Err(e) = sync_res {
        if !pooled {
            let _ = git(repo, &["worktree", "remove", "--force", &wt_str]);
            let _ = std::fs::remove_dir_all(&wt);
            let _ = git(repo, &["worktree", "prune"]);
        }
        return Err(e);
    }

    let result = f(&wt);

    // Clean up shadow worktree immediately after verification.
    if pooled {
        let _ = git(&wt, &["reset", "-q", "--hard", base_commit]);
        let _ = git(&wt, &["clean", "-qfd"]);
    } else {
        let _ = git(repo, &["worktree", "remove", "--force", &wt_str]);
        let _ = std::fs::remove_dir_all(&wt);
        let _ = git(repo, &["worktree", "prune"]);
    }
    Ok(result)
}

/// Remove stale orphaned Halo worktree directories older than 30 minutes (runs once per process).
pub fn gc_stale_worktrees_once() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let dir = state_dir().join("worktrees");
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let cutoff = Duration::from_secs(30 * 60);
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            // Leave pooled `wt-verify-*` directories alone; clean orphaned per-run `*-sw*` dirs.
            if name.starts_with("wt-verify-") || !name.contains("-sw") {
                continue;
            }
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|age| age > cutoff)
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("halo-git-{tag}-{}-{}", std::process::id(), now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]).unwrap();
        std::fs::write(dir.join("keep.txt"), "line1\nline2\n").unwrap();
        std::fs::write(dir.join("delete_me.txt"), "bye\n").unwrap();
        git(&dir, &["add", "-A"]).unwrap();
        git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]).unwrap();
        dir
    }

    #[test]
    fn dirty_sync_handles_modified_untracked_and_deleted_files() {
        let repo = init_temp_repo("dirty-sync");
        let base = git(&repo, &["rev-parse", "HEAD"]).unwrap();

        // Create all 3 dirty states in live repo: modified tracked, untracked new, deleted tracked.
        std::fs::write(repo.join("keep.txt"), "line1\nline2-dirty\n").unwrap();
        std::fs::write(repo.join("brand_new.txt"), "hello untracked\n").unwrap();
        std::fs::remove_file(repo.join("delete_me.txt")).unwrap();

        let dirty = inspect_dirty_workspace(&repo);
        assert!(dirty.modified_or_added.contains(&"keep.txt".to_string()), "{dirty:?}");
        assert!(dirty.modified_or_added.contains(&"brand_new.txt".to_string()), "{dirty:?}");
        assert!(dirty.deleted.contains(&"delete_me.txt".to_string()), "{dirty:?}");

        let ok = with_shadow_worktree(&repo, &base, &dirty, |wt| {
            let keep = std::fs::read_to_string(wt.join("keep.txt")).unwrap();
            let brand_new = std::fs::read_to_string(wt.join("brand_new.txt")).unwrap();
            let deleted_exists = wt.join("delete_me.txt").exists();
            // Mutate shadow worktree to prove live repo stays untouched!
            std::fs::write(wt.join("keep.txt"), "SHADOW MUTATION ONLY\n").unwrap();
            (keep, brand_new, deleted_exists)
        })
        .unwrap();

        assert_eq!(ok.0, "line1\nline2-dirty\n");
        assert_eq!(ok.1, "hello untracked\n");
        assert!(!ok.2, "deleted file must be removed in shadow worktree");
        // Live repo was NEVER mutated by shadow worktree mutation!
        assert_eq!(std::fs::read_to_string(repo.join("keep.txt")).unwrap(), "line1\nline2-dirty\n");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn hidden_checkpoint_captures_and_restores_without_touching_head() {
        let repo = init_temp_repo("checkpoint");
        let head_before = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        // Simulate real Halo state where .halo/ is ignored via both .halo/.gitignore and .git/info/exclude.
        std::fs::create_dir_all(repo.join(".halo")).unwrap();
        std::fs::write(repo.join(".halo/.gitignore"), "*\n").unwrap();
        std::fs::write(repo.join(".halo/ledger.wal"), "{}\n").unwrap();
        let _ = std::fs::write(repo.join(".git/info/exclude"), ".halo/\n");
        std::fs::write(repo.join("keep.txt"), "live-unsaved-edit\n").unwrap();

        let (ref_name, oid) = create_checkpoint(&repo, "run-42", "before").unwrap();
        assert_eq!(ref_name, "refs/halo/checkpoints/run-42/before");
        assert_ne!(oid, head_before);
        // Checkpoint tree must never contain `.halo/`.
        let cp_files = git(&repo, &["ls-tree", "-r", "--name-only", &ref_name]).unwrap();
        assert!(!cp_files.contains(".halo"), "checkpoint must exclude .halo/: {cp_files}");
        // HEAD and real index must remain completely untouched.
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), head_before);
        assert!(git(&repo, &["diff", "--cached", "--name-only"]).unwrap().is_empty());

        // Overwrite live file and verify exact restore from hidden checkpoint.
        std::fs::write(repo.join("keep.txt"), "broken-change\n").unwrap();
        restore_checkpoint(&repo, &ref_name).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("keep.txt")).unwrap(), "live-unsaved-edit\n");

        let _ = std::fs::remove_dir_all(&repo);
    }
}
