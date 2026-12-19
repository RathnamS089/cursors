//! Agent Swarm Coordinator (Claude Code threads + Freefall fast action model).
//!
//! When the main coding agent is running in the active code editor (or `@claude`/`@codex`/`@gemini`
//! mentions appear in `handoff.md`), Codex, Claude and Gemini act as a 3-agent swarm:
//! - All three share ONE single context memory (`src/memory.rs`, `<repo>/.halo/context.json`) for
//!   fast lookups and claim-based deduplication.
//! - Each agent runs in parallel, writes its own report file (`<repo>/.halo/<agent>.md`) and
//!   optional code edits in its own isolated git worktree.
//! - Results are ranked via Top-K consensus (k-medoids diff clustering + confidence/agreement
//!   scoring), the Top-K clean patches/decisions go forward, and new facts are indexed back into
//!   the shared context memory + `<repo>/.halo/handoff.md`.

use crate::agents::{label, run_agent_stream, Access, RunOpts, AGENTS, DEFAULT_GEMINI_MODELS};
use crate::consensus;
use crate::freefall;
use crate::git;
use crate::memory::{self, RankedPick};
use crate::trio;
use crate::util::{find_on_path, hide_console, home, new_id, now_ms, run_lines};
use crate::watch;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAIN_ACTIVE_WINDOW_MS: u128 = 90 * 1000;

#[derive(Deserialize, Clone)]
pub struct SwarmReq {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub focus_file: String,
    #[serde(default)]
    pub app: String,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default = "default_true")]
    pub allow_edits: bool,
    #[serde(default)]
    pub task_fp: String,
    #[serde(default = "default_coordinator")]
    pub coordinator: String,
    #[serde(default = "default_true")]
    pub quarrel_on_error: bool,
    #[serde(default)]
    pub write_in_editor: bool,
    #[serde(default)]
    pub allow_single_verified: bool,
}

fn default_top_k() -> usize {
    2
}

fn default_true() -> bool {
    true
}

fn default_coordinator() -> String {
    "antigravity".into()
}

fn repo_dir(s: &str) -> PathBuf {
    let p = PathBuf::from(s);
    if !s.is_empty() && p.is_dir() {
        p
    } else {
        home().join("Agent-dock").join("halo")
    }
}

/// Safety Rule 5: never write into the Zeus repo without asking the person.
pub fn is_zeus_repo(repo: &Path) -> bool {
    let lower = repo.to_string_lossy().to_lowercase();
    lower
        .split(['/', '\\'])
        .any(|seg| seg == "zeus" || seg.starts_with("zeus-") || seg.ends_with("-zeus"))
}

fn short_basename(s: &str, max_chars: usize) -> String {
    let base = Path::new(s.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(s.trim());
    let mut out: String = base.chars().take(max_chars).collect();
    if base.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn format_session_status(s: &watch::Session, active: bool) -> String {
    if let Some(st) = s.steps.last() {
        let key_short = st
            .key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .map(|k| {
                if st.kind == "command" {
                    let first = k.split_whitespace().next().unwrap_or(k);
                    short_basename(first, 12)
                } else {
                    short_basename(k, 14)
                }
            });
        if active {
            return match (st.kind, key_short) {
                ("edit", Some(f)) => format!("editing {f}"),
                ("edit", None) => "editing…".into(),
                ("command", Some(c)) => format!("running {c}"),
                ("command", None) => "running…".into(),
                ("think", _) => "thinking…".into(),
                ("wait", _) => "waiting…".into(),
                ("tool", Some(f)) => format!("reading {f}"),
                _ => {
                    let lbl: String = st.label.trim().chars().take(16).collect();
                    if lbl.is_empty() { "working…".into() } else { lbl }
                }
            };
        } else if let Some(f) = key_short {
            return match st.kind {
                "edit" => format!("edited {f}"),
                "command" => format!("ran {f}"),
                _ => format!("on {f}"),
            };
        }
    }
    if let Some(f) = s.files.last() {
        return format!("on {}", short_basename(f, 14));
    }
    if active { "working…".into() } else { "ready".into() }
}

/// Inspect whether a main coding agent is actively running in `repo` (via its session log on disk,
/// never touching or spying on unrelated editor tabs) and whether `handoff.md` has new mentions.
pub fn poll(repo_str: &str) -> Value {
    let repo = repo_dir(repo_str);
    let now = now_ms();
    let repo_canon = repo.to_string_lossy().to_string();
    let sessions = watch::sessions(Some(&repo_canon));

    let active_session = sessions
        .iter()
        .filter(|s| !s.idle && now.saturating_sub(s.last_event) < MAIN_ACTIVE_WINDOW_MS)
        .max_by_key(|s| s.last_event);

    let pending = memory::pending_mentions(&repo);
    let mem = memory::summary_json(&repo);
    let ff = freefall::status_json();

    // Check for an explicit coordinator "Go" directive in `<repo>/.halo/go.json`.
    let go_path = repo.join(".halo").join("go.json");
    let go_val: Option<Value> = std::fs::read_to_string(&go_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let go_pending = go_val.as_ref().and_then(|v| {
        let id = v["id"].as_str().unwrap_or("").trim();
        let task = v["task"].as_str().unwrap_or("").trim();
        if id.is_empty() || task.is_empty() {
            return None;
        }
        let fp = format!("go|{id}");
        if memory::is_swarm_task_handled(&repo, &fp) {
            return None;
        }
        Some((
            fp,
            task.to_string(),
            v["focus_file"].as_str().unwrap_or("").to_string(),
            v["coordinator"].as_str().unwrap_or("antigravity").to_string(),
            v["write_in_editor"].as_bool().unwrap_or(false),
            v["allow_edits"].as_bool().unwrap_or(true),
            v["quarrel_on_error"].as_bool().unwrap_or(true),
        ))
    });

    let (main_active, main_agent, main_file, main_task, task_fp, go_trigger, go_coordinator, go_write_in_editor, go_allow_edits, go_quarrel) =
        if let Some((fp, task, file, coord, write_ed, allow_ed, quarrel)) = go_pending {
            (true, coord.clone(), file, task, fp, true, coord, write_ed, allow_ed, quarrel)
        } else if let Some(s) = active_session {
            let last_step = s.steps.last();
            let file = last_step
                .and_then(|st| st.key.clone())
                .or_else(|| s.files.last().cloned())
                .unwrap_or_default();
            let label_txt = last_step.map(|st| st.label.clone()).unwrap_or_else(|| "working".into());
            let fp = format!("main|{}|{}|{}", s.agent, file, label_txt.chars().take(48).collect::<String>());
            (true, s.agent.clone(), file, label_txt, fp, false, String::new(), false, true, true)
        } else if !pending.is_empty() {
            let ids: Vec<&str> = pending.iter().map(|m| m.id.as_str()).collect();
            let fp = format!("mentions|{}", ids.join("|"));
            let summary = pending
                .iter()
                .take(3)
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>()
                .join(" ; ");
            let wants_write = summary.to_lowercase().contains("@write");
            (false, "handoff".into(), String::new(), summary, fp, false, String::new(), wants_write, true, true)
        } else {
            (false, String::new(), String::new(), String::new(), String::new(), false, String::new(), false, true, true)
        };

    let facts_count = mem["facts"].as_u64().unwrap_or(0);
    let main_file_short = if !main_file.is_empty() {
        short_basename(&main_file, 14)
    } else {
        String::new()
    };
    let mut agent_live = serde_json::Map::new();
    for a in ["codex", "claude", "gemini"] {
        let matched = sessions
            .iter()
            .filter(|s| {
                s.agent == a || (a == "gemini" && (s.agent == "antigravity" || s.agent == "agy"))
            })
            .max_by_key(|s| s.last_event);
        let claim = mem["agent_claims"]
            .get(a)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        let (status, live, age_secs) = if let Some(s) = matched {
            let age = now.saturating_sub(s.last_event) / 1000;
            if !s.idle && age < 120 {
                (format_session_status(s, true), true, age)
            } else if age < 90 {
                (format_session_status(s, false), false, age)
            } else if let Some(c) = claim {
                (format!("on {}", short_basename(c, 14)), true, age)
            } else if main_active && !main_file_short.is_empty() {
                (format!("aiding {main_file_short}"), false, age)
            } else if facts_count > 0 {
                (format!("watching · {facts_count}m"), false, age)
            } else {
                ("watching".into(), false, age)
            }
        } else if let Some(c) = claim {
            (format!("on {}", short_basename(c, 14)), true, 0)
        } else if main_active && !main_file_short.is_empty() {
            (format!("aiding {main_file_short}"), false, 0)
        } else if facts_count > 0 {
            (format!("watching · {facts_count}m"), false, 0)
        } else {
            ("watching".into(), false, 0)
        };
        agent_live.insert(
            a.to_string(),
            json!({ "status": status, "live": live, "age_secs": age_secs }),
        );
    }

    let mention_trigger = !go_trigger && !pending.is_empty();
    let should_assist = !task_fp.is_empty()
        && !memory::is_swarm_task_handled(&repo, &task_fp)
        && (go_trigger || mention_trigger || main_active);

    json!({
        "repo": repo,
        "main_active": main_active,
        "main_agent": main_agent,
        "main_file": main_file,
        "main_task": main_task,
        "task_fp": task_fp,
        "should_assist": should_assist,
        "go_trigger": go_trigger,
        "mention_trigger": mention_trigger,
        "go_coordinator": go_coordinator,
        "write_in_editor": go_write_in_editor,
        "allow_edits": go_allow_edits,
        "quarrel_on_error": go_quarrel,
        "pending_mentions": pending.len(),
        "zeus_protected": is_zeus_repo(&repo),
        "memory": mem,
        "freefall": ff,
        "agent_live": agent_live,
    })
}

#[derive(Clone, Debug)]
pub struct AgentProposal {
    pub agent: String,
    pub proposal: String,
    pub confidence: u32,
    pub facts: Vec<String>,
    pub files: Vec<String>,
    pub diff: String,
    pub own_file: PathBuf,
    pub critique: String,
    pub editor_code: String,
}

#[derive(Clone, Debug)]
struct VerifyResult {
    ok: bool,
    ran: bool,
    summary: String,
    stderr: String,
}

fn parse_agent_output_full(text: &str) -> (String, u32, Vec<String>, String, String) {
    let mut proposal = String::new();
    let mut confidence: u32 = 70;
    let mut facts = Vec::new();
    let mut critique = String::new();
    let mut code_lines = Vec::new();
    let mut in_fence = false;
    let mut captured_fence = false;

    for line in text.lines() {
        let trim = line.trim();
        if trim.starts_with("```") {
            if !in_fence && !captured_fence {
                in_fence = true;
                continue;
            } else if in_fence {
                in_fence = false;
                captured_fence = true;
                continue;
            }
        }
        if in_fence {
            if code_lines.len() < 40 {
                code_lines.push(line.to_string());
            }
            continue;
        }
        let t = trim.trim_start_matches(['*', '#', '-', ' ']);
        let up = t.to_uppercase();
        if up.starts_with("PROPOSAL:") || up.starts_with("DECISION:") {
            let val = t.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            if !val.is_empty() {
                proposal = val.trim_matches('*').trim().chars().take(200).collect();
            }
        } else if up.starts_with("CONFIDENCE:") {
            if let Some(n) = t
                .split_once(':')
                .and_then(|x| x.1.split(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()))
                .and_then(|s| s.parse::<u32>().ok())
            {
                confidence = n.clamp(1, 100);
            }
        } else if up.starts_with("FACT:") || up.starts_with("MEMO:") {
            let val = t.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            if val.len() >= 6 {
                facts.push(val.trim_matches('*').trim().chars().take(220).collect());
            }
        } else if up.starts_with("CRITIQUE:") || up.starts_with("DEBUG:") || up.starts_with("REBUTTAL:") {
            let val = t.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            if !val.is_empty() {
                critique = val.trim_matches('*').trim().chars().take(220).collect();
            }
        }
    }
    if proposal.is_empty() {
        proposal = text
            .lines()
            .map(str::trim)
            .find(|l| {
                l.len() >= 8
                    && !l.starts_with('{')
                    && !l.starts_with("```")
                    && !l.to_lowercase().starts_with("warning:")
                    && !l.starts_with('⚠')
            })
            .unwrap_or("Reviewed active context")
            .chars()
            .take(200)
            .collect();
    }
    let editor_code = code_lines.join("\n").trim().to_string();
    (proposal, confidence, facts, critique, editor_code)
}

#[cfg(test)]
fn parse_agent_output(text: &str) -> (String, u32, Vec<String>) {
    let (p, c, f, _, _) = parse_agent_output_full(text);
    (p, c, f)
}

fn verify_repo(repo: &Path) -> VerifyResult {
    let cargo = home()
        .join(".cargo")
        .join("bin")
        .join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
    let cargo_bin = if cargo.is_file() {
        cargo
    } else {
        find_on_path("cargo").unwrap_or_else(|| PathBuf::from("cargo"))
    };

    let nested_rust = repo.join("rust/Cargo.toml");
    let root_rust = repo.join("Cargo.toml");
    let manifest = if nested_rust.is_file() {
        Some(nested_rust)
    } else if root_rust.is_file() {
        Some(root_rust)
    } else {
        None
    };

    let Some(manifest_path) = manifest else {
        return VerifyResult {
            ok: true,
            ran: false,
            summary: "no build check configured".into(),
            stderr: String::new(),
        };
    };

    let mut cmd = Command::new(&cargo_bin);
    hide_console(&mut cmd);
    cmd.current_dir(repo)
        .args(["test", "--manifest-path"])
        .arg(&manifest_path)
        .args(["--lib", "--quiet"]);
    let out = run_lines(cmd, Duration::from_secs(45), None, &mut |_| {});
    if out.code == 0 && !out.timed_out {
        return VerifyResult {
            ok: true,
            ran: true,
            summary: "cargo test passed".into(),
            stderr: String::new(),
        };
    }

    let err_lines: Vec<&str> = out
        .text
        .lines()
        .filter(|l| {
            let ll = l.to_lowercase();
            ll.contains("error") || ll.contains("failed") || ll.contains("panicked") || l.trim_start().starts_with("-->")
        })
        .take(18)
        .collect();
    let snippet = if err_lines.is_empty() {
        out.text.lines().rev().take(12).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
    } else {
        err_lines.join("\n")
    };
    let short_reason = err_lines
        .first()
        .copied()
        .unwrap_or(if out.timed_out { "cargo test timed out" } else { "cargo test failed" })
        .chars()
        .take(140)
        .collect::<String>();

    VerifyResult {
        ok: false,
        ran: true,
        summary: short_reason,
        stderr: snippet.chars().take(1200).collect(),
    }
}

fn extract_hunk_anchors(diff: &str, agent: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cur_file = String::new();
    for line in diff.lines() {
        if let Some(f) = line.strip_prefix("+++ b/") {
            cur_file = f.trim().to_string();
        } else if line.starts_with("@@ ") && !cur_file.is_empty() {
            // Parse "+<line>" from `@@ -old,n +new,m @@`.
            let new_line = line
                .split('+')
                .nth(1)
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1);
            out.push(json!({
                "file": cur_file,
                "line": new_line.max(1),
                "agent": agent,
            }));
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}

fn extract_added_snippet(diff: &str) -> String {
    let lines: Vec<&str> = diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| &l[1..])
        .take(18)
        .collect();
    lines.join("\n").trim().to_string()
}

fn diff_stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for l in diff.lines() {
        if l.starts_with('+') && !l.starts_with("+++") {
            added += 1;
        } else if l.starts_with('-') && !l.starts_with("---") {
            removed += 1;
        }
    }
    (added, removed)
}

fn compact_diff(diff: &str, max_lines: usize) -> String {
    let mut out = Vec::new();
    for l in diff.lines() {
        if l.starts_with("diff --git") || l.starts_with("index ") || l.starts_with("--- ") {
            continue;
        }
        if l.starts_with("+++ b/") || l.starts_with("@@ ") || l.starts_with('+') || l.starts_with('-') || l.starts_with(' ') {
            out.push(l);
            if out.len() >= max_lines {
                break;
            }
        }
    }
    out.join("\n")
}

/// Parse per-hunk line edits for `target_file` directly from a unified diff so multi-hunk edits
/// (e.g. function change at line 48 + unit test at line 340) stream cleanly hunk-by-hunk without
/// touching unchanged lines in between.
fn extract_stream_hunks(diff: &str, target_file: &str) -> Vec<Value> {
    let mut hunks = Vec::new();
    let mut in_file = false;
    let mut in_hunk = false;
    let mut old_cur: usize = 0;
    let mut rem_lines: Vec<String> = Vec::new();
    let mut add_lines: Vec<String> = Vec::new();
    let mut sub_start: Option<usize> = None;

    let flush_sub = |sub_start: &mut Option<usize>,
                     old_cur: usize,
                     rem: &mut Vec<String>,
                     add: &mut Vec<String>,
                     out: &mut Vec<Value>| {
        if let Some(st) = sub_start.take() {
            if !rem.is_empty() || !add.is_empty() {
                out.push(json!({
                    "start_line": st,
                    "old_end_line": old_cur,
                    "removed": rem.clone(),
                    "added": add.clone(),
                }));
            }
            rem.clear();
            add.clear();
        }
    };

    for line in diff.lines() {
        if let Some(f) = line.strip_prefix("+++ b/") {
            flush_sub(&mut sub_start, old_cur, &mut rem_lines, &mut add_lines, &mut hunks);
            in_file = f.trim() == target_file;
            in_hunk = false;
            continue;
        }
        if line.starts_with("diff --git ") {
            flush_sub(&mut sub_start, old_cur, &mut rem_lines, &mut add_lines, &mut hunks);
            in_file = false;
            in_hunk = false;
            continue;
        }
        if !in_file {
            continue;
        }
        if line.starts_with("@@ ") {
            flush_sub(&mut sub_start, old_cur, &mut rem_lines, &mut add_lines, &mut hunks);
            // Parse `@@ -<old_start>[,<old_len>] +<new_start>[,<new_len>] @@`
            let os = line
                .split('-')
                .nth(1)
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1);
            old_cur = os.saturating_sub(1);
            in_hunk = true;
            continue;
        }
        if !in_hunk || line.starts_with('\\') {
            continue;
        }
        if let Some(rest) = line.strip_prefix(' ') {
            let _ = rest;
            flush_sub(&mut sub_start, old_cur, &mut rem_lines, &mut add_lines, &mut hunks);
            old_cur += 1;
        } else if let Some(rest) = line.strip_prefix('-') {
            if sub_start.is_none() {
                sub_start = Some(old_cur);
            }
            rem_lines.push(rest.to_string());
            old_cur += 1;
        } else if let Some(rest) = line.strip_prefix('+') {
            if sub_start.is_none() {
                sub_start = Some(old_cur);
            }
            add_lines.push(rest.to_string());
        }
    }
    flush_sub(&mut sub_start, old_cur, &mut rem_lines, &mut add_lines, &mut hunks);
    hunks
}

fn compute_line_change(before_path: Option<&Path>, after_path: &Path) -> (usize, usize, Vec<String>, Vec<String>) {
    let before_s = before_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let after_s = std::fs::read_to_string(after_path).unwrap_or_default();
    let b: Vec<&str> = before_s.lines().collect();
    let a: Vec<&str> = after_s.lines().collect();

    let mut pref = 0;
    while pref < b.len() && pref < a.len() && b[pref] == a[pref] {
        pref += 1;
    }
    let mut b_end = b.len();
    let mut a_end = a.len();
    while b_end > pref && a_end > pref && b[b_end - 1] == a[a_end - 1] {
        b_end -= 1;
        a_end -= 1;
    }
    let removed = b[pref..b_end].iter().map(|s| (*s).to_string()).collect();
    let added = a[pref..a_end].iter().map(|s| (*s).to_string()).collect();
    (pref, b_end, removed, added)
}

fn save_before_snapshot(repo: &Path, rel_file: &str) -> Option<PathBuf> {
    let src = repo.join(rel_file);
    let dir = repo.join(".halo").join("before");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(repo.join(".halo").join(".gitignore"), "*\n");
    let safe_name = rel_file.replace(['/', '\\'], "__");
    let dst = dir.join(safe_name);
    if src.is_file() {
        if std::fs::copy(&src, &dst).is_ok() {
            return Some(dst);
        }
    } else if std::fs::write(&dst, "").is_ok() {
        return Some(dst);
    }
    None
}

fn text_similarity(a: &str, b: &str) -> f64 {
    let tok = |s: &str| -> HashSet<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| w.len() >= 3)
            .map(String::from)
            .collect()
    };
    let sa = tok(a);
    let sb = tok(b);
    if sa.is_empty() && sb.is_empty() {
        return 1.0;
    }
    let both = sa.intersection(&sb).count() as f64;
    let any = sa.union(&sb).count() as f64;
    if any == 0.0 { 0.0 } else { both / any }
}

/// Rank agent proposals into Top-K candidates by agreement cluster size, concrete edits, and confidence.
pub fn rank_top_k(proposals: &[AgentProposal], k: usize) -> Vec<RankedPick> {
    let mut used = vec![false; proposals.len()];
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for i in 0..proposals.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut group = vec![i];
        for j in (i + 1)..proposals.len() {
            if used[j] {
                continue;
            }
            let same_file = !proposals[i].files.is_empty()
                && proposals[i].files.iter().any(|f| proposals[j].files.contains(f));
            let sim = text_similarity(&proposals[i].proposal, &proposals[j].proposal);
            let code_sim = if same_file && !proposals[i].diff.is_empty() && !proposals[j].diff.is_empty() {
                text_similarity(
                    &extract_added_snippet(&proposals[i].diff),
                    &extract_added_snippet(&proposals[j].diff),
                )
            } else {
                0.0
            };
            if sim >= 0.30 || (same_file && (sim >= 0.14 || code_sim >= 0.22)) {
                used[j] = true;
                group.push(j);
            }
        }
        clusters.push(group);
    }

    let mut ranked: Vec<RankedPick> = clusters
        .into_iter()
        .enumerate()
        .map(|(idx, g)| {
            let best_i = *g
                .iter()
                .max_by_key(|&&i| proposals[i].confidence + if proposals[i].files.is_empty() { 0 } else { 15 })
                .unwrap();
            let avg_conf = g.iter().map(|&i| proposals[i].confidence as f64).sum::<f64>() / g.len() as f64;
            let has_code = g.iter().any(|&i| !proposals[i].files.is_empty());
            let score = (g.len() as f64) * 100.0 + avg_conf + if has_code { 15.0 } else { 0.0 };
            RankedPick {
                option: idx + 1,
                label: proposals[best_i].proposal.clone(),
                votes: g.len(),
                score,
                agents: g.iter().map(|&i| proposals[i].agent.clone()).collect(),
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.votes
            .cmp(&a.votes)
            .then(b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
    });
    for (idx, r) in ranked.iter_mut().enumerate() {
        r.option = idx + 1;
    }
    ranked.truncate(k.max(1));
    ranked
}

fn coordinator_label(c: &str) -> &'static str {
    match c.to_lowercase().as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" | "antigravity" | "agy" => "Antigravity (Gemini)",
        _ => "Auto",
    }
}

fn short_patch_error(who_or_file: &str, raw: &str) -> String {
    let base = Path::new(who_or_file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(who_or_file);
    if raw.contains("does not apply") || raw.contains("patch failed") {
        format!("Patch conflict on {base}")
    } else if raw.contains("already exists") {
        format!("File exists: {base}")
    } else {
        format!("Patch rejected on {base}")
    }
}

/// Inline up to 420 numbered lines (~18 KB) of `focus_file` right into the swarm prompt so
/// Codex, Claude, and Gemini can patch immediately on Turn 1 without wasting shell/read round-trips.
fn read_focus_file_excerpt(work_dir: &Path, focus_file: &str) -> String {
    let rel = focus_file.trim();
    if rel.is_empty() || rel.contains("..") {
        return String::new();
    }
    let path = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        work_dir.join(rel)
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return String::new();
    };
    let mut out = String::new();
    let mut total_lines = 0usize;
    let mut truncated = false;
    for (idx, line) in raw.lines().enumerate() {
        total_lines = idx + 1;
        if idx >= 420 || out.len() > 18_000 {
            truncated = true;
            break;
        }
        out.push_str(&format!("{:>4}: {line}\n", idx + 1));
    }
    if truncated {
        out.push_str(&format!("... (truncated after {total_lines} lines)\n"));
    }
    out
}

fn swarm_prompt(
    agent: &str,
    repo: &Path,
    req: &SwarmReq,
    shared_ctx: &str,
    focus_excerpt: &str,
    can_edit: bool,
    round: usize,
    quarrel_context: &str,
) -> String {
    let tool_rule = if agent == "codex" {
        "RULES: Be FAST (finish in <12s). Use the inlined target file below and apply your edit in ONE `apply_patch` call. Do NOT run builds/tests (`cargo`, `make`, `npm`, `git`) and do NOT re-read the file after `apply_patch` — Halo runs `cargo test` automatically."
    } else {
        "RULES: Be FAST (finish in <12s). NEVER run shell commands (`run_command`, `Bash`, `cargo`, `git`) — Halo runs `cargo test` automatically after your edit. Use the inlined target file below directly."
    };
    let mut s = format!(
        "You are {}, in Halo's fast 3-model ensemble (Codex, Claude, Gemini; Coordinator: {}) on {}.\n{}\n\n",
        label(agent),
        coordinator_label(&req.coordinator),
        repo.display(),
        tool_rule
    );
    if !shared_ctx.is_empty() {
        s.push_str(shared_ctx);
    }
    if !req.task.is_empty() {
        s.push_str(&format!("Task: {}\n", req.task));
    }
    if !req.focus_file.is_empty() {
        s.push_str(&format!("Target file: {}\n", req.focus_file));
    }
    if !focus_excerpt.is_empty() {
        s.push_str(&format!(
            "\n=== Current contents of {} (already loaded — edit directly) ===\n{}\n=== End of {} ===\n",
            req.focus_file, focus_excerpt, req.focus_file
        ));
    }
    if round >= 2 && !quarrel_context.is_empty() {
        s.push_str("\n=== ROUND 2 QUARREL — CONVERGE ON ONE SINGLE FIX ===\n");
        s.push_str(quarrel_context);
        s.push_str(
            "\nCRITICAL: We need >=2/3 Top-K consensus to accept code! Pick ONE of the Round 1 proposals above (adopt the strongest one or fix its bug) and implement that SAME agreed fix cleanly in your worktree. Do NOT invent a brand-new unrelated edit.\n",
        );
    }
    if can_edit {
        s.push_str(
            "\nEdit the target file directly in your isolated worktree (minimal compiling diff, no git commits, keep `#![forbid(unsafe_code)]` and exact parity).\n",
        );
    } else {
        s.push_str("\nRead-only review; give one short actionable decision.\n");
    }
    if req.write_in_editor {
        s.push_str("\nOptionally include one short fenced code block (<= 14 lines).\n");
    }
    s.push_str(
        "\nReply STRICTLY in 3 short lines (<= 12 words each):\n\
         PROPOSAL: <crisp summary of your edit>\n\
         CONFIDENCE: <1-100>\n\
         CRITIQUE: <optional <= 10-word rebuttal>\n\
         FACT: <one short reusable codebase fact>\n",
    );
    s
}

enum SwarmMsg {
    Status(String, String),
    Done(String, Result<AgentProposal, String>),
}

fn run_parallel_round<F: FnMut(&Value)>(
    round: usize,
    repo: &Path,
    req: &SwarmReq,
    zeus: bool,
    git_root: &Option<PathBuf>,
    base_commit: &Option<String>,
    can_edit_repo: bool,
    job_id: &str,
    quarrel_context: &str,
    on_event: &mut F,
) -> (Vec<AgentProposal>, Vec<Value>) {
    let (tx, rx) = mpsc::channel::<SwarmMsg>();
    let round_job = format!("{job_id}-r{round}");
    let agent_timeout_secs = if round == 1 { 40 } else { 42 };

    // Capture any uncommitted tracked edits in the person's active workspace so worktrees start
    // from the EXACT live code currently visible in VS Code / IDE (not stale HEAD!).
    let dirty_files: Vec<String> = git_root
        .as_ref()
        .and_then(|r| git::git(r, &["diff", "--name-only"]).ok())
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with(".halo/"))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    for agent in AGENTS {
        let tx = tx.clone();
        let repo = repo.to_path_buf();
        let req = req.clone();
        let round_job = round_job.clone();
        let git_root = git_root.clone();
        let base_commit = base_commit.clone();
        let dirty_files = dirty_files.clone();
        let quarrel_context = quarrel_context.to_string();

        std::thread::spawn(move || {
            let query = format!("{} {}", req.task, req.focus_file);
            let shared_ctx = memory::query_prompt_context(&repo, &query, agent, 8);

            let mut work_dir = repo.clone();
            let mut wt_cleanup: Option<(PathBuf, PathBuf, String)> = None;
            let mut effective_base = base_commit.clone();
            let mut access = Access::Read;

            if can_edit_repo {
                if let (Some(root), Some(base)) = (&git_root, &base_commit) {
                    let wt = git::worktree_path(root, &round_job, agent);
                    let branch = git::branch_name(&round_job, agent);
                    if git::add_worktree(root, &wt, &branch, base).is_ok() {
                        // Sync uncommitted live editor files into worktree and snapshot as local base.
                        if !dirty_files.is_empty() {
                            for rel in &dirty_files {
                                let src = root.join(rel);
                                let dst = wt.join(rel);
                                if src.is_file() {
                                    if let Some(par) = dst.parent() {
                                        let _ = std::fs::create_dir_all(par);
                                    }
                                    let _ = std::fs::copy(&src, &dst);
                                }
                            }
                            if let Ok(Some(synced_sha)) = git::commit_all(&wt, "Halo Base", "base", "Sync live workspace") {
                                effective_base = Some(synced_sha);
                            }
                        }
                        work_dir = wt.clone();
                        wt_cleanup = Some((root.clone(), wt, branch));
                        access = Access::Edit;
                    }
                }
            }

            if !req.focus_file.is_empty() {
                let _ = memory::claim(&repo, &format!("{}:{}", agent, req.focus_file), agent, &req.task);
            }

            let focus_excerpt = read_focus_file_excerpt(&work_dir, &req.focus_file);
            let prompt = swarm_prompt(
                agent,
                &repo,
                &req,
                &shared_ctx,
                &focus_excerpt,
                access == Access::Edit,
                round,
                &quarrel_context,
            );
            let opts = RunOpts { fast: true, timeout_secs: Some(agent_timeout_secs), ..Default::default() };
            let tx_st = tx.clone();
            let out = run_agent_stream(
                agent,
                access,
                &work_dir,
                &prompt,
                None,
                DEFAULT_GEMINI_MODELS[0],
                &format!("swarm-{agent}-r{round}-{}", new_id()),
                None,
                &opts,
                &mut |st| {
                    let _ = tx_st.send(SwarmMsg::Status(agent.to_string(), st.to_string()));
                },
            );

            let (proposal, confidence, facts, critique, editor_code) = parse_agent_output_full(&out.text);
            let mut files = Vec::new();
            let mut diff = String::new();
            let mut stat = String::new();

            if let Some((root, wt, branch)) = wt_cleanup {
                if let Some(base) = &effective_base {
                    if let Ok(Some(_)) = git::commit_all(&wt, label(agent), agent, "Halo ensemble candidate") {
                        files = git::changed_files(&wt, base);
                        diff = git::diff(&wt, base);
                        stat = git::shortstat(&wt, base);
                    }
                }
                git::remove_worktree(&root, &wt, &branch);
            }

            memory::release_claims(&repo, agent);

            let own_file = repo.join(".halo").join(format!("{agent}.md"));
            if !zeus {
                let state = if out.code != 0 && proposal.is_empty() {
                    "failed"
                } else if files.is_empty() {
                    "nochange"
                } else {
                    "ready"
                };
                let md = consensus::points_md(agent, &req.task, state, &files, &stat, &out.text, &[]);
                consensus::write_points(&repo, &round_job, agent, &md);
            }

            for f in &facts {
                memory::record_fact(
                    &repo,
                    if req.focus_file.is_empty() { "swarm" } else { &req.focus_file },
                    f,
                    label(agent),
                );
            }

            let failed = out.timed_out
                || (out.code != 0 && !out.text.to_uppercase().contains("PROPOSAL:"))
                || out.text.contains("no output produced");
            if failed || out.text.trim().is_empty() {
                let err_msg = out
                    .text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("timed out")
                    .chars()
                    .take(120)
                    .collect::<String>();
                let _ = tx.send(SwarmMsg::Done(agent.to_string(), Err(err_msg)));
            } else {
                let _ = tx.send(SwarmMsg::Done(
                    agent.to_string(),
                    Ok(AgentProposal {
                        agent: agent.to_string(),
                        proposal,
                        confidence,
                        facts,
                        files,
                        diff,
                        own_file,
                        critique,
                        editor_code,
                    }),
                ));
            }
        });
    }
    drop(tx);

    let mut deadline = Instant::now() + Duration::from_secs(agent_timeout_secs + 4);
    let mut proposals = Vec::new();
    let mut errors = Vec::new();
    let mut quorum_shortened = false;

    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(SwarmMsg::Status(agent, status)) => {
                on_event(&json!({ "event": "status", "round": round, "agent": agent, "status": status }));
            }
            Ok(SwarmMsg::Done(agent, Ok(p))) => {
                let (added, removed) = diff_stats(&p.diff);
                let diff_preview = compact_diff(&p.diff, 14);
                let hunks = extract_hunk_anchors(&p.diff, &agent);
                on_event(&json!({
                    "event": "proposal",
                    "round": round,
                    "agent": agent,
                    "proposal": p.proposal,
                    "critique": p.critique,
                    "confidence": p.confidence,
                    "files": p.files,
                    "added": added,
                    "removed": removed,
                    "diff_preview": diff_preview,
                    "hunks": hunks,
                    "own_file": p.own_file,
                }));
                proposals.push(p);
                // Early Top-K Quorum: once 2/3 models finish AND agree on Top-1 (with code if editing),
                // give the 3rd model a brief 6s grace window so Codex/others can finish cleanly without stalling!
                if !quorum_shortened && proposals.len() >= 2 && (proposals.len() + errors.len()) < AGENTS.len() {
                    let preview_top = rank_top_k(&proposals, 1);
                    let has_agreed_pair = preview_top.first().map(|r| r.votes >= 2).unwrap_or(false);
                    let has_diff = !can_edit_repo || proposals.iter().any(|x| !x.diff.is_empty());
                    if has_agreed_pair && has_diff {
                        quorum_shortened = true;
                        let early = Instant::now() + Duration::from_secs(6);
                        if early < deadline {
                            deadline = early;
                        }
                    }
                }
                if proposals.len() + errors.len() >= AGENTS.len() {
                    break;
                }
            }
            Ok(SwarmMsg::Done(agent, Err(err))) => {
                on_event(&json!({ "event": "error", "round": round, "agent": agent, "error": err }));
                errors.push(json!({ "agent": agent, "error": err }));
                if proposals.len() + errors.len() >= AGENTS.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (proposals, errors)
}

/// Apply code ONLY when Top-K consensus agrees (`top_k[0].votes >= 2` out of 3).
/// Applies the complete, atomic diff from the highest-confidence agreeing member of the Top-1
/// cluster (never slicing a multi-hunk edit into partial hunks that drop struct initializers or imports).
fn apply_agreed_top_k_patches(
    repo: &Path,
    proposals: &[AgentProposal],
    top_k: &[RankedPick],
    _top_k_limit: usize,
) -> (Vec<String>, Vec<Value>, Vec<Value>, Vec<String>, Option<String>) {
    let mut applied_files = Vec::new();
    let mut applied_hunks = Vec::new();
    let mut applied_diffs = Vec::new();
    let mut applied_patches = Vec::new();
    let mut apply_error: Option<String> = None;

    let Some(top1) = top_k.first() else {
        return (applied_files, applied_hunks, applied_diffs, applied_patches, apply_error);
    };
    // Strict Top-K acceptance rule: require >= 2 agreeing models before accepting code!
    if top1.votes < 2 {
        return (applied_files, applied_hunks, applied_diffs, applied_patches, apply_error);
    }

    // Prefer the highest-confidence complete atomic diff from the agreeing Top-1 cluster.
    let mut candidates: Vec<&AgentProposal> = proposals
        .iter()
        .filter(|p| !p.diff.is_empty() && top1.agents.iter().any(|a| a == &p.agent))
        .collect();
    candidates.sort_by(|a, b| b.confidence.cmp(&a.confidence));

    for p in candidates {
        let mut patch = p.diff.clone();
        if !patch.ends_with('\n') {
            patch.push('\n');
        }
        let pfile = std::env::temp_dir().join(format!("halo-sw-top1-{}-{}.patch", std::process::id(), now_ms()));
        if std::fs::write(&pfile, &patch).is_ok() {
            let ps = pfile.to_string_lossy().to_string();
            match git::git(repo, &["apply", "--check", &ps]) {
                Ok(_) => {
                    let mut befores: Vec<(String, Option<PathBuf>)> = Vec::new();
                    for f in &p.files {
                        befores.push((f.clone(), save_before_snapshot(repo, f)));
                    }
                    if git::git(repo, &["apply", &ps]).is_ok() {
                        let hunks = extract_hunk_anchors(&patch, &p.agent);
                        let (added, removed) = diff_stats(&patch);
                        applied_files.extend(p.files.clone());
                        for (f, before) in befores {
                            let line = hunks
                                .iter()
                                .find(|h| h["file"].as_str() == Some(f.as_str()))
                                .and_then(|h| h["line"].as_u64())
                                .unwrap_or(1);
                            let after_path = repo.join(&f);
                            let (start_line, old_end_line, rem_lines, add_lines) =
                                compute_line_change(before.as_deref(), &after_path);
                            let stream_hunks = extract_stream_hunks(&patch, &f);
                            applied_diffs.push(json!({
                                "file": f,
                                "line": (start_line + 1).max(line as usize),
                                "start_line": start_line,
                                "old_end_line": old_end_line,
                                "removed_lines": rem_lines,
                                "added_lines": add_lines,
                                "stream_hunks": stream_hunks,
                                "before": before.as_ref().map(|b| b.to_string_lossy().to_string()).unwrap_or_default(),
                                "after": after_path.to_string_lossy().to_string(),
                                "agent": p.agent,
                                "added": added,
                                "removed": removed,
                                "patch": compact_diff(&patch, 18),
                            }));
                        }
                        applied_hunks.extend(hunks);
                        applied_patches.push(patch);
                        apply_error = None;
                        let _ = std::fs::remove_file(&pfile);
                        break;
                    }
                }
                Err(e) => {
                    apply_error = Some(short_patch_error(p.files.first().map(|s| s.as_str()).unwrap_or(&p.agent), &e));
                }
            }
            let _ = std::fs::remove_file(&pfile);
        }
    }
    (applied_files, applied_hunks, applied_diffs, applied_patches, apply_error)
}

fn rollback_patches(repo: &Path, patches: &[String]) {
    for patch in patches.iter().rev() {
        let pfile = std::env::temp_dir().join(format!("halo-sw-rb-{}-{}.patch", std::process::id(), now_ms()));
        if std::fs::write(&pfile, patch).is_ok() {
            let ps = pfile.to_string_lossy().to_string();
            let _ = git::git(repo, &["apply", "-R", &ps]);
            let _ = std::fs::remove_file(&pfile);
        }
    }
}

/// Fast 3-model ensemble with strict Top-K agreement acceptance & live Round 2 Debug Quarrel:
/// - Round 1 runs Codex, Claude, Gemini in parallel with early 2/3 Top-K quorum.
/// - Code is accepted ONLY when >= 2 models agree under Top-K AND `cargo test` passes.
/// - On disagreement or build failure, runs 1 fast Round 2 Debug Quarrel; rolls back cleanly if still unagreed/broken.
pub fn run_stream<F: FnMut(&Value)>(req: SwarmReq, mut on_event: F) -> Value {
    let repo = repo_dir(&req.repo);
    let zeus = is_zeus_repo(&repo);
    let git_root = git::repo_root(&repo).ok();
    let base_commit = git_root
        .as_ref()
        .and_then(|r| git::git(r, &["rev-parse", "HEAD"]).ok());
    let can_edit_repo = req.allow_edits && !zeus && git_root.is_some() && base_commit.is_some();

    let pending = memory::pending_mentions(&repo);
    let mention_ids: Vec<String> = pending.iter().map(|m| m.id.clone()).collect();
    if !req.task_fp.is_empty() {
        memory::mark_swarm_task_handled(&repo, &req.task_fp);
    }

    let job_id = format!("sw{}", new_id());
    let (mut proposals, mut errors) = run_parallel_round(
        1,
        &repo,
        &req,
        zeus,
        &git_root,
        &base_commit,
        can_edit_repo,
        &job_id,
        "",
        &mut on_event,
    );

    let mut top_k = rank_top_k(&proposals, req.top_k);
    let mut agreed_votes = top_k.first().map(|r| r.votes).unwrap_or(0);
    let mut winner_agent = top_k.first().and_then(|r| r.agents.first()).cloned();

    // Top-K Acceptance Rule (Round 1): apply ONLY when >= 2 models agree!
    let (mut applied_files, mut applied_hunks, mut applied_diffs, mut applied_patches, apply_err) = if can_edit_repo && agreed_votes >= 2 {
        apply_agreed_top_k_patches(&repo, &proposals, &top_k, req.top_k)
    } else {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), None)
    };
    if !applied_diffs.is_empty() {
        on_event(&json!({ "event": "applied", "round": 1, "diffs": applied_diffs }));
    }

    // Verify build/tests whenever agreed edits landed.
    let mut verify = if !applied_files.is_empty() {
        for a in AGENTS {
            on_event(&json!({ "event": "status", "round": 1, "agent": a, "status": "testing…" }));
        }
        let v = verify_repo(&repo);
        on_event(&json!({ "event": "verify", "round": 1, "ok": v.ok, "ran": v.ran, "summary": v.summary }));
        v
    } else {
        VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() }
    };

    let split_disagreement = proposals.len() >= 2 && agreed_votes < 2;
    let mut quarrel_rounds: usize = 1;
    let mut quarrel_reason = String::new();

    if req.quarrel_on_error && (!verify.ok || apply_err.is_some() || split_disagreement) && !proposals.is_empty() {
        quarrel_rounds = 2;
        quarrel_reason = if !verify.ok {
            format!("Build failed: {}", verify.summary)
        } else if let Some(ref e) = apply_err {
            e.clone()
        } else {
            "Split votes — converging Top-K".into()
        };

        if !verify.ok && !applied_patches.is_empty() {
            rollback_patches(&repo, &applied_patches);
            on_event(&json!({ "event": "rollback", "round": 1, "files": applied_files, "reason": verify.summary }));
            applied_files.clear();
            applied_hunks.clear();
            applied_diffs.clear();
            applied_patches.clear();
        }

        let prior_json: Vec<Value> = proposals
            .iter()
            .map(|p| {
                json!({
                    "agent": p.agent,
                    "proposal": p.proposal,
                    "confidence": p.confidence,
                    "files": p.files,
                })
            })
            .collect();
        on_event(&json!({
            "event": "quarrel",
            "round": 2,
            "reason": quarrel_reason,
            "coordinator": req.coordinator,
            "prior": prior_json,
        }));

        let leading = top_k.first().map(|r| r.label.as_str()).unwrap_or("");
        let mut qctx = format!(
            "Reason: {quarrel_reason}\nLeading Round 1 proposal: {leading}\nIMPORTANT: Your worktree already reflects the current clean workspace. Adopt the strongest Round 1 proposal (or fix its exact error) so >=2/3 models agree on the SAME change!\nRound 1 stances:\n"
        );
        for p in &proposals {
            qctx.push_str(&format!("- {} ({}%): {}\n", label(&p.agent), p.confidence, p.proposal));
        }
        if !verify.stderr.is_empty() {
            qctx.push_str(&format!("\nCompiler error:\n{}\n", verify.stderr));
        }
        if let Some(ref e) = apply_err {
            qctx.push_str(&format!("\nPatch issue: {e}\n"));
        }

        let (r2_props, r2_errs) = run_parallel_round(
            2,
            &repo,
            &req,
            zeus,
            &git_root,
            &base_commit,
            can_edit_repo,
            &job_id,
            &qctx,
            &mut on_event,
        );
        if !r2_props.is_empty() {
            proposals = r2_props;
            errors = r2_errs;
            top_k = rank_top_k(&proposals, req.top_k);
            agreed_votes = top_k.first().map(|r| r.votes).unwrap_or(0);
            winner_agent = top_k.first().and_then(|r| r.agents.first()).cloned();

            // Final Top-K Agreement Rule: accept code ONLY if >= 2 models now agree AND verify passes!
            if can_edit_repo && agreed_votes >= 2 {
                if !applied_patches.is_empty() {
                    rollback_patches(&repo, &applied_patches);
                }
                let (f2, h2, d2, p2, _e2) = apply_agreed_top_k_patches(&repo, &proposals, &top_k, req.top_k);
                applied_files = f2;
                applied_hunks = h2;
                applied_diffs = d2;
                applied_patches = p2;

                if !applied_diffs.is_empty() {
                    on_event(&json!({ "event": "applied", "round": 2, "diffs": applied_diffs }));
                }
                if !applied_files.is_empty() {
                    for a in AGENTS {
                        on_event(&json!({ "event": "status", "round": 2, "agent": a, "status": "testing…" }));
                    }
                    verify = verify_repo(&repo);
                    on_event(&json!({ "event": "verify", "round": 2, "ok": verify.ok, "ran": verify.ran, "summary": verify.summary }));
                    if !verify.ok {
                        rollback_patches(&repo, &applied_patches);
                        on_event(&json!({ "event": "rollback", "round": 2, "files": applied_files, "reason": verify.summary }));
                        applied_files.clear();
                        applied_hunks.clear();
                        applied_diffs.clear();
                    }
                }
            }
        }
    }

    let accepted = agreed_votes >= 2 && verify.ok;

    let editor_code = if accepted {
        winner_agent
            .as_deref()
            .and_then(|w| proposals.iter().find(|p| p.agent == w))
            .or_else(|| proposals.first())
            .map(|p| {
                if !p.editor_code.is_empty() {
                    p.editor_code.clone()
                } else if applied_files.is_empty() && !p.diff.is_empty() {
                    extract_added_snippet(&p.diff)
                } else {
                    String::new()
                }
            })
            .unwrap_or_default()
    } else {
        String::new()
    };

    let summary = top_k
        .first()
        .map(|r| {
            format!(
                "{} · Top-1 ({}/{}): {}",
                if accepted { "ACCEPTED" } else { "HELD" },
                r.votes,
                proposals.len().max(1),
                r.label
            )
        })
        .unwrap_or_else(|| "No swarm consensus".into());
    memory::record_decision(
        &repo,
        if req.task_fp.is_empty() { &req.task } else { &req.task_fp },
        if req.task.is_empty() { "Ensemble assist" } else { &req.task },
        top_k.clone(),
        if accepted { top_k.first().map(|r| r.option) } else { None },
        &summary,
    );
    if !mention_ids.is_empty() {
        memory::mark_mentions_handled(&repo, &mention_ids);
    }

    if !zeus {
        let mut md = format!(
            "\n## Ensemble · {} (Coordinator: {})\n\n**Task:** {}\n**Verdict:** {}\n\n",
            if req.app.is_empty() { "editor" } else { &req.app },
            coordinator_label(&req.coordinator),
            if req.task.is_empty() { "Active assist" } else { &req.task },
            if accepted { format!("ACCEPTED (Top-1 {agreed_votes}/{} agree)", proposals.len().max(1)) } else { "NOT ACCEPTED (no Top-K agreement)".into() }
        );
        if quarrel_rounds >= 2 {
            md.push_str(&format!("**Debug quarrel (Round 2):** {quarrel_reason}\n\n"));
        }
        for r in &top_k {
            let who: Vec<&str> = r.agents.iter().map(|a| label(a)).collect();
            md.push_str(&format!("- **Top-{}** ({} · {:.0} pts): {}\n", r.option, who.join(" + "), r.score, r.label));
        }
        if !applied_files.is_empty() {
            md.push_str(&format!("\n**Accepted verified edits:** {}\n", applied_files.join(", ")));
        }
        if verify.ran {
            md.push_str(&format!("**Verification:** {} ({})\n", if verify.ok { "PASS" } else { "FAIL" }, verify.summary));
        }
        trio::append(&repo, &md);
    }

    let result = json!({
        "accepted": accepted,
        "agreed_votes": agreed_votes,
        "top_k": top_k,
        "winner": winner_agent,
        "coordinator": req.coordinator,
        "applied": applied_files,
        "applied_hunks": applied_hunks,
        "applied_diffs": applied_diffs,
        "editor_code": editor_code,
        "quarrel_rounds": quarrel_rounds,
        "quarrel_reason": quarrel_reason,
        "verify": {
            "ok": verify.ok,
            "ran": verify.ran,
            "summary": verify.summary,
        },
        "proposals": proposals.iter().map(|p| json!({
            "agent": p.agent,
            "proposal": p.proposal,
            "critique": p.critique,
            "confidence": p.confidence,
            "files": p.files,
            "own_file": p.own_file,
        })).collect::<Vec<_>>(),
        "errors": errors,
        "memory": memory::summary_json(&repo),
    });
    on_event(&json!({
        "event": "topk",
        "accepted": accepted,
        "agreed_votes": agreed_votes,
        "top_k": result["top_k"],
        "winner": winner_agent,
        "applied": applied_files,
        "verify": result["verify"],
        "quarrel_rounds": quarrel_rounds,
    }));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_prompt_inlines_focus_file_and_direct_apply_patch_hint() {
        let req = SwarmReq {
            repo: "/tmp/demo".into(),
            task: "Add overflow check".into(),
            focus_file: "src/lib.rs".into(),
            app: "VS Code".into(),
            top_k: 2,
            allow_edits: true,
            task_fp: String::new(),
            coordinator: "antigravity".into(),
            quarrel_on_error: true,
            write_in_editor: false,
            allow_single_verified: false,
        };
        let p = swarm_prompt("codex", Path::new("/tmp/demo"), &req, "", "   1: pub fn add(a: i32, b: i32) -> i32 { a + b }\n", true, 1, "");
        assert!(p.contains("ONE `apply_patch` call"));
        assert!(p.contains("Current contents of src/lib.rs"));
        assert!(p.contains("pub fn add(a: i32, b: i32)"));
    }

    #[test]
    fn zeus_repo_is_protected() {
        assert!(is_zeus_repo(Path::new("/Users/me/Zeus")));
        assert!(is_zeus_repo(Path::new("/Users/me/zeus-app/sub")));
        assert!(is_zeus_repo(Path::new(r"C:\Users\me\zeus-app\sub")));
        assert!(!is_zeus_repo(Path::new("/Users/me/Agent-dock/halo")));
    }

    #[test]
    fn ranks_top_k_by_agreement_then_confidence() {
        let props = vec![
            AgentProposal {
                agent: "claude".into(),
                proposal: "Cache AX tree with AXObserver and 250ms debounce".into(),
                confidence: 88,
                facts: vec![],
                files: vec!["shell/trio.m".into()],
                diff: String::new(),
                own_file: PathBuf::from(".halo/claude.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "codex".into(),
                proposal: "Use AXObserver cache with debounce on window changes".into(),
                confidence: 82,
                facts: vec![],
                files: vec!["shell/trio.m".into()],
                diff: String::new(),
                own_file: PathBuf::from(".halo/codex.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "gemini".into(),
                proposal: "Poll every 200ms with a background thread".into(),
                confidence: 95,
                facts: vec![],
                files: vec![],
                diff: String::new(),
                own_file: PathBuf::from(".halo/gemini.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
        ];
        let top2 = rank_top_k(&props, 2);
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].votes, 2);
        assert!(top2[0].agents.contains(&"claude".to_string()));
        assert!(top2[0].agents.contains(&"codex".to_string()));
        assert_eq!(top2[1].votes, 1);
    }

    #[test]
    fn parses_structured_swarm_output() {
        let raw = "PROPOSAL: Split kinematics into a 60fps spring solver\nCONFIDENCE: 91\nCRITIQUE: Avoid cloning slice in hot loop\nFACT: ACCursorView uses flipped coordinates with tip at (11,11)\n```rust\npub fn fast_sum(xs: &[u64]) -> u64 { xs.iter().sum() }\n```\n";
        let (p, c, facts, critique, code) = parse_agent_output_full(raw);
        assert!(p.contains("60fps spring solver"));
        assert_eq!(c, 91);
        assert_eq!(facts.len(), 1);
        assert!(facts[0].contains("flipped coordinates"));
        assert!(critique.contains("cloning slice"));
        assert!(code.contains("pub fn fast_sum"));
        let (p2, c2, f2) = parse_agent_output(raw);
        assert_eq!(p2, p);
        assert_eq!(c2, c);
        assert_eq!(f2, facts);
    }

    #[test]
    fn extracts_diff_hunk_anchors() {
        let diff = "diff --git a/rust/crates/core/src/lib.rs b/rust/crates/core/src/lib.rs\n--- a/rust/crates/core/src/lib.rs\n+++ b/rust/crates/core/src/lib.rs\n@@ -40,3 +42,5 @@ pub fn tick() {\n-    let x = 0;\n+    let x = 1;\n+    let y = 2;\n";
        let anchors = extract_hunk_anchors(diff, "claude");
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0]["file"], "rust/crates/core/src/lib.rs");
        assert_eq!(anchors[0]["line"], 42);
        assert_eq!(anchors[0]["agent"], "claude");
        let (a, r) = diff_stats(diff);
        assert_eq!((a, r), (2, 1));
        let preview = compact_diff(diff, 10);
        assert!(preview.contains("+    let x = 1;"));
        assert!(preview.contains("-    let x = 0;"));
    }
}
