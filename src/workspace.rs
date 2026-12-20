//! Checkpoints use a private index. Never stash or reset the user's index.
use crate::{
    git::{git, git_raw},
    util::{new_id, sub_dir},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

// A glob avoids Git treating an explicitly ignored .halo directory as an error.
const ADD: &[&str] = &["add", "-A", "--", ".", ":!.[h]alo"];
struct Index(PathBuf);
impl Drop for Index {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
impl Index {
    fn run(&self, root: &Path, args: &[&str]) -> Result<String, String> {
        let out = crate::util::hide_console(
            Command::new("git")
                .current_dir(root)
                .env("GIT_INDEX_FILE", &self.0)
                .args(args),
        )
        .output()
        .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().into())
    }
    fn capture(root: &Path) -> Result<(Self, String), String> {
        let index = Self(sub_dir("indexes").join(format!("{}-{}", std::process::id(), new_id())));
        let real = git(root, &["rev-parse", "--git-path", "index"])?;
        std::fs::copy(root.join(real), &index.0).map_err(|e| e.to_string())?;
        index.run(root, ADD)?;
        let tree = index.run(root, &["write-tree"])?;
        Ok((index, tree))
    }
}
pub fn snapshot(root: &Path) -> Result<String, String> {
    let (_, tree) = Index::capture(root)?;
    git(
        root,
        &[
            "-c",
            "user.name=Halo",
            "-c",
            "user.email=halo@localhost",
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "Halo checkpoint",
        ],
    )
}
pub fn apply(root: &Path, base: &str, patch: &Path) -> Result<(), String> {
    static APPLY: Mutex<()> = Mutex::new(());
    let _guard = APPLY.lock().unwrap();
    let (index, tree) = Index::capture(root)?;
    if tree != git(root, &["rev-parse", &format!("{base}^{{tree}}")])?
        || git(root, &["rev-parse", "HEAD"])? != git(root, &["rev-parse", &format!("{base}^")])?
    {
        return Err("Workspace changed during verification".into());
    }
    // --index rechecks the preimage and rejects the entire patch on a conflict.
    // Only the disposable index is updated, preserving staged and unstaged state.
    index
        .run(root, &["apply", "--index", &patch.to_string_lossy()])
        .map(|_| ())
}

static IDLE: Mutex<Vec<(Instant, Lease)>> = Mutex::new(Vec::new());
pub struct Lease {
    root: PathBuf,
    pub path: PathBuf,
    recycle: bool,
}
impl Lease {
    pub fn get(root: &Path, base: &str) -> Result<Self, String> {
        let cached = {
            let mut pool = IDLE.lock().unwrap();
            pool.iter()
                .position(|(_, w)| w.root == root)
                .map(|i| pool.swap_remove(i).1)
        };
        if let Some(mut w) = cached {
            if w.path.symlink_metadata().is_ok_and(|m| m.is_dir())
                && w.path.canonicalize().ok() == crate::git::repo_root(&w.path).ok()
                && w.path.canonicalize().ok() != root.canonicalize().ok()
                && git(&w.path, &["rev-parse", "--git-common-dir"])?
                    == git(
                        root,
                        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    )?
            {
                git(&w.path, &["clean", "-ffdxq"])?;
                git(&w.path, &["checkout", "--detach", "-fq", base])?;
                w.recycle = true;
                return Ok(w);
            }
        }
        let path = crate::git::worktree_path(
            root,
            &format!("{}-{}", std::process::id(), new_id()),
            "pool",
        );
        git(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                &path.to_string_lossy(),
                base,
            ],
        )?;
        Ok(Self {
            root: root.into(),
            path,
            recycle: true,
        })
    }
    pub fn diff(&self, base: &str) -> Result<(Vec<String>, String), String> {
        git(&self.path, ADD)?;
        let files = git_raw(
            &self.path,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--name-only",
                "-z",
                base,
            ],
        )?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect();
        let diff = git_raw(
            &self.path,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                base,
            ],
        )?;
        Ok((files, diff))
    }
    fn remove(&self) {
        let _ = git(
            &self.root,
            &[
                "worktree",
                "remove",
                "--force",
                &self.path.to_string_lossy(),
            ],
        );
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.recycle {
            let mut pool = IDLE.lock().unwrap();
            if pool.len() < 6 {
                pool.push((
                    Instant::now(),
                    Self {
                        root: self.root.clone(),
                        path: self.path.clone(),
                        recycle: false,
                    },
                ));
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    crate::runtime::cleanup_on_exit();
                    std::thread::spawn(|| loop {
                        std::thread::sleep(Duration::from_secs(30));
                        IDLE.lock()
                            .unwrap()
                            .retain(|(t, _)| t.elapsed() < Duration::from_secs(600));
                    });
                });
                return;
            }
        }
        self.remove()
    }
}
pub fn shutdown() {
    IDLE.lock().unwrap().clear();
}
