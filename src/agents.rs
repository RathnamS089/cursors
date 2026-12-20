//! The three agents. Each is its own CLI, signed in with the person's own account:
//! Claude Code (Claude subscription), Codex (ChatGPT plan), Antigravity `agy` (Google account).

use crate::trace::Tracer;
use crate::util::{agent_env, find_on_path, run, sub_dir, Output};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const AGENTS: [&str; 3] = ["claude", "codex", "gemini"];

pub const DEFAULT_GEMINI_MODELS: [&str; 5] = [
    "gemini-4-neon-medium",
    "gemini-4-neon-high",
    "gemini-4-neon-low",
    "gemini-4-hydrogen-low",
    "gemini-4-carbon-low",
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
    /// Brief mode: each agent's quicker setting (Claude Haiku, Codex low effort, Gemini Hydrogen Low).
    pub fast: bool,
    pub dirs: Vec<String>,
    /// Attached images, given to Codex with -i (the others read them from `dirs`).
    pub images: Vec<String>,
    /// Optional per-run timeout in seconds (defaults to 20 minutes).
    pub timeout_secs: Option<u64>,
}

fn cli_path(agent: &str) -> Option<PathBuf> {
    find_on_path(cli(agent))
}

/// "ready", "signin" or "missing". Requires OAuth sign-in (never accepts API key auth).
pub fn sign_in_state(agent: &str) -> &'static str {
    let Some(bin) = cli_path(agent) else {
        return "missing";
    };
    let (args, ok): (&[&str], &str) = match agent {
        "claude" => (&["auth", "status"], "\"loggedIn\": true"),
        "codex" => (&["login", "status"], "Logged in"),
        _ => return "ready", // agy has no status command; it uses Google OAuth
    };
    let mut c = Command::new(bin);
    c.args(args);
    agent_env(&mut c);
    let out = run(c, Duration::from_secs(20), None);
    let compact = out.text.replace(' ', "");
    if agent == "claude" && compact.contains("\"authMethod\":\"api_key\"") {
        return "signin";
    }
    if out.text.contains(ok) || compact.contains(&ok.replace(' ', "")) {
        "ready"
    } else {
        "signin"
    }
}

/// The Terminal command that signs an agent in through its own browser OAuth login (no API key).
pub fn login_command(agent: &str) -> &'static str {
    #[cfg(windows)]
    {
        match agent {
            "claude" => "claude auth login",
            "codex" => "codex login",
            _ => "agy login",
        }
    }
    #[cfg(not(windows))]
    {
        match agent {
            "claude" => "env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_BASE_URL claude auth login",
            "codex" => "codex login",
            _ => "agy login",
        }
    }
}

fn live_status(agent: &str, line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let fname = |p: &str| {
        Path::new(p)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| p.to_string())
    };
    match agent {
        "claude" => match v["type"].as_str()? {
            "system" => Some("analyzing…".into()),
            "assistant" => {
                for c in v["message"]["content"].as_array()? {
                    match c["type"].as_str() {
                        Some("tool_use") => {
                            let name = c["name"].as_str().unwrap_or("tool");
                            return Some(match name {
                                "Read" => match c["input"]["file_path"].as_str() {
                                    Some(p) => format!("reading {}", fname(p)),
                                    None => "reading…".into(),
                                },
                                "Edit" | "MultiEdit" => match c["input"]["file_path"].as_str() {
                                    Some(p) => format!("editing {}", fname(p)),
                                    None => "editing…".into(),
                                },
                                "Write" => match c["input"]["file_path"].as_str() {
                                    Some(p) => format!("writing {}", fname(p)),
                                    None => "writing…".into(),
                                },
                                "Grep" | "Glob" => "searching…".into(),
                                _ => format!("{}…", name.to_lowercase()),
                            });
                        }
                        Some("thinking") => return Some("thinking…".into()),
                        Some("text") => return Some("drafting…".into()),
                        _ => {}
                    }
                }
                None
            }
            "user" => Some("weighing…".into()),
            _ => None,
        },
        "codex" => {
            let item = &v["item"];
            match (v["type"].as_str(), item["type"].as_str()) {
                (Some("thread.started"), _) | (Some("turn.started"), _) => Some("analyzing…".into()),
                (Some("item.started"), Some("command_execution")) => {
                    let cmd = item["command"].as_str().unwrap_or("").to_lowercase();
                    if cmd.contains("rg ") || cmd.contains("grep") || cmd.contains("find ") {
                        Some("searching…".into())
                    } else if cmd.contains("cat ") || cmd.contains("sed ") || cmd.contains("head ") || cmd.contains("tail ") || cmd.contains("nl ") {
                        Some("reading…".into())
                    } else if cmd.contains("cargo ") || cmd.contains("npm ") || cmd.contains("pytest") {
                        Some("testing…".into())
                    } else {
                        Some("inspecting…".into())
                    }
                }
                (Some("item.started"), Some("file_change")) => {
                    let f = item["changes"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|c| c["path"].as_str())
                        .map(fname);
                    Some(match f {
                        Some(name) => format!("editing {name}"),
                        None => "editing…".into(),
                    })
                }
                (Some("item.completed"), Some("file_change")) => {
                    let f = item["changes"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|c| c["path"].as_str())
                        .map(fname);
                    Some(match f {
                        Some(name) => format!("patched {name}"),
                        None => "patched…".into(),
                    })
                }
                (Some("item.started"), Some("reasoning")) => Some("reasoning…".into()),
                (Some("item.started"), Some("agent_message")) => Some("drafting…".into()),
                _ => None,
            }
        }
        _ => match v["event"].as_str()? {
            "step_update" => {
                let st = &v["step_update"];
                match st["step_type"].as_str() {
                    Some("tool") if st["state"].as_str() == Some("ACTIVE") => {
                        let name = st["tool_name"].as_str().unwrap_or("");
                        let p = &st["tool_info"]["parameters"];
                        let fp = p["TargetFile"].as_str().or(p["Path"].as_str()).or(p["AbsolutePath"].as_str());
                        if matches!(name, "read_file" | "view_file") {
                            return Some(match fp {
                                Some(f) => format!("reading {}", fname(f)),
                                None => "reading…".into(),
                            });
                        }
                        if matches!(name, "edit_file" | "replace_file_content" | "multi_replace_file_content") {
                            return Some(match fp {
                                Some(f) => format!("editing {}", fname(f)),
                                None => "editing…".into(),
                            });
                        }
                        if name == "write_file" || name == "write_to_file" {
                            return Some(match fp {
                                Some(f) => format!("writing {}", fname(f)),
                                None => "writing…".into(),
                            });
                        }
                        if matches!(name, "grep_search" | "find_by_name" | "list_dir") {
                            return Some("searching…".into());
                        }
                        Some("inspecting…".into())
                    }
                    Some("agent_response") => Some("drafting…".into()),
                    _ => None,
                }
            }
            _ => None,
        },
    }
}

/// Build the Codex `exec` CLI arguments:
/// - `--ephemeral`: skips disk session persistence overhead
/// - `--ignore-user-config` + `--ignore-rules`: skips user MCP servers, hooks, and execpolicy startup
///   while preserving OAuth auth from `CODEX_HOME`
/// - `-c approval_policy="never"`: prevents non-interactive approval rejections inside isolated worktrees
///   (sandboxed strictly by `-s workspace-write` or `-s read-only`)
pub(crate) fn codex_args(
    access: Access,
    cwd: &Path,
    reply_file: &Path,
    prompt: &str,
    image: Option<&Path>,
    opts: &RunOpts,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "exec".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--ignore-user-config".into(),
        "--ignore-rules".into(),
        "--skip-git-repo-check".into(),
        "-s".into(),
        if access == Access::Edit { "workspace-write" } else { "read-only" }.into(),
        "-c".into(),
        "approval_policy=\"never\"".into(),
        "-C".into(),
        cwd.to_string_lossy().into_owned(),
    ];
    if let Ok(model) = std::env::var("HALO_CODEX_MODEL") {
        let m = model.trim();
        if !m.is_empty() {
            args.push("-m".into());
            args.push(m.to_string());
        }
    }
    if opts.deep {
        args.push("-c".into());
        args.push("model_reasoning_effort=\"high\"".into());
    } else if opts.fast {
        args.push("-c".into());
        args.push("model_reasoning_effort=\"low\"".into());
    }
    if let Some(i) = image {
        args.push("-i".into());
        args.push(i.to_string_lossy().into_owned());
    }
    for i in &opts.images {
        args.push("-i".into());
        args.push(i.clone());
    }
    args.push("-o".into());
    args.push(reply_file.to_string_lossy().into_owned());
    args.push(prompt.to_string());
    args
}

/// Run one agent headlessly in `cwd` with `prompt`. A screenshot goes in as an image (Codex)
/// or as a readable folder (Claude, Gemini), and the prompt names its path.
/// Every CLI prints JSON events; with `trace` = (job, span) they become child spans of that span.
pub fn run_agent(agent: &str, access: Access, cwd: &Path, prompt: &str, image: Option<&Path>, gemini_model: &str, log_name: &str, trace: Option<(&str, &str)>, opts: &RunOpts) -> Output {
    run_agent_stream(agent, access, cwd, prompt, image, gemini_model, log_name, trace, opts, &mut |_| {})
}

/// Like `run_agent`, calling `on_status` with short human-readable progress strings as JSON events arrive.
pub fn run_agent_stream(
    agent: &str,
    access: Access,
    cwd: &Path,
    prompt: &str,
    image: Option<&Path>,
    gemini_model: &str,
    log_name: &str,
    trace: Option<(&str, &str)>,
    opts: &RunOpts,
    on_status: &mut dyn FnMut(&str),
) -> Output {
    // Deep on Gemini: the high-effort variant of the same model family.
    let deep_model;
    let gemini_model = if opts.deep && gemini_model.starts_with("gemini-4-neon-") {
        deep_model = "gemini-4-neon-high".to_string();
        deep_model.as_str()
    } else {
        gemini_model
    };
    let mut dirs: Vec<String> = image
        .and_then(|i| i.parent())
        .map(|p| p.to_string_lossy().to_string())
        .into_iter()
        .collect();
    for d in &opts.dirs {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    let log = sub_dir("runs").join(format!("{log_name}.log"));
    let reply_file = sub_dir("runs").join(format!("{log_name}.reply"));
    let bin = cli_path(agent).unwrap_or_else(|| PathBuf::from(cli(agent)));
    let started = std::time::Instant::now();
    let budget = Duration::from_secs(opts.timeout_secs.unwrap_or(20 * 60));
    if access == Access::Read && opts.fast && !opts.web && dirs.is_empty() && image.is_none() && trace.is_none()
    {
        if let Some(out) = crate::warm::try_read(&bin, agent, cwd, prompt, budget, on_status) {
            return out;
        }
        if crate::runtime::cancelled() || started.elapsed() >= budget {
            return Output {
                code: -1,
                text: "cancelled or timed out".into(),
                timed_out: true,
            };
        }
        on_status("fallback");
    }
    let mut c = Command::new(bin);
    c.current_dir(cwd);
    agent_env(&mut c);
    match agent {
        "claude" => {
            c.args([
                "-p",
                prompt,
                "--output-format",
                "stream-json",
                "--verbose",
                "--setting-sources",
                "",
            ]);
            let mut allowed: Vec<&str> = if access == Access::Edit {
                c.args(["--permission-mode", "acceptEdits"]);
                if opts.fast {
                    vec!["Read", "Edit", "Write", "Glob", "Grep"]
                } else {
                    vec![
                        "Read",
                        "Edit",
                        "Write",
                        "Glob",
                        "Grep",
                        "Bash(git status:*)",
                        "Bash(git diff:*)",
                        "Bash(ls:*)",
                        "Bash(npm test:*)",
                        "Bash(npm run:*)",
                    ]
                }
            } else {
                c.args(["--permission-mode", "plan"]);
                vec!["Read", "Glob", "Grep"]
            };
            if opts.web {
                allowed.extend(["WebSearch", "WebFetch"]);
            }
            c.arg("--allowedTools").args(&allowed);
            if access == Access::Read {
                c.args(["--disallowedTools", "Edit", "Write", "Bash"]);
            } else if opts.fast {
                c.args(["--disallowedTools", "Bash"]);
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
            c.args(codex_args(access, cwd, &reply_file, prompt, image, opts));
        }
        _ => {
            let gemini_model = if opts.fast {
                "gemini-4-hydrogen-low"
            } else {
                gemini_model
            };
            c.args([
                "-p",
                prompt,
                "--output-format",
                "stream-json",
                "--model",
                gemini_model,
                "--mode",
                if access == Access::Edit {
                    "accept-edits"
                } else {
                    "plan"
                },
            ]);
            if opts.fast {
                c.args(["--effort", "low"]);
            }
            c.args(["--settings", r#"{"permissions":{"allow":["command(git status)","command(git diff)","command(ls)","command(cat)","command(grep)","command(rg)","command(find)","command(wc)","command(head)","command(tail)"]}}"#]);
            for d in &dirs {
                c.args(["--add-dir", d]);
            }
        }
    }
    let _ = std::fs::remove_file(&reply_file);
    let (job, parent) = trace.unwrap_or(("", ""));
    let mut tracer = Tracer::new(job, parent, agent);
    let timeout = budget.saturating_sub(started.elapsed());
    let mut last_status = "starting…".to_string();
    on_status(&last_status);
    let mut first = true;
    let mut out = crate::util::run_observed(c, timeout, Some(&log), &mut |line| {
        let Some(l) = line else {
            on_status("started");
            return;
        };
        if first {
            on_status("active");
            first = false;
        }
        tracer.line(l);
        if let Some(st) = live_status(agent, l) {
            if st != last_status {
                last_status = st.clone();
                on_status(&st);
            }
        }
    });
    tracer.finish_with(out.code == 0 && !out.timed_out);
    if let Some(r) = tracer.reply.take() {
        out.text = r;
    } else {
        // No final answer in the event stream: keep what is not a JSON event (errors, notes).
        if serde_json::from_str::<serde_json::Value>(&out.text)
            .ok()
            .is_none_or(|v| v.get("intent").is_none())
        {
            out.text = out
                .text
                .lines()
                .filter(|l| !l.trim_start().starts_with('{'))
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    if let Ok(reply) = std::fs::read_to_string(&reply_file) {
        if !reply.trim().is_empty() {
            out.text = reply;
        }
    }
    if out.timed_out {
        out.text = format!("Stopped after {}s.\n{}", timeout.as_secs(), out.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_fast_args_disable_approvals_and_slow_user_config() {
        let opts = RunOpts { fast: true, ..Default::default() };
        let args = codex_args(
            Access::Edit,
            Path::new("/tmp/wt"),
            Path::new("/tmp/out.reply"),
            "fix bug",
            None,
            &opts,
        );
        assert!(args.contains(&"--ephemeral".to_string()));
        assert!(args.contains(&"--ignore-user-config".to_string()));
        assert!(args.contains(&"--ignore-rules".to_string()));
        assert!(args.contains(&"approval_policy=\"never\"".to_string()));
        assert!(args.contains(&"model_reasoning_effort=\"low\"".to_string()));
        assert!(args.contains(&"workspace-write".to_string()));
        assert_eq!(args.last().map(|s| s.as_str()), Some("fix bug"));
    }

    #[test]
    fn codex_read_mode_uses_readonly_sandbox() {
        let opts = RunOpts { fast: true, ..Default::default() };
        let args = codex_args(
            Access::Read,
            Path::new("/tmp/wt"),
            Path::new("/tmp/out.reply"),
            "vote",
            None,
            &opts,
        );
        assert!(args.contains(&"read-only".to_string()));
        assert!(args.contains(&"approval_policy=\"never\"".to_string()));
    }
}
