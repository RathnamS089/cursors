//! Three cursors, one choice. When the editor (or the agent working in it) shows a
//! multiple-choice prompt, Codex, Claude and Gemini each pick an option. If they differ they
//! argue one round, seeing each other's reasons, and the majority wins.
//!
//! Everything goes into one shared notebook, `<repo>/.halo/handoff.md`: every question, pick
//! and argument. Its tail is put straight into each agent's prompt, so they look things up
//! from what they decided before without a file search.

use crate::agents::{label, run_agent_stream_cancellable, Access, RunOpts, AGENTS, DEFAULT_GEMINI_MODELS};
use crate::ledger::{self, LedgerEvent};
use crate::memory::{self, RankedPick};
use crate::util::{fnv1a_hex, new_id, CancelToken};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Deserialize, Clone)]
pub struct Vote {
    pub agent: String,
    pub pick: usize,
    #[serde(default)]
    pub why: String,
}

#[derive(Deserialize)]
pub struct Ask {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub app: String,
    /// Round 2: what everyone said in round 1.
    #[serde(default)]
    pub prior: Vec<Vote>,
}

pub fn handoff_path(repo: &Path) -> PathBuf {
    repo.join(".halo").join("handoff.md")
}

fn repo_dir(s: &str) -> PathBuf {
    let p = PathBuf::from(s);
    if !s.is_empty() && p.is_dir() {
        p
    } else {
        crate::util::home().join("Agent-dock").join("halo")
    }
}

/// The last `n` lines of the shared notebook.
fn tail(repo: &Path, n: usize) -> String {
    let s = std::fs::read_to_string(handoff_path(repo)).unwrap_or_default();
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

pub fn append(repo: &Path, text: &str) {
    let p = handoff_path(repo);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
        // Keep the notebook out of git without touching .gitignore.
        let _ = std::fs::write(d.join(".gitignore"), "*\n");
    }
    let new = !p.exists();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        if new {
            let _ = writeln!(f, "# Halo handoff\n\nShared notebook of the three cursors (Codex, Claude, Gemini). Newest at the bottom.\n");
        }
        let _ = writeln!(f, "{text}");
    }
}

fn prompt(a: &Ask, me: &str, repo: &Path) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "You are {}, one of three agent cursors (Codex, Claude, Gemini) in a code-editor swarm{}. \
         The editor or the coding agent in it is asking a multiple-choice question. Pick the best option for the project in {}.\n\n",
        label(me),
        if a.app.is_empty() { String::new() } else { format!(" ({})", a.app) },
        repo.display()
    ));
    let shared_ctx = memory::query_prompt_context(repo, &a.question, me, 8);
    if !shared_ctx.is_empty() {
        s.push_str(&shared_ctx);
    }
    let notes = tail(repo, 60);
    if !notes.trim().is_empty() {
        s.push_str("Shared handoff notes so far (your earlier decisions):\n---\n");
        s.push_str(&notes);
        s.push_str("\n---\n\n");
    }
    s.push_str(&format!("Question: {}\nOptions:\n", a.question));
    for (i, o) in a.options.iter().enumerate() {
        s.push_str(&format!("{}. {}\n", i + 1, o));
    }
    if !a.prior.is_empty() {
        s.push_str("\nThe three of you disagreed. What each picked:\n");
        for v in &a.prior {
            s.push_str(&format!("- {} picked {}: {}\n", label(&v.agent), v.pick, v.why));
        }
        s.push_str("\nRead their reasons. Keep your pick or switch, and answer the strongest point against you.\n");
    }
    s.push_str("\nAnswer directly and fast from the question, options, and shared memory above. Do not edit files or run commands. Reply with concise lines:\nPICK: <option number>\nWHY: <one short sentence>\nCONFIDENCE: <1-100>\nMEMO: <optional one-line fact for shared memory>\n");
    s
}

fn parse_rich(text: &str, n: usize) -> Option<(usize, String, u32, Option<String>)> {
    let mut pick = None;
    let mut why = String::new();
    let mut conf: u32 = 75;
    let mut memo: Option<String> = None;
    for l in text.lines() {
        let t = l.trim().trim_start_matches(['*', '#', '-', '>', ' ']);
        let up = t.to_uppercase();
        if up.starts_with("PICK") && pick.is_none() {
            pick = t
                .chars()
                .skip(4)
                .collect::<String>()
                .split(|c: char| !c.is_ascii_digit())
                .find(|x| !x.is_empty())
                .and_then(|x| x.parse().ok());
        } else if up.starts_with("WHY") {
            why = t
                .chars()
                .skip(3)
                .collect::<String>()
                .trim_start_matches([':', ' ', '*', '-', '`'])
                .trim_end_matches(['*', '`', ' '])
                .trim()
                .to_string();
        } else if up.starts_with("CONFIDENCE") {
            if let Some(c) = t
                .chars()
                .skip(10)
                .collect::<String>()
                .split(|c: char| !c.is_ascii_digit())
                .find(|x| !x.is_empty())
                .and_then(|x| x.parse::<u32>().ok())
            {
                conf = c.clamp(1, 100);
            }
        } else if up.starts_with("MEMO") || up.starts_with("FACT") {
            let m = t
                .chars()
                .skip(4)
                .collect::<String>()
                .trim_start_matches([':', ' ', '*', '-', '`'])
                .trim_end_matches(['*', '`', ' '])
                .trim()
                .to_string();
            if m.len() >= 6 && !m.eq_ignore_ascii_case("none") && !m.eq_ignore_ascii_case("n/a") {
                memo = Some(m.chars().take(200).collect());
            }
        }
    }
    pick.filter(|p| *p >= 1 && *p <= n)
        .map(|p| (p, why.chars().take(160).collect(), conf, memo))
}

#[cfg(test)]
fn parse(text: &str, n: usize) -> Option<(usize, String)> {
    parse_rich(text, n).map(|(p, w, _, _)| (p, w))
}

enum StreamMsg {
    Status(String, String),
    Done(String, Option<(usize, String, u32, Option<String>)>, String),
}

fn quorum_grace_duration() -> Duration {
    let ms = std::env::var("HALO_QUORUM_GRACE_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Duration::from_millis(ms)
}

fn trio_timeout_secs() -> u64 {
    std::env::var("HALO_TRIO_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v >= 5)
        .unwrap_or(30)
}

/// Ask all three at once; whoever answers within the time limit votes.
pub fn vote(a: Ask) -> Value {
    vote_stream(a, |_| {})
}

/// Like `vote`, invoking `on_event` immediately as each agent reports status, votes, or errors.
/// Runs on Lane 0 (zero tools, zero worktrees, warm persistent sessions with CLI fallback) and
/// cancels/kills losing straggler subprocesses immediately upon 2/3 quorum or wall deadline.
pub fn vote_stream<F: FnMut(&Value)>(a: Ask, on_event: F) -> Value {
    let agent_timeout = trio_timeout_secs();
    let wall_timeout = Duration::from_secs(agent_timeout + 2);
    vote_stream_with_runner(
        a,
        wall_timeout,
        on_event,
        move |agent, repo, prompt, cancel, on_status| {
            let opts = RunOpts {
                fast: true,
                no_tools: true,
                timeout_secs: Some(agent_timeout),
                // Choice votes are single-turn; consume a clean standby process and recycle cleanly.
                session_key: None,
                ..Default::default()
            };
            let out = run_agent_stream_cancellable(
                agent,
                Access::Read,
                repo,
                prompt,
                None,
                DEFAULT_GEMINI_MODELS[0],
                &format!("trio-{agent}-{}", new_id()),
                None,
                &opts,
                Some(cancel),
                on_status,
            );
            (out.text, out.cancelled)
        },
    )
}

fn vote_stream_with_runner<F, R>(a: Ask, wall_timeout: Duration, mut on_event: F, runner: R) -> Value
where
    F: FnMut(&Value),
    R: Fn(&str, &Path, &str, &CancelToken, &mut dyn FnMut(&str)) -> (String, bool) + Send + Sync + 'static,
{
    let started = Instant::now();
    let repo = repo_dir(&a.repo);
    let n = a.options.len();
    let run_id = format!("trio-{}", new_id());
    let task_hash = fnv1a_hex(format!("{}|{}", a.question, a.options.join("|")).as_bytes());
    ledger::append(
        &repo,
        &run_id,
        LedgerEvent::RunStarted {
            run_type: "trio".into(),
            lane: "lane0_vote".into(),
            coordinator: "local".into(),
            repo_tree_oid: String::new(),
            task_hash,
        },
    );

    let (tx, rx) = mpsc::channel::<StreamMsg>();
    let cancel = CancelToken::new();
    let runner = std::sync::Arc::new(runner);
    let mut handles = Vec::with_capacity(AGENTS.len());

    for agent in AGENTS {
        let tx = tx.clone();
        let p = prompt(&a, agent, &repo);
        let repo_cloned = repo.clone();
        let cancel_worker = cancel.clone();
        let runner_worker = runner.clone();
        let handle = std::thread::spawn(move || {
            let tx_st = tx.clone();
            let (text, cancelled) = runner_worker(agent, &repo_cloned, &p, &cancel_worker, &mut |st| {
                if !cancel_worker.is_cancelled() {
                    let _ = tx_st.send(StreamMsg::Status(agent.to_string(), st.to_string()));
                }
            });
            if cancelled || cancel_worker.is_cancelled() {
                return;
            }
            let _ = tx.send(StreamMsg::Done(agent.to_string(), parse_rich(&text, n), text));
        });
        handles.push(handle);
    }
    drop(tx);

    let mut deadline = Instant::now() + wall_timeout;
    let mut votes = vec![];
    let mut errors = vec![];
    let mut by_opt: HashMap<usize, (Vec<String>, f64)> = HashMap::new();
    let mut quorum_shortened = false;
    let grace = quorum_grace_duration();

    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(StreamMsg::Status(agent, status)) => {
                on_event(&json!({ "event": "status", "agent": agent, "status": status }));
            }
            Ok(StreamMsg::Done(agent, Some((pick, why, conf, memo)), _)) => {
                if let Some(m) = memo {
                    memory::record_fact(&repo, "decision", &m, label(&agent));
                }
                let entry = by_opt.entry(pick).or_insert_with(|| (Vec::new(), 0.0));
                entry.0.push(agent.clone());
                entry.1 += conf as f64;
                let ev = json!({ "event": "vote", "agent": agent, "pick": pick, "why": why, "confidence": conf });
                on_event(&ev);
                votes.push(json!({ "agent": agent, "pick": pick, "why": why, "confidence": conf }));
                // Early 2/3 majority quorum: 3rd vote cannot overturn a 2-vote majority.
                // Cancel straggler immediately (0ms grace by default) instead of stalling 6s or 120s!
                if !quorum_shortened && votes.len() >= 2 && (votes.len() + errors.len()) < AGENTS.len() {
                    if by_opt.values().any(|(a, _)| a.len() >= 2) {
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
                if votes.len() + errors.len() >= AGENTS.len() {
                    break;
                }
            }
            Ok(StreamMsg::Done(agent, None, text)) => {
                let err: String = text.chars().take(300).collect();
                let ev = json!({ "event": "error", "agent": agent, "error": err });
                on_event(&ev);
                errors.push(json!({ "agent": agent, "error": err }));
                if votes.len() + errors.len() >= AGENTS.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    // Cancel any remaining in-flight worker immediately and join all threads before returning
    // so ZERO orphaned subprocesses or late memory writes can outlive `vote_stream`.
    cancel.cancel();
    drop(rx);
    for h in handles {
        let _ = h.join();
    }

    // Build Top-K ranked options (by vote count, then mean confidence).
    let mut top_k: Vec<RankedPick> = by_opt
        .into_iter()
        .map(|(opt, (agents, conf_sum))| {
            let cnt = agents.len();
            let avg = if cnt > 0 { conf_sum / cnt as f64 } else { 0.0 };
            RankedPick {
                option: opt,
                label: a.options.get(opt.saturating_sub(1)).cloned().unwrap_or_default(),
                votes: cnt,
                score: (cnt as f64) * 100.0 + avg,
                agents,
            }
        })
        .collect();
    top_k.sort_by(|x, y| {
        y.votes
            .cmp(&x.votes)
            .then(y.score.partial_cmp(&x.score).unwrap_or(std::cmp::Ordering::Equal))
    });
    let winner = top_k.first().map(|r| r.option);
    let agreed_votes = top_k.first().map(|r| r.votes).unwrap_or(0);
    if !top_k.is_empty() {
        let summary = top_k
            .first()
            .map(|r| format!("option {} ({}/{}): {}", r.option, r.votes, votes.len().max(1), r.label))
            .unwrap_or_default();
        memory::record_decision(&repo, &a.question, &a.question, top_k.clone(), winner, &summary);
    }

    ledger::append(
        &repo,
        &run_id,
        LedgerEvent::RunFinished {
            accepted: agreed_votes >= 2,
            agreed_votes,
            winner: winner.map(|w| w.to_string()),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    );

    // Log to the shared notebook.
    let round = if a.prior.is_empty() { 1 } else { 2 };
    let mut md = String::new();
    if round == 1 {
        md.push_str(&format!("\n## {} · {}\n\n**Q:** {}\n\n", chrono_now(), if a.app.is_empty() { "editor" } else { &a.app }, a.question));
        for (i, o) in a.options.iter().enumerate() {
            md.push_str(&format!("{}. {}\n", i + 1, o));
        }
        md.push('\n');
    }
    md.push_str(&format!("Round {round}:\n"));
    for v in &votes {
        md.push_str(&format!("- {} → {} ({}%): {}\n", label(v["agent"].as_str().unwrap_or("")), v["pick"], v["confidence"].as_u64().unwrap_or(75), v["why"].as_str().unwrap_or("")));
    }
    for e in &errors {
        md.push_str(&format!("- {} gave no pick\n", label(e["agent"].as_str().unwrap_or(""))));
    }
    append(&repo, &md);
    json!({
        "votes": votes,
        "errors": errors,
        "top_k": top_k,
        "handoff": handoff_path(&repo),
        "elapsed_ms": started.elapsed().as_millis() as u64,
    })
}

/// Record the final outcome (picked, skipped for the person, …).
pub fn record(repo: &str, line: &str) {
    append(&repo_dir(repo), &format!("**Result:** {line}\n"));
}

fn chrono_now() -> String {
    crate::util::utc_timestamp_hm()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_picks() {
        assert_eq!(parse("PICK: 2\nWHY: simpler", 3), Some((2, "simpler".into())));
        assert_eq!(parse("**PICK:** option 3\n**WHY:** safe**", 3), Some((3, "safe".into())));
        assert_eq!(parse("- PICK: #1\n- WHY: `local state`", 3), Some((1, "local state".into())));
        assert_eq!(parse("PICK: 7", 3), None);
        assert_eq!(parse("nothing", 3), None);
    }

    #[test]
    fn prompt_includes_prior_round_arguments() {
        let ask = Ask {
            question: "Which cache?".into(),
            options: vec!["Memory".into(), "SQLite".into()],
            repo: "/tmp".into(),
            app: "Terminal".into(),
            prior: vec![
                Vote { agent: "claude".into(), pick: 1, why: "fast".into() },
                Vote { agent: "codex".into(), pick: 2, why: "persistent".into() },
            ],
        };
        let p = prompt(&ask, "gemini", Path::new("/tmp"));
        assert!(p.contains("Terminal"));
        assert!(p.contains("Claude picked 1: fast"));
        assert!(p.contains("Codex picked 2: persistent"));
        assert!(p.contains("Do not edit files or run commands"));
    }

    #[cfg(unix)]
    #[test]
    fn early_quorum_cancels_straggler_subprocess_with_zero_orphans() {
        let dir = std::env::temp_dir().join(format!("halo-trio-quorum-{}-{}", std::process::id(), crate::util::now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let pid_file = dir.join("straggler.pid");
        let pid_file_bg = pid_file.clone();

        let ask = Ask {
            question: "Pick storage?".into(),
            options: vec!["WAL".into(), "JSON".into()],
            repo: dir.to_string_lossy().into_owned(),
            app: "VS Code".into(),
            prior: vec![],
        };

        let t0 = Instant::now();
        let res = vote_stream_with_runner(
            ask,
            Duration::from_secs(20),
            |_| {},
            move |agent, _repo, _prompt, cancel, _on_status| {
                if agent == "claude" || agent == "codex" {
                    // Let the slow agent start first so we prove real subprocess termination.
                    std::thread::sleep(Duration::from_millis(120));
                    ("PICK: 1\nWHY: durable\nCONFIDENCE: 90".into(), false)
                } else {
                    let script = format!("sleep 60 & echo $! > \"{}\"; wait", pid_file_bg.display());
                    let mut cmd = std::process::Command::new("/bin/sh");
                    cmd.args(["-c", &script]);
                    let out = crate::util::run_lines_cancellable(cmd, Duration::from_secs(30), None, Some(cancel), &mut |_| {});
                    (out.text, out.cancelled)
                }
            },
        );

        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_secs(3), "expected immediate quorum cancel (<3s), took {elapsed:?}");
        assert_eq!(res["top_k"][0]["option"], 1);
        assert_eq!(res["top_k"][0]["votes"], 2);

        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                std::thread::sleep(Duration::from_millis(50));
                extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                let alive = unsafe { kill(pid, 0) } == 0;
                assert!(!alive, "straggler PID {pid} leaked as orphan after trio 2/3 quorum!");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
