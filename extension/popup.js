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

chrome.runtime.getPlatformInfo().then(({os}) => {
  if (os !== 'win') return;
  $('local').hidden = false;
  const confirm = $('confirm');
  const copies = $('copies');
  let token;
  const selected = () => [...copies.querySelectorAll('input:checked')].map(e=>Number(e.value));
  copies.onchange = () => {
    const n = selected().length;
    confirm.disabled = !n;
    confirm.textContent = 'Close selected tabs (' + n + ')';
  };
  $('review').onclick = async e => {
    if (!e.isTrusted) return;
    confirm.hidden = true;
    copies.replaceChildren();
    const res = await ask({type:'review'});
    token = res.token;
    $('notice').textContent = res.copies?.length ? 'Only selected tabs in this window will close.' : 'No eligible tabs.';
    for (const t of res.copies || []) {
      const row = document.createElement('label');
      const check = document.createElement('input');
      check.type = 'checkbox';
      check.value = t.id;
      const url = document.createElement('small');
      url.textContent = t.url;
      row.append(check, ' '+(t.index+1)+(t.active?' (current)':'')+' · '+t.title, url);
      copies.append(row);
    }
    copies.onchange();
    confirm.hidden = !res.copies?.length;
  };
  confirm.onclick = async e => {
    if (!e.isTrusted || confirm.disabled) return;
    confirm.disabled = true;
    const ids = selected();
    copies.replaceChildren();
    confirm.hidden = true;
    const res = await ask({type:'confirm-review',token,ids}).catch(()=>({}));
    $('notice').textContent = res.closed ? 'Closed '+res.closed+'.' : res.error || 'Check tabs before continuing.';
  };
});
