//! Paths, environment and process helpers shared by the core.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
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

/// A GUI app starts with a bare PATH, and the agent CLIs live in ~/.local/bin and Homebrew.
/// All API keys and proxy overrides are removed so every CLI uses its own OAuth sign-in
/// (Claude, ChatGPT, Google), never a paid API key.
pub fn agent_env(cmd: &mut Command) -> &mut Command {
    let path = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        home().display()
    );
    cmd.env("PATH", path);
    for k in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
    ] {
        cmd.env_remove(k);
    }
    cmd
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
}

/// Run a command to completion with a time limit, collecting stdout and stderr together.
/// The full output also goes to `log` when given.
pub fn run(cmd: Command, timeout: Duration, log: Option<&Path>) -> Output {
    run_lines(cmd, timeout, log, &mut |_| {})
}

/// Like `run`, and calls `on_line` with each line of stdout as it arrives.
pub fn run_lines(mut cmd: Command, timeout: Duration, log: Option<&Path>, on_line: &mut dyn FnMut(&str)) -> Output {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Output { code: -1, text: format!("could not start {:?}: {e}", cmd.get_program()), timed_out: false },
    };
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
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                timed_out = true;
                break child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => break -1,
        }
    };
    let _ = a.join();
    let _ = b.join();
    take(&mut text, on_line);
    for part in erx.try_iter() {
        text.push_str(&String::from_utf8_lossy(&part));
    }
    if let Some(log) = log {
        let _ = fs::write(log, &text);
    }
    Output { code, text, timed_out }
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
