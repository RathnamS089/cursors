//! Exclusive, read-only transport leases. Never retry a mutating turn.
use crate::{
    runtime,
    util::{agent_env, Output},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Mutex, Once},
    thread,
    time::{Duration, Instant},
};

struct Session {
    child: Child,
    input: mpsc::Sender<Value>,
    lines: mpsc::Receiver<String>,
    cwd: PathBuf,
    agent: String,
    idle: Instant,
    serial: u64,
    affinity: String,
}
impl Drop for Session {
    fn drop(&mut self) {
        runtime::kill_tree(&mut self.child);
    }
}
static POOL: Mutex<Vec<Session>> = Mutex::new(Vec::new());
const TTL: Duration = Duration::from_secs(600);
pub fn shutdown() {
    POOL.lock().unwrap().clear();
}
fn compatible(ua: &str) -> bool {
    ua.split_whitespace()
        .filter_map(|part| part.split_once('/'))
        .any(|(name, v)| {
            !name.is_empty()
                && v.strip_prefix("0.")
                    .and_then(|s| s.split('.').next()?.parse::<u32>().ok())
                    .is_some_and(|minor| minor >= 100)
        })
}
impl Session {
    fn send(&mut self, msg: Value) -> Option<()> {
        self.input.send(msg).ok()
    }
    fn next(&self, end: Instant) -> Option<Value> {
        while !runtime::cancelled() && Instant::now() < end {
            match self.lines.recv_timeout(Duration::from_millis(10)) {
                Ok(line) => return serde_json::from_str(&line).ok(),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                _ => break,
            }
        }
        None
    }
    fn rpc(&mut self, method: &str, params: Value, end: Instant) -> Option<Value> {
        self.serial += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.serial,"method":method,"params":params}))?;
        loop {
            let v = self.next(end)?;
            if v.get("method").is_some() && v.get("id").is_some() {
                return None;
            }
            if v["id"] == self.serial {
                return v.get("result").cloned();
            }
        }
    }
    fn open(
        bin: &Path,
        agent: &str,
        cwd: &Path,
        end: Instant,
        status: &mut dyn FnMut(&str),
    ) -> Option<Self> {
        let mut cmd = Command::new(bin);
        agent_env(&mut cmd);

        match agent {
            "claude" => cmd.args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "haiku",
                "--setting-sources",
                "",
                "--permission-mode",
                "plan",
                "--tools",
                "",
                "--no-session-persistence",
            ]),
            "codex" => cmd.args(["app-server", "--listen", "stdio://"]),
            "gemini" => cmd.args(["acp", "--stdio", "--sandbox"]),
            _ => return None,
        };
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = runtime::spawn(&mut cmd).ok()?;
        status("started");
        // A provider that stops reading must never block cancellation on a full pipe.
        let mut stdin = child.stdin.take()?;
        let (input, queue) = mpsc::channel();
        thread::spawn(move || {
            for msg in queue {
                if writeln!(stdin, "{msg}")
                    .and_then(|_| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        let out = child.stdout.take()?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut s = Self {
            child,
            input,
            lines,
            cwd: cwd.into(),
            agent: agent.into(),
            idle: Instant::now(),
            serial: 0,
            affinity: String::new(),
        };
        let deadline = end.min(Instant::now() + Duration::from_secs(3));
        match agent {
            "codex" => {
                let v = s.rpc(
                    "initialize",
                    json!({"clientInfo":{"name":"halo","title":"Halo","version":"0.1.0"}}),
                    deadline,
                )?;
                if !compatible(v["userAgent"].as_str()?) {
                    return None;
                }
                s.send(json!({"method":"initialized"}))?;
            }
            "gemini" => {
                let v = s.rpc(
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":{}}),
                    deadline,
                )?;
                if v["protocolVersion"] != 1 {
                    return None;
                }
            }
            _ => {}
        }
        Some(s)
    }
    fn turn(&mut self, prompt: &str, end: Instant, status: &mut dyn FnMut(&str)) -> Option<String> {
        let mut reply = String::new();
        let deadline = end.min(Instant::now() + Duration::from_secs(4));
        let mut first = true;
        match self.agent.as_str() {
            "claude" => {
                self.affinity = prompt.to_owned();
                self.send(json!({"type":"user","message":{"role":"user","content":prompt}}))?;
                loop {
                    let v = self.next(if first { deadline } else { end })?;
                    if first {
                        status("active");
                        first = false;
                    }
                    if v["type"] == "result" {
                        if v["is_error"] != false {
                            return None;
                        }
                        return Some(v["result"].as_str()?.into());
                    }
                }
            }
            "codex" => {
                let thread=self.rpc("thread/start",json!({"cwd":self.cwd,"approvalPolicy":"never","sandbox":"read-only","ephemeral":true}),deadline)?;
                let id = thread["thread"]["id"].as_str()?;
                let turn=self.rpc("turn/start",json!({"threadId":id,"effort":"low","input":[{"type":"text","text":prompt,"text_elements":[]}]}),deadline)?;
                let tid = turn["turn"]["id"].as_str()?;
                loop {
                    let v = self.next(end)?;
                    if v.get("id").is_some() {
                        return None;
                    }
                    let p = &v["params"];
                    if p["threadId"] != id {
                        continue;
                    }
                    if first {
                        status("active");
                        first = false;
                    }
                    if v["method"] == "item/completed"
                        && p["turnId"] == tid
                        && p["item"]["type"] == "agentMessage"
                    {
                        reply = p["item"]["text"].as_str()?.into();
                    }
                    if v["method"] == "turn/completed" && p["turn"]["id"] == tid {
                        if p["turn"]["status"] != "completed" {
                            return None;
                        }
                        return Some(reply);
                    }
                }
            }
            _ => {
                let session = self.rpc(
                    "session/new",
                    json!({"cwd":self.cwd,"mcpServers":[]}),
                    deadline,
                )?;
                let id = session["sessionId"].as_str()?;
                let plan = session["modes"]["availableModes"]
                    .as_array()?
                    .iter()
                    .find(|m| m["id"] == "plan")?;
                self.rpc(
                    "session/set_mode",
                    json!({"sessionId":id,"modeId":plan["id"]}),
                    deadline,
                )?;
                self.serial += 1;
                self.send(json!({"jsonrpc":"2.0","id":self.serial,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":prompt}]}}))?;
                loop {
                    let v = self.next(end)?;
                    if v.get("id").is_some() {
                        if v.get("method").is_some()
                            || v["id"] != self.serial
                            || v["result"]["stopReason"] != "end_turn"
                        {
                            return None;
                        }
                        return Some(reply);
                    }
                    let p = &v["params"];
                    if p["sessionId"] == id && p["update"]["sessionUpdate"] == "agent_message_chunk"
                    {
                        if first {
                            status("active");
                            first = false;
                        }
                        reply.push_str(p["update"]["content"]["text"].as_str()?);
                    }
                }
            }
        }
    }
}
pub fn try_read(
    bin: &Path,
    agent: &str,
    cwd: &Path,
    prompt: &str,
    timeout: Duration,
    status: &mut dyn FnMut(&str),
) -> Option<Output> {
    if runtime::cancelled() || std::env::var("HALO_WARM").as_deref() == Ok("0") {
        return None;
    }
    static START: Once = Once::new();
    START.call_once(|| {
        runtime::cleanup_on_exit();
        thread::spawn(|| loop {
            thread::sleep(Duration::from_secs(10));
            POOL.lock()
                .unwrap()
                .retain_mut(|s| s.idle.elapsed() < TTL && matches!(s.child.try_wait(), Ok(None)));
        });
    });
    let end = Instant::now() + timeout;
    // Stream-json keeps history. Only reuse it for an identical request in this workspace.
    let cached = {
        let mut pool = POOL.lock().unwrap();
        pool.iter()
            .position(|s| {
                s.agent == agent
                    && s.cwd == cwd
                    && s.idle.elapsed() < TTL
                    && (agent != "claude" || s.affinity == prompt)
            })
            .map(|i| pool.swap_remove(i))
    };
    let mut s = if let Some(s) = cached {
        status("started");
        s
    } else {
        Session::open(bin, agent, cwd, end, status)?
    };
    let text = s.turn(prompt, end, status)?;
    if text.trim().is_empty() || runtime::cancelled() {
        return None;
    }
    s.idle = Instant::now();
    let mut pool = POOL.lock().unwrap();
    if pool.len() < 6 {
        pool.push(s);
    }
    Some(Output {
        code: 0,
        text,
        timed_out: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_check_accepts_branded_codex() {
        assert!(compatible("T3 Code/0.179.0 (Mac OS)"));
        assert!(!compatible("codex-cli/0.55.0"));
        assert!(!compatible("unknown"));
    }
    #[cfg(unix)]
    #[test]
    fn two_turns_per_transport() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let cwd = std::env::temp_dir().join(crate::util::new_id());
        fs::create_dir(&cwd).unwrap();
        let bin = cwd.join("fake");
        fs::write(&bin,r#"#!/bin/sh
read_msg(){ IFS= read -r line || exit 1; }
case "$1" in
-p) while read_msg; do echo '{"type":"result","is_error":false,"result":"yes"}'; done;;
app-server)
 read_msg; echo '{"id":1,"result":{"userAgent":"codex/0.179.0"}}'
 read_msg
 for i in 2 4; do
   read_msg; echo "{\"id\":$i,\"result\":{\"thread\":{\"id\":\"T\"}}}"
   read_msg; echo "{\"id\":$((i+1)),\"result\":{\"turn\":{\"id\":\"U\"}}}"
   echo '{"method":"item/completed","params":{"threadId":"T","turnId":"U","item":{"type":"agentMessage","text":"yes"}}}'
   echo '{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}'
 done;;
acp)
 read_msg; echo '{"id":1,"result":{"protocolVersion":1}}'
 for i in 2 5; do
   read_msg; echo "{\"id\":$i,\"result\":{\"sessionId\":\"S\",\"modes\":{\"availableModes\":[{\"id\":\"plan\"}]}}}"
   read_msg; echo "{\"id\":$((i+1)),\"result\":{}}"
   read_msg; echo '{"method":"session/update","params":{"sessionId":"S","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"yes"}}}}'
   echo "{\"id\":$((i+2)),\"result\":{\"stopReason\":\"end_turn\"}}"
 done;;
esac
"#).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        for agent in crate::agents::AGENTS {
            let end = Instant::now() + Duration::from_secs(4);
            let mut s = Session::open(&bin, agent, &cwd, end, &mut |_| {}).unwrap();
            for _ in 0..2 {
                assert_eq!(s.turn("same", end, &mut |_| {}).as_deref(), Some("yes"));
            }
        }
        fs::remove_dir_all(cwd).unwrap();
    }
}
