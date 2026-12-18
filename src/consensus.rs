//! Three agents, one task, and what lands in the IDE.
//!
//! A Fix job sends one prompt to Codex, Claude and Gemini; each works on its own in its own
//! worktree (engine.rs). This module puts their work where the person is looking, the IDE:
//!
//! - Points: as each agent finishes, its own write-up (what it changed, what it said, how its
//!   review went) is written to `<repo>/.halo/<agent>.md`, kept out of git through
//!   `.git/info/exclude`, and that agent's pointer goes to it.
//! - Agreement: once every agent is done, their diffs are compared hunk by hunk. A change two
//!   or more agents made the same way (same file, overlapping lines, mostly the same new lines)
//!   is applied to the person's working tree, only if it applies cleanly. The editor jumps to
//!   it and an "agreed" pointer in both agents' colors sits on it. Nothing is committed; the
//!   person sees it in their diff and keeps or reverts it.
//!
//! Every IDE-visible event is kept for a minute and read by cursors.rs.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::agents::label;
use crate::git;
use crate::util::now_ms;

/// Events show this long.
const EVENT_MS: u128 = 60 * 1000;
/// Two hunks agree when this share of their changed lines is the same.
const AGREE: f64 = 0.6;
/// Old-side ranges this close count as the same place.
const NEAR: usize = 3;

// ---------------------------------------------------------------- Diffs

#[derive(Clone, Debug, PartialEq)]
pub struct Hunk {
    pub file: String,
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    /// The hunk as git wrote it, from its `@@` line.
    pub body: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

fn range(s: &str) -> (usize, usize) {
    let mut it = s.trim_start_matches(['-', '+']).split(',');
    let start = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let len = it.next().and_then(|x| x.parse().ok()).unwrap_or(1);
    (start, len)
}

fn norm(l: &str) -> String {
    l.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The hunks of a `git diff` (text files only; new and deleted files count as one hunk each).
pub fn hunks(diff: &str) -> Vec<Hunk> {
    let mut out: Vec<Hunk> = Vec::new();
    let mut file: Option<String> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            file = rest.split(" b/").nth(1).map(String::from);
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") || line.starts_with("index ") || line.starts_with("new file") || line.starts_with("deleted file") {
            if line == "+++ /dev/null" {
                file = None; // deletions are not proposed as agreed edits
            }
            continue;
        }
        if line.starts_with("@@") {
            let Some(f) = file.clone() else { continue };
            let parts: Vec<&str> = line.split_whitespace().collect();
            let (os, ol) = parts.get(1).map(|s| range(s)).unwrap_or((0, 0));
            let (ns, _) = parts.get(2).map(|s| range(s)).unwrap_or((0, 0));
            out.push(Hunk { file: f, old_start: os, old_len: ol, new_start: ns, body: format!("{line}\n"), added: vec![], removed: vec![] });
            continue;
        }
        if let Some(h) = out.last_mut() {
            if file.as_deref() != Some(h.file.as_str()) {
                continue;
            }
            h.body.push_str(line);
            h.body.push('\n');
            if let Some(a) = line.strip_prefix('+') {
                if !norm(a).is_empty() {
                    h.added.push(norm(a));
                }
            } else if let Some(r) = line.strip_prefix('-') {
                if !norm(r).is_empty() {
                    h.removed.push(norm(r));
                }
            }
        }
    }
    out
}

fn share(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let sa: HashSet<&String> = a.iter().collect();
    let sb: HashSet<&String> = b.iter().collect();
    let both = sa.intersection(&sb).count() as f64;
    let any = sa.union(&sb).count() as f64;
    if any == 0.0 { 1.0 } else { both / any }
}

/// Same file, same place, and mostly the same change.
pub fn agree(a: &Hunk, b: &Hunk) -> bool {
    if a.file != b.file {
        return false;
    }
    let (a0, a1) = (a.old_start, a.old_start + a.old_len.max(1));
    let (b0, b1) = (b.old_start, b.old_start + b.old_len.max(1));
    if a0 > b1 + NEAR || b0 > a1 + NEAR {
        return false;
    }
    if a.added.is_empty() && b.added.is_empty() {
        return share(&a.removed, &b.removed) >= AGREE; // both only deleted lines
    }
    share(&a.added, &b.added) >= AGREE && share(&a.removed, &b.removed) >= 0.5
}

/// A change two or more agents agree on; `hunk` is the first agent's version of it.
#[derive(Clone, Debug)]
pub struct Agreement {
    pub agents: Vec<String>,
    pub hunk: Hunk,
}

/// Agreements across agents' diffs, `(agent, diff)` in the job's order. Each hunk joins at most
/// one agreement.
pub fn agreements(diffs: &[(String, String)]) -> Vec<Agreement> {
    let all: Vec<(usize, Hunk)> = diffs.iter().enumerate().flat_map(|(i, (_, d))| hunks(d).into_iter().map(move |h| (i, h))).collect();
    let mut used = vec![false; all.len()];
    let mut out = Vec::new();
    for x in 0..all.len() {
        if used[x] {
            continue;
        }
        let mut members = vec![x];
        for y in x + 1..all.len() {
            if used[y] || members.iter().any(|&m| all[m].0 == all[y].0) {
                continue;
            }
            if agree(&all[x].1, &all[y].1) {
                members.push(y);
            }
        }
        if members.len() >= 2 {
            for &m in &members {
                used[m] = true;
            }
            out.push(Agreement { agents: members.iter().map(|&m| diffs[all[m].0].0.clone()).collect(), hunk: all[x].1.clone() });
        }
    }
    out
}

/// A patch with one hunk, for `git apply`.
pub fn patch(h: &Hunk) -> String {
    format!("diff --git a/{f} b/{f}\n--- a/{f}\n+++ b/{f}\n{}", h.body, f = h.file)
}

// ---------------------------------------------------------------- Events for the IDE

#[derive(Clone)]
struct Event {
    key: String,
    agents: Vec<String>,
    verb: String,
    path: String,
    line: usize,
    at: u128,
}

fn events() -> &'static Mutex<Vec<Event>> {
    static E: OnceLock<Mutex<Vec<Event>>> = OnceLock::new();
    E.get_or_init(|| Mutex::new(Vec::new()))
}

fn push(e: Event) {
    let mut v = events().lock().unwrap();
    let now = now_ms();
    v.retain(|x| now.saturating_sub(x.at) < EVENT_MS && x.key != e.key);
    v.push(e);
}

/// Pointers for recent events, in cursors.rs's format.
pub fn pointers(now: u128) -> Vec<Value> {
    let v = events().lock().unwrap();
    v.iter()
        .filter(|e| now.saturating_sub(e.at) < EVENT_MS)
        .map(|e| {
            let colors: Vec<&str> = e.agents.iter().flat_map(|a| crate::cursors::colors(a)).collect();
            let name = e.agents.iter().map(|a| label(a)).collect::<Vec<_>>().join(" + ");
            let file = Path::new(&e.path).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
            json!({
                "agent": e.key, "name": name, "colors": colors, "verb": e.verb, "path": e.path, "file": file,
                "folder": "", "live": e.agents.len() > 1, "with": [], "line": e.line, "changed_at": e.at as u64,
                "dark": e.agents.first().map(|a| a == "codex").unwrap_or(false),
            })
        })
        .collect()
}

// ---------------------------------------------------------------- Writing to the repo

/// Keep `.halo/` out of the person's commits without touching their .gitignore.
fn exclude(repo: &Path) {
    let Ok(gd) = git::git(repo, &["rev-parse", "--git-common-dir"]) else { return };
    let gd = if Path::new(&gd).is_absolute() { PathBuf::from(gd) } else { repo.join(gd) };
    let f = gd.join("info/exclude");
    let cur = std::fs::read_to_string(&f).unwrap_or_default();
    if !cur.lines().any(|l| l.trim() == ".halo/") {
        let _ = std::fs::create_dir_all(gd.join("info"));
        let _ = std::fs::write(&f, format!("{cur}{}.halo/\n", if cur.is_empty() || cur.ends_with('\n') { "" } else { "\n" }));
    }
}

/// One agent's points, as Markdown.
pub fn points_md(agent: &str, task: &str, state: &str, files: &[String], stat: &str, reply: &str, reviews: &[(String, String, String)]) -> String {
    let mut s = format!("# {}'s points\n\n**Task:** {}\n\n", label(agent), task.trim());
    match state {
        "nochange" => s.push_str("Changed nothing.\n\n"),
        "failed" => s.push_str("Did not finish.\n\n"),
        _ => {
            s.push_str(&format!("## Changed\n\n{}\n\n", if stat.is_empty() { "-".into() } else { stat.trim().to_string() }));
            for f in files {
                s.push_str(&format!("- `{f}`\n"));
            }
            s.push('\n');
        }
    }
    if !reply.trim().is_empty() {
        s.push_str(&format!("## What {} says\n\n{}\n\n", label(agent), reply.trim()));
    }
    for (by, verdict, notes) in reviews {
        s.push_str(&format!("## Review by {}: {}\n\n{}\n\n", label(by), verdict, notes.trim()));
    }
    s
}

/// Write one agent's points into the repo and point at them.
pub fn write_points(repo: &Path, job: &str, agent: &str, md: &str) {
    exclude(repo);
    let dir = repo.join(".halo");
    let _ = std::fs::create_dir_all(&dir);
    let f = dir.join(format!("{agent}.md"));
    if std::fs::write(&f, md).is_ok() {
        push(Event { key: format!("points-{agent}"), agents: vec![agent.into()], verb: "wrote its points in".into(), path: f.to_string_lossy().to_string(), line: 1, at: now_ms() });
        let _ = job;
    }
}

/// Compare finished agents and apply what two or more agree on to the person's working tree.
/// Returns a one-line summary for the job card.
pub fn settle(repo: &Path, runs: &[(String, PathBuf, String)]) -> String {
    let diffs: Vec<(String, String)> = runs.iter().map(|(a, wt, base)| (a.clone(), git::diff(wt, base))).filter(|(_, d)| !d.trim().is_empty()).collect();
    if diffs.len() < 2 {
        return "Fewer than two agents changed anything, so there is nothing to agree on.".into();
    }
    let found = agreements(&diffs);
    if found.is_empty() {
        return "No change was made the same way by two agents. Their points are in .halo/.".into();
    }
    let (mut applied, mut skipped) = (0, 0);
    let mut lines = Vec::new();
    for (i, a) in found.iter().enumerate() {
        let p = std::env::temp_dir().join(format!("halo-agree-{}-{i}.patch", std::process::id()));
        let ok = std::fs::write(&p, patch(&a.hunk)).is_ok()
            && git::git(repo, &["apply", "--check", &p.to_string_lossy()]).is_ok()
            && git::git(repo, &["apply", &p.to_string_lossy()]).is_ok();
        let _ = std::fs::remove_file(&p);
        if ok {
            applied += 1;
            let line = a.hunk.new_start.max(1);
            lines.push(format!("{}:{}", a.hunk.file, line));
            push(Event {
                key: format!("agree-{}-{}", a.hunk.file, line),
                agents: a.agents.clone(),
                verb: "agree on".into(),
                path: repo.join(&a.hunk.file).to_string_lossy().to_string(),
                line,
                at: now_ms() + i as u128 * 2500, // one jump at a time
            });
        } else {
            skipped += 1;
        }
    }
    let mut s = format!("Agreed and applied to your files: {applied} change{}", if applied == 1 { "" } else { "s" });
    if !lines.is_empty() {
        s.push_str(&format!(" ({})", lines.join(", ")));
    }
    if skipped > 0 {
        s.push_str(&format!(". {skipped} agreed change{} didn't apply cleanly to your files and were left out", if skipped == 1 { "" } else { "s" }));
    }
    s.push_str(". Not committed: check your diff.");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(file: &str, old: usize, minus: &[&str], plus: &[&str]) -> String {
        let mut s = format!("diff --git a/{file} b/{file}\nindex 1..2 100644\n--- a/{file}\n+++ b/{file}\n@@ -{old},{} +{old},{} @@ fn x\n ctx\n", minus.len() + 1, plus.len() + 1);
        for m in minus {
            s.push_str(&format!("-{m}\n"));
        }
        for p in plus {
            s.push_str(&format!("+{p}\n"));
        }
        s
    }

    #[test]
    fn parses_hunks() {
        let h = hunks(&d("app/auth.py", 10, &["    eval(x)"], &["    ast.literal_eval(x)"]));
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].file, "app/auth.py");
        assert_eq!(h[0].old_start, 10);
        assert_eq!(h[0].added, vec!["ast.literal_eval(x)"]);
        assert_eq!(h[0].removed, vec!["eval(x)"]);
        assert!(patch(&h[0]).starts_with("diff --git a/app/auth.py b/app/auth.py\n--- a/app/auth.py\n+++ b/app/auth.py\n@@ -10,2"));
    }

    #[test]
    fn two_agree_one_differs() {
        let codex = d("auth.py", 10, &["    eval(x)"], &["    ast.literal_eval(x)"]);
        let claude = d("auth.py", 10, &["    eval(x)"], &["        ast.literal_eval(x)"]); // whitespace only
        let gemini = d("auth.py", 10, &["    eval(x)"], &["    json.loads(x)"]);
        let a = agreements(&[("codex".into(), codex), ("claude".into(), claude), ("gemini".into(), gemini)]);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].agents, vec!["codex", "claude"]);
    }

    #[test]
    fn different_places_do_not_agree() {
        let x = d("a.py", 10, &["a"], &["b"]);
        let y = d("a.py", 90, &["a"], &["b"]);
        let z = d("b.py", 10, &["a"], &["b"]);
        assert!(agreements(&[("codex".into(), x.clone()), ("claude".into(), y)]).is_empty());
        assert!(agreements(&[("codex".into(), x), ("claude".into(), z)]).is_empty());
    }

    #[test]
    fn points_file() {
        let md = points_md("gemini", "fix security issues", "ready", &["auth.py".into()], "1 file changed", "Replaced eval.", &[("claude".into(), "APPROVE".into(), "Looks right.".into())]);
        assert!(md.starts_with("# Gemini's points"));
        assert!(md.contains("- `auth.py`"));
        assert!(md.contains("## Review by Claude: APPROVE"));
    }

    #[test]
    fn settles_in_a_real_repo() {
        let dir = std::env::temp_dir().join(format!("halo-consensus-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| git::git(&dir, args).unwrap();
        g(&["init", "-q"]);
        std::fs::write(dir.join("a.py"), "x = 1\ny = eval(s)\nz = 3\n").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        let base = g(&["rev-parse", "HEAD"]);
        let mut runs = Vec::new();
        for (agent, fix) in [("codex", "y = ast.literal_eval(s)"), ("claude", "y = ast.literal_eval(s)"), ("gemini", "y = int(s)")] {
            let wt = dir.with_file_name(format!("halo-consensus-{}-{agent}", std::process::id()));
            let _ = std::fs::remove_dir_all(&wt);
            g(&["worktree", "add", "-q", "-b", &format!("t-{agent}"), &wt.to_string_lossy(), &base]);
            std::fs::write(wt.join("a.py"), format!("x = 1\n{fix}\nz = 3\n")).unwrap();
            git::commit_all(&wt, agent, agent, "fix").unwrap();
            runs.push((agent.to_string(), wt, base.clone()));
        }
        let s = settle(&dir, &runs);
        assert!(s.contains("1 change (a.py:"), "{s}");
        assert_eq!(std::fs::read_to_string(dir.join("a.py")).unwrap(), "x = 1\ny = ast.literal_eval(s)\nz = 3\n");
        let p = pointers(now_ms());
        assert!(p.iter().any(|v| v["name"] == "Codex + Claude" && v["verb"] == "agree on"), "{p:?}");
        for (_, wt, _) in &runs {
            let _ = std::fs::remove_dir_all(wt);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
