const $ = (id) => document.getElementById(id);

function ask(m) {
  return chrome.runtime.sendMessage(m);
}

function paint(s) {
  $('dot').className = 'dot' + (s.connected && !s.paused ? ' on' : '');
  let statusText;
  if (s.paused) {
    statusText = 'Paused: the agent cannot see or use any tab.';
  } else if (s.connected) {
    const base = s.working ? 'Working in the browser. ' : 'Connected to FastUse. ';
    statusText = base + 'The agent has ' + s.owned + ' tab' + (s.owned === 1 ? '' : 's') + ' of its own.';
  } else {
    const stateNote = s.bridgeState === 'reconnecting'
      ? `Reconnecting (attempt ${s.reconnectAttempts || 1})...`
      : 'Not connected to fastuse';
    statusText = stateNote + (s.error ? ' (' + s.error + ')' : '') + '. Run “fastuse browser-install”, then reload this extension.';
  }
  $('status').textContent = statusText;
  const prog = $('progress');
  if (s.working && s.progress) {
    prog.hidden = false;
    const p = s.progress;
    prog.textContent = `Step ${p.step}/${p.total} · ${p.tool} [${p.phase}]` + (p.detail ? ` — ${p.detail}` : '');
  } else {
    prog.hidden = true;
  }
  $('pause').textContent = s.paused ? 'Let the agent work again' : 'Pause the agent';
  $('pause').className = s.paused ? '' : 'stop';
  const timing = $('timing');
  timing.hidden = !s.timing;
  if (s.timing) timing.textContent = `Last ${s.timing.count} successful batches · median ${s.timing.median} ms · p95 ${s.timing.p95} ms`;
  $('share').style.display = s.shareable ? '' : 'none';
  $('share').textContent = s.shared ? 'Stop sharing this tab' : 'Share this tab';
}

(async () => {
  const refresh = async () => paint(await ask({ type: 'status' }));
  await refresh();
  setInterval(() => refresh().catch(() => {}), 500);
  $('pause').onclick = async () => paint(await ask({ type: 'toggle-pause' }));
  $('share').onclick = async () => paint(await ask({ type: 'toggle-share' }));
})();
