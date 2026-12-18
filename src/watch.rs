//! Watch mode: follow the person's own coding agents (Claude Code, Codex, Antigravity/Gemini)
//! by reading, never writing, the session logs each CLI keeps on disk, and turn them into
//! timeline lanes and per-agent stats.
//!
//! Logs read:
//! - Claude Code: `~/.claude/projects/<project>/<session>.jsonl`; one JSON object per line with
//!   `type` (user, assistant, cost-state, …), `timestamp`, `cwd`, and `message.content` items
//!   (`thinking`, `tool_use` {id, name, input}, `tool_result` {tool_use_id, is_error}, `text`)
//!   plus `message.usage` token counts.
//! - Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`; `{timestamp, type, payload}` with
//!   `session_meta`/`turn_context` (cwd, model), `response_item` (`reasoning`, `custom_tool_call`
//!   and `function_call` with `call_id`, and their `*_output` carrying `exit_code`), and
//!   `event_msg` (`task_started`, `task_complete`, `token_count`, `error`).
//! - Antigravity (`agy`, Gemini): `~/.gemini/antigravity*/brain/<id>/.system_generated/logs/transcript.jsonl`;
//!   steps `{type, status, created_at, …}`: `USER_INPUT`, `PLANNER_RESPONSE` (thinking,
//!   tool_calls, token counts), then one `GENERIC` result per tool call (`exit_code`, `error`).
//!
//! Nothing here calls a model or touches another app; phase 1 only observes.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use crate::util::{home, now_ms};

/// How much of a log's end is read: enough for a long session's recent turns.
const TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Lanes show the last 15 minutes.
const WINDOW_MS: u128 = 15 * 60 * 1000;
/// A lane counts as active when its agent did something in the last 2 minutes.
const ACTIVE_MS: u128 = 2 * 60 * 1000;
/// Inside a turn, this long without a new step is "no progress".
const STALL_MS: u128 = 5 * 60 * 1000;
/// A tool call still open after this long is probably waiting for the person (or long).
const WAIT_MS: u128 = 45 * 1000;
/// The same command failing this many times is "stuck".
const REPEAT_FAILS: u32 = 3;
const MAX_STEPS: usize = 40;
/// After this long without any event a session has stopped, whatever was left open.
const GONE_MS: u128 = 10 * 60 * 1000;

/// One thing an agent did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Step {
    pub start: u128,
    pub end: Option<u128>,
    /// think, command, edit, tool, wait, prompt
    pub kind: &'static str,
    pub label: String,
    /// For commands: the command; for edits: the file. What "same/different" compares.
    pub key: Option<String>,
    pub ok: Option<bool>,
    pub detail: String,
    /// The CLI's id for a tool call, to match its result.
    pub call: Option<String>,
}

/// What one session log says.
#[derive(Clone, Debug, Default)]
pub struct Session {
    pub agent: String,
    pub path: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub steps: Vec<Step>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
    pub cost_usd: Option<f64>,
    pub files: Vec<String>,
    pub tests_pass: u32,
    pub tests_fail: u32,
    pub commands: u32,
    pub errors: u32,
    /// Failure count per command.
    pub fails: HashMap<String, u32>,
    /// The agent finished its turn (answered, task complete); false while it is working.
    pub idle: bool,
    pub last_event: u128,
    /// The screen shows this agent asking the person (an approval prompt).
    pub screen_wait: bool,
    /// When the screen last showed this agent with an error (ms).
    pub screen_error_at: Option<u128>,
}

impl Session {
    fn push(&mut self, s: Step) {
        // A step's start closes an open "thinking" step before it.
        if let Some(prev) = self.steps.last_mut() {
            if prev.kind == "think" && prev.end.is_none() {
                prev.end = Some(s.start.max(prev.start));
            }
        }
        if s.kind == "edit" {
            if let Some(f) = &s.key {
                if !self.files.contains(f) {
                    self.files.push(f.clone());
                }
            }
        }
        if s.kind == "command" {
            self.commands += 1;
        }
        self.idle = false;
        self.steps.push(s);
    }

    /// The result of tool call `call` (or of the oldest open tool call when the log has no ids).
    fn finish(&mut self, call: Option<&str>, at: u128, ok: bool, detail: String) {
        let i = match call {
            Some(c) => self.steps.iter().rposition(|s| s.call.as_deref() == Some(c)),
            None => self.steps.iter().position(|s| s.end.is_none() && matches!(s.kind, "command" | "edit" | "tool" | "wait")),
        };
        let Some(i) = i else { return };
        let s = &mut self.steps[i];
        if s.end.is_some() {
            return;
        }
        s.end = Some(at.max(s.start));
        s.ok = Some(ok);
        if !detail.is_empty() {
            s.detail = detail;
        }
        if !ok {
            self.errors += 1;
        }
        if s.kind == "command" {
            let key = s.key.clone().unwrap_or_default();
            if is_test(&key) {
                if ok {
                    self.tests_pass += 1;
                } else {
                    self.tests_fail += 1;
                }
            }
            if !ok {
                *self.fails.entry(norm(&key)).or_default() += 1;
            }
        }
    }

    /// Close what the log never closed: a step followed by later steps ended when they began.
    fn settle(&mut self) {
        let n = self.steps.len();
        for i in 0..n.saturating_sub(1) {
            if self.steps[i].end.is_none() {
                let next = self.steps[i + 1].start;
                self.steps[i].end = Some(next.max(self.steps[i].start));
            }
        }
        if self.idle {
            if let Some(last) = self.steps.last_mut() {
                if last.end.is_none() {
                    last.end = Some(self.last_event.max(last.start));
                }
            }
        }
    }
}

fn is_test(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    ["cargo test", "npm test", "npm run test", "pnpm test", "yarn test", "bun test", "pytest", "go test", "jest", "vitest",
     "make test", "swift test", "xcodebuild test", "mix test", "rspec", "phpunit", "ctest", "unittest"]
        .iter()
        .any(|t| c.contains(t))
}

/// What a command does, for its label: without a leading `cd DIR &&` (or `;`) and without
/// `VAR=value` prefixes ("PYTHONDONTWRITEBYTECODE=1 python3 -m unittest" → "python3 -m unittest").
pub fn cmd_label(cmd: &str) -> String {
    let mut c = cmd.trim();
    loop {
        if let Some(r) = c.strip_prefix("cd ") {
            if let Some(p) = r.find("&&").or_else(|| r.find(';')) {
                c = r[p..].trim_start_matches("&&").trim_start_matches(';').trim_start();
                continue;
            }
        }
        let first = c.split_whitespace().next().unwrap_or("");
        if let Some((k, _)) = first.split_once('=') {
            if !k.is_empty() && k.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_') {
                c = c[first.len()..].trim_start();
                continue;
            }
        }
        break;
    }
    if c.is_empty() { cmd.trim().to_string() } else { c.to_string() }
}

fn norm(cmd: &str) -> String {
    cmd.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

fn base(path: &str) -> String {
    Path::new(path).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

/// Milliseconds since the epoch from RFC 3339 / ISO 8601 ("2026-12-18T09:41:35.123Z", "+05:30").
pub fn parse_time(s: &str) -> Option<u128> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, n: usize| -> Option<i64> { std::str::from_utf8(b.get(a..a + n)?).ok()?.parse().ok() };
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let mut i = 19;
    let mut ms = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = std::str::from_utf8(&b[st..i]).ok()?;
        let f3: String = frac.chars().chain("000".chars()).take(3).collect();
        ms = f3.parse().ok()?;
    }
    let mut off = 0i64;
    match b.get(i) {
        Some(b'+') | Some(b'-') => {
            let sign = if b[i] == b'-' { -1 } else { 1 };
            let oh = num(i + 1, 2)?;
            let om = if b.get(i + 3) == Some(&b':') { num(i + 4, 2)? } else { num(i + 3, 2).unwrap_or(0) };
            off = sign * (oh * 60 + om);
        }
        _ => {}
    }
    // Days from civil (Howard Hinnant).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + h * 3600 + mi * 60 + se - off * 60;
    if secs < 0 {
        return None;
    }
    Some(secs as u128 * 1000 + ms as u128)
}

fn ts(v: &Value, key: &str) -> Option<u128> {
    v.get(key).and_then(|t| t.as_str()).and_then(parse_time)
}

fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(0)
}

/// Every `"exit_code": N` in a tool's output (Codex and agy print them).
fn exit_codes(s: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(p) = rest.find("exit_code") {
        rest = &rest[p + 9..];
        let t = rest.trim_start_matches(|c: char| c == '"' || c == '\\' || c == ':' || c == ' ');
        let n: String = t.chars().take_while(|c| *c == '-' || c.is_ascii_digit()).collect();
        if let Ok(v) = n.parse() {
            out.push(v);
        }
    }
    out
}

/// Classify a tool call by name and arguments into a step.
fn tool_step(name: &str, input: &Value, at: u128, call: Option<String>) -> Step {
    let s = |k: &str| input.get(k).and_then(|x| x.as_str()).map(|x| x.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`' || c == '\\').to_string());
    let lname = name.to_lowercase();
    let mut st = Step { start: at, kind: "tool", label: short(name, 32), call, ..Default::default() };
    let cmd = s("command").or(s("cmd")).or(s("CommandLine")).or_else(|| {
        input.get("cmd").or(input.get("command")).and_then(|a| a.as_array()).map(|a| {
            a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")
        })
    });
    let file = s("file_path").or(s("path")).or(s("Path")).or(s("notebook_path"));
    if matches!(lname.as_str(), "bash" | "shell" | "exec_command" | "run_command" | "run_shell_command" | "local_shell") || (cmd.is_some() && file.is_none()) {
        let c = cmd.unwrap_or_default();
        st.kind = "command";
        st.label = short(&cmd_label(&c), 40);
        st.key = Some(norm(&c));
    } else if lname.contains("edit") || lname.contains("write") || lname == "apply_patch" || lname == "replace" {
        if let Some(f) = file {
            st.kind = "edit";
            st.label = format!("edit {}", base(&f));
            st.key = Some(f);
        }
    } else if lname.contains("askuser") || lname.contains("request_user_input") || lname == "exitplanmode" {
        st.kind = "wait";
        st.label = "asks you".into();
    } else if lname == "read" || lname == "read_file" || lname == "view_file" {
        if let Some(f) = file {
            st.label = format!("read {}", base(&f));
        }
    }
    st
}

// ---------------------------------------------------------------- Claude Code

pub fn parse_claude(text: &str) -> Session {
    let mut s = Session { agent: "claude".into(), ..Default::default() };
    let mut seen_usage: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let at = ts(&v, "timestamp");
        if let Some(c) = v.get("cwd").and_then(|c| c.as_str()) {
            s.cwd = Some(c.to_string());
        }
        let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if typ == "cost-state" {
            if let Some(c) = v.get("totalCostUSD").and_then(|c| c.as_f64()) {
                s.cost_usd = Some(c);
            }
            continue;
        }
        let Some(at) = at else { continue };
        if typ != "user" && typ != "assistant" {
            continue;
        }
        s.last_event = s.last_event.max(at);
        if v.get("isApiErrorMessage").and_then(|b| b.as_bool()) == Some(true) {
            s.errors += 1;
        }
        let msg = v.get("message").cloned().unwrap_or(Value::Null);
        if typ == "assistant" {
            if let Some(m) = msg.get("model").and_then(|m| m.as_str()) {
                if !m.starts_with('<') {
                    s.model = Some(m.to_string());
                }
            }
            if let Some(us) = msg.get("usage") {
                let id = msg.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                if id.is_empty() || seen_usage.insert(id) {
                    s.tokens_in += u(us, "input_tokens") + u(us, "cache_creation_input_tokens");
                    s.tokens_cached += u(us, "cache_read_input_tokens");
                    s.tokens_out += u(us, "output_tokens");
                }
            }
            for it in msg.get("content").and_then(|c| c.as_array()).cloned().unwrap_or_default() {
                match it.get("type").and_then(|t| t.as_str()) {
                    Some("thinking") => s.push(Step { start: at, kind: "think", label: "thinking".into(), ..Default::default() }),
                    Some("tool_use") => {
                        let name = it.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                        let id = it.get("id").and_then(|n| n.as_str()).map(|x| x.to_string());
                        s.push(tool_step(name, it.get("input").unwrap_or(&Value::Null), at, id));
                    }
                    _ => {}
                }
            }
            s.idle = msg.get("stop_reason").and_then(|r| r.as_str()) == Some("end_turn");
        } else {
            match msg.get("content") {
                Some(Value::String(_)) if v.get("isMeta").and_then(|b| b.as_bool()) != Some(true) => {
                    s.push(Step { start: at, end: Some(at), kind: "prompt", label: "your prompt".into(), ..Default::default() });
                    s.idle = false;
                }
                Some(Value::Array(items)) => {
                    for it in items {
                        if it.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
                            let id = it.get("tool_use_id").and_then(|x| x.as_str());
                            let err = it.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false);
                            s.finish(id, at, !err, if err { "error".into() } else { String::new() });
                            s.idle = false;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    s.settle();
    s
}

// ---------------------------------------------------------------- Codex

/// The shell commands and patched files inside a Codex `exec` script.
fn codex_script(input: &str) -> (Vec<String>, Vec<String>) {
    let mut cmds = Vec::new();
    let mut rest = input;
    while let Some(p) = rest.find("cmd:") {
        rest = rest[p + 4..].trim_start();
        let Some(q) = rest.chars().next() else { break };
        if q == '"' || q == '\'' || q == '`' {
            let body = &rest[1..];
            let mut out = String::new();
            let mut esc = false;
            for ch in body.chars() {
                if esc {
                    out.push(match ch { 'n' => ' ', c => c });
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == q {
                    break;
                } else {
                    out.push(ch);
                }
            }
            cmds.push(out);
        }
    }
    if cmds.is_empty() && input.contains("exec_command") {
        // A batch: `["cat a", "cat b"].map(cmd => tools.exec_command({cmd}))`.
        if let Some(open) = input.find("[\"").or_else(|| input.find("['")) {
            let body = &input[open + 1..];
            let end = body.find(']').unwrap_or(body.len());
            for part in body[..end].split(',') {
                let t = part.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
                if !t.is_empty() {
                    cmds.push(t.replace("\\n", " "));
                }
            }
        }
    }
    let mut files = Vec::new();
    for marker in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
        let mut r = input;
        while let Some(p) = r.find(marker) {
            r = &r[p + marker.len()..];
            let f: String = r.chars().take_while(|c| *c != '\n' && *c != '\\' && *c != '"' && *c != '`').collect();
            if !f.trim().is_empty() {
                files.push(f.trim().to_string());
            }
        }
    }
    (cmds, files)
}

pub fn parse_codex(text: &str) -> Session {
    let mut s = Session { agent: "codex".into(), ..Default::default() };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(at) = ts(&v, "timestamp") else { continue };
        let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let p = v.get("payload").cloned().unwrap_or(Value::Null);
        let pt = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match typ {
            "session_meta" | "turn_context" => {
                if let Some(c) = p.get("cwd").and_then(|c| c.as_str()) {
                    s.cwd = Some(c.to_string());
                }
                if let Some(m) = p.get("model").and_then(|c| c.as_str()) {
                    s.model = Some(m.to_string());
                }
                continue;
            }
            "event_msg" => match pt {
                "task_started" => {
                    s.push(Step { start: at, end: Some(at), kind: "prompt", label: "your prompt".into(), ..Default::default() });
                    s.idle = false;
                }
                "task_complete" | "turn_aborted" => s.idle = true,
                "token_count" => {
                    if let Some(t) = p.get("info").and_then(|i| i.get("total_token_usage")) {
                        let cached = u(t, "cached_input_tokens");
                        s.tokens_in = u(t, "input_tokens").saturating_sub(cached);
                        s.tokens_cached = cached;
                        s.tokens_out = u(t, "output_tokens");
                    }
                }
                "error" | "stream_error" => s.errors += 1,
                _ => {}
            },
            "response_item" => match pt {
                "reasoning" => s.push(Step { start: at, kind: "think", label: "thinking".into(), ..Default::default() }),
                "custom_tool_call" | "function_call" => {
                    let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                    let call = p.get("call_id").and_then(|n| n.as_str()).map(|x| x.to_string());
                    if pt == "custom_tool_call" {
                        let input = p.get("input").and_then(|i| i.as_str()).unwrap_or("");
                        let (cmds, files) = codex_script(input);
                        if let Some(f) = files.first() {
                            let mut st = Step { start: at, kind: "edit", label: format!("edit {}", base(f)), key: Some(f.clone()), call, ..Default::default() };
                            if files.len() > 1 {
                                st.detail = format!("{} files", files.len());
                            }
                            s.push(st);
                            for f in &files[1..] {
                                if !s.files.contains(f) {
                                    s.files.push(f.clone());
                                }
                            }
                        } else if let Some(c) = cmds.first() {
                            let mut st = tool_step("exec_command", &json!({ "cmd": c }), at, call);
                            if cmds.len() > 1 {
                                st.detail = format!("+{} more", cmds.len() - 1);
                            }
                            s.push(st);
                        } else {
                            let label = if input.contains("write_stdin") { "stdin" } else if input.contains("web__") { "web" } else { name };
                            s.push(Step { start: at, kind: "tool", label: label.into(), call, ..Default::default() });
                        }
                    } else {
                        let args: Value = p.get("arguments").and_then(|a| a.as_str()).and_then(|a| serde_json::from_str(a).ok()).unwrap_or(Value::Null);
                        s.push(tool_step(name, &args, at, call));
                    }
                }
                "custom_tool_call_output" | "function_call_output" => {
                    let call = p.get("call_id").and_then(|n| n.as_str());
                    let out = p.get("output").map(|o| o.to_string()).unwrap_or_default();
                    let codes = exit_codes(&out);
                    let ok = codes.iter().all(|c| *c == 0);
                    let detail = codes.iter().find(|c| **c != 0).map(|c| format!("exit {c}")).unwrap_or_default();
                    s.finish(call, at, ok, detail);
                }
                _ => {}
            },
            _ => continue,
        }
        s.last_event = s.last_event.max(at);
    }
    s.settle();
    s
}

// ---------------------------------------------------------------- Antigravity (Gemini)

pub fn parse_gemini(text: &str) -> Session {
    let mut s = Session { agent: "gemini".into(), ..Default::default() };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(at) = ts(&v, "created_at") else { continue };
        let status = v.get("status").and_then(|t| t.as_str()).unwrap_or("");
        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "USER_INPUT" => {
                s.push(Step { start: at, end: Some(at), kind: "prompt", label: "your prompt".into(), ..Default::default() });
                s.idle = false;
            }
            "PLANNER_RESPONSE" => {
                if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
                    s.model = Some(m.to_string());
                }
                s.tokens_in += u(&v, "input_tokens");
                s.tokens_cached += u(&v, "cache_read_tokens");
                s.tokens_out += u(&v, "output_tokens");
                if v.get("thinking").and_then(|t| t.as_str()).map(|t| !t.trim().is_empty()).unwrap_or(false) {
                    s.push(Step { start: at, kind: "think", label: "thinking".into(), ..Default::default() });
                }
                let calls = v.get("tool_calls").and_then(|c| c.as_array()).cloned().unwrap_or_default();
                for c in &calls {
                    let name = c.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                    if matches!(name, "update_focus" | "update_steps" | "manage_task") {
                        continue; // its own bookkeeping, no result step follows... sometimes
                    }
                    s.push(tool_step(name, c.get("args").unwrap_or(&Value::Null), at, None));
                }
                s.idle = calls.is_empty() && status == "DONE";
            }
            "GENERIC" => {
                if status == "RUNNING" {
                    continue;
                }
                let code = v.get("exit_code").and_then(|c| c.as_i64());
                let failed = status == "ERROR" || v.get("error").map(|e| !e.is_null()).unwrap_or(false) || code.map(|c| c != 0).unwrap_or(false);
                s.finish(None, at, !failed, code.filter(|c| *c != 0).map(|c| format!("exit {c}")).unwrap_or_default());
            }
            _ => continue,
        }
        s.last_event = s.last_event.max(at);
    }
    s.settle();
    s
}

// ---------------------------------------------------------------- Finding sessions

fn mtime(p: &Path) -> u128 {
    fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis()).unwrap_or(0)
}

fn dirs(p: &Path) -> Vec<PathBuf> {
    fs::read_dir(p).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
}

fn files_with(p: &Path, ext: &str) -> Vec<PathBuf> {
    fs::read_dir(p)
        .map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().map(|e| e == ext).unwrap_or(false)).collect())
        .unwrap_or_default()
}

/// Session logs for `agent`, newest first (at most `n`).
pub fn candidates(agent: &str, n: usize) -> Vec<PathBuf> {
    let h = home();
    let mut v: Vec<PathBuf> = match agent {
        "claude" => dirs(&h.join(".claude/projects")).iter().flat_map(|d| files_with(d, "jsonl")).collect(),
        "codex" => {
            // sessions/YYYY/MM/DD: only the newest few days.
            let mut days = Vec::new();
            let mut years = dirs(&h.join(".codex/sessions"));
            years.sort();
            for y in years.iter().rev().take(2) {
                let mut ms = dirs(y);
                ms.sort();
                for m in ms.iter().rev().take(2) {
                    let mut ds = dirs(m);
                    ds.sort();
                    days.extend(ds.into_iter().rev().take(3));
                }
            }
            days.sort();
            days.iter().rev().take(3).flat_map(|d| files_with(d, "jsonl")).collect()
        }
        _ => {
            let mut v = Vec::new();
            for root in ["antigravity", "antigravity-cli"] {
                for b in dirs(&h.join(".gemini").join(root).join("brain")) {
                    let t = b.join(".system_generated/logs/transcript.jsonl");
                    if t.exists() {
                        v.push(t);
                    }
                }
            }
            v
        }
    };
    let mut t: Vec<(u128, PathBuf)> = v.drain(..).map(|p| (mtime(&p), p)).collect();
    t.sort_by(|a, b| b.0.cmp(&a.0));
    t.into_iter().take(n).map(|(_, p)| p).collect()
}

fn tail(p: &Path) -> String {
    let Ok(mut f) = fs::File::open(p) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let s = String::from_utf8_lossy(&buf).to_string();
    // Drop a partial first line.
    if start > 0 {
        s.split_once('\n').map(|(_, r)| r.to_string()).unwrap_or_default()
    } else {
        s
    }
}

pub fn parse(agent: &str, text: &str) -> Session {
    let mut s = match agent {
        "claude" => parse_claude(text),
        "codex" => parse_codex(text),
        _ => parse_gemini(text),
    };
    relative_files(&mut s);
    s
}

/// Files under the session's folder, as paths from that folder, so agents that log
/// `/work/app/src/a.ts` and `src/a.ts` are seen editing the same file.
fn relative_files(s: &mut Session) {
    if s.cwd.is_none() {
        // Gemini's log names no folder: use the git repo that holds the files it edited.
        let first = s.steps.iter().filter(|st| st.kind == "edit").filter_map(|st| st.key.clone()).find(|k| k.starts_with('/'));
        s.cwd = first.and_then(|f| Path::new(&f).ancestors().skip(1).find(|d| d.join(".git").exists()).map(|d| d.to_string_lossy().to_string()));
    }
    let Some(cwd) = s.cwd.clone() else { return };
    let root = format!("{}/", cwd.trim_end_matches('/'));
    let rel = |f: &str| f.strip_prefix(&root).map(|r| r.to_string()).unwrap_or_else(|| f.to_string());
    for st in s.steps.iter_mut().filter(|st| st.kind == "edit") {
        if let Some(k) = st.key.as_mut() {
            *k = rel(k);
        }
    }
    for f in s.files.iter_mut() {
        *f = rel(f);
    }
}

type Cache = HashMap<PathBuf, (u64, u128, Session)>;

fn cache() -> &'static Mutex<Cache> {
    static C: OnceLock<Mutex<Cache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Parse a log, reusing the last parse while the file has not changed.
fn load(agent: &str, p: &Path) -> Session {
    let len = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mt = mtime(p);
    if let Some((l, m, s)) = cache().lock().unwrap().get(p) {
        if *l == len && *m == mt {
            return s.clone();
        }
    }
    let mut s = parse(agent, &tail(p));
    s.path = p.to_string_lossy().to_string();
    if s.last_event == 0 {
        s.last_event = mt;
    }
    cache().lock().unwrap().insert(p.to_path_buf(), (len, mt, s.clone()));
    s
}

fn in_repo(cwd: &Option<String>, repo: &str) -> bool {
    let Some(c) = cwd else { return false };
    let canon = |x: &str| fs::canonicalize(x).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| x.to_string());
    let (c, r) = (canon(c), canon(repo));
    c == r || c.starts_with(&format!("{r}/"))
}

/// The newest session of each agent, only sessions working in `repo` when it is given.
pub fn sessions(repo: Option<&str>) -> Vec<Session> {
    let mut out = Vec::new();
    for agent in ["codex", "claude", "gemini"] {
        let picked = candidates(agent, if repo.is_some() { 12 } else { 1 })
            .into_iter()
            .map(|p| load(agent, &p))
            .find(|s| repo.map(|r| in_repo(&s.cwd, r)).unwrap_or(true));
        if let Some(s) = picked {
            out.push(s);
        }
    }
    out
}


// ---------------------------------------------------------------- Watch goals

/// Something the person told the watched agents ("don't touch package.json", "use pnpm").
/// Checked against the logs with simple, conservative rules; never sent anywhere (phase 3).
#[derive(Clone, Debug)]
pub struct Goal {
    pub id: u32,
    pub text: String,
    /// The agents it is for; empty means all.
    pub agents: Vec<String>,
    pub created: u128,
}

/// A rule a goal can be checked by.
#[derive(Clone, Debug, PartialEq)]
pub enum Rule {
    /// Don't edit a file whose path ends with this.
    NoEdit(String),
    /// Don't run commands that start with this program (e.g. "npm" when told to use pnpm).
    NoCommand(String),
}

const MANAGERS: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];

/// The rules in a goal's text, if any are plainly stated.
pub fn rules(text: &str) -> Vec<Rule> {
    let t = text.to_lowercase();
    let words: Vec<String> = t.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|w| !w.is_empty()).map(|w| w.trim_matches(|c: char| c == '`' || c == '"' || c == '\'' || c == '.' || c == '!').to_string()).collect();
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let prev2 = if i >= 2 { format!("{} {}", words[i - 2], words[i - 1]) } else { String::new() };
        let prev = if i >= 1 { words[i - 1].as_str() } else { "" };
        // "don't touch X", "do not edit X", "never modify X", "leave X alone", "no changes to X"
        let verbs = ["touch", "edit", "modify", "change", "write", "delete", "rewrite"];
        let neg = |p: &str| matches!(p, "don't" | "dont" | "not" | "never" | "no" | "stop" | "avoid");
        if verbs.contains(&w.as_str()) && (neg(prev) || prev2.ends_with("do not") || prev2.ends_with("don't")) {
            if let Some(f) = words.get(i + 1).filter(|f| f.contains('.') || f.contains('/')) {
                out.push(Rule::NoEdit(f.clone()));
            }
        }
        if w == "alone" && i >= 2 && words[i - 2] == "leave" && (words[i - 1].contains('.') || words[i - 1].contains('/')) {
            out.push(Rule::NoEdit(words[i - 1].clone()));
        }
        // "use pnpm" (and not npm/yarn/bun), "only pnpm"
        if (prev == "use" || prev == "only") && MANAGERS.contains(&w.as_str()) {
            for m in MANAGERS.iter().filter(|m| **m != w.as_str()) {
                out.push(Rule::NoCommand(m.to_string()));
            }
        }
        // "don't run X", "never run X", "no X" for a program name
        if prev == "run" && (prev2.starts_with("don't") || prev2.starts_with("dont") || prev2.starts_with("never") || prev2.ends_with("not run")) {
            out.push(Rule::NoCommand(w.clone()));
        }
    }
    out.dedup();
    out
}

/// Whether a step breaks a rule.
pub fn breaks(rule: &Rule, step: &Step) -> bool {
    let Some(k) = &step.key else { return false };
    match rule {
        Rule::NoEdit(f) => step.kind == "edit" && {
            let k = k.to_lowercase();
            k == *f || k.ends_with(&format!("/{f}")) || (f.contains('/') && k.ends_with(f.as_str()))
        },
        Rule::NoCommand(p) => step.kind == "command" && {
            // Any program in the command line (after && ; |) that is exactly this one.
            k.split(|c| c == '&' || c == ';' || c == '|').any(|part| part.split_whitespace().next().map(|w| w.rsplit('/').next().unwrap_or(w) == p.as_str()).unwrap_or(false))
        },
    }
}

fn goals() -> &'static Mutex<Vec<Goal>> {
    static G: OnceLock<Mutex<Vec<Goal>>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn add_goal(text: &str, agents: Vec<String>) -> Value {
    let text = text.trim();
    if text.is_empty() {
        return json!({ "ok": false, "error": "Type what to watch for first." });
    }
    let mut g = goals().lock().unwrap();
    let id = g.iter().map(|x| x.id).max().unwrap_or(0) + 1;
    let r = rules(text);
    g.push(Goal { id, text: text.to_string(), agents, created: now_ms() });
    json!({ "ok": true, "id": id, "checkable": !r.is_empty() })
}

pub fn remove_goal(id: u32) {
    goals().lock().unwrap().retain(|g| g.id != id);
}

pub fn current_goals() -> Vec<Goal> {
    goals().lock().unwrap().clone()
}

// ---------------------------------------------------------------- Lanes, agreement, stats

/// How each agent's step compares with the others: "same" when another agent ran the same
/// command or touched the same file, "different" when nobody else did.
fn matches(sessions: &[Session]) -> Vec<Vec<Option<&'static str>>> {
    let keys: Vec<HashSet<String>> = sessions
        .iter()
        .map(|s| s.steps.iter().filter_map(|st| st.key.as_ref().map(|k| key_id(st.kind, k))).chain(s.files.iter().map(|f| key_id("edit", f))).collect())
        .collect();
    sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.steps
                .iter()
                .map(|st| {
                    let k = st.key.as_ref().map(|k| key_id(st.kind, k))?;
                    let others = keys.iter().enumerate().any(|(j, ks)| j != i && ks.contains(&k));
                    Some(if others { "same" } else { "different" })
                })
                .collect()
        })
        .collect()
}

/// Files compare by name relative to their repo when possible, so two agents in two worktrees
/// of the same project still match.
fn key_id(kind: &str, k: &str) -> String {
    if kind == "edit" {
        let parts: Vec<&str> = k.trim_end_matches('/').rsplit('/').take(2).collect();
        format!("file:{}", parts.into_iter().rev().collect::<Vec<_>>().join("/"))
    } else {
        format!("cmd:{}", norm(&cmd_label(k)))
    }
}

fn state(s: &Session, now: u128) -> (String, Option<String>) {
    let since = now.saturating_sub(s.last_event);
    let open = s.steps.iter().rev().find(|st| st.end.is_none()).filter(|_| since < GONE_MS);
    let stuck = s
        .fails
        .iter()
        .filter(|(_, n)| **n >= REPEAT_FAILS)
        .max_by_key(|(_, n)| **n)
        .map(|(c, n)| format!("`{}` failed {n}×", short(c, 36)))
        .or_else(|| (!s.idle && open.is_none() && since > STALL_MS && since < GONE_MS).then(|| format!("no progress for {} min", since / 60_000)));
    let st = if s.screen_wait {
        "waiting on you (prompt on screen)".to_string()
    } else if let Some(o) = open {
        let age = now.saturating_sub(o.start);
        match o.kind {
            "wait" => "waiting on you".to_string(),
            _ if age > WAIT_MS && o.kind != "think" => format!("waiting on you? ({} still open)", o.label),
            "think" => "thinking".into(),
            "command" => if is_test(o.key.as_deref().unwrap_or("")) { "running tests".into() } else { "running a command".into() },
            "edit" => "editing".into(),
            _ => format!("using {}", o.label),
        }
    } else if s.idle {
        "done, waiting for you".into()
    } else if since >= GONE_MS && !s.idle {
        "stopped".into()
    } else if since < ACTIVE_MS {
        "working".into()
    } else {
        "idle".into()
    };
    (st, stuck)
}

// ---------------------------------------------------------------- The gate

/// Watch looks (screen checks, new steps) only while development is happening: the agent's
/// host is open (its CLI is running, or Antigravity / the Claude app / an IDE that runs it) and
/// its task is in progress (its log moved in the last `idle_ms`, or a step it started is still
/// open). A finished turn (Codex task_complete, Claude end_turn, Gemini DONE), a quiet log or a
/// closed host pauses it; the next task's first log line resumes it.
pub fn active(s: &Session, now: u128, idle_ms: u128, host_open: bool) -> bool {
    if !host_open || s.idle {
        return false;
    }
    let since = now.saturating_sub(s.last_event);
    let open = s.steps.iter().any(|st| st.end.is_none() && st.kind != "think");
    since < idle_ms || (open && since < GONE_MS)
}

/// Which agents' hosts are open, from the process list (`ps -axo command=`).
pub fn hosts_from(ps: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for line in ps.lines() {
        let l = line.trim();
        let argv0 = l.split_whitespace().next().unwrap_or("");
        let name = argv0.rsplit('/').next().unwrap_or("").to_lowercase();
        let args = l.to_lowercase();
        // Node CLIs show up as `node /path/to/codex ...`; look at the script too.
        let script = l.split_whitespace().nth(1).map(|a| a.rsplit('/').next().unwrap_or("").to_lowercase()).unwrap_or_default();
        let is = |w: &str| name == w || ((name == "node" || name == "bun") && script == w);
        if is("codex") || args.contains("@openai/codex") || args.contains("codex app-server") {
            out.insert("codex".to_string());
        }
        if is("claude") || args.contains("@anthropic-ai/claude-code") || args.contains("claude.app/contents/macos/claude") {
            out.insert("claude".to_string());
        }
        if is("gemini") || is("agy") || args.contains("@google/gemini-cli") || args.contains("antigravity.app/contents/macos") {
            out.insert("gemini".to_string());
        }
    }
    out
}

/// The open hosts right now (the process list, read at most every 5 seconds).
pub fn hosts() -> HashSet<String> {
    static C: OnceLock<Mutex<(u128, HashSet<String>)>> = OnceLock::new();
    let c = C.get_or_init(|| Mutex::new((0, HashSet::new())));
    let now = crate::util::now_ms();
    let mut g = c.lock().unwrap();
    if now.saturating_sub(g.0) > 5000 {
        let ps = std::process::Command::new("/bin/ps").args(["-axo", "command="]).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        *g = (now, hosts_from(&ps));
    }
    g.1.clone()
}

fn idle_ms() -> u128 {
    crate::engine::watch_idle_mins().max(1) as u128 * 60_000
}

/// Agents with a task in progress right now (what the screen may look at).
pub fn working(now: u128) -> Vec<String> {
    let h = hosts();
    sessions(None).into_iter().filter(|s| active(s, now, idle_ms(), h.contains(&s.agent))).map(|s| s.agent).collect()
}

/// Everything Watch shows: a trace in the timeline's format (one root span per agent lane,
/// steps under it, each step marked same/different) and per-agent stats.
pub fn snapshot(repo: Option<&str>, now: u128) -> Value {
    let mut sessions: Vec<Session> = sessions(repo).into_iter().filter(|s| now.saturating_sub(s.last_event) < 24 * 60 * 60 * 1000).collect();
    let note = crate::help::merge_screen(&mut sessions, now);
    let h = hosts();
    let on: Vec<String> = sessions.iter().filter(|s| s.agent != "claude-app" && active(s, now, idle_ms(), h.contains(&s.agent))).map(|s| s.agent.clone()).collect();
    for s in sessions.iter_mut() {
        if !crate::help::allowed(&s.agent, &on) {
            s.screen_wait = false; // a prompt seen during a finished task is not waiting any more
        }
    }
    let mut v = build(&sessions, &current_goals(), now);
    add_gate(&mut v, &on, &h);
    crate::auto::consider(&sessions, &v, now);
    crate::auto::add(&mut v, now);
    crate::help::consider(&v);
    add_help(&mut v, note);
    v
}

/// Watching or paused, overall and per agent (`host_open`, `watching`).
pub fn add_gate(v: &mut Value, on: &[String], hosts: &HashSet<String>) {
    if let Some(agents) = v["agents"].as_array_mut() {
        for a in agents {
            let name = a["agent"].as_str().unwrap_or("").to_string();
            let key = if name == "claude-app" { "claude".to_string() } else { name.clone() };
            a["watching"] = json!(on.contains(&key));
            a["host_open"] = json!(hosts.contains(&key));
        }
    }
    v["gate"] = json!({ "watching": !on.is_empty(), "agents": on, "idle_mins": crate::engine::watch_idle_mins() });
}

/// Agents whose logs moved in the last two minutes, newest first (for telling which terminal
/// is whose when its title does not say).
pub fn recent(now: u128) -> Vec<String> {
    let mut s: Vec<Session> = sessions(None).into_iter().filter(|s| now.saturating_sub(s.last_event) < ACTIVE_MS).collect();
    s.sort_by(|a, b| b.last_event.cmp(&a.last_event));
    s.into_iter().map(|s| s.agent).collect()
}

/// Suggestions, sent/dismissed counts and the screen's note, added to a snapshot.
fn add_help(v: &mut Value, note: Option<String>) {
    let (open, sent, dismissed) = crate::help::state();
    if let Some(agents) = v["agents"].as_array_mut() {
        for a in agents {
            let name = a["agent"].as_str().unwrap_or("").to_string();
            a["sent"] = json!(sent.get(&name).copied().unwrap_or(0));
            a["dismissed"] = json!(dismissed.get(&name).copied().unwrap_or(0));
        }
    }
    v["suggestions"] = Value::Array(open.iter().map(crate::help::suggestion_json).collect());
    v["screen"] = json!({ "note": note, "interval_s": crate::engine::watch_screen_secs() });
    v["conversations"] = crate::converse::list_json();
}

/// Which steps break which goals: (session index, step index) -> goal ids.
fn violations(sessions: &[Session], goals: &[Goal]) -> HashMap<(usize, usize), Vec<u32>> {
    let mut out: HashMap<(usize, usize), Vec<u32>> = HashMap::new();
    for g in goals {
        let rs = rules(&g.text);
        for (i, s) in sessions.iter().enumerate() {
            if !g.agents.is_empty() && !g.agents.contains(&s.agent) {
                continue;
            }
            for (j, st) in s.steps.iter().enumerate() {
                if st.start >= g.created && rs.iter().any(|r| breaks(r, st)) {
                    out.entry((i, j)).or_default().push(g.id);
                }
            }
        }
    }
    out
}

pub fn build(sessions: &[Session], goals: &[Goal], now: u128) -> Value {
    let marks = matches(sessions);
    let broken = violations(sessions, goals);
    let from = now.saturating_sub(WINDOW_MS);
    // Shared files: touched by two or more agents.
    let mut file_count: HashMap<String, u32> = HashMap::new();
    for s in sessions {
        let uniq: HashSet<String> = s.files.iter().map(|f| key_id("edit", f)).collect();
        for k in uniq {
            *file_count.entry(k).or_default() += 1;
        }
    }
    let visible: Vec<Vec<(usize, &Step)>> = sessions
        .iter()
        .map(|s| {
            let v: Vec<(usize, &Step)> = s.steps.iter().enumerate().filter(|(_, st)| st.end.unwrap_or(now) >= from).collect();
            let skip = v.len().saturating_sub(MAX_STEPS);
            v.into_iter().skip(skip).collect()
        })
        .collect();
    let t0 = visible.iter().flatten().map(|(_, st)| st.start).min().unwrap_or(now);
    let rel = |t: u128| t.saturating_sub(t0) as u64;
    let mut spans = Vec::new();
    let mut agents = Vec::new();
    let mut stats = Vec::new();
    let mut running = false;
    for (i, s) in sessions.iter().enumerate() {
        let (st, stuck) = state(s, now);
        let since = now.saturating_sub(s.last_event);
        let active = since < ACTIVE_MS || (since < GONE_MS && s.steps.last().map(|x| x.end.is_none()).unwrap_or(false));
        let shared: Vec<String> = s.files.iter().filter(|f| file_count.get(&key_id("edit", f)).copied().unwrap_or(0) > 1).cloned().collect();
        let only: Vec<String> = s.files.iter().filter(|f| !shared.contains(f)).cloned().collect();
        let steps = &visible[i];
        if !steps.is_empty() {
            agents.push(s.agent.clone());
            let root = format!("{}-lane", s.agent);
            let start = steps.first().map(|(_, x)| x.start).unwrap_or(now);
            let end = if active { None } else { steps.iter().map(|(_, x)| x.end.unwrap_or(now)).max() };
            running |= end.is_none();
            spans.push(json!({
                "id": root, "parent_id": null, "label": format!("agent.{}", s.agent), "kind": "agent",
                "status": if stuck.is_some() { "error" } else { "ok" },
                "start_ms": rel(start), "end_ms": end.map(rel),
                "detail": stuck.clone().map(|x| format!("stuck: {x}")).unwrap_or_else(|| st.clone()),
                "short": if stuck.is_some() { "stuck".to_string() } else { st.split(" (").next().unwrap_or(&st).to_string() },
                "attempt": 1,
            }));
            for (idx, x) in steps {
                let kind = match x.kind { "think" => "model", "command" | "tool" => "tool", "edit" => "io", "screen" => "screen", _ => "agent" };
                let breaks_goal = broken.get(&(i, *idx));
                let failed = x.ok == Some(false) || breaks_goal.is_some();
                let mut detail = x.detail.clone();
                let mut short_detail = (x.kind == "screen").then_some("on screen");
                if let Some(ids) = breaks_goal {
                    short_detail = Some("breaks goal");
                    let texts: Vec<String> = goals.iter().filter(|g| ids.contains(&g.id)).map(|g| short(&g.text, 40)).collect();
                    detail = format!("breaks goal: {}", texts.join("; "));
                }
                if detail.is_empty() {
                    detail = match (x.kind, x.ok) {
                        ("command", Some(true)) => "ok".into(),
                        ("command", Some(false)) => "failed".into(),
                        _ => String::new(),
                    };
                }
                spans.push(json!({
                    "id": format!("{}-{idx}", s.agent), "parent_id": root, "label": x.label, "kind": kind,
                    "status": if failed { "error" } else { "ok" },
                    "start_ms": rel(x.start), "end_ms": x.end.map(rel),
                    "detail": detail, "attempt": 1, "short": short_detail,
                    "match": marks[i].get(*idx).copied().flatten(),
                }));
            }
            // A marker for each goal on the lanes it is for, where the goal was set.
            for g in goals.iter().filter(|g| g.agents.is_empty() || g.agents.contains(&s.agent)) {
                let at = g.created.max(t0);
                let hit = broken.iter().any(|((si, _), ids)| *si == i && ids.contains(&g.id));
                spans.push(json!({
                    "id": format!("goal-{}-{}", g.id, s.agent), "parent_id": root, "label": short(&g.text, 22), "short": if hit { "broken" } else { "goal set" },
                    "kind": "goal", "status": if hit { "error" } else { "ok" },
                    "start_ms": rel(at), "end_ms": rel(at), "detail": format!("goal: {}{}", g.text, if hit { " (broken)" } else { "" }), "attempt": 1,
                }));
            }
        }
        stats.push(json!({
            "agent": s.agent,
            "session": Path::new(&s.path).parent().and_then(|p| if s.agent == "gemini" { p.parent()?.parent()?.file_name() } else { Path::new(&s.path).file_stem() }).map(|x| x.to_string_lossy().chars().take(8).collect::<String>()),
            "cwd": s.cwd, "model": s.model,
            "active": active, "state": st, "stuck": stuck,
            "tokens_in": s.tokens_in, "tokens_out": s.tokens_out, "tokens_cached": s.tokens_cached,
            "cost_usd": s.cost_usd,
            "files": s.files.len(), "files_shared": shared, "files_only": only,
            "tests_pass": s.tests_pass, "tests_fail": s.tests_fail,
            "commands": s.commands, "errors": s.errors,
            "last_event_ago_s": (now.saturating_sub(s.last_event) / 1000) as u64,
            "screen_error_at": s.screen_error_at.map(|t| (t / 1000) as u64),
        }));
    }
    json!({
        "trace": {
            "run_id": "watch", "now_ms": rel(now), "running": running, "agents": agents,
            "all_three_started": !agents.is_empty(), "spans": spans,
        },
        "agents": stats,
        "goals": goals.iter().map(|g| {
            let hits: Vec<Value> = broken.iter().filter(|(_, ids)| ids.contains(&g.id)).map(|((si, sj), _)| {
                let st = &sessions[*si].steps[*sj];
                json!({ "agent": sessions[*si].agent, "step": st.label, "ago_s": (now.saturating_sub(st.start) / 1000) as u64 })
            }).collect();
            json!({ "id": g.id, "text": g.text, "agents": g.agents, "checkable": !rules(&g.text).is_empty(), "violations": hits })
        }).collect::<Vec<_>>(),
        "now": (now / 1000) as u64,
    })
}



/// Made-up sessions for the layout snapshot: three agents on one bug, some agreement,
/// a goal broken, one agent stuck. Reads no logs.
pub fn fixture(now: u128) -> Value {
    let t = now.saturating_sub(6 * 60 * 1000);
    let sec = |n: u128| t + n * 1000;
    let step = |start: u128, end: u128, kind: &'static str, label: &str, key: Option<&str>, ok: Option<bool>| Step {
        start, end: Some(end), kind, label: label.into(), key: key.map(String::from), ok, ..Default::default()
    };
    let mut claude = Session { agent: "claude".into(), cwd: Some("/work/shop".into()), model: Some("claude".into()), ..Default::default() };
    for st in [
        step(sec(0), sec(0), "prompt", "your prompt", None, None),
        step(sec(2), sec(40), "think", "thinking", None, None),
        step(sec(40), sec(48), "tool", "read cart.ts", None, Some(true)),
        step(sec(48), sec(95), "edit", "edit cart.ts", Some("/work/shop/src/cart.ts"), Some(true)),
        step(sec(95), sec(160), "command", "pnpm test", Some("pnpm test"), Some(true)),
        step(sec(160), sec(220), "think", "thinking", None, None),
    ] {
        claude.push(st);
    }
    claude.steps.push(Step { start: sec(220), kind: "edit", label: "edit checkout.ts".into(), key: Some("/work/shop/src/checkout.ts".into()), ..Default::default() });
    claude.files.push("/work/shop/src/checkout.ts".into());
    claude.tests_pass = 1;
    claude.commands = 1;
    (claude.tokens_in, claude.tokens_out, claude.tokens_cached, claude.cost_usd) = (48_200, 6_900, 210_000, Some(0.84));
    claude.last_event = now.saturating_sub(20_000);

    let mut codex = Session { agent: "codex".into(), cwd: Some("/work/shop".into()), model: Some("gpt".into()), ..Default::default() };
    for st in [
        step(sec(0), sec(0), "prompt", "your prompt", None, None),
        step(sec(1), sec(25), "think", "thinking", None, None),
        step(sec(25), sec(70), "edit", "edit cart.ts", Some("/work/shop/src/cart.ts"), Some(true)),
        step(sec(70), sec(110), "command", "npm test", Some("npm test"), Some(false)),
        step(sec(110), sec(150), "command", "npm test", Some("npm test"), Some(false)),
        step(sec(150), sec(200), "command", "npm test", Some("npm test"), Some(false)),
        step(sec(200), sec(260), "think", "thinking", None, None),
    ] {
        let (k, ok) = (st.key.clone(), st.ok);
        codex.push(st);
        if ok == Some(false) {
            *codex.fails.entry(k.unwrap_or_default()).or_default() += 1;
            codex.tests_fail += 1;
            codex.errors += 1;
        }
    }
    (codex.tokens_in, codex.tokens_out, codex.tokens_cached) = (31_000, 4_100, 90_000);
    codex.last_event = now.saturating_sub(70_000);

    let mut gemini = Session { agent: "gemini".into(), model: Some("gemini".into()), ..Default::default() };
    for st in [
        step(sec(0), sec(0), "prompt", "your prompt", None, None),
        step(sec(3), sec(30), "think", "thinking", None, None),
        step(sec(30), sec(80), "edit", "edit price.ts", Some("/work/shop/src/price.ts"), Some(true)),
        step(sec(80), sec(140), "command", "pnpm test", Some("pnpm test"), Some(true)),
        step(sec(140), sec(150), "think", "thinking", None, None),
    ] {
        gemini.push(st);
    }
    gemini.tests_pass = 1;
    gemini.idle = true;
    (gemini.tokens_in, gemini.tokens_out, gemini.tokens_cached) = (22_000, 2_700, 0);
    gemini.last_event = sec(150);

    // The Claude desktop app: seen on screen only, asking for approval.
    let mut seen = HashMap::new();
    seen.insert("claude-app".to_string(), vec![crate::help::Sighting { at: sec(250), what: "approval" }]);
    let mut sessions = vec![claude, codex, gemini];
    crate::help::merge(&mut sessions, &seen, now);

    let goals = [Goal { id: 1, text: "use pnpm, not npm".into(), agents: vec![], created: sec(5) }];
    let mut v = build(&sessions, &goals, now);
    v["suggestions"] = json!([{
        "id": 1, "agent": "codex", "kind": "stuck", "reason": "looks stuck: `npm test` failed 3×", "state": "ready",
        "diagnosis": "Codex keeps running npm test, but this repo uses pnpm, so the workspace packages never resolve.",
        "message": "Stop using npm. Run pnpm install, then pnpm test, and fix the first failing test only.",
        "note": null,
    }]);
    if let Some(agents) = v["agents"].as_array_mut() {
        for a in agents {
            let n = if a["agent"] == "claude" { 1 } else { 0 };
            a["sent"] = json!(n);
            a["dismissed"] = json!(0);
        }
    }
    v["screen"] = json!({ "note": null, "interval_s": 5 });
    let on = vec!["codex".to_string(), "claude".to_string()];
    let hosts: HashSet<String> = ["codex", "claude", "gemini"].iter().map(|s| s.to_string()).collect();
    add_gate(&mut v, &on, &hosts);
    v["auto"] = json!({ "on": true, "enabled": true, "paused": false, "this_hour": 2, "cap": 10, "note": null });
    if let Some(agents) = v["agents"].as_array_mut() {
        for a in agents {
            a["talks"] = json!(if a["agent"] == "gemini" { 0 } else { 2 });
        }
    }
    let lanes: Vec<(String, u64)> = v["trace"]["spans"].as_array().map(|s| s.iter().filter(|x| x["kind"] == "agent").filter_map(|x| Some((x["id"].as_str()?.to_string(), x["start_ms"].as_u64()?))).collect()).unwrap_or_default();
    if let (Some(c), Some(l)) = (lanes.iter().find(|x| x.0 == "codex-lane"), lanes.iter().find(|x| x.0 == "claude-lane")) {
        let at = c.1.max(l.1) + 60_000;
        if let Some(spans) = v["trace"]["spans"].as_array_mut() {
            spans.push(json!({ "id": "talk-0-a", "parent_id": "codex-lane", "label": "→ Claude Code", "kind": "talk", "status": "ok", "start_ms": at, "end_ms": at, "detail": "Halo passed this to Claude Code", "short": "auto-talk", "attempt": 1, "link": "talk-0-b" }));
            spans.push(json!({ "id": "talk-0-b", "parent_id": "claude-lane", "label": "from Codex", "kind": "talk", "status": "ok", "start_ms": at, "end_ms": at, "detail": "from Codex through Halo", "short": "auto-talk", "attempt": 1, "link": "talk-0-a" }));
        }
    }
    v["conversations"] = json!([{
        "id": 2, "agent": "codex", "goal": "Claude Code reviews Codex's change", "relay_from": "claude", "channel": "auto", "kind": "review",
        "state": "waiting", "note": null, "max_turns": 6, "replies": 2,
        "turns": [
            {"who": "claude", "text": "CHANGES: cart.ts rounds the total before applying the discount, so 3 × $0.10 with 10% off comes out $0.30 instead of $0.27, and the test only checks whole dollars.", "at": now - 80_000},
            {"who": "halo", "text": "x", "shown": "Passed Claude Code's findings to Codex", "at": now - 75_000},
            {"who": "codex", "text": "Moved the rounding after the discount and added a cents test. 14/14 pass.", "at": now - 20_000},
            {"who": "halo", "text": "x", "shown": "Asked Claude Code to review again (round 2)", "at": now - 18_000}
        ]
    }, {
        "id": 1, "agent": "codex", "goal": "also add a --json flag to list", "relay_from": null, "channel": "cli",
        "state": "waiting", "note": null, "max_turns": 6, "replies": 1,
        "turns": [
            {"who": "you", "text": "also add a --json flag to list", "at": now - 90_000},
            {"who": "codex", "text": "Added `--json` to `list`: it prints the todos as a JSON array. I didn't add a test for it yet.", "at": now - 60_000},
            {"who": "halo", "text": "Add a test for list --json, then run the whole test suite.", "at": now - 55_000}
        ]
    }]);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "2026-12-18T09:00:00.000Z";

    fn at(sec: u32) -> String {
        format!("2026-12-18T09:{:02}:{:02}.000Z", sec / 60, sec % 60)
    }

    #[test]
    fn time_parses() {
        assert_eq!(parse_time("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(parse_time("1970-01-01T05:30:00+05:30"), Some(0));
        assert_eq!(parse_time("1970-01-01T00:00:00.25Z"), Some(250));
        assert!(parse_time(T).is_some());
    }

    #[test]
    fn gate_follows_the_task() {
        let mut s = Session { agent: "codex".into(), last_event: 1_000_000, ..Default::default() };
        assert!(active(&s, 1_000_000 + 60_000, 180_000, true), "working");
        assert!(!active(&s, 1_000_000 + 60_000, 180_000, false), "host closed");
        assert!(!active(&s, 1_000_000 + 200_000, 180_000, true), "quiet past the idle time");
        s.steps.push(Step { kind: "command", start: 1_000_000, end: None, ..Default::default() });
        assert!(active(&s, 1_000_000 + 200_000, 180_000, true), "a long command is still running");
        s.idle = true;
        assert!(!active(&s, 1_000_000 + 1_000, 180_000, true), "task done");
    }

    #[test]
    fn command_labels_and_codex_batches() {
        assert_eq!(cmd_label("PYTHONDONTWRITEBYTECODE=1 python3 -m unittest"), "python3 -m unittest");
        assert_eq!(cmd_label("cd /tmp/x && CI=1 npm test"), "npm test");
        assert_eq!(cmd_label("cd sub; ls"), "ls");
        assert_eq!(cmd_label("echo a=b"), "echo a=b");
        let (c, f) = codex_script(r#"await Promise.allSettled(["cat a.py","cat b.py","ls"].map(cmd => tools.exec_command({cmd})))"#);
        assert_eq!(c, vec!["cat a.py", "cat b.py", "ls"]);
        assert!(f.is_empty());
    }

    #[test]
    fn same_command_and_file_across_folders() {
        let mut a = Session { agent: "codex".into(), cwd: Some("/w/one".into()), ..Default::default() };
        a.steps.push(Step { kind: "edit", key: Some("slugify.py".into()), start: 1, ..Default::default() });
        a.steps.push(Step { kind: "command", key: Some("PYTHONDONTWRITEBYTECODE=1 python3 -m unittest".into()), start: 2, ..Default::default() });
        let mut b = Session { agent: "gemini".into(), cwd: Some("/w/two".into()), ..Default::default() };
        b.steps.push(Step { kind: "edit", key: Some("/w/two/slugify.py".into()), start: 1, ..Default::default() });
        b.steps.push(Step { kind: "command", key: Some("python3 -m unittest".into()), start: 2, ..Default::default() });
        relative_files(&mut a);
        relative_files(&mut b);
        let m = matches(&[a, b]);
        assert_eq!(m[0], vec![Some("same"), Some("same")]);
        assert_eq!(m[1], vec![Some("same"), Some("same")]);
    }

    #[test]
    fn hosts_from_the_process_list() {
        let ps = "/usr/local/bin/codex\nnode /opt/homebrew/bin/gemini -p x\n/Applications/Antigravity.app/Contents/MacOS/Electron\n/usr/bin/vim notes.txt\n";
        let h = hosts_from(ps);
        assert!(h.contains("codex") && h.contains("gemini") && !h.contains("claude"));
        assert!(hosts_from("/Users/x/.local/bin/claude --resume\n").contains("claude"));
        assert!(hosts_from("/bin/zsh -c echo codex-notes\n").is_empty());
    }

    #[test]
    fn claude_fixture() {
        let lines = [
            json!({"type":"user","timestamp":at(0),"cwd":"/tmp/proj","message":{"role":"user","content":"fix the test"}}),
            json!({"type":"assistant","timestamp":at(2),"message":{"id":"m1","model":"claude-x","usage":{"input_tokens":100,"cache_read_input_tokens":50,"output_tokens":20},
                "content":[{"type":"thinking","thinking":"…"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}}]}}),
            json!({"type":"user","timestamp":at(5),"message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true}]}}),
            json!({"type":"assistant","timestamp":at(6),"message":{"id":"m2","content":[{"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":"/tmp/proj/src/lib.rs"}}]}}),
            json!({"type":"user","timestamp":at(7),"message":{"content":[{"type":"tool_result","tool_use_id":"t2"}]}}),
            json!({"type":"assistant","timestamp":at(8),"message":{"id":"m3","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"cargo  test"}}]}}),
            json!({"type":"user","timestamp":at(12),"message":{"content":[{"type":"tool_result","tool_use_id":"t3","is_error":false}]}}),
            json!({"type":"assistant","timestamp":at(13),"message":{"id":"m4","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}),
            json!({"type":"cost-state","totalCostUSD":0.12}),
        ];
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        let s = parse_claude(&text);
        assert_eq!(s.cwd.as_deref(), Some("/tmp/proj"));
        assert_eq!(s.model.as_deref(), Some("claude-x"));
        assert_eq!((s.tokens_in, s.tokens_cached, s.tokens_out), (100, 50, 20));
        assert_eq!((s.tests_pass, s.tests_fail, s.commands), (1, 1, 2));
        assert_eq!(s.files, vec!["/tmp/proj/src/lib.rs".to_string()]);
        assert_eq!(s.cost_usd, Some(0.12));
        assert!(s.idle);
        let kinds: Vec<&str> = s.steps.iter().map(|x| x.kind).collect();
        assert_eq!(kinds, vec!["prompt", "think", "command", "edit", "command"]);
        assert!(s.steps.iter().all(|x| x.end.is_some()));
        assert_eq!(s.steps[2].ok, Some(false));
    }

    #[test]
    fn codex_fixture() {
        let lines = [
            json!({"timestamp":at(0),"type":"session_meta","payload":{"cwd":"/tmp/proj"}}),
            json!({"timestamp":at(0),"type":"turn_context","payload":{"cwd":"/tmp/proj","model":"gpt-x"}}),
            json!({"timestamp":at(1),"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"timestamp":at(2),"type":"response_item","payload":{"type":"reasoning"}}),
            json!({"timestamp":at(3),"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"text(await tools.exec_command({cmd:\"cargo test\"}))"}}),
            json!({"timestamp":at(6),"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":[{"type":"input_text","text":"{\"exit_code\":101}"}]}}),
            json!({"timestamp":at(7),"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":"text(await tools.apply_patch(\"*** Begin Patch\\n*** Update File: src/lib.rs\\n@@\\n*** End Patch\"))"}}),
            json!({"timestamp":at(8),"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c2","output":"Script completed"}}),
            json!({"timestamp":at(9),"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":90}}}}),
            json!({"timestamp":at(10),"type":"event_msg","payload":{"type":"task_complete"}}),
        ];
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        let s = parse_codex(&text);
        assert_eq!(s.cwd.as_deref(), Some("/tmp/proj"));
        assert_eq!(s.model.as_deref(), Some("gpt-x"));
        assert_eq!((s.tokens_in, s.tokens_cached, s.tokens_out), (600, 400, 90));
        assert_eq!((s.tests_pass, s.tests_fail), (0, 1));
        assert_eq!(s.files, vec!["src/lib.rs".to_string()]);
        assert!(s.idle);
        let c = s.steps.iter().find(|x| x.kind == "command").unwrap();
        assert_eq!(c.key.as_deref(), Some("cargo test"));
        assert_eq!(c.detail, "exit 101");
    }

    #[test]
    fn gemini_fixture() {
        let lines = [
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-18T14:30:00+05:30","content":"x"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T14:30:02+05:30","model":"g","input_tokens":10,"cache_read_tokens":5,"output_tokens":3,
                "thinking":"hmm","tool_calls":[{"name":"run_command","args":{"CommandLine":"npm test"}},{"name":"edit_file","args":{"Path":"/w/src/lib.rs"}}]}),
            json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T14:30:05+05:30","exit_code":1}),
            json!({"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T14:30:06+05:30"}),
        ];
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        let s = parse_gemini(&text);
        assert_eq!((s.tokens_in, s.tokens_cached, s.tokens_out), (10, 5, 3));
        assert_eq!((s.tests_pass, s.tests_fail), (0, 1));
        assert_eq!(s.files, vec!["/w/src/lib.rs".to_string()]);
        assert_eq!(s.last_event, parse_time("2026-12-18T09:00:06Z").unwrap());
    }

    #[test]
    fn lanes_agree_and_differ() {
        let mk = |agent: &str, file: &str, cmd: &str| {
            let mut s = Session { agent: agent.into(), ..Default::default() };
            let t = parse_time(T).unwrap();
            s.push(Step { start: t, end: Some(t + 1000), kind: "edit", label: "e".into(), key: Some(file.into()), ..Default::default() });
            s.push(Step { start: t + 1000, end: Some(t + 2000), kind: "command", label: "c".into(), key: Some(cmd.into()), ok: Some(true), ..Default::default() });
            s.last_event = t + 2000;
            s
        };
        // Same file in two worktrees, different commands.
        let a = mk("claude", "/wt1/src/lib.rs", "cargo test");
        let b = mk("codex", "/wt2/src/lib.rs", "npm test");
        let out = build(&[a, b], &[], parse_time(T).unwrap() + 5000);
        let spans = out["trace"]["spans"].as_array().unwrap();
        let m: Vec<(&str, &str)> = spans
            .iter()
            .filter(|s| !s["parent_id"].is_null())
            .map(|s| (s["id"].as_str().unwrap(), s["match"].as_str().unwrap_or("")))
            .collect();
        assert!(m.contains(&("claude-0", "same")));
        assert!(m.contains(&("claude-1", "different")));
        assert_eq!(out["agents"][0]["files_shared"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn repeated_failure_is_stuck() {
        let mut s = Session { agent: "codex".into(), ..Default::default() };
        let t = parse_time(T).unwrap();
        for i in 0..3u128 {
            s.push(Step { start: t + i * 10, kind: "command", label: "c".into(), key: Some("npm test".into()), call: Some(i.to_string()), ..Default::default() });
            s.finish(Some(&i.to_string()), t + i * 10 + 5, false, String::new());
        }
        s.last_event = t + 30;
        let (_, stuck) = state(&s, t + 40);
        assert_eq!(stuck.as_deref(), Some("`npm test` failed 3×"));
    }

    #[test]
    fn goal_rules() {
        assert_eq!(rules("Don't touch package.json please"), vec![Rule::NoEdit("package.json".into())]);
        assert_eq!(rules("leave src/main.rs alone"), vec![Rule::NoEdit("src/main.rs".into())]);
        let r = rules("use pnpm");
        assert!(r.contains(&Rule::NoCommand("npm".into())) && !r.contains(&Rule::NoCommand("pnpm".into())));
        assert_eq!(rules("never run rm -rf"), vec![Rule::NoCommand("rm".into())]);
        assert!(rules("make the button blue").is_empty());
        let edit = Step { kind: "edit", key: Some("/w/app/package.json".into()), ..Default::default() };
        assert!(breaks(&Rule::NoEdit("package.json".into()), &edit));
        let lock = Step { kind: "edit", key: Some("/w/app/package.json.bak".into()), ..Default::default() };
        assert!(!breaks(&Rule::NoEdit("package.json".into()), &lock));
        let npm = Step { kind: "command", key: Some("cd web && npm install".into()), ..Default::default() };
        assert!(breaks(&Rule::NoCommand("npm".into()), &npm));
        let pnpm = Step { kind: "command", key: Some("pnpm install".into()), ..Default::default() };
        assert!(!breaks(&Rule::NoCommand("npm".into()), &pnpm));
    }

    #[test]
    fn goal_violation_marks_the_step() {
        let t = parse_time(T).unwrap();
        let mut s = Session { agent: "codex".into(), ..Default::default() };
        s.push(Step { start: t + 10, end: Some(t + 20), kind: "command", label: "npm i".into(), key: Some("npm i".into()), ok: Some(true), ..Default::default() });
        s.last_event = t + 20;
        let g = Goal { id: 1, text: "use pnpm".into(), agents: vec![], created: t };
        let out = build(&[s], &[g], t + 30);
        let step = out["trace"]["spans"].as_array().unwrap().iter().find(|x| x["id"] == "codex-0").unwrap().clone();
        assert_eq!(step["status"], "error");
        assert!(step["detail"].as_str().unwrap().starts_with("breaks goal"));
        assert_eq!(out["goals"][0]["violations"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn fixture_builds() {
        let v = fixture(parse_time(T).unwrap() + 60 * 60 * 1000);
        assert_eq!(v["agents"].as_array().unwrap().len(), 4);
        assert_eq!(v["agents"][3]["agent"], "claude-app");
        assert_eq!(v["agents"][3]["state"], "waiting on you (prompt on screen)");
        assert!(v["agents"][1]["stuck"].as_str().unwrap().contains("failed 3×"));
        assert!(!v["goals"][0]["violations"].as_array().unwrap().is_empty());
    }
}
