const vscode = require('vscode');
const fs = require('fs');
const path = require('path');

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function activate(context) {
  const seenIds = new Set();
  const watchers = [];
  const timers = [];

  const statusItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 90);
  statusItem.text = '$(sparkle) Halo Live';
  statusItem.tooltip = 'Halo Live Inline Editor Bridge active (multi-hunk editor.edit() + Cmd+Z undo)';
  statusItem.command = 'haloBridge.clearHighlights';
  statusItem.show();
  context.subscriptions.push(statusItem);

  const removedDeco = vscode.window.createTextEditorDecorationType({
    backgroundColor: 'rgba(248, 81, 73, 0.25)',
    isWholeLine: true,
    overviewRulerColor: '#F85149',
    borderWidth: '0 0 0 3px',
    borderStyle: 'solid',
    borderColor: '#F85149',
  });

  const addedDeco = vscode.window.createTextEditorDecorationType({
    backgroundColor: 'rgba(46, 160, 67, 0.22)',
    isWholeLine: true,
    overviewRulerColor: '#3FB950',
    borderWidth: '0 0 0 3px',
    borderStyle: 'solid',
    borderColor: '#3FB950',
  });

  context.subscriptions.push(
    vscode.commands.registerCommand('haloBridge.clearHighlights', () => {
      for (const ed of vscode.window.visibleTextEditors) {
        ed.setDecorations(removedDeco, []);
        ed.setDecorations(addedDeco, []);
      }
      statusItem.text = '$(sparkle) Halo Live';
    })
  );

  async function applyStreamPayload(payload) {
    if (!payload || !payload.id || seenIds.has(payload.id)) return;
    seenIds.add(payload.id);
    if (seenIds.size > 100) seenIds.clear();

    const targetPath = payload.after;
    if (!targetPath || !fs.existsSync(targetPath)) return;

    const doc = await vscode.workspace.openTextDocument(vscode.Uri.file(targetPath));
    const editor = await vscode.window.showTextDocument(doc, {
      preserveFocus: true,
      preview: false,
    });

    const author = payload.agent ? payload.agent[0].toUpperCase() + payload.agent.slice(1) : 'Halo';
    const badge = payload.badge ? ` (${payload.badge})` : '';
    statusItem.text = `$(sync~spin) Halo writing (${author})`;

    // Normalize into an ordered array of surgical hunks.
    let hunks = Array.isArray(payload.hunks) && payload.hunks.length > 0
      ? payload.hunks
      : [{
          start_line: payload.start_line || 0,
          old_end_line: payload.old_end_line || payload.start_line || 0,
          removed: Array.isArray(payload.removed) ? payload.removed : [],
          added: Array.isArray(payload.added) ? payload.added : [],
        }];

    let lineDelta = 0;
    const greenDecorations = [];
    let firstEdit = true;

    for (let hIdx = 0; hIdx < hunks.length; hIdx++) {
      const h = hunks[hIdx];
      const isLastHunk = hIdx === hunks.length - 1;
      const startLine = Math.max(0, Math.min((h.start_line || 0) + lineDelta, editor.document.lineCount));
      const oldSpan = Math.max(0, (h.old_end_line || h.start_line || 0) - (h.start_line || 0));
      const oldEndLine = Math.max(startLine, Math.min(startLine + oldSpan, editor.document.lineCount));
      const added = Array.isArray(h.added) ? h.added : [];

      const revealPos = new vscode.Position(Math.min(startLine, Math.max(0, editor.document.lineCount - 1)), 0);
      editor.revealRange(new vscode.Range(revealPos, revealPos), vscode.TextEditorRevealType.InCenter);

      if (oldEndLine > startLine) {
        const remRange = new vscode.Range(startLine, 0, oldEndLine - 1, editor.document.lineAt(oldEndLine - 1).text.length);
        editor.setDecorations(removedDeco, [remRange]);
        await sleep(220);
      }

      const replaceRange =
        oldEndLine < editor.document.lineCount
          ? new vscode.Range(startLine, 0, oldEndLine, 0)
          : new vscode.Range(
              Math.max(0, startLine),
              0,
              Math.max(0, editor.document.lineCount - 1),
              editor.document.lineCount > 0 ? editor.document.lineAt(editor.document.lineCount - 1).text.length : 0
            );

      if (added.length === 0) {
        await editor.edit(
          (eb) => eb.delete(replaceRange),
          { undoStopBefore: firstEdit, undoStopAfter: isLastHunk }
        );
        firstEdit = false;
        editor.setDecorations(removedDeco, []);
      } else {
        const needTrailingNl = oldEndLine < editor.document.lineCount;
        const firstText = added[0] + (added.length > 1 || needTrailingNl ? '\n' : '');
        await editor.edit(
          (eb) => eb.replace(replaceRange, firstText),
          { undoStopBefore: firstEdit, undoStopAfter: isLastHunk && added.length === 1 }
        );
        firstEdit = false;
        editor.setDecorations(removedDeco, []);

        const addGreenLine = (ln, tag) => {
          if (ln < editor.document.lineCount) {
            const lineObj = editor.document.lineAt(ln);
            const item = { range: new vscode.Range(ln, 0, ln, lineObj.text.length) };
            if (tag) {
              item.renderOptions = {
                after: {
                  contentText: `   ● ${author}${badge} · Top-1 accepted`,
                  color: 'rgba(126, 231, 135, 0.88)',
                  fontStyle: 'italic',
                },
              };
            }
            greenDecorations.push(item);
            editor.setDecorations(addedDeco, greenDecorations);
          }
        };

        addGreenLine(startLine, hIdx === 0);
        for (let i = 1; i < added.length; i++) {
          await sleep(80);
          const insLine = startLine + i;
          const isFinalLine = i === added.length - 1;
          const suffix = !isFinalLine ? '\n' : '';
          await editor.edit(
            (eb) => eb.insert(new vscode.Position(Math.min(insLine, editor.document.lineCount), 0), added[i] + suffix),
            { undoStopBefore: false, undoStopAfter: isLastHunk && isFinalLine }
          );
          addGreenLine(insLine, false);
        }
      }

      lineDelta += added.length - oldSpan;
      if (!isLastHunk) await sleep(140);
    }

    await editor.document.save();
    statusItem.text = `$(check) Halo wrote (${author})`;

    setTimeout(() => {
      try {
        editor.setDecorations(addedDeco, []);
        editor.setDecorations(removedDeco, []);
        statusItem.text = '$(sparkle) Halo Live';
      } catch (_) {}
    }, 15000);
  }

  function watchFolder(folderPath) {
    const haloDir = path.join(folderPath, '.halo');
    const alivePath = path.join(haloDir, 'bridge-alive.json');
    const streamPath = path.join(haloDir, 'editor-stream.json');

    const touchAlive = () => {
      try {
        if (fs.existsSync(haloDir)) {
          fs.writeFileSync(
            alivePath,
            JSON.stringify({ app: vscode.env.appName, pid: process.pid, ts_ms: Date.now() })
          );
        }
      } catch (_) {}
    };

    const checkStream = () => {
      try {
        if (!fs.existsSync(streamPath)) return;
        const raw = fs.readFileSync(streamPath, 'utf8');
        const payload = JSON.parse(raw);
        applyStreamPayload(payload).catch(() => {});
      } catch (_) {}
    };

    touchAlive();
    checkStream();

    timers.push(setInterval(touchAlive, 10000));
    timers.push(setInterval(checkStream, 150));

    try {
      if (fs.existsSync(haloDir)) {
        const w = fs.watch(haloDir, (_, fname) => {
          if (fname === 'editor-stream.json') checkStream();
        });
        watchers.push(w);
      }
    } catch (_) {}
  }

  for (const wf of vscode.workspace.workspaceFolders || []) {
    watchFolder(wf.uri.fsPath);
  }
  context.subscriptions.push(
    vscode.workspace.onDidChangeWorkspaceFolders((e) => {
      for (const wf of e.added) watchFolder(wf.uri.fsPath);
    })
  );

  context.subscriptions.push({
    dispose() {
      for (const w of watchers) try { w.close(); } catch (_) {}
      for (const t of timers) clearInterval(t);
      removedDeco.dispose();
      addedDeco.dispose();
    },
  });
}

function deactivate() {}

module.exports = { activate, deactivate };
