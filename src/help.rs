//! Watch, phases 2 and 3: the screen and help.
//!
//! Screen: while Watch is open and an agent's window is in front (the Claude desktop app,
//! Antigravity, or a terminal running claude, codex or gemini), Freefall is asked every few
//! seconds whether that window shows a permission/approval prompt or an error. What it sees
//! becomes a span on that agent's lane; the Claude desktop app keeps no log, so it gets a
//! lane of its own fed only by the screen. Frames stay in memory, never on disk.
//!
//! Help: when an agent is stuck, breaks a goal or shows an error, a cheap judge (the Claude
//! CLI, Haiku, low effort, no tools) writes a one-line diagnosis and a short message. The
//! panel shows them as a suggestion; nothing is typed anywhere unless the person clicks Send,
//! and then only that message (and Return) goes into that agent's window, through Freefall,
//! in Drive mode the person granted in Freefall's own app. Approval prompts are never
//! answered and nothing else is clicked.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::freefall::{payload, Mcp};
use crate::util::{agent_env, now_ms, run, state_dir};
use crate::watch::{Session, Step};

/// A screen sighting counts for the lane state this long.
const SCREEN_FRESH_MS: u128 = 30_000;
/// Answers above this probability count as yes.
const YES: f64 = 0.6;

// ---------------------------------------------------------------- Which window is whose

/// The app in front, as the panel sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrontApp {
    pub bundle: String,
    pub name: String,
    /// The front window's title, when macOS lets the panel read it.
    pub title: String,
}

const TERMINALS: [&str; 9] = [
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "com.mitchellh.ghostty",
    "dev.warp.warp-stable",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "com.github.wez.wezterm",
    "co.zeit.hyper",
    "com.microsoft.vscode",
];

/// The lane a front window belongs to: the Claude desktop app, Antigravity (Gemini), or a
/// terminal whose title names claude, codex or gemini. A terminal with no telling title goes to
/// the agent whose log moved last, if one did in the last two minutes (`recent`, newest first).
pub fn lane_for(front: &FrontApp, recent: &[String]) -> Option<String> {
    let b = front.bundle.to_lowercase();
    let n = front.name.to_lowercase();
    if b == "com.anthropic.claudefordesktop" || n == "claude" {
        return Some("claude-app".into());
    }
    if b.contains("antigravity") || n.contains("antigravity") {
        return Some("gemini".into());
    }
    let terminal = TERMINALS.contains(&b.as_str()) || ["terminal", "iterm", "ghostty", "warp", "kitty", "alacritty", "wezterm"].iter().any(|t| n.contains(t));
    if !terminal {
        return None;
    }
    let t = front.title.to_lowercase();
    for (word, lane) in [("codex", "codex"), ("claude", "claude"), ("gemini", "gemini"), ("agy", "gemini")] {
        if t.split(|c: char| !c.is_alphanumeric()).any(|w| w == word) {
            return Some(lane.into());
        }
    }
    recent.first().cloned()
}

// ---------------------------------------------------------------- Screen state

#[derive(Clone, Debug, PartialEq)]
pub struct Sighting {
    pub at: u128,
    /// approval, error or clear
    pub what: &'static str,
}

#[derive(Default)]
struct Screen {
    mcp: Option<Mcp>,
    busy: bool,
    last_tick: u128,
    /// The newest frame, kept in memory only (for a later look; never written to disk).
    frame: Option<String>,
    /// Per lane: what the screen showed, when it changed.
    seen: HashMap<String, Vec<Sighting>>,
    /// Per lane: the app to bring forward to type into it, and when it was last in front.
    apps: HashMap<String, (String, u128)>,
    note: Option<String>,
    /// After a failure (Freefall missing, no frame), wait before trying again.
    retry_at: u128,
}

/// After a failed screen check, wait this long before the next one.
const RETRY_MS: u128 = 60_000;

/// Screen Recording isn't allowed: say so, and don't start Freefall (it would only fail, and
/// could make macOS ask again and again).
pub fn no_permission() -> Value {
    screen().lock().unwrap().note = Some("Allow Screen Recording for Halo (System Settings > Privacy & Security) to let Watch see agents' windows.".into());
    json!({ "ok": true, "checking": false })
}

fn screen() -> &'static Mutex<Screen> {
    static S: OnceLock<Mutex<Screen>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Screen::default()))
}

fn questions() -> Value {
    json!([
        {"name": "approval", "kind": "predicate",
         "instructions": "Does the front window show a coding agent waiting for the person: a permission or approval prompt, a yes/no or allow/deny question, or a request to confirm a command?"},
        {"name": "error", "kind": "predicate",
         "instructions": "Does the front window show an error: a failed command, a stack trace, failing tests, or an error message from the coding agent?"},
    ])
}

/// Probability per question name from a `freefall_decide` result.
pub fn decide_probs(r: &Value) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for a in payload(r) {
        let (Some(name), Some(p)) = (a["name"].as_str(), a["probability"].as_f64()) else { continue };
        out.insert(name.to_string(), p);
    }
    out
}

/// What a decision says the screen shows.
pub fn reading(p: &HashMap<String, f64>) -> &'static str {
    if p.get("approval").copied().unwrap_or(0.0) >= YES {
        "approval"
    } else if p.get("error").copied().unwrap_or(0.0) >= YES {
        "error"
    } else {
        "clear"
    }
}

/// Keep only changes: a lane's sightings record when what it shows changes.
pub fn record(seen: &mut Vec<Sighting>, at: u128, what: &'static str) -> bool {
    if seen.last().map(|s| s.what) == Some(what) {
        return false;
    }
    seen.push(Sighting { at, what });
    if seen.len() > 50 {
        seen.remove(0);
    }
    true
}

/// One screen check, called by the panel every second in Watch with the app in front. Runs at
/// most every `interval` seconds, off the caller's thread.
/// The gate is closed: no agent task is running. Stop Freefall and forget the last frame, so
/// nothing is seen until the next task starts.
pub fn pause() -> Value {
    let mut s = screen().lock().unwrap();
    s.mcp = None; // Drop stops the Freefall process
    s.frame = None;
    s.note = None;
    json!({ "ok": true, "checking": false, "paused": true })
}

/// May the screen look at `lane` now? Only while that agent's task is running (the Claude
/// app's lane follows Claude Code, whose sessions the app's Code tab writes).
pub fn allowed(lane: &str, working: &[String]) -> bool {
    let key = if lane == "claude-app" { "claude" } else { lane };
    working.iter().any(|w| w == key)
}

pub fn tick(front: FrontApp, recent: Vec<String>, working: Vec<String>) -> Value {
    if working.is_empty() {
        return pause();
    }
    let secs = crate::engine::watch_screen_secs();
    let now = now_ms();
    {
        let mut s = screen().lock().unwrap();
        if secs == 0 {
            s.note = Some("Screen checks are off (watch_screen_secs is 0 in ~/.halo/config.json).".into());
            return json!({ "ok": true, "checking": false });
        }
        if s.busy || now.saturating_sub(s.last_tick) < secs as u128 * 1000 || now < s.retry_at {
            return json!({ "ok": true, "checking": s.busy });
        }
        let Some(lane) = lane_for(&front, &recent).filter(|l| allowed(l, &working)) else { return json!({ "ok": true, "checking": false }) };
        s.busy = true;
        s.last_tick = now;
        s.apps.insert(lane.clone(), (front.name.clone(), now));
        drop(s);
        std::thread::spawn(move || {
            let r = look();
            let mut s = screen().lock().unwrap();
            s.busy = false;
            match r {
                Ok(p) => {
                    s.note = None;
                    let what = reading(&p);
                    let at = now_ms();
                    record(s.seen.entry(lane).or_default(), at, what);
                }
                Err(e) => {
                    s.note = Some(e);
                    s.mcp = None;
                    s.retry_at = now_ms() + RETRY_MS;
                }
            }
        });
    }
    json!({ "ok": true, "checking": true })
}

/// Ask Freefall for a frame and the two questions.
fn look() -> Result<HashMap<String, f64>, String> {
    let mut s = screen().lock().unwrap();
    let mut mcp = match s.mcp.take().filter(|m| m.pid_alive()) {
        Some(m) => m,
        None => Mcp::start()?,
    };
    drop(s);
    let obs = mcp.call("freefall_observe", json!({}), Duration::from_secs(20));
    let frame = obs.as_ref().ok().and_then(|r| r["content"].as_array()?.iter().find(|c| c["type"] == "image")?["data"].as_str().map(String::from));
    let r = mcp.call("freefall_decide", json!({ "questions": questions() }), Duration::from_secs(30));
    let mut s = screen().lock().unwrap();
    s.frame = frame;
    s.mcp = Some(mcp);
    drop(s);
    obs?;
    Ok(decide_probs(&r?))
}

/// The screen's sightings and the Claude app lane, merged into the log sessions.
pub fn merge_screen(sessions: &mut Vec<Session>, now: u128) -> Option<String> {
    let s = screen().lock().unwrap();
    merge(sessions, &s.seen, now);
    s.note.clone()
}

pub fn merge(sessions: &mut Vec<Session>, seen: &HashMap<String, Vec<Sighting>>, now: u128) {
    for (lane, list) in seen {
        let steps: Vec<Step> = list
            .iter()
            .filter(|x| x.what != "clear")
            .map(|x| Step {
                start: x.at,
                end: Some(x.at),
                kind: "screen",
                label: if x.what == "approval" { "screen: asks you".into() } else { "screen: error".into() },
                ok: Some(x.what != "error"),
                detail: if x.what == "approval" { "an approval prompt is on screen".into() } else { "an error is on screen".into() },
                ..Default::default()
            })
            .collect();
        let idx = match sessions.iter().position(|x| &x.agent == lane) {
            Some(i) => i,
            None => {
                if lane != "claude-app" || list.is_empty() {
                    continue;
                }
                sessions.push(Session { agent: lane.clone(), ..Default::default() });
                sessions.len() - 1
            }
        };
        let s = &mut sessions[idx];
        for st in steps {
            if st.kind == "screen" && st.ok == Some(false) {
                s.errors += 1;
            }
            s.steps.push(st);
        }
        s.steps.sort_by_key(|x| x.start);
        if let Some(e) = list.iter().rev().find(|x| x.what == "error") {
            s.screen_error_at = Some(e.at);
        }
        if let Some(last) = list.last() {
            s.last_event = s.last_event.max(last.at);
            if last.what == "approval" && now.saturating_sub(last.at) < SCREEN_FRESH_MS * 20 {
                s.screen_wait = true;
            }
        }
    }
}

// ---------------------------------------------------------------- Triggers

#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    pub agent: String,
    /// stuck, goal or screen
    pub kind: &'static str,
    /// Unique per occurrence, so one problem is judged once.
    pub key: String,
    /// What happened, for the card's title and the judge.
    pub reason: String,
}

/// What in a Watch snapshot needs help: stuck agents, broken goals, errors on screen.
pub fn triggers(snap: &Value) -> Vec<Trigger> {
    let mut out = Vec::new();
    for a in snap["agents"].as_array().cloned().unwrap_or_default() {
        let agent = a["agent"].as_str().unwrap_or("").to_string();
        if let Some(st) = a["stuck"].as_str() {
            out.push(Trigger { key: format!("stuck:{agent}:{st}"), reason: format!("looks stuck: {st}"), agent: agent.clone(), kind: "stuck" });
        }
        if let Some(at) = a["screen_error_at"].as_u64() {
            out.push(Trigger { key: format!("screen:{agent}:{at}"), reason: "shows an error on screen".into(), agent: agent.clone(), kind: "screen" });
        }
    }
    for g in snap["goals"].as_array().cloned().unwrap_or_default() {
        let text = g["text"].as_str().unwrap_or("");
        let mut by_agent: Vec<(String, String)> = Vec::new();
        for v in g["violations"].as_array().cloned().unwrap_or_default() {
            let pair = (v["agent"].as_str().unwrap_or("").to_string(), v["step"].as_str().unwrap_or("").to_string());
            if !by_agent.contains(&pair) {
                by_agent.push(pair);
            }
        }
        for (agent, step) in by_agent {
            out.push(Trigger {
                key: format!("goal:{}:{agent}:{step}", g["id"]),
                reason: format!("broke your goal \"{text}\" with `{step}`"),
                agent,
                kind: "goal",
            });
        }
    }
    out
}

// ---------------------------------------------------------------- The judge

pub fn label(agent: &str) -> &'static str {
    match agent {
        "claude-app" => "the Claude app",
        "claude" => "Claude Code",
        "codex" => "Codex",
        _ => "Gemini",
    }
}

/// The judge's prompt: what happened, the lane's recent steps, the goals and the diff summary.
pub fn prompt(t: &Trigger, steps: &[String], goals: &[String], diffstat: &str) -> String {
    let mut p = format!(
        "You help a person supervise a coding agent, {}. It {}.\n\nIts recent steps, oldest first:\n",
        label(&t.agent),
        t.reason
    );
    for s in steps.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
        p.push_str(&format!("- {s}\n"));
    }
    if steps.is_empty() {
        p.push_str("- (none in its log; seen on screen only)\n");
    }
    if !goals.is_empty() {
        p.push_str("\nThe person's goals for it:\n");
        for g in goals {
            p.push_str(&format!("- {g}\n"));
        }
    }
    if !diffstat.trim().is_empty() {
        p.push_str(&format!("\nUncommitted changes (git diff --stat):\n{}\n", diffstat.trim()));
    }
    p.push_str(
        "\nReply with exactly two lines and nothing else:\n\
         DIAGNOSIS: <one short sentence on what is going wrong>\n\
         MESSAGE: <a message of at most two sentences the person can send to the agent to get it back on track>\n",
    );
    p
}

/// (diagnosis, message) from the judge's reply. Tolerates markdown, quotes and extra lines.
pub fn parse_reply(reply: &str) -> Result<(String, String), String> {
    let clean = |s: &str| s.trim().trim_matches(|c| c == '*' || c == '`' || c == '"' || c == '\'' || c == ' ').trim().to_string();
    let mut diag = None;
    let mut msg = None;
    for line in reply.lines() {
        let l = line.trim().trim_start_matches(|c| c == '*' || c == '#' || c == '-' || c == ' ');
        let upper = l.to_uppercase();
        if let Some(rest) = upper.strip_prefix("DIAGNOSIS").map(|_| &l[9..]) {
            diag = Some(clean(rest.trim_start_matches(|c| c == '*' || c == ':' || c == ' ')));
        } else if let Some(rest) = upper.strip_prefix("MESSAGE").map(|_| &l[7..]) {
            msg = Some(clean(rest.trim_start_matches(|c| c == '*' || c == ':' || c == ' ')));
        }
    }
    let lines: Vec<&str> = reply.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let diag = diag.filter(|d| !d.is_empty()).or_else(|| lines.first().map(|l| clean(l)));
    let msg = msg.filter(|m| !m.is_empty()).or_else(|| (lines.len() > 1).then(|| clean(lines[1..].join(" ").as_str())));
    match (diag, msg) {
        (Some(d), Some(m)) if !d.is_empty() && !m.is_empty() => Ok((short(&d, 200), short(&m, 400))),
        _ => Err("The judge gave no usable answer.".into()),
    }
}

fn short(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

/// Haiku, for other parts of Halo (the conversation's follow-ups).
pub fn judge(prompt: &str) -> Result<String, String> {
    claude_judge(prompt)
}

pub fn short_text(s: &str, n: usize) -> String {
    short(s, n)
}

/// The real judge: Claude Code headless, Haiku, low effort, no tools, in Halo's own folder.
fn claude_judge(prompt: &str) -> Result<String, String> {
    let mut c = Command::new("claude");
    c.current_dir(state_dir());
    agent_env(&mut c);
    c.args(["-p", prompt, "--output-format", "text", "--model", "haiku", "--effort", "low"]);
    c.args(["--disallowedTools", "Bash", "Edit", "Write", "Read", "Glob", "Grep", "WebSearch", "WebFetch"]);
    let out = run(c, Duration::from_secs(90), None);
    if out.code != 0 || out.timed_out {
        return Err(format!("The judge failed: {}", short(&out.text, 160)));
    }
    Ok(out.text)
}

// ---------------------------------------------------------------- Suggestions

#[derive(Clone, Debug, Default)]
pub struct Suggestion {
    pub id: u32,
    pub agent: String,
    pub kind: String,
    pub reason: String,
    pub diagnosis: String,
    pub message: String,
    /// thinking, ready, failed, sent, dismissed
    pub state: String,
    pub note: Option<String>,
    pub created: u128,
}

#[derive(Default)]
struct Help {
    seen: HashSet<String>,
    list: Vec<Suggestion>,
    sent: HashMap<String, u32>,
    dismissed: HashMap<String, u32>,
}

fn help() -> &'static Mutex<Help> {
    static H: OnceLock<Mutex<Help>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(Help::default()))
}

/// The new triggers in a snapshot, each judged once (one open suggestion per agent).
pub fn consider(snap: &Value) {
    let ts = triggers(snap);
    let mut h = help().lock().unwrap();
    for t in ts {
        if h.seen.contains(&t.key) {
            continue;
        }
        if t.kind == "stuck" && crate::auto::enabled() {
            continue; // Auto-talk asks another agent instead
        }
        if h.list.iter().any(|s| s.agent == t.agent && matches!(s.state.as_str(), "thinking" | "ready")) {
            continue; // one at a time per agent; this one comes back if it persists
        }
        h.seen.insert(t.key.clone());
        let id = h.list.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        h.list.push(Suggestion { id, agent: t.agent.clone(), kind: t.kind.into(), reason: t.reason.clone(), state: "thinking".into(), created: now_ms(), ..Default::default() });
        let (steps, goals, cwd) = context(snap, &t.agent);
        std::thread::spawn(move || {
            let diffstat = cwd.map(|c| crate::git::git(std::path::Path::new(&c), &["diff", "--stat"]).unwrap_or_default()).unwrap_or_default();
            let p = prompt(&t, &steps, &goals, &diffstat);
            let r = claude_judge(&p).and_then(|reply| parse_reply(&reply));
            finish(id, r);
        });
    }
}

/// Fill suggestion `id` with the judge's answer.
/// A ready card from elsewhere (Auto-talk's advice for a stuck agent): sent only on a click.
pub fn add_ready(agent: &str, reason: &str, diagnosis: &str, message: &str) {
    let mut h = help().lock().unwrap();
    let id = h.list.iter().map(|s| s.id).max().unwrap_or(0) + 1;
    h.list.retain(|s| !(s.agent == agent && matches!(s.state.as_str(), "thinking" | "ready")));
    h.list.push(Suggestion { id, agent: agent.into(), kind: "stuck".into(), reason: reason.into(), diagnosis: diagnosis.into(), message: message.into(), state: "ready".into(), created: now_ms(), ..Default::default() });
}

pub fn finish(id: u32, r: Result<(String, String), String>) {
    let mut h = help().lock().unwrap();
    if let Some(s) = h.list.iter_mut().find(|s| s.id == id) {
        match r {
            Ok((d, m)) => {
                s.diagnosis = d;
                s.message = m;
                s.state = "ready".into();
            }
            Err(e) => {
                s.diagnosis = e;
                s.state = "failed".into();
            }
        }
    }
}

/// The lane's step labels, the goals for it, and its working folder.
fn context(snap: &Value, agent: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let lane = format!("{agent}-lane");
    let steps = snap["trace"]["spans"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| s["parent_id"].as_str() == Some(lane.as_str()) && s["kind"] != "goal")
                .map(|s| {
                    let st = if s["status"] == "error" { " (failed)" } else { "" };
                    format!("{}{st}", s["label"].as_str().unwrap_or(""))
                })
                .collect()
        })
        .unwrap_or_default();
    let goals = snap["goals"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|g| g["agents"].as_array().map(|x| x.is_empty() || x.iter().any(|y| y == agent)).unwrap_or(true))
                .filter_map(|g| g["text"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let cwd = snap["agents"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["agent"] == agent))
        .and_then(|x| x["cwd"].as_str().map(String::from))
        .or_else(crate::engine::configured_repo);
    (steps, goals, cwd)
}

pub fn dismiss(id: u32) {
    let mut h = help().lock().unwrap();
    let Some(i) = h.list.iter().position(|s| s.id == id) else { return };
    if h.list[i].state == "dismissed" || h.list[i].state == "sent" {
        return;
    }
    h.list[i].state = "dismissed".into();
    let a = h.list[i].agent.clone();
    *h.dismissed.entry(a).or_default() += 1;
}

/// Open suggestions (newest first) and the sent/dismissed counts per agent.
pub fn state() -> (Vec<Suggestion>, HashMap<String, u32>, HashMap<String, u32>) {
    let h = help().lock().unwrap();
    let open = h.list.iter().rev().filter(|s| matches!(s.state.as_str(), "thinking" | "ready" | "failed")).cloned().collect();
    (open, h.sent.clone(), h.dismissed.clone())
}

pub fn suggestion_json(s: &Suggestion) -> Value {
    json!({
        "id": s.id, "agent": s.agent, "kind": s.kind, "reason": s.reason, "diagnosis": s.diagnosis,
        "message": s.message, "state": s.state, "note": s.note,
    })
}

// ---------------------------------------------------------------- Send

/// The lines Freefall runs for a clicked Send: bring the agent's app forward, type the
/// message, press Return. Nothing else.
pub fn act_lines(app: &str, message: &str) -> Vec<String> {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let one_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    vec![format!("open \"{}\"", q(app)), "wait 400".into(), format!("type \"{}\"", q(&one_line)), "press enter".into()]
}

/// The app window to type into for an agent: where it was last seen in front.
fn app_for(agents: &[String]) -> Option<(String, String)> {
    let s = screen().lock().unwrap();
    s.apps
        .iter()
        .filter(|(lane, _)| agents.is_empty() || agents.contains(lane))
        .max_by_key(|(_, (_, at))| *at)
        .map(|(lane, (app, _))| (lane.clone(), app.clone()))
}

/// Type `message` into `agents`' window (the one last in front). Only ever called from a
/// click on Send. `suggestion`: the suggestion it answers, counted as sent on success.
pub fn send(agents: Vec<String>, message: &str, suggestion: Option<u32>) -> Value {
    let message = message.trim();
    if message.is_empty() {
        return json!({ "ok": false, "error": "The message is empty." });
    }
    let Some((lane, app)) = app_for(&agents) else {
        return json!({ "ok": false, "copy": true,
            "error": "I haven't seen that agent's window in front yet, so I copied the message instead. Paste it into the agent." });
    };
    let result = (|| -> Result<(), String> {
        let mut s = screen().lock().unwrap();
        let mut mcp = match s.mcp.take().filter(|m| m.pid_alive()) {
            Some(m) => m,
            None => Mcp::start()?,
        };
        drop(s);
        // Typing needs Drive, which only Freefall's app can grant.
        let obs = mcp.call("freefall_observe", json!({}), Duration::from_secs(20));
        let mode = obs
            .as_ref()
            .ok()
            .and_then(|r| payload(r).into_iter().find_map(|v| v["mode"].as_str().map(String::from)))
            .unwrap_or_default();
        let r = if mode == "drive" {
            mcp.call("freefall_act", json!({ "lines": act_lines(&app, message) }), Duration::from_secs(30)).and_then(|r| {
                let bad: Vec<String> = payload(&r)
                    .into_iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .filter(|t| {
                        let t = t.to_lowercase();
                        t.starts_with("error") || t.contains("blocked") || t.contains("refused") || t.contains("denied")
                    })
                    .collect();
                if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) }
            })
        } else {
            Err("consent".into())
        };
        screen().lock().unwrap().mcp = Some(mcp);
        r
    })();
    match result {
        Ok(()) => {
            let mut h = help().lock().unwrap();
            if let Some(id) = suggestion {
                if let Some(s) = h.list.iter_mut().find(|s| s.id == id) {
                    s.state = "sent".into();
                }
            }
            *h.sent.entry(lane.clone()).or_default() += 1;
            json!({ "ok": true, "agent": lane, "app": app })
        }
        Err(e) if e == "consent" => json!({ "ok": false, "copy": true, "consent": true,
            "error": "Allow Halo to type in Freefall: open Freefall and turn on Drive. I copied the message for now." }),
        Err(e) => json!({ "ok": false, "copy": true, "error": format!("{e} I copied the message instead.") }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn front(bundle: &str, name: &str, title: &str) -> FrontApp {
        FrontApp { bundle: bundle.into(), name: name.into(), title: title.into() }
    }

    #[test]
    fn lanes_from_the_front_window() {
        assert_eq!(lane_for(&front("com.anthropic.claudefordesktop", "Claude", ""), &[]).as_deref(), Some("claude-app"));
        assert_eq!(lane_for(&front("com.google.antigravity", "Antigravity", ""), &[]).as_deref(), Some("gemini"));
        assert_eq!(lane_for(&front("com.apple.Terminal", "Terminal", "~/shop — codex — 120×40"), &[]).as_deref(), Some("codex"));
        assert_eq!(lane_for(&front("com.mitchellh.ghostty", "Ghostty", "✳ claude"), &[]).as_deref(), Some("claude"));
        assert_eq!(lane_for(&front("com.googlecode.iterm2", "iTerm2", "zsh"), &["gemini".into()]).as_deref(), Some("gemini"));
        assert_eq!(lane_for(&front("com.googlecode.iterm2", "iTerm2", "zsh"), &[]), None);
        assert_eq!(lane_for(&front("com.apple.Safari", "Safari", "claude docs"), &["codex".into()]), None);
        // "claudette" is not "claude".
        assert_eq!(lane_for(&front("com.apple.Terminal", "Terminal", "claudette"), &[]), None);
    }

    #[test]
    fn decide_answers_and_changes() {
        let r = json!({"structuredContent": {"result": [
            {"name": "approval", "kind": "predicate", "probability": 0.82},
            {"name": "error", "kind": "predicate", "probability": 0.1}]}});
        assert_eq!(reading(&decide_probs(&r)), "approval");
        let r = json!({"content": [{"type": "text", "text": "{\"name\":\"error\",\"probability\":0.9}"},
                                   {"type": "text", "text": "{\"name\":\"approval\",\"probability\":0.2}"}]});
        assert_eq!(reading(&decide_probs(&r)), "error");
        assert_eq!(reading(&HashMap::new()), "clear");
        let mut seen = Vec::new();
        assert!(record(&mut seen, 1, "error"));
        assert!(!record(&mut seen, 2, "error"));
        assert!(record(&mut seen, 3, "clear"));
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn claude_app_lane_from_screen_only() {
        let mut sessions = vec![Session { agent: "codex".into(), ..Default::default() }];
        let mut seen = HashMap::new();
        seen.insert("claude-app".to_string(), vec![Sighting { at: 1000, what: "approval" }]);
        seen.insert("codex".to_string(), vec![Sighting { at: 2000, what: "error" }, Sighting { at: 3000, what: "clear" }]);
        merge(&mut sessions, &seen, 4000);
        let app = sessions.iter().find(|s| s.agent == "claude-app").unwrap();
        assert_eq!(app.steps.len(), 1);
        assert!(app.screen_wait);
        let codex = sessions.iter().find(|s| s.agent == "codex").unwrap();
        assert_eq!((codex.steps.len(), codex.errors), (1, 1));
        assert_eq!(codex.steps[0].kind, "screen");
    }

    #[test]
    fn triggers_from_a_snapshot() {
        let snap = json!({
            "agents": [
                {"agent": "codex", "stuck": "`npm test` failed 3×"},
                {"agent": "claude", "stuck": null, "screen_error_at": 1234},
                {"agent": "gemini", "stuck": null},
            ],
            "goals": [{"id": 1, "text": "use pnpm", "violations": [
                {"agent": "codex", "step": "npm test"}, {"agent": "codex", "step": "npm test"}]}],
        });
        let t = triggers(&snap);
        let kinds: Vec<(&str, &str)> = t.iter().map(|x| (x.agent.as_str(), x.kind)).collect();
        assert_eq!(kinds, vec![("codex", "stuck"), ("claude", "screen"), ("codex", "goal")]);
        assert_eq!(t[2].key, "goal:1:codex:npm test");
        assert!(t[2].reason.contains("use pnpm"));
    }

    #[test]
    fn judge_prompt_and_reply() {
        let t = Trigger { agent: "codex".into(), kind: "stuck", key: "k".into(), reason: "looks stuck: `npm test` failed 3×".into() };
        let p = prompt(&t, &["edit cart.ts".into(), "npm test (failed)".into()], &["use pnpm".into()], " src/cart.ts | 4 ++--\n");
        assert!(p.contains("Codex. It looks stuck"));
        assert!(p.contains("- npm test (failed)"));
        assert!(p.contains("- use pnpm"));
        assert!(p.contains("src/cart.ts | 4"));
        assert!(p.contains("DIAGNOSIS:") && p.contains("MESSAGE:"));

        let (d, m) = parse_reply("DIAGNOSIS: It keeps running npm, which ignores the pnpm lockfile.\nMESSAGE: Use pnpm test instead of npm test.").unwrap();
        assert_eq!(d, "It keeps running npm, which ignores the pnpm lockfile.");
        assert_eq!(m, "Use pnpm test instead of npm test.");
        let (d, m) = parse_reply("Sure!\n**Diagnosis:** Tests fail on a missing env var.\n**Message:** \"Set API_URL in .env.test, then rerun.\"").unwrap();
        assert_eq!(d, "Tests fail on a missing env var.");
        assert_eq!(m, "Set API_URL in .env.test, then rerun.");
        // No labels: first line, then the rest.
        let (d, m) = parse_reply("It is looping.\nStop and read the error.").unwrap();
        assert_eq!((d.as_str(), m.as_str()), ("It is looping.", "Stop and read the error."));
        assert!(parse_reply("").is_err());
        assert!(parse_reply("only one line").is_err());
    }

    #[test]
    fn mocked_judge_fills_the_suggestion() {
        // The judge is mocked: finish() takes what it would return.
        {
            let mut h = help().lock().unwrap();
            h.list.push(Suggestion { id: 900, agent: "codex".into(), state: "thinking".into(), ..Default::default() });
        }
        finish(900, parse_reply("DIAGNOSIS: a\nMESSAGE: b"));
        let (open, _, _) = state();
        let s = open.iter().find(|s| s.id == 900).unwrap();
        assert_eq!((s.state.as_str(), s.diagnosis.as_str(), s.message.as_str()), ("ready", "a", "b"));
        dismiss(900);
        dismiss(900); // counted once
        let (open, _, dismissed) = state();
        assert!(open.iter().all(|s| s.id != 900));
        assert_eq!(dismissed.get("codex"), Some(&1));
    }

    #[test]
    fn send_lines_are_only_open_type_return() {
        let l = act_lines("Terminal", "Use \"pnpm\"\nnot npm \\ ok");
        assert_eq!(l, vec![
            "open \"Terminal\"".to_string(),
            "wait 400".to_string(),
            "type \"Use \\\"pnpm\\\" not npm \\\\ ok\"".to_string(),
            "press enter".to_string(),
        ]);
    }
}
