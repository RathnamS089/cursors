//! Run one live Halo 3-agent swarm round on a repo from the CLI, streaming events live.
//!   ~/.cargo/bin/cargo run --release --example swarm_run -- /path/to/repo "task summary"
use fixcore::swarm::{run_stream, SwarmReq};

fn main() {
    let repo = std::env::args().nth(1).expect("usage: swarm_run <repo> [task] [focus_file] [--edit]");
    let task = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "Review the C++17 to Rust export and answer @mentions in handoff.md".into());
    let focus_file = std::env::args()
        .nth(3)
        .filter(|s| s != "--edit")
        .unwrap_or_else(|| "rust/crates/aether-core/src/lib.rs".into());
    let allow_edits = std::env::args().any(|a| a == "--edit");
    let req = SwarmReq {
        repo,
        task,
        focus_file,
        app: "Visual Studio Code".into(),
        top_k: 2,
        allow_edits,
        task_fp: format!("live-proto-{}", std::process::id()),
        coordinator: "antigravity".into(),
        quarrel_on_error: true,
        write_in_editor: false,
        allow_single_verified: false,
    };
    let res = run_stream(req, |ev| {
        println!("[stream] {ev}");
    });
    println!("\n=== SWARM RESULT ===\n{}", serde_json::to_string_pretty(&res).unwrap());
}
