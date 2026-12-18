//! Three cursors, one choice. When the editor (or the agent working in it) shows a
//! multiple-choice prompt, Codex, Claude and Gemini each pick an option. If they differ they
//! argue one round, seeing each other's reasons, and the majority wins.
//!
//! Everything goes into one shared notebook, `<repo>/.halo/handoff.md`: every question, pick
//! and argument. Its tail is put straight into each agent's prompt, so they look things up
//! from what they decided before without a file search.

use crate::agents::{label, run_agent, Access, RunOpts, AGENTS, DEFAULT_GEMINI_MODELS};
use serde::Deserialize;
use serde_json::{json, Value};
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
        "You are {}, one of three agent cursors (Codex, Claude, Gemini) sitting on a code editor{}. \
         The editor or the coding agent in it is asking a multiple-choice question. Pick the best option for the project in {}.\n\n",
        label(me),
        if a.app.is_empty() { String::new() } else { format!(" ({})", a.app) },
        repo.display()
    ));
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
    s.push_str("\nDo not edit files or run commands. Reply with exactly two lines:\nPICK: <option number>\nWHY: <one short sentence>\n");
    s
}

fn parse(text: &str, n: usize) -> Option<(usize, String)> {
    let mut pick = None;
    let mut why = String::new();
    for l in text.lines() {
        let t = l.trim().trim_start_matches(['*', '#', ' ']);
        let up = t.to_uppercase();
        if up.starts_with("PICK") && pick.is_none() {
            pick = t.chars().skip(4).collect::<String>().split(|c: char| !c.is_ascii_digit()).find(|x| !x.is_empty()).and_then(|x| x.parse().ok());
        } else if up.starts_with("WHY") {
            why = t[3..].trim_start_matches([':', ' ', '*']).trim().to_string();
        }
    }
    pick.filter(|p| *p >= 1 && *p <= n).map(|p| (p, why.chars().take(160).collect()))
}

/// Ask all three at once; whoever answers within the time limit votes.
pub fn vote(a: Ask) -> Value {
    let repo = repo_dir(&a.repo);
    let n = a.options.len();
    let (tx, rx) = mpsc::channel();
    for agent in AGENTS {
        let tx = tx.clone();
        let p = prompt(&a, agent, &repo);
        let repo = repo.clone();
        std::thread::spawn(move || {
            let opts = RunOpts { fast: true, ..Default::default() };
            let out = run_agent(agent, Access::Read, &repo, &p, None, DEFAULT_GEMINI_MODELS[0], &format!("trio-{agent}-{}", crate::util::new_id()), None, &opts);
            let _ = tx.send((agent.to_string(), parse(&out.text, n), out.text));
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(150);
    let mut votes = vec![];
    let mut errors = vec![];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok((agent, Some((pick, why)), _)) => votes.push(json!({ "agent": agent, "pick": pick, "why": why })),
            Ok((agent, None, text)) => errors.push(json!({ "agent": agent, "error": text.chars().take(300).collect::<String>() })),
            Err(_) => break,
        }
    }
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
        md.push_str(&format!("- {} → {}: {}\n", label(v["agent"].as_str().unwrap_or("")), v["pick"], v["why"].as_str().unwrap_or("")));
    }
    for e in &errors {
        md.push_str(&format!("- {} gave no pick\n", label(e["agent"].as_str().unwrap_or(""))));
    }
    append(&repo, &md);
    json!({ "votes": votes, "errors": errors, "handoff": handoff_path(&repo) })
}

/// Record the final outcome (picked, skipped for the person, …).
pub fn record(repo: &str, line: &str) {
    append(&repo_dir(repo), &format!("**Result:** {line}\n"));
}

fn chrono_now() -> String {
    let out = std::process::Command::new("/bin/date").arg("+%Y-%m-%d %H:%M").output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_picks() {
        assert_eq!(parse("PICK: 2\nWHY: simpler", 3), Some((2, "simpler".into())));
        assert_eq!(parse("**PICK:** option 3\n**WHY:** safe", 3), Some((3, "safe".into())));
        assert_eq!(parse("PICK: 7", 3), None);
        assert_eq!(parse("nothing", 3), None);
    }
}
