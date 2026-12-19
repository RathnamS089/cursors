# Halo — handoff for any agent (Antigravity / Gemini, Codex, Claude)

Read this first. It is the single source of truth for picking up work on Halo.

## Vision

Halo is **three agent cursors and nothing else**. There is no Fix panel any more.

- **Codex** = white cursor, **Claude** = orange (`#E8743B`), **Gemini** = Google's four colors
  (`#4285F4 #EA4335 #FBBC05 #34A853`), all drawn as the rounded arrow with click rays
  (`shell/cursors.h`, `ACCursorView`).
- They sit on the code editor in front (VS Code, Cursor, Antigravity, Windsurf, Zed, Xcode, JetBrains…).
- When the editor, or the coding agent working in it (Claude Code, Codex, Antigravity), shows a
  **multiple-choice prompt**, all three agents pick an option at once and each cursor glides onto its pick.
- **If they agree**, one cursor (Claude when it's in the majority) clicks the option.
- **If they differ**, a small dark bubble opens from the cursors showing each pick plus a one-line reason.
  They argue one round: each agent sees the others' reasons and keeps or switches its pick. Then the majority clicks.
  If they're still split three ways, the bubble says "You decide" and nobody clicks.
- **Shared notebook**: every question, pick, argument and result is appended to
  `<repo>/.halo/handoff.md`. Its last 60 lines are pasted into every agent's prompt, so they look things up
  from earlier decisions fast without a file search. (`.halo/` has its own `.gitignore`, so it never gets committed.)

## Safety rules (do not break these)

1. **Never auto-click a permission prompt.** Anything about allow / permission / approve / run / execute /
   command / delete / remove / trust / access / always / don't ask / proceed / overwrite / install / push /
   deploy / force / reset / discard / credentials / password / pay is left for the person. The cursors show
   "hands off" and the bubble says "This one needs you". See `TNeedsPerson` in `shell/trio.m`. When unsure, add words, never remove them.
2. **Clicks stay inside the front editor window.** Before clicking, the prompt is re-scanned and the option's
   frame must be inside the editor window, and the prompt must be unchanged.
3. **Never move the person's mouse.** Clicks are `AXPress` through Accessibility, not synthetic mouse events.
4. Agents vote with **read-only** access (Claude: Read/Glob/Grep only; Codex: `-s read-only`; Gemini: `--mode plan`).
5. Don't write into the **Zeus** repo without asking the person. It has uncommitted deletions.

## Architecture

```
shell/trio.m      Objective-C app (menu-bar only). 60 FPS free-roam cursor kinematics, editor AX scan,
                  live streaming overlay, native IDE diff + VS Code companion bridge integration.
shell/cursors.h   Cursor drawing (ACCursorView), supported code editors (ACIsEditor), window listing
                  (ACWindows), AX helpers (ACAXString, ACAXFrame), native diff/reveal (ACOpenDiff, ACReveal),
                  and tap rings (ACTap).
shell/fixcore.h   C interface of the Rust core (active trio/swarm/auth/freefall exports).
src/lib.rs        Rust C-FFI entrypoints for the shell.
src/swarm.rs      3-agent parallel ensemble swarm (isolated worktrees, shared context memory, Top-K
                  consensus, atomic patch verification, per-hunk live editor streaming).
src/trio.rs       Parallel choice voting (`PICK: n / WHY: …`) and `.halo/handoff.md` recording.
src/memory.rs     Single shared context memory (`<repo>/.halo/context.json`) + `@mention` parser.
src/consensus.rs  Diff hunk clustering and per-agent point summaries.
src/agents.rs     CLI runners (`claude -p`, `codex exec`, `agy -p`) using OAuth-only sign-ins (no API keys).
src/git.rs        Worktree lifecycle, raw diff capture, and atomic patch application.
src/watch.rs      Active coding-agent session log inspection.
src/freefall.rs   Freefall MCP status and screen-capture integration.
src/trace.rs      Lightweight span tracer for agent runs.
src/util.rs       PATH resolution for GUI apps, OAuth-only env scrubbing, and process timeouts.
extensions/       VS Code / Code Insiders / Cursor / Antigravity companion bridge (`halo-editor-bridge`).
examples/         `swarm_run.rs` CLI runner for live 3-agent swarm rounds.
freefall/         Git submodule (`RathnamS089/halo`, fork of Freefall) providing the `freefall mcp` backend.
```

Flow: `tick` → `scan` (AX walk → `TFindChoice`) → `TNeedsPerson`? hold : `vote round 1` →
`fx_trio_vote` (background thread) → `voted:` → move cursors → agree? `click:` : bubble + `vote round 2` → majority? `click:` : hold.

Choice detection (`TFindChoice`): spatially clustered numbered options `1..k` or `A..H` (including clickable `AXGroup`
cards with `AXPress` and deep child text, preferring the bottom-most prompt with a `?` question horizontally aligned
above it, stripping trailing `"Other"`/`"Type something"` placeholders); otherwise clustered radio buttons; otherwise
unnumbered stacked choice cards directly under a `?` question. Terminal prompts (`TParseTerminalText`) detect active
vertical and inline (`❯ 1. Yes  2. No`) prompts in Terminal/iTerm2/Warp/Ghostty/WezTerm/Alacritty/Kitty and editor
integrated terminals, sending the digit key only when frontmost, unchanged, safe, and idle.

## Build and run

```bash
cd ~/Agent-dock/halo
make freefall   # init Freefall submodule + build freefall/.venv/bin/freefall CLI
make run        # cargo build --release, clang shell/trio.m, sign, install to ~/Applications/Halo.app, open
make test       # Halo --self-test (61 GUI/terminal/safety checks) + cargo test --release
~/Applications/Halo.app/Contents/MacOS/Halo --dump-ax "Code - Insiders"   # dump live AX tree & detection result
```

Use rustup's cargo at `~/.cargo/bin/cargo` because Homebrew's cargo on this Mac is broken. Halo needs **Accessibility**
permission (System Settings › Privacy & Security › Accessibility). Signing with a stable identity keeps that grant across rebuilds.

Menu bar item `◢◤◢`: current repo, **Choose repo…**, **Open handoff.md**, **Pause cursors**,
**Show a test prompt** (an internal window with a made-up 3-option question, to watch a full vote/argue/click
without an editor), **Quit**.

## Current state (2026-12-18)

- Branch `three-cursors` in `~/Agent-dock/halo`. The fork on GitHub (RathnamS089/halo) was rolled back to plain Freefall,
  and the old work is at tag `old-halo`. The previous cursor prototype is commit `982a72d` on `master`.
- Done:
  - **60 FPS free-roam cursor kinematics** ([shell/trio.m](shell/trio.m)): each cursor spawns at a distinct random spot inside the frontmost code editor, roams freely with spring-damper + curved-arc steering and soft inter-cursor repulsion, glides onto picks on vote, and stays strictly clamped inside code editors (`ACIsEditor` only — never appears in non-editor apps, hides when covered, skips `AXTabGroup`/`AXTab` so concurrent/background tabs are never monitored).
  - **Claude Code OAuth-only** ([src/util.rs](src/util.rs), [src/agents.rs](src/agents.rs)): uninstalled conflicting/stale Claude binaries, reinstalled `@anthropic-ai/claude-code@2.1.352`, stripped all API key & base-URL env vars (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, etc.), rejected `authMethod: api_key` in auth checks, and added a 1-click **"Sign in Claude (OAuth, no API key)…"** menu item in `◢◤◢`.
  - **Single shared context memory** ([src/memory.rs](src/memory.rs)): in-memory cached `<repo>/.halo/context.json` storing deduplicated facts, active file/task claims (prevents duplicate agent work), recent Top-K decisions, and `@claude`/`@codex`/`@gemini`/`@all` mentions parsed from `handoff.md`.
  - **Agent Swarm + Top-K + Freefall** ([src/swarm.rs](src/swarm.rs), [src/trio.rs](src/trio.rs), [src/freefall.rs](src/freefall.rs)): detects when the main coding agent is active in the repo (or new `handoff.md` mentions appear), runs all three agents in parallel with shared context memory, writes each agent's own file (`<repo>/.halo/<agent>.md` + isolated git worktree edits, Zeus repo strictly write-protected), ranks proposals/diffs via Top-K consensus, and exposes Freefall status alongside AX fast actions.
  - **Live streaming bubble, vote-count badges & winner crown** ([shell/cursors.h](shell/cursors.h), [shell/trio.m](shell/trio.m)): streams agent status/picks/proposals live, shows vote counts (`2/3`, `3/3`), and renders a gold crown + double tap ring on the winner.
  - Fixed Gemini fast model (`gemini-4-hydrogen-low` replacing removed `gemini-3.8-flash-medium`).
- Default repo for votes and the notebook is `~/Agent-dock/halo` until the person picks one.

## Next tasks (pick from the top)

1. Live-verify against real prompts with Accessibility granted to `~/Applications/Halo.app`: Claude Code's question UI
   in VS Code / Terminal, Codex's choice prompt, and Antigravity's agent choice cards. Run
   `~/Applications/Halo.app/Contents/MacOS/Halo --dump-ax <app>` if any real prompt isn't detected and tune `TFindChoice`.
