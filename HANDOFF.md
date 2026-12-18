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
shell/trio.m      Objective-C app (menu-bar only). Scans the front editor's AX tree every 1 s,
                  finds a choice prompt, moves the cursor panels, shows the bubble, clicks.
shell/cursors.h   Cursor drawing (ACCursorView), the editor list (ACIsEditor), window listing
                  (ACWindows), AX helpers (ACAXString, ACAXFrame), the tap ring (ACTap).
                  Its ACCursors class belongs to the old "agents walk the editor" mode and is unused by trio.m.
shell/fixcore.h   C interface of the Rust core.
src/trio.rs       The vote: runs the three CLIs in parallel (fast settings), parses
                  "PICK: n / WHY: …", writes .halo/handoff.md. FFI: fx_trio_vote, fx_trio_record (src/lib.rs).
src/agents.rs     How each CLI is started (claude -p, codex exec, agy -p) with the user's own sign-ins.
src/util.rs       PATH for GUI apps (~/.local/bin, Homebrew), process runner with timeouts.
src/*.rs (rest)   Old Fix-panel engine (jobs, worktrees, consensus diffs, converse, watch). Not used by
                  trio.m. It's safe to delete it later, as long as lib.rs is trimmed to match.
shell/main.m      The OLD Fix panel app. No longer built. Kept only for reference until the trio app is stable.
```

Flow: `tick` → `scan` (AX walk → `TFindChoice`) → `TNeedsPerson`? hold : `vote round 1` →
`fx_trio_vote` (background thread) → `voted:` → move cursors → agree? `click:` : bubble + `vote round 2` → majority? `click:` : hold.

Choice detection (`TFindChoice`): buttons, rows, cells, links or menu items whose text starts with `1.` `2)` `A.` `3 `…,
numbered 1..k (k ≥ 2) and close together; otherwise a group of radio buttons. The question is the nearest static
text above the first option, and text ending in `?` is preferred.

## Build and run

```bash
cd ~/Agent-dock/halo
make run        # cargo build --release, clang shell/trio.m, sign, install to ~/Applications/Halo.app, open
~/.cargo/bin/cargo test --release trio   # parser test
```

Use rustup's cargo at `~/.cargo/bin/cargo` because Homebrew's cargo on this Mac is broken. Halo needs **Accessibility**
permission (System Settings › Privacy & Security › Accessibility). Signing with a stable identity keeps that grant across rebuilds.

Menu bar item `◢◤◢`: current repo, **Choose repo…**, **Open handoff.md**, **Pause cursors**,
**Show a test prompt** (an internal window with a made-up 3-option question, to watch a full vote/argue/click
without an editor), **Quit**.

## Current state (2026-12-18)

- Branch `three-cursors` in `~/Agent-dock/halo`. The fork on GitHub (RathnamS089/halo) was rolled back to plain Freefall,
  and the old work is at tag `old-halo`. The previous cursor prototype is commit `982a72d` on `master`.
- Done: the trio core (`src/trio.rs`), the trio app (`shell/trio.m`), the Fix panel dropped from the build.
- Default repo for votes and the notebook is `~/Agent-dock/halo` until the person picks one.

## Next tasks (pick from the top)

1. Test against real prompts: Claude Code's question UI in VS Code, Codex's choice prompt, and Antigravity's agent
   choice cards. Tune `TFindChoice` for whichever doesn't get detected. Dump the AX tree to see the roles and titles.
2. Terminal prompts (Claude Code or Codex in Terminal/iTerm, like `❯ 1. Yes  2. No`): AX shows one text area. Detect by
   parsing its value and "click" by sending the digit key only when the terminal is front and the person is idle.
   Safety rule 1 still applies.
3. Speed: cache the AX walk, and only rescan when the window's AX tree changes (AXObserver on
   `kAXCreatedNotification` / `kAXValueChangedNotification`).
4. Let the bubble show live streaming reasons as each agent answers, instead of waiting for all three.
5. Delete the old Fix engine modules and `shell/main.m` once trio is stable. Trim `lib.rs` and `fixcore.h` to match.
6. Show the vote count on the cursors' tags, and give the winner a small crown or tap ring.
