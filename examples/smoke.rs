//! End-to-end check without the UI: a tiny repo with a bug, a fix job for every signed-in
//! agent, a talk job, then accept the first ready fix and discard the rest.
//!   cargo run --release --example smoke -- /path/to/empty/dir
use fixcore::engine::{self, Request};
use std::{path::Path, process::Command, thread, time::Duration};

fn main() {
    let dir = std::env::args().nth(1).expect("dir");
    let d = Path::new(&dir);
    std::fs::create_dir_all(d).unwrap();
    std::fs::write(d.join("add.js"), "// Adds two numbers.\nfunction add(a, b) {\n  return a - b;\n}\nmodule.exports = { add };\n").unwrap();
    for a in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]] {
        Command::new("git").args(a).current_dir(d).status().unwrap();
    }
    engine::refresh_sign_in();
    thread::sleep(Duration::from_secs(15));
    let snap = engine::snapshot();
    println!("sign-in: {}", snap["sign_in"]);
    println!("repo: {}", engine::set_repo(&dir));
    let ready: Vec<String> = snap["sign_in"].as_object().unwrap().iter().filter(|(_, v)| *v == "ready").map(|(k, _)| k.clone()).collect();
    let fix = engine::submit(Request { mode: "fix".into(), text: "fix this: add() in add.js subtracts instead of adding".into(), agents: ready.clone(), screen: true, ..Default::default() });
    println!("fix job: {fix}");
    let talk = engine::submit(Request { mode: "talk".into(), text: "In one sentence, what does this project do?".into(), agents: vec![ready[0].clone()], screen: false, ..Default::default() });
    println!("talk job: {talk}");
    loop {
        thread::sleep(Duration::from_secs(10));
        let s = engine::snapshot();
        let runs: Vec<(String, String, String)> = s["jobs"].as_array().unwrap().iter()
            .flat_map(|j| j["runs"].as_array().unwrap().iter().map(move |r| (j["id"].as_str().unwrap().to_string(), r["agent"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string())))
            .collect();
        println!("{:?}", runs.iter().map(|r| format!("{}:{}", r.1, r.2)).collect::<Vec<_>>());
        if runs.iter().all(|r| !matches!(r.2.as_str(), "queued" | "working" | "reviewing")) {
            println!("{}", serde_json::to_string_pretty(&s["jobs"]).unwrap());
            let mut accepted = false;
            for (job, agent, state) in runs {
                if state != "ready" { continue; }
                if !accepted { println!("accept {agent}: {}", engine::accept(&job, &agent)); accepted = true; }
                else { println!("discard {agent}: {}", engine::discard(&job, &agent)); }
            }
            break;
        }
    }
    let log = Command::new("git").args(["log", "--oneline", "--all"]).current_dir(d).output().unwrap();
    println!("{}", String::from_utf8_lossy(&log.stdout));
    println!("{}", std::fs::read_to_string(d.join("add.js")).unwrap());
}
