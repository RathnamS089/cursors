//! The three agents. Each is its own CLI, signed in with the person's own account:
//! Claude Code (Claude subscription), Codex (ChatGPT plan), Antigravity `agy` (Google account).

use crate::harness::{WarmError, WarmPool, WarmTurnReq};
use crate::trace::Tracer;
use crate::util::{agent_env, find_on_path, run, run_lines_cancellable, sub_dir, CancelToken, Output};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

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
#[derive(Clone, Copy, PartialEq, Debug)]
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
    /// Zero-tool single-turn fast path (Lane 0 choice votes & Lane 1 in-memory structured patches).
    /// Strips tool schemas (`--tools ""` on Claude, disables shell/exec on Codex) and enables warm pool reuse.
    pub no_tools: bool,
    /// Optional affinity key (e.g. swarm `job_id`) so Round 2 reuses Round 1's warm Claude session.
    pub session_key: Option<String>,
    /// Optional JSON schema for structured CLI output (`--json-schema` on Claude & agy).
    pub json_schema: Option<String>,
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

/// Candidate Codex features to disable in Halo runs when supported by the installed Codex version.
/// (An unknown `--disable` feature name makes Codex refuse to start, so we probe `codex features list` once.)
const CODEX_DISABLE_COMMON: &[&str] = &[
    "apps",
    "plugins",
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "in_app_browser",
    "computer_use",
    "image_generation",
    "view_image",
    "multi_agent",
    "hooks",
    "goals",
    "sleep_tool",
    "tool_suggest",
    "skill_mcp_dependency_install",
    "pets",
    "pets_creation",
    "external_agent_memory_import",
];

const CODEX_DISABLE_NO_TOOLS: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "unified_exec_tty",
];

/// Probe supported feature flags from `codex features list` once per process.
fn codex_supported_features() -> &'static HashSet<String> {
    static FEATS: OnceLock<HashSet<String>> = OnceLock::new();
    FEATS.get_or_init(|| {
        let mut set = HashSet::new();
        let Some(bin) = cli_path("codex") else {
            return set;
        };
        let mut c = Command::new(bin);
        c.args(["features", "list"]);
        agent_env(&mut c);
        let out = run(c, Duration::from_secs(5), None);
        if out.code == 0 {
            for line in out.text.lines() {
                if let Some(name) = line.split_whitespace().next() {
                    if !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                        set.insert(name.to_string());
                    }
                }
            }
        }
        set
    })
}

/// Filter `CODEX_DISABLE_*` against the locally installed Codex feature catalog.
pub(crate) fn codex_disabled_features(no_tools: bool) -> Vec<String> {
    let supported = codex_supported_features();
    codex_disabled_features_for(supported, no_tools)
}

fn codex_disabled_features_for(supported: &HashSet<String>, no_tools: bool) -> Vec<String> {
    let mut out = Vec::new();
    for f in CODEX_DISABLE_COMMON {
        if supported.contains(*f) {
            out.push((*f).to_string());
        }
    }
    if no_tools {
        for f in CODEX_DISABLE_NO_TOOLS {
            if supported.contains(*f) {
                out.push((*f).to_string());
            }
        }
    }
    out
}

/// Build the tightened Claude CLI arguments (verified against Claude Code 2.1.x).
/// Never passes `--bare` because `--bare` disables OAuth/keychain authentication.
pub(crate) fn claude_args(
    access: Access,
    prompt: &str,
    dirs: &[String],
    opts: &RunOpts,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        prompt.into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--setting-sources".into(),
        String::new(),
        "--strict-mcp-config".into(),
        "--disable-slash-commands".into(),
        "--no-session-persistence".into(),
        "--no-chrome".into(),
    ];

    if opts.no_tools {
        args.extend(["--permission-mode".into(), "plan".into(), "--tools".into(), String::new()]);
    } else if access == Access::Edit {
        args.extend(["--permission-mode".into(), "acceptEdits".into()]);
        let mut allowed: Vec<&str> = if opts.fast {
            args.extend(["--tools".into(), "Read,Edit,Write,Glob,Grep".into()]);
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
        };
        if opts.web {
            allowed.extend(["WebSearch", "WebFetch"]);
        }
        args.push("--allowedTools".into());
        args.extend(allowed.into_iter().map(String::from));
        if opts.fast {
            args.extend(["--disallowedTools".into(), "Bash".into()]);
        }
    } else {
        args.extend(["--permission-mode".into(), "plan".into()]);
        let mut allowed = vec!["Read", "Glob", "Grep"];
        if opts.web {
            allowed.extend(["WebSearch", "WebFetch"]);
        }
        args.extend(["--tools".into(), allowed.join(",")]);
        args.push("--allowedTools".into());
        args.extend(allowed.into_iter().map(String::from));
        args.extend(["--disallowedTools".into(), "Edit".into(), "Write".into(), "Bash".into()]);
    }

    if opts.deep {
        args.extend(["--effort".into(), "high".into()]);
    } else if opts.fast {
        args.extend(["--effort".into(), "low".into()]);
    }

    if let Ok(model) = std::env::var("HALO_CLAUDE_MODEL") {
        let m = model.trim();
        if !m.is_empty() {
            args.extend(["--model".into(), m.to_string()]);
        } else if opts.fast {
            args.extend(["--model".into(), "haiku".into()]);
        }
    } else if opts.fast {
        args.extend(["--model".into(), "haiku".into()]);
    }

    if let Some(ref schema) = opts.json_schema {
        if !schema.trim().is_empty() {
            args.extend(["--json-schema".into(), schema.clone()]);
        }
    }

    for d in dirs {
        args.extend(["--add-dir".into(), d.clone()]);
    }
    args
}

/// Build the Codex `exec` CLI arguments:
/// - `--ephemeral`: skips disk session persistence overhead
/// - `--ignore-user-config` + `--ignore-rules`: skips user MCP servers, hooks, and execpolicy startup
///   while preserving OAuth auth from `CODEX_HOME`
/// - `--no-subagents` + verified `--disable <feature>` flags: trims unneeded tool/plugin schemas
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
    let no_tools = opts.no_tools || access == Access::Read;
    let mut args: Vec<String> = vec![
        "exec".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--ignore-user-config".into(),
        "--ignore-rules".into(),
        "--skip-git-repo-check".into(),
        "--no-subagents".into(),
        "-s".into(),
        if access == Access::Edit && !opts.no_tools { "workspace-write" } else { "read-only" }.into(),
        "-c".into(),
        "approval_policy=\"never\"".into(),
        "-C".into(),
        cwd.to_string_lossy().into_owned(),
    ];
    if !opts.web {
        args.extend(["-c".into(), "web_search=\"disabled\"".into()]);
    }
    for feat in codex_disabled_features(no_tools) {
        args.extend(["--disable".into(), feat]);
    }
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

/// Build the tightened `agy` (Gemini) CLI arguments.
pub(crate) fn agy_args(
    access: Access,
    prompt: &str,
    gemini_model: &str,
    dirs: &[String],
    opts: &RunOpts,
) -> Vec<String> {
    let effective_model = if opts.fast {
        "gemini-4-hydrogen-low"
    } else {
        gemini_model
    };
    let mode = if access == Access::Edit && !opts.no_tools {
        "accept-edits"
    } else {
        "plan"
    };
    let mut args: Vec<String> = vec![
        "-p".into(),
        prompt.into(),
        "--output-format".into(),
        "stream-json".into(),
        "--disable-slash-commands".into(),
        "--model".into(),
        effective_model.into(),
        "--mode".into(),
        mode.into(),
    ];
    if opts.fast {
        args.extend(["--effort".into(), "low".into()]);
    }
    if let Some(ref schema) = opts.json_schema {
        if !schema.trim().is_empty() {
            args.extend(["--json-schema".into(), schema.clone()]);
        }
    }
    if !opts.no_tools {
        args.extend([
            "--settings".into(),
            r#"{"permissions":{"allow":["command(git status)","command(git diff)","command(ls)","command(cat)","command(grep)","command(rg)","command(find)","command(wc)","command(head)","command(tail)"]}}"#.into(),
        ]);
    }
    for d in dirs {
        args.extend(["--add-dir".into(), d.clone()]);
    }
    args
}

/// Run one agent headlessly in `cwd` with `prompt`. A screenshot goes in as an image (Codex)
/// or as a readable folder (Claude, Gemini), and the prompt names its path.
/// Every CLI prints JSON events; with `trace` = (job, span) they become child spans of that span.
pub fn run_agent(agent: &str, access: Access, cwd: &Path, prompt: &str, image: Option<&Path>, gemini_model: &str, log_name: &str, trace: Option<(&str, &str)>, opts: &RunOpts) -> Output {
    run_agent_stream(agent, access, cwd, prompt, image, gemini_model, log_name, trace, opts, &mut |_| {})
}

/// Like `run_agent`, calling `on_status` with short human-readable progress strings as JSON events arrive.
pub fn run_agent_stream(agent: &str, access: Access, cwd: &Path, prompt: &str, image: Option<&Path>, gemini_model: &str, log_name: &str, trace: Option<(&str, &str)>, opts: &RunOpts, on_status: &mut dyn FnMut(&str)) -> Output {
    run_agent_stream_cancellable(agent, access, cwd, prompt, image, gemini_model, log_name, trace, opts, None, on_status)
}

/// Like `run_agent_stream`, with warm persistent session reuse (falling back cleanly to cold CLI)
/// and immediate subprocess cancellation via `cancel` (zero orphaned child processes).
pub fn run_agent_stream_cancellable(
    agent: &str,
    access: Access,
    cwd: &Path,
    prompt: &str,
    image: Option<&Path>,
    gemini_model: &str,
    log_name: &str,
    trace: Option<(&str, &str)>,
    opts: &RunOpts,
    cancel: Option<&CancelToken>,
    on_status: &mut dyn FnMut(&str),
) -> Output {
    if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
        return Output { code: -1, text: "cancelled".into(), timed_out: false, cancelled: true };
    }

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

    let timeout = Duration::from_secs(opts.timeout_secs.unwrap_or(20 * 60));
    let started = Instant::now();

    // Fast path: use the persistent warm session pool for no-tool / read-only single-turn prompts
    // (Lane 0 votes & Lane 1 structured single-file patches), falling back cleanly to CLI on error.
    let warm_eligible = WarmPool::enabled()
        && opts.no_tools
        && image.is_none()
        && opts.images.is_empty()
        && dirs.is_empty()
        && opts.json_schema.is_none();

    if warm_eligible {
        let model = match agent {
            "claude" => std::env::var("HALO_CLAUDE_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| if opts.fast { "haiku".into() } else { String::new() }),
            "codex" => std::env::var("HALO_CODEX_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default(),
            _ => if opts.fast { "gemini-4-hydrogen-low".into() } else { gemini_model.to_string() },
        };
        let effort = if opts.deep {
            "high"
        } else if opts.fast {
            "low"
        } else {
            ""
        };
        let req = WarmTurnReq {
            agent: agent.to_string(),
            access,
            cwd: cwd.to_path_buf(),
            prompt: prompt.to_string(),
            model,
            effort: effort.to_string(),
            no_tools: opts.no_tools,
            timeout,
            session_key: opts.session_key.clone(),
        };
        let local_cancel = cancel.cloned().unwrap_or_default();
        match WarmPool::global().run_turn(&req, &local_cancel, on_status) {
            Ok(res) if !res.text.trim().is_empty() => {
                let log = sub_dir("runs").join(format!("{log_name}.log"));
                let _ = std::fs::write(
                    &log,
                    format!("[warm transport={} reused={} elapsed_ms={}]\n{}", res.transport, res.reused_session, res.elapsed_ms, res.text),
                );
                return Output { code: 0, text: res.text, timed_out: false, cancelled: false };
            }
            Err(WarmError::Cancelled) => {
                return Output { code: -1, text: "cancelled".into(), timed_out: false, cancelled: true };
            }
            Err(WarmError::AuthRequired(msg)) => {
                return Output { code: -1, text: format!("Authentication required: {msg}"), timed_out: false, cancelled: false };
            }
            Ok(_) | Err(WarmError::Unavailable(_)) | Err(WarmError::Protocol(_)) | Err(WarmError::Timeout) => {
                // Seamless fallback to tightened CLI invocation with remaining timeout budget.
            }
        }
    }

    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() || cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
        let cancelled = cancel.map(|c| c.is_cancelled()).unwrap_or(false);
        return Output {
            code: -1,
            text: if cancelled { "cancelled".into() } else { format!("Stopped after {}s.", timeout.as_secs()) },
            timed_out: !cancelled,
            cancelled,
        };
    }

    let log = sub_dir("runs").join(format!("{log_name}.log"));
    let reply_file = sub_dir("runs").join(format!("{log_name}.reply"));
    let bin = cli_path(agent).unwrap_or_else(|| PathBuf::from(cli(agent)));
    let mut c = Command::new(bin);
    c.current_dir(cwd);
    agent_env(&mut c);
    match agent {
        "claude" => {
            c.args(claude_args(access, prompt, &dirs, opts));
        }
        "codex" => {
            c.args(codex_args(access, cwd, &reply_file, prompt, image, opts));
        }
        _ => {
            c.args(agy_args(access, prompt, gemini_model, &dirs, opts));
        }
    }
    let _ = std::fs::remove_file(&reply_file);
    let (job, parent) = trace.unwrap_or(("", ""));
    let mut tracer = Tracer::new(job, parent, agent);
    let mut last_status = "starting…".to_string();
    on_status(&last_status);
    let mut out = run_lines_cancellable(c, remaining, Some(&log), cancel, &mut |l| {
        tracer.line(l);
        if let Some(st) = live_status(agent, l) {
            if st != last_status {
                last_status = st.clone();
                on_status(&st);
            }
        }
    });
    tracer.finish_with(out.code == 0 && !out.timed_out && !out.cancelled);
    if out.cancelled {
        out.text = "cancelled".into();
        return out;
    }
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
        assert!(args.contains(&"--no-subagents".to_string()));
        assert!(args.contains(&"approval_policy=\"never\"".to_string()));
        assert!(args.contains(&"model_reasoning_effort=\"low\"".to_string()));
        assert!(args.contains(&"web_search=\"disabled\"".to_string()));
        assert!(args.contains(&"workspace-write".to_string()));
        assert_eq!(args.last().map(|s| s.as_str()), Some("fix bug"));
    }

    #[test]
    fn codex_read_mode_uses_readonly_sandbox_and_disables_shell_when_supported() {
        let opts = RunOpts { fast: true, no_tools: true, ..Default::default() };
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

        let mut fake_catalog = HashSet::new();
        fake_catalog.insert("apps".into());
        fake_catalog.insert("shell_tool".into());
        fake_catalog.insert("unified_exec".into());
        let disabled_edit = codex_disabled_features_for(&fake_catalog, false);
        assert!(disabled_edit.contains(&"apps".to_string()));
        assert!(!disabled_edit.contains(&"shell_tool".to_string()));
        let disabled_notools = codex_disabled_features_for(&fake_catalog, true);
        assert!(disabled_notools.contains(&"apps".to_string()));
        assert!(disabled_notools.contains(&"shell_tool".to_string()));
        assert!(disabled_notools.contains(&"unified_exec".to_string()));
    }

    #[test]
    fn claude_args_tighten_flags_without_breaking_oauth() {
        let opts = RunOpts { fast: true, no_tools: true, ..Default::default() };
        let args = claude_args(Access::Read, "vote now", &[], &opts);
        assert!(args.contains(&"--no-session-persistence".to_string()));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(args.contains(&"--no-chrome".to_string()));
        assert!(args.contains(&"--effort".to_string()));
        assert!(args.contains(&"low".to_string()));
        assert!(args.contains(&"--tools".to_string()));
        assert!(args.contains(&String::new()));
        // CRITICAL: Never pass --bare (breaks OAuth/keychain).
        assert!(!args.contains(&"--bare".to_string()));
    }

    #[test]
    fn agy_args_disable_slash_commands_and_set_fast_effort() {
        let opts = RunOpts { fast: true, no_tools: true, ..Default::default() };
        let args = agy_args(Access::Read, "vote now", DEFAULT_GEMINI_MODELS[0], &[], &opts);
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(args.contains(&"gemini-4-hydrogen-low".to_string()));
        assert!(args.contains(&"--effort".to_string()));
        assert!(args.contains(&"low".to_string()));
        assert!(args.contains(&"plan".to_string()));
    }
}
