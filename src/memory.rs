//! Single shared context memory for the Halo agent swarm (Codex, Claude, Gemini).
//!
//! Backed by an in-memory cache + `<repo>/.halo/context.json` (always gitignored via `.halo/.gitignore`)
//! and synchronized with `@mentions` in `<repo>/.halo/handoff.md` (and `<repo>/HANDOFF.md`).
//!
//! Why one shared memory:
//! - Fast O(1)/in-memory lookups so agents reuse discoveries without re-searching the repo.
//! - Active claims prevent two agents from duplicating edits or lookups on the same target.
//! - Decision fingerprints & handled mention hashes stop repeated work on identical tasks.

use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_FACTS: usize = 120;
const MAX_DECISIONS: usize = 60;
const CLAIM_TTL_MS: u128 = 5 * 60 * 1000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Fact {
    pub key: String,
    pub topic: String,
    pub text: String,
    pub source: String,
    pub updated_ms: u128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Claim {
    pub target: String,
    pub agent: String,
    pub task: String,
    pub updated_ms: u128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RankedPick {
    pub option: usize,
    pub label: String,
    pub votes: usize,
    pub score: f64,
    pub agents: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Decision {
    pub fingerprint: String,
    pub question: String,
    pub top_k: Vec<RankedPick>,
    pub winner: Option<usize>,
    pub summary: String,
    pub updated_ms: u128,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Mention {
    pub id: String,
    pub target: String, // "claude", "codex", "gemini", or "all"
    pub text: String,
    pub source: String,
    pub line: usize,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct ContextStore {
    #[serde(default)]
    pub facts: Vec<Fact>,
    #[serde(default)]
    pub claims: HashMap<String, Claim>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
    #[serde(default)]
    pub handled_mentions: Vec<String>,
    #[serde(default)]
    pub handled_swarm_tasks: Vec<String>,
}

struct Cached {
    mtime_ms: u128,
    store: ContextStore,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn context_path(repo: &Path) -> PathBuf {
    repo.join(".halo").join("context.json")
}

fn ensure_halo_dir(repo: &Path) {
    let dir = repo.join(".halo");
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join(".gitignore"), "*\n");
}

fn file_mtime_ms(p: &Path) -> u128 {
    fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn normalize_key(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn tokens(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.' && c != '/')
        .filter(|w| w.len() >= 3)
        .map(String::from)
        .collect()
}

fn with_store<R>(repo: &Path, write: bool, f: impl FnOnce(&mut ContextStore) -> R) -> R {
    let path = context_path(repo);
    let mtime = file_mtime_ms(&path);
    let mut map = cache().lock().unwrap();
    let entry = map.entry(repo.to_path_buf()).or_insert_with(|| {
        let store = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<ContextStore>(&s).ok())
            .unwrap_or_default();
        Cached { mtime_ms: mtime, store }
    });
    if mtime > entry.mtime_ms {
        if let Ok(s) = fs::read_to_string(&path) {
            if let Ok(disk) = serde_json::from_str::<ContextStore>(&s) {
                entry.store = disk;
                entry.mtime_ms = mtime;
            }
        }
    }
    // Prune expired claims.
    let now = now_ms();
    entry.store.claims.retain(|_, c| now.saturating_sub(c.updated_ms) < CLAIM_TTL_MS);

    let out = f(&mut entry.store);
    if write {
        ensure_halo_dir(repo);
        if let Ok(json) = serde_json::to_string_pretty(&entry.store) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, &json).is_ok() {
                let _ = fs::rename(&tmp, &path);
                entry.mtime_ms = file_mtime_ms(&path);
            }
        }
    }
    out
}

/// Insert or update a deduplicated fact in the single shared context memory.
pub fn record_fact(repo: &Path, topic: &str, text: &str, source: &str) {
    let clean = text.trim();
    if clean.len() < 4 {
        return;
    }
    let key = normalize_key(&format!("{topic} {}", clean.chars().take(60).collect::<String>()));
    if key.is_empty() {
        return;
    }
    with_store(repo, true, |st| {
        let now = now_ms();
        if let Some(ex) = st.facts.iter_mut().find(|f| f.key == key || f.text.eq_ignore_ascii_case(clean)) {
            ex.text = clean.chars().take(240).collect();
            ex.source = source.to_string();
            ex.updated_ms = now;
        } else {
            st.facts.push(Fact {
                key,
                topic: topic.chars().take(48).collect(),
                text: clean.chars().take(240).collect(),
                source: source.to_string(),
                updated_ms: now,
            });
            if st.facts.len() > MAX_FACTS {
                st.facts.sort_by_key(|f| f.updated_ms);
                let drop_n = st.facts.len() - MAX_FACTS;
                st.facts.drain(0..drop_n);
            }
        }
    });
}

/// Claim a file or subtask so sibling agents avoid duplicating work.
/// Returns `false` if a different agent currently holds a fresh claim on `target`.
pub fn claim(repo: &Path, target: &str, agent: &str, task: &str) -> bool {
    let key = normalize_key(target);
    if key.is_empty() {
        return true;
    }
    with_store(repo, true, |st| {
        let now = now_ms();
        if let Some(ex) = st.claims.get(&key) {
            if ex.agent != agent && now.saturating_sub(ex.updated_ms) < CLAIM_TTL_MS {
                return false;
            }
        }
        st.claims.insert(
            key,
            Claim {
                target: target.to_string(),
                agent: agent.to_string(),
                task: task.chars().take(120).collect(),
                updated_ms: now,
            },
        );
        true
    })
}

pub fn release_claims(repo: &Path, agent: &str) {
    let has_any = with_store(repo, false, |st| st.claims.values().any(|c| c.agent == agent));
    if !has_any {
        return;
    }
    with_store(repo, true, |st| {
        st.claims.retain(|_, c| c.agent != agent);
    });
}

/// Record a ranked Top-K decision into shared memory (deduped by fingerprint).
pub fn record_decision(repo: &Path, fingerprint: &str, question: &str, top_k: Vec<RankedPick>, winner: Option<usize>, summary: &str) {
    let fp = normalize_key(fingerprint);
    with_store(repo, true, |st| {
        let now = now_ms();
        st.decisions.retain(|d| d.fingerprint != fp);
        st.decisions.push(Decision {
            fingerprint: fp,
            question: question.chars().take(180).collect(),
            top_k,
            winner,
            summary: summary.chars().take(240).collect(),
            updated_ms: now,
        });
        if st.decisions.len() > MAX_DECISIONS {
            let drop_n = st.decisions.len() - MAX_DECISIONS;
            st.decisions.drain(0..drop_n);
        }
    });
}

pub fn is_swarm_task_handled(repo: &Path, task_fp: &str) -> bool {
    let fp = normalize_key(task_fp);
    with_store(repo, false, |st| st.handled_swarm_tasks.iter().any(|x| x == &fp))
}

pub fn mark_swarm_task_handled(repo: &Path, task_fp: &str) {
    let fp = normalize_key(task_fp);
    with_store(repo, true, |st| {
        if !st.handled_swarm_tasks.iter().any(|x| x == &fp) {
            st.handled_swarm_tasks.push(fp);
            if st.handled_swarm_tasks.len() > 80 {
                let drop_n = st.handled_swarm_tasks.len() - 80;
                st.handled_swarm_tasks.drain(0..drop_n);
            }
        }
    });
}

/// Parse `@claude`, `@codex`, `@gemini`, `@all`, `@swarm` mentions from `.halo/handoff.md` and `HANDOFF.md`.
pub fn parse_mentions(repo: &Path) -> Vec<Mention> {
    let mut out = Vec::new();
    let files = [
        (repo.join(".halo").join("handoff.md"), ".halo/handoff.md"),
        (repo.join("HANDOFF.md"), "HANDOFF.md"),
    ];
    let mut seen = HashSet::new();
    for (path, label) in files {
        let Ok(content) = fs::read_to_string(&path) else { continue };
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("```") {
                continue;
            }
            let lower = trimmed.to_lowercase();
            let targets = [
                ("@claude", "claude"),
                ("@codex", "codex"),
                ("@gemini", "gemini"),
                ("@all", "all"),
                ("@swarm", "all"),
            ];
            for (tag, who) in targets {
                if let Some(pos) = lower.find(tag) {
                    // Ensure token boundary before '@' (start of line or non-alphanumeric, avoids email addresses).
                    let boundary_ok = pos == 0
                        || !lower.as_bytes()[pos - 1].is_ascii_alphanumeric();
                    if !boundary_ok {
                        continue;
                    }
                    let id = format!("{}:{}:{}", label, who, normalize_key(trimmed));
                    if seen.insert(id.clone()) {
                        out.push(Mention {
                            id,
                            target: who.to_string(),
                            text: trimmed.chars().take(220).collect(),
                            source: label.to_string(),
                            line: idx + 1,
                        });
                    }
                }
            }
        }
    }
    out
}

/// Mentions in `handoff.md` that have not yet been processed by the swarm.
pub fn pending_mentions(repo: &Path) -> Vec<Mention> {
    let all = parse_mentions(repo);
    with_store(repo, false, |st| {
        all.into_iter()
            .filter(|m| !st.handled_mentions.iter().any(|h| h == &m.id))
            .collect()
    })
}

pub fn mark_mentions_handled(repo: &Path, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    with_store(repo, true, |st| {
        for id in ids {
            if !st.handled_mentions.iter().any(|h| h == id) {
                st.handled_mentions.push(id.clone());
            }
        }
        if st.handled_mentions.len() > 200 {
            let drop_n = st.handled_mentions.len() - 200;
            st.handled_mentions.drain(0..drop_n);
        }
    });
}

/// Fast ranked lookup from the single shared context memory for `agent` answering `query`.
pub fn query_prompt_context(repo: &Path, query: &str, agent: &str, max_facts: usize) -> String {
    let qtok = tokens(query);
    let mentions = parse_mentions(repo);
    with_store(repo, false, |st| {
        let mut s = String::new();

        // 1. Relevant facts ranked by token overlap + recency.
        let mut ranked_facts: Vec<(usize, u128, &Fact)> = st
            .facts
            .iter()
            .map(|f| {
                let ftok = tokens(&format!("{} {}", f.topic, f.text));
                let overlap = qtok.intersection(&ftok).count();
                (overlap, f.updated_ms, f)
            })
            .collect();
        ranked_facts.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let picked_facts: Vec<&Fact> = ranked_facts.into_iter().take(max_facts).map(|x| x.2).collect();
        if !picked_facts.is_empty() {
            s.push_str("Shared context memory (fast lookup — reuse these facts, avoid redundant searches):\n");
            for f in picked_facts {
                s.push_str(&format!("- [{} · {}] {}\n", f.topic, f.source, f.text));
            }
            s.push('\n');
        }

        // 2. Recent Top-K decisions.
        let recent_dec: Vec<&Decision> = st.decisions.iter().rev().take(6).collect();
        if !recent_dec.is_empty() {
            s.push_str("Recent Top-K swarm decisions:\n");
            for d in recent_dec {
                s.push_str(&format!("- Q: {} → {}\n", d.question, d.summary));
            }
            s.push('\n');
        }

        // 3. Active claims by other agents (so this agent avoids duplicating work).
        let other_claims: Vec<&Claim> = st.claims.values().filter(|c| c.agent != agent).collect();
        if !other_claims.is_empty() {
            s.push_str("Active claims by sibling agents (do not duplicate these):\n");
            for c in other_claims {
                s.push_str(&format!("- {} is handling `{}` ({})\n", c.agent, c.target, c.task));
            }
            s.push('\n');
        }

        // 4. Mentions in handoff.md relevant to this agent.
        let my_mentions: Vec<&Mention> = mentions
            .iter()
            .filter(|m| m.target == agent || m.target == "all")
            .rev()
            .take(8)
            .collect();
        if !my_mentions.is_empty() {
            s.push_str("Mentions for you in handoff.md:\n");
            for m in my_mentions {
                s.push_str(&format!("- ({}:{}) {}\n", m.source, m.line, m.text));
            }
            s.push('\n');
        }
        s
    })
}

pub fn summary_json(repo: &Path) -> Value {
    let pending = pending_mentions(repo);
    with_store(repo, false, |st| {
        let now = now_ms();
        let mut agent_claims: serde_json::Map<String, Value> = serde_json::Map::new();
        for c in st.claims.values() {
            if now.saturating_sub(c.updated_ms) < CLAIM_TTL_MS {
                let short = Path::new(&c.target)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&c.target)
                    .to_string();
                agent_claims.insert(c.agent.clone(), Value::String(short));
            }
        }
        json!({
            "path": context_path(repo),
            "facts": st.facts.len(),
            "claims": st.claims.len(),
            "decisions": st.decisions.len(),
            "pending_mentions": pending.len(),
            "agent_claims": agent_claims,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("halo-mem-{name}-{}", now_ms()));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn deduplicates_facts_and_prevents_duplicate_claims() {
        let repo = temp_repo("dedup");
        record_fact(&repo, "auth", "Claude uses OAuth only without API keys", "claude");
        record_fact(&repo, "auth", "Claude uses OAuth only without API keys", "codex");
        let sum = summary_json(&repo);
        assert_eq!(sum["facts"], 1);

        assert!(claim(&repo, "shell/trio.m", "claude", "kinematics"));
        // Different agent cannot claim the same active target.
        assert!(!claim(&repo, "shell/trio.m", "codex", "kinematics"));
        // Same agent can refresh its own claim.
        assert!(claim(&repo, "shell/trio.m", "claude", "kinematics v2"));
        release_claims(&repo, "claude");
        assert!(claim(&repo, "shell/trio.m", "codex", "review"));

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn parses_handoff_mentions_and_queries_context() {
        let repo = temp_repo("mentions");
        let halo = repo.join(".halo");
        let _ = fs::create_dir_all(&halo);
        fs::write(
            halo.join("handoff.md"),
            "# Handoff\n- @claude check OAuth status in agents.rs\n- @all avoid editing Zeus\n- email user@claude.dev should not match\n",
        )
        .unwrap();
        let ms = parse_mentions(&repo);
        assert_eq!(ms.len(), 2);
        assert!(ms.iter().any(|m| m.target == "claude"));
        assert!(ms.iter().any(|m| m.target == "all"));

        record_fact(&repo, "oauth", "strip ANTHROPIC_API_KEY in util.rs", "gemini");
        let ctx = query_prompt_context(&repo, "How should claude OAuth work?", "claude", 5);
        assert!(ctx.contains("strip ANTHROPIC_API_KEY"));
        assert!(ctx.contains("@claude check OAuth status"));
        assert!(ctx.contains("@all avoid editing Zeus"));

        let ids: Vec<String> = ms.iter().map(|m| m.id.clone()).collect();
        mark_mentions_handled(&repo, &ids);
        assert!(pending_mentions(&repo).is_empty());

        let _ = fs::remove_dir_all(&repo);
    }
}
