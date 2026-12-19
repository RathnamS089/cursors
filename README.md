# Cursors (Halo)

**Three live agent cursors — Claude, Codex, and Gemini — working together strictly inside your code IDE (macOS & Windows).**

Halo is a native desktop app (**macOS `Halo.app`** in Objective-C + Rust core, and **Windows `halo.exe`** native Win32 layered overlay + Rust core) that renders three independent, physics-driven agent cursors directly over your active code IDE. They collaborate as a parallel ensemble swarm with a single shared context memory, resolve coding decisions via Top-K consensus, stream verified diffs inline into your editor, and pair OS Accessibility with [Freefall](https://github.com/RathnamS089/halo) (`freefall mcp`).

## Features

- **60 FPS Free-Roam Cursor Kinematics** — Each agent has its own color (**Codex** white, **Claude** orange `#E8743B`, **Gemini** Google four-color), spawns inside the frontmost code editor, roams smoothly with spring-damper steering and soft repulsion, and glides onto picks or active edit lines.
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

- **macOS 14+** (Apple Silicon or Intel) with Xcode Command Line Tools, **or Windows 10/11 (x64)** with MSVC Build Tools
- **Rust** via `rustup` (`cargo`)
- **Python 3.12–3.13** + [`uv`](https://docs.astral.sh/uv/) (optional, for the Freefall submodule CLI)
- At least one signed-in agent CLI via OAuth:
  - Claude Code (`claude`)
  - Codex (`codex`)
  - Gemini / Antigravity (`agy`)

## Quick Start

```bash
# 1. Clone with the Freefall submodule
git clone --recursive https://github.com/RathnamS089/cursors.git
cd cursors

# 2. Build the Freefall MCP CLI (freefall/.venv/bin/freefall)
make freefall

# 3. Build, sign, install to ~/Applications/Halo.app, and launch
make run
```

Grant **Accessibility** permission to `~/Applications/Halo.app` in **System Settings → Privacy & Security → Accessibility** (and **Screen Recording** if using screen capture). Look for the `◢◤◢` icon in your macOS menu bar.

### Optional: Install the VS Code / Insiders / Cursor / Antigravity Inline Bridge

```bash
# VS Code
mkdir -p ~/.vscode/extensions/halo.halo-editor-bridge-0.1.0
cp -R extensions/halo-editor-bridge/* ~/.vscode/extensions/halo.halo-editor-bridge-0.1.0/

# VS Code Insiders
mkdir -p ~/.vscode-insiders/extensions/halo.halo-editor-bridge-0.1.0
cp -R extensions/halo-editor-bridge/* ~/.vscode-insiders/extensions/halo.halo-editor-bridge-0.1.0/
```

Then run **Developer: Reload Window** (`⇧⌘P`) in your editor.

## Build, Test & Release Packages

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
.\scripts\package-release.ps1         # Builds target\release\halo.exe, runs tests, packages dist\Halo-windows-x64.zip
.\scripts\install-vscode-bridge.ps1   # Installs Halo Live Editor Bridge into VS Code & VS Code Insiders
```

GitHub Actions (`.github/workflows/release.yml`) automatically builds and tests both **macOS (`Halo-macos-arm64.zip`)** and **Windows (`Halo-windows-x64.zip`)** release archives on every Pull Request and tag (`v*`).

Run a single 3-agent swarm round directly from the terminal:

```bash
~/.cargo/bin/cargo run --release --example swarm_run -- /path/to/repo "task description" path/to/file.rs
```

## Repository Layout

```text
shell/
  trio.m           macOS menu-bar app, 60 FPS cursor kinematics, AX scanner, live overlay
  cursors.h        Cursor rendering, supported editor list, AX helpers, native diff/reveal
  fixcore.h        C FFI header for the Rust core
  Info.plist       App bundle metadata
src/
  lib.rs           C FFI entrypoints (trio, swarm, OAuth status, Freefall status)
  swarm.rs         3-agent parallel ensemble coordinator, Top-K ranking, atomic patch & hunk streaming
  trio.rs          Parallel choice voting and .halo/handoff.md recording
  memory.rs        Shared context memory (<repo>/.halo/context.json) and @mention parser
  consensus.rs     Diff hunk clustering and per-agent summaries
  agents.rs        OAuth-only CLI runners (claude, codex, agy)
  git.rs           Isolated worktrees, raw diff capture, atomic patch application
  watch.rs         Active coding-agent session log inspection
  freefall.rs      Freefall MCP client and binary auto-detection
  trace.rs         Lightweight span tracer
  util.rs          GUI PATH resolution, env scrubbing, process timeouts
extensions/
  halo-editor-bridge/   VS Code-family inline streaming extension (editor.edit + diff highlights)
examples/
  swarm_run.rs          CLI harness for running a live swarm round
freefall/               Git submodule (RathnamS089/halo, fork of Freefall)
Makefile                Build, sign, install, Freefall setup, and test targets
HANDOFF.md              Detailed engineering notes and architecture handoff
```

## License

MIT
