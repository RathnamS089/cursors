#![cfg(unix)]
use fixcore::{
    git::git,
    swarm::{run_stream, SwarmReq},
    trio::vote_stream,
};
use serde_json::{json, Value};
use std::{env, fs, os::unix::fs::PermissionsExt, time::Instant};

#[test]
fn animation_only_moves_cursors() {
    let body = include_str!("../shell/trio.m")
        .split("- (void)showAppliedDiffs:")
        .last()
        .unwrap()
        .split("\n}")
        .next()
        .unwrap();
    assert!(body.contains("[self move:"));
    for forbidden in [
        "writeToFile",
        "editor-stream",
        "writeCodeInEditor",
        "editor.edit",
    ] {
        assert!(!body.contains(forbidden))
    }
}

// One process owns this fixture's HOME. No real provider, sign-in or network access.
#[test]
fn local_harness() {
    let home = env::temp_dir().join(format!("halo-test-{}", fixcore::util::new_id()));
    let repo = home.join("fixture");
    let bin = home.join(".local/bin");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(home.join(".cargo/bin")).unwrap();
    let cargo = env::var_os("CARGO").unwrap();
    std::os::unix::fs::symlink(cargo, home.join(".cargo/bin/cargo")).unwrap();
    env::set_var("HOME", &home);
    env::set_var("HALO_HOME", home.join("state"));
    env::set_var("HALO_WARM", "1");
    env::remove_var("HALO_MODE");
    env::set_var("OPENAI_API_KEY", "must-be-removed");
    for name in ["claude", "codex", "agy"] {
        let path = bin.join(name);
        fs::write(&path,r#"#!/bin/sh
test -z "$OPENAI_API_KEY" || exit 9
case "$1 $2" in
  'app-server '*|'acp '*|'-p --input-format') echo unsupported; exit 1;;
esac
if [ "${0##*/}" = agy ]; then
  if [ -e "$HOME/split" ]; then exit 1; fi
  (sleep 4; touch "$HOME/stale") &
  echo $! > "$HOME/descendant"
  wait; exit 1
fi
sleep .12
case "$*" in
  *'Review the exact'*)
    echo "${0##*/}" >> "$HOME/reviewers"
    if [ -e "$HOME/reject" ]; then echo REJECT; else echo APPROVE; fi;;
  *'unique exact substring'*)
    if [ -e "$HOME/plan" ]; then echo "PROPOSAL: return two"; exit 0; fi
    after=2
    if [ -e "$HOME/split" ] && [ "${0##*/}" = codex ]; then after=3; fi
    confidence=90
    if [ "$after" = 3 ]; then confidence=80; fi
    printf '{"file":"src/lib.rs","intent":"return two","before":"= 1;","after":"= %s;","confidence":%s,"verification":"cargo test"}\n' "$after" "$confidence";;
  *'Edit the target file'*) echo "${0##*/}" >> "$HOME/implementers"; echo 'pub const A:i32 = 2;' > src/lib.rs; echo 'PROPOSAL: return two';;
  *) echo 'PICK: 1'; echo 'WHY: safe';;
esac
"#).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let g = |args: &[&str]| git(&repo, args).unwrap();
    g(&["init", "-q"]);
    fs::write(repo.join("src/lib.rs"), "pub const A:i32 = 0;\n").unwrap();
    fs::write(repo.join("deleted"), "delete").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    g(&["add", "."]);
    g(&[
        "-c",
        "user.name=Halo",
        "-c",
        "user.email=h@localhost",
        "commit",
        "-qm",
        "base",
    ]);
    let file = repo.join("src/lib.rs");
    let original = "pub const A:i32 = 1;\n";
    fs::write(&file, original).unwrap();
    g(&["add", "src/lib.rs"]);
    fs::remove_file(repo.join("deleted")).unwrap();
    fs::create_dir(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/check.rs"),r#"#[test] fn check(){assert_eq!(fixture::A,2);assert!(!std::path::Path::new("deleted").exists());}"#).unwrap();
    let index = g(&["write-tree"]);
    let start = Instant::now();
    let mut events = vec![];
    let v = vote_stream(
        serde_json::from_value(json!({"question":"pick","options":["A","B"],"repo":repo})).unwrap(),
        |e| events.push(e.clone()),
    );
    eprintln!("vote {}", v["timings"]);
    assert_eq!(v["accepted"], true, "{v}");
    assert!(start.elapsed().as_secs() < 3);
    assert!(events.iter().any(|e| e["status"] == "fallback"));
    let pid = fs::read_to_string(home.join("descendant")).unwrap();
    assert!(!std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .unwrap()
        .status
        .success());
    let req:SwarmReq=serde_json::from_value(json!({"repo":repo,"task":"return two","focus_file":"src/lib.rs","quarrel_on_error":false,"coordinator":"native"})).unwrap();
    events.clear();
    let v = run_stream(req.clone(), |e| events.push(e.clone()));
    eprintln!("fast {}", v["timings"]);
    assert_eq!(v["accepted"], true, "{v}");
    assert_eq!(v["verify"]["status"], "passed");
    assert!(v["timings"]["quorum_ms"].as_u64().unwrap() < 3000);
    assert_eq!(g(&["write-tree"]), index);
    assert!(!repo.join("Cargo.lock").exists());
    assert!(fs::read_to_string(&file).unwrap().contains("= 2;"));
    assert!(
        events.iter().position(|e| e["event"] == "verify").unwrap()
            < events.iter().position(|e| e["event"] == "applied").unwrap()
    );
    for key in [
        "first_activity_ms",
        "process_startup_ms",
        "first_proposal_ms",
        "quorum_ms",
        "total_ms",
        "git_prep_ms",
        "verification_ms",
        "application_ms",
        "cancellation_ms",
    ] {
        assert!(v["timings"][key].is_number())
    }
    let journal = fs::read_to_string(
        home.join("state/journal")
            .join(format!("{}.jsonl", v["run_id"].as_str().unwrap())),
    )
    .unwrap();
    assert_eq!(
        journal
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>(),
        events
    );
    fs::write(&file, original).unwrap();
    fs::write(home.join("split"), "").unwrap();
    let mut reviewed = false;
    let v = run_stream(req.clone(), |e| {
        if e["event"] == "reviewing" {
            reviewed = true;
        }
        if e["event"] == "verify" {
            fs::write(&file, "// concurrent edit\n").unwrap();
        }
    });
    assert!(
        reviewed && v["verify"]["ok"] == true && v["accepted"] == false,
        "{v}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "// concurrent edit\n");
    fs::write(&file, original).unwrap();
    fs::write(home.join("reject"), "").unwrap();
    let rejected = run_stream(req.clone(), |_| {});
    assert_eq!(rejected["accepted"], false);
    assert_eq!(rejected["verify"]["ran"], false);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    fs::remove_file(home.join("reject")).unwrap();
    fs::write(home.join("plan"), "").unwrap();
    let approved = run_stream(req.clone(), |_| {});
    assert_eq!(approved["accepted"], true, "{approved}");
    let authors = fs::read_to_string(home.join("implementers")).unwrap();
    assert_eq!(authors.lines().count(), 1);
    let reviewers = fs::read_to_string(home.join("reviewers")).unwrap();
    assert_ne!(authors.trim(), reviewers.lines().last().unwrap());
    fs::write(&file, original).unwrap();
    fs::remove_file(home.join("split")).unwrap();
    env::set_var("HALO_MODE", "full");
    fs::write(repo.join("tests/check.rs"), "compile_error!(\"reject\");").unwrap();
    let v = run_stream(req.clone(), |_| {});
    assert_eq!(v["verify"]["status"], "failed", "{v}");
    assert_eq!(v["accepted"], false);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    fs::remove_file(repo.join("Cargo.toml")).unwrap();
    let v = run_stream(req, |_| {});
    assert_eq!(v["verify"]["status"], "skipped");
    assert_eq!(v["accepted"], false);
    assert!(!home.join("stale").exists());
    fs::remove_dir_all(home).unwrap();
}
