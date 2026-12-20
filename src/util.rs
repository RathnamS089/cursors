//! Paths, environment and process helpers shared by the core.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{}-{:x}-{:x}",
        t.as_nanos(),
        std::process::id(),
        SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

pub struct Output {
    pub code: i32,
    pub text: String,
    pub timed_out: bool,
}

/// Run a command to completion with a time limit, collecting stdout and stderr together.
/// The full output also goes to `log` when given.
pub fn run(cmd: Command, timeout: Duration, log: Option<&Path>) -> Output {
    run_lines(cmd, timeout, log, &mut |_| {})
}

/// Like `run`, and calls `on_line` with each line of stdout as it arrives.
pub fn run_lines(cmd: Command, timeout: Duration, log: Option<&Path>, on_line: &mut dyn FnMut(&str)) -> Output {
    run_observed(cmd, timeout, log, &mut |line| {
        if let Some(s) = line {
            on_line(s)
        }
    })
}
pub(crate) fn run_observed(
    mut cmd: Command,
    timeout: Duration,
    log: Option<&Path>,
    event: &mut dyn FnMut(Option<&str>),
) -> Output {
    hide_console(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if crate::runtime::cancelled() {
        return Output {
            code: -1,
            text: String::new(),
            timed_out: true,
        };
    }
    let mut child = match crate::runtime::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            return Output {
                code: -1,
                text: format!("could not start {:?}: {e}", cmd.get_program()),
                timed_out: false,
            }
        }
    };
    event(None);
    let on_line = &mut |l: &str| event(Some(l));
    let so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let (ltx, lrx) = mpsc::channel::<String>();
    let (etx, erx) = mpsc::channel::<Vec<u8>>();
    let a = thread::spawn(move || {
        let mut r = BufReader::new(so);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let _ = ltx.send(String::from_utf8_lossy(&buf).into_owned());
                }
            }
        }
    });
    let b = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = se.read_to_end(&mut v);
        let _ = etx.send(v);
    });
    let mut text = String::new();
    let take = |text: &mut String, on_line: &mut dyn FnMut(&str)| {
        for l in lrx.try_iter() {
            on_line(l.trim_end_matches(['\n', '\r']));
            text.push_str(&l);
        }
    };
    let start = std::time::Instant::now();
    let mut timed_out = false;
    let code = loop {
        take(&mut text, on_line);
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if start.elapsed() > timeout || crate::runtime::cancelled() => {
                crate::runtime::kill_tree(&mut child);
                timed_out = true;
                break child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break -1,
        }
    };
    #[cfg(unix)]
    crate::runtime::kill_tree(&mut child);
    // A leaked pipe descriptor in another process must never stall quorum.
    // The reader threads own only channels and cannot write to the workspace.
    let drain = std::time::Instant::now() + Duration::from_millis(100);
    while (!a.is_finished() || !b.is_finished()) && std::time::Instant::now() < drain {
        thread::sleep(Duration::from_millis(1));
    }
    if a.is_finished() { let _ = a.join(); }
    if b.is_finished() { let _ = b.join(); }
    take(&mut text, on_line);
    for part in erx.try_iter() {
        text.push_str(&String::from_utf8_lossy(&part));
    }
    if let Some(log) = log {
        let _ = fs::write(log, &text);
    }
    Output {
        code,
        text,
        timed_out,
    }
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
