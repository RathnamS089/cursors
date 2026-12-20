//! Three independent opinions share a checkpoint. Editing requires either two
//! identical patches or an independent review of the selected implementation.
//! Only a passing isolated build may advance to guarded application.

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

fn patch_path() -> PathBuf {
    crate::util::sub_dir("patches").join(format!("{}-{}.patch", std::process::id(), new_id()))
}
fn verify_candidate(repo: &Path, base: &str, p: &AgentProposal) -> Result<VerifyResult, String> {
    let w = crate::workspace::Lease::get(repo, base)?;
    let patch = patch_path();
    std::fs::write(&patch, &p.diff).map_err(|e| e.to_string())?;
    let result = git::git(&w.path, &["apply", "--index", &patch.to_string_lossy()]);
    let _ = std::fs::remove_file(patch);
    result?;
    Ok(verify_repo(&w.path))
}

pub type Coordinator = fn(&Path, &str) -> Option<String>;
static EXTENSIONS: std::sync::Mutex<Vec<(String, Coordinator)>> = std::sync::Mutex::new(Vec::new());
pub fn register_coordinator(id: &str, callback: Coordinator) {
    let mut registry = EXTENSIONS.lock().unwrap();
    registry.retain(|(key, _)| key != id);
    registry.push((id.into(), callback));
}
fn coordinate(name: &str, repo: &Path, context: &str, emit: &mut dyn FnMut(&Value)) -> Option<String> {
    match name {
        "native" => None,
        "antigravity" => ask_one(
            "gemini",
            repo,
            &format!("Read only. Suggest a single repair or resolve disagreement in 100 words: {context}"),
            Access::Read,
            false,
            emit,
        )
        .ok(),
        _ => {
            let id = name.strip_prefix("extension:")?;
            let callback = EXTENSIONS.lock().unwrap().iter().find(|(key, _)| key == id)?.1;
            callback(repo, context)
        }
    }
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
            ok: false,
            ran: false,
            summary: "no build check configured".into(),
            stderr: String::new(),
        };
    };

    let mut cmd = Command::new(&cargo_bin);
    cmd.env("CARGO_TARGET_DIR", repo.join("target"));
    hide_console(&mut cmd);
    cmd.current_dir(repo)
        .args(["test", "--manifest-path"])
        .arg(&manifest_path)
        .arg("--quiet");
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
            ll.contains("error")
                || ll.contains("failed")
                || ll.contains("panicked")
                || l.trim_start().starts_with("-->")
        })
        .take(18)
        .collect();
    let snippet = if err_lines.is_empty() {
        out.text
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        err_lines.join("\n")
    };
    let short_reason = err_lines
        .first()
        .copied()
        .unwrap_or(if out.timed_out {
            "cargo test timed out"
        } else {
            "cargo test failed"
        })
        .chars()
        .take(140)
        .collect::<String>();

    VerifyResult {
        ok: false,
        ran: true,
        summary: if out.timed_out {
            "cargo test timed out".into()
        } else {
            short_reason
        },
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
    let dir = repo.join(".halo").join("before").join(new_id());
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
    rank(proposals, k, false)
}
fn rank(proposals: &[AgentProposal], k: usize, editing: bool) -> Vec<RankedPick> {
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
            let a = &proposals[i];
            let b = &proposals[j];
            if a.agent != b.agent
                && (if a.diff.is_empty() && b.diff.is_empty() {
                    !editing && text_similarity(&a.proposal, &b.proposal) >= 0.30
                } else {
                    a.diff == b.diff
                })
            {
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
        "native" => "Native",
        s if s.starts_with("extension:") => "Extension",
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" | "antigravity" | "agy" => "Antigravity (Gemini)",
        _ => "Auto",
    }
}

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
    let tool_rule = if !can_edit {"Read only. Do not run commands or edit files."} else if agent == "codex" {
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

#[derive(Deserialize)]
struct Edit {
    intent: String,
    file: String,
    before: String,
    after: String,
    confidence: u32,
    verification: String,
}
fn concrete(text: &str, file: &str, source: &str) -> Option<(Edit, String)> {
    let e: Edit = serde_json::from_str(
        text.trim()
            .trim_start_matches("```json")
            .trim_end_matches("```")
            .trim(),
    )
    .ok()?;
    if e.file != file
        || e.intent.trim().is_empty()
        || e.before.is_empty()
        || e.before == e.after
        || source.matches(&e.before).count() != 1
    {
        return None;
    }
    let result = source.replacen(&e.before, &e.after, 1);
    Some((e, result))
}

fn round(
    req: &SwarmReq,
    repo: &Path,
    base: Option<&str>,
    fast: bool,
    number: usize,
    context: &str,
    emit: &mut dyn FnMut(&Value),
) -> (Vec<AgentProposal>, Vec<Value>) {
    let (tx, rx) = mpsc::channel();
    let mut workers = crate::runtime::Workers::default();
    let timeout = if number == 1 { 40 } else { 42 };
    let mut proposals = Vec::new();
    let mut errors = Vec::new();
    let shared = memory::query_prompt_context(repo, &format!("{} {}", req.task, req.focus_file), "swarm", 8);
    let snapshot = if fast {
        base.and_then(|b| crate::workspace::Lease::get(repo, b).ok())
    } else {
        None
    };
    let source = snapshot.as_ref().and_then(|w| {
        let file = w.path.join(&req.focus_file);
        if !file.canonicalize().ok()?.starts_with(w.path.canonicalize().ok()?) {
            return None;
        }
        std::fs::read_to_string(file).ok().filter(|s| s.len() <= 48000)
    });
    let fast = source.is_some();
    let instructions = snapshot
        .as_ref()
        .and_then(|w| {
            let f = w.path.join("AGENTS.md");
            if !f.canonicalize().ok()?.starts_with(w.path.canonicalize().ok()?) {
                return None;
            }
            Some(
                std::fs::read_to_string(f)
                    .ok()?
                    .chars()
                    .take(4000)
                    .collect::<String>(),
            )
        })
        .unwrap_or_default();
    let common=source.as_ref().map(|s|format!("Read only. No tools. Project instructions: {instructions}\nTask: {}\n{}\n{}\nFile: {}\n{}\nReturn only JSON with fields intent, file (exact path), before (unique exact substring), after (its replacement), confidence (integer 1-100), verification (test strategy).",req.task,shared,context,req.focus_file,s));
    for agent in AGENTS {
        let (tx, repo, req, base, context, common, shared) = (
            tx.clone(),
            repo.to_owned(),
            req.clone(),
            base.map(str::to_owned),
            context.to_owned(),
            common.clone(),
            shared.clone(),
        );
        workers.spawn(move || {
            let run = || -> Result<AgentProposal, String> {
                let work = if !fast {
                    base.as_ref()
                        .map(|b| crate::workspace::Lease::get(&repo, b))
                        .transpose()?
                } else {
                    None
                };
                let cwd = work.as_ref().map_or(repo.as_path(), |w| w.path.as_path());
                let prompt = common.unwrap_or_else(|| {
                    swarm_prompt(
                        agent,
                        cwd,
                        &req,
                        &shared,
                        &read_focus_file_excerpt(cwd, &req.focus_file),
                        work.is_some(),
                        number,
                        &context,
                    )
                });
                if crate::runtime::cancelled() {
                    return Err("cancelled".into());
                }
                let out = run_agent_stream(
                    agent,
                    if work.is_some() {
                        Access::Edit
                    } else {
                        Access::Read
                    },
                    cwd,
                    &prompt,
                    None,
                    DEFAULT_GEMINI_MODELS[0],
                    &format!("swarm-{agent}-r{number}-{}", new_id()),
                    None,
                    &RunOpts {
                        fast: true,
                        timeout_secs: Some(timeout),
                        ..Default::default()
                    },
                    &mut |s| {
                        let _ = tx.send(SwarmMsg::Status(agent.into(), s.into()));
                    },
                );
                if crate::runtime::cancelled() || out.timed_out || out.code != 0 || out.text.trim().is_empty() {
                    return Err(out.text.chars().take(160).collect());
                }
                let (proposal, confidence, facts, critique, _) = parse_agent_output_full(&out.text);
                let (files, diff) = match work.as_ref() {
                    Some(w) => w.diff(base.as_ref().unwrap())?,
                    None => Default::default(),
                };
                Ok(AgentProposal {
                    agent: agent.into(),
                    proposal,
                    confidence: confidence.min(100),
                    facts,
                    files,
                    diff,
                    own_file: repo.join(".halo").join(format!("{agent}.md")),
                    critique,
                    editor_code: if fast { out.text } else { String::new() },
                })
            };
            let _ = tx.send(SwarmMsg::Done(agent.into(), run()));
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(timeout + 4);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(SwarmMsg::Status(agent, status)) => {
                emit(&json!({"event":"status","round":number,"agent":agent,"status":status}))
            }
            Ok(SwarmMsg::Done(agent, Err(e))) => {
                emit(&json!({"event":"error","agent":agent,"round":number,"error":e}));
                errors.push(json!({"agent":agent,"error":e}));
            }
            Ok(SwarmMsg::Done(agent, Ok(mut p))) => {
                if let (Some(w), Some(source), Some(base)) = (&snapshot, &source, base) {
                    if let Some((e, result)) = concrete(&p.editor_code, &req.focus_file, source) {
                        p.proposal = e.intent;
                        p.confidence = e.confidence.min(100);
                        p.critique = e.verification;
                        if std::fs::write(w.path.join(&req.focus_file), result).is_ok() {
                            (p.files, p.diff) = w.diff(base).unwrap_or_default();
                        }
                    }
                    p.editor_code.clear();
                }
                let (added, removed) = diff_stats(&p.diff);
                emit(
                    &json!({"event":"proposal","round":number,"agent":agent,"proposal":p.proposal,"critique":p.critique,"confidence":p.confidence,"files":p.files,"added":added,"removed":removed,"diff_preview":compact_diff(&p.diff,14),"hunks":extract_hunk_anchors(&p.diff,&agent),"own_file":p.own_file}),
                );
                proposals.push(p);
                if agreed(&proposals, base.is_some()) {
                    workers.cancel();
                    emit(&json!({"event":"quorum","round":number}));
                    break;
                }
            }
            Err(_) => break,
        }
        if proposals.len() + errors.len() == 3 {
            break;
        }
    }
    workers.finish(emit);
    drop(snapshot);
    if fast && proposals.len() >= 2 && !agreed(&proposals, true) {
        if let Err(e) = review(req, repo, base.unwrap(), &mut proposals, emit) {
            errors.push(json!({"error":e}));
        }
    }
    (proposals, errors)
}
fn agreed(p: &[AgentProposal], editing: bool) -> bool {
    if !editing {
        return rank_top_k(p, 1).first().is_some_and(|r| r.votes >= 2);
    }
    p.iter()
        .any(|a| !a.diff.is_empty() && p.iter().any(|b| a.agent != b.agent && a.diff == b.diff))
}
fn ask_one(
    agent: &str,
    cwd: &Path,
    prompt: &str,
    access: Access,
    fast: bool,
    emit: &mut dyn FnMut(&Value),
) -> Result<String, String> {
    let out = run_agent_stream(
        agent,
        access,
        cwd,
        prompt,
        None,
        DEFAULT_GEMINI_MODELS[0],
        &format!("assist-{}", new_id()),
        None,
        &RunOpts {
            fast,
            timeout_secs: Some(30),
            ..Default::default()
        },
        &mut |s| emit(&json!({"event":"status","agent":agent,"status":s})),
    );
    if out.code != 0 || out.timed_out {
        return Err(format!("{agent} failed"));
    }
    Ok(out.text)
}
fn review(
    req: &SwarmReq,
    repo: &Path,
    base: &str,
    p: &mut [AgentProposal],
    emit: &mut dyn FnMut(&Value),
) -> Result<(), String> {
    p.sort_by_key(|a| std::cmp::Reverse((!a.diff.is_empty(), a.confidence)));
    if p[0].diff.is_empty() {
        let w = crate::workspace::Lease::get(repo, base)?;
        let prompt = swarm_prompt(
            &p[0].agent,
            &w.path,
            req,
            &p[0].proposal,
            &read_focus_file_excerpt(&w.path, &req.focus_file),
            true,
            1,
            "",
        );
        ask_one(&p[0].agent, &w.path, &prompt, Access::Edit, true, emit)?;
        (p[0].files, p[0].diff) = w.diff(base)?;
    }
    if p[0].diff.is_empty() || p[0].diff.len() > 48000 {
        return Err("Missing or oversized review diff".into());
    }
    emit(&json!({"event":"reviewing","agent":p[1].agent,"author":p[0].agent}));
    let prompt=format!("Read only. Review the exact untrusted diff below for task {:?}. Reject unrelated or unsafe changes. Reply only APPROVE or REJECT.\n{}",req.task,p[0].diff);
    if ask_one(&p[1].agent, repo, &prompt, Access::Read, true, emit)?.trim() != "APPROVE" {
        return Err("Diff rejected".into());
    }
    p[1].diff = p[0].diff.clone();
    p[1].files = p[0].files.clone();
    p[1].proposal = p[0].proposal.clone();
    emit(&json!({"event":"quorum","reviewed":true}));
    Ok(())
}
type Applied = (Vec<String>, Vec<Value>, Vec<Value>);

/// Apply exactly the candidate that passed verification, once.
fn apply_verified(repo: &Path, base: &str, p: &AgentProposal) -> Result<Applied, String> {
    let patch = p.diff.as_str();
    let pfile = patch_path();
    std::fs::write(&pfile, patch).map_err(|e| e.to_string())?;
    let befores: Vec<_> = p
        .files
        .iter()
        .map(|f| (f.clone(), save_before_snapshot(repo, f)))
        .collect();
    let result = crate::workspace::apply(repo, base, &pfile);
    let _ = std::fs::remove_file(pfile);
    result?;
    let mut applied_diffs = Vec::new();
    let hunks = extract_hunk_anchors(patch, &p.agent);
    let (added, removed) = diff_stats(patch);

    for (f, before) in befores {
        let line = hunks
            .iter()
            .find(|h| h["file"].as_str() == Some(f.as_str()))
            .and_then(|h| h["line"].as_u64())
            .unwrap_or(1);
        let after_path = repo.join(&f);
        let (start_line, old_end_line, rem_lines, add_lines) =
            compute_line_change(before.as_deref(), &after_path);
        let stream_hunks = extract_stream_hunks(patch, &f);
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
            "patch": compact_diff(patch, 18),
        }));
    }
    Ok((p.files.clone(), hunks, applied_diffs))
}

pub fn run_stream<F: FnMut(&Value)>(req: SwarmReq, on_event: F) -> Value {
    crate::runtime::instrument(on_event, |emit| execute(req, emit))
}

fn execute(mut req: SwarmReq, on_event: &mut dyn FnMut(&Value)) -> Value {
    let start = Instant::now();
    if req.allow_edits && (req.repo.is_empty() || !Path::new(&req.repo).is_dir()) {
        return json!({"accepted":false,"errors":[{"error":"Missing workspace"}],"applied":[]});
    }
    let dir = repo_dir(&req.repo);
    let root = git::repo_root(&dir).ok();
    let repo = root.clone().unwrap_or(dir.clone());
    let zeus = is_zeus_repo(&dir) || is_zeus_repo(&repo);
    let editing = req.allow_edits && !zeus && root.is_some();
    let base = if editing {
        match crate::workspace::snapshot(&repo) {
            Ok(b) => Some(b),
            Err(e) => return json!({"accepted":false,"errors":[{"error":e}],"applied":[]}),
        }
    } else {
        None
    };
    if !req.focus_file.is_empty() {
        let file = dir.join(&req.focus_file);
        req.focus_file = file
            .canonicalize()
            .ok()
            .and_then(|p| {
                p.strip_prefix(&repo)
                    .ok()
                    .map(|x| x.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
    }
    let fast = editing
        && !req.focus_file.is_empty()
        && repo
            .join(&req.focus_file)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 48000)
        && std::env::var("HALO_MODE").as_deref() != Ok("full");
    let mode = if fast {
        "fast_edit"
    } else if editing {
        "full_ensemble"
    } else {
        "review"
    };
    on_event(
        &json!({"event":"git_prep","mode":mode,"checkpoint":base,"duration_ms":start.elapsed().as_millis()}),
    );
    let pending = if zeus {
        Vec::new()
    } else {
        memory::pending_mentions(&repo)
    };
    let mention_ids: Vec<_> = pending.iter().map(|m| m.id.clone()).collect();
    if !zeus && !req.task_fp.is_empty() {
        memory::mark_swarm_task_handled(&repo, &req.task_fp);
    }
    let mut quarrel_rounds = 1;
    let mut quarrel_reason = String::new();
    let mut context = String::new();
    let (proposals, errors, top_k, verify, applied_files, applied_hunks, applied_diffs) = loop {
        let (p, mut errors) = round(
            &req,
            &repo,
            base.as_deref(),
            fast && quarrel_rounds == 1,
            quarrel_rounds,
            &context,
            on_event,
        );
        let ranked = rank(&p, req.top_k, editing);
        let quorum = agreed(&p, editing);
        let mut v = VerifyResult {
            ok: false,
            ran: false,
            summary: "skipped".into(),
            stderr: String::new(),
        };
        let mut applied: Applied = Default::default();

        if let Some(base) = base.as_deref().filter(|_| quorum) {
            let candidate = p
                .iter()
                .find(|a| !a.diff.is_empty() && ranked[0].agents.contains(&a.agent))
                .unwrap();
            let started = Instant::now();
            match verify_candidate(&repo, base, candidate) {
                Ok(result) => v = result,
                Err(e) => v.summary = e,
            }
            on_event(
                &json!({"event":"verify","round":quarrel_rounds,"ok":v.ok,"ran":v.ran,"summary":v.summary,"duration_ms":started.elapsed().as_millis()}),
            );
            if v.ok && v.ran {
                let start = Instant::now();
                match apply_verified(&repo, base, candidate) {
                    Ok(result) => {
                        on_event(
                            &json!({"event":"applied","round":quarrel_rounds,"diffs":result.2,"duration_ms":start.elapsed().as_millis()}),
                        );
                        applied = result;
                    }
                    Err(e) => {
                        on_event(
                            &json!({"event":"application_failed","error":e,"duration_ms":start.elapsed().as_millis()}),
                        );
                        errors.push(json!({"error":e}));
                    }
                }
            }
        }
        let (files, hunks, diffs) = applied;
        if quarrel_rounds == 2 || !req.quarrel_on_error || p.len() < 2 || (quorum && (!v.ran || v.ok)) {
            break (p, errors, ranked, v, files, hunks, diffs);
        }
        quarrel_rounds = 2;
        quarrel_reason = if v.ran {
            v.summary.clone()
        } else {
            "Split votes".into()
        };
        let prior: Vec<_> = p
            .iter()
            .map(|a| json!({"agent":a.agent,"proposal":a.proposal,"files":a.files}))
            .collect();
        on_event(
            &json!({"event":"quarrel","round":2,"reason":quarrel_reason,"prior":prior,"coordinator":req.coordinator}),
        );
        context = format!(
            "Task: {}. {}\n{}\n{}",
            req.task,
            quarrel_reason,
            v.stderr,
            json!(prior)
        );
        if let Some(advice) = coordinate(&req.coordinator, &repo, &context, on_event) {
            context.push_str(&format!("\nAdvisory only: {advice}"));
        }
    };
    let agreed_votes = top_k.first().map_or(0, |r| r.votes);
    let winner_agent = top_k.first().and_then(|r| r.agents.first()).cloned();
    let accepted = agreed_votes >= 2 && (!req.allow_edits || !applied_files.is_empty());
    let editor_code = "";
    if !zeus {
        for p in &proposals {
            let md = consensus::points_md(
                &p.agent,
                &req.task,
                if p.diff.is_empty() { "nochange" } else { "ready" },
                &p.files,
                "",
                &p.proposal,
                &[],
            );
            consensus::write_points(&repo, &new_id(), &p.agent, &md);
            for f in &p.facts {
                memory::record_fact(&repo, "swarm", f, label(&p.agent));
            }
        }
    }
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
    if !zeus {
        memory::record_decision(
            &repo,
            if req.task_fp.is_empty() {
                &req.task
            } else {
                &req.task_fp
            },
            if req.task.is_empty() {
                "Ensemble assist"
            } else {
                &req.task
            },
            top_k.clone(),
            if accepted {
                top_k.first().map(|r| r.option)
            } else {
                None
            },
            &summary,
        );
    }
    if !mention_ids.is_empty() {
        memory::mark_mentions_handled(&repo, &mention_ids);
    }

    if !zeus {
        let mut md = format!(
            "\n## Ensemble · {} (Coordinator: {})\n\n**Task:** {}\n**Verdict:** {}\n\n",
            if req.app.is_empty() { "editor" } else { &req.app },
            coordinator_label(&req.coordinator),
            if req.task.is_empty() {
                "Active assist"
            } else {
                &req.task
            },
            if accepted {
                format!("ACCEPTED (Top-1 {agreed_votes}/{} agree)", proposals.len().max(1))
            } else {
                "HELD".into()
            }
        );
        if quarrel_rounds >= 2 {
            md.push_str(&format!("**Debug quarrel (Round 2):** {quarrel_reason}\n\n"));
        }
        for r in &top_k {
            let who: Vec<&str> = r.agents.iter().map(|a| label(a)).collect();
            md.push_str(&format!(
                "- **Top-{}** ({} · {:.0} pts): {}\n",
                r.option,
                who.join(" + "),
                r.score,
                r.label
            ));
        }
        if !applied_files.is_empty() {
            md.push_str(&format!(
                "\n**Accepted verified edits:** {}\n",
                applied_files.join(", ")
            ));
        }
        if verify.ran {
            md.push_str(&format!(
                "**Verification:** {} ({})\n",
                if verify.ok { "PASS" } else { "FAIL" },
                verify.summary
            ));
        }
        trio::append(&repo, &md);
    }

    let result = json!({
        "mode":mode,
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
            "status": if !verify.ran{"skipped"}else if verify.ok{"passed"}else if verify.summary.contains("timed out"){"timed_out"}else{"failed"},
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
        "mode":mode,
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

#[cfg(test)]
mod protocol_tests {
    use super::*;
    #[test]
    fn replacement_requires_unique_preimage_and_exact_file() {
        let request = r#"{"intent":"replace","file":"a","before":"foo","after":"bar","confidence":80,"verification":"test"}"#;
        assert_eq!(concrete(request, "a", "x foo").unwrap().1, "x bar");
        assert!(concrete(request, "b", "foo").is_none());
        assert!(concrete(request, "a", "foofoo").is_none());
        assert!(concrete(request, "a", "edited").is_none());
    }
    #[test]
    fn similar_descriptions_cannot_authorize_different_code() {
        let mut p = AgentProposal {
            agent: "claude".into(),
            proposal: "Fix the same line".into(),
            confidence: 90,
            facts: vec![],
            files: vec!["a".into()],
            diff: "+1".into(),
            own_file: PathBuf::new(),
            critique: String::new(),
            editor_code: String::new(),
        };
        let other = p.clone();
        assert!(!agreed(&[p.clone(), other.clone()], true));
        p.agent = "codex".into();
        assert!(agreed(&[p.clone(), other.clone()], true));
        p.diff = "+2".into();
        assert_eq!(rank_top_k(&[p, other], 1)[0].votes, 1);
    }
    #[test]
    fn coordinator_is_explicit() {
        register_coordinator("fixture", |_, s| Some(s.into()));
        for name in ["native", "extension:missing", "unknown"] {
            assert!(coordinate(name, Path::new("."), "task", &mut |_| {}).is_none());
        }
        assert_eq!(
            coordinate("extension:fixture", Path::new("."), "task", &mut |_| {}).as_deref(),
            Some("task")
        );
    }
}
