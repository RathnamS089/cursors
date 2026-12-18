//! Tests on the person's own agent logs (`make realtest`), read from the home folder at run time.
//! Nothing from the logs is copied into the repo or printed: only counts and states.
//! They are `#[ignore]`d so `cargo test` stays hermetic; `make realtest` runs them.

use crate::watch::{active, build, parse, Session};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>, keep: &dyn Fn(&Path) -> bool) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out, keep);
        } else if keep(&p) {
            out.push(p);
        }
    }
}

/// Every session log of each agent on this Mac.
fn logs() -> Vec<(&'static str, PathBuf)> {
    let h = crate::util::home();
    let mut out = Vec::new();
    let mut v = Vec::new();
    walk(&h.join(".codex/sessions"), &mut v, &|p| p.extension().map(|e| e == "jsonl").unwrap_or(false));
    out.extend(v.drain(..).map(|p| ("codex", p)));
    for root in ["antigravity", "antigravity-cli"] {
        walk(&h.join(".gemini").join(root).join("brain"), &mut v, &|p| p.ends_with(".system_generated/logs/transcript.jsonl"));
    }
    out.extend(v.drain(..).map(|p| ("gemini", p)));
    walk(&h.join(".claude/projects"), &mut v, &|p| p.extension().map(|e| e == "jsonl").unwrap_or(false));
    out.extend(v.drain(..).map(|p| ("claude", p)));
    out
}

#[derive(Default, Debug)]
struct Tally {
    files: usize,
    with_steps: usize,
    steps: usize,
    finished: usize,
    ran_then_paused: usize,
    stuck: usize,
    errors: usize,
    bad_times: usize,
    never_active: usize,
}

const IDLE: u128 = 3 * 60_000;

/// Replays one log line by line (40 checkpoints): while the task runs the gate is open; once the
/// log says it finished, or goes quiet, it is closed.
fn replay(agent: &str, text: &str, t: &mut Tally) {
    let lines: Vec<&str> = text.lines().collect();
    let full = parse(agent, text);
    t.files += 1;
    if full.steps.is_empty() {
        return;
    }
    t.with_steps += 1;
    t.steps += full.steps.len();
    t.errors += (full.errors > 0) as usize;
    t.stuck += full.fails.values().any(|n| *n >= 3) as usize;
    t.bad_times += full.steps.iter().filter(|s| s.end.map(|e| e < s.start).unwrap_or(false)).count();
    let mut was_active = false;
    let every = (lines.len() / 40).max(1);
    for i in (every..lines.len()).step_by(every) {
        let s: Session = parse(agent, &lines[..i].join("\n"));
        if s.last_event > 0 && active(&s, s.last_event, IDLE, true) {
            was_active = true;
        }
    }
    // The whole log: finished tasks pause; any task pauses once quiet past the idle time;
    // a closed host always pauses.
    if full.idle {
        t.finished += 1;
        assert!(!active(&full, full.last_event, IDLE, true), "{agent}: finished task still watched");
        if was_active {
            t.ran_then_paused += 1;
        }
    }
    assert!(!active(&full, full.last_event + 11 * 60_000, IDLE, true), "{agent}: quiet log still watched");
    assert!(!active(&full, full.last_event, IDLE, false), "{agent}: watched with its host closed");
    if !was_active && !full.idle {
        t.never_active += 1;
    }
}

#[test]
#[ignore]
fn real_logs_replay_and_gate() {
    let all = logs();
    assert!(!all.is_empty(), "no agent logs on this Mac");
    for agent in ["codex", "gemini", "claude"] {
        let mut t = Tally::default();
        for (a, p) in all.iter().filter(|(a, _)| *a == agent) {
            let text = fs::read_to_string(p).unwrap_or_default();
            replay(a, &text, &mut t);
        }
        println!(
            "{agent}: {} logs, {} with steps, {} steps; {} finished ({} watched while running, then paused); {} with errors, {} stuck; {} never active; {} bad step times",
            t.files, t.with_steps, t.steps, t.finished, t.ran_then_paused, t.errors, t.stuck, t.never_active, t.bad_times
        );
        assert_eq!(t.bad_times, 0, "{agent}: steps ending before they start");
    }
}

#[test]
#[ignore]
fn real_logs_lanes_and_marks() {
    // The newest session of each agent, as Watch shows them, through the real build.
    let sessions = crate::watch::sessions(None);
    let v = build(&sessions, &[], crate::util::now_ms());
    let spans = v["trace"]["spans"].as_array().cloned().unwrap_or_default();
    let ids: HashSet<&str> = spans.iter().filter_map(|s| s["id"].as_str()).collect();
    let (mut same, mut diff, mut orphans) = (0, 0, 0);
    for s in &spans {
        if let Some(p) = s["parent_id"].as_str() {
            orphans += (!ids.contains(p)) as usize;
        }
        match s["match"].as_str() {
            Some("same") => same += 1,
            Some("different") => diff += 1,
            _ => {}
        }
    }
    let states: Vec<String> = v["agents"].as_array().cloned().unwrap_or_default().iter().map(|a: &Value| format!("{}={}", a["agent"].as_str().unwrap_or(""), a["state"].as_str().unwrap_or(""))).collect();
    println!("lanes: {} agents, {} spans, {} same, {} different; {}", sessions.len(), spans.len(), same, diff, states.join(", "));
    assert_eq!(orphans, 0, "spans whose parent is missing");
}

/// Sessions of different agents that worked in the same folder, compared as Watch compares lanes.
#[test]
#[ignore]
fn real_logs_same_folder_marks() {
    let mut by_dir: std::collections::HashMap<String, Vec<Session>> = Default::default();
    for (a, p) in logs() {
        let s = parse(a, &fs::read_to_string(&p).unwrap_or_default());
        if let Some(c) = s.cwd.clone().filter(|_| !s.steps.is_empty()) {
            by_dir.entry(c).or_default().push(s);
        }
    }
    let (mut pairs, mut same, mut diff, mut unmarked) = (0, 0, 0, 0);
    for group in by_dir.values() {
        let agents: HashSet<&str> = group.iter().map(|s| s.agent.as_str()).collect();
        if agents.len() < 2 {
            continue;
        }
        // The newest session of each agent in that folder.
        let mut lanes: Vec<Session> = Vec::new();
        for a in &agents {
            if let Some(s) = group.iter().filter(|s| s.agent == *a).max_by_key(|s| s.last_event) {
                lanes.push(s.clone());
            }
        }
        pairs += 1;
        // Watch shows the last 15 minutes, so look at them as of when they ran.
        let at = lanes.iter().map(|s| s.last_event).max().unwrap_or(0);
        let v = build(&lanes, &[], at);
        for sp in v["trace"]["spans"].as_array().cloned().unwrap_or_default() {
            match (sp["kind"].as_str(), sp["match"].as_str()) {
                (Some("agent"), _) => {}
                (_, Some("same")) => same += 1,
                (_, Some("different")) => diff += 1,
                _ => unmarked += 1,
            }
        }
    }
    println!("same-folder: {pairs} folders worked on by 2+ agents; steps {same} same, {diff} different, {unmarked} unmarked");
}

#[test]
#[ignore]
fn real_gate_now_and_no_screen_while_paused() {
    let now = crate::util::now_ms();
    let hosts = crate::watch::hosts();
    let working = crate::watch::working(now);
    let mut h: Vec<_> = hosts.iter().cloned().collect();
    h.sort();
    println!("now: hosts open {:?}; watching {:?}", h, working);
    // With no task running, a screen tick must not look (it never starts Freefall).
    let r = crate::help::tick(crate::help::FrontApp { bundle: "com.apple.Terminal".into(), name: "Terminal".into(), title: "codex".into() }, vec!["codex".into()], vec![]);
    assert_eq!(r["paused"], true);
    assert_eq!(r["checking"], false);
    assert!(!crate::help::allowed("codex", &[]));
    assert!(crate::help::allowed("claude-app", &["claude".into()]));
}
