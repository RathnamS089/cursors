//! Screen capture through Freefall's MCP server (`freefall mcp`, stdio), with macOS
//! `screencapture` as the fallback when Freefall is not installed or does not answer.

use crate::util::{find_on_path, hide_console, home, sub_dir};
use base64::Engine;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

fn probe_freefall_bin() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let venv_rel = if cfg!(windows) {
        "freefall/.venv/Scripts/freefall.exe"
    } else {
        "freefall/.venv/bin/freefall"
    };
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(venv_rel));
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(6) {
            candidates.push(anc.join(venv_rel));
        }
    }
    candidates.extend([
        home().join("Agent-dock/halo").join(venv_rel),
        home().join("cursors").join(venv_rel),
        home().join(venv_rel),
        home().join(".local/bin").join(if cfg!(windows) { "freefall.exe" } else { "freefall" }),
    ]);
    #[cfg(not(windows))]
    candidates.extend([
        PathBuf::from("/opt/homebrew/bin/freefall"),
        PathBuf::from("/usr/local/bin/freefall"),
    ]);
    if let Some(p) = find_on_path("freefall") {
        candidates.push(p);
    }
    candidates.into_iter().find(|p| p.exists())
}

pub fn freefall_bin() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("FREEFALL_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }
    static CACHED: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHED.get_or_init(probe_freefall_bin).clone()
}

/// Availability of Freefall (open-source fast device/editor control backend).
pub fn status_json() -> Value {
    match freefall_bin() {
        Some(p) => json!({ "available": true, "bin": p.to_string_lossy() }),
        None => json!({ "available": false, "bin": null }),
    }
}

/// Ask Freefall for its latest frame with the `freefall_observe` tool.
fn observe(bin: &PathBuf, out_base: &PathBuf, timeout: Duration) -> Result<PathBuf, String> {
    let mut cmd = Command::new(bin);
    hide_console(&mut cmd);
    let mut child = cmd
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("freefall: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let mut send = |v: Value| writeln!(stdin, "{v}").and_then(|_| stdin.flush());
    let wait = |id: i64| -> Result<Value, String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(left) {
                Ok(v) if v["id"].as_i64() == Some(id) => return Ok(v),
                Ok(_) => continue,
                Err(_) => return Err("Freefall did not answer in time".into()),
            }
        }
    };
    let result = (|| {
        send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"halo","version":"0.1"}}}))
            .map_err(|e| e.to_string())?;
        wait(1)?;
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).map_err(|e| e.to_string())?;
        send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"freefall_observe","arguments":{}}}))
            .map_err(|e| e.to_string())?;
        let r = wait(2)?;
        let content = r["result"]["content"].as_array().cloned().unwrap_or_default();
        let img = content
            .iter()
            .find(|c| c["type"] == "image")
            .ok_or_else(|| "Freefall returned no frame".to_string())?;
        let ext = if img["mimeType"].as_str().unwrap_or("").contains("png") { "png" } else { "jpg" };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(img["data"].as_str().unwrap_or(""))
            .map_err(|e| format!("bad frame: {e}"))?;
        let file = out_base.with_extension(ext);
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        Ok(file)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Capture the screen for job `id`. Returns the image path and which source took it.
pub fn capture(id: &str) -> Result<(PathBuf, &'static str), String> {
    let base = sub_dir("screens").join(id);
    if let Some(bin) = freefall_bin() {
        if let Ok(p) = observe(&bin, &base, Duration::from_secs(25)) {
            return Ok((p, "freefall"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let file = base.with_extension("png");
        let ok = Command::new("/usr/sbin/screencapture").args(["-x", "-m", "-t", "png"]).arg(&file).status();
        match ok {
            Ok(s) if s.success() && file.exists() => Ok((file, "screencapture")),
            _ => Err("Could not capture the screen. Allow Halo in System Settings > Privacy & Security > Screen Recording.".into()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Screen capture requires Freefall MCP on this platform.".into())
    }
}

/// A long-lived `freefall mcp` session for Watch: polled every few seconds, so it is started
/// once and kept, not spawned per call. Frames it returns stay in memory.
pub struct Mcp {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<Value>,
    next: i64,
}

impl Mcp {
    pub fn start() -> Result<Mcp, String> {
        let bin = freefall_bin().ok_or("Freefall isn't installed, so I can't see the screen or type for you.")?;
        let mut cmd = Command::new(bin);
        hide_console(&mut cmd);
        let mut child = cmd
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("freefall: {e}"))?;
        let stdin = child.stdin.take().ok_or("freefall: no stdin")?;
        let stdout = child.stdout.take().ok_or("freefall: no stdout")?;
        let (tx, rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut m = Mcp { child, stdin, rx, next: 1 };
        m.request("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"halo","version":"0.1"}}), Duration::from_secs(20))?;
        m.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(m)
    }

    /// Whether the `freefall mcp` process still runs.
    pub fn pid_alive(&self) -> bool {
        #[cfg(unix)]
        {
            Command::new("/bin/kill")
                .args(["-0", &self.child.id().to_string()])
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
        #[cfg(windows)]
        {
            let mut cmd = Command::new("tasklist");
            hide_console(&mut cmd);
            let pid = self.child.id().to_string();
            cmd.args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid))
                .unwrap_or(false)
        }
    }

    fn send(&mut self, v: Value) -> Result<(), String> {
        writeln!(self.stdin, "{v}").and_then(|_| self.stdin.flush()).map_err(|e| e.to_string())
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(v) if v["id"].as_i64() == Some(id) => {
                    if let Some(e) = v.get("error") {
                        return Err(e["message"].as_str().unwrap_or("Freefall error").to_string());
                    }
                    return Ok(v["result"].clone());
                }
                Ok(_) => continue,
                Err(_) => return Err("Freefall did not answer in time".into()),
            }
        }
    }

    /// Call a tool; an `isError` result comes back as Err with its text.
    pub fn call(&mut self, tool: &str, args: Value, timeout: Duration) -> Result<Value, String> {
        let r = self.request("tools/call", json!({"name": tool, "arguments": args}), timeout)?;
        if r["isError"].as_bool() == Some(true) {
            return Err(texts(&r).join(" ").trim().to_string());
        }
        Ok(r)
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The text parts of a tool result.
pub fn texts(r: &Value) -> Vec<String> {
    r["content"].as_array().map(|a| a.iter().filter_map(|c| c["text"].as_str().map(String::from)).collect()).unwrap_or_default()
}

/// The JSON a tool returned: `structuredContent.result` when present, else its text parts.
pub fn payload(r: &Value) -> Vec<Value> {
    if let Some(a) = r["structuredContent"]["result"].as_array() {
        return a.clone();
    }
    let mut out = Vec::new();
    for t in texts(r) {
        match serde_json::from_str::<Value>(&t) {
            Ok(Value::Array(a)) => out.extend(a),
            Ok(v) => out.push(v),
            Err(_) => out.push(Value::String(t)),
        }
    }
    out
}
