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

use crate::agents::{label, run_agent_stream_cancellable, Access, RunOpts, AGENTS, DEFAULT_GEMINI_MODELS};
use crate::consensus;
use crate::coordinator::{self, ExecutionLane, RouteContext, SplitCandidate, SplitContext, SplitResolution};
use crate::freefall;
use crate::git;
use crate::harness::WarmPool;
use crate::ledger::{self, LedgerEvent};
use crate::memory::{self, RankedPick};
use crate::trio;
use crate::util::{find_on_path, fnv1a_hex, hide_console, home, new_id, now_ms, run_lines, CancelToken};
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

fn verify_repo_in_dir(work_dir: &Path, shared_target_dir: Option<&Path>, touched_files: &[String]) -> VerifyResult {
    let cargo = home()
        .join(".cargo")
        .join("bin")
        .join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
    let cargo_bin = if cargo.is_file() {
        cargo
    } else {
        find_on_path("cargo").unwrap_or_else(|| PathBuf::from("cargo"))
    };

    let nested_rust = work_dir.join("rust/Cargo.toml");
    let root_rust = work_dir.join("Cargo.toml");
    let manifest = if nested_rust.is_file() {
        Some(nested_rust)
    } else if root_rust.is_file() {
        Some(root_rust)
    } else {
        None
    };

    if let Some(manifest_path) = manifest {
        let mut cmd = Command::new(&cargo_bin);
        hide_console(&mut cmd);
        if let Some(target_dir) = shared_target_dir {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        cmd.current_dir(work_dir)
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

        return VerifyResult {
            ok: false,
            ran: true,
            summary: short_reason,
            stderr: snippet.chars().take(1200).collect(),
        };
    }

    // Polyglot fallback: Go repos when `.go` files are modified.
    if work_dir.join("go.mod").is_file() && touched_files.iter().any(|f| f.ends_with(".go")) {
        if let Some(go_bin) = find_on_path("go") {
            let mut cmd = Command::new(go_bin);
            hide_console(&mut cmd);
            cmd.current_dir(work_dir).args(["test", "./..."]);
            let out = run_lines(cmd, Duration::from_secs(45), None, &mut |_| {});
            if out.code == 0 && !out.timed_out {
                return VerifyResult { ok: true, ran: true, summary: "go test passed".into(), stderr: String::new() };
            }
            let snippet: String = out.text.lines().take(16).collect::<Vec<_>>().join("\n");
            return VerifyResult {
                ok: false,
                ran: true,
                summary: snippet.lines().next().unwrap_or("go test failed").chars().take(140).collect(),
                stderr: snippet.chars().take(1200).collect(),
            };
        }
    }

    VerifyResult {
        ok: true,
        ran: false,
        summary: "no build check configured".into(),
        stderr: String::new(),
    }
}

/// Apply and verify `patch` inside an isolated shadow worktree (`wt-verify` + shared `CARGO_TARGET_DIR`)
/// synced to `repo`'s exact live dirty workspace. The user's live workspace is NEVER touched during verification!
fn verify_patch_in_shadow(
    repo: &Path,
    base_commit: &str,
    dirty: &git::DirtyWorkspace,
    patch: &str,
    touched_files: &[String],
) -> (bool, Option<String>, VerifyResult) {
    let mut normalized_patch = patch.to_string();
    if !normalized_patch.ends_with('\n') {
        normalized_patch.push('\n');
    }
    let target_dir = git::shared_cargo_target_dir(repo);
    let first_file = touched_files.first().map(|s| s.as_str()).unwrap_or("patch");

    match git::with_shadow_worktree(repo, base_commit, dirty, |shadow_wt| {
        let pfile = std::env::temp_dir().join(format!("halo-shadow-ver-{}-{}.patch", std::process::id(), now_ms()));
        if let Err(e) = std::fs::write(&pfile, &normalized_patch) {
            return (
                false,
                Some(format!("Patch write error: {e}")),
                VerifyResult { ok: false, ran: false, summary: "patch write failed".into(), stderr: e.to_string() },
            );
        }
        let ps = pfile.to_string_lossy().to_string();
        let check = git::git(shadow_wt, &["apply", "--check", &ps]);
        if let Err(e) = check {
            let _ = std::fs::remove_file(&pfile);
            return (
                false,
                Some(short_patch_error(first_file, &e)),
                VerifyResult { ok: false, ran: false, summary: short_patch_error(first_file, &e), stderr: e },
            );
        }
        let apply = git::git(shadow_wt, &["apply", &ps]);
        let _ = std::fs::remove_file(&pfile);
        if let Err(e) = apply {
            return (
                false,
                Some(short_patch_error(first_file, &e)),
                VerifyResult { ok: false, ran: false, summary: short_patch_error(first_file, &e), stderr: e },
            );
        }
        let vr = verify_repo_in_dir(shadow_wt, Some(&target_dir), touched_files);
        (true, None, vr)
    }) {
        Ok(res) => res,
        Err(e) => (
            false,
            Some(format!("Shadow verify setup failed: {e}")),
            VerifyResult { ok: false, ran: false, summary: "shadow verify unavailable".into(), stderr: e },
        ),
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

/// Whether two agent proposals genuinely agree:
/// - When BOTH have real unified diffs, real hunk/line agreement (`consensus::diff_agreement`) is
///   authoritative — conflicting code changes never cluster on prose overlap alone, and matching
///   code fixes cluster even when phrased differently!
/// - When ONE has a code diff and the other does not, they do not merge into a code cluster.
/// - When NEITHER has a code diff (read-only analysis/reviews), falls back to proposal text similarity.
fn proposals_agree(a: &AgentProposal, b: &AgentProposal) -> (bool, f64) {
    let a_has_diff = !a.diff.trim().is_empty();
    let b_has_diff = !b.diff.trim().is_empty();
    if a_has_diff && b_has_diff {
        let da = consensus::diff_agreement(&a.diff, &b.diff);
        return (da.agrees, da.score);
    }
    if a_has_diff != b_has_diff {
        return (false, 0.0);
    }
    let same_file = !a.files.is_empty() && a.files.iter().any(|f| b.files.contains(f));
    let sim = text_similarity(&a.proposal, &b.proposal);
    let agrees = sim >= 0.30 || (same_file && sim >= 0.18);
    (agrees, sim)
}

/// Rank agent proposals into Top-K candidates by real diff/hunk agreement (for code edits)
/// or summary similarity (for read-only reviews), weighted by cluster size, medoid centrality, and confidence.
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
            let (agrees, _) = proposals_agree(&proposals[i], &proposals[j]);
            if agrees {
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
            // Pick cluster medoid (highest mean pairwise agreement within cluster, then confidence + concrete diff).
            let best_i = *g
                .iter()
                .max_by(|&&x, &&y| {
                    let cx: f64 = g
                        .iter()
                        .filter(|&&m| m != x)
                        .map(|&m| proposals_agree(&proposals[x], &proposals[m]).1)
                        .sum();
                    let cy: f64 = g
                        .iter()
                        .filter(|&&m| m != y)
                        .map(|&m| proposals_agree(&proposals[y], &proposals[m]).1)
                        .sum();
                    let bx = cx * 100.0 + proposals[x].confidence as f64 + if proposals[x].diff.is_empty() { 0.0 } else { 15.0 };
                    let by = cy * 100.0 + proposals[y].confidence as f64 + if proposals[y].diff.is_empty() { 0.0 } else { 15.0 };
                    bx.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap();
            let avg_conf = g.iter().map(|&i| proposals[i].confidence as f64).sum::<f64>() / g.len() as f64;
            let has_code = g.iter().any(|&i| !proposals[i].diff.is_empty() || !proposals[i].files.is_empty());
            let score = (g.len() as f64) * 100.0 + avg_conf + if has_code { 15.0 } else { 0.0 };
            // Put the medoid agent first so downstream winner selection naturally prefers the medoid!
            let mut agents: Vec<String> = vec![proposals[best_i].agent.clone()];
            for &m in &g {
                if m != best_i {
                    agents.push(proposals[m].agent.clone());
                }
            }
            RankedPick {
                option: idx + 1,
                label: proposals[best_i].proposal.clone(),
                votes: g.len(),
                score,
                agents,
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

/// Read raw exact contents of `focus_file` (no line-number prefixes that break patch matching).
fn read_focus_file_raw(work_dir: &Path, focus_file: &str) -> Option<(String, usize)> {
    let rel = focus_file.trim();
    if rel.is_empty() || rel.contains("..") {
        return None;
    }
    let path = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        work_dir.join(rel)
    };
    let raw = std::fs::read_to_string(&path).ok()?;
    let lines = raw.lines().count();
    Some((raw, lines))
}

/// Inline up to 420 lines (~18 KB) of `focus_file` right into the swarm prompt without line-number
/// prefixes so Codex `apply_patch`, Claude, and Gemini match context lines verbatim on Turn 1.
fn read_focus_file_excerpt(work_dir: &Path, focus_file: &str) -> String {
    let Some((raw, _)) = read_focus_file_raw(work_dir, focus_file) else {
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
        out.push_str(line);
        out.push('\n');
    }
    if truncated {
        out.push_str(&format!("... (truncated after {total_lines} lines)\n"));
    }
    out
}

/// Lane-1 zero-worktree single-turn structured patch prompt:
/// Runs with tools disabled over warm persistent sessions — 1 LLM turn, zero tool round-trips,
/// zero git worktrees — emitting `<<<SEARCH / === / >>>REPLACE` blocks applied in memory.
fn lane1_patch_prompt(
    agent: &str,
    repo: &Path,
    req: &SwarmReq,
    shared_ctx: &str,
    raw_file: &str,
    round: usize,
    quarrel_context: &str,
) -> String {
    let mut s = format!(
        "You are {}, in Halo's fast single-turn 3-model ensemble (Codex, Claude, Gemini; Coordinator: {}) on {}.\n\
         RULES: Be FAST (1 single turn, NO tools). Produce a minimal, compiling edit to `{}` using exact SEARCH/REPLACE block(s). Halo applies and runs tests automatically.\n\n",
        label(agent),
        coordinator_label(&req.coordinator),
        repo.display(),
        req.focus_file,
    );
    if !shared_ctx.is_empty() {
        s.push_str(shared_ctx);
    }
    if !req.task.is_empty() {
        s.push_str(&format!("Task: {}\n", req.task));
    }
    s.push_str(&format!(
        "Target file: {}\n\n=== Exact current contents of {} ===\n{}\n=== End of {} ===\n",
        req.focus_file, req.focus_file, raw_file, req.focus_file
    ));
    if round >= 2 && !quarrel_context.is_empty() {
        s.push_str("\n=== ROUND 2 QUARREL — CONVERGE ON ONE SINGLE VERIFIED FIX ===\n");
        s.push_str(quarrel_context);
        s.push_str(
            "\nCRITICAL: Adopt the strongest Round 1 fix (or fix its exact error) so >=2/3 models agree on the SAME edit.\n",
        );
    }
    s.push_str(
        "\nReply with concise metadata lines followed by one or more EXACT SEARCH/REPLACE blocks \
         (every line inside <<<SEARCH must appear verbatim and uniquely in the file above):\n\
         PROPOSAL: <crisp <=12-word summary of your edit>\n\
         CONFIDENCE: <1-100>\n\
         CRITIQUE: <optional <=10-word note>\n\
         FACT: <one short reusable codebase fact>\n\
         <<<SEARCH\n\
         <exact lines from target file>\n\
         ===\n\
         <exact replacement lines>\n\
         >>>REPLACE\n",
    );
    s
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

fn quorum_grace_duration() -> Duration {
    let ms = std::env::var("HALO_QUORUM_GRACE_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Duration::from_millis(ms)
}

#[allow(clippy::too_many_arguments)]
fn run_parallel_round<F: FnMut(&Value)>(
    round: usize,
    lane: ExecutionLane,
    repo: &Path,
    req: &SwarmReq,
    zeus: bool,
    git_root: &Option<PathBuf>,
    base_commit: &Option<String>,
    dirty: &git::DirtyWorkspace,
    repo_tree_oid: &str,
    task_hash: &str,
    can_edit_repo: bool,
    job_id: &str,
    quarrel_context: &str,
    on_event: &mut F,
) -> (Vec<AgentProposal>, Vec<Value>) {
    let (tx, rx) = mpsc::channel::<SwarmMsg>();
    let cancel = CancelToken::new();
    let round_job = format!("{job_id}-r{round}");
    let agent_timeout_secs: u64 = match lane {
        ExecutionLane::Lane0Vote => 25,
        ExecutionLane::Lane1SingleFilePatch => if round == 1 { 26 } else { 28 },
        ExecutionLane::Lane2Worktree => if round == 1 { 36 } else { 38 },
    };

    // For Lane 1, capture exact focus file content once (zero worktrees needed for agents!).
    let lane1_base: Option<String> = if lane == ExecutionLane::Lane1SingleFilePatch {
        let base_root = git_root.as_deref().unwrap_or(repo);
        read_focus_file_raw(base_root, &req.focus_file).map(|(raw, _)| raw)
    } else {
        None
    };

    let mut handles = Vec::with_capacity(AGENTS.len());

    for agent in AGENTS {
        let tx = tx.clone();
        let cancel_worker = cancel.clone();
        let repo = repo.to_path_buf();
        let req = req.clone();
        let job_id_owned = job_id.to_string();
        let round_job = round_job.clone();
        let git_root = git_root.clone();
        let base_commit = base_commit.clone();
        let dirty = dirty.clone();
        let repo_tree_oid = repo_tree_oid.to_string();
        let task_hash = task_hash.to_string();
        let quarrel_context = quarrel_context.to_string();
        let lane1_base = lane1_base.clone();

        let handle = std::thread::spawn(move || {
            let worker_started = Instant::now();
            let query = format!("{} {}", req.task, req.focus_file);
            let shared_ctx = memory::query_prompt_context(&repo, &query, agent, 8);

            let mut work_dir = repo.clone();
            let mut wt_cleanup: Option<(PathBuf, PathBuf, String)> = None;
            let mut effective_base = base_commit.clone();
            let mut access = Access::Read;
            let mut no_tools = false;

            match lane {
                ExecutionLane::Lane0Vote => {
                    access = Access::Read;
                    no_tools = true;
                }
                ExecutionLane::Lane1SingleFilePatch => {
                    // Zero worktrees, zero tools — single structured LLM turn!
                    access = Access::Read;
                    no_tools = true;
                }
                ExecutionLane::Lane2Worktree => {
                    if can_edit_repo {
                        if let (Some(root), Some(base)) = (&git_root, &base_commit) {
                            let wt = git::worktree_path(root, &round_job, agent);
                            let branch = git::branch_name(&round_job, agent);
                            if git::add_worktree(root, &wt, &branch, base).is_ok() {
                                // Sync exact live workspace (modified, staged, untracked, AND deleted files).
                                if let Ok(Some(synced_sha)) = git::sync_dirty_workspace(root, &wt, &dirty) {
                                    effective_base = Some(synced_sha);
                                }
                                work_dir = wt.clone();
                                wt_cleanup = Some((root.clone(), wt, branch));
                                access = Access::Edit;
                            }
                        }
                    }
                }
            }

            if !req.focus_file.is_empty() && !cancel_worker.is_cancelled() {
                let _ = memory::claim(&repo, &format!("{}:{}", agent, req.focus_file), agent, &req.task);
            }

            let prompt = if lane == ExecutionLane::Lane1SingleFilePatch {
                let raw = lane1_base.as_deref().unwrap_or("");
                lane1_patch_prompt(agent, &repo, &req, &shared_ctx, raw, round, &quarrel_context)
            } else {
                let focus_excerpt = read_focus_file_excerpt(&work_dir, &req.focus_file);
                swarm_prompt(
                    agent,
                    &repo,
                    &req,
                    &shared_ctx,
                    &focus_excerpt,
                    access == Access::Edit,
                    round,
                    &quarrel_context,
                )
            };

            let opts = RunOpts {
                fast: true,
                no_tools,
                timeout_secs: Some(agent_timeout_secs),
                // Share session_key across rounds of the same job so Round 2 hits warm Claude KV cache.
                session_key: Some(format!("{job_id_owned}-{agent}")),
                ..Default::default()
            };
            let tx_st = tx.clone();
            let out = run_agent_stream_cancellable(
                agent,
                access,
                &work_dir,
                &prompt,
                None,
                DEFAULT_GEMINI_MODELS[0],
                &format!("swarm-{agent}-r{round}-{}", new_id()),
                None,
                &opts,
                Some(&cancel_worker),
                &mut |st| {
                    if !cancel_worker.is_cancelled() {
                        let _ = tx_st.send(SwarmMsg::Status(agent.to_string(), st.to_string()));
                    }
                },
            );

            // Always clean up worktree and release claims — even on cancellation!
            let mut files = Vec::new();
            let mut diff = String::new();
            let mut stat = String::new();

            if let Some((root, wt, branch)) = wt_cleanup {
                if !out.cancelled && !cancel_worker.is_cancelled() {
                    if let Some(base) = &effective_base {
                        if let Ok(Some(_)) = git::commit_all(&wt, label(agent), agent, "Halo ensemble candidate") {
                            files = git::changed_files(&wt, base);
                            diff = git::diff(&wt, base);
                            stat = git::shortstat(&wt, base);
                        }
                    }
                }
                git::remove_worktree(&root, &wt, &branch);
            } else if lane == ExecutionLane::Lane1SingleFilePatch && !out.cancelled && !cancel_worker.is_cancelled() {
                if let Some(base_raw) = lane1_base.as_deref() {
                    if let Some(updated) = consensus::apply_structured_patch(base_raw, &out.text) {
                        let generated = consensus::unified_diff_single_file(&req.focus_file, base_raw, &updated);
                        if !generated.trim().is_empty() {
                            let (a, r) = diff_stats(&generated);
                            files = vec![req.focus_file.clone()];
                            diff = generated;
                            stat = format!("1 file changed, {a} insertions(+), {r} deletions(-)");
                        }
                    }
                }
            }

            memory::release_claims(&repo, agent);

            if out.cancelled || cancel_worker.is_cancelled() {
                return;
            }

            let (proposal, confidence, facts, critique, editor_code) = parse_agent_output_full(&out.text);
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

            let step_key = format!("{repo_tree_oid}:{task_hash}:{agent}:{}:r{round}", lane.as_str());
            ledger::append(
                &repo,
                &job_id_owned,
                LedgerEvent::StepCompleted {
                    step_key,
                    agent: agent.to_string(),
                    transport: lane.as_str().into(),
                    elapsed_ms: worker_started.elapsed().as_millis() as u64,
                    ok: !failed && !out.text.trim().is_empty(),
                    summary: proposal.clone(),
                    payload: json!({
                        "proposal": proposal,
                        "confidence": confidence,
                        "files": files,
                        "has_diff": !diff.is_empty(),
                    }),
                },
            );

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
        handles.push(handle);
    }
    drop(tx);

    let mut deadline = Instant::now() + Duration::from_secs(agent_timeout_secs + 3);
    let mut proposals = Vec::new();
    let mut errors = Vec::new();
    let mut quorum_shortened = false;
    let grace = quorum_grace_duration();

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
                // Immediate 2/3 Top-K Quorum: once 2/3 models finish AND genuinely agree on Top-1
                // (at the real diff/hunk level when editing), cancel the 3rd straggler immediately
                // (zero wasted 6s grace wait by default) so zero quota or latency is wasted!
                if !quorum_shortened && proposals.len() >= 2 && (proposals.len() + errors.len()) < AGENTS.len() {
                    let preview_top = rank_top_k(&proposals, 1);
                    let top1 = preview_top.first();
                    let has_agreed_pair = top1.map(|r| r.votes >= 2).unwrap_or(false);
                    let top1_has_diff = !can_edit_repo
                        || top1
                            .map(|r| {
                                proposals
                                    .iter()
                                    .any(|x| !x.diff.is_empty() && r.agents.iter().any(|a| a == &x.agent))
                            })
                            .unwrap_or(false);
                    if has_agreed_pair && top1_has_diff {
                        quorum_shortened = true;
                        if grace.is_zero() {
                            cancel.cancel();
                            break;
                        }
                        let early = Instant::now() + grace;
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

    // Cancel any straggler immediately and join ALL worker threads so ZERO orphaned child
    // processes or concurrent worktree removals survive past `run_parallel_round`.
    cancel.cancel();
    drop(rx);
    for h in handles {
        let _ = h.join();
    }

    (proposals, errors)
}

/// Apply one already-shadow-verified patch atomically to `repo`'s live working tree,
/// after creating a hidden git ref checkpoint (`refs/halo/checkpoints/<job_id>/before`).
fn apply_verified_proposal_to_live(
    repo: &Path,
    job_id: &str,
    p: &AgentProposal,
) -> (Vec<String>, Vec<Value>, Vec<Value>, Vec<String>, Option<String>, Option<String>) {
    let mut applied_files = Vec::new();
    let mut applied_hunks = Vec::new();
    let mut applied_diffs = Vec::new();
    let mut applied_patches = Vec::new();

    let mut patch = p.diff.clone();
    if !patch.ends_with('\n') {
        patch.push('\n');
    }
    let pfile = std::env::temp_dir().join(format!("halo-sw-live-{}-{}.patch", std::process::id(), now_ms()));
    if let Err(e) = std::fs::write(&pfile, &patch) {
        return (applied_files, applied_hunks, applied_diffs, applied_patches, Some(format!("Patch write error: {e}")), None);
    }
    let ps = pfile.to_string_lossy().to_string();
    if let Err(e) = git::git(repo, &["apply", "--check", &ps]) {
        let _ = std::fs::remove_file(&pfile);
        let msg = short_patch_error(p.files.first().map(|s| s.as_str()).unwrap_or(&p.agent), &e);
        return (applied_files, applied_hunks, applied_diffs, applied_patches, Some(msg), None);
    }

    // Create hidden git checkpoint BEFORE mutating live working tree (zero HEAD/index impact).
    let checkpoint_ref = match git::create_checkpoint(repo, job_id, "before") {
        Ok((ref_name, oid)) => {
            ledger::append(
                repo,
                job_id,
                LedgerEvent::CheckpointRecorded {
                    stage: "before".into(),
                    git_ref: ref_name.clone(),
                    oid,
                },
            );
            Some(ref_name)
        }
        Err(_) => None,
    };

    let mut befores: Vec<(String, Option<PathBuf>)> = Vec::new();
    for f in &p.files {
        befores.push((f.clone(), save_before_snapshot(repo, f)));
    }
    if let Err(e) = git::git(repo, &["apply", &ps]) {
        let _ = std::fs::remove_file(&pfile);
        let msg = short_patch_error(p.files.first().map(|s| s.as_str()).unwrap_or(&p.agent), &e);
        return (applied_files, applied_hunks, applied_diffs, applied_patches, Some(msg), checkpoint_ref);
    }
    let _ = std::fs::remove_file(&pfile);

    if let Ok((after_ref, after_oid)) = git::create_checkpoint(repo, job_id, "after") {
        ledger::append(
            repo,
            job_id,
            LedgerEvent::CheckpointRecorded {
                stage: "after".into(),
                git_ref: after_ref,
                oid: after_oid,
            },
        );
    }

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
    (applied_files, applied_hunks, applied_diffs, applied_patches, None, checkpoint_ref)
}

/// Shadow-verify the top agreeing cluster's best candidate inside `wt-verify` BEFORE touching
/// the user's live workspace. Returns `(selected_proposal, apply_err, verify_result)`.
fn shadow_verify_agreed_cluster<'a, F: FnMut(&Value)>(
    round: usize,
    repo: &Path,
    job_id: &str,
    base_commit: &str,
    dirty: &git::DirtyWorkspace,
    proposals: &'a [AgentProposal],
    top_k: &[RankedPick],
    on_event: &mut F,
) -> (Option<&'a AgentProposal>, Option<String>, VerifyResult) {
    let Some(top1) = top_k.first() else {
        return (None, None, VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() });
    };
    if top1.votes < 2 {
        return (None, None, VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() });
    }

    // Order candidates: cluster medoid (top1.agents[0]) first, then remaining agreeing members by confidence.
    let mut candidates: Vec<&AgentProposal> = proposals
        .iter()
        .filter(|p| !p.diff.is_empty() && top1.agents.iter().any(|a| a == &p.agent))
        .collect();
    let medoid_agent = top1.agents.first().map(|s| s.as_str()).unwrap_or("");
    candidates.sort_by(|a, b| {
        let am = a.agent == medoid_agent;
        let bm = b.agent == medoid_agent;
        bm.cmp(&am).then_with(|| b.confidence.cmp(&a.confidence))
    });

    if candidates.is_empty() {
        return (None, None, VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() });
    }

    for a in AGENTS {
        on_event(&json!({ "event": "status", "round": round, "agent": a, "status": "testing…" }));
    }

    let mut last_err: Option<String> = None;
    let mut last_verify = VerifyResult { ok: false, ran: false, summary: "no applicable patch".into(), stderr: String::new() };

    for p in candidates {
        let v_start = Instant::now();
        let (shadow_applied, err, vr) = verify_patch_in_shadow(repo, base_commit, dirty, &p.diff, &p.files);
        let patch_hash = fnv1a_hex(p.diff.as_bytes());
        ledger::append(
            repo,
            job_id,
            LedgerEvent::VerifyRecorded {
                round,
                patch_hash,
                ok: shadow_applied && vr.ok,
                ran: vr.ran,
                summary: vr.summary.clone(),
                elapsed_ms: v_start.elapsed().as_millis() as u64,
            },
        );
        if shadow_applied && vr.ok {
            on_event(&json!({ "event": "verify", "round": round, "ok": true, "ran": vr.ran, "summary": vr.summary, "shadow": true }));
            return (Some(p), None, vr);
        }
        last_err = err;
        last_verify = vr;
    }

    on_event(&json!({ "event": "verify", "round": round, "ok": false, "ran": last_verify.ran, "summary": last_verify.summary, "shadow": true }));
    (None, last_err, last_verify)
}

/// Fast 3-model ensemble with strict Top-K diff/hunk consensus, warm sessions, Lane-1 single-file
/// zero-worktree fast path, shadow verification before live mutation, and active Coordinator:
/// - Round 1 routes to Lane 1 (zero worktrees, 1 turn) for small single-file edits or Lane 2 (worktrees)
///   for multi-file edits, cancelling stragglers immediately on 2/3 quorum (zero orphans).
/// - Candidate patches are verified inside an isolated shadow worktree (`wt-verify` + shared
///   `CARGO_TARGET_DIR`) BEFORE the user's live workspace is ever touched.
/// - On a split, the active Coordinator runs verification-weighted / semantic tie-breaking or
///   launches a targeted Round 2 Quarrel with exact shadow compiler feedback.
pub fn run_stream<F: FnMut(&Value)>(req: SwarmReq, mut on_event: F) -> Value {
    let run_started = Instant::now();
    git::gc_stale_worktrees_once();

    let repo = repo_dir(&req.repo);
    let zeus = is_zeus_repo(&repo);
    let git_root = git::repo_root(&repo).ok();
    let base_commit = git_root
        .as_ref()
        .and_then(|r| git::git(r, &["rev-parse", "HEAD"]).ok());
    let can_edit_repo = req.allow_edits && !zeus && git_root.is_some() && base_commit.is_some();

    let dirty = git_root
        .as_ref()
        .map(|r| git::inspect_dirty_workspace(r))
        .unwrap_or_default();
    let repo_tree_oid = git_root
        .as_ref()
        .and_then(|r| git::workspace_tree_oid(r).ok())
        .unwrap_or_default();

    let pending = memory::pending_mentions(&repo);
    let mention_ids: Vec<String> = pending.iter().map(|m| m.id.clone()).collect();
    if !req.task_fp.is_empty() {
        memory::mark_swarm_task_handled(&repo, &req.task_fp);
    }

    let coord = coordinator::resolve_coordinator(&req.coordinator);
    let focus_info = if !req.focus_file.is_empty() {
        let root_for_focus = git_root.as_deref().unwrap_or(&repo);
        read_focus_file_raw(root_for_focus, &req.focus_file)
    } else {
        None
    };
    let route_ctx = RouteContext {
        allow_edits: req.allow_edits,
        can_edit_repo,
        zeus_protected: zeus,
        task: req.task.clone(),
        focus_file: req.focus_file.clone(),
        focus_exists: focus_info.is_some(),
        focus_lines: focus_info.as_ref().map(|(_, n)| *n).unwrap_or(0),
        focus_bytes: focus_info.as_ref().map(|(s, _)| s.len()).unwrap_or(0),
    };
    let mut active_lane = coord.route_lane(&route_ctx);

    let job_id = format!("sw{}", new_id());
    let task_hash = fnv1a_hex(format!("{}|{}", req.task, req.focus_file).as_bytes());
    ledger::append(
        &repo,
        &job_id,
        LedgerEvent::RunStarted {
            run_type: "swarm".into(),
            lane: active_lane.as_str().into(),
            coordinator: coord.name().into(),
            repo_tree_oid: repo_tree_oid.clone(),
            task_hash: task_hash.clone(),
        },
    );

    let (mut proposals, mut errors) = run_parallel_round(
        1,
        active_lane,
        &repo,
        &req,
        zeus,
        &git_root,
        &base_commit,
        &dirty,
        &repo_tree_oid,
        &task_hash,
        can_edit_repo,
        &job_id,
        "",
        &mut on_event,
    );

    // If Lane 1 structured single-turn produced zero valid diffs for an edit task, escalate cleanly to Lane 2 worktrees.
    if active_lane == ExecutionLane::Lane1SingleFilePatch
        && can_edit_repo
        && !proposals.iter().any(|p| !p.diff.is_empty())
    {
        active_lane = ExecutionLane::Lane2Worktree;
        let (fallback_props, fallback_errs) = run_parallel_round(
            1,
            active_lane,
            &repo,
            &req,
            zeus,
            &git_root,
            &base_commit,
            &dirty,
            &repo_tree_oid,
            &task_hash,
            can_edit_repo,
            &job_id,
            "",
            &mut on_event,
        );
        if !fallback_props.is_empty() {
            proposals = fallback_props;
            errors = fallback_errs;
        }
    }

    let mut top_k = rank_top_k(&proposals, req.top_k);
    let mut agreed_votes = top_k.first().map(|r| r.votes).unwrap_or(0);
    let mut winner_agent = top_k.first().and_then(|r| r.agents.first()).cloned();

    let mut applied_files = Vec::new();
    let mut applied_hunks = Vec::new();
    let mut applied_diffs = Vec::new();
    let mut apply_err: Option<String> = None;
    let mut checkpoint_ref: Option<String> = None;
    let mut shadow_verified = false;
    let mut coordinator_tiebreak_accepted = false;

    // Step A (Round 1): Shadow-verify agreed Top-1 patch in isolated `wt-verify` BEFORE touching live repo!
    let mut verify = if can_edit_repo && agreed_votes >= 2 {
        if let Some(base) = base_commit.as_deref() {
            let (verified_cand, err, vr) =
                shadow_verify_agreed_cluster(1, &repo, &job_id, base, &dirty, &proposals, &top_k, &mut on_event);
            apply_err = err;
            if let Some(cand) = verified_cand {
                shadow_verified = true;
                let (af, ah, ad, _ap, live_err, cp) = apply_verified_proposal_to_live(&repo, &job_id, cand);
                applied_files = af;
                applied_hunks = ah;
                applied_diffs = ad;
                checkpoint_ref = cp;
                if live_err.is_some() {
                    apply_err = live_err;
                }
                if !applied_diffs.is_empty() {
                    on_event(&json!({ "event": "applied", "round": 1, "diffs": applied_diffs }));
                }
            }
            vr
        } else {
            VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() }
        }
    } else {
        VerifyResult { ok: true, ran: false, summary: "skipped".into(), stderr: String::new() }
    };

    // Step B: On a code split (`agreed_votes < 2`), shadow-verify distinct candidate diffs and let
    // the active Coordinator judge/resolve BEFORE burning a full Round 2 Quarrel!
    let mut coordinator_guidance = String::new();
    if can_edit_repo
        && agreed_votes < 2
        && proposals.iter().filter(|p| !p.diff.is_empty()).count() >= 1
    {
        if let Some(base) = base_commit.as_deref() {
            let mut split_cands = Vec::new();
            for p in proposals.iter().filter(|p| !p.diff.is_empty()) {
                let (applied_ok, _, vr) = verify_patch_in_shadow(&repo, base, &dirty, &p.diff, &p.files);
                split_cands.push(SplitCandidate {
                    agent: p.agent.clone(),
                    proposal: p.proposal.clone(),
                    confidence: p.confidence,
                    files: p.files.clone(),
                    diff: p.diff.clone(),
                    verify_ran: vr.ran,
                    verify_ok: applied_ok && vr.ok,
                    verify_summary: vr.summary,
                });
            }
            let split_ctx = SplitContext {
                repo: repo.clone(),
                task: req.task.clone(),
                focus_file: req.focus_file.clone(),
                candidates: split_cands,
                allow_single_verified: req.allow_single_verified,
            };
            let resolution = coord.resolve_split(&split_ctx, &CancelToken::new());
            match resolution {
                SplitResolution::PickWinner { agent, reason } => {
                    ledger::append(
                        &repo,
                        &job_id,
                        LedgerEvent::CoordinatorDecision {
                            coordinator: coord.name().into(),
                            action: "pick_winner".into(),
                            reason: reason.clone(),
                            chosen_agent: Some(agent.clone()),
                        },
                    );
                    if let Some(cand) = proposals.iter().find(|p| p.agent == agent && !p.diff.is_empty()) {
                        let (af, ah, ad, _ap, live_err, cp) = apply_verified_proposal_to_live(&repo, &job_id, cand);
                        if live_err.is_none() && !af.is_empty() {
                            applied_files = af;
                            applied_hunks = ah;
                            applied_diffs = ad;
                            checkpoint_ref = cp;
                            winner_agent = Some(agent);
                            shadow_verified = true;
                            coordinator_tiebreak_accepted = true;
                            verify = VerifyResult { ok: true, ran: true, summary: reason, stderr: String::new() };
                            on_event(&json!({ "event": "applied", "round": 1, "diffs": applied_diffs }));
                        }
                    }
                }
                SplitResolution::Quarrel { reason, guidance } => {
                    ledger::append(
                        &repo,
                        &job_id,
                        LedgerEvent::CoordinatorDecision {
                            coordinator: coord.name().into(),
                            action: "quarrel".into(),
                            reason,
                            chosen_agent: None,
                        },
                    );
                    coordinator_guidance = guidance;
                }
            }
        }
    }

    let split_disagreement = !coordinator_tiebreak_accepted && proposals.len() >= 2 && agreed_votes < 2;
    let mut quarrel_rounds: usize = 1;
    let mut quarrel_reason = String::new();

    if req.quarrel_on_error
        && !coordinator_tiebreak_accepted
        && (!verify.ok || apply_err.is_some() || split_disagreement)
        && !proposals.is_empty()
    {
        quarrel_rounds = 2;
        quarrel_reason = if !verify.ok {
            format!("Build failed: {}", verify.summary)
        } else if let Some(ref e) = apply_err {
            e.clone()
        } else {
            "Split votes — converging Top-K".into()
        };

        // Note: Because Round 1 verified in shadow `wt-verify`, the live working tree was NEVER
        // mutated on failure — zero live-tree rollback required!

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
            "Reason: {quarrel_reason}\nLeading Round 1 proposal: {leading}\nIMPORTANT: The workspace is clean and untouched. Adopt the strongest Round 1 proposal (or fix its exact error) so >=2/3 models agree on the SAME change!\nRound 1 stances:\n"
        );
        for p in &proposals {
            qctx.push_str(&format!("- {} ({}%): {}\n", label(&p.agent), p.confidence, p.proposal));
        }
        if !coordinator_guidance.is_empty() {
            qctx.push_str(&format!("\nCoordinator guidance: {coordinator_guidance}\n"));
        }
        if !verify.stderr.is_empty() {
            qctx.push_str(&format!("\nCompiler / test error (from shadow verification):\n{}\n", verify.stderr));
        }
        if let Some(ref e) = apply_err {
            qctx.push_str(&format!("\nPatch issue: {e}\n"));
        }

        let (r2_props, r2_errs) = run_parallel_round(
            2,
            active_lane,
            &repo,
            &req,
            zeus,
            &git_root,
            &base_commit,
            &dirty,
            &repo_tree_oid,
            &task_hash,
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

            // Final Top-K Agreement Rule: shadow-verify first, then apply to live ONLY if >= 2 agree AND verify passes!
            if can_edit_repo && agreed_votes >= 2 {
                if let Some(base) = base_commit.as_deref() {
                    let (verified_cand, _e2, vr2) =
                        shadow_verify_agreed_cluster(2, &repo, &job_id, base, &dirty, &proposals, &top_k, &mut on_event);
                    verify = vr2;
                    if let Some(cand) = verified_cand {
                        shadow_verified = true;
                        let (f2, h2, d2, _p2, _live_err2, cp2) = apply_verified_proposal_to_live(&repo, &job_id, cand);
                        applied_files = f2;
                        applied_hunks = h2;
                        applied_diffs = d2;
                        checkpoint_ref = cp2;
                        if !applied_diffs.is_empty() {
                            on_event(&json!({ "event": "applied", "round": 2, "diffs": applied_diffs }));
                        }
                    } else {
                        applied_files.clear();
                        applied_hunks.clear();
                        applied_diffs.clear();
                    }
                }
            }
        }
    }

    let accepted = (agreed_votes >= 2 || coordinator_tiebreak_accepted) && verify.ok;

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

    let elapsed_ms = run_started.elapsed().as_millis() as u64;
    WarmPool::global().release_session_prefix(&job_id);
    ledger::append(
        &repo,
        &job_id,
        LedgerEvent::RunFinished {
            accepted,
            agreed_votes,
            winner: winner_agent.clone(),
            elapsed_ms,
        },
    );

    if !zeus {
        let mut md = format!(
            "\n## Ensemble · {} (Coordinator: {}, Lane: {})\n\n**Task:** {}\n**Verdict:** {}\n\n",
            if req.app.is_empty() { "editor" } else { &req.app },
            coordinator_label(&req.coordinator),
            active_lane.as_str(),
            if req.task.is_empty() { "Active assist" } else { &req.task },
            if accepted {
                if coordinator_tiebreak_accepted {
                    "ACCEPTED (Coordinator verified tie-break)".into()
                } else {
                    format!("ACCEPTED (Top-1 {agreed_votes}/{} agree)", proposals.len().max(1))
                }
            } else {
                "NOT ACCEPTED (no Top-K agreement)".into()
            }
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
            md.push_str(&format!("**Verification (shadow):** {} ({})\n", if verify.ok { "PASS" } else { "FAIL" }, verify.summary));
        }
        trio::append(&repo, &md);
    }

    let result = json!({
        "accepted": accepted,
        "agreed_votes": agreed_votes,
        "top_k": top_k,
        "winner": winner_agent,
        "coordinator": req.coordinator,
        "lane": active_lane.as_str(),
        "shadow_verified": shadow_verified,
        "checkpoint_ref": checkpoint_ref,
        "elapsed_ms": elapsed_ms,
        "warm_stats": WarmPool::global().stats.snapshot(),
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
        "lane": active_lane.as_str(),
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

    #[test]
    fn rank_top_k_uses_real_diff_hunks_not_summary_text() {
        let diff_checked = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a + b
+    a.checked_add(b).unwrap_or(i32::MAX)
 }
";
        let diff_saturating = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a + b
+    a.saturating_add(b)
 }
";
        let diff_checked_ws = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a + b
+        a.checked_add(b).unwrap_or(i32::MAX)
 }
";

        // Case 1: Identical prose summaries, CONFLICTING real code diffs -> must NOT falsely agree!
        let conflicting = vec![
            AgentProposal {
                agent: "claude".into(),
                proposal: "Fix integer overflow in src/lib.rs add function".into(),
                confidence: 90,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: diff_checked.into(),
                own_file: PathBuf::from(".halo/claude.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "codex".into(),
                proposal: "Fix integer overflow in src/lib.rs add function".into(),
                confidence: 88,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: diff_saturating.into(),
                own_file: PathBuf::from(".halo/codex.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
        ];
        let r_conflict = rank_top_k(&conflicting, 2);
        assert_eq!(r_conflict[0].votes, 1, "conflicting diffs must NOT cluster via summary words: {r_conflict:?}");

        // Case 2: Totally different prose summaries, EQUIVALENT real code diffs -> MUST agree (2/3)!
        let matching = vec![
            AgentProposal {
                agent: "claude".into(),
                proposal: "Clamp addition on overflow".into(),
                confidence: 90,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: diff_checked.into(),
                own_file: PathBuf::from(".halo/claude.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "gemini".into(),
                proposal: "Guard arithmetic safety boundary".into(),
                confidence: 85,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: diff_checked_ws.into(),
                own_file: PathBuf::from(".halo/gemini.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "codex".into(),
                proposal: "Clamp addition on overflow".into(),
                confidence: 95,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: diff_saturating.into(),
                own_file: PathBuf::from(".halo/codex.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
        ];
        let r_match = rank_top_k(&matching, 2);
        assert_eq!(r_match[0].votes, 2, "equivalent diffs must cluster despite different prose: {r_match:?}");
        assert!(r_match[0].agents.contains(&"claude".to_string()));
        assert!(r_match[0].agents.contains(&"gemini".to_string()));
        assert_eq!(r_match[1].votes, 1);
    }

    #[test]
    fn shadow_verification_keeps_live_tree_untouched_on_failure_and_checkpoints_on_pass() {
        let dir = std::env::temp_dir().join(format!("halo-shadow-test-{}-{}", std::process::id(), now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        git::git(&dir, &["init", "-q"]).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"shadow_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let orig_lib = "\
pub fn double(x: i32) -> i32 {
    x + x
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_double() {
        assert_eq!(double(3), 6);
    }
}
";
        std::fs::write(dir.join("src/lib.rs"), orig_lib).unwrap();
        git::git(&dir, &["add", "-A"]).unwrap();
        git::git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]).unwrap();
        let base = git::git(&dir, &["rev-parse", "HEAD"]).unwrap();
        let dirty = git::inspect_dirty_workspace(&dir);

        // 1. Failing patch: breaks unit test! Shadow verify MUST fail AND live repo MUST stay 100% untouched!
        let bad_after = orig_lib.replace("x + x", "x + 1");
        let bad_diff = consensus::unified_diff_single_file("src/lib.rs", orig_lib, &bad_after);
        let bad_props = vec![
            AgentProposal {
                agent: "claude".into(),
                proposal: "Broken formula".into(),
                confidence: 90,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: bad_diff.clone(),
                own_file: PathBuf::from(".halo/claude.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "codex".into(),
                proposal: "Broken formula".into(),
                confidence: 88,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: bad_diff,
                own_file: PathBuf::from(".halo/codex.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
        ];
        let bad_top = rank_top_k(&bad_props, 2);
        let mut events = Vec::new();
        let (picked_bad, _err, vr_bad) = shadow_verify_agreed_cluster(
            1,
            &dir,
            "job-bad",
            &base,
            &dirty,
            &bad_props,
            &bad_top,
            &mut |ev| events.push(ev.clone()),
        );
        assert!(picked_bad.is_none(), "failing patch must not be selected");
        assert!(vr_bad.ran && !vr_bad.ok, "cargo test must fail in shadow: {vr_bad:?}");
        // Live workspace MUST be untouched and zero `target/` created inside live repo!
        assert_eq!(std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(), orig_lib);
        assert!(!dir.join("target").exists(), "shadow verify must use shared CARGO_TARGET_DIR, not repo/target");

        // 2. Passing patch: passes tests in shadow -> applies cleanly to live with hidden git checkpoints!
        let good_after = orig_lib.replace("x + x", "x.saturating_mul(2)");
        let good_diff = consensus::unified_diff_single_file("src/lib.rs", orig_lib, &good_after);
        let good_props = vec![
            AgentProposal {
                agent: "claude".into(),
                proposal: "Use saturating_mul(2)".into(),
                confidence: 92,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: good_diff.clone(),
                own_file: PathBuf::from(".halo/claude.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
            AgentProposal {
                agent: "codex".into(),
                proposal: "Use saturating_mul(2)".into(),
                confidence: 90,
                facts: vec![],
                files: vec!["src/lib.rs".into()],
                diff: good_diff,
                own_file: PathBuf::from(".halo/codex.md"),
                critique: String::new(),
                editor_code: String::new(),
            },
        ];
        let good_top = rank_top_k(&good_props, 2);
        let (picked_good, err_good, vr_good) = shadow_verify_agreed_cluster(
            1,
            &dir,
            "job-good",
            &base,
            &dirty,
            &good_props,
            &good_top,
            &mut |_| {},
        );
        assert!(err_good.is_none());
        assert!(vr_good.ran && vr_good.ok, "cargo test must pass in shadow: {vr_good:?}");
        let cand = picked_good.expect("passing candidate selected");
        // Live repo is STILL untouched until we explicitly apply!
        assert_eq!(std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(), orig_lib);

        let (af, _ah, _ad, _ap, live_err, cp) = apply_verified_proposal_to_live(&dir, "job-good", cand);
        assert!(live_err.is_none());
        assert_eq!(af, vec!["src/lib.rs".to_string()]);
        assert_eq!(cp.as_deref(), Some("refs/halo/checkpoints/job-good/before"));
        assert_eq!(std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(), good_after);

        let _ = std::fs::remove_dir_all(git::shared_cargo_target_dir(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lane1_prompt_uses_raw_unnumbered_file_and_search_replace_block() {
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
        let p = lane1_patch_prompt("codex", Path::new("/tmp/demo"), &req, "", "pub fn add(a: i32, b: i32) -> i32 { a + b }\n", 1, "");
        assert!(p.contains("<<<SEARCH"));
        assert!(p.contains(">>>REPLACE"));
        assert!(p.contains("NO tools"));
        assert!(!p.contains("   1: "));
    }

    #[cfg(unix)]
    #[test]
    fn swarm_early_quorum_cancels_straggler_and_leaves_zero_orphans() {
        // Exercises the exact swarm 2/3 diff-consensus quorum + immediate CancelToken termination
        // + thread join contract to guarantee zero orphaned child processes after early quorum.
        let dir = std::env::temp_dir().join(format!("halo-sw-quorum-{}-{}", std::process::id(), now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let pid_file = dir.join("sw-straggler.pid");
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a + b
+    a.saturating_add(b)
 }
";
        let (tx, rx) = mpsc::channel::<SwarmMsg>();
        let cancel = CancelToken::new();
        let mut handles = Vec::new();
        for agent in AGENTS {
            let tx = tx.clone();
            let cancel_w = cancel.clone();
            let diff = diff.to_string();
            let pid_file = pid_file.clone();
            handles.push(std::thread::spawn(move || {
                if agent == "claude" || agent == "codex" {
                    std::thread::sleep(Duration::from_millis(100));
                    if cancel_w.is_cancelled() {
                        return;
                    }
                    let _ = tx.send(SwarmMsg::Done(
                        agent.to_string(),
                        Ok(AgentProposal {
                            agent: agent.to_string(),
                            proposal: "Use saturating_add".into(),
                            confidence: 91,
                            facts: vec![],
                            files: vec!["src/lib.rs".into()],
                            diff,
                            own_file: PathBuf::from(".halo/a.md"),
                            critique: String::new(),
                            editor_code: String::new(),
                        }),
                    ));
                } else {
                    let script = format!("sleep 60 & echo $! > \"{}\"; wait", pid_file.display());
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", &script]);
                    let _ = crate::util::run_lines_cancellable(
                        cmd,
                        Duration::from_secs(30),
                        None,
                        Some(&cancel_w),
                        &mut |_| {},
                    );
                }
            }));
        }
        drop(tx);

        let t0 = Instant::now();
        let mut proposals = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(SwarmMsg::Done(_, Ok(p))) => {
                    proposals.push(p);
                    if proposals.len() >= 2 {
                        let top = rank_top_k(&proposals, 1);
                        if top.first().map(|r| r.votes >= 2).unwrap_or(false) {
                            cancel.cancel();
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        cancel.cancel();
        drop(rx);
        for h in handles {
            let _ = h.join();
        }
        assert!(t0.elapsed() < Duration::from_secs(2), "quorum cancel took {:?}", t0.elapsed());
        assert_eq!(proposals.len(), 2);

        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                std::thread::sleep(Duration::from_millis(50));
                extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                assert!(unsafe { kill(pid, 0) } != 0, "straggler PID {pid} survived swarm early quorum!");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
