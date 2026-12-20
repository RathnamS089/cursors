# Cursors (Halo)

**Three live agent cursors — Claude, Codex, and Gemini — working together strictly inside your code IDE (macOS & Windows).**

Halo is a native desktop app (**macOS `Halo.app`** in Objective-C + Rust core, and **Windows `halo.exe`** native Win32 layered overlay + Rust core) that renders three independent, physics-driven agent cursors directly over your active code IDE. They collaborate as a parallel ensemble swarm with a single shared context memory, resolve coding decisions via Top-K consensus, stream verified diffs inline into your editor, and pair OS Accessibility with [Freefall](https://github.com/RathnamS089/halo) (`freefall mcp`).

## Features

- **Smooth Free-Roam Cursor Kinematics (120 Hz ProMotion on macOS · 60 FPS on Windows)** — Each agent has its own color (**Codex** white, **Claude** orange `#E8743B`, **Gemini** Google four-color), spawns inside the frontmost code IDE, roams smoothly with spring-damper steering and soft repulsion, and glides onto picks or active edit lines.
- **Code IDEs Only (Strict Confinement)** — Cursors and overlays stay strictly inside active code IDE windows (VS Code, VS Code Insiders, Cursor, Windsurf, Zed, Grok IDE, JetBrains IDEs, Visual Studio, Xcode, Sublime Text, Nova, standalone Antigravity IDE), hide instantaneously when switching to chat apps (including Antigravity desktop App), browsers, terminals, or other Spaces, clamp the full cursor + status pill inside IDE bounds, and skip `AXTabGroup`/`AXTab` so concurrent tabs are never monitored.
- **Fast Parallel 3-Agent Ensemble & Top-K Consensus** — Runs Claude Code (`claude -p`), Codex (`codex exec --ephemeral --ignore-user-config --ignore-rules -c approval_policy="never"` with inlined target file context), and Gemini (`agy -p`) in parallel in isolated git worktrees, shares a single deduplicated context memory (`<repo>/.halo/context.json` + `<repo>/.halo/handoff.md`), ranks proposals/patches by agreement and confidence, and only accepts edits when Top-K consensus and tests pass.
- **Live Inline Editing & Native Diffs** — Streams verified Top-K hunks directly into open editors via the included [Halo Live Inline Editor Bridge](extensions/halo-editor-bridge/) (`editor.edit()` with inline red/green diff highlights and native `⌘Z` undo for VS Code / Insiders / Cursor / Antigravity / Grok IDE) with automatic fallback to native IDE side-by-side diff tabs and progressive file streaming for JetBrains / Zed / Xcode.
- **OAuth-Only (Zero API Keys)** — Uses each CLI's own browser OAuth login (`claude`, `codex`, `agy`) and strips API key / custom base-URL environment variables so no API keys are required or accepted.
- **Freefall MCP Backend Included** — Bundles Freefall as a git submodule (`freefall/`) and auto-detects `freefall/.venv/bin/freefall` (or `FREEFALL_BIN` / global installs) for `freefall mcp` screen observation alongside native macOS Accessibility.

## Safety Rules

1. **Never auto-clicks permission prompts** — Prompts involving approval, running commands, deleting files, pushing, deploying, credentials, or payments are always held for the human (`TNeedsPerson`).
2. **Never moves your mouse** — UI clicks use Accessibility `AXPress`, and editor edits use verified git patches / `editor.edit()`, never synthetic mouse hijacking.
3. **Window-clamped & re-verified** — Before any action, targets are re-scanned to confirm the prompt is unchanged and still inside the frontmost editor window.
4. **Read-only voting** — Choice voting runs with read-only agent permissions (`Read`/`Glob`/`Grep` for Claude, `-s read-only` for Codex, `--mode plan` for Gemini).

## Requirements

### Common (macOS & Windows)
- **Git** on `PATH`
- At least one signed-in agent CLI via **OAuth** (zero API keys required):
  - **Claude Code:** `claude auth login`
  - **Codex:** `codex login`
  - **Gemini / Antigravity:** `agy login`

### Platform Requirements
- **macOS:** macOS 14+ (Apple Silicon or Intel). Building from source requires Xcode Command Line Tools (`xcode-select --install`), Rust via [`rustup`](https://rustup.rs/), and optionally Python 3.12–3.13 + [`uv`](https://docs.astral.sh/uv/) for the Freefall submodule.
- **Windows:** Windows 10/11 (x64). Building from source requires [Rust (`rustup`)](https://rustup.rs/) with the `x86_64-pc-windows-msvc` toolchain and [Visual Studio Build Tools (Desktop development with C++)](https://visualstudio.microsoft.com/visual-cpp-build-tools/).

## Installation

### macOS

#### Option A — Install Prebuilt Release (`Halo-macos-arm64.zip` or `Halo-macos-x64.zip`)
1. Download **`Halo-macos-arm64.zip`** (Apple Silicon) or **`Halo-macos-x64.zip`** (Intel Mac `x86_64`) from the [Releases](https://github.com/RathnamS089/cursors/releases) page (or from the latest workflow artifacts under **Actions → Release Builds (macOS & Windows)**).
2. Unzip and move `Halo.app` to `~/Applications/`:
   ```bash
   unzip Halo-macos-arm64.zip -d Halo-macos
   mkdir -p ~/Applications
   cp -R Halo-macos/Halo.app ~/Applications/
   # If signed ad-hoc, remove the download quarantine attribute:
   xattr -dr com.apple.quarantine ~/Applications/Halo.app
   ```
3. Launch Halo:
   ```bash
   open ~/Applications/Halo.app
   ```
4. Grant **Accessibility** permission to `~/Applications/Halo.app` in **System Settings → Privacy & Security → Accessibility** (and **Screen Recording** if using screen capture). Look for the `◢◤◢` icon in your menu bar and focus any supported code IDE.

#### Option B — Build & Install from Source (macOS)
```bash
# 1. Clone with the Freefall submodule
git clone --recursive https://github.com/RathnamS089/cursors.git
cd cursors

# 2. (Optional) Build the Freefall MCP CLI (freefall/.venv/bin/freefall)
make freefall

# 3. Build, sign, install to ~/Applications/Halo.app, and launch
make run
```

---

### Windows

#### Option A — Install Prebuilt Release (`Halo-windows-x64.zip` or `Halo-windows-x86.zip`)
1. Download **`Halo-windows-x64.zip`** (64-bit `x86_64`) or **`Halo-windows-x86.zip`** (32-bit `x86`) from the [Releases](https://github.com/RathnamS089/cursors/releases) page (or from the latest workflow artifacts under **Actions → Release Builds (macOS & Windows)**).
2. Extract the archive (for example to `C:\Tools\Halo` or `%LOCALAPPDATA%\Halo`):
   ```powershell
   Expand-Archive -Path .\Halo-windows-x64.zip -DestinationPath "$env:LOCALAPPDATA\Halo" -Force
   cd "$env:LOCALAPPDATA\Halo"
   ```
3. *(Optional)* Install the inline red/green diff bridge for VS Code & VS Code Insiders:
   ```powershell
   .\install-vscode-bridge.ps1
   ```
4. Launch Halo:
   ```powershell
   .\halo.exe
   ```
   Halo runs silently in the **Windows system tray** (right-click the tray icon to trigger an ensemble run, pause/resume, or quit). Cursors appear strictly inside your active code IDE window (VS Code, VS Code Insiders, Cursor, Windsurf, Zed, JetBrains IDEs, Visual Studio, Sublime Text, Grok IDE, standalone Antigravity IDE) and hide immediately when you switch away.

#### Option B — Build & Package from Source (Windows PowerShell)
```powershell
# 1. Clone the repository
git clone --recursive https://github.com/RathnamS089/cursors.git
cd cursors

# 2. Build, run self-tests + unit tests, and package dist\Halo-windows-x64.zip
.\scripts\package-release.ps1

# 3. (Optional) Install the VS Code / VS Code Insiders inline bridge
.\scripts\install-vscode-bridge.ps1

# 4. Run Halo
.\target\release\halo.exe
```

---

### Optional: Install the Live Inline Editor Bridge Extension

For live inline red/green diff streaming and native Undo (`⌘Z` / `Ctrl+Z`) inside **VS Code**, **VS Code Insiders**, **Cursor**, **Grok IDE**, or **standalone Antigravity IDE**:

**macOS:**
```bash
# VS Code
mkdir -p ~/.vscode/extensions/halo.halo-editor-bridge-0.1.0
cp -R extensions/halo-editor-bridge/* ~/.vscode/extensions/halo.halo-editor-bridge-0.1.0/

# VS Code Insiders
mkdir -p ~/.vscode-insiders/extensions/halo.halo-editor-bridge-0.1.0
cp -R extensions/halo-editor-bridge/* ~/.vscode-insiders/extensions/halo.halo-editor-bridge-0.1.0/
```

**Windows (PowerShell):**
```powershell
.\scripts\install-vscode-bridge.ps1
```

Then run **Developer: Reload Window** (`⇧⌘P` on macOS / `Ctrl+Shift+P` on Windows) in your editor.

## Build, Test & Release Commands

### macOS
```bash
make test         # Runs Halo --self-test (65 ObjC checks) + halo --self-test + cargo test --release
make app          # Builds build/Halo.app without installing
make install      # Builds, signs, and copies to ~/Applications/Halo.app
make release      # Packages dist/Halo-macos-arm64.zip + SHA256 checksum
make clean        # Removes build/, dist/, and target/
```

### Windows (PowerShell)
```powershell
cargo build --release --bin halo      # Builds target\release\halo.exe
cargo test --release                  # Runs all Rust unit tests
.\scripts\package-release.ps1         # Builds, tests, and packages dist\Halo-windows-x64.zip + SHA256
```

GitHub Actions (`.github/workflows/release.yml`) automatically builds and tests **macOS Apple Silicon (`Halo-macos-arm64.zip`)**, **macOS Intel (`Halo-macos-x64.zip`)**, **Windows 64-bit (`Halo-windows-x64.zip`)**, and **Windows 32-bit (`Halo-windows-x86.zip`)** release archives on every Pull Request and version tag (`v*`).

Run a single 3-agent swarm round directly from the terminal:

```bash
cargo run --release --example swarm_run -- /path/to/repo "task description" path/to/file.rs --edit
```

## Repository Layout

```text
shell/
  trio.m           macOS menu-bar app, 120 Hz ProMotion cursor kinematics, AX scanner, live overlay
  cursors.h        Cursor rendering, strict code-IDE filter, AX helpers, native diff/reveal
  fixcore.h        C FFI header for the Rust core
  Info.plist       App bundle metadata
src/
  bin/halo.rs      Windows native Win32 layered-overlay + tray desktop app (halo.exe) & cross-platform self-test
  lib.rs           C FFI entrypoints (trio, swarm, OAuth status, Freefall status)
  swarm.rs         3-agent parallel ensemble coordinator, Top-K ranking, atomic patch & hunk streaming
  trio.rs          Parallel choice voting and .halo/handoff.md recording
  memory.rs        Shared context memory (<repo>/.halo/context.json) and @mention parser
  consensus.rs     Diff hunk clustering and per-agent summaries
  agents.rs        Cross-platform OAuth-only CLI runners (claude, codex, agy)
  git.rs           Isolated worktrees, raw diff capture, atomic patch application
  watch.rs         Active coding-agent session log inspection
  freefall.rs      Freefall MCP client and binary auto-detection
  trace.rs         Lightweight span tracer
  util.rs          Cross-platform PATH resolution, env scrubbing, process timeouts
scripts/
  package-release.sh         macOS arm64 release packager (dist/Halo-macos-arm64.zip)
  package-release.ps1        Windows x64 release packager (dist/Halo-windows-x64.zip)
  install-vscode-bridge.ps1  Windows VS Code / Insiders extension installer
.github/workflows/
  release.yml      CI builds & tests for macOS arm64 and Windows x64 release archives
extensions/
  halo-editor-bridge/   VS Code-family inline streaming extension (editor.edit + diff highlights)
examples/
  swarm_run.rs          CLI harness for running a live swarm round
freefall/               Git submodule (RathnamS089/halo, fork of Freefall)
Makefile                Build, sign, install, release, Freefall setup, and test targets
HANDOFF.md              Detailed engineering notes and architecture handoff
```

## License

MIT
