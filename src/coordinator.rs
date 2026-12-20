//! Active pluggable Coordinator trait (`durable-harness` provider-agnostic pattern).
//!
//! Turns `SwarmReq::coordinator` from passive metadata into an active orchestrator that:
//! 1. Routes every task into the fastest safe execution lane BEFORE creating worktrees:
//!    - `Lane0Vote`: read-only analysis / choice voting (0 worktrees, 0 tools)
//!    - `Lane1SingleFilePatch`: known small focus file (0 worktrees, 1 single LLM turn `SEARCH/REPLACE`!)
//!    - `Lane2Worktree`: multi-file or large-file agentic exploration (isolated worktrees)
//! 2. Resolves split votes after Round 1 (verification-weighted tie-breaking + optional single
//!    fast warm OAuth coordinator judge call on genuine semantic splits between verified patches).
//! 3. Allows external providers (HTTP AI SDK, MCP/ACP hosts, or tests) to register custom
//!    `Coordinator` implementations without changing `swarm.rs`.

use crate::agents::{label, run_agent_stream_cancellable, Access, RunOpts, DEFAULT_GEMINI_MODELS};
use crate::util::CancelToken;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

pub const LANE1_MAX_LINES: usize = 420;
pub const LANE1_MAX_BYTES: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionLane {
    Lane0Vote,
    Lane1SingleFilePatch,
    Lane2Worktree,
}

impl ExecutionLane {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecutionLane::Lane0Vote => "lane0_readonly",
            ExecutionLane::Lane1SingleFilePatch => "lane1_single_file",
            ExecutionLane::Lane2Worktree => "lane2_worktree",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RouteContext {
    pub allow_edits: bool,
    pub can_edit_repo: bool,
    pub zeus_protected: bool,
    pub task: String,
    pub focus_file: String,
    pub focus_exists: bool,
    pub focus_lines: usize,
    pub focus_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct SplitCandidate {
    pub agent: String,
    pub proposal: String,
    pub confidence: u32,
    pub files: Vec<String>,
    pub diff: String,
    pub verify_ran: bool,
    pub verify_ok: bool,
    pub verify_summary: String,
}

#[derive(Clone, Debug)]
pub struct SplitContext {
    pub repo: PathBuf,
    pub task: String,
    pub focus_file: String,
    pub candidates: Vec<SplitCandidate>,
    pub allow_single_verified: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitResolution {
    /// Coordinator selected a verified winning candidate (avoids a slow 3-agent Round 2 quarrel).
    PickWinner { agent: String, reason: String },
    /// Coordinator requests a focused Round 2 quarrel with targeted guidance.
    Quarrel { reason: String, guidance: String },
}

/// Pluggable active coordinator interface.
pub trait Coordinator: Send + Sync {
    fn name(&self) -> &str;
    fn route_lane(&self, ctx: &RouteContext) -> ExecutionLane;
    fn resolve_split(&self, ctx: &SplitContext, cancel: &CancelToken) -> SplitResolution;
}

/// Pure-Rust 0ms deterministic lane router shared by built-in coordinators.
pub fn heuristic_route_lane(ctx: &RouteContext) -> ExecutionLane {
    if !ctx.allow_edits || !ctx.can_edit_repo || ctx.zeus_protected {
        return ExecutionLane::Lane0Vote;
    }
    if std::env::var("HALO_FORCE_WORKTREE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return ExecutionLane::Lane2Worktree;
    }
    if ctx.focus_file.trim().is_empty()
        || ctx.focus_file.contains("..")
        || !ctx.focus_exists
        || ctx.focus_lines == 0
        || ctx.focus_lines > LANE1_MAX_LINES
        || ctx.focus_bytes > LANE1_MAX_BYTES
    {
        return ExecutionLane::Lane2Worktree;
    }
    let lower = ctx.task.to_lowercase();
    let multi_file_markers = [
        "across files",
        "multiple files",
        "all files",
        "create a new file",
        "create new file",
        "add a new file",
        "split into modules",
        "rename across",
        "entire repo",
        "whole codebase",
    ];
    if multi_file_markers.iter().any(|m| lower.contains(m)) {
        return ExecutionLane::Lane2Worktree;
    }
    ExecutionLane::Lane1SingleFilePatch
}

/// Zero-latency deterministic coordinator (offline/fallback/test default).
pub struct DeterministicCoordinator {
    id: String,
}

impl DeterministicCoordinator {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Coordinator for DeterministicCoordinator {
    fn name(&self) -> &str {
        &self.id
    }

    fn route_lane(&self, ctx: &RouteContext) -> ExecutionLane {
        heuristic_route_lane(ctx)
    }

    fn resolve_split(&self, ctx: &SplitContext, _cancel: &CancelToken) -> SplitResolution {
        let verified: Vec<&SplitCandidate> = ctx
            .candidates
            .iter()
            .filter(|c| !c.diff.is_empty() && c.verify_ok)
            .collect();
        let explicitly_verified: Vec<&SplitCandidate> = verified
            .iter()
            .copied()
            .filter(|c| c.verify_ran)
            .collect();

        if explicitly_verified.len() == 1 && ctx.allow_single_verified {
            let w = explicitly_verified[0];
            return SplitResolution::PickWinner {
                agent: w.agent.clone(),
                reason: format!("Only {} passed shadow verification ({})", label(&w.agent), w.verify_summary),
            };
        }

        if verified.is_empty() {
            let reason = ctx
                .candidates
                .iter()
                .find(|c| !c.verify_summary.is_empty())
                .map(|c| format!("All candidates failed verification: {}", c.verify_summary))
                .unwrap_or_else(|| "No verified candidate diff produced".into());
            return SplitResolution::Quarrel {
                reason,
                guidance: "Fix the failing verification error and converge on one minimal compiling patch.".into(),
            };
        }

        let top = verified
            .iter()
            .max_by_key(|c| c.confidence)
            .unwrap();
        SplitResolution::Quarrel {
            reason: "Verified split — converging Top-K".into(),
            guidance: format!(
                "Adopt {}'s verified approach ({}) or explain why another candidate is strictly safer.",
                label(&top.agent),
                top.proposal
            ),
        }
    }
}

/// Default active OAuth coordinator backed by Halo's local warm session pool (zero API keys).
/// Performs 0ms lane routing, deterministic verification filtering, and an optional fast
/// semantic tie-breaker turn when 2+ verified candidates genuinely differ.
pub struct LocalWarmOAuthCoordinator {
    raw_name: String,
    agent_cli: &'static str,
}

impl LocalWarmOAuthCoordinator {
    pub fn new(coordinator: &str) -> Self {
        let cli = match coordinator.trim().to_lowercase().as_str() {
            "claude" => "claude",
            "codex" => "codex",
            "gemini" | "antigravity" | "agy" => "gemini",
            _ => "claude",
        };
        Self {
            raw_name: if coordinator.trim().is_empty() {
                "antigravity".into()
            } else {
                coordinator.trim().to_string()
            },
            agent_cli: cli,
        }
    }

    fn semantic_tiebreak_enabled() -> bool {
        match std::env::var("HALO_COORDINATOR_MODE") {
            Ok(v) if v.eq_ignore_ascii_case("deterministic") || v.eq_ignore_ascii_case("off") => false,
            _ => true,
        }
    }

    fn parse_judge_reply(reply: &str, valid_agents: &[&str]) -> Option<(Option<String>, String)> {
        let mut winner: Option<Option<String>> = None;
        let mut reason = String::new();
        for line in reply.lines() {
            let t = line.trim().trim_start_matches(['*', '-', '#', ' ']);
            let up = t.to_uppercase();
            if up.starts_with("WINNER:") {
                let raw = t.split_once(':').map(|x| x.1.trim()).unwrap_or("").to_lowercase();
                if raw.contains("quarrel") || raw.contains("none") || raw.contains("split") {
                    winner = Some(None);
                } else {
                    for &a in valid_agents {
                        if raw.contains(a) {
                            winner = Some(Some(a.to_string()));
                            break;
                        }
                    }
                }
            } else if up.starts_with("REASON:") {
                reason = t
                    .split_once(':')
                    .map(|x| x.1.trim().trim_matches('*').to_string())
                    .unwrap_or_default();
            }
        }
        winner.map(|w| (w, if reason.is_empty() { "Coordinator semantic tie-break".into() } else { reason }))
    }
}

impl Coordinator for LocalWarmOAuthCoordinator {
    fn name(&self) -> &str {
        &self.raw_name
    }

    fn route_lane(&self, ctx: &RouteContext) -> ExecutionLane {
        heuristic_route_lane(ctx)
    }

    fn resolve_split(&self, ctx: &SplitContext, cancel: &CancelToken) -> SplitResolution {
        let det = DeterministicCoordinator::new(self.raw_name.clone());
        let verified: Vec<&SplitCandidate> = ctx
            .candidates
            .iter()
            .filter(|c| !c.diff.is_empty() && c.verify_ok)
            .collect();

        // Only run a semantic tie-breaker when 2+ verified candidates genuinely differ and semantic mode is on.
        if verified.len() < 2 || !Self::semantic_tiebreak_enabled() || cancel.is_cancelled() {
            return det.resolve_split(ctx, cancel);
        }

        let valid_agents: Vec<&str> = verified.iter().map(|c| c.agent.as_str()).collect();
        let mut prompt = format!(
            "You are Halo's active coordinator judging a verified split for task: {}\nTarget file: {}\n\
             Multiple candidates compiled and passed tests, but their diffs differ. Pick the SINGLE best, \
             minimal, safest candidate (or say QUARREL if both are flawed).\n\n",
            ctx.task, ctx.focus_file
        );
        for c in &verified {
            let short_diff: String = c.diff.lines().take(28).collect::<Vec<_>>().join("\n");
            prompt.push_str(&format!(
                "=== Candidate: {} (conf {}%, verify: {}) ===\nProposal: {}\nDiff:\n{}\n\n",
                c.agent, c.confidence, c.verify_summary, c.proposal, short_diff
            ));
        }
        prompt.push_str(
            "Reply STRICTLY in 2 short lines:\n\
             WINNER: <claude|codex|gemini|QUARREL>\n\
             REASON: <one concise sentence>\n",
        );

        let opts = RunOpts {
            fast: true,
            no_tools: true,
            timeout_secs: Some(10),
            ..Default::default()
        };
        let out = run_agent_stream_cancellable(
            self.agent_cli,
            Access::Read,
            &ctx.repo,
            &prompt,
            None,
            DEFAULT_GEMINI_MODELS[0],
            &format!("coord-judge-{}", crate::util::new_id()),
            None,
            &opts,
            Some(cancel),
            &mut |_| {},
        );
        if out.code == 0 && !out.timed_out && !out.cancelled {
            if let Some((Some(agent), reason)) = Self::parse_judge_reply(&out.text, &valid_agents) {
                return SplitResolution::PickWinner { agent, reason };
            }
            if let Some((None, reason)) = Self::parse_judge_reply(&out.text, &valid_agents) {
                return SplitResolution::Quarrel {
                    reason: format!("Coordinator requested Round 2: {reason}"),
                    guidance: reason,
                };
            }
        }
        det.resolve_split(ctx, cancel)
    }
}

// ---------------------------------------------------------------- Extensible provider registry

pub type CoordinatorFactory = Arc<dyn Fn(&str) -> Option<Arc<dyn Coordinator>> + Send + Sync>;

fn custom_factories() -> &'static Mutex<Vec<CoordinatorFactory>> {
    static F: OnceLock<Mutex<Vec<CoordinatorFactory>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register an external Coordinator provider factory (e.g., HTTP AI SDK, OpenRouter, Ollama,
/// or host IDE MCP/ACP bridge). Checked before built-in OAuth coordinators.
pub fn register_coordinator_factory(factory: CoordinatorFactory) {
    custom_factories().lock().unwrap().push(factory);
}

/// Resolve the active Coordinator for `name` (checks registered external providers first,
/// then falls back to Halo's zero-API-key `LocalWarmOAuthCoordinator`).
pub fn resolve_coordinator(name: &str) -> Arc<dyn Coordinator> {
    let factories = custom_factories().lock().unwrap().clone();
    for f in factories.iter().rev() {
        if let Some(c) = f(name) {
            return c;
        }
    }
    Arc::new(LocalWarmOAuthCoordinator::new(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_small_single_file_to_lane1_and_multifile_to_lane2() {
        let c = DeterministicCoordinator::new("test");
        let small = RouteContext {
            allow_edits: true,
            can_edit_repo: true,
            zeus_protected: false,
            task: "Fix integer overflow in add()".into(),
            focus_file: "src/lib.rs".into(),
            focus_exists: true,
            focus_lines: 120,
            focus_bytes: 3400,
        };
        assert_eq!(c.route_lane(&small), ExecutionLane::Lane1SingleFilePatch);

        let multi = RouteContext { task: "Refactor error handling across files".into(), ..small.clone() };
        assert_eq!(c.route_lane(&multi), ExecutionLane::Lane2Worktree);

        let huge = RouteContext { focus_lines: 900, ..small.clone() };
        assert_eq!(c.route_lane(&huge), ExecutionLane::Lane2Worktree);

        let readonly = RouteContext { allow_edits: false, ..small.clone() };
        assert_eq!(c.route_lane(&readonly), ExecutionLane::Lane0Vote);

        let zeus = RouteContext { zeus_protected: true, ..small };
        assert_eq!(c.route_lane(&zeus), ExecutionLane::Lane0Vote);
    }

    #[test]
    fn deterministic_coordinator_picks_only_verified_candidate_when_allowed() {
        let c = DeterministicCoordinator::new("det");
        let ctx = SplitContext {
            repo: std::env::temp_dir(),
            task: "Fix bug".into(),
            focus_file: "src/lib.rs".into(),
            allow_single_verified: true,
            candidates: vec![
                SplitCandidate {
                    agent: "claude".into(),
                    proposal: "Use checked_add".into(),
                    confidence: 90,
                    files: vec!["src/lib.rs".into()],
                    diff: "diff --git a/src/lib.rs b/src/lib.rs\n...".into(),
                    verify_ran: true,
                    verify_ok: true,
                    verify_summary: "cargo test passed".into(),
                },
                SplitCandidate {
                    agent: "codex".into(),
                    proposal: "Broken cast".into(),
                    confidence: 80,
                    files: vec!["src/lib.rs".into()],
                    diff: "diff --git a/src/lib.rs b/src/lib.rs\n...".into(),
                    verify_ran: true,
                    verify_ok: false,
                    verify_summary: "mismatched types".into(),
                },
            ],
        };
        let res = c.resolve_split(&ctx, &CancelToken::new());
        assert!(matches!(res, SplitResolution::PickWinner { ref agent, .. } if agent == "claude"), "{res:?}");
    }

    #[test]
    fn parses_semantic_judge_reply_and_supports_custom_factory() {
        let parsed = LocalWarmOAuthCoordinator::parse_judge_reply(
            "WINNER: codex\nREASON: Smaller diff preserving exact error type",
            &["claude", "codex"],
        )
        .unwrap();
        assert_eq!(parsed.0.as_deref(), Some("codex"));
        assert!(parsed.1.contains("Smaller diff"));

        let quarrel = LocalWarmOAuthCoordinator::parse_judge_reply(
            "WINNER: QUARREL\nREASON: Both miss edge case",
            &["claude", "codex"],
        )
        .unwrap();
        assert_eq!(quarrel.0, None);

        // Register a pluggable custom coordinator for a unique test prefix.
        register_coordinator_factory(Arc::new(|name| {
            if name == "custom-test-provider" {
                Some(Arc::new(DeterministicCoordinator::new("custom-test-provider")))
            } else {
                None
            }
        }));
        let resolved = resolve_coordinator("custom-test-provider");
        assert_eq!(resolved.name(), "custom-test-provider");
    }
}
