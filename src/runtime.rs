//! Process-local runtime shared by the overlay's FFI calls.
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    io::Write,
    process::{Child, Command},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Instant,
};

thread_local! {static STOP: RefCell<Option<Arc<AtomicBool>>> = const {RefCell::new(None)};}
pub fn cancelled() -> bool {
    STOP.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|v| v.load(Ordering::Acquire))
    })
}
#[derive(Default)]
pub struct Workers {
    stop: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}
impl Workers {
    pub fn spawn(&mut self, f: impl FnOnce() + Send + 'static) {
        let stop = self.stop.clone();
        self.threads.push(thread::spawn(move || {
            STOP.with(|s| s.replace(Some(stop)));
            f()
        }));
    }
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
    }
    pub fn finish(self, emit: &mut dyn FnMut(&Value)) {
        let start = Instant::now();
        drop(self);
        emit(&json!({"event":"cancellation","duration_ms":start.elapsed().as_millis()}));
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.cancel();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
/// Serialize only pipe creation and spawn. Concurrent spawns on macOS can
/// otherwise inherit a sibling's pipe and hold its EOF until the slowest exit.
pub fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SPAWN.lock().unwrap();
    if cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
}
pub fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // Only called for children spawned in their own process group.
        unsafe {
            kill(-(child.id() as i32), 9);
        }
    }
    #[cfg(windows)]
    {
        let _ = crate::util::hide_console(Command::new("taskkill").args([
            "/T",
            "/F",
            "/PID",
            &child.id().to_string(),
        ]))
        .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn instrument(
    mut emit: impl FnMut(&Value),
    run: impl FnOnce(&mut dyn FnMut(&Value)) -> Value,
) -> Value {
    let start = Instant::now();
    let id = format!("{}-{}", std::process::id(), crate::util::new_id());
    let mut journal = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::util::sub_dir("journal").join(format!("{id}.jsonl")))
        .ok();
    let mut seq = 0;
    let mut timing = json!({"process_startup_ms":null,"first_activity_ms":null,"first_proposal_ms":null,"quorum_ms":null,"git_prep_ms":0,"verification_ms":0,"application_ms":0,"cancellation_ms":0});
    let mut send = |mut ev: Value| {
        seq += 1;
        ev["run_id"] = json!(id);
        ev["seq"] = json!(seq);
        ev["elapsed_ms"] = json!(start.elapsed().as_millis());
        if let Some(file) = journal.as_mut() {
            let _ = writeln!(file, "{ev}");
        }
        emit(&ev);
    };
    send(json!({"event":"started"}));
    let mut result = run(&mut |ev| {
        let key = match ev["event"].as_str().unwrap_or_default() {
            "status" if ev["status"] == "started" => "process_startup_ms",
            "status" if ev["status"] == "active" => "first_activity_ms",
            "proposal" | "vote" => "first_proposal_ms",
            "quorum" => "quorum_ms",
            "git_prep" => "git_prep_ms",
            "verify" => "verification_ms",
            "applied" | "application_failed" => "application_ms",
            "cancellation" => "cancellation_ms",
            _ => "",
        };
        if !key.is_empty() {
            if let Some(d) = ev["duration_ms"].as_u64() {
                timing[key] = json!(timing[key].as_u64().unwrap_or(0) + d);
            } else if timing[key].is_null() {
                timing[key] = json!(start.elapsed().as_millis());
            }
        }
        send(ev.clone());
    });
    timing["total_ms"] = json!(start.elapsed().as_millis());
    result["timings"] = timing;
    result["run_id"] = json!(id);
    send(
        json!({"event":"timings","timings":result["timings"],"accepted":result["accepted"],"verify":result["verify"]}),
    );
    result
}

pub fn cleanup_on_exit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        extern "C" {
            fn atexit(f: extern "C" fn()) -> i32;
        }
        extern "C" fn cleanup() {
            crate::warm::shutdown();
            crate::workspace::shutdown();
        }
        unsafe {
            atexit(cleanup);
        }
    });
}
