//! Three cursors, one choice. When the editor (or the agent working in it) shows a
//! multiple-choice prompt, Codex, Claude and Gemini each pick an option. If they differ they
//! argue one round, seeing each other's reasons, and the majority wins.
//!
//! Everything goes into one shared notebook, `<repo>/.halo/handoff.md`: every question, pick
//! and argument. Its tail is put straight into each agent's prompt, so they look things up
//! from what they decided before without a file search.

use crate::agents::{label, run_agent_stream, Access, RunOpts, AGENTS, DEFAULT_GEMINI_MODELS};
use crate::memory::{self, RankedPick};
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

/// Ask all three at once; whoever answers within the time limit votes.
pub fn vote(a: Ask) -> Value {
    vote_stream(a, |_| {})
}

/// Like `vote`, invoking `on_event` immediately as each agent reports status, votes, or errors.
pub fn vote_stream<F: FnMut(&Value)>(a: Ask, mut on_event: F) -> Value {
    crate::runtime::instrument(&mut on_event, |emit| collect(a, emit))
}

fn collect(a: Ask, on_event: &mut dyn FnMut(&Value)) -> Value {
    let mut workers = crate::runtime::Workers::default();
    let repo = repo_dir(&a.repo);
    let n = a.options.len();
    let (tx, rx) = mpsc::channel::<StreamMsg>();
    for agent in AGENTS {
        let tx = tx.clone();
        let p = prompt(&a, agent, &repo);
        let repo = repo.clone();
        workers.spawn(move || {
            let opts = RunOpts {
                fast: true,
                timeout_secs: Some(75),
                ..Default::default()
            };
            let tx_st = tx.clone();
            let out = run_agent_stream(
                agent,
                Access::Read,
                &repo,
                &p,
                None,
                DEFAULT_GEMINI_MODELS[0],
                &format!("trio-{agent}-{}", crate::util::new_id()),
                None,
                &opts,
                &mut |st| {
                    let _ = tx_st.send(StreamMsg::Status(agent.to_string(), st.to_string()));
                },
            );
            let _ = tx.send(StreamMsg::Done(
                agent.to_string(),
                if out.code == 0 && !out.timed_out {
                    parse_rich(&out.text, n)
                } else {
                    None
                },
                out.text,
            ));
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut votes = vec![];
    let mut errors = vec![];
    let mut by_opt: HashMap<usize, (Vec<String>, f64)> = HashMap::new();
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
                let ev =
                    json!({ "event": "vote", "agent": agent, "pick": pick, "why": why, "confidence": conf });
                on_event(&ev);
                votes.push(json!({ "agent": agent, "pick": pick, "why": why, "confidence": conf }));
                if entry.0.len() >= 2 {
                    workers.cancel();
                    on_event(&json!({"event":"quorum","pick":pick}));
                    break;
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

    workers.finish(on_event);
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
    let winner = top_k.first().filter(|r| r.votes >= 2).map(|r| r.option);
    if !top_k.is_empty() {
        let summary = top_k
            .first()
            .map(|r| {
                format!(
                    "option {} ({}/{}): {}",
                    r.option,
                    r.votes,
                    votes.len().max(1),
                    r.label
                )
            })
            .unwrap_or_default();
        memory::record_decision(&repo, &a.question, &a.question, top_k.clone(), winner, &summary);
    }

    // Log to the shared notebook.
    let round = if a.prior.is_empty() { 1 } else { 2 };
    let mut md = String::new();
    if round == 1 {
        md.push_str(&format!(
            "\n## {} · {}\n\n**Q:** {}\n\n",
            chrono_now(),
            if a.app.is_empty() { "editor" } else { &a.app },
            a.question
        ));
        for (i, o) in a.options.iter().enumerate() {
            md.push_str(&format!("{}. {}\n", i + 1, o));
        }
        md.push('\n');
    }
    md.push_str(&format!("Round {round}:\n"));
    for v in &votes {
        md.push_str(&format!(
            "- {} → {} ({}%): {}\n",
            label(v["agent"].as_str().unwrap_or("")),
            v["pick"],
            v["confidence"].as_u64().unwrap_or(75),
            v["why"].as_str().unwrap_or("")
        ));
    }
    for e in &errors {
        md.push_str(&format!(
            "- {} gave no pick\n",
            label(e["agent"].as_str().unwrap_or(""))
        ));
    }
    append(&repo, &md);
    json!({ "mode":"vote","accepted":winner.is_some(),"votes": votes, "errors": errors, "top_k": top_k, "handoff": handoff_path(&repo) })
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
}
