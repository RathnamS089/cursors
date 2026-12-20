//! Paths, environment and process helpers shared by the core.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Cooperative + hard cancellation token shared across parallel agent workers.
/// When triggered (e.g., on 2/3 quorum or wall deadline), active subprocesses are
/// killed immediately (entire process group on Unix) with zero orphaned children.
#[derive(Clone, Default, Debug)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Put the spawned child in its own process group (PGID == child PID on Unix) so
/// `kill_child_tree` can terminate the child AND every descendant it spawned.
pub fn isolate_process_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn setpgid(pid: i32, pgid: i32) -> i32;
        }
        unsafe {
            cmd.pre_exec(|| {
                let _ = setpgid(0, 0);
                Ok(())
            });
        }
    }
    cmd
}

/// Terminate `child` and all descendant processes in its process group, then reap it.
pub fn kill_child_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if pid > 1 {
            // Negative PID targets the entire process group created by `isolate_process_group`.
            unsafe {
                let _ = kill(-(pid as i32), SIGKILL);
                let _ = kill(pid as i32, SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        // Sweep the process group AFTER the leader has been reaped so any descendant
        // that finished `fork`/`posix_spawn` concurrently with the first kill is also killed.
        if pid > 1 {
            for _ in 0..3 {
                let alive = unsafe { kill(-(pid as i32), SIGKILL) } == 0;
                if !alive {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        return;
    }
    #[cfg(windows)]
    {
        if pid > 0 {
            let mut tk = Command::new("taskkill");
            hide_console(&mut tk);
            let _ = tk
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Stable 64-bit FNV-1a hash helper (zero extra dependencies, deterministic across platforms).
pub fn fnv1a_hex(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn home() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        if let (Ok(d), Ok(p)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            if !d.is_empty() || !p.is_empty() {
                return PathBuf::from(format!("{d}{p}"));
            }
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| {
        if cfg!(windows) { "C:\\".into() } else { "/".into() }
    }))
}

/// ~/.halo (override with HALO_HOME, or the older FIX_THIS_HOME): config, screenshots, run
/// logs, worktrees. The first time, a copy of the old ~/.fix-this is made there; the old
/// folder is left as it is.
pub fn state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("HALO_HOME").or_else(|_| std::env::var("FIX_THIS_HOME")) {
        let d = PathBuf::from(d);
        let _ = fs::create_dir_all(&d);
        return d;
    }
    let d = home().join(".halo");
    if !d.exists() {
        let old = home().join(".fix-this");
        if old.is_dir() {
            let _ = copy_dir(&old, &d);
        }
    }
    let _ = fs::create_dir_all(&d);
    d
}

/// Copy a folder recursively (files and folders; links are skipped).
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let t = e.file_type()?;
        let dest = to.join(e.file_name());
        if t.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else if t.is_file() {
            fs::copy(e.path(), dest)?;
        }
    }
    Ok(())
}

pub fn sub_dir(name: &str) -> PathBuf {
    let d = state_dir().join(name);
    let _ = fs::create_dir_all(&d);
    d
}

/// Build the augmented PATH string used for spawning agent CLIs (GUI apps start with a bare PATH).
pub fn agent_path() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    #[cfg(windows)]
    {
        let h = home();
        let mut dirs: Vec<PathBuf> = vec![
            h.join(".local").join("bin"),
            h.join(".cargo").join("bin"),
        ];
        if let Ok(appdata) = std::env::var("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&local).join("Programs").join("Git").join("cmd"));
            dirs.push(PathBuf::from(&local).join("Microsoft").join("WinGet").join("Links"));
        }
        dirs.push(PathBuf::from(r"C:\Program Files\Git\cmd"));
        let mut all: Vec<PathBuf> = dirs;
        for p in std::env::split_paths(&existing) {
            if !all.contains(&p) {
                all.push(p);
            }
        }
        std::env::join_paths(all)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(existing)
    }
    #[cfg(not(windows))]
    {
        let base = format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            home().display()
        );
        if existing.is_empty() {
            base
        } else {
            format!("{base}:{existing}")
        }
    }
}

/// Pure-Rust cross-platform executable lookup across `agent_path()` (handles `.exe`/`.cmd`/`.bat` on Windows).
pub fn find_on_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    let path_str = agent_path();
    #[cfg(windows)]
    let exts: &[&str] = if p.extension().is_some() {
        &[""]
    } else {
        &["exe", "cmd", "bat", "com", ""]
    };
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in std::env::split_paths(&path_str) {
        for ext in exts {
            let cand = if ext.is_empty() {
                dir.join(bin)
            } else {
                dir.join(format!("{bin}.{ext}"))
            };
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Prevent console window flashing when spawning child processes from a Windows GUI app.
pub fn hide_console(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// A GUI app starts with a bare PATH, and the agent CLIs live in ~/.local/bin and Homebrew (or npm/WinGet on Windows).
/// All API keys and proxy overrides are removed so every CLI uses its own OAuth sign-in
/// (Claude, ChatGPT, Google), never a paid API key.
pub fn agent_env(cmd: &mut Command) -> &mut Command {
    cmd.env("PATH", agent_path());
    hide_console(cmd);
    for k in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
    ] {
        cmd.env_remove(k);
    }
    cmd
}

/// Pure-Rust `YYYY-MM-DD HH:MM` UTC timestamp (zero external `/bin/date` subprocess, cross-platform).
pub fn utc_timestamp_hm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}Z")
}

pub fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

pub fn new_id() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{}{:04x}", t.as_secs(), (t.subsec_nanos() >> 12) & 0xffff)
}

pub struct Output {
    pub code: i32,
    pub text: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Detect interactive browser-login prompts on stderr (e.g. unauthenticated `agy`) so
/// headless agent runs fail fast in <1s instead of hanging until the 40s–120s timeout.
fn looks_like_auth_hang(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.contains("authentication required")
        || lower.contains("please visit the url to log in")
        || lower.contains("not logged in") && lower.contains("login")
}

/// Run a command to completion with a time limit, collecting stdout and stderr together.
/// The full output also goes to `log` when given.
pub fn run(cmd: Command, timeout: Duration, log: Option<&Path>) -> Output {
    run_lines_cancellable(cmd, timeout, log, None, &mut |_| {})
}

/// Like `run`, and calls `on_line` with each line of stdout as it arrives.
pub fn run_lines(cmd: Command, timeout: Duration, log: Option<&Path>, on_line: &mut dyn FnMut(&str)) -> Output {
    run_lines_cancellable(cmd, timeout, log, None, on_line)
}

/// Like `run_lines`, with immediate subprocess-tree cancellation via `cancel` (0 orphaned children),
/// event-driven line delivery (<=8ms reaction latency), and fast-fail on interactive auth prompts.
pub fn run_lines_cancellable(
    mut cmd: Command,
    timeout: Duration,
    log: Option<&Path>,
    cancel: Option<&CancelToken>,
    on_line: &mut dyn FnMut(&str),
) -> Output {
    if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
        return Output { code: -1, text: "cancelled".into(), timed_out: false, cancelled: true };
    }
    hide_console(&mut cmd);
    isolate_process_group(&mut cmd);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Output {
                code: -1,
                text: format!("could not start {:?}: {e}", cmd.get_program()),
                timed_out: false,
                cancelled: false,
            };
        }
    };
    let so = child.stdout.take().unwrap();
    let se = child.stderr.take().unwrap();

    enum PipeLine {
        Stdout(String),
        Stderr(String),
    }

    let (ptx, prx) = mpsc::channel::<PipeLine>();
    let ptx_err = ptx.clone();
    let a = thread::spawn(move || {
        let mut r = BufReader::new(so);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if ptx.send(PipeLine::Stdout(String::from_utf8_lossy(&buf).into_owned())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let b = thread::spawn(move || {
        let mut r = BufReader::new(se);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if ptx_err.send(PipeLine::Stderr(String::from_utf8_lossy(&buf).into_owned())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut text = String::new();
    let mut err_text = String::new();
    let start = std::time::Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut auth_hang = false;

    let handle_line = |msg: PipeLine,
                           text: &mut String,
                           err_text: &mut String,
                           auth_hang: &mut bool,
                           on_line: &mut dyn FnMut(&str)| {
        match msg {
            PipeLine::Stdout(l) => {
                on_line(l.trim_end_matches(['\n', '\r']));
                text.push_str(&l);
            }
            PipeLine::Stderr(l) => {
                if looks_like_auth_hang(&l) {
                    *auth_hang = true;
                }
                err_text.push_str(&l);
            }
        }
    };

    let code = loop {
        // Drain any immediately queued lines first.
        while let Ok(msg) = prx.try_recv() {
            handle_line(msg, &mut text, &mut err_text, &mut auth_hang, on_line);
        }
        if auth_hang {
            kill_child_tree(&mut child);
            break -1;
        }
        if cancel.map(|c| c.is_cancelled()).unwrap_or(false) {
            kill_child_tree(&mut child);
            cancelled = true;
            break -1;
        }
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if start.elapsed() > timeout => {
                kill_child_tree(&mut child);
                timed_out = true;
                break -1;
            }
            Ok(None) => {
                // Event-driven wait up to 8ms for incoming stdout/stderr lines before re-checking cancel/exit.
                match prx.recv_timeout(Duration::from_millis(8)) {
                    Ok(msg) => handle_line(msg, &mut text, &mut err_text, &mut auth_hang, on_line),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // Both pipes closed; reap process cleanly.
                        if let Ok(Some(s)) = child.try_wait() {
                            break s.code().unwrap_or(-1);
                        }
                        if start.elapsed() > timeout {
                            kill_child_tree(&mut child);
                            timed_out = true;
                            break -1;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            Err(_) => break -1,
        }
    };
    let _ = a.join();
    let _ = b.join();
    while let Ok(msg) = prx.try_recv() {
        handle_line(msg, &mut text, &mut err_text, &mut auth_hang, on_line);
    }
    text.push_str(&err_text);
    if let Some(log) = log {
        let _ = fs::write(log, &text);
    }
    Output { code, text, timed_out, cancelled }
}

/// The last `n` characters of a string, on a char boundary.
pub fn tail(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let skip = s.chars().count() - n;
    format!("…{}", s.chars().skip(skip).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_cancelled_token_skips_spawn() {
        let token = CancelToken::new();
        token.cancel();
        let cmd = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
        let t0 = std::time::Instant::now();
        let out = run_lines_cancellable(cmd, Duration::from_secs(10), None, Some(&token), &mut |_| {});
        assert!(out.cancelled);
        assert!(!out.timed_out);
        assert!(t0.elapsed() < Duration::from_millis(200));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_subprocess_and_descendants_with_zero_orphans() {
        let pid_file = std::env::temp_dir().join(format!("halo-cancel-test-{}-{}.pid", std::process::id(), now_ms()));
        let _ = fs::remove_file(&pid_file);
        let script = format!(
            "sleep 60 & echo $! > \"{}\"; echo READY; wait",
            pid_file.display()
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let token = CancelToken::new();
        let token_bg = token.clone();
        let started = std::time::Instant::now();
        let out = run_lines_cancellable(cmd, Duration::from_secs(30), None, Some(&token), &mut |line| {
            if line.trim() == "READY" {
                token_bg.cancel();
            }
        });
        assert!(out.cancelled, "expected cancelled=true, got text={}", out.text);
        assert!(started.elapsed() < Duration::from_secs(2), "cancel took too long: {:?}", started.elapsed());

        // Verify the grandchild `sleep 60` process was also terminated (zero orphans).
        let child_pid: i32 = fs::read_to_string(&pid_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("valid pid");
        let _ = fs::remove_file(&pid_file);
        // Give kernel a brief moment to reap SIGKILL.
        thread::sleep(Duration::from_millis(50));
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let alive = unsafe { kill(child_pid, 0) } == 0;
        assert!(!alive, "grandchild PID {child_pid} leaked as orphan after cancellation!");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_tree_cleanly() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let t0 = std::time::Instant::now();
        let out = run_lines_cancellable(cmd, Duration::from_millis(120), None, None, &mut |_| {});
        assert!(out.timed_out);
        assert!(!out.cancelled);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn auth_hang_fails_fast() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo 'Authentication required. Please visit the URL to log in:' >&2; sleep 30"]);
        let t0 = std::time::Instant::now();
        let out = run_lines_cancellable(cmd, Duration::from_secs(20), None, None, &mut |_| {});
        assert!(!out.timed_out);
        assert!(out.code != 0);
        assert!(t0.elapsed() < Duration::from_secs(2), "auth hang took {:?}", t0.elapsed());
    }
}
