//! Auto-talk: the agents speak to each other on their own, with Halo in the middle.
//!
//! Triggers (no message from you needed):
//! - review: an agent finished a task that changed files. Another agent reviews it read-only;
//!   Halo passes the findings back to the author to fix, then asks for a re-review, until the
//!   reviewer approves (at most 3 rounds, 6 replies).
//! - help: an agent is stuck or keeps failing. Another agent is asked for advice, read-only;
//!   the advice becomes a card for the stuck agent (its window is in use, so it waits for your click).
//! - reconcile: two agents changed the same file in the same folder. The later one is asked to
//!   make the file consistent with both changes.
//!
//! Limits: one exchange per agent at a time, an hourly cap (config `auto_per_hour`, 10),
//! anything that needs you (a question, a permission or sandbox refusal) stops the exchange and
//! shows it. Stop pauses Auto-talk. Exchanges run only through the agents' CLIs in the
//! background, in fresh sessions in the same folder, so nothing takes over your screen or
//! a session you have open; work from a GUI host (the Claude app's Code tab, the Antigravity
//! IDE) waits as a card for your click.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::converse::{self, last_reply, needs_permission, Channel, Cli};
use crate::util::now_ms;
use crate::watch::Session;

pub const MAX_ROUNDS: usize = 3;
pub const MAX_REPLIES: usize = 6;
/// Only tasks that finished this recently are reviewed (not old sessions at startup).
const FRESH_MS: u128 = 5 * 60_000;
/// After an exchange in a folder, no new one there for this long.
const COOLDOWN_MS: u128 = 10 * 60_000;

/// Makes the channel for one agent in one folder (the tests use a mock).
pub trait Factory: Send + Sync {
    fn channel(&self, agent: &str, cwd: &Path, read_only: bool) -> Box<dyn Channel>;
    fn installed(&self, agent: &str) -> bool;
}

pub struct Real;

impl Factory for Real {
    fn channel(&self, agent: &str, cwd: &Path, read_only: bool) -> Box<dyn Channel> {
        Box::new(Cli { agent: agent.into(), cwd: cwd.to_path_buf(), session: None, read_only })
    }
    fn installed(&self, agent: &str) -> bool {
        let bin = match agent { "gemini" => "agy", a => a };
        let h = crate::util::home();
        [h.join(".local/bin"), PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")].iter().any(|d| d.join(bin).exists())
    }
}

#[derive(Default)]
pub struct State {
    pub paused: bool,
    /// When each automatic exchange started (for the hourly cap).
    pub started: Vec<u128>,
    pub busy: HashSet<String>,
    pub seen: HashSet<String>,
    /// Sessions Halo's exchanges created: never a trigger themselves.
    pub ours: HashSet<String>,
    /// Folder → when an exchange there ended (or u128::MAX while one runs).
    pub folders: HashMap<String, u128>,
    pub turn: usize,
    pub talks: HashMap<String, u32>,
    /// Hand-offs for the timeline: (from, to, at, what).
    pub links: Vec<(String, String, u128, String)>,
    pub note: Option<String>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State::default()))
}

pub fn pause() {
    state().lock().unwrap().paused = true;
}

/// The switch in Watch: on resumes (and un-pauses), off turns Auto-talk off.
pub fn set(on: bool) {
    crate::engine::set_auto_talk(on);
    state().lock().unwrap().paused = !on;
}

pub fn enabled() -> bool {
    crate::engine::auto_talk().0 && !state().lock().unwrap().paused
}

fn link(from: &str, to: &str, what: &str) {
    let mut s = state().lock().unwrap();
    s.links.push((from.into(), to.into(), now_ms(), what.into()));
    let n = s.links.len();
    if n > 60 {
        s.links.drain(..n - 60);
    }
}

fn session_key(agent: &str, s: &Session) -> Option<String> {
    converse::session_id(agent, Path::new(&s.path))
}

/// A session hosted by a GUI app: typing there would take over your screen.
pub fn gui_hosted(s: &Session) -> bool {
    if s.agent == "gemini" {
        return s.path.contains("/.gemini/antigravity/");
    }
    if s.agent == "claude" {
        let head = fs::read_to_string(&s.path).map(|t| t.chars().take(20_000).collect::<String>()).unwrap_or_default();
        return head.contains("\"entrypoint\":\"claude-desktop\"");
    }
    false
}

fn same_dir(a: &str, b: &str) -> bool {
    let c = |x: &str| fs::canonicalize(x).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| x.to_string());
    c(a) == c(b)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub kind: &'static str,
    pub author: String,
    pub other: String,
    pub cwd: String,
    pub key: String,
    /// The author's (or stuck agent's) last answer, or the stuck reason.
    pub context: String,
    pub files: Vec<String>,
    /// Waits for your click (GUI host).
    pub needs_click: bool,
}

/// The other agent to bring in: round robin among installed, idle agents.
fn pick(st: &mut State, author: &str, f: &dyn Factory) -> Option<String> {
    let all = ["codex", "claude", "gemini"];
    for i in 0..all.len() {
        let a = all[(st.turn + i) % all.len()];
        if a != author && !st.busy.contains(a) && f.installed(a) {
            st.turn = (st.turn + i + 1) % all.len();
            return Some(a.to_string());
        }
    }
    None
}

/// What to start now. `stuck`: agent → reason, from the snapshot.
pub fn plan(st: &mut State, sessions: &[Session], stuck: &HashMap<String, String>, now: u128, cap: u32, f: &dyn Factory) -> Vec<Plan> {
    st.started.retain(|t| now.saturating_sub(*t) < 3_600_000);
    let mut out = Vec::new();
    let room = |st: &State, out: &Vec<Plan>| (st.started.len() + out.len()) < cap as usize;
    let cool = |st: &State, cwd: &str| st.folders.iter().any(|(d, t)| same_dir(d, cwd) && (*t == u128::MAX || now.saturating_sub(*t) < COOLDOWN_MS));
    let ours = |st: &State, s: &Session| session_key(&s.agent, s).map(|k| st.ours.contains(&k)).unwrap_or(false);
    let text = |s: &Session| fs::read_to_string(&s.path).ok().and_then(|t| last_reply(&s.agent, &t)).unwrap_or_default();

    // help: stuck agents
    for s in sessions {
        let Some(why) = stuck.get(&s.agent) else { continue };
        let Some(cwd) = s.cwd.clone() else { continue };
        let key = format!("help:{}:{}", s.path, why);
        if st.seen.contains(&key) || st.busy.contains(&s.agent) || ours(st, s) || !room(st, &out) {
            continue;
        }
        let Some(other) = pick(st, &s.agent, f) else { continue };
        st.seen.insert(key.clone());
        st.busy.insert(s.agent.clone());
        st.busy.insert(other.clone());
        let steps: Vec<String> = s.steps.iter().rev().take(10).rev().map(|x| format!("{}{}", x.label, if x.ok == Some(false) { " (failed)" } else { "" })).collect();
        out.push(Plan { kind: "help", author: s.agent.clone(), other, cwd, key, context: format!("{why}\nIts last steps: {}", steps.join("; ")), files: vec![], needs_click: false });
    }

    // reconcile: the same file changed by two agents in one folder
    for (i, a) in sessions.iter().enumerate() {
        for b in sessions.iter().skip(i + 1) {
            let (Some(ca), Some(cb)) = (&a.cwd, &b.cwd) else { continue };
            if !same_dir(ca, cb) || !a.idle || !b.idle || ours(st, a) || ours(st, b) {
                continue;
            }
            let files: Vec<String> = a.files.iter().filter(|x| b.files.contains(x)).cloned().collect();
            if files.is_empty() || now.saturating_sub(a.last_event.max(b.last_event)) > FRESH_MS {
                continue;
            }
            let (later, earlier) = if a.last_event >= b.last_event { (a, b) } else { (b, a) };
            let key = format!("reconcile:{}:{}:{}", ca, files.join(","), later.last_event);
            if st.seen.contains(&key) || st.busy.contains(&later.agent) || st.busy.contains(&earlier.agent) || cool(st, ca) || !room(st, &out) {
                continue;
            }
            st.seen.insert(key.clone());
            st.busy.insert(later.agent.clone());
            st.busy.insert(earlier.agent.clone());
            out.push(Plan { kind: "reconcile", author: later.agent.clone(), other: earlier.agent.clone(), cwd: ca.clone(), key, context: text(earlier), files, needs_click: gui_hosted(later) });
        }
    }

    // review: a finished task that changed files
    for s in sessions {
        let Some(cwd) = s.cwd.clone() else { continue };
        if !s.idle || s.files.is_empty() || now.saturating_sub(s.last_event) > FRESH_MS || ours(st, s) {
            continue;
        }
        let key = format!("review:{}:{}", s.path, s.last_event);
        if st.seen.contains(&key) || st.busy.contains(&s.agent) || cool(st, &cwd) || !room(st, &out) {
            continue;
        }
        let Some(other) = pick(st, &s.agent, f) else { continue };
        st.seen.insert(key.clone());
        st.busy.insert(s.agent.clone());
        st.busy.insert(other.clone());
        out.push(Plan { kind: "review", author: s.agent.clone(), other, cwd, key, context: text(s), files: s.files.clone(), needs_click: gui_hosted(s) });
    }
    for p in &out {
        st.started.push(now);
        st.folders.insert(p.cwd.clone(), u128::MAX);
    }
    out
}

fn label(a: &str) -> &'static str {
    converse::label(a)
}

pub fn diff(cwd: &str) -> String {
    let d = crate::git::git(Path::new(cwd), &["diff", "HEAD", "--no-color"]).unwrap_or_default();
    let new = crate::git::git(Path::new(cwd), &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
    let mut out = crate::help::short_text(&d, 9000);
    if !new.trim().is_empty() {
        out.push_str(&format!("\nNew files: {}", new.split_whitespace().collect::<Vec<_>>().join(", ")));
    }
    out
}

/// An answer that approves: "APPROVED …" (markdown allowed).
pub fn approved(r: &str) -> bool {
    r.trim_start_matches(|c: char| c == '*' || c == '#' || c.is_whitespace()).to_uppercase().starts_with("APPROVED")
}

/// An answer that needs the person: "QUESTION: …".
pub fn asks_you(r: &str) -> bool {
    r.trim_start_matches(|c: char| c == '*' || c == '#' || c.is_whitespace()).to_uppercase().starts_with("QUESTION")
}

const RULES: &str = "If you need something only the person can decide, start your answer with QUESTION: and ask it. Never ask for or approve permissions.";

/// Start an exchange (a thread); returns its conversation id.
pub fn launch(p: Plan, f: &'static dyn Factory) -> u32 {
    let goal = match p.kind {
        "review" => format!("{} reviews {}'s change", label(&p.other), label(&p.author)),
        "help" => format!("{} helps {}, which is stuck", label(&p.other), label(&p.author)),
        _ => format!("{} reconciles {} with {}'s change", label(&p.author), p.files.join(", "), label(&p.other)),
    };
    let id = converse::begin(&p.author, &goal, Some(p.other.clone()), "auto", Some(p.cwd.clone()), None);
    converse::update(id, |c| c.kind = p.kind.into());
    if p.needs_click {
        // Waiting on you holds nothing: not the agents, the folder or the hourly count.
        {
            let mut st = state().lock().unwrap();
            st.busy.remove(&p.author);
            st.busy.remove(&p.other);
            st.folders.remove(&p.cwd);
            st.started.pop();
        }
        // One waiting card per agent: a newer task replaces it.
        let old: Vec<u32> = READY.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().iter().filter(|(_, q)| q.author == p.author).map(|(i, _)| *i).collect();
        for o in old {
            READY.get().unwrap().lock().unwrap().remove(&o);
            converse::close(o);
        }
        converse::set_state(id, "ready", Some(format!("{} works in a window you use, so this waits for you. Start runs it in the background.", label(&p.author))));
        READY.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().insert(id, p);
        return id;
    }
    std::thread::spawn(move || run(id, p, f));
    id
}

static READY: OnceLock<Mutex<HashMap<u32, Plan>>> = OnceLock::new();

/// The Start button on a card that waited for your click.
pub fn start_ready(id: u32) -> Value {
    let p = READY.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().remove(&id);
    let Some(p) = p else { return json!({ "ok": false, "error": "That exchange can't be started any more." }) };
    converse::set_state(id, "sending", None);
    converse::update(id, |c| c.note = None);
    {
        let mut st = state().lock().unwrap();
        if st.busy.contains(&p.author) || st.busy.contains(&p.other) {
            READY.get().unwrap().lock().unwrap().insert(id, p);
            return json!({ "ok": false, "error": "One of these agents is in another exchange. Try again when it ends." });
        }
        st.busy.insert(p.author.clone());
        st.busy.insert(p.other.clone());
        st.started.push(now_ms());
    }
    std::thread::spawn(move || run(id, p, &Real));
    json!({ "ok": true })
}

/// Runs one exchange to its end, then frees its agents and folder.
pub fn run(id: u32, p: Plan, f: &dyn Factory) {
    match p.kind {
        "review" => review(id, &p, f),
        "help" => help(id, &p, f),
        _ => reconcile(id, &p, f),
    }
    let mut st = state().lock().unwrap();
    st.busy.remove(&p.author);
    st.busy.remove(&p.other);
    st.folders.insert(p.cwd.clone(), now_ms());
    *st.talks.entry(p.author.clone()).or_default() += 1;
    *st.talks.entry(p.other.clone()).or_default() += 1;
}

/// Deliver and record. Err: the exchange ended (state already set).
fn ask(id: u32, ch: &mut Box<dyn Channel>, from: &str, to: &str, msg: &str, shown: String) -> Result<String, ()> {
    if converse::stopped(id) {
        converse::set_state(id, "stopped", Some("Stopped. Auto-talk is paused.".into()));
        return Err(());
    }
    converse::push_turn(id, "halo", msg, Some(shown));
    converse::set_state(id, "waiting", None);
    link(from, to, "asks");
    let r = ch.deliver(msg);
    if let Some(s) = ch.session() {
        state().lock().unwrap().ours.insert(s);
    }
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            converse::set_state(id, "failed", Some(e));
            return Err(());
        }
    };
    converse::push_turn(id, to, &r, None);
    link(to, from, "answers");
    if needs_permission(&r) {
        converse::set_state(id, "needs_you", Some(format!("{} needs a permission only you can give. I stopped here.", label(to))));
        return Err(());
    }
    if asks_you(&r) {
        converse::set_state(id, "needs_you", Some(format!("{} has a question for you.", label(to))));
        return Err(());
    }
    if converse::stopped(id) {
        converse::set_state(id, "stopped", Some("Stopped. Auto-talk is paused.".into()));
        return Err(());
    }
    Ok(r)
}

fn review(id: u32, p: &Plan, f: &dyn Factory) {
    let cwd = Path::new(&p.cwd);
    let mut reviewer = f.channel(&p.other, cwd, true);
    let mut author = f.channel(&p.author, cwd, false);
    let (a, r) = (label(&p.author), label(&p.other));
    let mut msg = format!(
        "{a} just finished a task in {}. Review its change: is it correct and robust, and do the tests cover it? Report real problems only.\n\
         Start your answer with APPROVED if there are no real problems, otherwise with CHANGES: and list them. {RULES}\n\n\
         {a}'s last answer:\n{}\n\nThe change:\n```diff\n{}\n```",
        p.cwd,
        crate::help::short_text(&p.context, 3000),
        diff(&p.cwd)
    );
    let mut replies = 0;
    for round in 1..=MAX_ROUNDS {
        let shown = if round == 1 { format!("Asked {r} to review {a}'s change") } else { format!("Asked {r} to review again (round {round})") };
        let Ok(rev) = ask(id, &mut reviewer, &p.author, &p.other, &msg, shown) else { return };
        replies += 1;
        if approved(&rev) {
            converse::set_state(id, "done", Some(format!("{r} approved {a}'s change{}.", if round > 1 { format!(" after {round} rounds") } else { String::new() })));
            return;
        }
        if round == MAX_ROUNDS || replies >= MAX_REPLIES {
            converse::set_state(id, "needs_you", Some(format!("{r} still has concerns after {round} rounds. Over to you.")));
            return;
        }
        let fix = format!(
            "You ({a}) made a change in {} in another session. {r} reviewed it and found:\n\n{}\n\n\
             Fix the real problems, run the tests, and answer with what you changed. If you disagree with a point, say why. {RULES}",
            p.cwd,
            crate::help::short_text(&rev, 4000)
        );
        let Ok(done) = ask(id, &mut author, &p.other, &p.author, &fix, format!("Passed {r}'s findings to {a}")) else { return };
        replies += 1;
        msg = format!(
            "{a} answered your review:\n{}\n\nThe change now:\n```diff\n{}\n```\n\nStart with APPROVED if the problems are fixed, otherwise CHANGES: and what's left. {RULES}",
            crate::help::short_text(&done, 3000),
            diff(&p.cwd)
        );
    }
}

fn help(id: u32, p: &Plan, f: &dyn Factory) {
    let mut helper = f.channel(&p.other, Path::new(&p.cwd), true);
    let (a, h) = (label(&p.author), label(&p.other));
    let msg = format!(
        "{a} is working in {} and looks stuck: {}\n\nLook at the code (don't change anything) and give {a} short, concrete advice to get unstuck. {RULES}",
        p.cwd, p.context
    );
    let Ok(advice) = ask(id, &mut helper, &p.author, &p.other, &msg, format!("Asked {h} how {a} can get unstuck")) else { return };
    let text = format!("{h} suggests: {}", crate::help::short_text(&advice, 1200));
    crate::help::add_ready(&p.author, &format!("is stuck · advice from {h}"), &p.context, &text);
    converse::set_state(id, "done", Some(format!("{h}'s advice is ready as a card for {a}. Its window is in use, so it's sent when you click Send.")));
}

fn reconcile(id: u32, p: &Plan, f: &dyn Factory) {
    let mut later = f.channel(&p.author, Path::new(&p.cwd), false);
    let (a, o) = (label(&p.author), label(&p.other));
    let msg = format!(
        "You ({a}) and {o} both changed {} in {}. Make sure the file{} keep{} what both of you intended and stay consistent, \
         run the tests, and answer with what you changed.\n\n{o}'s last answer:\n{}\n\nThe changes now:\n```diff\n{}\n```\n{RULES}",
        p.files.join(", "),
        p.cwd,
        if p.files.len() > 1 { "s" } else { "" },
        if p.files.len() > 1 { "" } else { "s" },
        crate::help::short_text(&p.context, 2000),
        diff(&p.cwd)
    );
    if ask(id, &mut later, &p.other, &p.author, &msg, format!("Asked {a} to reconcile its change with {o}'s")).is_ok() {
        converse::set_state(id, "done", Some(format!("{a} reconciled the change.")));
    }
}

/// Called with every Watch snapshot: start what the triggers call for.
pub fn consider(sessions: &[Session], snap: &Value, now: u128) {
    let (on, cap) = crate::engine::auto_talk();
    let mut st = state().lock().unwrap();
    if !on || st.paused {
        return;
    }
    let stuck: HashMap<String, String> = snap["agents"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|a| Some((a["agent"].as_str()?.to_string(), a["stuck"].as_str()?.to_string())))
        .collect();
    let plans = plan(&mut st, sessions, &stuck, now, cap, &Real);
    st.note = (st.started.len() >= cap as usize).then(|| format!("Reached {cap} automatic exchanges this hour; more wait until the hour is up."));
    drop(st);
    for p in plans {
        launch(p, &Real);
    }
}

/// For the snapshot: the switch, the count this hour, per-agent counts and the hand-offs.
pub fn add(v: &mut Value, now: u128) {
    let (on, cap) = crate::engine::auto_talk();
    let st = state().lock().unwrap();
    let hour = st.started.iter().filter(|t| now.saturating_sub(**t) < 3_600_000).count();
    v["auto"] = json!({ "on": on && !st.paused, "enabled": on, "paused": st.paused, "this_hour": hour, "cap": cap, "note": st.note });
    if let Some(agents) = v["agents"].as_array_mut() {
        for a in agents {
            let n = a["agent"].as_str().and_then(|x| st.talks.get(x)).copied().unwrap_or(0);
            a["talks"] = json!(n);
        }
    }
    // A span on each lane for every hand-off, linked to its pair, for the timeline's arrows.
    let t0 = now.saturating_sub(v["trace"]["now_ms"].as_u64().unwrap_or(0) as u128);
    let lanes: HashSet<String> = v["trace"]["spans"].as_array().map(|s| s.iter().filter(|x| x["kind"] == "agent").filter_map(|x| x["id"].as_str().map(String::from)).collect()).unwrap_or_default();
    let mut extra = Vec::new();
    for (i, (from, to, at, what)) in st.links.iter().enumerate() {
        let (fl, tl) = (format!("{from}-lane"), format!("{to}-lane"));
        if *at < t0 || !lanes.contains(&fl) || !lanes.contains(&tl) {
            continue;
        }
        let rel = (at - t0) as u64;
        let verb = if what == "asks" { "→" } else { "←" };
        extra.push(json!({ "id": format!("talk-{i}-a"), "parent_id": fl, "label": format!("{verb} {}", label(to)), "kind": "talk", "status": "ok",
            "start_ms": rel, "end_ms": rel, "detail": format!("Halo passed this to {}", label(to)), "short": "auto-talk", "attempt": 1, "link": format!("talk-{i}-b") }));
        extra.push(json!({ "id": format!("talk-{i}-b"), "parent_id": tl, "label": format!("from {}", label(from)), "kind": "talk", "status": "ok",
            "start_ms": rel, "end_ms": rel, "detail": format!("from {} through Halo", label(from)), "short": "auto-talk", "attempt": 1, "link": format!("talk-{i}-a") }));
    }
    if let Some(spans) = v["trace"]["spans"].as_array_mut() {
        spans.extend(extra);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// Scripted replies per agent; records what each was sent and whether read-only.
    struct Mock {
        replies: Arc<Mutex<HashMap<String, VecDeque<Result<String, String>>>>>,
        sent: Arc<Mutex<Vec<(String, bool, String)>>>,
    }
    struct MockCh {
        agent: String,
        ro: bool,
        replies: Arc<Mutex<HashMap<String, VecDeque<Result<String, String>>>>>,
        sent: Arc<Mutex<Vec<(String, bool, String)>>>,
    }
    impl Channel for MockCh {
        fn deliver(&mut self, m: &str) -> Result<String, String> {
            self.sent.lock().unwrap().push((self.agent.clone(), self.ro, m.to_string()));
            self.replies.lock().unwrap().get_mut(&self.agent).and_then(|q| q.pop_front()).unwrap_or(Ok("APPROVED".into()))
        }
        fn session(&self) -> Option<String> {
            Some(format!("mock-{}", self.agent))
        }
    }
    impl Factory for Mock {
        fn channel(&self, agent: &str, _: &Path, ro: bool) -> Box<dyn Channel> {
            Box::new(MockCh { agent: agent.into(), ro, replies: self.replies.clone(), sent: self.sent.clone() })
        }
        fn installed(&self, a: &str) -> bool {
            a != "nobody"
        }
    }
    fn mock(r: Vec<(&str, Vec<&str>)>) -> Mock {
        let mut m = HashMap::new();
        for (a, xs) in r {
            m.insert(a.to_string(), xs.into_iter().map(|x| Ok(x.to_string())).collect());
        }
        Mock { replies: Arc::new(Mutex::new(m)), sent: Arc::new(Mutex::new(vec![])) }
    }
    fn plan_for(kind: &'static str) -> Plan {
        Plan { kind, author: "codex".into(), other: "claude".into(), cwd: "/nonexistent".into(), key: "k".into(), context: "done".into(), files: vec!["a.py".into()], needs_click: false }
    }
    fn sess(agent: &str, path: &str, cwd: &str, idle: bool, at: u128, files: &[&str]) -> Session {
        Session { agent: agent.into(), path: path.into(), cwd: Some(cwd.into()), idle, last_event: at, files: files.iter().map(|x| x.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn review_fix_and_approve() {
        let m = mock(vec![("claude", vec!["CHANGES: no test for empty input", "APPROVED, looks good"]), ("codex", vec!["Added the test; all pass."])]);
        let id = converse::begin("codex", "review", Some("claude".into()), "auto", None, None);
        review(id, &plan_for("review"), &m);
        let c = converse::get(id).unwrap();
        assert_eq!(c.state, "done", "{:?}", c.note);
        let sent = m.sent.lock().unwrap();
        let who: Vec<(&str, bool)> = sent.iter().map(|(a, ro, _)| (a.as_str(), *ro)).collect();
        assert_eq!(who, vec![("claude", true), ("codex", false), ("claude", true)]);
        assert!(sent[1].2.contains("no test for empty input"), "findings reach the author");
        assert!(sent[2].2.contains("Added the test"), "the author's answer reaches the reviewer");
    }

    #[test]
    fn review_stops_after_three_rounds() {
        let m = mock(vec![("claude", vec!["CHANGES: a", "CHANGES: b", "CHANGES: c"]), ("codex", vec!["fixed", "fixed"])]);
        let id = converse::begin("codex", "review", Some("claude".into()), "auto", None, None);
        review(id, &plan_for("review"), &m);
        assert_eq!(converse::get(id).unwrap().state, "needs_you");
        assert_eq!(m.sent.lock().unwrap().len(), 5);
    }

    #[test]
    fn questions_permissions_and_failures_stop_it() {
        for (reply, state) in [("QUESTION: which database should it use?", "needs_you"), ("The read-only sandbox rejected the approval request.", "needs_you")] {
            let m = mock(vec![("claude", vec![reply])]);
            let id = converse::begin("codex", "r", Some("claude".into()), "auto", None, None);
            review(id, &plan_for("review"), &m);
            assert_eq!(converse::get(id).unwrap().state, state, "{reply}");
            assert_eq!(m.sent.lock().unwrap().len(), 1);
        }
        let m = Mock { replies: Arc::new(Mutex::new(HashMap::from([("claude".to_string(), VecDeque::from([Err("not signed in".to_string())]))]))), sent: Arc::new(Mutex::new(vec![])) };
        let id = converse::begin("codex", "r", Some("claude".into()), "auto", None, None);
        review(id, &plan_for("review"), &m);
        assert_eq!(converse::get(id).unwrap().state, "failed");
    }

    #[test]
    fn stop_ends_it() {
        let m = mock(vec![("claude", vec!["CHANGES: x"])]);
        let id = converse::begin("codex", "r", Some("claude".into()), "auto", None, None);
        converse::update(id, |c| c.stop.store(true, std::sync::atomic::Ordering::SeqCst));
        review(id, &plan_for("review"), &m);
        assert_eq!(converse::get(id).unwrap().state, "stopped");
        assert!(m.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn help_makes_a_card_and_reconcile_asks_the_later_agent() {
        let m = mock(vec![("claude", vec!["Use pnpm, the repo has a pnpm lockfile."])]);
        let id = converse::begin("codex", "h", Some("claude".into()), "auto", None, None);
        help(id, &plan_for("help"), &m);
        assert_eq!(converse::get(id).unwrap().state, "done");
        assert!(m.sent.lock().unwrap()[0].1, "the helper only reads");
        let (open, _, _) = crate::help::state();
        assert!(open.iter().any(|s| s.agent == "codex" && s.message.contains("pnpm lockfile") && s.state == "ready"));
        let m = mock(vec![("codex", vec!["Merged both."])]);
        let id = converse::begin("codex", "r", Some("gemini".into()), "auto", None, None);
        reconcile(id, &plan_for("reconcile"), &m);
        assert_eq!(converse::get(id).unwrap().state, "done");
        let sent = m.sent.lock().unwrap();
        assert_eq!((sent[0].0.as_str(), sent[0].1), ("codex", false));
    }

    #[test]
    fn triggers_and_limits() {
        let m = mock(vec![]);
        let now = 10_000_000;
        let mut st = State::default();
        let none = HashMap::new();
        // A fresh finished task with files → one review, by another agent.
        let a = sess("codex", "/l/a.jsonl", "/w/one", true, now - 1000, &["x.py"]);
        let p = plan(&mut st, &[a.clone()], &none, now, 10, &m);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].kind, p[0].author.as_str()), ("review", "codex"));
        assert_ne!(p[0].other, "codex");
        // Same task again: seen. And the agents are busy.
        assert!(plan(&mut st, &[a.clone()], &none, now, 10, &m).is_empty());
        // Old, unfinished, or file-less tasks: nothing.
        let mut st = State::default();
        assert!(plan(&mut st, &[sess("codex", "/l/b", "/w/two", true, now - 20 * 60_000, &["x"])], &none, now, 10, &m).is_empty());
        assert!(plan(&mut st, &[sess("codex", "/l/c", "/w/three", false, now, &["x"])], &none, now, 10, &m).is_empty());
        assert!(plan(&mut st, &[sess("codex", "/l/d", "/w/four", true, now, &[])], &none, now, 10, &m).is_empty());
        // Halo's own sessions never trigger.
        let mut st = State::default();
        st.ours.insert("d".into());
        assert!(plan(&mut st, &[sess("claude", "/l/d.jsonl", "/w/five", true, now, &["x"])], &none, now, 10, &m).is_empty());
        // Hourly cap.
        let mut st = State::default();
        st.started = vec![now - 1000; 10];
        assert!(plan(&mut st, &[sess("codex", "/l/e", "/w/six", true, now, &["x"])], &none, now, 10, &m).is_empty());
        // One exchange per agent at a time; and a cooling folder waits.
        let mut st = State::default();
        st.busy.insert("codex".into());
        assert!(plan(&mut st, &[sess("codex", "/l/f", "/w/seven", true, now, &["x"])], &none, now, 10, &m).is_empty());
        let mut st = State::default();
        st.folders.insert("/w/eight".into(), now - 60_000);
        assert!(plan(&mut st, &[sess("codex", "/l/g", "/w/eight", true, now, &["x"])], &none, now, 10, &m).is_empty());
        // Stuck → help; same file in one folder → reconcile by the later agent.
        let mut st = State::default();
        let stuck = HashMap::from([("gemini".to_string(), "`npm test` failed 3×".to_string())]);
        let p = plan(&mut st, &[sess("gemini", "/l/h", "/w/nine", false, now, &[])], &stuck, now, 10, &m);
        assert_eq!((p[0].kind, p[0].author.as_str()), ("help", "gemini"));
        let mut st = State::default();
        let x = sess("codex", "/l/i", "/w/ten", true, now - 5000, &["a.py"]);
        let y = sess("claude", "/l/j", "/w/ten", true, now - 1000, &["a.py"]);
        let p = plan(&mut st, &[x, y], &none, now, 10, &m);
        assert_eq!((p[0].kind, p[0].author.as_str(), p[0].other.as_str()), ("reconcile", "claude", "codex"));
        // Round robin: the reviewer changes from one task to the next.
        let mut st = State::default();
        let r1 = plan(&mut st, &[sess("gemini", "/l/k", "/w/k", true, now, &["x"])], &none, now, 10, &m)[0].other.clone();
        st.busy.clear();
        let r2 = plan(&mut st, &[sess("gemini", "/l/l", "/w/l", true, now, &["x"])], &none, now, 10, &m)[0].other.clone();
        assert_ne!(r1, r2);
    }

    #[test]
    fn verdicts() {
        assert!(approved("**APPROVED** — fine"));
        assert!(!approved("CHANGES: missing test"));
        assert!(asks_you("QUESTION: which db?"));
    }
}
