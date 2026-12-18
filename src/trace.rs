//! Trace spans for each run (job): what every agent did and when, for the panel's timeline.
//! A span is one step: the agent as a whole, one CLI turn (model), a tool or command it ran,
//! a file it read or edited, a git step, a cross-review, a merge. Times are milliseconds from
//! the start of the job. Spans come from Fix This's own steps and from the agent CLIs' JSON
//! event streams, read line by line as the CLIs run.

use crate::util::now_ms;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[derive(Serialize, Clone)]
pub struct Span {
    pub id: String,
    pub parent_id: Option<String>,
    pub label: String,
    /// agent, model, tool or io
    pub kind: String,
    /// ok, error or cached (running while end_ms is null)
    pub status: String,
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub detail: Option<String>,
    /// 2 and up for a retry (a second fix round after review)
    pub attempt: u32,
}

struct Trace {
    start: u128,
    spans: Vec<Span>,
}

fn store() -> &'static Mutex<HashMap<String, Trace>> {
    static S: OnceLock<Mutex<HashMap<String, Trace>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Start recording a job's trace; its clock starts at `created` (ms since the epoch).
pub fn begin(job: &str, created: u128) {
    let mut s = store().lock().unwrap();
    if s.len() > 12 {
        // Keep the most recent traces only.
        let mut ids: Vec<(u128, String)> = s.iter().map(|(k, t)| (t.start, k.clone())).collect();
        ids.sort();
        for (_, k) in ids.iter().take(s.len() - 12) {
            s.remove(k);
        }
    }
    s.insert(job.to_string(), Trace { start: created, spans: Vec::new() });
}

fn offset(t: &Trace, at: u128) -> u64 {
    at.saturating_sub(t.start) as u64
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim().replace('\n', " ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// Open a span now. Returns its id ("" if the job has no trace).
pub fn open(job: &str, parent: Option<&str>, label: &str, kind: &str, detail: Option<String>) -> String {
    open_at(job, parent, label, kind, detail, now_ms(), 1)
}

pub fn open_at(job: &str, parent: Option<&str>, label: &str, kind: &str, detail: Option<String>, at: u128, attempt: u32) -> String {
    let mut s = store().lock().unwrap();
    let Some(t) = s.get_mut(job) else { return String::new() };
    let id = format!("s{}", t.spans.len() + 1);
    let start_ms = offset(t, at);
    t.spans.push(Span {
        id: id.clone(),
        parent_id: parent.filter(|p| !p.is_empty()).map(String::from),
        label: short(label, 80),
        kind: kind.into(),
        status: "ok".into(),
        start_ms,
        end_ms: None,
        detail: detail.map(|d| short(&d, 160)),
        attempt,
    });
    id
}

/// Close a span now with `status`; `detail` replaces the old one when given.
pub fn close(job: &str, id: &str, status: &str, detail: Option<String>) {
    let mut s = store().lock().unwrap();
    let Some(t) = s.get_mut(job) else { return };
    let end = offset(t, now_ms());
    if let Some(sp) = t.spans.iter_mut().find(|sp| sp.id == id) {
        if sp.end_ms.is_none() {
            sp.end_ms = Some(end.max(sp.start_ms));
        }
        sp.status = status.into();
        if let Some(d) = detail {
            sp.detail = Some(short(&d, 160));
        }
    }
}

/// Push a parent's end out to now (a merge after the agent finished).
pub fn extend(job: &str, id: &str) {
    let mut s = store().lock().unwrap();
    let Some(t) = s.get_mut(job) else { return };
    let end = offset(t, now_ms());
    if let Some(sp) = t.spans.iter_mut().find(|sp| sp.id == id) {
        if let Some(e) = sp.end_ms {
            sp.end_ms = Some(e.max(end));
        }
    }
}

/// The top-level span of `agent` in `job`, if any.
pub fn agent_span(job: &str, agent: &str) -> Option<String> {
    let s = store().lock().unwrap();
    let label = format!("agent.{agent}");
    s.get(job)?.spans.iter().find(|sp| sp.parent_id.is_none() && sp.label == label).map(|sp| sp.id.clone())
}

/// The trace of the newest fix job, for the panel. `runs` is that job's agents and states.
pub fn current(job: Option<(&str, Vec<(String, String)>)>) -> Value {
    let Some((id, runs)) = job else { return json!({ "run_id": null, "spans": [] }) };
    let s = store().lock().unwrap();
    let Some(t) = s.get(id) else { return json!({ "run_id": id, "spans": [] }) };
    let running = t.spans.iter().any(|sp| sp.end_ms.is_none());
    let agents: Vec<&String> = runs.iter().map(|(a, _)| a).collect();
    // Every one of Codex, Claude and Gemini is in this run and past "queued".
    // FIX_THIS_TRACE_ANY=1 (for testing without all three signed in): any agents will do.
    let any = std::env::var("FIX_THIS_TRACE_ANY").map(|v| v == "1").unwrap_or(false);
    let all_three = if any {
        !runs.is_empty() && runs.iter().all(|(_, st)| st != "queued")
    } else {
        ["codex", "claude", "gemini"].iter().all(|a| runs.iter().any(|(r, st)| r == a && st != "queued"))
    };
    json!({
        "run_id": id,
        "now_ms": offset(t, now_ms()),
        "running": running,
        "agents": agents,
        "all_three_started": all_three,
        "spans": t.spans,
    })
}

/// Turns one agent CLI's JSON event stream into spans under `parent` (the CLI turn's span).
pub struct Tracer {
    job: String,
    parent: String,
    agent: String,
    /// CLI item or tool id -> span id
    open: HashMap<String, String>,
    /// The model span between tool calls ("thinking"), if one is open.
    thinking: Option<String>,
    /// Items already closed (Codex sometimes sends no item.completed; see `codex`).
    done: std::collections::HashSet<String>,
    /// The CLI's final answer, when its stream carries one.
    pub reply: Option<String>,
}

impl Tracer {
    pub fn new(job: &str, parent: &str, agent: &str) -> Self {
        let mut t = Tracer { job: job.into(), parent: parent.into(), agent: agent.into(), open: HashMap::new(), thinking: None, done: Default::default(), reply: None };
        t.think();
        t
    }

    fn think(&mut self) {
        // agy reports its model steps itself (see `gemini`).
        if self.thinking.is_none() && !self.parent.is_empty() && self.agent != "gemini" {
            let label = format!("{}.model", self.agent);
            self.thinking = Some(open(&self.job, Some(&self.parent), &label, "model", None));
        }
    }

    fn stop_thinking(&mut self) {
        if let Some(id) = self.thinking.take() {
            close(&self.job, &id, "ok", None);
        }
    }

    fn tool_start(&mut self, key: &str, label: &str, kind: &str, detail: Option<String>) {
        self.stop_thinking();
        let id = open(&self.job, Some(&self.parent), label, kind, detail);
        self.open.insert(key.to_string(), id);
    }

    fn tool_end(&mut self, key: &str, ok: bool, detail: Option<String>) {
        if let Some(id) = self.open.remove(key) {
            close(&self.job, &id, if ok { "ok" } else { "error" }, detail);
        }
        self.done.insert(key.to_string());
        if self.open.is_empty() {
            self.think();
        }
    }

    /// Close whatever is still open when the CLI exits: fine if it exited cleanly.
    pub fn finish(&mut self) {
        self.finish_with(true);
    }

    pub fn finish_with(&mut self, ok: bool) {
        self.stop_thinking();
        for (k, id) in self.open.drain() {
            self.done.insert(k);
            close(&self.job, &id, if ok { "ok" } else { "error" }, if ok { None } else { Some("did not finish".into()) });
        }
    }

    /// Codex runs its items in order but does not always report their end: a new item (or
    /// its next message) means the earlier ones are over.
    fn codex_settle(&mut self, except: &str) {
        let keys: Vec<String> = self.open.keys().filter(|k| k.as_str() != except).cloned().collect();
        for k in keys {
            if let Some(id) = self.open.remove(&k) {
                close(&self.job, &id, "ok", None);
            }
            self.done.insert(k);
        }
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { return };
        match self.agent.as_str() {
            "claude" => self.claude(&v),
            "codex" => self.codex(&v),
            _ => self.gemini(&v),
        }
    }

    // Claude Code: --output-format stream-json --verbose
    fn claude(&mut self, v: &Value) {
        match v["type"].as_str() {
            Some("assistant") => {
                for c in v["message"]["content"].as_array().into_iter().flatten() {
                    if c["type"] == "tool_use" {
                        let name = c["name"].as_str().unwrap_or("tool");
                        let input = &c["input"];
                        let (kind, what) = match name {
                            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ("io", input["file_path"].as_str().map(file_name)),
                            "Read" => ("io", input["file_path"].as_str().map(file_name)),
                            "Bash" => ("tool", input["command"].as_str().map(|s| s.to_string())),
                            "Grep" | "Glob" => ("tool", input["pattern"].as_str().map(|s| s.to_string())),
                            _ => ("tool", None),
                        };
                        let label = format!("{} {}", name.to_lowercase(), what.clone().unwrap_or_default());
                        self.tool_start(c["id"].as_str().unwrap_or(""), label.trim(), kind, what);
                    }
                }
            }
            Some("user") => {
                for c in v["message"]["content"].as_array().into_iter().flatten() {
                    if c["type"] == "tool_result" {
                        let err = c["is_error"].as_bool().unwrap_or(false);
                        self.tool_end(c["tool_use_id"].as_str().unwrap_or(""), !err, None);
                    }
                }
            }
            Some("result") => {
                if let Some(r) = v["result"].as_str() {
                    self.reply = Some(r.to_string());
                }
                self.finish();
            }
            _ => {}
        }
    }

    // Codex: exec --json
    fn codex(&mut self, v: &Value) {
        let item = &v["item"];
        let key = item["id"].as_str().unwrap_or("").to_string();
        if self.done.contains(&key) {
            return;
        }
        if v["type"] == "item.started" || item["type"] == "agent_message" {
            self.codex_settle(&key);
        }
        match (v["type"].as_str(), item["type"].as_str()) {
            (Some("item.started"), Some("command_execution")) => {
                let cmd = unwrap_shell(item["command"].as_str().unwrap_or(""));
                self.tool_start(&key, &format!("exec {cmd}"), "tool", Some(cmd.clone()));
            }
            (Some("item.completed"), Some("command_execution")) => {
                let code = item["exit_code"].as_i64();
                if !self.open.contains_key(&key) {
                    let cmd = unwrap_shell(item["command"].as_str().unwrap_or(""));
                    self.tool_start(&key, &format!("exec {cmd}"), "tool", Some(cmd));
                }
                let ok = code == Some(0) && item["status"] != "failed";
                self.tool_end(&key, ok, code.map(|c| format!("exit {c}")));
            }
            (Some("item.started"), Some("file_change")) | (Some("item.completed"), Some("file_change")) => {
                let files: Vec<String> = item["changes"].as_array().into_iter().flatten()
                    .filter_map(|c| c["path"].as_str().map(file_name)).collect();
                if !self.open.contains_key(&key) {
                    self.tool_start(&key, &format!("edit {}", files.join(", ")), "io", Some(files.join(", ")));
                }
                if v["type"] == "item.completed" {
                    self.tool_end(&key, item["status"] != "failed", None);
                }
            }
            (Some("item.started"), Some("mcp_tool_call")) => {
                let name = item["tool"].as_str().unwrap_or("mcp");
                self.tool_start(&key, &format!("mcp {name}"), "tool", None);
            }
            (Some("item.completed"), Some("mcp_tool_call")) => self.tool_end(&key, item["status"] != "failed", None),
            (Some("item.completed"), Some("agent_message")) => {
                if let Some(t) = item["text"].as_str() {
                    self.reply = Some(t.to_string());
                }
            }
            (Some("turn.completed"), _) | (Some("turn.failed"), _) => self.finish(),
            _ => {}
        }
    }

    // Antigravity (agy): --output-format stream-json
    fn gemini(&mut self, v: &Value) {
        match v["event"].as_str() {
            Some("step_update") => {
                let st = &v["step_update"];
                let key = format!("step{}", st["step_index"]);
                let state = st["state"].as_str().unwrap_or("");
                match st["step_type"].as_str() {
                    Some("tool") => {
                        let name = st["tool_name"].as_str().unwrap_or("tool");
                        let p = &st["tool_info"]["parameters"];
                        let (kind, what) = match name {
                            "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "sed_file" | "view_file" | "read_file" => {
                                ("io", p["TargetFile"].as_str().or(p["Path"].as_str()).or(p["AbsolutePath"].as_str()).map(file_name))
                            }
                            "run_command" => ("tool", p["CommandLine"].as_str().map(String::from)),
                            _ => ("tool", None),
                        };
                        if !self.open.contains_key(&key) && state == "ACTIVE" {
                            let label = format!("{name} {}", what.clone().unwrap_or_default());
                            self.tool_start(&key, label.trim(), kind, what);
                        } else if state == "DONE" || state == "ERROR" {
                            if !self.open.contains_key(&key) {
                                let label = format!("{name} {}", what.clone().unwrap_or_default());
                                self.tool_start(&key, label.trim(), kind, what);
                            }
                            let err = st["tool_info"]["error"]["message"].as_str().map(|m| m.lines().next().unwrap_or("").to_string());
                            self.tool_end(&key, state == "DONE", err);
                        }
                    }
                    Some("agent_response") if state == "DONE" => {
                        // agy reports model steps when they end, with their duration.
                        let dur = (st["duration_seconds"].as_f64().unwrap_or(0.0) * 1000.0) as u128;
                        let tokens = st["usage"]["output_tokens"].as_u64();
                        self.stop_thinking();
                        let id = open_at(&self.job, Some(&self.parent), "gemini.model", "model", tokens.map(|t| format!("{t} tokens out")), now_ms().saturating_sub(dur), 1);
                        close(&self.job, &id, "ok", None);
                    }
                    _ => {}
                }
            }
            Some("result") => {
                if let Some(r) = v["result"]["response"].as_str() {
                    if !r.trim().is_empty() {
                        self.reply = Some(r.to_string());
                    }
                }
                self.finish();
            }
            _ => {}
        }
    }
}

fn file_name(p: &str) -> String {
    std::path::Path::new(p).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

/// `/bin/zsh -lc "ls -la"` -> `ls -la`
fn unwrap_shell(cmd: &str) -> String {
    for pre in ["/bin/zsh -lc ", "/bin/bash -lc ", "bash -lc ", "zsh -lc ", "/bin/zsh -c ", "/bin/bash -c ", "/bin/sh -c "] {
        if let Some(rest) = cmd.strip_prefix(pre) {
            return rest.trim_matches(|c| c == '"' || c == '\'').replace("\\\"", "\"");
        }
    }
    cmd.to_string()
}
