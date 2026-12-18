//! Jobs: one request ("fix this", or a question) sent to one or more agents at once.
//! Fix mode: each agent works in its own worktree and branch, another agent reviews the
//! diff (one more round on CHANGES), and the person accepts (merge) or discards (delete).
//! Talk mode: each agent answers read-only in the repo, keeping a short conversation.

use crate::agents::{self, label, reviewer_for, run_agent, Access, RunOpts};
use crate::freefall;
use crate::git;
use crate::trace;
use crate::util::{new_id, now_ms, state_dir, tail};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

const MAX_ROUNDS: u32 = 2;
/// Deep: one more review round before the fix is handed back.
const DEEP_ROUNDS: u32 = 3;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Config {
    pub repo: Option<String>,
    pub gemini_model: String,
    pub gemini_models: Vec<String>,
    /// Watch: seconds between screen checks through Freefall (0 turns them off).
    #[serde(default = "default_screen_secs")]
    pub watch_screen_secs: u64,
    /// Watch pauses when an agent's log has not moved for this many minutes.
    #[serde(default = "default_idle_mins")]
    pub watch_idle_mins: u64,
    /// Agents talk to each other on their own (reviews, help, reconciling).
    #[serde(default = "default_true")]
    pub auto_talk: bool,
    /// At most this many automatic exchanges an hour.
    #[serde(default = "default_per_hour")]
    pub auto_per_hour: u32,
}

fn default_true() -> bool {
    true
}

fn default_per_hour() -> u32 {
    10
}

fn default_idle_mins() -> u64 {
    3
}

fn default_screen_secs() -> u64 {
    5
}

#[derive(Serialize, Clone, Default)]
pub struct Review {
    pub by: String,
    pub verdict: String,
    pub notes: String,
    pub round: u32,
}

#[derive(Serialize, Clone, Default)]
pub struct Run {
    pub agent: String,
    pub label: String,
    /// queued, working, reviewing, ready, nochange, answered, failed, accepted, discarded
    pub state: String,
    pub detail: String,
    pub reply: String,
    pub branch: Option<String>,
    pub files: Vec<String>,
    pub stat: String,
    pub reviews: Vec<Review>,
    pub error: Option<String>,
    #[serde(skip)]
    pub worktree: Option<PathBuf>,
    #[serde(skip)]
    pub base_commit: String,
}

#[derive(Serialize, Clone, Default)]
pub struct Job {
    pub id: String,
    pub mode: String,
    pub text: String,
    pub repo: String,
    pub base: String,
    pub image: Option<String>,
    pub screen_source: Option<String>,
    pub created: u128,
    /// Composer options: all-web, academic, code-docs or workspace; Deep; attached files.
    pub scope: String,
    pub deep: bool,
    pub attachments: Vec<String>,
    pub runs: Vec<Run>,
    /// Once every agent is done: what two or more agreed on and what was applied (consensus.rs).
    pub consensus: Option<String>,
}

/// What the composer's scope and Deep add to an agent's prompt and run.
#[derive(Clone, Default)]
pub struct Context {
    pub scope: String,
    pub deep: bool,
    /// From the menu bar brief box: fast settings, no review rounds, results written live.
    pub brief: bool,
    pub attachments: Vec<String>,
}

impl Context {
    fn opts(&self) -> RunOpts {
        let mut dirs: Vec<String> = Vec::new();
        let mut images = Vec::new();
        for a in &self.attachments {
            let p = Path::new(a);
            let d = if p.is_dir() { Some(p) } else { p.parent() };
            if let Some(d) = d.map(|d| d.to_string_lossy().to_string()) {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) {
                images.push(a.clone());
            }
        }
        RunOpts { web: self.scope != "workspace" && !self.brief, deep: self.deep, fast: self.brief, dirs, images }
    }

    /// Lines for the prompt: where to look, how hard, and the attached files.
    fn lines(&self) -> Vec<String> {
        let mut p = Vec::new();
        let scope = match self.scope.as_str() {
            "academic" => "Scope: Academic. Where outside knowledge matters, prefer papers, standards and other primary sources, and name them.".to_string(),
            "code-docs" => "Scope: Code & Docs. Ground what you say in this project's code and the official documentation of the languages, libraries and tools it uses.".to_string(),
            "workspace" => "Scope: Workspace. Use only this project's files in the current directory and the attached files; do not search the web.".to_string(),
            _ => "Scope: All Web. You may search the web if your tools allow it.".to_string(),
        };
        p.push(scope);
        if self.deep {
            p.push("Deep: take your time. Read every relevant file and trace the cause fully before you answer or change anything, and check your work.".into());
        }
        if !self.attachments.is_empty() {
            p.push(format!("The person attached these files; read them:\n{}", self.attachments.iter().map(|a| format!("- {a}")).collect::<Vec<_>>().join("\n")));
        }
        p
    }
}

#[derive(Default)]
pub struct Engine {
    pub config: Config,
    pub jobs: Vec<Job>,
    pub sign_in: HashMap<String, String>,
    /// Talk history per (repo, agent): (who, text).
    pub talk: HashMap<String, Vec<(String, String)>>,
    pub version: u64,
}

pub type Shared = Arc<Mutex<Engine>>;

pub fn engine() -> &'static Shared {
    static E: OnceLock<Shared> = OnceLock::new();
    E.get_or_init(|| {
        let mut e = Engine::default();
        e.config = load_config();
        Arc::new(Mutex::new(e))
    })
}

fn config_file() -> PathBuf {
    state_dir().join("config.json")
}

fn load_config() -> Config {
    let mut c: Config = std::fs::read_to_string(config_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| Config { watch_screen_secs: default_screen_secs(), watch_idle_mins: default_idle_mins(), auto_talk: true, auto_per_hour: default_per_hour(), ..Default::default() });
    if c.gemini_models.is_empty() {
        c.gemini_models = agents::DEFAULT_GEMINI_MODELS.iter().map(|s| s.to_string()).collect();
    }
    if c.gemini_model.is_empty() {
        c.gemini_model = c.gemini_models[0].clone();
    }
    c
}

pub fn save_config(c: &Config) {
    let _ = std::fs::write(config_file(), serde_json::to_string_pretty(c).unwrap_or_default());
}

fn bump(e: &mut Engine) {
    e.version += 1;
}

fn with_run<F: FnOnce(&mut Run)>(job: &str, agent: &str, f: F) {
    let mut e = engine().lock().unwrap();
    if let Some(r) = e.jobs.iter_mut().find(|j| j.id == job).and_then(|j| j.runs.iter_mut().find(|r| r.agent == agent)) {
        f(r);
    }
    bump(&mut e);
}

/// Check every agent's sign-in in the background.
pub fn refresh_sign_in() {
    for a in agents::AGENTS {
        thread::spawn(move || {
            let s = agents::sign_in_state(a);
            let mut e = engine().lock().unwrap();
            e.sign_in.insert(a.to_string(), s.to_string());
            bump(&mut e);
        });
    }
}

pub fn set_repo(path: &str) -> Value {
    match git::repo_root(Path::new(path)) {
        Ok(root) => {
            let branch = git::current_branch(&root).unwrap_or_default();
            let mut e = engine().lock().unwrap();
            e.config.repo = Some(root.to_string_lossy().to_string());
            save_config(&e.config);
            bump(&mut e);
            json!({ "ok": true, "repo": root, "branch": branch })
        }
        Err(err) => json!({ "ok": false, "error": err }),
    }
}

#[derive(Deserialize, Default)]
pub struct Request {
    pub mode: String,
    pub text: String,
    pub agents: Vec<String>,
    #[serde(default)]
    pub screen: bool,
    /// From the composer: all-web (default), academic, code-docs, workspace.
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub deep: bool,
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Sent from the menu bar brief box (see Context::brief).
    #[serde(default)]
    pub brief: bool,
}

/// Start a job. Blocks only for the screenshot; the agents run on their own threads.
pub fn submit(req: Request) -> Value {
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return json!({ "ok": false, "error": "Say or type what you want first." });
    }
    let (repo, gemini_model) = {
        let e = engine().lock().unwrap();
        (e.config.repo.clone(), e.config.gemini_model.clone())
    };
    let Some(repo) = repo else {
        return json!({ "ok": false, "error": "Pick a git repo first." });
    };
    let repo = PathBuf::from(repo);
    let base = match git::current_branch(&repo) {
        Ok(b) if b != "HEAD" => b,
        Ok(_) => return json!({ "ok": false, "error": "Your repo is not on a branch (detached HEAD). Check out a branch first." }),
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let agents: Vec<String> = req.agents.into_iter().filter(|a| agents::AGENTS.contains(&a.as_str())).collect();
    if agents.is_empty() {
        return json!({ "ok": false, "error": "Pick at least one agent." });
    }
    let id = new_id();
    let (image, source) = if req.screen {
        match freefall::capture(&id) {
            Ok((p, s)) => (Some(p), Some(s.to_string())),
            // A brief goes out anyway; the screen is a bonus there.
            Err(_) if req.brief => (None, None),
            Err(err) => return json!({ "ok": false, "error": err }),
        }
    } else {
        (None, None)
    };
    let fix = req.mode != "talk";
    let scope = match req.scope.as_str() {
        "academic" | "code-docs" | "workspace" => req.scope.clone(),
        _ => "all-web".to_string(),
    };
    let attachments: Vec<String> = req.attachments.into_iter().filter(|a| Path::new(a).exists()).collect();
    let ctx = Context { scope: scope.clone(), deep: req.deep, brief: req.brief, attachments: attachments.clone() };
    let job = Job {
        id: id.clone(),
        mode: if fix { "fix".into() } else { "talk".into() },
        text: text.clone(),
        repo: repo.to_string_lossy().to_string(),
        base: base.clone(),
        image: image.as_ref().map(|p| p.to_string_lossy().to_string()),
        screen_source: source,
        created: now_ms(),
        scope,
        deep: req.deep,
        attachments,
        runs: agents
            .iter()
            .map(|a| Run { agent: a.clone(), label: label(a).into(), state: "queued".into(), ..Default::default() })
            .collect(),
        consensus: None,
    };
    if fix {
        trace::begin(&id, job.created);
    }
    {
        let mut e = engine().lock().unwrap();
        e.jobs.insert(0, job);
        e.jobs.truncate(40);
        bump(&mut e);
    }
    for agent in agents {
        let (id, repo, base, text, image, gm, ctx) = (id.clone(), repo.clone(), base.clone(), text.clone(), image.clone(), gemini_model.clone(), ctx.clone());
        thread::spawn(move || {
            let res = if fix {
                let span = trace::open(&id, None, &format!("agent.{agent}"), "agent", None);
                let res = fix_run(&id, &agent, &repo, &base, &text, image.as_deref(), &gm, &span, &ctx);
                let (state, detail) = find_run(&id, &agent).map(|(_, r)| (r.state, r.detail)).unwrap_or_default();
                let failed = res.is_err() || state == "failed";
                let detail = match &res {
                    Err(e) => e.clone(),
                    Ok(()) if state == "nochange" => "no change".into(),
                    Ok(()) => detail,
                };
                trace::close(&id, &span, if failed { "error" } else { "ok" }, Some(detail));
                if let Err(err) = &res {
                    with_run(&id, &agent, |r| {
                        r.state = "failed".into();
                        r.error = Some(err.clone());
                    });
                }
                after_fix(&id, &agent, &repo);
                res
            } else {
                talk_run(&id, &agent, &repo, &text, image.as_deref(), &gm, &ctx)
            };
            if let Err(err) = res {
                with_run(&id, &agent, |r| {
                    r.state = "failed".into();
                    r.error = Some(err);
                });
            }
        });
    }
    json!({ "ok": true, "id": id })
}

/// An agent finished its fix: write its points into the repo for the IDE, and once every
/// agent is done, apply what two or more of them agree on (consensus.rs).
fn after_fix(id: &str, agent: &str, repo: &Path) {
    let Some((job, run)) = find_run(id, agent) else { return };
    let reviews: Vec<(String, String, String)> = run.reviews.iter().map(|r| (r.by.clone(), r.verdict.clone(), r.notes.clone())).collect();
    let md = crate::consensus::points_md(agent, &job.text, &run.state, &run.files, &run.stat, &run.reply, &reviews);
    crate::consensus::write_points(repo, id, agent, &md);
    // Re-cluster every time an agent finishes and write whatever is decided (consensus.rs);
    // the last agent to finish also settles the spots nobody agreed on.
    let (todo, all_done) = {
        let mut e = engine().lock().unwrap();
        let Some(j) = e.jobs.iter_mut().find(|j| j.id == id) else { return };
        let done = j.runs.iter().all(|r| matches!(r.state.as_str(), "ready" | "nochange" | "failed" | "accepted" | "discarded"));
        if j.consensus.as_deref().map(|c| !c.starts_with("Writing")).unwrap_or(false) && done {
            return; // already settled
        }
        j.consensus = Some("Writing what the agents agree on…".into());
        let runs = j
            .runs
            .iter()
            .filter(|r| r.state == "ready")
            .filter_map(|r| r.worktree.clone().map(|wt| (r.agent.clone(), wt, r.base_commit.clone())))
            .collect::<Vec<_>>();
        bump(&mut e);
        (runs, done)
    };
    let summary = crate::consensus::progress(repo, id, &todo, job.runs.len(), all_done);
    let mut e = engine().lock().unwrap();
    if let Some(j) = e.jobs.iter_mut().find(|j| j.id == id) {
        j.consensus = Some(summary);
    }
    bump(&mut e);
}

fn screenshot_line(image: Option<&Path>) -> String {
    match image {
        Some(i) => format!(
            "A screenshot of the person's screen, taken as they spoke, is at {}. Look at it first: it shows what they mean.",
            i.display()
        ),
        None => String::new(),
    }
}

fn fix_prompt(agent: &str, text: &str, image: Option<&Path>, feedback: Option<&Review>, ctx: &Context) -> String {
    let mut p = vec![format!(
        "You are {}, fixing a bug the person pointed at on their screen. Work only inside the current directory, a git worktree of their project.",
        label(agent)
    )];
    p.push(format!("The person said: \"{text}\""));
    let s = screenshot_line(image);
    if !s.is_empty() {
        p.push(s);
    }
    p.extend(ctx.lines());
    if let Some(r) = feedback {
        p.push(format!(
            "Your first fix is already committed here. {} reviewed it and asked for changes:\n{}\nAddress that feedback.",
            label(&r.by),
            r.notes
        ));
    }
    p.push("Make the smallest change that fixes it. Do not commit; Halo commits for you. Finish with what you changed in at most 3 plain sentences.".into());
    p.join("\n\n")
}

fn fix_run(id: &str, agent: &str, repo: &Path, base: &str, text: &str, image: Option<&Path>, gm: &str, span: &str, ctx: &Context) -> Result<(), String> {
    let max_rounds = if ctx.deep { DEEP_ROUNDS } else { MAX_ROUNDS };
    let opts = ctx.opts();
    let wt = git::worktree_path(repo, id, agent);
    let branch = git::branch_name(id, agent);
    let base_commit = git::git(repo, &["rev-parse", base])?;
    let s = trace::open(id, Some(span), "git worktree add", "io", Some(branch.clone()));
    let added = git::add_worktree(repo, &wt, &branch, &base_commit);
    trace::close(id, &s, if added.is_ok() { "ok" } else { "error" }, added.as_ref().err().cloned());
    added?;
    with_run(id, agent, |r| {
        r.branch = Some(branch.clone());
        r.worktree = Some(wt.clone());
        r.base_commit = base_commit.clone();
    });
    let title = format!("Halo: {}", text.lines().next().unwrap_or("").chars().take(60).collect::<String>());
    let mut feedback: Option<Review> = None;
    for round in 1..=max_rounds {
        with_run(id, agent, |r| {
            r.state = "working".into();
            r.detail = if round == 1 { "Fixing".into() } else { "Addressing review".into() };
        });
        let turn = trace::open_at(id, Some(span), &format!("{agent}.exec"), "model", Some(if round == 1 { "fix".into() } else { "address review".into() }), crate::util::now_ms(), round);
        let out = run_agent(agent, Access::Edit, &wt, &fix_prompt(agent, text, image, feedback.as_ref(), ctx), image, gm, &format!("{id}-{agent}-fix{round}"), Some((id, &turn)), &opts);
        trace::close(id, &turn, if out.code == 0 && !out.timed_out { "ok" } else { "error" }, if out.code != 0 { Some(format!("exit {}", out.code)) } else { None });
        let cs = trace::open(id, Some(span), "git commit", "io", None);
        let committed = git::commit_all(&wt, label(agent), agent, &title);
        match &committed {
            Ok(Some(c)) => trace::close(id, &cs, "ok", Some(c.chars().take(7).collect())),
            Ok(None) => trace::close(id, &cs, "ok", Some("nothing to commit".into())),
            Err(e) => trace::close(id, &cs, "error", Some(e.clone())),
        }
        let committed = committed?;
        let reply = tail(&out.text, 1500);
        if committed.is_none() && round == 1 {
            with_run(id, agent, |r| {
                r.state = if out.code == 0 { "nochange".into() } else { "failed".into() };
                r.reply = reply.clone();
                r.detail = String::new();
                if out.code != 0 {
                    r.error = Some(format!("{} stopped with code {}.", label(agent), out.code));
                }
            });
            return Ok(());
        }
        let files = git::changed_files(&wt, &base_commit);
        let stat = git::shortstat(&wt, &base_commit);
        with_run(id, agent, |r| {
            r.reply = reply.clone();
            r.files = files.clone();
            r.stat = stat.clone();
        });
        // Brief mode: no review rounds; the other agents' versions are the check (consensus.rs).
        if ctx.brief {
            with_run(id, agent, |r| {
                r.state = "ready".into();
                r.detail = "Done".into();
            });
            return Ok(());
        }
        // Review by a different signed-in agent.
        let ready: Vec<String> = {
            let e = engine().lock().unwrap();
            e.sign_in.iter().filter(|(_, s)| *s == "ready").map(|(a, _)| a.clone()).collect()
        };
        let Some(reviewer) = reviewer_for(agent, &ready) else {
            with_run(id, agent, |r| {
                r.state = "ready".into();
                r.detail = "Not reviewed: no other agent is signed in".into();
            });
            return Ok(());
        };
        with_run(id, agent, |r| {
            r.state = "reviewing".into();
            r.detail = format!("{} is reviewing", label(&reviewer));
        });
        let rs = trace::open_at(id, Some(span), &format!("review {agent} ← {reviewer}"), "agent", None, crate::util::now_ms(), round);
        let review = review_run(id, agent, &reviewer, &wt, &base_commit, text, &reply, round, gm, &rs, &opts);
        trace::close(id, &rs, if review.verdict == "UNKNOWN" { "error" } else { "ok" }, Some(review.verdict.clone()));
        with_run(id, agent, |r| r.reviews.push(review.clone()));
        if review.verdict == "CHANGES" && round < max_rounds {
            feedback = Some(review);
            continue;
        }
        with_run(id, agent, |r| {
            r.state = "ready".into();
            r.detail = match review.verdict.as_str() {
                "APPROVE" => format!("Approved by {}", label(&review.by)),
                "CHANGES" => format!("{} still has concerns", label(&review.by)),
                _ => format!("{} gave no clear verdict", label(&review.by)),
            };
        });
        return Ok(());
    }
    Ok(())
}

fn review_run(id: &str, author: &str, reviewer: &str, wt: &Path, base_commit: &str, text: &str, summary: &str, round: u32, gm: &str, span: &str, opts: &RunOpts) -> Review {
    let mut d = git::diff(wt, base_commit);
    if d.len() > 60_000 {
        d.truncate(60_000);
        d.push_str("\n…(diff truncated)");
    }
    let prompt = format!(
        "You are {} reviewing a fix made by {}. Do not modify any files.\n\nThe person asked: \"{text}\"\n\n{}'s summary:\n{summary}\n\nThe diff:\n```diff\n{d}\n```\n\nReply with the verdict alone on the first line, exactly APPROVE or CHANGES. Then list concrete problems, most important first, in at most 6 short lines.",
        label(reviewer),
        label(author),
        label(author)
    );
    let out = run_agent(reviewer, Access::Read, wt, &prompt, None, gm, &format!("{id}-{author}-review{round}-{reviewer}"), Some((id, span)), opts);
    git::reset_clean(wt);
    let text = out.text.trim().to_string();
    let verdict_line = text
        .lines()
        .filter(|l| {
            let t = l.trim().trim_matches(|c: char| !c.is_alphanumeric());
            t == "APPROVE" || t == "CHANGES"
        })
        .last()
        .unwrap_or("");
    let verdict = if verdict_line.contains("CHANGES") {
        "CHANGES"
    } else if verdict_line.contains("APPROVE") {
        "APPROVE"
    } else {
        "UNKNOWN"
    };
    Review { by: reviewer.into(), verdict: verdict.into(), notes: tail(&text, 2000), round }
}

fn talk_run(id: &str, agent: &str, repo: &Path, text: &str, image: Option<&Path>, gm: &str, ctx: &Context) -> Result<(), String> {
    with_run(id, agent, |r| {
        r.state = "working".into();
        r.detail = "Thinking".into();
    });
    let key = format!("{}|{agent}", repo.display());
    let history = engine().lock().unwrap().talk.get(&key).cloned().unwrap_or_default();
    let mut p = vec![format!(
        "You are {}, talking with the person by voice. The current directory is their project; read it if that helps, but do not modify anything.",
        label(agent)
    )];
    let s = screenshot_line(image);
    if !s.is_empty() {
        p.push(s);
    }
    p.extend(ctx.lines());
    if !history.is_empty() {
        let h: Vec<String> = history.iter().rev().take(8).rev().map(|(w, t)| format!("{w}: {t}")).collect();
        p.push(format!("The conversation so far:\n{}", h.join("\n")));
    }
    p.push(format!("The person says: \"{text}\""));
    p.push(format!(
        "Answer in plain spoken sentences, at most {}, with no markdown, lists or code unless they ask for code. Your answer is read aloud.",
        if ctx.deep { 10 } else { 5 }
    ));
    let out = run_agent(agent, Access::Read, repo, &p.join("\n\n"), image, gm, &format!("{id}-{agent}-talk"), None, &ctx.opts());
    let answer = tail(&out.text, 3000);
    {
        let mut e = engine().lock().unwrap();
        let h = e.talk.entry(key).or_default();
        h.push(("Person".into(), text.into()));
        h.push((label(agent).into(), answer.clone()));
        let n = h.len();
        if n > 20 {
            h.drain(0..n - 20);
        }
    }
    with_run(id, agent, |r| {
        r.state = if out.code == 0 { "answered".into() } else { "failed".into() };
        r.reply = answer.clone();
        r.detail = String::new();
        if out.code != 0 {
            r.error = Some(format!("{} stopped with code {}.", label(agent), out.code));
        }
    });
    Ok(())
}

fn find_run(job: &str, agent: &str) -> Option<(Job, Run)> {
    let e = engine().lock().unwrap();
    let j = e.jobs.iter().find(|j| j.id == job)?.clone();
    let r = j.runs.iter().find(|r| r.agent == agent)?.clone();
    Some((j, r))
}

pub fn accept(job: &str, agent: &str) -> Value {
    let Some((j, r)) = find_run(job, agent) else { return json!({ "ok": false, "error": "No such fix." }) };
    if r.state != "ready" {
        return json!({ "ok": false, "error": "That fix is not ready yet." });
    }
    let (Some(branch), Some(wt)) = (r.branch.clone(), r.worktree.clone()) else {
        return json!({ "ok": false, "error": "That fix has no branch." });
    };
    let repo = PathBuf::from(&j.repo);
    let msg = format!("Halo: {} ({})", j.text.lines().next().unwrap_or("").chars().take(60).collect::<String>(), label(agent));
    let parent = trace::agent_span(job, agent);
    let ms = trace::open(job, parent.as_deref(), &format!("merge → {}", j.base), "io", Some(branch.clone()));
    let merged = git::merge(&repo, &branch, &j.base, &msg);
    trace::close(job, &ms, if merged.is_ok() { "ok" } else { "error" }, Some(if merged.is_ok() { "accepted".into() } else { "conflict".into() }));
    if let Some(p) = &parent {
        trace::extend(job, p);
    }
    match merged {
        Ok(()) => {
            git::remove_worktree(&repo, &wt, &branch);
            with_run(job, agent, |r| {
                r.state = "accepted".into();
                r.detail = format!("Merged into {}", j.base);
            });
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

pub fn discard(job: &str, agent: &str) -> Value {
    let Some((j, r)) = find_run(job, agent) else { return json!({ "ok": false, "error": "No such fix." }) };
    if matches!(r.state.as_str(), "working" | "reviewing" | "queued") {
        return json!({ "ok": false, "error": "Wait until it finishes." });
    }
    if let (Some(branch), Some(wt)) = (r.branch.clone(), r.worktree.clone()) {
        let parent = trace::agent_span(job, agent);
        let ds = trace::open(job, parent.as_deref(), "discard branch", "io", Some(branch.clone()));
        git::remove_worktree(Path::new(&j.repo), &wt, &branch);
        trace::close(job, &ds, "ok", None);
        if let Some(p) = &parent {
            trace::extend(job, p);
        }
    }
    with_run(job, agent, |r| {
        r.state = "discarded".into();
        r.detail = "Branch deleted".into();
    });
    json!({ "ok": true })
}

pub fn snapshot() -> Value {
    let e = engine().lock().unwrap();
    let repo_branch = e.config.repo.as_ref().and_then(|r| git::current_branch(Path::new(r)).ok());
    json!({
        "version": e.version,
        "repo": e.config.repo,
        "branch": repo_branch,
        "gemini_model": e.config.gemini_model,
        "gemini_models": e.config.gemini_models,
        "sign_in": e.sign_in,
        "freefall": freefall::freefall_bin().is_some(),
        "jobs": e.jobs,
    })
}

pub fn auto_talk() -> (bool, u32) {
    let e = engine().lock().unwrap();
    (e.config.auto_talk, e.config.auto_per_hour.max(1))
}

pub fn set_auto_talk(on: bool) {
    let mut e = engine().lock().unwrap();
    e.config.auto_talk = on;
    save_config(&e.config);
}

pub fn watch_idle_mins() -> u64 {
    engine().lock().unwrap().config.watch_idle_mins
}

pub fn watch_screen_secs() -> u64 {
    engine().lock().unwrap().config.watch_screen_secs
}

pub fn configured_repo() -> Option<String> {
    engine().lock().unwrap().config.repo.clone()
}

pub fn set_gemini_model(m: &str) {
    let mut e = engine().lock().unwrap();
    e.config.gemini_model = m.to_string();
    save_config(&e.config);
    bump(&mut e);
}

pub fn clear_talk() {
    let mut e = engine().lock().unwrap();
    e.talk.clear();
    e.jobs.retain(|j| j.mode != "talk");
    bump(&mut e);
}

/// The newest fix job's spans, for the panel's trace timeline.
pub fn trace_json() -> Value {
    let job = {
        let e = engine().lock().unwrap();
        e.jobs.iter().find(|j| j.mode == "fix").map(|j| (j.id.clone(), j.runs.iter().map(|r| (r.agent.clone(), r.state.clone())).collect::<Vec<_>>()))
    };
    trace::current(job.as_ref().map(|(id, runs)| (id.as_str(), runs.clone())))
}
