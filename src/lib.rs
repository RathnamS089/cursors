//! Halo core, called from the Objective-C shell through a small C interface.
//! Every function takes and returns UTF-8 C strings; JSON in, JSON out.
//! Strings returned to C must be freed with `fx_free`.

pub mod agents;
pub mod auto;
pub mod consensus;
pub mod converse;
pub mod cursors;
pub mod engine;
pub mod freefall;
pub mod git;
pub mod help;
#[cfg(test)]
mod realtest;
pub mod trace;
pub mod trio;
pub mod util;
pub mod watch;

use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};

fn arg(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

fn ret(v: Value) -> *mut c_char {
    CString::new(v.to_string()).unwrap_or_default().into_raw()
}

/// Load the config and start the sign-in checks. Returns the first snapshot.
#[no_mangle]
pub extern "C" fn fx_init() -> *mut c_char {
    engine::refresh_sign_in();
    ret(engine::snapshot())
}

/// Everything the panel shows: repo, sign-ins, jobs and their runs, and a version that
/// changes whenever anything does.
#[no_mangle]
pub extern "C" fn fx_snapshot() -> *mut c_char {
    ret(engine::snapshot())
}

#[no_mangle]
pub extern "C" fn fx_set_repo(path: *const c_char) -> *mut c_char {
    ret(engine::set_repo(&arg(path)))
}

#[no_mangle]
pub extern "C" fn fx_set_gemini_model(model: *const c_char) {
    engine::set_gemini_model(&arg(model));
}

/// `{ "mode": "fix" | "talk", "text": "...", "agents": ["claude", ...], "screen": true }`.
/// Blocks while the screenshot is taken; call it off the main thread.
#[no_mangle]
pub extern "C" fn fx_submit(request: *const c_char) -> *mut c_char {
    match serde_json::from_str::<engine::Request>(&arg(request)) {
        Ok(r) => ret(engine::submit(r)),
        Err(e) => ret(json!({ "ok": false, "error": format!("bad request: {e}") })),
    }
}

#[no_mangle]
pub extern "C" fn fx_accept(job: *const c_char, agent: *const c_char) -> *mut c_char {
    ret(engine::accept(&arg(job), &arg(agent)))
}

#[no_mangle]
pub extern "C" fn fx_discard(job: *const c_char, agent: *const c_char) -> *mut c_char {
    ret(engine::discard(&arg(job), &arg(agent)))
}

#[no_mangle]
pub extern "C" fn fx_refresh_sign_in() {
    engine::refresh_sign_in();
}

/// The Terminal command that signs `agent` in through its own browser login.
#[no_mangle]
pub extern "C" fn fx_login_command(agent: *const c_char) -> *mut c_char {
    CString::new(agents::login_command(&arg(agent))).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "C" fn fx_clear_talk() {
    engine::clear_talk();
}

/// The newest fix run's trace: `{ run_id, now_ms, running, agents, all_three_started, spans }`.
/// Each span is `{ id, parent_id, label, kind, status, start_ms, end_ms, detail, attempt }`.
#[no_mangle]
pub extern "C" fn fx_trace() -> *mut c_char {
    ret(engine::trace_json())
}

/// Watch mode: the person's own agents, read from their session logs. `repo` (may be empty)
/// keeps only sessions working in that folder. `{ trace, agents, goals, now }`.
#[no_mangle]
pub extern "C" fn fx_watch(repo: *const c_char) -> *mut c_char {
    let r = arg(repo);
    ret(watch::snapshot(if r.is_empty() { None } else { Some(r.as_str()) }, util::now_ms()))
}

/// `{ "text": "...", "agents": ["codex"] }` (no agents: all of them).
#[no_mangle]
pub extern "C" fn fx_watch_goal(request: *const c_char) -> *mut c_char {
    let v: Value = serde_json::from_str(&arg(request)).unwrap_or(Value::Null);
    let agents = v["agents"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    ret(watch::add_goal(v["text"].as_str().unwrap_or(""), agents))
}

#[no_mangle]
pub extern "C" fn fx_watch_remove_goal(id: u32) {
    watch::remove_goal(id);
}

/// One screen check (Watch, every second; the core keeps to its own interval).
/// `{ "bundle": "...", "name": "...", "title": "..." }`: the app in front.
#[no_mangle]
pub extern "C" fn fx_watch_screen(front: *const c_char) -> *mut c_char {
    let v: Value = serde_json::from_str(&arg(front)).unwrap_or(Value::Null);
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let f = help::FrontApp { bundle: s("bundle"), name: s("name"), title: s("title") };
    if v["screen_ok"].as_bool() == Some(false) {
        return ret(help::no_permission());
    }
    let now = util::now_ms();
    ret(help::tick(f, watch::recent(now), watch::working(now)))
}

/// Send, from a click only: `{ "text": "...", "agents": ["codex"], "suggestion": 3 }`.
/// Types the text into that agent's window through Freefall (Drive), then Return.
#[no_mangle]
pub extern "C" fn fx_watch_send(request: *const c_char) -> *mut c_char {
    let v: Value = serde_json::from_str(&arg(request)).unwrap_or(Value::Null);
    let agents = v["agents"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let sug = v["suggestion"].as_u64().map(|x| x as u32);
    ret(help::send(agents, v["text"].as_str().unwrap_or(""), sug))
}

/// Start a conversation: `{ "text": "@codex add a --json flag", "repo": "/path" }`.
#[no_mangle]
pub extern "C" fn fx_converse_start(request: *const c_char) -> *mut c_char {
    let v: Value = serde_json::from_str(&arg(request)).unwrap_or(Value::Null);
    let repo = v["repo"].as_str().filter(|r| !r.is_empty());
    ret(converse::start(v["text"].as_str().unwrap_or(""), repo))
}

/// Auto-talk on or off.
#[no_mangle]
pub extern "C" fn fx_auto_set(on: bool) {
    auto::set(on);
}

/// Start an automatic exchange that waited for a click.
#[no_mangle]
pub extern "C" fn fx_converse_run(id: u32) -> *mut c_char {
    ret(auto::start_ready(id))
}

#[no_mangle]
pub extern "C" fn fx_converse_stop(id: u32) {
    converse::stop(id);
}

#[no_mangle]
pub extern "C" fn fx_converse_close(id: u32) {
    converse::close(id);
}

#[no_mangle]
pub extern "C" fn fx_watch_dismiss(id: u32) {
    help::dismiss(id);
}

/// Made-up sessions for the offscreen layout snapshot (`make snapshot`); reads no logs.
#[no_mangle]
pub extern "C" fn fx_watch_fixture() -> *mut c_char {
    ret(watch::fixture(util::now_ms()))
}

/// Agent cursors: which file each working agent is on, for the colored pointers the panel
/// draws over code editors. Reads logs only. `fixture` != 0 returns made-up pointers.
#[no_mangle]
pub extern "C" fn fx_cursors(fixture: i32) -> *mut c_char {
    if fixture != 0 {
        return ret(cursors::fixture());
    }
    let now = util::now_ms();
    ret(cursors::presences(&watch::sessions(None), now))
}

#[no_mangle]
pub extern "C" fn fx_free(s: *mut c_char) {
    if !s.is_null() {
        unsafe { drop(CString::from_raw(s)) };
    }
}

/// Three cursors: `{ question, options, repo, app, prior? }` → `{ votes, errors, handoff }`.
/// Runs the three agent CLIs at once; blocks, so call it off the main thread.
#[no_mangle]
pub extern "C" fn fx_trio_vote(request: *const c_char) -> *mut c_char {
    match serde_json::from_str::<trio::Ask>(&arg(request)) {
        Ok(a) => ret(trio::vote(a)),
        Err(e) => ret(json!({ "votes": [], "errors": [{ "agent": "", "error": format!("bad request: {e}") }] })),
    }
}

/// Write the outcome of a choice into the shared handoff notebook.
#[no_mangle]
pub extern "C" fn fx_trio_record(repo: *const c_char, line: *const c_char) {
    trio::record(&arg(repo), &arg(line));
}
