//! Lightweight durable append-only WAL event & step ledger (`durable-harness` / T3 Code pattern).
//!
//! Zero external database dependencies (keeps staticlib linking trivial on macOS & Windows):
//! - Appends fsync'd NDJSON records (`<repo>/.halo/ledger.wal`, always gitignored via `.halo/.gitignore`).
//! - Never writes to Zeus repos (Safety Rule 5).
//! - Provides monotonic sequence numbers, crash-safe replay (`replay_since`), automatic WAL
//!   compaction, and content-addressed step memoization keyed by `(repo_tree_oid, task_hash, agent, mode)`.

use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_WAL_RECORDS: usize = 1500;
const KEEP_WAL_RECORDS: usize = 600;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LedgerEvent {
    RunStarted {
        run_type: String,
        lane: String,
        coordinator: String,
        repo_tree_oid: String,
        task_hash: String,
    },
    StepCompleted {
        step_key: String,
        agent: String,
        transport: String,
        elapsed_ms: u64,
        ok: bool,
        summary: String,
        payload: Value,
    },
    VerifyRecorded {
        round: usize,
        patch_hash: String,
        ok: bool,
        ran: bool,
        summary: String,
        elapsed_ms: u64,
    },
    CheckpointRecorded {
        stage: String,
        git_ref: String,
        oid: String,
    },
    CoordinatorDecision {
        coordinator: String,
        action: String,
        reason: String,
        chosen_agent: Option<String>,
    },
    RunFinished {
        accepted: bool,
        agreed_votes: usize,
        winner: Option<String>,
        elapsed_ms: u64,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LedgerRecord {
    pub seq: u64,
    pub ts_ms: u128,
    pub run_id: String,
    pub event: LedgerEvent,
}

struct RepoLedgerState {
    next_seq: u64,
    count: usize,
    loaded: bool,
}

fn repo_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<RepoLedgerState>>>> {
    static L: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<RepoLedgerState>>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_for(repo: &Path) -> Arc<Mutex<RepoLedgerState>> {
    let key = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut map = repo_locks().lock().unwrap();
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(RepoLedgerState { next_seq: 1, count: 0, loaded: false })))
        .clone()
}

pub fn wal_path(repo: &Path) -> PathBuf {
    repo.join(".halo").join("ledger.wal")
}

fn ensure_halo_dir(repo: &Path) -> std::io::Result<()> {
    let dir = repo.join(".halo");
    fs::create_dir_all(&dir)?;
    let gi = dir.join(".gitignore");
    if !gi.exists() {
        let _ = fs::write(gi, "*\n");
    }
    Ok(())
}

fn read_records_raw(path: &Path) -> Vec<LedgerRecord> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Gracefully skip any truncated trailing line after an unclean shutdown.
        if let Ok(rec) = serde_json::from_str::<LedgerRecord>(trimmed) {
            out.push(rec);
        }
    }
    out
}

/// Append one durable event record to `<repo>/.halo/ledger.wal` with `sync_data()`.
/// Returns the assigned monotonic sequence number.
pub fn append(repo: &Path, run_id: &str, event: LedgerEvent) -> Option<u64> {
    if crate::swarm::is_zeus_repo(repo) {
        return None;
    }
    let lock = lock_for(repo);
    let mut state = lock.lock().unwrap();
    let path = wal_path(repo);

    if !state.loaded {
        let existing = read_records_raw(&path);
        state.next_seq = existing.last().map(|r| r.seq + 1).unwrap_or(1);
        state.count = existing.len();
        state.loaded = true;
    }

    if ensure_halo_dir(repo).is_err() {
        return None;
    }

    let seq = state.next_seq;
    let rec = LedgerRecord {
        seq,
        ts_ms: now_ms(),
        run_id: run_id.to_string(),
        event,
    };
    let Ok(mut line) = serde_json::to_string(&rec) else {
        return None;
    };
    line.push('\n');

    let write_ok = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| {
            f.write_all(line.as_bytes())?;
            f.sync_data()
        })
        .is_ok();

    if !write_ok {
        return None;
    }

    state.next_seq += 1;
    state.count += 1;

    // Compact WAL atomically once it exceeds MAX_WAL_RECORDS so disk footprint stays bounded.
    if state.count > MAX_WAL_RECORDS {
        let all = read_records_raw(&path);
        let skip = all.len().saturating_sub(KEEP_WAL_RECORDS);
        let mut compacted = String::new();
        for r in &all[skip..] {
            if let Ok(s) = serde_json::to_string(r) {
                compacted.push_str(&s);
                compacted.push('\n');
            }
        }
        let tmp = path.with_extension("wal.tmp");
        if fs::write(&tmp, compacted).is_ok() && fs::rename(&tmp, &path).is_ok() {
            state.count = all.len() - skip;
        }
    }

    Some(seq)
}

/// Replay all durable ledger records with `seq > since_seq` in order.
pub fn replay_since(repo: &Path, since_seq: u64) -> Vec<LedgerRecord> {
    let path = wal_path(repo);
    read_records_raw(&path)
        .into_iter()
        .filter(|r| r.seq > since_seq)
        .collect()
}

/// Content-addressed step memoization lookup: returns the most recent successful `StepCompleted`
/// payload matching `step_key` within `max_age_ms`.
pub fn lookup_cached_step(repo: &Path, step_key: &str, max_age_ms: u128) -> Option<Value> {
    if step_key.is_empty() {
        return None;
    }
    let now = now_ms();
    let records = read_records_raw(&wal_path(repo));
    for rec in records.into_iter().rev() {
        if now.saturating_sub(rec.ts_ms) > max_age_ms {
            break;
        }
        if let LedgerEvent::StepCompleted {
            step_key: k,
            ok: true,
            payload,
            ..
        } = rec.event
        {
            if k == step_key {
                return Some(payload);
            }
        }
    }
    None
}

/// Compact JSON summary of the durable ledger for `repo`.
pub fn summary_json(repo: &Path) -> Value {
    let path = wal_path(repo);
    let recs = read_records_raw(&path);
    let last_seq = recs.last().map(|r| r.seq).unwrap_or(0);
    let runs = recs
        .iter()
        .filter(|r| matches!(r.event, LedgerEvent::RunStarted { .. }))
        .count();
    json!({
        "wal_path": path,
        "events": recs.len(),
        "last_seq": last_seq,
        "runs": runs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("halo-ledger-{tag}-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn wal_appends_replays_recovers_corrupt_tail_and_memoizes_steps() {
        let repo = temp_repo("wal");
        let s1 = append(
            &repo,
            "run-1",
            LedgerEvent::RunStarted {
                run_type: "swarm".into(),
                lane: "lane1_single_file".into(),
                coordinator: "antigravity".into(),
                repo_tree_oid: "abc123".into(),
                task_hash: "deadbeef".into(),
            },
        )
        .expect("seq 1");
        let s2 = append(
            &repo,
            "run-1",
            LedgerEvent::StepCompleted {
                step_key: "abc123:deadbeef:claude:lane1".into(),
                agent: "claude".into(),
                transport: "claude-stream-json".into(),
                elapsed_ms: 1420,
                ok: true,
                summary: "Added overflow check".into(),
                payload: json!({ "proposal": "Added overflow check", "confidence": 92 }),
            },
        )
        .expect("seq 2");
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);

        // Simulate a partial/corrupt trailing write from an abrupt crash.
        let mut f = OpenOptions::new().append(true).open(wal_path(&repo)).unwrap();
        f.write_all(b"{\"seq\":3,\"truncated_corrupt").unwrap();

        let replayed = replay_since(&repo, 0);
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[0].seq, 1);
        assert_eq!(replayed[1].seq, 2);

        let since1 = replay_since(&repo, 1);
        assert_eq!(since1.len(), 1);
        assert_eq!(since1[0].seq, 2);

        let cached = lookup_cached_step(&repo, "abc123:deadbeef:claude:lane1", 60_000)
            .expect("cached step hit");
        assert_eq!(cached["proposal"], "Added overflow check");
        assert!(lookup_cached_step(&repo, "different-tree:deadbeef:claude:lane1", 60_000).is_none());

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn wal_respects_zeus_safety_rule() {
        let zeus = std::env::temp_dir().join(format!("zeus-ledger-test-{}", now_ms()));
        let _ = fs::create_dir_all(&zeus);
        assert!(append(
            &zeus,
            "run-z",
            LedgerEvent::RunFinished { accepted: false, agreed_votes: 0, winner: None, elapsed_ms: 1 }
        )
        .is_none());
        assert!(!wal_path(&zeus).exists());
        let _ = fs::remove_dir_all(&zeus);
    }
}
