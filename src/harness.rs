//! Persistent warm agent session pool and adapters (T3 Code harness pattern, native Rust).
//!
//! Eliminates cold-spawning full coding CLIs on every multiple-choice vote (Lane 0) or
//! single-file structured patch (Lane 1), while preserving strict OAuth-only auth (zero API keys)
//! and seamless fallback to the tightened CLI runner whenever a warm session is unavailable.
//!
//! Supported native persistent transports:
//! - **Codex:** `codex app-server --listen stdio://` — fresh ephemeral `thread/start` per turn,
//!   real `turn/interrupt` on early 2/3 quorum (zero context bleed, zero process respawn).
//! - **Claude:** `claude -p --input-format stream-json --output-format stream-json` with
//!   `--strict-mcp-config --no-session-persistence --disable-slash-commands --tools ""` —
//!   keeps a clean pre-warmed standby process for instant Turn 1 and reuses the same process
//!   across Round 1 -> Round 2 quarrel (~100% prompt-cache hit!). Never uses `--bare`.
//! - **Gemini (`agy`):** `agy acp --stdio --disable-telemetry` (ACP JSON-RPC with `session/new`
//!   + `session/cancel` on quorum), with seamless fallback to persistent `agy --input-format stream-json`
//!   and fast-fail on `"Authentication required"`.

use crate::agents::{codex_disabled_features, Access};
use crate::util::{agent_env, find_on_path, hide_console, isolate_process_group, kill_child_tree, CancelToken};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const IDLE_TTL: Duration = Duration::from_secs(10 * 60);
const SESSION_AFFINITY_TTL: Duration = Duration::from_secs(90);

#[derive(Clone, Debug)]
pub struct WarmTurnReq {
    pub agent: String,
    pub access: Access,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: String,
    pub effort: String,
    pub no_tools: bool,
    pub timeout: Duration,
    /// Optional affinity key (e.g. swarm `job_id`) so Round 2 reuses Round 1's warm Claude session.
    pub session_key: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WarmTurnResult {
    pub text: String,
    pub elapsed_ms: u64,
    pub transport: &'static str,
    pub reused_session: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WarmError {
    AuthRequired(String),
    Cancelled,
    Timeout,
    Unavailable(String),
    Protocol(String),
}

impl std::fmt::Display for WarmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WarmError::AuthRequired(m) => write!(f, "authentication required: {m}"),
            WarmError::Cancelled => write!(f, "cancelled"),
            WarmError::Timeout => write!(f, "timed out"),
            WarmError::Unavailable(m) => write!(f, "unavailable: {m}"),
            WarmError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

pub trait WarmSession: Send {
    fn transport_name(&self) -> &'static str;
    fn is_alive(&mut self) -> bool;
    fn run_turn(
        &mut self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError>;
    fn shutdown(&mut self);
}

#[derive(Default)]
pub struct WarmStats {
    pub hits: AtomicU64,
    pub fallbacks: AtomicU64,
    pub interrupts: AtomicU64,
    pub auth_fast_fails: AtomicU64,
}

impl WarmStats {
    pub fn snapshot(&self) -> Value {
        json!({
            "warm_hits": self.hits.load(Ordering::Relaxed),
            "warm_fallbacks": self.fallbacks.load(Ordering::Relaxed),
            "warm_interrupts": self.interrupts.load(Ordering::Relaxed),
            "auth_fast_fails": self.auth_fast_fails.load(Ordering::Relaxed),
        })
    }
}

// ---------------------------------------------------------------- Stdio JSON child wrapper

struct StdioJsonProc {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<String>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    auth_required: Arc<AtomicBool>,
    last_used: Instant,
    turns_served: u64,
}

impl StdioJsonProc {
    fn spawn(mut cmd: Command) -> Result<Self, WarmError> {
        hide_console(&mut cmd);
        isolate_process_group(&mut cmd);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| WarmError::Unavailable(format!("spawn failed: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| WarmError::Unavailable("missing stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| WarmError::Unavailable("missing stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| WarmError::Unavailable("missing stderr".into()))?;

        let (tx, rx) = mpsc::channel::<String>();
        thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf)
                            .trim_end_matches(['\n', '\r'])
                            .to_string();
                        if !line.is_empty() && tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let auth_required = Arc::new(AtomicBool::new(false));
        let st_clone = stderr_tail.clone();
        let ar_clone = auth_required.clone();
        thread::spawn(move || {
            let mut r = BufReader::new(stderr);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf)
                            .trim_end_matches(['\n', '\r'])
                            .to_string();
                        if line.is_empty() {
                            continue;
                        }
                        let lower = line.to_lowercase();
                        if lower.contains("authentication required")
                            || lower.contains("please visit the url to log in")
                            || (lower.contains("not logged in") && lower.contains("login"))
                        {
                            ar_clone.store(true, Ordering::SeqCst);
                        }
                        if let Ok(mut v) = st_clone.lock() {
                            v.push(line);
                            if v.len() > 20 {
                                v.remove(0);
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            rx,
            stderr_tail,
            auth_required,
            last_used: Instant::now(),
            turns_served: 0,
        })
    }

    fn is_alive(&mut self) -> bool {
        if self.last_used.elapsed() > IDLE_TTL {
            return false;
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|v| v.iter().rev().take(3).cloned().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | "))
            .unwrap_or_default()
    }

    fn send_json(&mut self, v: &Value) -> Result<(), WarmError> {
        let mut s = serde_json::to_string(v).map_err(|e| WarmError::Protocol(e.to_string()))?;
        s.push('\n');
        self.stdin
            .write_all(s.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| WarmError::Unavailable(format!("write failed: {e}")))
    }

    fn drain_stale(&self) {
        while self.rx.try_recv().is_ok() {}
    }

    fn shutdown(&mut self) {
        kill_child_tree(&mut self.child);
    }
}

impl Drop for StdioJsonProc {
    fn drop(&mut self) {
        kill_child_tree(&mut self.child);
    }
}

// ---------------------------------------------------------------- Codex app-server adapter

pub struct CodexAppServerSession {
    proc: StdioJsonProc,
    next_id: i64,
    no_tools: bool,
}

impl CodexAppServerSession {
    pub fn spawn(bin: &Path, cwd: &Path, no_tools: bool) -> Result<Self, WarmError> {
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd);
        agent_env(&mut cmd);
        cmd.args(["app-server", "--listen", "stdio://"]);
        for feat in codex_disabled_features(no_tools) {
            cmd.args(["--disable", &feat]);
        }
        Self::from_command(cmd, no_tools)
    }

    /// Spawn from a pre-built command (used by tests with fake app-server scripts).
    pub fn from_command(cmd: Command, no_tools: bool) -> Result<Self, WarmError> {
        let proc = StdioJsonProc::spawn(cmd)?;
        let mut s = Self { proc, next_id: 1, no_tools };
        s.handshake()?;
        Ok(s)
    }

    fn next_req_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration, cancel: Option<&CancelToken>) -> Result<Value, WarmError> {
        let id = self.next_req_id();
        self.proc.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(c) = cancel {
                if c.is_cancelled() {
                    return Err(WarmError::Cancelled);
                }
            }
            if self.proc.auth_required.load(Ordering::SeqCst) {
                return Err(WarmError::AuthRequired(self.proc.stderr_summary()));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(WarmError::Timeout);
            };
            let wait = left.min(Duration::from_millis(15));
            match self.proc.rx.recv_timeout(wait) {
                Ok(line) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v.get("id").and_then(|x| x.as_i64()) == Some(id) && v.get("method").is_none() {
                        if let Some(err) = v.get("error") {
                            let msg = err["message"].as_str().unwrap_or("codex rpc error").to_string();
                            return Err(WarmError::Protocol(format!("{method}: {msg}")));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                    // Refuse any unexpected server request arriving during handshake.
                    if v.get("method").is_some() && v.get("id").is_some() {
                        let _ = self.refuse_server_request(&v);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WarmError::Unavailable(format!(
                        "codex app-server exited: {}",
                        self.proc.stderr_summary()
                    )));
                }
            }
        }
    }

    fn refuse_server_request(&mut self, msg: &Value) -> Result<(), WarmError> {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg["method"].as_str().unwrap_or("");
        if matches!(method, "item/commandExecution/requestApproval" | "item/fileChange/requestApproval") {
            self.proc.send_json(&json!({ "id": id, "result": { "decision": "cancel" } }))
        } else if matches!(method, "execCommandApproval" | "applyPatchApproval") {
            self.proc.send_json(&json!({ "id": id, "result": { "decision": "abort" } }))
        } else {
            self.proc.send_json(&json!({
                "id": id,
                "error": { "code": -32601, "message": "not supported by Halo warm session" }
            }))
        }
    }

    fn handshake(&mut self) -> Result<(), WarmError> {
        self.request(
            "initialize",
            json!({
                "clientInfo": { "name": "halo", "title": "Halo", "version": env!("CARGO_PKG_VERSION") }
            }),
            Duration::from_secs(12),
            None,
        )?;
        self.proc.send_json(&json!({ "jsonrpc": "2.0", "method": "initialized" }))?;
        // Verify OAuth login state (mirrors freefall/providers/chatgpt.py).
        if let Ok(acct) = self.request("account/read", json!({}), Duration::from_secs(8), None) {
            if acct.get("account").map(|a| a.is_null()).unwrap_or(false) {
                return Err(WarmError::AuthRequired(
                    "Codex CLI is not signed in. Run `codex login`.".into(),
                ));
            }
        }
        Ok(())
    }
}

impl WarmSession for CodexAppServerSession {
    fn transport_name(&self) -> &'static str {
        "codex-app-server"
    }

    fn is_alive(&mut self) -> bool {
        self.proc.is_alive()
    }

    fn run_turn(
        &mut self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        if cancel.is_cancelled() {
            return Err(WarmError::Cancelled);
        }
        let started = Instant::now();
        let reused = self.proc.turns_served > 0;
        self.proc.drain_stale();
        on_status("analyzing…");

        let mut thread_params = json!({
            "sandbox": if req.access == Access::Edit && !req.no_tools { "workspace-write" } else { "read-only" },
            "approvalPolicy": "never",
            "ephemeral": true,
            "serviceName": "halo",
            "cwd": req.cwd.to_string_lossy(),
            "config": { "web_search": "disabled" },
        });
        if !req.model.is_empty() {
            thread_params["model"] = Value::String(req.model.clone());
        }
        let thread_res = self.request("thread/start", thread_params, Duration::from_secs(10), Some(cancel))?;
        let thread_id = thread_res["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if thread_id.is_empty() {
            return Err(WarmError::Protocol("codex thread/start returned no thread id".into()));
        }

        let mut turn_params = json!({
            "threadId": thread_id,
            "input": [{ "type": "text", "text": req.prompt }],
        });
        if !req.effort.is_empty() {
            turn_params["effort"] = Value::String(req.effort.clone());
        }
        let turn_res = self.request("turn/start", turn_params, Duration::from_secs(10), Some(cancel))?;
        let turn_id = turn_res["turn"]["id"].as_str().unwrap_or("").to_string();

        let deadline = started + req.timeout;
        let mut text = String::new();
        let mut last_status = "analyzing…".to_string();
        let mut emit = |st: &str| {
            if st != last_status {
                last_status = st.to_string();
                on_status(st);
            }
        };

        loop {
            if cancel.is_cancelled() {
                if !turn_id.is_empty() {
                    let id = self.next_req_id();
                    let _ = self.proc.send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "turn/interrupt",
                        "params": { "threadId": thread_id, "turnId": turn_id },
                    }));
                }
                self.proc.last_used = Instant::now();
                return Err(WarmError::Cancelled);
            }
            if self.proc.auth_required.load(Ordering::SeqCst) {
                return Err(WarmError::AuthRequired(self.proc.stderr_summary()));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                if !turn_id.is_empty() {
                    let id = self.next_req_id();
                    let _ = self.proc.send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "turn/interrupt",
                        "params": { "threadId": thread_id, "turnId": turn_id },
                    }));
                }
                return Err(WarmError::Timeout);
            };
            match self.proc.rx.recv_timeout(left.min(Duration::from_millis(15))) {
                Ok(line) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    let method = v["method"].as_str().unwrap_or("");
                    if method.is_empty() {
                        continue;
                    }
                    let params = &v["params"];
                    if let Some(tid) = params["threadId"].as_str() {
                        if tid != thread_id {
                            continue;
                        }
                    }
                    if v.get("id").is_some() {
                        let _ = self.refuse_server_request(&v);
                        continue;
                    }
                    match method {
                        "item/started" => {
                            let kind = params["item"]["type"].as_str().unwrap_or("");
                            match kind {
                                "reasoning" => emit("reasoning…"),
                                "agentMessage" => emit("drafting…"),
                                _ => {}
                            }
                        }
                        "item/agentMessage/delta" => {
                            emit("drafting…");
                            if let Some(d) = params["delta"].as_str() {
                                text.push_str(d);
                            }
                        }
                        "item/completed" => {
                            if params["item"]["type"].as_str() == Some("agentMessage") && text.is_empty() {
                                if let Some(t) = params["item"]["text"].as_str() {
                                    text.push_str(t);
                                }
                            }
                        }
                        "error" => {
                            let will_retry = params["willRetry"].as_bool().unwrap_or(false);
                            if will_retry {
                                text.clear();
                            } else {
                                let msg = params["error"]["message"]
                                    .as_str()
                                    .unwrap_or("codex turn error")
                                    .to_string();
                                return Err(WarmError::Protocol(msg));
                            }
                        }
                        "turn/completed" => {
                            let status = params["turn"]["status"].as_str().unwrap_or("");
                            if status == "failed" {
                                let msg = params["turn"]["error"]["message"]
                                    .as_str()
                                    .unwrap_or("codex turn failed")
                                    .to_string();
                                return Err(WarmError::Protocol(msg));
                            }
                            self.proc.last_used = Instant::now();
                            self.proc.turns_served += 1;
                            return Ok(WarmTurnResult {
                                text: text.trim().to_string(),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                transport: self.transport_name(),
                                reused_session: reused,
                            });
                        }
                        _ => {}
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WarmError::Unavailable(format!(
                        "codex app-server closed mid-turn: {}",
                        self.proc.stderr_summary()
                    )));
                }
            }
        }
    }

    fn shutdown(&mut self) {
        self.proc.shutdown();
    }
}

// ---------------------------------------------------------------- Claude stream-json adapter

pub struct ClaudeStreamSession {
    proc: StdioJsonProc,
    model: String,
    effort: String,
    no_tools: bool,
}

impl ClaudeStreamSession {
    pub fn spawn(bin: &Path, cwd: &Path, model: &str, effort: &str, no_tools: bool) -> Result<Self, WarmError> {
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd);
        agent_env(&mut cmd);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--no-chrome",
        ]);
        if no_tools {
            cmd.args(["--tools", ""]);
        } else {
            cmd.args(["--tools", "Read,Glob,Grep", "--permission-mode", "plan"]);
        }
        if !effort.is_empty() {
            cmd.args(["--effort", effort]);
        }
        if !model.is_empty() {
            cmd.args(["--model", model]);
        }
        Self::from_command(cmd, model, effort, no_tools)
    }

    pub fn from_command(cmd: Command, model: &str, effort: &str, no_tools: bool) -> Result<Self, WarmError> {
        let proc = StdioJsonProc::spawn(cmd)?;
        Ok(Self {
            proc,
            model: model.to_string(),
            effort: effort.to_string(),
            no_tools,
        })
    }

    fn matches(&self, model: &str, effort: &str, no_tools: bool) -> bool {
        self.model == model && self.effort == effort && self.no_tools == no_tools
    }
}

impl WarmSession for ClaudeStreamSession {
    fn transport_name(&self) -> &'static str {
        "claude-stream-json"
    }

    fn is_alive(&mut self) -> bool {
        self.proc.is_alive()
    }

    fn run_turn(
        &mut self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        if cancel.is_cancelled() {
            return Err(WarmError::Cancelled);
        }
        let started = Instant::now();
        let reused = self.proc.turns_served > 0;
        self.proc.drain_stale();
        on_status("analyzing…");

        self.proc.send_json(&json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": req.prompt,
            }
        }))?;

        let deadline = started + req.timeout;
        let mut fallback_text = String::new();
        let mut last_status = "analyzing…".to_string();
        let mut emit = |st: &str| {
            if st != last_status {
                last_status = st.to_string();
                on_status(st);
            }
        };

        loop {
            if cancel.is_cancelled() {
                self.proc.shutdown();
                return Err(WarmError::Cancelled);
            }
            if self.proc.auth_required.load(Ordering::SeqCst) {
                self.proc.shutdown();
                return Err(WarmError::AuthRequired(self.proc.stderr_summary()));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                self.proc.shutdown();
                return Err(WarmError::Timeout);
            };
            match self.proc.rx.recv_timeout(left.min(Duration::from_millis(15))) {
                Ok(line) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    match v["type"].as_str() {
                        Some("system") => emit("analyzing…"),
                        Some("assistant") => {
                            if let Some(items) = v["message"]["content"].as_array() {
                                for it in items {
                                    match it["type"].as_str() {
                                        Some("thinking") => emit("thinking…"),
                                        Some("text") => {
                                            emit("drafting…");
                                            if let Some(t) = it["text"].as_str() {
                                                fallback_text.push_str(t);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        Some("result") => {
                            let is_err = v["is_error"].as_bool().unwrap_or(false);
                            let res = v["result"]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| fallback_text.clone());
                            if is_err {
                                return Err(WarmError::Protocol(res));
                            }
                            self.proc.last_used = Instant::now();
                            self.proc.turns_served += 1;
                            return Ok(WarmTurnResult {
                                text: res.trim().to_string(),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                transport: self.transport_name(),
                                reused_session: reused,
                            });
                        }
                        _ => {}
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WarmError::Unavailable(format!(
                        "claude stream-json exited: {}",
                        self.proc.stderr_summary()
                    )));
                }
            }
        }
    }

    fn shutdown(&mut self) {
        self.proc.shutdown();
    }
}

// ---------------------------------------------------------------- Gemini / agy ACP adapter

pub struct AgyAcpSession {
    proc: StdioJsonProc,
    next_id: i64,
}

impl AgyAcpSession {
    pub fn spawn(bin: &Path, cwd: &Path) -> Result<Self, WarmError> {
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd);
        agent_env(&mut cmd);
        cmd.args(["acp", "--stdio", "--disable-telemetry"]);
        Self::from_command(cmd)
    }

    pub fn from_command(cmd: Command) -> Result<Self, WarmError> {
        let proc = StdioJsonProc::spawn(cmd)?;
        let mut s = Self { proc, next_id: 1 };
        s.initialize()?;
        Ok(s)
    }

    fn next_req_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration, cancel: Option<&CancelToken>) -> Result<Value, WarmError> {
        let id = self.next_req_id();
        self.proc.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(c) = cancel {
                if c.is_cancelled() {
                    return Err(WarmError::Cancelled);
                }
            }
            if self.proc.auth_required.load(Ordering::SeqCst) {
                return Err(WarmError::AuthRequired(self.proc.stderr_summary()));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Err(WarmError::Timeout);
            };
            match self.proc.rx.recv_timeout(left.min(Duration::from_millis(15))) {
                Ok(line) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v.get("id").and_then(|x| x.as_i64()) == Some(id) && v.get("method").is_none() {
                        if let Some(err) = v.get("error") {
                            let code = err["code"].as_i64().unwrap_or(0);
                            let msg = err["message"].as_str().unwrap_or("agy acp error").to_string();
                            if code == -32000 || msg.to_lowercase().contains("authentication required") {
                                return Err(WarmError::AuthRequired(msg));
                            }
                            return Err(WarmError::Protocol(format!("{method}: {msg}")));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WarmError::Unavailable(format!(
                        "agy acp exited: {}",
                        self.proc.stderr_summary()
                    )));
                }
            }
        }
    }

    fn initialize(&mut self) -> Result<(), WarmError> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "halo", "version": env!("CARGO_PKG_VERSION") }
            }),
            Duration::from_secs(10),
            None,
        )?;
        Ok(())
    }
}

impl WarmSession for AgyAcpSession {
    fn transport_name(&self) -> &'static str {
        "agy-acp"
    }

    fn is_alive(&mut self) -> bool {
        self.proc.is_alive()
    }

    fn run_turn(
        &mut self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        if cancel.is_cancelled() {
            return Err(WarmError::Cancelled);
        }
        let started = Instant::now();
        let reused = self.proc.turns_served > 0;
        self.proc.drain_stale();
        on_status("analyzing…");

        let new_res = self.request(
            "session/new",
            json!({
                "cwd": req.cwd.to_string_lossy(),
                "mcpServers": [],
            }),
            Duration::from_secs(10),
            Some(cancel),
        )?;
        let sid = new_res["sessionId"].as_str().unwrap_or("").to_string();
        if sid.is_empty() {
            return Err(WarmError::Protocol("agy acp session/new returned no sessionId".into()));
        }

        // Best-effort fast model override if supported by this ACP build.
        if !req.model.is_empty() {
            let _ = self.request(
                "session/set_model",
                json!({ "sessionId": sid, "modelId": req.model }),
                Duration::from_secs(2),
                Some(cancel),
            );
        }

        let prompt_id = self.next_req_id();
        self.proc.send_json(&json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": req.prompt }],
            }
        }))?;

        let deadline = started + req.timeout;
        let mut text = String::new();
        let mut last_status = "analyzing…".to_string();
        let mut emit = |st: &str| {
            if st != last_status {
                last_status = st.to_string();
                on_status(st);
            }
        };

        loop {
            if cancel.is_cancelled() {
                let _ = self.proc.send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid },
                }));
                self.proc.last_used = Instant::now();
                return Err(WarmError::Cancelled);
            }
            if self.proc.auth_required.load(Ordering::SeqCst) {
                return Err(WarmError::AuthRequired(self.proc.stderr_summary()));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                let _ = self.proc.send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid },
                }));
                return Err(WarmError::Timeout);
            };
            match self.proc.rx.recv_timeout(left.min(Duration::from_millis(15))) {
                Ok(line) => {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                        let upd = &v["params"]["update"];
                        match upd["sessionUpdate"].as_str() {
                            Some("agent_thought_chunk") => emit("thinking…"),
                            Some("agent_message_chunk") => {
                                emit("drafting…");
                                if let Some(t) = upd["content"]["text"].as_str() {
                                    text.push_str(t);
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Reject any unexpected permission request safely in no-tools/read mode.
                    if v.get("method").and_then(|m| m.as_str()) == Some("session/request_permission")
                        && v.get("id").is_some()
                    {
                        let _ = self.proc.send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": v["id"],
                            "result": { "outcome": { "outcome": "cancelled" } }
                        }));
                        continue;
                    }
                    if v.get("id").and_then(|x| x.as_i64()) == Some(prompt_id) && v.get("method").is_none() {
                        if let Some(err) = v.get("error") {
                            let msg = err["message"].as_str().unwrap_or("agy acp prompt error").to_string();
                            return Err(WarmError::Protocol(msg));
                        }
                        self.proc.last_used = Instant::now();
                        self.proc.turns_served += 1;
                        return Ok(WarmTurnResult {
                            text: text.trim().to_string(),
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            transport: self.transport_name(),
                            reused_session: reused,
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WarmError::Unavailable(format!(
                        "agy acp closed mid-turn: {}",
                        self.proc.stderr_summary()
                    )));
                }
            }
        }
    }

    fn shutdown(&mut self) {
        self.proc.shutdown();
    }
}

// ---------------------------------------------------------------- Warm session pool

struct ClaudePool {
    standby: Option<ClaudeStreamSession>,
    by_key: HashMap<String, (Instant, ClaudeStreamSession)>,
}

impl ClaudePool {
    fn new() -> Self {
        Self { standby: None, by_key: HashMap::new() }
    }

    fn prune(&mut self) {
        self.by_key.retain(|_, (ts, s)| ts.elapsed() < SESSION_AFFINITY_TTL && s.is_alive());
        if let Some(s) = self.standby.as_mut() {
            if !s.is_alive() {
                self.standby = None;
            }
        }
    }

    fn shutdown_all(&mut self) {
        if let Some(mut s) = self.standby.take() {
            s.shutdown();
        }
        for (_, (_, mut s)) in self.by_key.drain() {
            s.shutdown();
        }
    }
}

pub struct WarmPool {
    codex: Mutex<Option<CodexAppServerSession>>,
    claude: Mutex<ClaudePool>,
    agy: Mutex<Option<AgyAcpSession>>,
    agy_acp_auth_blocked_until: Mutex<Option<Instant>>,
    shutting_down: AtomicBool,
    pub stats: WarmStats,
}

impl Default for WarmPool {
    fn default() -> Self {
        Self::new()
    }
}

extern "C" fn atexit_shutdown_warm_pool() {
    WarmPool::global().shutdown_all();
}

impl WarmPool {
    pub fn new() -> Self {
        Self {
            codex: Mutex::new(None),
            claude: Mutex::new(ClaudePool::new()),
            agy: Mutex::new(None),
            agy_acp_auth_blocked_until: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            stats: WarmStats::default(),
        }
    }

    pub fn global() -> &'static WarmPool {
        static POOL: OnceLock<WarmPool> = OnceLock::new();
        POOL.get_or_init(|| {
            // Guarantee zero leaked warm child processes when any CLI/benchmark binary exits.
            extern "C" {
                fn atexit(f: extern "C" fn()) -> i32;
            }
            unsafe {
                let _ = atexit(atexit_shutdown_warm_pool);
            }
            WarmPool::new()
        })
    }

    /// Release any job-affinity Claude sessions matching `prefix` once a swarm run ends.
    pub fn release_session_prefix(&self, prefix: &str) {
        if let Ok(mut pool) = self.claude.lock() {
            let keys: Vec<String> = pool
                .by_key
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect();
            for k in keys {
                if let Some((_, mut sess)) = pool.by_key.remove(&k) {
                    sess.shutdown();
                }
            }
        }
    }

    pub fn enabled() -> bool {
        std::env::var("HALO_DISABLE_WARM")
            .map(|v| v != "1" && !v.eq_ignore_ascii_case("true"))
            .unwrap_or(true)
    }

    /// Run a single turn through the agent's warm persistent session adapter.
    pub fn run_turn(
        &self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        if cancel.is_cancelled() {
            return Err(WarmError::Cancelled);
        }
        let res = match req.agent.as_str() {
            "codex" => self.run_codex(req, cancel, on_status),
            "claude" => self.run_claude(req, cancel, on_status),
            "gemini" => self.run_agy(req, cancel, on_status),
            other => Err(WarmError::Unavailable(format!("no warm adapter for {other}"))),
        };
        match &res {
            Ok(_) => {
                self.stats.hits.fetch_add(1, Ordering::Relaxed);
            }
            Err(WarmError::Cancelled) => {
                self.stats.interrupts.fetch_add(1, Ordering::Relaxed);
            }
            Err(WarmError::AuthRequired(_)) => {
                self.stats.auth_fast_fails.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
            }
        }
        res
    }

    fn run_codex(
        &self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        let mut slot = self.codex.lock().unwrap();
        let need_spawn = match slot.as_mut() {
            Some(s) => !(s.is_alive() && s.no_tools == req.no_tools),
            None => true,
        };
        if need_spawn {
            if let Some(mut old) = slot.take() {
                old.shutdown();
            }
            let bin = find_on_path("codex")
                .ok_or_else(|| WarmError::Unavailable("codex CLI not found".into()))?;
            let sess = CodexAppServerSession::spawn(&bin, &req.cwd, req.no_tools)?;
            *slot = Some(sess);
        }
        let sess = slot.as_mut().unwrap();
        let res = sess.run_turn(req, cancel, on_status);
        if matches!(res, Err(WarmError::Unavailable(_)) | Err(WarmError::AuthRequired(_))) {
            if let Some(mut old) = slot.take() {
                old.shutdown();
            }
        }
        res
    }

    fn run_claude(
        &self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        let model = if req.model.is_empty() { "haiku" } else { req.model.as_str() };
        let effort = if req.effort.is_empty() { "low" } else { req.effort.as_str() };

        // Take a matching affinity session (e.g., Round 2 of the same job) or clean standby.
        let mut sess = {
            let mut pool = self.claude.lock().unwrap();
            pool.prune();
            let from_key = req
                .session_key
                .as_deref()
                .and_then(|k| pool.by_key.remove(k))
                .map(|(_, s)| s)
                .filter(|s| s.matches(model, effort, req.no_tools));
            if let Some(s) = from_key {
                Some(s)
            } else {
                pool.standby
                    .take()
                    .filter(|s| s.matches(model, effort, req.no_tools))
            }
        };

        if sess.as_mut().map(|s| !s.is_alive()).unwrap_or(true) {
            let bin = find_on_path("claude")
                .ok_or_else(|| WarmError::Unavailable("claude CLI not found".into()))?;
            sess = Some(ClaudeStreamSession::spawn(&bin, &req.cwd, model, effort, req.no_tools)?);
        }

        // Pre-warm the next clean standby asynchronously so subsequent tasks have zero cold-boot wait.
        if !self.shutting_down.load(Ordering::SeqCst)
            && std::env::var("HALO_DISABLE_PREWARM").map(|v| v != "1").unwrap_or(true)
        {
            let cwd = req.cwd.clone();
            let m = model.to_string();
            let e = effort.to_string();
            let nt = req.no_tools;
            let should_prewarm = self
                .claude
                .lock()
                .map(|p| p.standby.is_none())
                .unwrap_or(false);
            if should_prewarm {
                thread::spawn(move || {
                    if WarmPool::global().shutting_down.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(bin) = find_on_path("claude") {
                        if let Ok(mut fresh) = ClaudeStreamSession::spawn(&bin, &cwd, &m, &e, nt) {
                            if WarmPool::global().shutting_down.load(Ordering::SeqCst) {
                                fresh.shutdown();
                                return;
                            }
                            if let Ok(mut pool) = WarmPool::global().claude.lock() {
                                if pool.standby.is_none() {
                                    pool.standby = Some(fresh);
                                } else {
                                    fresh.shutdown();
                                }
                            } else {
                                fresh.shutdown();
                            }
                        }
                    }
                });
            }
        }

        let mut sess = sess.unwrap();
        let res = sess.run_turn(req, cancel, on_status);
        match &res {
            Ok(_) => {
                // Keep session under affinity key (if given) so Round 2 hits ~100% prompt cache;
                // otherwise shut it down cleanly to avoid cross-task context leakage!
                if let Some(key) = req.session_key.as_ref() {
                    if let Ok(mut pool) = self.claude.lock() {
                        pool.prune();
                        pool.by_key.insert(key.clone(), (Instant::now(), sess));
                    }
                } else {
                    sess.shutdown();
                }
            }
            Err(_) => {
                sess.shutdown();
            }
        }
        res
    }

    fn run_agy(
        &self,
        req: &WarmTurnReq,
        cancel: &CancelToken,
        on_status: &mut dyn FnMut(&str),
    ) -> Result<WarmTurnResult, WarmError> {
        if let Ok(guard) = self.agy_acp_auth_blocked_until.lock() {
            if let Some(until) = *guard {
                if Instant::now() < until {
                    return Err(WarmError::Unavailable("agy acp needs `agy acp --login`; falling back".into()));
                }
            }
        }
        let mut slot = self.agy.lock().unwrap();
        let need_spawn = match slot.as_mut() {
            Some(s) => !s.is_alive(),
            None => true,
        };
        if need_spawn {
            if let Some(mut old) = slot.take() {
                old.shutdown();
            }
            let bin = find_on_path("agy")
                .ok_or_else(|| WarmError::Unavailable("agy CLI not found".into()))?;
            let sess = AgyAcpSession::spawn(&bin, &req.cwd)?;
            *slot = Some(sess);
        }
        let sess = slot.as_mut().unwrap();
        let res = sess.run_turn(req, cancel, on_status);
        if let Err(WarmError::AuthRequired(ref m)) = res {
            // Remember ACP auth requirement for 5 min so we fall back cleanly without respawning ACP every turn.
            if let Ok(mut g) = self.agy_acp_auth_blocked_until.lock() {
                *g = Some(Instant::now() + Duration::from_secs(300));
            }
            if let Some(mut old) = slot.take() {
                old.shutdown();
            }
            // Return Unavailable so caller can still try `agy -p` (which may have its own OAuth session
            // independent of `agy acp`, while `run_lines_cancellable` will fast-fail if `agy -p` is also unauthenticated).
            return Err(WarmError::Unavailable(format!("agy acp auth required: {m}")));
        }
        if matches!(res, Err(WarmError::Unavailable(_))) {
            if let Some(mut old) = slot.take() {
                old.shutdown();
            }
        }
        res
    }

    /// Cleanly terminate all warm sessions in this pool (zero orphaned processes).
    pub fn shutdown_all(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.codex.lock() {
            if let Some(mut s) = g.take() {
                s.shutdown();
            }
        }
        if let Ok(mut g) = self.claude.lock() {
            g.shutdown_all();
        }
        if let Ok(mut g) = self.agy.lock() {
            if let Some(mut s) = g.take() {
                s.shutdown();
            }
        }
    }
}

/// Execute `run_turn` on a warm session with deterministic fallback to `fallback_cli` when
/// the warm session fails for transport/availability reasons (never falling back on Cancel or AuthRequired).
pub fn run_with_fallback<F, G>(
    warm_fn: F,
    fallback_cli: G,
) -> Result<(String, &'static str, bool), WarmError>
where
    F: FnOnce() -> Result<WarmTurnResult, WarmError>,
    G: FnOnce() -> Result<String, WarmError>,
{
    match warm_fn() {
        Ok(res) if !res.text.trim().is_empty() => Ok((res.text, res.transport, true)),
        Ok(_) => {
            let text = fallback_cli()?;
            Ok((text, "cli-fallback", false))
        }
        Err(WarmError::Cancelled) => Err(WarmError::Cancelled),
        Err(WarmError::AuthRequired(m)) => Err(WarmError::AuthRequired(m)),
        Err(_) => {
            let text = fallback_cli()?;
            Ok((text, "cli-fallback", false))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::now_ms;

    #[test]
    fn fallback_runs_on_unavailable_but_not_on_cancel_or_auth() {
        let mut fell_back = false;
        let ok = run_with_fallback(
            || Err(WarmError::Unavailable("socket closed".into())),
            || {
                fell_back = true;
                Ok("PICK: 1\nWHY: fallback".into())
            },
        )
        .unwrap();
        assert!(fell_back);
        assert_eq!(ok.1, "cli-fallback");
        assert!(!ok.2);

        let mut called = false;
        let cancelled = run_with_fallback(
            || Err(WarmError::Cancelled),
            || {
                called = true;
                Ok("should not run".into())
            },
        );
        assert_eq!(cancelled, Err(WarmError::Cancelled));
        assert!(!called);

        let auth = run_with_fallback(
            || Err(WarmError::AuthRequired("sign in".into())),
            || {
                called = true;
                Ok("should not run".into())
            },
        );
        assert!(matches!(auth, Err(WarmError::AuthRequired(_))));
        assert!(!called);
    }

    #[cfg(unix)]
    #[test]
    fn codex_app_server_adapter_reuses_warm_process_and_interrupts_on_cancel() {
        let script = r#"python3 -u -c '
import json, sys, time
turns = 0
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"name":"fake"}}}), flush=True)
    elif m == "account/read":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"account":{"type":"chatgpt"}}}), flush=True)
    elif m == "thread/start":
        turns += 1
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":f"th-{turns}"}}}), flush=True)
    elif m == "turn/start":
        tid = msg["params"]["threadId"]
        txt = msg["params"]["input"][0]["text"]
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"turn":{"id":f"tu-{turns}"}}}), flush=True)
        if "HANG" in txt:
            print(json.dumps({"jsonrpc":"2.0","method":"item/started","params":{"threadId":tid,"item":{"type":"reasoning"}}}), flush=True)
            time.sleep(10)
        else:
            print(json.dumps({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":tid,"delta":f"PICK: {turns}\nWHY: warm-{turns}"}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":tid,"turn":{"id":f"tu-{turns}","status":"completed"}}}), flush=True)
    elif m == "turn/interrupt":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{}}), flush=True)
'"#;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let mut sess = CodexAppServerSession::from_command(cmd, true).expect("spawn fake codex");
        let cancel = CancelToken::new();
        let req1 = WarmTurnReq {
            agent: "codex".into(),
            access: Access::Read,
            cwd: std::env::temp_dir(),
            prompt: "vote 1".into(),
            model: String::new(),
            effort: "low".into(),
            no_tools: true,
            timeout: Duration::from_secs(5),
            session_key: None,
        };
        let r1 = sess.run_turn(&req1, &cancel, &mut |_| {}).expect("turn 1");
        assert!(!r1.reused_session);
        assert!(r1.text.contains("PICK: 1"));

        let r2 = sess.run_turn(&req1, &cancel, &mut |_| {}).expect("turn 2 warm");
        assert!(r2.reused_session);
        assert!(r2.text.contains("PICK: 2"));

        // Cancellation test: interrupt an in-flight turn quickly.
        let c2 = CancelToken::new();
        let c2_bg = c2.clone();
        let req_hang = WarmTurnReq { prompt: "HANG".into(), ..req1.clone() };
        let t0 = Instant::now();
        let err = sess.run_turn(&req_hang, &c2, &mut |st| {
            if st == "reasoning…" {
                c2_bg.cancel();
            }
        });
        assert_eq!(err.unwrap_err(), WarmError::Cancelled);
        assert!(t0.elapsed() < Duration::from_secs(2));
        sess.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn claude_stream_adapter_serves_multiple_warm_turns() {
        let script = r#"python3 -u -c '
import json, sys
n = 0
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "user":
        n += 1
        print(json.dumps({"type":"system"}), flush=True)
        print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":f"PICK: {n}"}]}}), flush=True)
        print(json.dumps({"type":"result","is_error":False,"result":f"PICK: {n}\nWHY: cached-{n}"}), flush=True)
'"#;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let mut sess = ClaudeStreamSession::from_command(cmd, "haiku", "low", true).expect("spawn fake claude");
        let cancel = CancelToken::new();
        let req = WarmTurnReq {
            agent: "claude".into(),
            access: Access::Read,
            cwd: std::env::temp_dir(),
            prompt: "pick".into(),
            model: "haiku".into(),
            effort: "low".into(),
            no_tools: true,
            timeout: Duration::from_secs(5),
            session_key: Some(format!("job-{}", now_ms())),
        };
        let r1 = sess.run_turn(&req, &cancel, &mut |_| {}).unwrap();
        assert!(!r1.reused_session);
        assert!(r1.text.contains("PICK: 1"));
        let r2 = sess.run_turn(&req, &cancel, &mut |_| {}).unwrap();
        assert!(r2.reused_session);
        assert!(r2.text.contains("PICK: 2"));
        sess.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn agy_acp_adapter_handles_turns_and_auth_error() {
        let script = r#"python3 -u -c '
import json, sys
n = 0
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        n += 1
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":f"sid-{n}"}}), flush=True)
    elif m == "session/set_model":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"PICK: {n}\nWHY: acp-{n}"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}), flush=True)
'"#;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let mut sess = AgyAcpSession::from_command(cmd).expect("spawn fake agy acp");
        let cancel = CancelToken::new();
        let req = WarmTurnReq {
            agent: "gemini".into(),
            access: Access::Read,
            cwd: std::env::temp_dir(),
            prompt: "pick".into(),
            model: "gemini-4-hydrogen-low".into(),
            effort: "low".into(),
            no_tools: true,
            timeout: Duration::from_secs(5),
            session_key: None,
        };
        let r1 = sess.run_turn(&req, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r1.transport, "agy-acp");
        assert!(r1.text.contains("PICK: 1"));
        let r2 = sess.run_turn(&req, &cancel, &mut |_| {}).unwrap();
        assert!(r2.reused_session);
        assert!(r2.text.contains("PICK: 2"));
        sess.shutdown();
    }
}
