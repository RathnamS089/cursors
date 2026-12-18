//! Agent cursors: one colored pointer per agent, drawn by the panel over the code editor
//! window that shows the file the agent is working on right now.
//!
//! Read only, like Watch: the file and the verb come from the same session logs. Nothing is
//! typed or clicked; the panel only draws click-through overlays.
//!
//! Colors: Codex white, Claude orange, Gemini Google's four colors. When another agent touched
//! the same file in the last few minutes, that agent is listed in `with`, and the panel rings
//! the pointer in its color (cross-agent work).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use crate::watch::Session;

/// A pointer shows while its agent's latest file step is this recent (or still open).
const SHOW_MS: u128 = 45 * 1000;
/// Another agent counts as working the same file if it touched it this recently.
const CROSS_MS: u128 = 5 * 60 * 1000;

/// An edit this recent makes the editor jump to it (the panel decides whether it may).
const FRESH_EDIT_MS: u128 = 20 * 1000;
/// Files larger than this are not kept for line tracking.
const MAX_TRACK: u64 = 2 * 1024 * 1024;

/// The 1-based line where `new` first differs from `old` (the line an edit landed on).
pub fn first_diff(old: &str, new: &str) -> usize {
    let (mut a, mut b) = (old.lines(), new.lines());
    let mut n = 1;
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) if x == y => n += 1,
            (None, None) => return 1,
            _ => return n,
        }
    }
}

/// The new-side start line of the last hunk in `git diff -U0` output.
pub fn last_hunk(diff: &str) -> Option<usize> {
    diff.lines()
        .filter(|l| l.starts_with("@@"))
        .filter_map(|l| l.split(" +").nth(1)?.split([',', ' ']).next()?.parse::<usize>().ok())
        .last()
        .map(|n| n.max(1))
}

struct Seen {
    mtime: u128,
    text: String,
    line: usize,
}

fn seen() -> &'static Mutex<HashMap<String, Seen>> {
    static S: OnceLock<Mutex<HashMap<String, Seen>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The line of the latest change to `path`, and the file's change time (ms). Compares with the
/// copy kept from the last look; the first look asks git for the last changed hunk.
fn changed_line(path: &str) -> Option<(usize, u128)> {
    let md = std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_TRACK)?;
    let mtime = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis();
    let mut map = seen().lock().unwrap();
    if let Some(s) = map.get(path) {
        if s.mtime == mtime {
            return Some((s.line, mtime));
        }
    }
    let text = std::fs::read_to_string(path).ok()?;
    let line = match map.get(path) {
        Some(s) => first_diff(&s.text, &text),
        None => {
            let dir = Path::new(path).parent()?;
            let out = std::process::Command::new("git")
                .args(["diff", "-U0", "--no-color", "--"])
                .arg(path)
                .current_dir(dir)
                .stderr(std::process::Stdio::null())
                .output()
                .ok();
            out.and_then(|o| last_hunk(&String::from_utf8_lossy(&o.stdout))).unwrap_or(1)
        }
    };
    if map.len() > 200 {
        map.clear();
    }
    map.insert(path.to_string(), Seen { mtime, text, line });
    Some((line, mtime))
}

/// sRGB colors per agent; Gemini has four, drawn as a sweep.
pub fn colors(agent: &str) -> Vec<&'static str> {
    match agent {
        "codex" => vec!["#FFFFFF"],
        "claude" | "claude-app" => vec!["#E8743B"],
        "gemini" => vec!["#4285F4", "#EA4335", "#FBBC05", "#34A853"],
        _ => vec!["#9E9E9E"],
    }
}

/// The color of the model family an agent runs, mixed into Codex's white: Claude orange,
/// Google's four for Gemini, purple for open-weight models. None for GPT models (Codex's own,
/// so plain white) and when unknown.
pub fn model_colors(model: &str) -> Vec<&'static str> {
    let m = model.to_lowercase();
    let starts = |p: &[&str]| p.iter().any(|x| m.starts_with(x));
    if starts(&["gpt", "o1", "o3", "o4", "o5", "codex", "chatgpt"]) {
        vec![]
    } else if m.contains("claude") || starts(&["opus", "sonnet", "haiku", "fable"]) {
        colors("claude")
    } else if m.contains("gemini") || m.contains("gemma") {
        colors("gemini")
    } else if ["llama", "qwen", "mistral", "deepseek", "oss", "phi", "kimi", "glm"].iter().any(|x| m.contains(x)) {
        vec!["#8E6CEF"]
    } else {
        vec![]
    }
}

/// Codex's pointer is white mixed with its model's color: `["#FFFFFF", <model colors>…]`.
fn agent_colors(agent: &str, model: Option<&str>) -> Vec<&'static str> {
    let mut c = colors(agent);
    if agent == "codex" {
        c.extend(model.map(model_colors).unwrap_or_default());
    }
    c
}

fn name(agent: &str) -> &'static str {
    match agent {
        "codex" => "Codex",
        "claude" | "claude-app" => "Claude",
        "gemini" => "Gemini",
        _ => "Agent",
    }
}

fn abs(cwd: Option<&str>, f: &str) -> String {
    if f.starts_with('/') {
        return f.to_string();
    }
    match cwd {
        Some(c) => format!("{}/{}", c.trim_end_matches('/'), f),
        None => f.to_string(),
    }
}

fn base(p: &str) -> String {
    Path::new(p).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

/// The file an agent is on: its latest edit, a read with a file, or (for a command) its folder.
fn target(s: &Session, now: u128) -> Option<(String, &'static str, bool, u128)> {
    for st in s.steps.iter().rev() {
        let at = st.end.unwrap_or(now).max(st.start);
        let live = st.end.is_none();
        if !live && now.saturating_sub(at) > SHOW_MS {
            return None;
        }
        match st.kind {
            "edit" => {
                if let Some(k) = &st.key {
                    return Some((abs(s.cwd.as_deref(), k), "editing", live, at));
                }
            }
            "tool" if st.label.starts_with("read ") => {
                // Reads keep only the file name in the label; match it to a file the agent edited.
                let b = &st.label[5..];
                if let Some(f) = s.files.iter().find(|f| base(f) == b) {
                    return Some((abs(s.cwd.as_deref(), f), "reading", live, at));
                }
            }
            "command" => {
                if let Some(c) = &s.cwd {
                    return Some((c.clone(), "running in", live, at));
                }
            }
            _ => {}
        }
    }
    None
}

/// Every pointer to draw now. `{ "cursors": [ { agent, name, colors, verb, path, file, folder,
/// live, with: [ { agent, name, colors } ] } ] }`.
pub fn presences(sessions: &[Session], now: u128) -> Value {
    let mut out = Vec::new();
    for s in sessions.iter().filter(|s| s.agent != "claude-app" && !s.idle) {
        let Some((path, verb, live, _)) = target(s, now) else { continue };
        let is_dir = verb == "running in";
        // Others that edited this same file recently: cross-agent work.
        let with: Vec<Value> = sessions
            .iter()
            .filter(|o| o.agent != s.agent && !is_dir)
            .filter(|o| {
                o.steps.iter().any(|st| {
                    st.kind == "edit"
                        && now.saturating_sub(st.end.unwrap_or(now)) < CROSS_MS
                        && st.key.as_deref().map(|k| abs(o.cwd.as_deref(), k) == path).unwrap_or(false)
                })
            })
            .map(|o| json!({ "agent": o.agent, "name": name(&o.agent), "colors": agent_colors(&o.agent, o.model.as_deref()) }))
            .collect();
        let folder = s.cwd.as_deref().map(base).unwrap_or_default();
        // Where the edit landed, and whether it is fresh enough for the editor to jump to it.
        let (line, changed) = if verb == "editing" { changed_line(&path).map(|(l, m)| (Some(l), Some(m))).unwrap_or((None, None)) } else { (None, None) };
        let fresh = changed.map(|m| now.saturating_sub(m) < FRESH_EDIT_MS).unwrap_or(false);
        out.push(json!({
            "agent": s.agent,
            "name": name(&s.agent),
            "colors": agent_colors(&s.agent, s.model.as_deref()),
            "model": if s.agent == "codex" { s.model.clone() } else { None },
            "verb": verb,
            "path": path,
            "file": base(&path),
            "folder": folder,
            "live": live,
            "with": with,
            "line": line,
            "changed_at": if fresh { changed.map(|m| m as u64) } else { None },
        }));
    }
    // What the agents wrote into the repo for the IDE: their points, and changes they agree on.
    out.extend(crate::consensus::pointers(now));
    json!({ "cursors": out })
}

/// Made-up pointers for the offscreen look check; reads no logs.
pub fn fixture() -> Value {
    json!({ "cursors": [
        { "agent": "codex", "name": "Codex", "colors": agent_colors("codex", Some("gpt-6.2-astra")), "model": "gpt-6.2-astra", "verb": "editing", "path": "/work/shop/src/cart.ts",
          "file": "cart.ts", "folder": "shop", "live": true, "with": [] },
        { "agent": "claude", "name": "Claude", "colors": colors("claude"), "verb": "editing", "path": "/work/shop/src/api.ts",
          "file": "api.ts", "folder": "shop", "live": true,
          "with": [ { "agent": "gemini", "name": "Gemini", "colors": colors("gemini") } ] },
        { "agent": "gemini", "name": "Gemini", "colors": colors("gemini"), "verb": "reading", "path": "/work/shop/src/api.ts",
          "file": "api.ts", "folder": "shop", "live": false,
          "with": [ { "agent": "claude", "name": "Claude", "colors": colors("claude") } ] },
    ] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::Step;

    fn sess(agent: &str, steps: Vec<Step>) -> Session {
        let mut s = Session { agent: agent.into(), cwd: Some("/w/app".into()), ..Default::default() };
        for st in &steps {
            if st.kind == "edit" {
                s.files.push(st.key.clone().unwrap());
            }
        }
        s.steps = steps;
        s
    }

    fn edit(start: u128, end: Option<u128>, f: &str) -> Step {
        Step { start, end, kind: "edit", label: format!("edit {f}"), key: Some(f.into()), ..Default::default() }
    }

    #[test]
    fn pointer_per_agent_and_cross_work() {
        let now = 1_000_000;
        let codex = sess("codex", vec![edit(now - 3000, None, "src/a.ts")]);
        let claude = sess("claude", vec![edit(now - 60_000, Some(now - 50_000), "src/a.ts"), edit(now - 2000, Some(now - 1000), "src/b.ts")]);
        let old = sess("gemini", vec![edit(now - 900_000, Some(now - 800_000), "src/a.ts")]);
        let v = presences(&[codex, claude, old], now);
        let c = v["cursors"].as_array().unwrap();
        assert_eq!(c.len(), 2, "gemini's edit is too old to show");
        assert_eq!(c[0]["agent"], "codex");
        assert_eq!(c[0]["path"], "/w/app/src/a.ts");
        assert_eq!(c[0]["live"], true);
        assert_eq!(c[0]["with"][0]["agent"], "claude", "claude edited a.ts a minute ago");
        assert_eq!(c[1]["file"], "b.ts");
        assert_eq!(c[1]["with"].as_array().unwrap().len(), 0);
        assert_eq!(c[1]["colors"][0], "#E8743B");
    }

    #[test]
    fn codex_mixes_white_with_its_model() {
        assert_eq!(agent_colors("codex", Some("gpt-6.2-astra")), vec!["#FFFFFF"], "GPT stays plain white");
        assert_eq!(agent_colors("codex", Some("qwen3-coder")), vec!["#FFFFFF", "#8E6CEF"]);
        assert_eq!(agent_colors("codex", Some("gemini-4-neon")).len(), 5);
        assert_eq!(agent_colors("codex", None), vec!["#FFFFFF"]);
        assert_eq!(agent_colors("claude", Some("gpt-6")), vec!["#E8743B"], "only Codex mixes");
    }

    #[test]
    fn edit_lines() {
        assert_eq!(first_diff("a\nb\nc\n", "a\nB\nc\n"), 2);
        assert_eq!(first_diff("a\nb\n", "a\nb\nc\n"), 3);
        assert_eq!(first_diff("a\n", "a\n"), 1);
        let d = "diff --git a/x b/x\n@@ -3 +3 @@ x\n-a\n+b\n@@ -40,2 +41,5 @@ fn\n+c\n";
        assert_eq!(last_hunk(d), Some(41));
        assert_eq!(last_hunk("@@ -5,2 +0,0 @@\n"), Some(1));
        assert_eq!(last_hunk(""), None);
    }

    #[test]
    fn idle_agents_have_no_pointer() {
        let now = 1_000_000;
        let mut s = sess("codex", vec![edit(now - 3000, Some(now - 2000), "x.rs")]);
        s.idle = true;
        assert_eq!(presences(&[s], now)["cursors"].as_array().unwrap().len(), 0);
    }
}
