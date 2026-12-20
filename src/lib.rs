//! Halo core, called from the Objective-C shell through a small C interface.
//! Every function takes and returns UTF-8 C strings; JSON in, JSON out.
//! Strings returned to C must be freed with `fx_free`.

pub mod agents;
pub mod consensus;
pub mod coordinator;
pub mod freefall;
pub mod git;
pub mod harness;
pub mod ledger;
pub mod memory;
pub mod swarm;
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

/// The Terminal command that signs `agent` in through its own browser OAuth login.
#[no_mangle]
pub extern "C" fn fx_login_command(agent: *const c_char) -> *mut c_char {
    CString::new(agents::login_command(&arg(agent))).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "C" fn fx_free(s: *mut c_char) {
    if !s.is_null() {
        unsafe { drop(CString::from_raw(s)) };
    }
}

/// Callback invoked as each agent reports status, votes, or errors during streaming FFI calls.
pub type FxTrioCb = extern "C" fn(*const c_char, *mut std::ffi::c_void);

/// Three cursors: `{ question, options, repo, app, prior? }` → `{ votes, errors, handoff }`.
/// Runs the three agent CLIs at once; blocks, so call it off the main thread.
#[no_mangle]
pub extern "C" fn fx_trio_vote(request: *const c_char) -> *mut c_char {
    fx_trio_vote_stream(request, None, std::ptr::null_mut())
}

/// Streaming variant of `fx_trio_vote`: invokes `cb(event_json, ctx)` on each agent update
/// (`status`, `vote`, or `error`) as soon as it arrives, then returns the full result JSON.
#[no_mangle]
pub extern "C" fn fx_trio_vote_stream(
    request: *const c_char,
    cb: Option<FxTrioCb>,
    ctx: *mut std::ffi::c_void,
) -> *mut c_char {
    match serde_json::from_str::<trio::Ask>(&arg(request)) {
        Ok(a) => ret(trio::vote_stream(a, |ev| {
            if let Some(f) = cb {
                if let Ok(cs) = CString::new(ev.to_string()) {
                    f(cs.as_ptr(), ctx);
                }
            }
        })),
        Err(e) => ret(json!({ "votes": [], "errors": [{ "agent": "", "error": format!("bad request: {e}") }] })),
    }
}

/// Write the outcome of a choice into the shared handoff notebook.
#[no_mangle]
pub extern "C" fn fx_trio_record(repo: *const c_char, line: *const c_char) {
    trio::record(&arg(repo), &arg(line));
}

/// OAuth sign-in state for all three agents (`ready` | `signin` | `missing`); never accepts API keys.
#[no_mangle]
pub extern "C" fn fx_agent_auth_status() -> *mut c_char {
    ret(json!({
        "claude": agents::sign_in_state("claude"),
        "codex": agents::sign_in_state("codex"),
        "gemini": agents::sign_in_state("gemini"),
    }))
}

/// Poll main-agent activity (for `repo` only), pending `handoff.md` mentions, shared memory & Freefall status.
#[no_mangle]
pub extern "C" fn fx_swarm_poll(repo: *const c_char) -> *mut c_char {
    ret(swarm::poll(&arg(repo)))
}

/// Run a 3-agent swarm round in parallel (own files + isolated worktrees + shared context memory + Top-K).
#[no_mangle]
pub extern "C" fn fx_swarm_run_stream(
    request: *const c_char,
    cb: Option<FxTrioCb>,
    ctx: *mut std::ffi::c_void,
) -> *mut c_char {
    match serde_json::from_str::<swarm::SwarmReq>(&arg(request)) {
        Ok(req) => ret(swarm::run_stream(req, |ev| {
            if let Some(f) = cb {
                if let Ok(cs) = CString::new(ev.to_string()) {
                    f(cs.as_ptr(), ctx);
                }
            }
        })),
        Err(e) => ret(json!({ "top_k": [], "errors": [{ "agent": "", "error": format!("bad request: {e}") }] })),
    }
}

/// Availability of Freefall (open-source fast device control backend).
#[no_mangle]
pub extern "C" fn fx_freefall_status() -> *mut c_char {
    ret(freefall::status_json())
}
