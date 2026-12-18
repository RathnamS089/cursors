//! Conversations: you write to one agent in Halo, Halo delivers it, reads the agent's reply,
//! and answers back for you until your goal is met (at most `MAX_TURNS` agent replies, with a
//! Stop button). Only conversations you start run on their own; Halo's own suggestions still
//! wait for your click.
//!
//! Delivery prefers each agent's own CLI, continuing the same session:
//! - Codex: `codex exec resume <id> <message>` (a fresh `codex exec` when there is none)
//! - Claude Code: `claude -p --resume <id> <message>`
//! - Antigravity CLI (Gemini): `agy -r <id> -p <message>`
//! Hosts without a CLI channel (the Antigravity IDE, the Claude app) are typed into through
//! Freefall, and the reply is read back from the agent's log.
//!
//! Relay: "Ask Claude to review Gemini's change" passes Gemini's last reply and its diff to Claude.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::util::{agent_env, now_ms, run, state_dir};
use crate::watch;

pub const MAX_TURNS: usize = 6;
const TURN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug)]
pub struct Turn {
    /// you, halo or the agent's id
    pub who: String,
    pub text: String,
    pub at: u128,
    /// What the panel shows when it differs from what was sent (a relay's long context).
    pub shown: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Conv {
    pub id: u32,
    pub agent: String,
    pub goal: String,
    pub relay_from: Option<String>,
    pub channel: String,
    pub cwd: Option<String>,
    pub session: Option<String>,
    pub turns: Vec<Turn>,
    /// sending, waiting, thinking, done, needs_you, stopped, failed
    pub state: String,
    pub note: Option<String>,
    pub stop: Arc<AtomicBool>,
    /// chat (you started it), or an automatic exchange: review, help, reconcile
    pub kind: String,
}

fn convs() -> &'static Mutex<Vec<Conv>> {
    static C: OnceLock<Mutex<Vec<Conv>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(load()))
}

fn store() -> PathBuf {
    state_dir().join("conversations.json")
}

/// Conversations survive a restart (the last 10); one that was running when Halo quit is stopped.
fn load() -> Vec<Conv> {
    if cfg!(test) {
        return vec![];
    }
    let v: Value = fs::read_to_string(store()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let s = |x: &Value, k: &str| x[k].as_str().map(String::from);
    v.as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|c| {
            let mut state = s(c, "state").unwrap_or_default();
            let mut note = s(c, "note");
            if matches!(state.as_str(), "sending" | "waiting" | "thinking" | "ready") {
                state = "stopped".into();
                note = Some("Halo quit during this conversation.".into());
            }
            Conv {
                id: c["id"].as_u64().unwrap_or(0) as u32,
                agent: s(c, "agent").unwrap_or_default(),
                goal: s(c, "goal").unwrap_or_default(),
                relay_from: s(c, "relay_from"),
                channel: s(c, "channel").unwrap_or_default(),
                cwd: s(c, "cwd"),
                session: s(c, "session"),
                turns: c["turns"].as_array().cloned().unwrap_or_default().iter().map(|t| Turn { who: s(t, "who").unwrap_or_default(), text: s(t, "text").unwrap_or_default(), at: t["at"].as_u64().unwrap_or(0) as u128, shown: s(t, "shown") }).collect(),
                state,
                note,
                stop: Arc::new(AtomicBool::new(false)),
                kind: s(c, "kind").unwrap_or_else(|| "chat".into()),
            }
        })
        .collect()
}

fn save(cs: &[Conv]) {
    if cfg!(test) {
        return;
    }
    let keep = cs.len().saturating_sub(10);
    let v: Vec<Value> = cs[keep..]
        .iter()
        .map(|c| json!({ "id": c.id, "agent": c.agent, "goal": c.goal, "relay_from": c.relay_from, "channel": c.channel, "cwd": c.cwd,
            "session": c.session, "state": c.state, "note": c.note, "kind": c.kind,
            "turns": c.turns.iter().map(|t| json!({ "who": t.who, "text": t.text, "at": t.at as u64, "shown": t.shown })).collect::<Vec<_>>() }))
        .collect();
    let _ = fs::write(store(), serde_json::to_string_pretty(&v).unwrap_or_default());
}

pub(crate) fn update(id: u32, f: impl FnOnce(&mut Conv)) {
    let mut cs = convs().lock().unwrap();
    if let Some(c) = cs.iter_mut().find(|c| c.id == id) {
        f(c);
    }
    save(&cs);
}

pub fn label(agent: &str) -> &'static str {
    crate::help::label(agent)
}

// ---------------------------------------------------------------- Reading replies

/// The agent's last answer in a log: Codex's agent message, Claude's assistant text, Gemini's
/// planner response.
pub fn last_reply(agent: &str, text: &str) -> Option<String> {
    let mut out: Option<String> = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let t = match agent {
            "codex" => {
                let p = &v["payload"];
                if v["type"] == "event_msg" && p["type"] == "agent_message" {
                    p["message"].as_str().map(String::from)
                } else if v["type"] == "event_msg" && p["type"] == "task_complete" {
                    p["last_agent_message"].as_str().map(String::from)
                } else {
                    None
                }
            }
            "claude" => {
                if v["type"] == "assistant" {
                    let parts: Vec<String> = v["message"]["content"]
                        .as_array()
                        .map(|a| a.iter().filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    (!parts.is_empty()).then(|| parts.join("\n"))
                } else {
                    None
                }
            }
            _ => (v["type"] == "PLANNER_RESPONSE").then(|| v["content"].as_str().map(String::from)).flatten(),
        };
        if let Some(t) = t.filter(|t| !t.trim().is_empty()) {
            out = Some(t.trim().to_string());
        }
    }
    out
}

/// The session id in a log's path.
pub fn session_id(agent: &str, path: &Path) -> Option<String> {
    match agent {
        "codex" => {
            let stem = path.file_stem()?.to_string_lossy().to_string();
            (stem.len() >= 36).then(|| stem[stem.len() - 36..].to_string())
        }
        "claude" => Some(path.file_stem()?.to_string_lossy().to_string()),
        _ => {
            let parts: Vec<String> = path.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
            let i = parts.iter().position(|p| p == "brain")?;
            parts.get(i + 1).cloned()
        }
    }
}

/// Gemini sessions from the Antigravity IDE (not the CLI) can only be typed into.
fn is_ide(path: &Path) -> bool {
    path.to_string_lossy().contains("/.gemini/antigravity/")
}

// ---------------------------------------------------------------- Channels

pub trait Channel: Send {
    /// Deliver one message and return the agent's reply.
    fn deliver(&mut self, message: &str) -> Result<String, String>;
    /// The session this channel continues (known after the first turn of a new one).
    fn session(&self) -> Option<String>;
}

pub struct Cli {
    pub agent: String,
    pub cwd: PathBuf,
    pub session: Option<String>,
    /// A relay reviewer reads and answers; it doesn't change the other agent's work.
    pub read_only: bool,
}

fn newest_since(agent: &str, since: u128, cwd: &Path) -> Option<PathBuf> {
    let want = fs::canonicalize(cwd).unwrap_or(cwd.to_path_buf());
    watch::candidates(agent, 8).into_iter().find(|p| {
        let s = watch::parse(agent, &fs::read_to_string(p).unwrap_or_default());
        let in_dir = s.cwd.map(|c| fs::canonicalize(&c).unwrap_or(PathBuf::from(c)) == want).unwrap_or(false);
        fs::metadata(p).and_then(|m| m.modified()).map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() >= since).unwrap_or(false) && in_dir
    })
}

impl Channel for Cli {
    fn deliver(&mut self, message: &str) -> Result<String, String> {
        let started = now_ms();
        let out_file = state_dir().join(format!("converse-{}.txt", crate::util::new_id()));
        let mut c;
        match self.agent.as_str() {
            "codex" => {
                c = Command::new("codex");
                c.arg("exec");
                if let Some(id) = &self.session {
                    // `resume` has no -s; without this it continues read-only and can't edit.
                    let mode = if self.read_only { "read-only" } else { "workspace-write" };
                    c.args(["resume", "-c", &format!("sandbox_mode=\"{mode}\"")]).arg(id);
                } else {
                    c.args(["-s", if self.read_only { "read-only" } else { "workspace-write" }]);
                }
                c.args(["--skip-git-repo-check", "-o"]).arg(&out_file).arg(message);
            }
            "claude" => {
                c = Command::new("claude");
                c.args(["-p", message, "--output-format", "json", "--model", "sonnet", "--permission-mode", if self.read_only { "plan" } else { "acceptEdits" }]);
                if let Some(id) = &self.session {
                    c.args(["--resume", id.as_str()]);
                }
            }
            _ => {
                c = Command::new("agy");
                if let Some(id) = &self.session {
                    c.args(["-r", id.as_str()]);
                }
                c.args(["-p", message, "--mode", if self.read_only { "plan" } else { "auto" }, "--sandbox", "--print-timeout", "900s"]);
            }
        }
        c.current_dir(&self.cwd);
        agent_env(&mut c);
        let out = run(c, TURN_TIMEOUT, None);
        if out.timed_out {
            return Err(format!("{} took longer than 15 minutes.", label(&self.agent)));
        }
        let reply = match self.agent.as_str() {
            "codex" => {
                let r = fs::read_to_string(&out_file).unwrap_or_default();
                let _ = fs::remove_file(&out_file);
                if self.session.is_none() {
                    self.session = newest_since("codex", started, &self.cwd).and_then(|p| session_id("codex", &p));
                }
                r
            }
            "claude" => {
                let v: Value = out.text.lines().rev().find_map(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null);
                if let Some(id) = v["session_id"].as_str() {
                    self.session = Some(id.to_string());
                }
                v["result"].as_str().unwrap_or("").to_string()
            }
            _ => {
                if self.session.is_none() {
                    self.session = newest_since("gemini", started, &self.cwd).and_then(|p| session_id("gemini", &p));
                }
                out.text.clone()
            }
        };
        let reply = reply.trim().to_string();
        if reply.is_empty() {
            let tail: String = out.text.lines().rev().take(3).collect::<Vec<_>>().join(" ");
            return Err(format!("{} gave no answer (exit {}): {}", label(&self.agent), out.code, crate::help::short_text(&tail, 160)));
        }
        Ok(reply)
    }

    fn session(&self) -> Option<String> {
        self.session.clone()
    }
}

/// Types into the agent's window through Freefall and reads the reply from its log.
pub struct Window {
    pub agent: String,
    pub log: Option<PathBuf>,
}

impl Channel for Window {
    fn deliver(&mut self, message: &str) -> Result<String, String> {
        let sent = now_ms();
        let r = crate::help::send(vec![self.agent.clone()], message, None);
        if r["ok"] != true {
            return Err(r["error"].as_str().unwrap_or("I couldn't type into the agent's window.").to_string());
        }
        let Some(log) = self.log.clone() else {
            return Err(format!("Sent. {} keeps no log, so its reply is in its window.", label(&self.agent)));
        };
        let deadline = sent + TURN_TIMEOUT.as_millis();
        while now_ms() < deadline {
            std::thread::sleep(Duration::from_secs(2));
            let text = fs::read_to_string(&log).unwrap_or_default();
            let s = watch::parse(&self.agent, &text);
            if s.idle && s.last_event > sent {
                return last_reply(&self.agent, &text).ok_or_else(|| "The agent finished without a written answer.".to_string());
            }
        }
        Err(format!("No answer from {} in 15 minutes.", label(&self.agent)))
    }

    fn session(&self) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------- Halo's side

#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    pub done: bool,
    pub asks_you: bool,
    pub next: String,
    pub why: String,
}

/// The reply says it needs a person: a permission or approval it can't get on its own.
pub fn needs_permission(reply: &str) -> bool {
    let r = reply.to_lowercase();
    [
        "permission denied", "requires approval", "need your approval", "needs your approval", "approve this", "grant permission",
        "was blocked by the sandbox", "sandbox rejected", "rejected the approval", "workspace is read-only", "read-only sandbox",
    ]
        .iter()
        .any(|w| r.contains(w))
}

pub fn judge_prompt(goal: &str, turns: &[Turn], agent: &str) -> String {
    let mut t = String::new();
    for x in turns.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
        let who = match x.who.as_str() { "you" => "PERSON", "halo" => "HALO", _ => "AGENT" };
        t.push_str(&format!("{who}: {}\n\n", crate::help::short_text(&x.text, 2500)));
    }
    format!(
        "You speak for a person in a conversation with a coding agent ({}). The person's goal:\n{goal}\n\n\
         The conversation so far:\n{t}\
         Decide what to do next. Answer with JSON only, no prose: \
         {{\"done\": true|false, \"asks_person\": true|false, \"next\": \"the next message to the agent\", \"why\": \"one short sentence\"}}.\n\
         done: the goal is met (or the agent clearly can't do it). asks_person: the agent asks something only the person can answer \
         (a preference, a secret, a permission). Otherwise write next: short, concrete, and never approve permissions or give credentials.",
        label(agent)
    )
}

pub fn parse_verdict(reply: &str) -> Result<Verdict, String> {
    let start = reply.find('{').ok_or("The judge didn't answer in JSON.")?;
    let end = reply.rfind('}').ok_or("The judge didn't answer in JSON.")?;
    let v: Value = serde_json::from_str(&reply[start..=end]).map_err(|e| format!("The judge's JSON didn't parse: {e}"))?;
    Ok(Verdict {
        done: v["done"].as_bool().unwrap_or(false),
        asks_you: v["asks_person"].as_bool().unwrap_or(false),
        next: v["next"].as_str().unwrap_or("").trim().to_string(),
        why: v["why"].as_str().unwrap_or("").trim().to_string(),
    })
}

pub type Judge = Box<dyn Fn(&str) -> Result<String, String> + Send>;

/// The conversation loop: send, read the reply, let the judge decide, repeat.
pub fn run_loop(id: u32, first: String, mut ch: Box<dyn Channel>, judge: Judge) {
    let mut msg = first;
    let mut who = "you".to_string();
    let mut replies = 0;
    let stop = convs().lock().unwrap().iter().find(|c| c.id == id).map(|c| c.stop.clone()).unwrap_or_default();
    loop {
        if stop.load(Ordering::SeqCst) {
            update(id, |c| { c.state = "stopped".into(); c.note = Some("Stopped.".into()); });
            return;
        }
        let m = msg.clone();
        let w = who.clone();
        update(id, |c| {
            let shown = (w == "you" && m != c.goal).then(|| match &c.relay_from {
                Some(f) => format!("{}\n\n+ {}'s last answer and the changes in its folder", c.goal, label(f)),
                None => c.goal.clone(),
            });
            c.turns.push(Turn { who: w, text: m, at: now_ms(), shown });
            c.state = "waiting".into();
        });
        let r = ch.deliver(&msg);
        let session = ch.session();
        let reply = match r {
            Ok(r) => r,
            Err(e) => {
                update(id, |c| { c.state = "failed".into(); c.note = Some(e); c.session = session.or(c.session.take()); });
                return;
            }
        };
        replies += 1;
        let agent = convs().lock().unwrap().iter().find(|c| c.id == id).map(|c| c.agent.clone()).unwrap_or_default();
        let rp = reply.clone();
        update(id, |c| {
            c.turns.push(Turn { who: c.agent.clone(), text: rp, at: now_ms(), shown: None });
            if session.is_some() {
                c.session = session;
            }
        });
        if stop.load(Ordering::SeqCst) {
            update(id, |c| { c.state = "stopped".into(); c.note = Some("Stopped.".into()); });
            return;
        }
        if needs_permission(&reply) {
            update(id, |c| { c.state = "needs_you".into(); c.note = Some(format!("{} needs a permission only you can give. I stopped here.", label(&agent))); });
            return;
        }
        if replies >= MAX_TURNS {
            update(id, |c| { c.state = "done".into(); c.note = Some(format!("Stopped after {MAX_TURNS} replies.")); });
            return;
        }
        update(id, |c| c.state = "thinking".into());
        let (goal, turns) = convs().lock().unwrap().iter().find(|c| c.id == id).map(|c| (c.goal.clone(), c.turns.clone())).unwrap_or_default();
        let v = judge(&judge_prompt(&goal, &turns, &agent)).and_then(|r| parse_verdict(&r));
        match v {
            Err(e) => {
                update(id, |c| { c.state = "failed".into(); c.note = Some(e); });
                return;
            }
            Ok(v) if v.done => {
                update(id, |c| { c.state = "done".into(); c.note = Some(if v.why.is_empty() { "Goal met.".into() } else { v.why }); });
                return;
            }
            Ok(v) if v.asks_you || v.next.is_empty() => {
                update(id, |c| { c.state = "needs_you".into(); c.note = Some(if v.why.is_empty() { format!("{} is asking you something.", label(&agent)) } else { v.why }); });
                return;
            }
            Ok(v) => {
                msg = v.next;
                who = "halo".into();
            }
        }
    }
}

fn haiku(prompt: &str) -> Result<String, String> {
    crate::help::judge(prompt)
}

// ---------------------------------------------------------------- Starting one

/// Which agent the text addresses, and which other agent's work it refers to:
/// "@codex add a --json flag", "Ask Claude to review Gemini's change".
pub fn address(text: &str) -> Option<(String, Option<String>, String)> {
    let t = text.trim();
    let lower = t.to_lowercase();
    let name = |w: &str| -> Option<&'static str> {
        match w.trim_matches(|c: char| !c.is_alphanumeric()).trim_end_matches("'s") {
            "codex" => Some("codex"),
            "claude" => Some("claude"),
            "gemini" | "antigravity" | "agy" => Some("gemini"),
            _ => None,
        }
    };
    let words: Vec<&str> = lower.split_whitespace().collect();
    let (agent, rest_at) = if let Some(w) = words.first().and_then(|w| w.strip_prefix('@')) {
        (name(w)?, 1)
    } else if words.len() > 1 && matches!(words[0], "tell" | "ask") {
        (name(words[1])?, 2)
    } else if let Some(w) = words.first().filter(|w| w.ends_with(':') || w.ends_with(',')) {
        (name(w)?, 1)
    } else {
        return None;
    };
    let rest: String = t.split_whitespace().skip(rest_at).collect::<Vec<_>>().join(" ");
    let rest = rest.trim_start_matches(|c: char| c == ',' || c == ':').trim();
    let rest = rest.strip_prefix("to ").unwrap_or(rest).to_string();
    let from = words[rest_at..].iter().filter_map(|w| name(w)).find(|a| *a != agent).map(String::from);
    Some((agent.to_string(), from, if rest.is_empty() { t.to_string() } else { rest }))
}

fn diff_of(cwd: &str) -> String {
    let mut c = Command::new("git");
    c.args(["-C", cwd, "diff", "HEAD", "--stat", "-p", "--no-color"]);
    let d = run(c, Duration::from_secs(20), None).text;
    let mut c = Command::new("git");
    c.args(["-C", cwd, "ls-files", "--others", "--exclude-standard"]);
    let new = run(c, Duration::from_secs(20), None).text;
    let mut out = crate::help::short_text(&d, 8000);
    if !new.trim().is_empty() {
        out.push_str(&format!("\nNew files: {}", new.split_whitespace().collect::<Vec<_>>().join(", ")));
    }
    out
}

/// The newest session of `agent` that isn't busy (never resume one mid-turn), in `dir` when given.
fn pick(agent: &str, dir: Option<&str>) -> Option<(PathBuf, watch::Session)> {
    let now = now_ms();
    watch::candidates(agent, 12).into_iter().find_map(|p| {
        let s = watch::parse(agent, &fs::read_to_string(&p).unwrap_or_default());
        let busy = watch::active(&s, now, 3 * 60_000, true);
        let here = dir.map(|d| s.cwd.as_deref().map(|c| same_dir(c, d)).unwrap_or(false)).unwrap_or(true);
        (!busy && here).then_some((p, s))
    })
}

fn same_dir(a: &str, b: &str) -> bool {
    let c = |x: &str| fs::canonicalize(x).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| x.to_string());
    c(a) == c(b)
}

/// Start a conversation from what you typed. `{ok, id}` or `{ok:false, error}`.
pub fn start(text: &str, repo: Option<&str>) -> Value {
    let Some((agent, from, goal)) = address(text) else {
        return json!({ "ok": false, "addressed": false, "error": "Start with an agent's name, like \"@Codex add a --json flag\" or \"Ask Claude to review Gemini's change\"." });
    };
    let mut first = goal.clone();
    let mut dir: Option<String> = repo.map(String::from);
    let mut read_only = false;
    if from.is_some() {
        let g = goal.to_lowercase();
        read_only = ["review", "check", "look at", "explain", "what do you think", "critique"].iter().any(|w| g.contains(w))
            && !["fix", "apply", "change", "implement"].iter().any(|w| g.contains(w));
    }
    // What another agent said in a conversation here comes first (its newest log might be
    // an unrelated session).
    let mine = from.as_ref().and_then(|f| {
        convs().lock().unwrap().iter().rev().find(|c| &c.agent == f && c.turns.iter().any(|t| &t.who == f)).map(|c| {
            (c.turns.iter().rev().find(|t| &t.who == f).map(|t| t.text.clone()).unwrap_or_default(), c.cwd.clone())
        })
    });
    if let (Some(f), Some((reply, cwd))) = (&from, mine) {
        let diff = cwd.as_deref().map(diff_of).unwrap_or_default();
        first = format!(
            "{goal}\n\n{} worked in {}. Its last answer:\n{}\n\nThe changes there now:\n```diff\n{}\n```",
            label(f),
            cwd.clone().unwrap_or_else(|| "an unknown folder".into()),
            crate::help::short_text(&reply, 3000),
            diff
        );
        dir = cwd.or(dir);
    } else if let Some(f) = &from {
        let Some((p, s)) = watch::candidates(f, 1).into_iter().next().map(|p| { let s = watch::parse(f, &fs::read_to_string(&p).unwrap_or_default()); (p, s) }) else {
            return json!({ "ok": false, "error": format!("I found no {} session to pass on.", label(f)) });
        };
        let reply = last_reply(f, &fs::read_to_string(&p).unwrap_or_default()).unwrap_or_else(|| "(no written answer)".into());
        let cwd = s.cwd.clone();
        let diff = cwd.as_deref().map(diff_of).unwrap_or_default();
        first = format!(
            "{goal}\n\n{} worked in {}. Its last answer:\n{}\n\nIts changes:\n```diff\n{}\n```",
            label(f),
            cwd.clone().unwrap_or_else(|| "an unknown folder".into()),
            crate::help::short_text(&reply, 3000),
            diff
        );
        dir = cwd.or(dir);
    }
    let picked = pick(&agent, dir.as_deref());
    let cwd = dir.clone().or_else(|| picked.as_ref().and_then(|(_, s)| s.cwd.clone()));
    let Some(cwd) = cwd else {
        return json!({ "ok": false, "error": format!("I don't know which folder {} should work in. Pick a repo first.", label(&agent)) });
    };
    // Continue that session if it is in this folder; a relay reviewer starts fresh there.
    let session = if read_only { None } else { picked.as_ref().filter(|(_, s)| s.cwd.as_deref().map(|c| same_dir(c, &cwd)).unwrap_or(false)).and_then(|(p, _)| session_id(&agent, p)) };
    let ide = agent == "gemini" && picked.as_ref().map(|(p, _)| is_ide(p)).unwrap_or(false) && session.is_some();
    let channel: Box<dyn Channel> = if ide {
        Box::new(Window { agent: agent.clone(), log: picked.as_ref().map(|(p, _)| p.clone()) })
    } else {
        Box::new(Cli { agent: agent.clone(), cwd: PathBuf::from(&cwd), session: session.clone(), read_only })
    };
    let id = begin(&agent, &goal, from, if ide { "window" } else { "cli" }, Some(cwd), session);
    std::thread::spawn(move || run_loop(id, first, channel, Box::new(haiku)));
    json!({ "ok": true, "id": id, "agent": agent })
}

/// Register a conversation (also used by the tests with a mock channel).
pub fn begin(agent: &str, goal: &str, from: Option<String>, channel: &str, cwd: Option<String>, session: Option<String>) -> u32 {
    let mut cs = convs().lock().unwrap();
    let id = cs.iter().map(|c| c.id).max().unwrap_or(0) + 1;
    cs.push(Conv {
        id,
        agent: agent.into(),
        goal: goal.into(),
        relay_from: from,
        channel: channel.into(),
        cwd,
        session,
        turns: vec![],
        state: "sending".into(),
        note: None,
        stop: Arc::new(AtomicBool::new(false)),
        kind: "chat".into(),
    });
    id
}

/// Add a turn (`shown`: shorter text for the panel).
pub(crate) fn push_turn(id: u32, who: &str, text: &str, shown: Option<String>) {
    update(id, |c| c.turns.push(Turn { who: who.into(), text: text.into(), at: now_ms(), shown }));
}

pub(crate) fn set_state(id: u32, state: &str, note: Option<String>) {
    update(id, |c| {
        c.state = state.into();
        if note.is_some() {
            c.note = note;
        }
    });
}

pub(crate) fn stopped(id: u32) -> bool {
    convs().lock().unwrap().iter().find(|c| c.id == id).map(|c| c.stop.load(Ordering::SeqCst)).unwrap_or(true)
}



pub fn stop(id: u32) {
    if get(id).map(|c| c.kind != "chat").unwrap_or(false) {
        crate::auto::pause(); // Stop on an automatic exchange pauses Auto-talk
    }
    update(id, |c| {
        c.stop.store(true, Ordering::SeqCst);
        if matches!(c.state.as_str(), "waiting" | "thinking" | "sending") {
            c.note = Some("Stopping after this turn…".into());
        } else if c.state == "ready" {
            c.state = "stopped".into();
        }
    });
}

pub fn close(id: u32) {
    let mut cs = convs().lock().unwrap();
    if let Some(c) = cs.iter().find(|c| c.id == id) {
        c.stop.store(true, Ordering::SeqCst);
    }
    cs.retain(|c| c.id != id);
    save(&cs);
}

pub fn get(id: u32) -> Option<Conv> {
    convs().lock().unwrap().iter().find(|c| c.id == id).cloned()
}

/// The conversations for the panel, newest first.
pub fn list_json() -> Value {
    let cs = convs().lock().unwrap();
    Value::Array(
        cs.iter()
            .rev()
            .map(|c| {
                json!({
                    "id": c.id, "agent": c.agent, "goal": c.goal, "relay_from": c.relay_from, "channel": c.channel, "kind": c.kind,
                    "state": c.state, "note": c.note, "max_turns": MAX_TURNS,
                    "replies": c.turns.iter().filter(|t| t.who != "you" && t.who != "halo").count(),
                    "turns": c.turns.iter().map(|t| json!({ "who": t.who, "text": t.text, "at": t.at, "shown": t.shown.clone().unwrap_or_else(|| plain(&t.text)) })).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// Markdown for the panel's plain text: `[todo.py](file:///…)` → `todo.py`, no `**`.
pub fn plain(md: &str) -> String {
    let mut out = String::new();
    let mut rest = md;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        if let (Some(close), Some(first)) = (after.find("]("), after.find(']')) {
            if close == first {
                let tail = &after[close + 2..];
                if let Some(end) = tail.find(')') {
                    out.push_str(&rest[..open]);
                    out.push_str(&after[..close]);
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push_str(&rest[..=open]);
        rest = after;
    }
    out.push_str(rest);
    out.replace("**", "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Mock {
        replies: VecDeque<Result<String, String>>,
        got: Arc<Mutex<Vec<String>>>,
    }
    impl Channel for Mock {
        fn deliver(&mut self, m: &str) -> Result<String, String> {
            self.got.lock().unwrap().push(m.to_string());
            self.replies.pop_front().unwrap_or(Ok("ok".into()))
        }
        fn session(&self) -> Option<String> {
            Some("s1".into())
        }
    }

    fn mock(replies: Vec<Result<&str, &str>>) -> (Box<dyn Channel>, Arc<Mutex<Vec<String>>>) {
        let got = Arc::new(Mutex::new(vec![]));
        (Box::new(Mock { replies: replies.into_iter().map(|r| r.map(String::from).map_err(String::from)).collect(), got: got.clone() }), got)
    }

    fn judge_seq(answers: Vec<&'static str>) -> Judge {
        let q = Mutex::new(VecDeque::from(answers));
        Box::new(move |_| Ok(q.lock().unwrap().pop_front().unwrap_or(r#"{"done":true}"#).to_string()))
    }

    #[test]
    fn back_and_forth_until_done() {
        let (ch, got) = mock(vec![Ok("Added the flag."), Ok("Tests pass now.")]);
        let id = begin("codex", "add --json", None, "cli", None, None);
        run_loop(id, "add --json".into(), ch, judge_seq(vec![r#"{"done":false,"next":"Run the tests too."}"#, r#"{"done":true,"why":"Flag added and tests pass."}"#]));
        let c = get(id).unwrap();
        assert_eq!(c.state, "done");
        assert_eq!(c.turns.iter().map(|t| t.who.as_str()).collect::<Vec<_>>(), vec!["you", "codex", "halo", "codex"]);
        assert_eq!(*got.lock().unwrap(), vec!["add --json", "Run the tests too."]);
        assert_eq!(c.session.as_deref(), Some("s1"));
    }

    #[test]
    fn stops_at_six_replies() {
        let (ch, got) = mock(vec![]);
        let id = begin("claude", "loop", None, "cli", None, None);
        run_loop(id, "go".into(), ch, Box::new(|_| Ok(r#"{"done":false,"next":"again"}"#.into())));
        assert_eq!(got.lock().unwrap().len(), MAX_TURNS);
        assert_eq!(get(id).unwrap().state, "done");
    }

    #[test]
    fn asks_you_and_permissions_stop_it() {
        let (ch, _) = mock(vec![Ok("Which database do you want?")]);
        let id = begin("gemini", "x", None, "cli", None, None);
        run_loop(id, "x".into(), ch, judge_seq(vec![r#"{"done":false,"asks_person":true,"why":"It asks which database."}"#]));
        assert_eq!(get(id).unwrap().state, "needs_you");
        let (ch, got) = mock(vec![Ok("The read-only sandbox rejected the approval request to edit `todo.py`.")]);
        let id = begin("codex", "x", None, "cli", None, None);
        run_loop(id, "x".into(), ch, judge_seq(vec![]));
        assert_eq!(get(id).unwrap().state, "needs_you");
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn stop_and_failure() {
        let (ch, got) = mock(vec![]);
        let id = begin("codex", "x", None, "cli", None, None);
        stop(id);
        run_loop(id, "x".into(), ch, judge_seq(vec![]));
        assert_eq!(get(id).unwrap().state, "stopped");
        assert!(got.lock().unwrap().is_empty());
        let (ch, _) = mock(vec![Err("codex is not signed in")]);
        let id = begin("codex", "x", None, "cli", None, None);
        run_loop(id, "x".into(), ch, judge_seq(vec![]));
        let c = get(id).unwrap();
        assert_eq!((c.state.as_str(), c.note.as_deref()), ("failed", Some("codex is not signed in")));
    }

    #[test]
    fn plain_text() {
        assert_eq!(plain("Fixed **all** in [todo.py](file:///x/todo.py#L1-L3): ok [sic]"), "Fixed all in todo.py: ok [sic]");
    }

    #[test]
    fn addressing() {
        assert_eq!(address("@Gemini fix what Claude found"), Some(("gemini".into(), Some("claude".into()), "fix what Claude found".into())));
        assert_eq!(address("@codex add a --json flag"), Some(("codex".into(), None, "add a --json flag".into())));
        assert_eq!(address("Ask Claude to review Gemini's change"), Some(("claude".into(), Some("gemini".into()), "review Gemini's change".into())));
        assert_eq!(address("Gemini: run the tests"), Some(("gemini".into(), None, "run the tests".into())));
        assert_eq!(address("don't touch package.json"), None);
        assert_eq!(address("use pnpm, not npm"), None);
    }

    #[test]
    fn replies_and_ids_from_logs() {
        let codex = r#"{"type":"event_msg","payload":{"type":"agent_message","message":"first"}}
{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Done: tests pass."}}"#;
        assert_eq!(last_reply("codex", codex).as_deref(), Some("Done: tests pass."));
        let claude = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"All set."}]}}"#;
        assert_eq!(last_reply("claude", claude).as_deref(), Some("All set."));
        assert_eq!(last_reply("gemini", r#"{"type":"PLANNER_RESPONSE","content":"Fixed it."}"#).as_deref(), Some("Fixed it."));
        assert_eq!(session_id("codex", Path::new("/x/rollout-2026-12-18T13-44-33-01a28837-92e7-7051-84f1-df67d315318a.jsonl")).as_deref(), Some("01a28837-92e7-7051-84f1-df67d315318a"));
        assert_eq!(session_id("gemini", Path::new("/h/.gemini/antigravity-cli/brain/abc/.system_generated/logs/transcript.jsonl")).as_deref(), Some("abc"));
        assert!(is_ide(Path::new("/h/.gemini/antigravity/brain/abc/x")));
        let v = parse_verdict("sure: {\"done\": false, \"next\": \"Add a test.\"}").unwrap();
        assert_eq!(v.next, "Add a test.");
    }
}
