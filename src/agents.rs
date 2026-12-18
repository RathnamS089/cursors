//! The three agents. Each is its own CLI, signed in with the person's own account:
//! Claude Code (Claude subscription), Codex (ChatGPT plan), Antigravity `agy` (Google account).

use crate::trace::Tracer;
use crate::util::{agent_env, run, run_lines, sub_dir, Output};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub const AGENTS: [&str; 3] = ["claude", "codex", "gemini"];

pub const DEFAULT_GEMINI_MODELS: [&str; 5] = [
    "gemini-4-neon-medium",
    "gemini-4-neon-high",
    "gemini-4-neon-low",
    "gemini-4-hydrogen-low",
    "gemini-3.8-flash-medium",
];

pub fn label(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        _ => "Agent",
    }
}

fn cli(agent: &str) -> &'static str {
    match agent {
        "claude" => "claude",
        "codex" => "codex",
        _ => "agy",
    }
}

/// Who reviews whose fix: each agent is checked by a different one.
pub fn reviewer_for(agent: &str, ready: &[String]) -> Option<String> {
    let order: &[&str] = match agent {
        "claude" => &["codex", "gemini"],
        "codex" => &["gemini", "claude"],
        _ => &["claude", "codex"],
    };
    order.iter().find(|a| ready.iter().any(|r| r == *a)).map(|s| s.to_string())
}

/// What an agent may do in one run.
#[derive(Clone, Copy, PartialEq)]
pub enum Access {
    /// Edit files in its own worktree.
    Edit,
    /// Read only: talk mode and reviews.
    Read,
}

/// Composer options for one run: web tools for the web scopes, higher effort for Deep,
/// and extra folders (attachments) the agent may read.
#[derive(Clone, Default)]
pub struct RunOpts {
    pub web: bool,
    pub deep: bool,
    /// Brief mode: each agent's quicker setting (Claude Haiku, Codex low effort, Gemini Flash).
    pub fast: bool,
    pub dirs: Vec<String>,
    /// Attached images, given to Codex with -i (the others read them from `dirs`).
    pub images: Vec<String>,
}

/// "ready", "signin" or "missing".
pub fn sign_in_state(agent: &str) -> &'static str {
    let mut which = Command::new("/usr/bin/which");
    which.arg(cli(agent));
    agent_env(&mut which);
    if !which.output().map(|o| o.status.success()).unwrap_or(false) {
        return "missing";
    }
    let (args, ok): (&[&str], &str) = match agent {
        "claude" => (&["auth", "status"], "\"loggedIn\": true"),
        "codex" => (&["login", "status"], "Logged in"),
        _ => return "ready", // agy has no status command; it was checked with a test prompt
    };
    let mut c = Command::new(cli(agent));
    c.args(args);
    agent_env(&mut c);
    let out = run(c, Duration::from_secs(20), None);
    if out.text.contains(ok) || out.text.replace(' ', "").contains(&ok.replace(' ', "")) {
        "ready"
    } else {
        "signin"
    }
}

/// The Terminal command that signs an agent in through its browser login (no API key).
pub fn login_command(agent: &str) -> &'static str {
    match agent {
        "claude" => "env -u ANTHROPIC_API_KEY claude auth login",
        "codex" => "codex login",
        _ => "agy login",
    }
}

/// Run one agent headlessly in `cwd` with `prompt`. A screenshot goes in as an image (Codex)
/// or as a readable folder (Claude, Gemini), and the prompt names its path.
/// Every CLI prints JSON events; with `trace` = (job, span) they become child spans of that span.
pub fn run_agent(agent: &str, access: Access, cwd: &Path, prompt: &str, image: Option<&Path>, gemini_model: &str, log_name: &str, trace: Option<(&str, &str)>, opts: &RunOpts) -> Output {
    // Deep on Gemini: the high-effort variant of the same model family.
    let deep_model;
    let gemini_model = if opts.deep && gemini_model.starts_with("gemini-4-neon-") {
        deep_model = "gemini-4-neon-high".to_string();
        deep_model.as_str()
    } else {
        gemini_model
    };
    let mut dirs: Vec<String> = image.and_then(|i| i.parent()).map(|p| p.to_string_lossy().to_string()).into_iter().collect();
    for d in &opts.dirs {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    let log = sub_dir("runs").join(format!("{log_name}.log"));
    let reply_file = sub_dir("runs").join(format!("{log_name}.reply"));
    let mut c = Command::new(cli(agent));
    c.current_dir(cwd);
    agent_env(&mut c);
    match agent {
        "claude" => {
            c.args(["-p", prompt, "--output-format", "stream-json", "--verbose"]);
            let mut allowed: Vec<&str> = if access == Access::Edit {
                c.args(["--permission-mode", "acceptEdits"]);
                vec!["Read", "Edit", "Write", "Glob", "Grep", "Bash(git status:*)", "Bash(git diff:*)", "Bash(ls:*)", "Bash(npm test:*)", "Bash(npm run:*)"]
            } else {
                vec!["Read", "Glob", "Grep"]
            };
            if opts.web {
                allowed.extend(["WebSearch", "WebFetch"]);
            }
            c.arg("--allowedTools").args(&allowed);
            if access == Access::Read {
                c.args(["--disallowedTools", "Edit", "Write", "Bash"]);
            }
            if opts.deep {
                c.args(["--effort", "high"]);
            }
            if opts.fast {
                c.args(["--model", "haiku"]);
            }
            for d in &dirs {
                c.args(["--add-dir", d]);
            }
        }
        "codex" => {
            c.args(["exec", "--json", "--skip-git-repo-check", "-s", if access == Access::Edit { "workspace-write" } else { "read-only" }]);
            c.arg("-C").arg(cwd);
            if opts.deep {
                c.args(["-c", "model_reasoning_effort=\"high\""]);
            } else if opts.fast {
                c.args(["-c", "model_reasoning_effort=\"low\""]);
            }
            if let Some(i) = image {
                c.arg("-i").arg(i);
            }
            for i in &opts.images {
                c.arg("-i").arg(i);
            }
            c.arg("-o").arg(&reply_file).arg(prompt);
        }
        _ => {
            let gemini_model = if opts.fast { "gemini-3.8-flash-medium" } else { gemini_model };
            c.args(["-p", prompt, "--output-format", "stream-json", "--model", gemini_model, "--mode", if access == Access::Edit { "accept-edits" } else { "plan" }]);
            c.args(["--settings", r#"{"permissions":{"allow":["command(git status)","command(git diff)","command(ls)","command(cat)","command(grep)"]}}"#]);
            for d in &dirs {
                c.args(["--add-dir", d]);
            }
        }
    }
    let _ = std::fs::remove_file(&reply_file);
    let (job, parent) = trace.unwrap_or(("", ""));
    let mut tracer = Tracer::new(job, parent, agent);
    let mut out = run_lines(c, Duration::from_secs(20 * 60), Some(&log), &mut |l| tracer.line(l));
    tracer.finish_with(out.code == 0 && !out.timed_out);
    if let Some(r) = tracer.reply.take() {
        out.text = r;
    } else {
        // No final answer in the event stream: keep what is not a JSON event (errors, notes).
        out.text = out.text.lines().filter(|l| !l.trim_start().starts_with('{')).collect::<Vec<_>>().join("\n");
    }
    if let Ok(reply) = std::fs::read_to_string(&reply_file) {
        if !reply.trim().is_empty() {
            out.text = reply;
        }
    }
    if out.timed_out {
        out.text = format!("Stopped after 20 minutes.\n{}", out.text);
    }
    out
}
