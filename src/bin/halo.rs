#![cfg_attr(windows, windows_subsystem = "windows")]
//! Halo desktop binary:
//! - On Windows: native Win32 system-tray app drawing three click-through, premultiplied-alpha
//!   agent cursors (Codex, Claude, Gemini) strictly confined inside active code IDEs, wired to
//!   the shared `fixcore` ensemble swarm, Top-K consensus, and VS Code inline bridge.
//! - On non-Windows (macOS/Linux): CLI runner & cross-platform self-test harness (`Halo.app` is
//!   the native macOS menu-bar bundle built from `shell/trio.m` + `libfixcore.a`).

use fixcore::swarm::{is_zeus_repo, poll, run_stream, SwarmReq};
use fixcore::util::home;
use std::path::{Path, PathBuf};

const AGENTS: [&str; 3] = ["codex", "claude", "gemini"];
const TIP_X: f64 = 11.0;
const TIP_Y: f64 = 11.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl RectF {
    pub fn max_x(&self) -> f64 {
        self.x + self.w
    }
    pub fn max_y(&self) -> f64 {
        self.y + self.h
    }
    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.max_x() && py >= self.y && py <= self.max_y()
    }
    pub fn contains_rect(&self, r: RectF) -> bool {
        r.x >= self.x && r.y >= self.y && r.max_x() <= self.max_x() && r.max_y() <= self.max_y()
    }
}

/// Strictly code IDEs only on Windows (mirrors macOS `ACIsEditorApp`).
/// Explicitly excludes Antigravity App 2.x desktop chat (`resources\app.asar` without
/// `resources\app\product.json`), browsers, terminals, Explorer, and bare chat apps.
pub fn is_windows_code_ide(exe_path: &Path) -> bool {
    let raw = exe_path.to_string_lossy();
    let fname = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    if fname.is_empty() {
        return false;
    }
    const EXACT_IDES: &[&str] = &[
        "code.exe",
        "code - insiders.exe",
        "vscodium.exe",
        "cursor.exe",
        "windsurf.exe",
        "zed.exe",
        "devenv.exe",
        "sublime_text.exe",
        "idea64.exe",
        "pycharm64.exe",
        "webstorm64.exe",
        "rustrover64.exe",
        "clion64.exe",
        "goland64.exe",
        "rider64.exe",
        "phpstorm64.exe",
        "rubymine64.exe",
        "datagrip64.exe",
        "studio64.exe",
        "fleet.exe",
        "trae.exe",
        "kiro.exe",
        "void.exe",
        "grok-ide.exe",
        "grok-code.exe",
        "grokide.exe",
    ];
    if EXACT_IDES.contains(&fname.as_str()) {
        return true;
    }
    if fname == "antigravity.exe" {
        if let Some(dir) = exe_path.parent() {
            let res = dir.join("resources");
            let has_vscode_product = res.join("app").join("product.json").is_file();
            let has_desktop_asar = res.join("app.asar").is_file();
            if has_desktop_asar && !has_vscode_product {
                return false;
            }
            return has_vscode_product;
        }
        return false;
    }
    if fname.contains("grok") && (fname.contains("ide") || fname.contains("code")) {
        return true;
    }
    false
}

/// Clamp a cursor tip `(tx, ty)` so the ENTIRE rendered cursor panel (`panel_w` x `panel_h`,
/// including the status pill) stays 100% strictly inside the active code IDE window `win`.
pub fn clamp_tip_for_panel(tx: f64, ty: f64, panel_w: f64, panel_h: f64, win: RectF) -> (f64, f64) {
    if win.w < 60.0 || win.h < 60.0 {
        return (tx, ty);
    }
    let pad = 6.0;
    let mut min_x = win.x + TIP_X + pad;
    let mut max_x = win.max_x() - (panel_w - TIP_X).max(24.0) - pad;
    if max_x < min_x {
        min_x = win.x + TIP_X;
        max_x = (win.max_x() - 20.0).max(min_x);
    }
    let mut min_y = win.y + TIP_Y + pad;
    let mut max_y = win.max_y() - (panel_h - TIP_Y).max(24.0) - pad;
    if max_y < min_y {
        min_y = win.y + TIP_Y;
        max_y = (win.max_y() - 20.0).max(min_y);
    }
    (tx.clamp(min_x, max_x), ty.clamp(min_y, max_y))
}

/// Resolve a workspace git/Rust/Node repo from an IDE window title (never selects a Zeus repo).
pub fn resolve_repo_from_title(title: &str) -> Option<PathBuf> {
    if title.trim().is_empty() {
        return None;
    }
    // JetBrains bracketed path: "repo [C:\Users\me\Projects\repo] - file.rs"
    if let (Some(lb), Some(rb)) = (title.find('['), title.find(']')) {
        if rb > lb + 1 {
            let inside = title[lb + 1..rb].trim();
            let p = if let Some(rest) = inside.strip_prefix("~/") {
                home().join(rest)
            } else {
                PathBuf::from(inside)
            };
            if p.is_dir() && !is_zeus_repo(&p) {
                return Some(p);
            }
        }
    }
    let h = home();
    let roots = [
        h.join("Agent-dock"),
        h.join("Projects"),
        h.join("Desktop"),
        h.join("Documents"),
        h.join("source").join("repos"),
        h,
    ];
    let norm = title
        .replace(" — ", " | ")
        .replace(" – ", " | ")
        .replace(" - ", " | ");
    for seg in norm.rsplit(" | ") {
        let s = seg.trim();
        if s.len() < 2 || s.contains('/') || s.contains('\\') {
            continue;
        }
        let low = s.to_lowercase();
        if matches!(
            low.as_str(),
            "visual studio code" | "code" | "code - insiders" | "cursor" | "antigravity" | "zed" | "grok ide"
        ) {
            continue;
        }
        for root in &roots {
            let cand = root.join(s);
            if cand.is_dir() && !is_zeus_repo(&cand) {
                if cand.join(".git").exists()
                    || cand.join("Cargo.toml").is_file()
                    || cand.join("rust").join("Cargo.toml").is_file()
                    || cand.join("package.json").is_file()
                    || cand.join("Makefile").is_file()
                {
                    return Some(cand);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------- Smooth 2D Spring Kinematics

#[derive(Clone, Debug)]
pub struct CursorBody {
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub tx: f64,
    pub ty: f64,
    pub stx: f64,
    pub sty: f64,
    pub wander_until: f64,
    pub curve_sign: f64,
    pub smooth_curve: f64,
    pub initialized: bool,
    pub pinned: bool,
}

impl Default for CursorBody {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            tx: 0.0,
            ty: 0.0,
            stx: 0.0,
            sty: 0.0,
            wander_until: 0.0,
            curve_sign: 1.0,
            smooth_curve: 1.0,
            initialized: false,
            pinned: false,
        }
    }
}

struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0
    }
    fn unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

fn random_spot_in_window(win: RectF, avoid: &[(f64, f64)], rng: &mut Rng) -> (f64, f64) {
    let pad_l = (win.w * 0.12).min(72.0);
    let pad_r = (win.w * 0.25).min(210.0);
    let pad_t = (win.h * 0.14).min(84.0);
    let pad_b = (win.h * 0.16).min(92.0);
    let span_w = (win.w - pad_l - pad_r).max(40.0);
    let span_h = (win.h - pad_t - pad_b).max(40.0);
    let mut best = (win.x + pad_l + rng.unit() * span_w, win.y + pad_t + rng.unit() * span_h);
    let mut best_d = -1.0f64;
    for _ in 0..8 {
        let cx = win.x + pad_l + rng.unit() * span_w;
        let cy = win.y + pad_t + rng.unit() * span_h;
        let mut min_d = 1e9f64;
        for &(ox, oy) in avoid {
            let d = (cx - ox).hypot(cy - oy);
            if d < min_d {
                min_d = d;
            }
        }
        if min_d > best_d {
            best_d = min_d;
            best = (cx, cy);
        }
        if min_d >= 150.0 {
            break;
        }
    }
    clamp_tip_for_panel(best.0, best.1, 200.0, 62.0, win)
}

pub fn step_kinematics(bodies: &mut [CursorBody; 3], win: RectF, dt: f64, now: f64, active_motion: bool, seed: &mut u64) {
    if win.w < 60.0 || win.h < 60.0 {
        return;
    }
    let dt = dt.clamp(0.001, 0.033);
    let mut rng = Rng(*seed);

    let mut placed: Vec<(f64, f64)> = Vec::new();
    for b in bodies.iter() {
        if b.initialized && win.contains_point(b.x, b.y) {
            placed.push((b.x, b.y));
        }
    }
    for (i, b) in bodies.iter_mut().enumerate() {
        if !b.initialized || !win.contains_point(b.x, b.y) {
            let p = random_spot_in_window(win, &placed, &mut rng);
            let t = random_spot_in_window(win, &placed, &mut rng);
            b.x = p.0;
            b.y = p.1;
            b.vx = (rng.unit() - 0.5) * 24.0;
            b.vy = (rng.unit() - 0.5) * 24.0;
            b.tx = t.0;
            b.ty = t.1;
            b.stx = b.x;
            b.sty = b.y;
            b.wander_until = now + 0.7 + (i as f64) * 0.65 + rng.unit() * 1.4;
            b.curve_sign = if rng.unit() < 0.5 { 1.0 } else { -1.0 };
            b.smooth_curve = b.curve_sign;
            b.initialized = true;
            placed.push(p);
        }
    }

    for i in 0..3 {
        if !bodies[i].pinned {
            let d = (bodies[i].tx - bodies[i].x).hypot(bodies[i].ty - bodies[i].y);
            if now >= bodies[i].wander_until || d < 24.0 || !win.contains_point(bodies[i].tx, bodies[i].ty) {
                let others: Vec<(f64, f64)> = (0..3)
                    .filter(|&j| j != i)
                    .map(|j| (bodies[j].tx, bodies[j].ty))
                    .collect();
                let t = random_spot_in_window(win, &others, &mut rng);
                bodies[i].tx = t.0;
                bodies[i].ty = t.1;
                bodies[i].curve_sign = if rng.unit() < 0.5 { 1.0 } else { -1.0 };
                bodies[i].wander_until = now + if active_motion { 1.1 } else { 1.9 } + rng.unit() * if active_motion { 1.2 } else { 2.2 };
            }
        } else {
            let c = clamp_tip_for_panel(bodies[i].tx, bodies[i].ty, 200.0, 62.0, win);
            bodies[i].tx = c.0;
            bodies[i].ty = c.1;
        }
    }

    let pad_l = win.x + 46.0;
    let pad_r = win.max_x() - (win.w * 0.28).min(210.0);
    let pad_t = win.y + 52.0;
    let pad_b = win.max_y() - (win.h * 0.16).min(76.0);
    let positions: [(f64, f64); 3] = [(bodies[0].x, bodies[0].y), (bodies[1].x, bodies[1].y), (bodies[2].x, bodies[2].y)];

    for i in 0..3 {
        let b = &mut bodies[i];
        let t_rate = if b.pinned { 18.0 } else if active_motion { 4.8 } else { 3.2 };
        let t_alpha = 1.0 - (-t_rate * dt).exp();
        b.stx += (b.tx - b.stx) * t_alpha;
        b.sty += (b.ty - b.sty) * t_alpha;
        let c_alpha = 1.0 - (-3.0 * dt).exp();
        b.smooth_curve += (b.curve_sign - b.smooth_curve) * c_alpha;

        let dx = b.stx - b.x;
        let dy = b.sty - b.y;
        let dist = dx.hypot(dy);

        let omega = if b.pinned { 9.5 } else if active_motion { 4.3 } else { 2.9 };
        let zeta = if b.pinned { 0.96 } else { 0.90 };
        let k = omega * omega;
        let c = 2.0 * zeta * omega;
        let mut ax = dx * k - b.vx * c;
        let mut ay = dy * k - b.vy * c;

        let mut arc_t = ((dist - 12.0) / 80.0).clamp(0.0, 1.0);
        arc_t = arc_t * arc_t * (3.0 - 2.0 * arc_t);
        if dist > 1.0 && arc_t > 0.001 {
            let inv = 1.0 / dist;
            let arc_mag = dist.min(220.0) * if b.pinned { 1.8 } else { 3.2 } * b.smooth_curve * arc_t;
            ax += (-dy * inv) * arc_mag;
            ay += (dx * inv) * arc_mag;
        }

        if !b.pinned {
            for j in 0..3 {
                if j == i {
                    continue;
                }
                let rx = b.x - positions[j].0;
                let ry = b.y - positions[j].1;
                let rd = rx.hypot(ry);
                if rd > 1.0 && rd < 120.0 {
                    let u = (120.0 - rd) / 120.0;
                    let push = u * u * 1650.0 / rd;
                    ax += rx * push;
                    ay += ry * push;
                }
            }
            if pad_r > pad_l && pad_b > pad_t {
                if b.x < pad_l { ax += (pad_l - b.x) * 18.0; }
                if b.x > pad_r { ax -= (b.x - pad_r) * 18.0; }
                if b.y < pad_t { ay += (pad_t - b.y) * 18.0; }
                if b.y > pad_b { ay -= (b.y - pad_b) * 18.0; }
            }
        }

        b.vx += ax * dt;
        b.vy += ay * dt;
        let speed = b.vx.hypot(b.vy);
        let max_speed = if b.pinned { 920.0 } else if active_motion { 340.0 } else { 210.0 };
        if speed > max_speed {
            let s = max_speed / speed;
            b.vx *= s;
            b.vy *= s;
        }

        let nx = b.x + b.vx * dt;
        let ny = b.y + b.vy * dt;
        let (cx, cy) = clamp_tip_for_panel(nx, ny, 200.0, 62.0, win);
        if (cx - nx).abs() > 0.01 { b.vx = -b.vx * 0.2; }
        if (cy - ny).abs() > 0.01 { b.vy = -b.vy * 0.2; }
        b.x = cx;
        b.y = cy;
    }

    *seed = rng.0;
}

// ---------------------------------------------------------------- Pure-Rust Premultiplied BGRA Cursor Renderer

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '·' => [0b00000, 0b00000, 0b00100, 0b01110, 0b00100, 0b00000, 0b00000],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        '#' => [0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '…' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b10101, 0b00000],
        '✓' => [0b00001, 0b00010, 0b00010, 0b10100, 0b01100, 0b00100, 0b00000],
        _ => [0; 7],
    }
}

fn point_in_poly(px: f64, py: f64, poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersect = ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi + 1e-12) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_to_segment(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 1e-9 { ((px - ax) * dx + (py - ay) * dy) / len2 } else { 0.0 };
    let t = t.clamp(0.0, 1.0);
    (px - (ax + t * dx)).hypot(py - (ay + t * dy))
}

fn dist_to_poly_edges(px: f64, py: f64, poly: &[(f64, f64)]) -> f64 {
    let mut best = 1e9f64;
    for i in 0..poly.len() {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % poly.len()];
        best = best.min(dist_to_segment(px, py, ax, ay, bx, by));
    }
    best
}

fn blend_premul_bgra(buf: &mut [u8], idx: usize, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 {
        return;
    }
    let af = (a as f64) / 255.0;
    let sr = (r as f64) * af;
    let sg = (g as f64) * af;
    let sb = (b as f64) * af;
    let inv = 1.0 - af;
    buf[idx] = (sb + (buf[idx] as f64) * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (sg + (buf[idx + 1] as f64) * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (sr + (buf[idx + 2] as f64) * inv).clamp(0.0, 255.0) as u8;
    buf[idx + 3] = (a as f64 + (buf[idx + 3] as f64) * inv).clamp(0.0, 255.0) as u8;
}

fn agent_rgb(agent: &str, t_grad: f64, wedge_angle_deg: Option<f64>) -> (u8, u8, u8) {
    match agent {
        "codex" => (255, 255, 255),
        "claude" => (232, 116, 59),
        _ => {
            const GEM: [(u8, u8, u8); 4] = [
                (66, 133, 244),
                (234, 67, 53),
                (251, 188, 5),
                (52, 168, 83),
            ];
            if let Some(deg) = wedge_angle_deg {
                let norm = ((deg - 200.0).rem_euclid(360.0)) / 90.0;
                GEM[(norm as usize) % 4]
            } else {
                let s = t_grad.clamp(0.0, 1.0) * 3.0;
                let i = (s as usize).min(2);
                let f = s - (i as f64);
                let (r0, g0, b0) = GEM[i];
                let (r1, g1, b1) = GEM[i + 1];
                (
                    (r0 as f64 + (r1 as f64 - r0 as f64) * f) as u8,
                    (g0 as f64 + (g1 as f64 - g0 as f64) * f) as u8,
                    (b0 as f64 + (b1 as f64 - b0 as f64) * f) as u8,
                )
            }
        }
    }
}

/// Render a premultiplied 32-bit BGRA cursor bitmap (arrow + colored status pill) matching macOS Halo.
pub fn render_cursor_bgra(agent: &str, status: &str) -> (usize, usize, Vec<u8>) {
    let label = match agent {
        "codex" => "Codex",
        "claude" => "Claude",
        _ => "Gemini",
    };
    let clean_st: String = status.trim().chars().take(20).collect();
    let tag = if clean_st.is_empty() {
        label.to_string()
    } else {
        format!("{label} · {clean_st}")
    };
    let char_count = tag.chars().count();
    let text_w = char_count * 7;
    let pill_x = 24usize;
    let pill_y = 36usize;
    let pill_h = 22usize;
    let pill_w = (text_w + 18).max(64);
    let w = (pill_x + pill_w + 6).max(110);
    let h = 64usize;
    let mut buf = vec![0u8; w * h * 4];

    let arrow: [(f64, f64); 4] = [(TIP_X, TIP_Y), (33.0, 22.0), (23.0, 24.6), (18.4, 34.0)];

    // 1) Draw dark contrast halo + colored notched pointer arrow
    for py in 0..42 {
        for px in 0..42 {
            let x = px as f64 + 0.5;
            let y = py as f64 + 0.5;
            let inside = point_in_poly(x, y, &arrow);
            let edge = dist_to_poly_edges(x, y, &arrow);
            let idx = (py * w + px) * 4;
            if inside || edge <= 1.25 {
                let deg = (y - 22.0).atan2(x - 21.0).to_degrees();
                let (r, g, b) = agent_rgb(agent, 0.0, Some(deg));
                let cov = if inside { 1.0 } else { ((1.25 - edge) / 0.8).clamp(0.0, 1.0) };
                blend_premul_bgra(&mut buf, idx, r, g, b, (cov * 255.0) as u8);
            } else if edge <= 3.6 {
                let halo_a = ((3.6 - edge) / 2.35).clamp(0.0, 1.0) * 150.0;
                blend_premul_bgra(&mut buf, idx, 0, 0, 0, halo_a as u8);
            }
        }
    }

    // 2) Draw rounded status pill capsule
    let rad = (pill_h as f64) * 0.5;
    let cx_l = pill_x as f64 + rad;
    let cx_r = (pill_x + pill_w) as f64 - rad;
    let cy = pill_y as f64 + rad;
    for py in pill_y.saturating_sub(1)..(pill_y + pill_h + 2).min(h) {
        for px in pill_x.saturating_sub(1)..(pill_x + pill_w + 2).min(w) {
            let x = px as f64 + 0.5;
            let y = py as f64 + 0.5;
            let clamped_x = x.clamp(cx_l, cx_r);
            let d = (x - clamped_x).hypot(y - cy) - rad;
            if d <= 1.0 {
                let idx = (py * w + px) * 4;
                let t = ((x - pill_x as f64) / (pill_w as f64)).clamp(0.0, 1.0);
                let (r, g, b) = agent_rgb(agent, t, None);
                if d <= -0.6 {
                    blend_premul_bgra(&mut buf, idx, r, g, b, 245);
                } else {
                    let edge_a = ((1.0 - d) / 1.6).clamp(0.0, 1.0);
                    blend_premul_bgra(&mut buf, idx, 0, 0, 0, (edge_a * 110.0) as u8);
                }
            }
        }
    }

    // 3) Draw crisp label glyphs inside the pill
    let (tr, tg, tb) = if agent == "codex" { (20, 20, 24) } else { (255, 255, 255) };
    let start_x = pill_x + 9;
    let start_y = pill_y + (pill_h.saturating_sub(7)) / 2;
    for (ci, ch) in tag.chars().enumerate() {
        let rows = glyph_5x7(ch);
        let gx = start_x + ci * 7;
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    let px = gx + rx;
                    let py = start_y + ry;
                    if px < w && py < h {
                        let idx = (py * w + px) * 4;
                        blend_premul_bgra(&mut buf, idx, tr, tg, tb, 255);
                    }
                }
            }
        }
    }

    (w, h, buf)
}

fn run_self_test() -> i32 {
    let mut pass = 0;
    let mut fail = 0;
    let mut check = |name: &str, ok: bool| {
        if ok {
            pass += 1;
        } else {
            fail += 1;
            eprintln!("FAIL: {name}");
        }
    };

    // 1. Strict Windows code-IDE filter
    check("win ide allows VS Code", is_windows_code_ide(Path::new(r"C:\Program Files\Microsoft VS Code\Code.exe")));
    check("win ide allows VS Code Insiders", is_windows_code_ide(Path::new(r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code Insiders\Code - Insiders.exe")));
    check("win ide allows Cursor", is_windows_code_ide(Path::new(r"C:\Users\me\AppData\Local\Programs\cursor\Cursor.exe")));
    check("win ide allows JetBrains RustRover", is_windows_code_ide(Path::new(r"C:\Program Files\JetBrains\RustRover\bin\rustrover64.exe")));
    check("win ide allows Visual Studio", is_windows_code_ide(Path::new(r"C:\Program Files\Microsoft Visual Studio\2022\devenv.exe")));
    check("win ide allows Zed", is_windows_code_ide(Path::new(r"C:\Program Files\Zed\Zed.exe")));
    check("win ide allows Grok IDE", is_windows_code_ide(Path::new(r"C:\Program Files\Grok\grok-ide.exe")));
    check("win ide rejects Chrome", !is_windows_code_ide(Path::new(r"C:\Program Files\Google\Chrome\Application\chrome.exe")));
    check("win ide rejects Explorer", !is_windows_code_ide(Path::new(r"C:\Windows\explorer.exe")));
    check("win ide rejects Windows Terminal", !is_windows_code_ide(Path::new(r"C:\Windows\System32\WindowsTerminal.exe")));
    check("win ide rejects bare Grok chat", !is_windows_code_ide(Path::new(r"C:\Program Files\Grok\Grok.exe")));

    // Antigravity App desktop chat vs standalone Antigravity IDE
    let tmp = std::env::temp_dir().join(format!("halo-win-ag-test-{}", std::process::id()));
    let chat_dir = tmp.join("chat");
    let ide_dir = tmp.join("ide");
    let _ = std::fs::create_dir_all(chat_dir.join("resources"));
    let _ = std::fs::write(chat_dir.join("resources").join("app.asar"), "asar");
    let _ = std::fs::create_dir_all(ide_dir.join("resources").join("app"));
    let _ = std::fs::write(ide_dir.join("resources").join("app").join("product.json"), "{}");
    check("win antigravity desktop chat excluded", !is_windows_code_ide(&chat_dir.join("Antigravity.exe")));
    check("win antigravity standalone IDE allowed", is_windows_code_ide(&ide_dir.join("Antigravity.exe")));
    let _ = std::fs::remove_dir_all(&tmp);

    // 2. Full cursor panel confinement inside IDE window bounds
    let ide = RectF { x: 100.0, y: 80.0, w: 1200.0, h: 800.0 };
    let (cx, cy) = clamp_tip_for_panel(1295.0, 875.0, 220.0, 64.0, ide);
    let panel = RectF { x: cx - TIP_X, y: cy - TIP_Y, w: 220.0, h: 64.0 };
    check("full panel clamped strictly inside IDE", ide.contains_rect(panel));

    // 3. Smooth kinematics stay strictly inside IDE bounds
    let mut bodies: [CursorBody; 3] = Default::default();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut all_in = true;
    for step in 0..180 {
        step_kinematics(&mut bodies, ide, 1.0 / 60.0, step as f64 / 60.0, false, &mut seed);
        for b in &bodies {
            let p = RectF { x: b.x - TIP_X, y: b.y - TIP_Y, w: 200.0, h: 62.0 };
            if !ide.contains_rect(p) {
                all_in = false;
            }
        }
    }
    check("kinematics full panels stay strictly inside IDE", all_in);

    // 4. Premultiplied BGRA cursor renderer produces valid non-empty cursor + pill pixels for all 3 agents
    let mut all_rendered = true;
    for a in AGENTS {
        let (w, h, pixels) = render_cursor_bgra(a, "watching");
        let opaque_count = pixels.chunks_exact(4).filter(|px| px[3] > 200).count();
        if w < 110 || h != 64 || opaque_count <= 400 {
            all_rendered = false;
        }
    }
    check("cursor BGRA renderer produces arrow and pill for all 3 agents", all_rendered);

    println!("Halo cross-platform self-test: {pass} passed, {fail} failed");
    if fail == 0 { 0 } else { 1 }
}

// ---------------------------------------------------------------- Native Windows Win32 Overlay & Tray Shell

#[cfg(windows)]
mod win_app {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    type HWND = *mut c_void;
    type HINSTANCE = *mut c_void;
    type HMODULE = *mut c_void;
    type HDC = *mut c_void;
    type HBITMAP = *mut c_void;
    type HGDIOBJ = *mut c_void;
    type HMENU = *mut c_void;
    type HICON = *mut c_void;
    type HCURSOR = *mut c_void;
    type HBRUSH = *mut c_void;
    type HANDLE = *mut c_void;
    type BOOL = i32;

    const WM_DESTROY: u32 = 0x0002;
    const WM_TIMER: u32 = 0x0113;
    const WM_COMMAND: u32 = 0x0111;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_TRAY: u32 = 0x8000 + 42;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const ULW_ALPHA: u32 = 0x0000_0002;
    const AC_SRC_OVER: u8 = 0x00;
    const AC_SRC_ALPHA: u8 = 0x01;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const IDI_APPLICATION: usize = 32512;
    const MF_STRING: u32 = 0x0000_0000;
    const MF_GRAYED: u32 = 0x0000_0001;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const TPM_RIGHTALIGN: u32 = 0x0008;
    const TPM_BOTTOMALIGN: u32 = 0x0020;

    const CMD_GO: usize = 1001;
    const CMD_PAUSE: usize = 1002;
    const CMD_QUIT: usize = 1003;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SIZE {
        cx: i32,
        cy: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct BLENDFUNCTION {
        blend_op: u8,
        blend_flags: u8,
        source_constant_alpha: u8,
        alpha_format: u8,
    }

    #[repr(C)]
    struct BITMAPINFOHEADER {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BITMAPINFO {
        bmi_header: BITMAPINFOHEADER,
        bmi_colors: [u32; 1],
    }

    #[repr(C)]
    struct WNDCLASSEXW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(HWND, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: HINSTANCE,
        h_icon: HICON,
        h_cursor: HCURSOR,
        hbr_background: HBRUSH,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: HICON,
    }

    #[repr(C)]
    struct MSG {
        hwnd: HWND,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: POINT,
    }

    #[repr(C)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct NOTIFYICONDATAW {
        cb_size: u32,
        h_wnd: HWND,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: HICON,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: GUID,
        h_balloon_icon: HICON,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> HMODULE;
        fn OpenProcess(access: u32, inherit: BOOL, pid: u32) -> HANDLE;
        fn CloseHandle(h: HANDLE) -> BOOL;
        fn QueryFullProcessImageNameW(h: HANDLE, flags: u32, buf: *mut u16, size: *mut u32) -> BOOL;
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDPIAware() -> BOOL;
        fn RegisterClassExW(wc: *const WNDCLASSEXW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: HWND,
            menu: HMENU,
            inst: HINSTANCE,
            param: *mut c_void,
        ) -> HWND;
        fn DefWindowProcW(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize;
        fn ShowWindow(hwnd: HWND, cmd: i32) -> BOOL;
        fn SetTimer(hwnd: HWND, id: usize, elapse_ms: u32, func: *const c_void) -> usize;
        fn GetMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> BOOL;
        fn TranslateMessage(msg: *const MSG) -> BOOL;
        fn DispatchMessageW(msg: *const MSG) -> isize;
        fn PostQuitMessage(code: i32);
        fn GetForegroundWindow() -> HWND;
        fn GetWindowThreadProcessId(hwnd: HWND, pid: *mut u32) -> u32;
        fn GetWindowRect(hwnd: HWND, rect: *mut RECT) -> BOOL;
        fn GetWindowTextW(hwnd: HWND, buf: *mut u16, max_count: i32) -> i32;
        fn IsIconic(hwnd: HWND) -> BOOL;
        fn IsWindowVisible(hwnd: HWND) -> BOOL;
        fn GetDC(hwnd: HWND) -> HDC;
        fn ReleaseDC(hwnd: HWND, hdc: HDC) -> i32;
        fn UpdateLayeredWindow(
            hwnd: HWND,
            hdc_dst: HDC,
            ppt_dst: *const POINT,
            psize: *const SIZE,
            hdc_src: HDC,
            ppt_src: *const POINT,
            cr_key: u32,
            pblend: *const BLENDFUNCTION,
            flags: u32,
        ) -> BOOL;
        fn LoadIconW(inst: HINSTANCE, name: *const u16) -> HICON;
        fn CreatePopupMenu() -> HMENU;
        fn AppendMenuW(menu: HMENU, flags: u32, id: usize, item: *const u16) -> BOOL;
        fn TrackPopupMenu(menu: HMENU, flags: u32, x: i32, y: i32, reserved: i32, hwnd: HWND, rect: *const RECT) -> BOOL;
        fn DestroyMenu(menu: HMENU) -> BOOL;
        fn GetCursorPos(pt: *mut POINT) -> BOOL;
        fn SetForegroundWindow(hwnd: HWND) -> BOOL;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(hdc: HDC) -> HDC;
        fn DeleteDC(hdc: HDC) -> BOOL;
        fn CreateDIBSection(hdc: HDC, pbmi: *const BITMAPINFO, usage: u32, bits: *mut *mut c_void, hsection: HANDLE, offset: u32) -> HBITMAP;
        fn SelectObject(hdc: HDC, obj: HGDIOBJ) -> HGDIOBJ;
        fn DeleteObject(obj: HGDIOBJ) -> BOOL;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(msg: u32, data: *mut NOTIFYICONDATAW) -> BOOL;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct SharedState {
        statuses: [String; 3],
        repo: PathBuf,
        ide_title: String,
        paused: bool,
        swarming: bool,
    }

    struct AppRuntime {
        host_hwnd: HWND,
        cursor_hwnds: [HWND; 3],
        cursor_visible: [bool; 3],
        last_drawn_status: [String; 3],
        last_sizes: [(i32, i32); 3],
        bodies: [CursorBody; 3],
        seed: u64,
        start: Instant,
        last_step: Instant,
        last_poll: Instant,
        shared: Arc<Mutex<SharedState>>,
    }

    thread_local! {
        static RUNTIME: RefCell<Option<AppRuntime>> = const { RefCell::new(None) };
    }

    fn front_ide_window() -> Option<(RectF, String)> {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() || IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 {
                return None;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(fg, &mut pid);
            if pid == 0 || pid == std::process::id() {
                return None;
            }
            let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_h.is_null() {
                return None;
            }
            let mut path_buf = [0u16; 1024];
            let mut len = path_buf.len() as u32;
            let ok = QueryFullProcessImageNameW(proc_h, 0, path_buf.as_mut_ptr(), &mut len);
            CloseHandle(proc_h);
            if ok == 0 || len == 0 {
                return None;
            }
            let exe = PathBuf::from(String::from_utf16_lossy(&path_buf[..len as usize]));
            if !is_windows_code_ide(&exe) {
                return None;
            }
            let mut r = RECT::default();
            if GetWindowRect(fg, &mut r) == 0 {
                return None;
            }
            let w = (r.right - r.left) as f64;
            let h = (r.bottom - r.top) as f64;
            if w < 60.0 || h < 60.0 {
                return None;
            }
            let mut tbuf = [0u16; 512];
            let tlen = GetWindowTextW(fg, tbuf.as_mut_ptr(), tbuf.len() as i32);
            let title = if tlen > 0 {
                String::from_utf16_lossy(&tbuf[..tlen as usize])
            } else {
                String::new()
            };
            Some((RectF { x: r.left as f64, y: r.top as f64, w, h }, title))
        }
    }

    fn update_layered_cursor(hwnd: HWND, x: i32, y: i32, agent: &str, status: &str) -> (i32, i32) {
        let (w, h, pixels) = render_cursor_bgra(agent, status);
        unsafe {
            let screen_dc = GetDC(std::ptr::null_mut());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bmi = BITMAPINFO {
                bmi_header: BITMAPINFOHEADER {
                    bi_size: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    bi_width: w as i32,
                    bi_height: -(h as i32), // top-down DIB
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if !bmp.is_null() && !bits.is_null() {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
                let old = SelectObject(mem_dc, bmp);
                let dst_pt = POINT { x, y };
                let src_pt = POINT { x: 0, y: 0 };
                let sz = SIZE { cx: w as i32, cy: h as i32 };
                let blend = BLENDFUNCTION {
                    blend_op: AC_SRC_OVER,
                    blend_flags: 0,
                    source_constant_alpha: 255,
                    alpha_format: AC_SRC_ALPHA,
                };
                UpdateLayeredWindow(hwnd, screen_dc, &dst_pt, &sz, mem_dc, &src_pt, 0, &blend, ULW_ALPHA);
                SelectObject(mem_dc, old);
                DeleteObject(bmp);
            }
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
        }
        (w as i32, h as i32)
    }

    fn move_layered_cursor(hwnd: HWND, x: i32, y: i32) {
        unsafe {
            let dst_pt = POINT { x, y };
            UpdateLayeredWindow(
                hwnd,
                std::ptr::null_mut(),
                &dst_pt,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
            );
        }
    }

    fn spawn_swarm(shared: Arc<Mutex<SharedState>>, repo: PathBuf, task: String, focus_file: String, fp: String) {
        std::thread::spawn(move || {
            let req = SwarmReq {
                repo: repo.to_string_lossy().into_owned(),
                task,
                focus_file,
                app: "IDE".into(),
                top_k: 2,
                allow_edits: true,
                task_fp: fp,
                coordinator: "antigravity".into(),
                quarrel_on_error: true,
                write_in_editor: false,
                allow_single_verified: false,
            };
            let _ = run_stream(req, |ev| {
                if let (Some(ag), Some(kind)) = (ev["agent"].as_str(), ev["event"].as_str()) {
                    if let Some(idx) = AGENTS.iter().position(|&a| a == ag) {
                        let st = match kind {
                            "status" => ev["status"].as_str().unwrap_or("working").to_string(),
                            "proposal" => "voted".to_string(),
                            "error" => "skipped".to_string(),
                            _ => return,
                        };
                        if let Ok(mut g) = shared.lock() {
                            g.statuses[idx] = st;
                        }
                    }
                }
            });
            if let Ok(mut g) = shared.lock() {
                g.swarming = false;
                g.statuses = ["watching".into(), "watching".into(), "watching".into()];
            }
        });
    }

    fn tick_runtime(rt: &mut AppRuntime) {
        let now_inst = Instant::now();
        let dt = now_inst.duration_since(rt.last_step).as_secs_f64();
        let now = now_inst.duration_since(rt.start).as_secs_f64();
        rt.last_step = now_inst;

        let paused = rt.shared.lock().map(|g| g.paused).unwrap_or(false);
        let front = if paused { None } else { front_ide_window() };

        let Some((win, title)) = front else {
            // Strictly hide all cursors the instant focus leaves a code IDE or the IDE minimizes.
            for i in 0..3 {
                if rt.cursor_visible[i] {
                    unsafe { ShowWindow(rt.cursor_hwnds[i], SW_HIDE); }
                    rt.cursor_visible[i] = false;
                }
            }
            return;
        };

        if let Some(detected) = resolve_repo_from_title(&title) {
            if let Ok(mut g) = rt.shared.lock() {
                g.repo = detected;
                g.ide_title = title.clone();
            }
        }

        // Poll .halo/go.json and handoff.md @mentions every 1.5s while an IDE is frontmost.
        if now_inst.duration_since(rt.last_poll) >= Duration::from_millis(1500) {
            rt.last_poll = now_inst;
            let (can_poll, repo) = rt
                .shared
                .lock()
                .map(|g| (!g.swarming, g.repo.clone()))
                .unwrap_or((false, home()));
            if can_poll && repo.is_dir() {
                let shared = Arc::clone(&rt.shared);
                std::thread::spawn(move || {
                    let res = poll(&repo.to_string_lossy());
                    let explicit = res["go_trigger"].as_bool().unwrap_or(false)
                        || res["mention_trigger"].as_bool().unwrap_or(false);
                    if explicit && res["should_assist"].as_bool().unwrap_or(false) {
                        let task = res["main_task"].as_str().unwrap_or("Assist active workspace").to_string();
                        let file = res["main_file"].as_str().unwrap_or("").to_string();
                        let fp = res["task_fp"].as_str().unwrap_or("").to_string();
                        let should_start = if let Ok(mut g) = shared.lock() {
                            if !g.swarming {
                                g.swarming = true;
                                g.statuses = ["starting…".into(), "starting…".into(), "starting…".into()];
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if should_start {
                            spawn_swarm(shared, repo, task, file, fp);
                        }
                    }
                });
            }
        }

        let (statuses, active_motion) = rt
            .shared
            .lock()
            .map(|g| (g.statuses.clone(), g.swarming))
            .unwrap_or((["watching".into(), "watching".into(), "watching".into()], false));

        step_kinematics(&mut rt.bodies, win, dt, now, active_motion, &mut rt.seed);

        for i in 0..3 {
            let (pw, ph) = rt.last_sizes[i];
            let panel_w = if pw > 0 { pw as f64 } else { 180.0 };
            let panel_h = if ph > 0 { ph as f64 } else { 64.0 };
            let (tx, ty) = clamp_tip_for_panel(rt.bodies[i].x, rt.bodies[i].y, panel_w, panel_h, win);
            let ox = (tx - TIP_X).round() as i32;
            let oy = (ty - TIP_Y).round() as i32;

            if !rt.cursor_visible[i] || rt.last_drawn_status[i] != statuses[i] {
                let sz = update_layered_cursor(rt.cursor_hwnds[i], ox, oy, AGENTS[i], &statuses[i]);
                rt.last_sizes[i] = sz;
                rt.last_drawn_status[i] = statuses[i].clone();
                if !rt.cursor_visible[i] {
                    unsafe { ShowWindow(rt.cursor_hwnds[i], SW_SHOWNOACTIVATE); }
                    rt.cursor_visible[i] = true;
                }
            } else {
                move_layered_cursor(rt.cursor_hwnds[i], ox, oy);
            }
        }
    }

    fn show_tray_menu(hwnd: HWND, shared: &Arc<Mutex<SharedState>>) {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let (repo_name, paused) = shared
                .lock()
                .map(|g| {
                    let n = g
                        .repo
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("workspace")
                        .to_string();
                    (n, g.paused)
                })
                .unwrap_or(("workspace".into(), false));
            let hdr = wide(&format!("Halo · {repo_name} (IDEs only)"));
            let go = wide("Go! Start Ensemble in Editor");
            let pause = wide(if paused { "Resume cursors" } else { "Pause cursors" });
            let quit = wide("Quit Halo");
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, hdr.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, CMD_GO, go.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_PAUSE, pause.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(menu, MF_STRING, CMD_QUIT, quit.as_ptr());
            let mut pt = POINT::default();
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            TrackPopupMenu(menu, TPM_RIGHTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
            DestroyMenu(menu);
        }
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
        match msg {
            WM_TIMER => {
                RUNTIME.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        if let Some(rt) = guard.as_mut() {
                            if hwnd == rt.host_hwnd {
                                tick_runtime(rt);
                            }
                        }
                    }
                });
                0
            }
            WM_TRAY => {
                let ev = (lp & 0xffff) as u32;
                if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                    let shared = RUNTIME.with(|cell| cell.borrow().as_ref().map(|rt| Arc::clone(&rt.shared)));
                    if let Some(shared) = shared {
                        show_tray_menu(hwnd, &shared);
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd = wp & 0xffff;
                let shared = RUNTIME.with(|cell| cell.borrow().as_ref().map(|rt| Arc::clone(&rt.shared)));
                if let Some(shared) = shared {
                    match cmd {
                        CMD_GO => {
                            let to_start = shared.lock().ok().and_then(|mut g| {
                                if !g.swarming {
                                    g.swarming = true;
                                    g.statuses = ["starting…".into(), "starting…".into(), "starting…".into()];
                                    Some(g.repo.clone())
                                } else {
                                    None
                                }
                            });
                            if let Some(repo) = to_start {
                                spawn_swarm(
                                    shared,
                                    repo,
                                    "Make one concrete, verified improvement to the active workspace".into(),
                                    String::new(),
                                    String::new(),
                                );
                            }
                        }
                        CMD_PAUSE => {
                            if let Ok(mut g) = shared.lock() {
                                g.paused = !g.paused;
                            }
                        }
                        CMD_QUIT => {
                            PostQuitMessage(0);
                        }
                        _ => {}
                    }
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    pub fn run() -> i32 {
        unsafe {
            SetProcessDPIAware();
            let inst = GetModuleHandleW(std::ptr::null());
            let cls_name = wide("HaloCursorOverlayClass");
            let wc = WNDCLASSEXW {
                cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: inst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: cls_name.as_ptr(),
                h_icon_sm: std::ptr::null_mut(),
            };
            RegisterClassExW(&wc);

            let host_title = wide("HaloTrayHost");
            let host_hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                cls_name.as_ptr(),
                host_title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                inst,
                std::ptr::null_mut(),
            );
            if host_hwnd.is_null() {
                return 1;
            }

            let mut cursor_hwnds = [std::ptr::null_mut(); 3];
            for i in 0..3 {
                let title = wide(&format!("HaloCursor_{}", AGENTS[i]));
                cursor_hwnds[i] = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    cls_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    180,
                    64,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    inst,
                    std::ptr::null_mut(),
                );
            }

            // Register system tray icon
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.h_wnd = host_hwnd;
            nid.u_id = 1;
            nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.u_callback_message = WM_TRAY;
            nid.h_icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16);
            let tip = wide("Halo — 3 Agent Cursors (Code IDEs Only)");
            for (dst, &src) in nid.sz_tip.iter_mut().zip(tip.iter()) {
                *dst = src;
            }
            Shell_NotifyIconW(NIM_ADD, &mut nid);

            let default_repo = std::env::current_dir().unwrap_or_else(|_| home());
            let now = Instant::now();
            RUNTIME.with(|cell| {
                *cell.borrow_mut() = Some(AppRuntime {
                    host_hwnd,
                    cursor_hwnds,
                    cursor_visible: [false; 3],
                    last_drawn_status: [String::new(), String::new(), String::new()],
                    last_sizes: [(180, 64); 3],
                    bodies: Default::default(),
                    seed: 0x243F_6A88_85A3_08D3,
                    start: now,
                    last_step: now,
                    last_poll: now - Duration::from_secs(10),
                    shared: Arc::new(Mutex::new(SharedState {
                        statuses: ["watching".into(), "watching".into(), "watching".into()],
                        repo: default_repo,
                        ide_title: String::new(),
                        paused: false,
                        swarming: false,
                    })),
                });
            });

            SetTimer(host_hwnd, 1, 16, std::ptr::null()); // ~60 FPS Win32 overlay loop

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            RUNTIME.with(|cell| {
                *cell.borrow_mut() = None;
            });
            0
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--self-test") {
        std::process::exit(run_self_test());
    }
    #[cfg(windows)]
    {
        std::process::exit(win_app::run());
    }
    #[cfg(not(windows))]
    {
        if args.len() >= 3 {
            let repo = args[1].clone();
            let task = args[2].clone();
            let focus_file = args.get(3).cloned().unwrap_or_default();
            let res = run_stream(
                SwarmReq {
                    repo,
                    task,
                    focus_file,
                    app: "CLI".into(),
                    top_k: 2,
                    allow_edits: true,
                    task_fp: String::new(),
                    coordinator: "antigravity".into(),
                    quarrel_on_error: true,
                    write_in_editor: false,
                    allow_single_verified: false,
                },
                |ev| println!("{ev}"),
            );
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        } else {
            // Keep unused imports clean on non-Windows while providing quick status info.
            let _ = poll("");
            println!("Halo CLI — on macOS launch Halo.app (`make run`). Run `halo --self-test` for checks.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_ide_filter_excludes_chat_and_browsers() {
        assert!(is_windows_code_ide(Path::new(r"C:\Program Files\Microsoft VS Code\Code.exe")));
        assert!(is_windows_code_ide(Path::new(r"C:\Users\dev\AppData\Local\Programs\Microsoft VS Code Insiders\Code - Insiders.exe")));
        assert!(is_windows_code_ide(Path::new(r"C:\Program Files\JetBrains\RustRover\bin\rustrover64.exe")));
        assert!(!is_windows_code_ide(Path::new(r"C:\Program Files\Google\Chrome\Application\chrome.exe")));
        assert!(!is_windows_code_ide(Path::new(r"C:\Windows\explorer.exe")));
        assert!(!is_windows_code_ide(Path::new(r"C:\Program Files\Grok\Grok.exe")));
        assert!(is_windows_code_ide(Path::new(r"C:\Program Files\Grok\grok-ide.exe")));
    }

    #[test]
    fn clamp_keeps_full_panel_inside_ide_window() {
        let ide = RectF { x: 50.0, y: 40.0, w: 900.0, h: 650.0 };
        let (tx, ty) = clamp_tip_for_panel(945.0, 685.0, 210.0, 64.0, ide);
        let panel = RectF { x: tx - TIP_X, y: ty - TIP_Y, w: 210.0, h: 64.0 };
        assert!(ide.contains_rect(panel));
    }

    #[test]
    fn kinematics_and_renderer_work_cross_platform() {
        let ide = RectF { x: 100.0, y: 100.0, w: 1000.0, h: 700.0 };
        let mut bodies: [CursorBody; 3] = Default::default();
        let mut seed = 42u64;
        for step in 0..120 {
            step_kinematics(&mut bodies, ide, 1.0 / 60.0, step as f64 / 60.0, true, &mut seed);
            for b in &bodies {
                let panel = RectF { x: b.x - TIP_X, y: b.y - TIP_Y, w: 200.0, h: 62.0 };
                assert!(ide.contains_rect(panel));
            }
        }
        for a in AGENTS {
            let (w, h, px) = render_cursor_bgra(a, "editing lib.rs");
            assert!(w >= 110 && h == 64 && px.len() == w * h * 4);
            assert!(px.chunks_exact(4).filter(|c| c[3] > 200).count() > 400);
        }
    }
}
