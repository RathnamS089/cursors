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
    /// The first changed line on the new side (new_start plus the leading context lines).
    pub line: usize,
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
            out.push(Hunk { file: f, old_start: os, old_len: ol, new_start: ns, line: ns.max(1), body: format!("{line}\n"), added: vec![], removed: vec![] });
            continue;
        }
        if let Some(h) = out.last_mut() {
            if file.as_deref() != Some(h.file.as_str()) {
                continue;
            }
            h.body.push_str(line);
            h.body.push('\n');
            if line.starts_with(' ') && h.added.is_empty() && h.removed.is_empty() && !h.body.lines().skip(1).any(|l| l.starts_with('+') || l.starts_with('-')) {
                h.line = h.new_start + h.body.lines().skip(1).filter(|l| l.starts_with(' ')).count();
            }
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

// ---------------------------------------------------------------- Diff-level consensus & Lane-1 patcher

#[derive(Clone, Debug, PartialEq)]
pub struct DiffAgreement {
    pub agrees: bool,
    pub score: f64,
    pub matched_hunks: usize,
    pub total_hunks: usize,
}

/// Weighted similarity between two overlapping hunks (heavier weight on added replacement code
/// so two conflicting fixes replacing the same buggy line never score high).
fn weighted_hunk_sim(a: &Hunk, b: &Hunk) -> f64 {
    if a.added.is_empty() && b.added.is_empty() {
        return share(&a.removed, &b.removed);
    }
    if a.removed.is_empty() && b.removed.is_empty() {
        return share(&a.added, &b.added);
    }
    0.70 * share(&a.added, &b.added) + 0.30 * share(&a.removed, &b.removed)
}

/// Compare two unified diffs at the real hunk/line level (not 1-line English summary text).
/// Two incompatible edits to the same file/line will return `agrees: false`, whereas two
/// semantically matching patches with different prose summaries return `agrees: true`.
pub fn diff_agreement(diff_a: &str, diff_b: &str) -> DiffAgreement {
    let ha = hunks(diff_a);
    let hb = hunks(diff_b);
    let total = ha.len().max(hb.len());
    if ha.is_empty() || hb.is_empty() {
        return DiffAgreement { agrees: false, score: 0.0, matched_hunks: 0, total_hunks: total };
    }

    let files_a: HashSet<&str> = ha.iter().map(|h| h.file.as_str()).collect();
    let files_b: HashSet<&str> = hb.iter().map(|h| h.file.as_str()).collect();
    let common_files = files_a.intersection(&files_b).count();
    if common_files == 0 {
        return DiffAgreement { agrees: false, score: 0.0, matched_hunks: 0, total_hunks: total };
    }

    let mut used_b = vec![false; hb.len()];
    let mut matched = 0usize;
    let mut sim_sum = 0.0f64;

    for a in &ha {
        let mut best: Option<(usize, f64)> = None;
        for (j, b) in hb.iter().enumerate() {
            if used_b[j] || !agree(a, b) {
                continue;
            }
            let s = weighted_hunk_sim(a, b);
            if best.map(|(_, bs)| s > bs).unwrap_or(true) {
                best = Some((j, s));
            }
        }
        if let Some((j, s)) = best {
            used_b[j] = true;
            matched += 1;
            sim_sum += s;
        }
    }

    let coverage = matched as f64 / total as f64;
    let mean_sim = if matched > 0 { sim_sum / matched as f64 } else { 0.0 };
    let file_jaccard = common_files as f64 / files_a.union(&files_b).count().max(1) as f64;
    let score = (coverage * 0.55 + mean_sim * 0.35 + file_jaccard * 0.10).clamp(0.0, 1.0);
    let agrees = matched > 0 && coverage >= 0.60 && mean_sim >= AGREE;
    DiffAgreement { agrees, score, matched_hunks: matched, total_hunks: total }
}

/// Normalize whitespace/line endings to check post-patch equivalence across candidates.
pub fn normalized_text_equal(a: &str, b: &str) -> bool {
    let norm_all = |s: &str| -> Vec<String> {
        s.replace("\r\n", "\n")
            .lines()
            .map(norm)
            .filter(|l| !l.is_empty())
            .collect()
    };
    norm_all(a) == norm_all(b)
}

/// Parse and apply structured Lane-1 `<<<SEARCH / === / >>>REPLACE` blocks (or git-conflict-style
/// `<<<<<<< SEARCH / ======= / >>>>>>> REPLACE` blocks) in memory against `base_content`.
/// Returns `Some(updated_content)` only if every block matches unambiguously and changes the file.
pub fn apply_structured_patch(base_content: &str, agent_output: &str) -> Option<String> {
    let blocks = parse_search_replace_blocks(agent_output);
    if blocks.is_empty() {
        return None;
    }
    let crlf = base_content.contains("\r\n");
    let mut cur = base_content.replace("\r\n", "\n");
    let had_trailing_nl = cur.ends_with('\n');

    for (search_raw, replace_raw) in blocks {
        let search = search_raw.replace("\r\n", "\n");
        let replace = replace_raw.replace("\r\n", "\n");
        if search.is_empty() {
            return None;
        }
        // 1. Exact unique match (strictest, safest).
        let matches: Vec<usize> = cur.match_indices(&search).map(|(i, _)| i).collect();
        if matches.len() == 1 {
            let pos = matches[0];
            cur.replace_range(pos..pos + search.len(), &replace);
            continue;
        }
        if matches.len() > 1 {
            return None; // ambiguous search block
        }

        // 2. Contiguous line-trimmed unique match fallback (handles minor indentation drift).
        let cur_lines: Vec<&str> = cur.lines().collect();
        let search_lines: Vec<&str> = search.lines().collect();
        if search_lines.is_empty() || search_lines.len() > cur_lines.len() {
            return None;
        }
        let mut line_hits = Vec::new();
        for start in 0..=cur_lines.len() - search_lines.len() {
            let ok = search_lines
                .iter()
                .enumerate()
                .all(|(k, sl)| cur_lines[start + k].trim() == sl.trim());
            if ok {
                line_hits.push(start);
            }
        }
        if line_hits.len() != 1 {
            return None;
        }
        let st = line_hits[0];
        let mut next_lines: Vec<String> = Vec::with_capacity(cur_lines.len() + 8);
        next_lines.extend(cur_lines[..st].iter().map(|s| (*s).to_string()));
        if !replace.is_empty() {
            next_lines.extend(replace.lines().map(String::from));
        }
        next_lines.extend(cur_lines[st + search_lines.len()..].iter().map(|s| (*s).to_string()));
        cur = next_lines.join("\n");
        if had_trailing_nl && !cur.ends_with('\n') {
            cur.push('\n');
        }
    }

    let normalized_base = base_content.replace("\r\n", "\n");
    if cur == normalized_base {
        return None;
    }
    if crlf {
        Some(cur.replace('\n', "\r\n"))
    } else {
        Some(cur)
    }
}

fn parse_search_replace_blocks(text: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        let is_start = t == "<<<SEARCH" || t == "<<<<<<< SEARCH" || t == "<<< SEARCH";
        if !is_start {
            i += 1;
            continue;
        }
        i += 1;
        let mut search = Vec::new();
        let mut found_mid = false;
        while i < lines.len() {
            let m = lines[i].trim();
            if m == "===" || m == "=======" {
                found_mid = true;
                i += 1;
                break;
            }
            search.push(lines[i]);
            i += 1;
        }
        if !found_mid {
            break;
        }
        let mut replace = Vec::new();
        let mut found_end = false;
        while i < lines.len() {
            let e = lines[i].trim();
            if e == ">>>REPLACE" || e == ">>>>>>> REPLACE" || e == ">>> REPLACE" {
                found_end = true;
                i += 1;
                break;
            }
            replace.push(lines[i]);
            i += 1;
        }
        if found_end {
            blocks.push((search.join("\n"), replace.join("\n")));
        }
    }
    blocks
}

/// Pure-Rust minimal unified diff generator for single-file Lane-1 patches (0ms, zero subprocesses,
/// exact `git apply` compatibility including multi-hunk edits and 3 lines of context).
pub fn unified_diff_single_file(rel_path: &str, before: &str, after: &str) -> String {
    let b_norm = before.replace("\r\n", "\n");
    let a_norm = after.replace("\r\n", "\n");
    if b_norm == a_norm {
        return String::new();
    }
    let old_lines: Vec<&str> = b_norm.lines().collect();
    let new_lines: Vec<&str> = a_norm.lines().collect();
    let n = old_lines.len();
    let m = new_lines.len();

    // LCS DP table (fast for Lane-1 single files <= 500 lines; fallback to prefix/suffix if huge).
    #[derive(Clone, Copy)]
    enum Op {
        Eq(usize, usize),
        Del(usize),
        Ins(usize),
    }

    let ops: Vec<Op> = if n * m <= 300_000 {
        let cols = m + 1;
        let mut dp = vec![0u32; (n + 1) * cols];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * cols + j] = if old_lines[i] == new_lines[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut seq = Vec::with_capacity(n + m);
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if old_lines[i] == new_lines[j] {
                seq.push(Op::Eq(i, j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                seq.push(Op::Del(i));
                i += 1;
            } else {
                seq.push(Op::Ins(j));
                j += 1;
            }
        }
        while i < n {
            seq.push(Op::Del(i));
            i += 1;
        }
        while j < m {
            seq.push(Op::Ins(j));
            j += 1;
        }
        seq
    } else {
        let mut pref = 0;
        while pref < n && pref < m && old_lines[pref] == new_lines[pref] {
            pref += 1;
        }
        let mut o_end = n;
        let mut n_end = m;
        while o_end > pref && n_end > pref && old_lines[o_end - 1] == new_lines[n_end - 1] {
            o_end -= 1;
            n_end -= 1;
        }
        let mut seq = Vec::new();
        for k in 0..pref {
            seq.push(Op::Eq(k, k));
        }
        for k in pref..o_end {
            seq.push(Op::Del(k));
        }
        for k in pref..n_end {
            seq.push(Op::Ins(k));
        }
        for k in 0..(n - o_end) {
            seq.push(Op::Eq(o_end + k, n_end + k));
        }
        seq
    };

    // Group changes into unified hunks with 3 lines of context.
    const CTX: usize = 3;
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            Op::Eq(_, _) => None,
            _ => Some(idx),
        })
        .collect();
    if change_indices.is_empty() {
        return String::new();
    }

    let mut groups: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(CTX);
        let end = (idx + CTX + 1).min(ops.len());
        if let Some(last) = groups.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        groups.push((start, end));
    }

    let mut out = format!("diff --git a/{rel_path} b/{rel_path}\n--- a/{rel_path}\n+++ b/{rel_path}\n");
    let old_no_nl = !b_norm.is_empty() && !b_norm.ends_with('\n');
    let new_no_nl = !a_norm.is_empty() && !a_norm.ends_with('\n');

    for (g_start, g_end) in groups {
        let mut old_start: Option<usize> = None;
        let mut new_start: Option<usize> = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut body = String::new();
        let mut o_pos = 0usize;
        let mut n_pos = 0usize;
        for op in &ops[..g_start] {
            match op {
                Op::Eq(_, _) => {
                    o_pos += 1;
                    n_pos += 1;
                }
                Op::Del(_) => o_pos += 1,
                Op::Ins(_) => n_pos += 1,
            }
        }
        for op in &ops[g_start..g_end] {
            match *op {
                Op::Eq(oi, ni) => {
                    old_start.get_or_insert(oi + 1);
                    new_start.get_or_insert(ni + 1);
                    old_count += 1;
                    new_count += 1;
                    body.push(' ');
                    body.push_str(old_lines[oi]);
                    body.push('\n');
                    if old_no_nl && oi + 1 == n && new_no_nl && ni + 1 == m {
                        body.push_str("\\ No newline at end of file\n");
                    }
                }
                Op::Del(oi) => {
                    old_start.get_or_insert(oi + 1);
                    new_start.get_or_insert(n_pos + 1);
                    old_count += 1;
                    body.push('-');
                    body.push_str(old_lines[oi]);
                    body.push('\n');
                    if old_no_nl && oi + 1 == n {
                        body.push_str("\\ No newline at end of file\n");
                    }
                }
                Op::Ins(ni) => {
                    old_start.get_or_insert(o_pos + 1);
                    new_start.get_or_insert(ni + 1);
                    new_count += 1;
                    body.push('+');
                    body.push_str(new_lines[ni]);
                    body.push('\n');
                    if new_no_nl && ni + 1 == m {
                        body.push_str("\\ No newline at end of file\n");
                    }
                }
            }
            match *op {
                Op::Eq(_, _) => {
                    o_pos += 1;
                    n_pos += 1;
                }
                Op::Del(_) => o_pos += 1,
                Op::Ins(_) => n_pos += 1,
            }
        }
        let os = if old_count == 0 { old_start.unwrap_or(1).saturating_sub(1) } else { old_start.unwrap_or(1) };
        let ns = if new_count == 0 { new_start.unwrap_or(1).saturating_sub(1) } else { new_start.unwrap_or(1) };
        out.push_str(&format!("@@ -{os},{old_count} +{ns},{new_count} @@\n"));
        out.push_str(&body);
    }
    out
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

fn agent_colors(agent: &str) -> &'static [&'static str] {
    match agent {
        "claude" => &["#E8743B"],
        "gemini" => &["#4285F4", "#EA4335", "#FBBC05", "#34A853"],
        _ => &["#FFFFFF"],
    }
}

/// Pointers for recent events.
pub fn pointers(now: u128) -> Vec<Value> {
    let v = events().lock().unwrap();
    v.iter()
        .filter(|e| now.saturating_sub(e.at) < EVENT_MS)
        .map(|e| {
            let colors: Vec<&str> = e.agents.iter().flat_map(|a| agent_colors(a)).copied().collect();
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

// ---------------------------------------------------------------- Clustering

/// How alike two versions of a change are, 0..1 (same file assumed).
pub fn similarity(a: &Hunk, b: &Hunk) -> f64 {
    (share(&a.added, &b.added) + share(&a.removed, &b.removed)) / 2.0
}

fn overlaps(a: &Hunk, b: &Hunk) -> bool {
    a.file == b.file && !(a.old_start > b.old_start + b.old_len.max(1) + NEAR || b.old_start > a.old_start + a.old_len.max(1) + NEAR)
}

/// A group of like versions of one spot, and the version at its center.
#[derive(Clone, Debug)]
pub struct Cluster {
    pub agents: Vec<String>,
    pub medoid: Hunk,
    /// The medoid's mean similarity to every version of the spot: the tie-breaker.
    pub centrality: f64,
}

/// One spot in the code (versions that overlap), with its clusters best first.
#[derive(Clone, Debug)]
pub struct Region {
    pub ranked: Vec<Cluster>,
}

/// Group the agents' versions spot by spot, then, in each spot, cluster like versions around a
/// medoid (k-medoids with a similarity threshold instead of a fixed k). Clusters rank by how
/// many agents they hold, then by how central their medoid is among all versions of the spot.
pub fn regions(diffs: &[(String, String)]) -> Vec<Region> {
    let all: Vec<(String, Hunk)> = diffs.iter().flat_map(|(a, d)| hunks(d).into_iter().map(move |h| (a.clone(), h))).collect();
    // Spots: connected groups of overlapping versions.
    let n = all.len();
    let mut group: Vec<usize> = (0..n).collect();
    fn root(g: &mut Vec<usize>, i: usize) -> usize {
        let mut r = i;
        while g[r] != r {
            r = g[r];
        }
        g[i] = r;
        r
    }
    for i in 0..n {
        for j in i + 1..n {
            if overlaps(&all[i].1, &all[j].1) {
                let (ri, rj) = (root(&mut group, i), root(&mut group, j));
                group[ri] = rj;
            }
        }
    }
    let mut spots: Vec<Vec<usize>> = Vec::new();
    let mut seen: Vec<Option<usize>> = vec![None; n];
    for i in 0..n {
        let r = root(&mut group, i);
        match seen[r] {
            Some(k) => spots[k].push(i),
            None => {
                seen[r] = Some(spots.len());
                spots.push(vec![i]);
            }
        }
    }
    let mut out = Vec::new();
    for spot in spots {
        let central = |i: usize| spot.iter().map(|&j| similarity(&all[i].1, &all[j].1)).sum::<f64>() / spot.len() as f64;
        // Seed clusters from the most central versions first.
        let mut order = spot.clone();
        order.sort_by(|&x, &y| central(y).partial_cmp(&central(x)).unwrap_or(std::cmp::Ordering::Equal));
        let mut clusters: Vec<Vec<usize>> = Vec::new();
        for i in order {
            match clusters.iter_mut().find(|c| similarity(&all[c[0]].1, &all[i].1) >= AGREE && !c.iter().any(|&m| all[m].0 == all[i].0)) {
                Some(c) => c.push(i),
                None => clusters.push(vec![i]),
            }
        }
        let mut ranked: Vec<Cluster> = clusters
            .into_iter()
            .map(|c| {
                let medoid = *c
                    .iter()
                    .max_by(|&&x, &&y| {
                        let sx: f64 = c.iter().map(|&m| similarity(&all[x].1, &all[m].1)).sum();
                        let sy: f64 = c.iter().map(|&m| similarity(&all[y].1, &all[m].1)).sum();
                        sx.partial_cmp(&sy).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .unwrap();
                Cluster { agents: c.iter().map(|&m| all[m].0.clone()).collect(), medoid: all[medoid].1.clone(), centrality: central(medoid) }
            })
            .collect();
        ranked.sort_by(|a, b| b.agents.len().cmp(&a.agents.len()).then(b.centrality.partial_cmp(&a.centrality).unwrap_or(std::cmp::Ordering::Equal)));
        out.push(Region { ranked });
    }
    out
}

// ---------------------------------------------------------------- Writing live

/// Spots already written per job: (file, first old line, last old line).
fn written() -> &'static Mutex<std::collections::HashMap<String, Vec<(String, usize, usize)>>> {
    static W: OnceLock<Mutex<std::collections::HashMap<String, Vec<(String, usize, usize)>>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// One writer at a time, so two agents finishing together never interleave in a file.
fn pen() -> &'static Mutex<()> {
    static P: OnceLock<Mutex<()>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(()))
}

/// Write `final_text` over `orig` in a few quick steps, line by line, so the editor (which
/// reloads files changed on disk) shows the change being written. The pointer follows.
fn type_in(path: &Path, orig: &str, final_text: &str, agents: &[String], step_ms: u64) {
    let o: Vec<&str> = orig.split_inclusive('\n').collect();
    let f: Vec<&str> = final_text.split_inclusive('\n').collect();
    let pre = o.iter().zip(f.iter()).take_while(|(a, b)| a == b).count();
    let max_suf = o.len().min(f.len()) - pre;
    let suf = o.iter().rev().zip(f.iter().rev()).take(max_suf).take_while(|(a, b)| a == b).count();
    let new_mid = &f[pre..f.len() - suf];
    let tail: String = o[o.len() - suf..].concat();
    let head: String = o[..pre].concat();
    let key = format!("write-{}", path.to_string_lossy());
    let steps = new_mid.len().max(1);
    let every = (steps / 40).max(1); // at most ~40 writes per spot
    for k in (0..=new_mid.len()).step_by(every) {
        let text = format!("{head}{}{tail}", new_mid[..k].concat());
        let _ = std::fs::write(path, text);
        push(Event { key: key.clone(), agents: agents.to_vec(), verb: "writing".into(), path: path.to_string_lossy().to_string(), line: pre + k.max(1), at: now_ms() });
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }
    let _ = std::fs::write(path, final_text);
}

/// Apply one cluster's medoid to the person's file, written live. False if it doesn't apply.
fn write_spot(repo: &Path, c: &Cluster, step_ms: u64) -> bool {
    let _g = pen().lock().unwrap();
    let file = repo.join(&c.medoid.file);
    let Ok(orig) = std::fs::read_to_string(&file) else { return false };
    let p = std::env::temp_dir().join(format!("halo-spot-{}-{}.patch", std::process::id(), now_ms()));
    if std::fs::write(&p, patch(&c.medoid)).is_err() {
        return false;
    }
    let ps = p.to_string_lossy().to_string();
    let ok = git::git(repo, &["apply", "--check", &ps]).is_ok() && git::git(repo, &["apply", &ps]).is_ok();
    let _ = std::fs::remove_file(&p);
    if !ok {
        return false;
    }
    let Ok(final_text) = std::fs::read_to_string(&file) else { return true };
    type_in(&file, &orig, &final_text, &c.agents, step_ms);
    let line = c.medoid.line.max(1);
    let verb = if c.agents.len() > 1 { "agree on" } else { "chose" };
    push(Event { key: format!("agree-{}-{}", c.medoid.file, line), agents: c.agents.clone(), verb: verb.into(), path: file.to_string_lossy().to_string(), line, at: now_ms() });
    true
}

/// Called each time an agent of job `job` finishes: re-cluster what the finished agents did and
/// write every spot that is decided. A spot is decided once a majority of all the job's agents
/// agree on it, or, when every agent is done, by its best-ranked cluster. Returns the job card's line.
pub fn progress(repo: &Path, job: &str, runs: &[(String, PathBuf, String)], total: usize, all_done: bool) -> String {
    let diffs: Vec<(String, String)> = runs.iter().map(|(a, wt, base)| (a.clone(), git::diff(wt, base))).filter(|(_, d)| !d.trim().is_empty()).collect();
    let majority = total / 2 + 1;
    let mut wrote = Vec::new();
    let mut skipped = 0;
    for r in regions(&diffs) {
        let Some(best) = r.ranked.first() else { continue };
        let decided = best.agents.len() >= majority.min(2).max(if total <= 1 { 1 } else { 2 }) || all_done;
        if !decided {
            continue;
        }
        let (f, a, b) = (best.medoid.file.clone(), best.medoid.old_start, best.medoid.old_start + best.medoid.old_len);
        {
            let w = written().lock().unwrap();
            if w.get(job).map(|v| v.iter().any(|(wf, wa, wb)| *wf == f && a <= *wb && *wa <= b)).unwrap_or(false) {
                continue;
            }
        }
        if write_spot(repo, best, 30) {
            written().lock().unwrap().entry(job.to_string()).or_default().push((f.clone(), a, b));
            wrote.push(format!("{}:{} ({})", f, best.medoid.line.max(1), best.agents.iter().map(|x| label(x)).collect::<Vec<_>>().join(" + ")));
        } else {
            skipped += 1;
        }
    }
    let total_written = written().lock().unwrap().get(job).map(|v| v.len()).unwrap_or(0);
    let mut s = if all_done { format!("Done. Wrote {total_written} spot{} into your files", if total_written == 1 { "" } else { "s" }) } else { format!("Writing… {total_written} spot{} so far", if total_written == 1 { "" } else { "s" }) };
    if !wrote.is_empty() {
        s.push_str(&format!(": {}", wrote.join(", ")));
    }
    if skipped > 0 {
        s.push_str(&format!(". {skipped} didn't apply cleanly to your files and were left out"));
    }
    if all_done {
        s.push_str(". Not committed: check your diff.");
    }
    s
}

/// Every agent done at once (tests, and callers that don't stream).
pub fn settle(repo: &Path, runs: &[(String, PathBuf, String)]) -> String {
    progress(repo, &format!("settle-{}", now_ms()), runs, runs.len(), true)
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
    fn clusters_rank_by_agents_then_centrality() {
        let codex = d("auth.py", 10, &["eval(x)"], &["ast.literal_eval(x)"]);
        let claude = d("auth.py", 10, &["eval(x)"], &["ast.literal_eval(x)"]);
        let gemini = d("auth.py", 11, &["eval(x)"], &["json.loads(x)"]);
        let r = regions(&[("codex".into(), codex.clone()), ("claude".into(), claude), ("gemini".into(), gemini.clone())]);
        assert_eq!(r.len(), 1, "one spot");
        assert_eq!(r[0].ranked.len(), 2);
        assert_eq!(r[0].ranked[0].agents.len(), 2);
        assert!(r[0].ranked[0].medoid.added.contains(&"ast.literal_eval(x)".to_string()));
        // Near-identical versions (one adds a log line) still cluster; the odd one is ranked second.
        let a = d("q.py", 5, &["run(sql + id)"], &["run(sql, [id])", "log(id)"]);
        let b = d("q.py", 5, &["run(sql + id)"], &["run(sql, [id])"]);
        let c = d("q.py", 5, &["run(sql + id)"], &["run(sql % id)"]);
        let r = regions(&[("codex".into(), a), ("claude".into(), b), ("gemini".into(), c)]);
        assert_eq!(r[0].ranked.len(), 2);
        assert_eq!(r[0].ranked[0].agents.len(), 2);
        assert_eq!(r[0].ranked[1].agents, vec!["gemini"]);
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
        assert!(s.contains("Wrote 1 spot") && s.contains("a.py:2 (Codex + Claude)"), "{s}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.py")).unwrap().replace("\r\n", "\n"),
            "x = 1\ny = ast.literal_eval(s)\nz = 3\n"
        );
        let p = pointers(now_ms());
        assert!(p.iter().any(|v| v["name"] == "Codex + Claude" && v["verb"] == "agree on"), "{p:?}");
        assert!(p.iter().any(|v| v["verb"] == "writing"), "{p:?}");
        for (_, wt, _) in &runs {
            let _ = std::fs::remove_dir_all(wt);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_agreement_rejects_conflicting_edits_and_accepts_equivalent_hunks() {
        let a = d("src/lib.rs", 10, &["    a + b"], &["    a.checked_add(b).unwrap_or(i32::MAX)"]);
        let b = d("src/lib.rs", 10, &["    a + b"], &["    a.saturating_add(b)"]);
        let c = d("src/lib.rs", 10, &["    a + b"], &["        a.checked_add(b).unwrap_or(i32::MAX)"]);

        let conflict = diff_agreement(&a, &b);
        assert!(!conflict.agrees, "conflicting fixes on same line must not agree: {conflict:?}");

        let matched = diff_agreement(&a, &c);
        assert!(matched.agrees, "matching fixes with whitespace difference should agree: {matched:?}");
        assert!(matched.score >= 0.85, "expected high score, got {matched:?}");
    }

    #[test]
    fn lane1_structured_patch_and_unified_diff_pass_git_apply() {
        let dir = std::env::temp_dir().join(format!("halo-lane1-diff-{}-{}", std::process::id(), now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        git::git(&dir, &["init", "-q"]).unwrap();
        let base = "\
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn mul(a: i32, b: i32) -> i32 {
    a * b
}

pub fn sub(a: i32, b: i32) -> i32 {
    a - b
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basic() {
        assert_eq!(add(1, 2), 3);
    }
}
";
        std::fs::write(dir.join("src/lib.rs"), base).unwrap();
        git::git(&dir, &["add", "-A"]).unwrap();
        git::git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]).unwrap();

        let agent_reply = "\
PROPOSAL: Use saturating arithmetic in add and sub
CONFIDENCE: 92
<<<SEARCH
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
===
pub fn add(a: i32, b: i32) -> i32 {
    a.saturating_add(b)
}
>>>REPLACE
<<<SEARCH
pub fn sub(a: i32, b: i32) -> i32 {
    a - b
}
===
pub fn sub(a: i32, b: i32) -> i32 {
    a.saturating_sub(b)
}
>>>REPLACE
";
        let after = apply_structured_patch(base, agent_reply).expect("structured patch applies");
        let diff = unified_diff_single_file("src/lib.rs", base, &after);
        assert!(diff.contains("a.saturating_add(b)"), "{diff}");
        assert!(diff.contains("a.saturating_sub(b)"), "{diff}");
        assert_eq!(hunks(&diff).len(), 2, "expected 2 clean hunks:\n{diff}");

        let pfile = dir.join("test.patch");
        std::fs::write(&pfile, &diff).unwrap();
        let ps = pfile.to_string_lossy().to_string();
        git::git(&dir, &["apply", "--check", &ps]).expect("git apply --check must succeed");
        git::git(&dir, &["apply", &ps]).expect("git apply must succeed");
        let disk = std::fs::read_to_string(dir.join("src/lib.rs")).unwrap();
        assert_eq!(disk, after);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
