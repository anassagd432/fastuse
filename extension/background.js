// fastuse browser: service worker.
// Talks to the `fastuse` program on this computer through Chrome's native messaging.
//
// What the agent may touch:
//   - tabs it opens itself (they go into a "fastuse" tab group, in your own profile, so your logins apply),
//   - tabs you share with it (popup > "Share this tab"),
//   and nothing else, never sites on the blocklist, and nothing at all while it is paused in the popup.

import { readPage } from './reader.js';
import { runSteps, captureCanvasVisual, controlPageRecorder, setGuideOverlay, clearGuideOverlay } from './actions.js';

const HOST = 'com.fastuse.browser';
const VERSION = chrome.runtime.getManifest().version;

let port = null;
let backoff = 1000;
let browserName = 'Chrome';
let lastError = '';
let bridgeState = 'disconnected';
let reconnectAttempts = 0;
let lastConnectedAt = null;

// Sites the agent may not open or control, to keep it away from logins, payments and secrets.
const BLOCKED_HOSTS = [
  'accounts.google.com', 'login.live.com', 'login.microsoftonline.com', 'appleid.apple.com', 'id.apple.com',
  'paypal.com', 'pay.google.com', 'wallet.google.com', 'stripe.com', 'checkout.stripe.com', 'klarna.com',
  '1password.com', 'bitwarden.com', 'lastpass.com', 'dashlane.com', 'pass.proton.me', 'account.proton.me',
  'coinbase.com', 'binance.com', 'kraken.com', 'metamask.io',
];
const BLOCKED_WORDS = /(^|\.)(bank|banking|onlinebanking|ebank)[a-z0-9-]*\./i;

function blockedReason(url) {
  let u;
  try { u = new URL(url); } catch (e) { return 'invalid browser URL'; }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') return 'FastUse browser tabs require an HTTP or HTTPS URL';
  const h = u.hostname.toLowerCase();
  if (BLOCKED_HOSTS.some((b) => h === b || h.endsWith('.' + b)) || BLOCKED_WORDS.test(h)) {
    return h + ' is on the sensitive-site blocklist (logins, payments, banking, passwords): ask the user to do this part';
  }
  return '';
}

// ---- state: what is the agent allowed to use -------------------------------------------------

async function settings() {
  const { paused, unshared } = await chrome.storage.local.get(['paused', 'unshared']);
  return { paused: !!paused, unshared: Array.isArray(unshared) ? unshared : [] };
}

async function sessionGet() {
  const s = await chrome.storage.session.get(['owned', 'last', 'sharedTabs', 'tabScopes']);
  return { owned: Array.isArray(s.owned) ? s.owned : [], last: s.last ?? null,
    shared: s.sharedTabs || {}, scopes: s.tabScopes || {} };
}

let ownershipWrites = Promise.resolve();
const lastTabs = new Map();

function updateOwnership(update) {
  const write = ownershipWrites.then(async () => {
    const ses = await sessionGet();
    const patch = update(ses);
    if (patch && Object.keys(patch).length) await chrome.storage.session.set(patch);
  });
  ownershipWrites = write.catch(() => {});
  return write;
}

async function rememberLastTab(scope, tabId) {
  lastTabs.set(scope, tabId);
  if (scope === 'default') {
    await updateOwnership((ses) => (ses.last === tabId ? null : { last: tabId }));
  }
}

function scopeOf(p) {
  const id = p.session_id ?? 'default';
  if (typeof id !== 'string' || !/^[a-zA-Z0-9_-]{1,64}$/.test(id)) {
    throw new Error('session_id must contain 1 to 64 letters, digits, hyphens, or underscores');
  }
  return id;
}

function originOf(url) {
  try {
    const u = new URL(url);
    return u.protocol === 'http:' || u.protocol === 'https:' ? u.origin : '';
  } catch (e) {
    return '';
  }
}

function allowed(tab, st, ses, scope) {
  if (st.paused || !tab) return false;
  const url = tab.pendingUrl || tab.url || '';
  const origin = originOf(url);
  if (!origin || blockedReason(url) || st.unshared.includes(origin)) return false;
  if (ses.owned.includes(tab.id)) return !scope || (ses.scopes[tab.id] || 'default') === scope;
  return (!scope || scope === 'default') && ses.shared[tab.id] === origin;
}

async function controllable(tab, scope) {
  const [st, ses] = await Promise.all([settings(), sessionGet()]);
  return allowed(tab, st, ses, scope);
}

const MAX_COMPLETED_REQUESTS = 100;
const DEFAULT_GUIDE_TTL_MS = 15000;
const MAX_GUIDE_TTL_MS = 60000;
const jobs = new Map();
const scopeQueues = new Map();
const completedRequests = new Map();
const inFlightRequests = new Map();
const guidedTabs = new Set();
const recentBatchTimes = [];
const recordingState = { active: false, scope: 'default', steps: [] };
let completedLoaded = null;
let completedWrites = Promise.resolve();

function toCompletedMetadata(result) {
  if (!result || typeof result !== 'object') return { failed: true, error: 'unknown result', cachedAt: Date.now() };
  return {
    log: Array.isArray(result.log) ? result.log.slice(-40) : [],
    failed: !!result.failed,
    ambiguous: !!result.ambiguous,
    cancelled: !!result.cancelled,
    error: result.error || null,
    nonRetryable: !!result.nonRetryable,
    visibility: result.visibility || 'unknown',
    timing: result.timing || null,
    cachedAt: Date.now(),
  };
}

function isNonRetryableError(err) {
  const msg = String(err && err.message ? err.message : err).toLowerCase();
  return (
    msg.includes('ambiguous') ||
    msg.includes('stale element reference') ||
    msg.includes('refusing to type into') ||
    msg.includes('sensitive-site blocklist') ||
    msg.includes('separate window or tab') ||
    msg.includes('cannot activate or focus tabs') ||
    msg.includes('not one the agent may use') ||
    msg.includes('invalid browser url') ||
    msg.includes('session_id must contain')
  );
}

async function ensureCompletedLoaded() {
  if (!completedLoaded) {
    completedLoaded = (async () => {
      const stored = await chrome.storage.session.get(['completedRequests']).catch(() => ({}));
      const entries = Array.isArray(stored?.completedRequests) ? stored.completedRequests : [];
      for (const entry of entries.slice(-MAX_COMPLETED_REQUESTS)) {
        if (!Array.isArray(entry) || entry.length !== 2) continue;
        const [k, v] = entry;
        if (typeof k === 'string' && k && v && typeof v === 'object' && !completedRequests.has(k)) {
          completedRequests.set(k, v);
        }
      }
    })();
  }
  await completedLoaded;
}

function persistCompletedRequests() {
  const entries = [...completedRequests.entries()]
    .slice(-MAX_COMPLETED_REQUESTS)
    .map(([k, v]) => [k, toCompletedMetadata(v)]);
  const write = completedWrites.then(() =>
    chrome.storage.session.set({ completedRequests: entries })
  );
  completedWrites = write.catch(() => {});
  return write;
}

function recordCompletedRequest(requestId, result) {
  if (!requestId) return;
  completedRequests.delete(requestId);
  completedRequests.set(requestId, result);
  while (completedRequests.size > MAX_COMPLETED_REQUESTS) {
    const oldest = completedRequests.keys().next().value;
    completedRequests.delete(oldest);
  }
  persistCompletedRequests().catch(() => {});
}

function clampGuideTtl(raw) {
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return DEFAULT_GUIDE_TTL_MS;
  return Math.min(Math.max(Math.round(n), 500), MAX_GUIDE_TTL_MS);
}

async function clearGuideTab(tabId) {
  guidedTabs.delete(tabId);
  await chrome.scripting.executeScript({
    target: { tabId },
    func: clearGuideOverlay,
    args: [],
  }).catch(() => {});
}

async function clearAllGuides(scopeFilter = null) {
  const ids = [...guidedTabs];
  const [st, ses] = await Promise.all([settings(), sessionGet()]);
  let cleared = 0;
  await Promise.allSettled(ids.map(async (id) => {
    const t = await chrome.tabs.get(id).catch(() => null);
    if (!t) {
      guidedTabs.delete(id);
      return;
    }
    if (!allowed(t, st, ses, scopeFilter || undefined)) {
      if (!scopeFilter) guidedTabs.delete(id);
      return;
    }
    await clearGuideTab(id);
    cleared++;
  }));
  return cleared;
}

function serializeScope(scope, fn) {
  const prev = scopeQueues.get(scope) || Promise.resolve();
  const next = prev.then(fn, fn);
  const cleanup = next.finally(() => {
    if (scopeQueues.get(scope) === cleanup) {
      scopeQueues.delete(scope);
    }
  });
  cleanup.catch(() => {});
  scopeQueues.set(scope, cleanup);
  return next;
}

function batchStats() {
  const values = [...recentBatchTimes].sort((a, b) => a - b);
  const at = (fraction) => Math.round(values[Math.ceil(values.length * fraction) - 1]);
  return values.length ? { count: values.length, median: at(0.5), p95: at(0.95) } : null;
}

function emitProgress(msgId, job, progress) {
  if (job) job.progress = progress;
  if (msgId !== null && msgId !== undefined && port) {
    try {
      port.postMessage({ id: msgId, progress });
    } catch (e) { /* port closed */ }
  }
}

async function paintBadge(tab) {
  if (!tab || tab.id === undefined) return;
  const [st, ses] = await Promise.all([settings(), sessionGet()]);
  const text = !allowed(tab, st, ses) ? '' : [...jobs.values()].some((job) => job.tabId === tab.id) ? 'RUN' : 'AI';
  await chrome.action.setBadgeText({ tabId: tab.id, text });
  if (text) await chrome.action.setBadgeBackgroundColor({ tabId: tab.id, color: '#2F6BFF' });
}

async function cancelJob(job) {
  if (!job) return;
  job.controller.abort();
  if (job.tabId === null) return;
  await chrome.scripting.executeScript({
    target: { tabId: job.tabId },
    func: (id) => {
      if (globalThis.__fastuseJob?.id === id) globalThis.__fastuseJob.controller.abort();
      else globalThis.__fastuseCancelled = id;
    },
    args: [job.id],
  }).catch(() => {});
}

chrome.tabs.onUpdated.addListener((id, info, tab) => {
  if (info.url || info.status === 'complete') paintBadge(tab).catch(() => {});
  if (recordingState.active && info.status === 'complete') {
    controllable(tab, recordingState.scope).then((ok) => {
      if (ok) {
        chrome.scripting.executeScript({
          target: { tabId: id }, func: controlPageRecorder, args: ['start'],
        }).catch(() => {});
      }
    }).catch(() => {});
  }
});

chrome.tabs.onActivated.addListener(({ tabId }) => {
  for (const job of jobs.values()) if (job.tabId === tabId) cancelJob(job).catch(() => {});
});

chrome.tabs.onRemoved.addListener(async (id) => {
  guidedTabs.delete(id);
  for (const [scope, tab] of lastTabs) if (tab === id) lastTabs.delete(scope);
  await updateOwnership((ses) => {
    delete ses.scopes[id];
    delete ses.shared[id];
    return { owned: ses.owned.filter((x) => x !== id), last: ses.last === id ? null : ses.last,
      sharedTabs: ses.shared, tabScopes: ses.scopes };
  });
});

// ---- tabs ------------------------------------------------------------------------------------

async function groupTab(tabId, windowId) {
  const groups = await chrome.tabGroups.query({ windowId, title: 'fastuse' }).catch(() => []);
  let gid = groups.length ? groups[0].id : undefined;
  gid = await chrome.tabs.group(gid === undefined ? { tabIds: [tabId] } : { tabIds: [tabId], groupId: gid });
  await chrome.tabGroups.update(gid, { title: 'fastuse', color: 'blue' }).catch(() => {});
}

async function newOwnedTab(url, job) {
  const why = blockedReason(url);
  if (why) throw new Error(why);
  const win = await chrome.windows.getLastFocused({ windowTypes: ['normal'] }).catch(() => null);
  if (!win) throw new Error('open a normal browser window before starting a background tab');
  const tab = await chrome.tabs.create({ url, active: false, windowId: win.id });
  await groupTab(tab.id, tab.windowId).catch(() => {});
  await updateOwnership((ses) => ({
    owned: ses.owned.includes(tab.id) ? ses.owned : [...ses.owned, tab.id],
    tabScopes: { ...ses.scopes, [tab.id]: job.scope },
    last: job.scope === 'default' ? tab.id : ses.last,
  }));
  lastTabs.set(job.scope, tab.id);
  return tab;
}

function waitLoaded(tabId, signal, limit = 15000) {
  return new Promise((resolve, reject) => {
    const finish = (error, tab) => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', abort);
      chrome.tabs.onUpdated.removeListener(updated);
      chrome.tabs.onRemoved.removeListener(removed);
      if (error) reject(error);
      else resolve(tab);
    };
    const abort = () => finish(new Error('browser task cancelled'));
    const updated = (id, info, tab) => {
      if (id === tabId && info.status === 'complete') finish(null, tab);
    };
    const removed = (id) => {
      if (id === tabId) finish(new Error('tab closed while waiting for navigation'));
    };
    const timer = setTimeout(() => finish(new Error('navigation timed out')), limit);
    chrome.tabs.onUpdated.addListener(updated);
    chrome.tabs.onRemoved.addListener(removed);
    signal?.addEventListener('abort', abort, { once: true });
    if (signal?.aborted) return abort();
    chrome.tabs.get(tabId).then((tab) => {
      if (tab.status === 'complete' && !tab.pendingUrl) finish(null, tab);
    }, (error) => finish(error));
  });
}


// Only Windows opts into this stricter protocol. Never publish personal snapshots.
const onWindows = chrome.runtime.getPlatformInfo().then(p => p.os === 'win');
const inventories = new Map();
const revisions = new Map();
chrome.tabs.onUpdated.addListener((id, change) => {
  if (change.status === 'loading' || change.url) revisions.set(id, (revisions.get(id) || 0) + 1);
});
chrome.tabs.onRemoved.addListener(id => revisions.delete(id));
function identity(t) {
  return JSON.stringify([t.id, t.windowId, t.url, t.title, t.index, t.active, revisions.get(t.id)]);
}
function safeCopy(t, st) {
  return !st.paused && !t.incognito && !t.pinned && !t.audible && !t.pendingUrl &&
    t.status === 'complete' && !blockedReason(t.url) && !st.unshared.includes(originOf(t.url));
}
let review;
async function reviewCopies(m, sender) {
  if (sender.url !== chrome.runtime.getURL('popup.html') || sender.id !== chrome.runtime.id ||
      !await onWindows) throw Error('Unavailable');
  const snapshot = review;
  review = null;
  const [tabs, st, ses] = await Promise.all([
    chrome.tabs.query({currentWindow:true}), settings(), sessionGet()
  ]);
  const eligible = tabs.filter(t => safeCopy(t, st) && !ses.owned.includes(t.id));
  const signature = JSON.stringify(eligible.map(identity));
  if (m.type === 'review') {
    review = {signature, token:crypto.randomUUID(), time:Date.now()};
    return {token:review.token, copies:eligible.map(({id,title,url,index,active}) =>
      ({id,title,url,index,active}))};
  }
  const ids = m.ids;
  if (!snapshot || snapshot.token !== m.token || Date.now()-snapshot.time > 60000 ||
      signature !== snapshot.signature || !Array.isArray(ids) || !ids.length ||
      new Set(ids).size !== ids.length || !tabs.some(t=>!ids.includes(t.id) && originOf(t.url)) ||
      !ids.every(id=>eligible.some(t=>t.id===id))) return {error:'Tabs changed. Review again.'};
  return removeVerified(tabs, ids);
}
async function removeVerified(tabs, ids) {
  let timeout;
  try {
    await Promise.race([chrome.tabs.remove(ids), new Promise((_,reject)=>{
      timeout=setTimeout(reject,3000);
    })]);
    const after = await chrome.tabs.query({});
    if (ids.some(id=>after.some(t=>t.id===id)) ||
        tabs.some(t=>!ids.includes(t.id) && !after.some(a=>a.id===t.id && a.windowId===t.windowId)))
      throw Error();
    return {closed:ids.length};
  } catch {
    throw Error('Ambiguous close. Check tabs and any page dialog before giving a new instruction.');
  } finally {clearTimeout(timeout);}
}
function closeTarget(p) {
  const close = (Array.isArray(p.steps) ? p.steps : []).filter(s=>s.tool==='close_tab');
  if (!close.length) return null;
  const id = close[0].tab ?? p.tab;
  if (p.items || p.macro || p.steps.length !== 1 || !Number.isSafeInteger(id) || id<=0 ||
      (p.tab !== undefined && p.tab !== id) || Object.keys(close[0]).some(k=>!['tool','tab'].includes(k)))
    throw Error('Specify one exact owned tab ID from a fresh list. For personal tabs use Review tabs.');
  return id;
}
async function closeOwned(job) {
  const [tabs,st,ses] = await Promise.all([chrome.tabs.query({}), settings(), sessionGet()]);
  const t = tabs.find(t=>t.id===job.closeId);
  const seen = inventories.get(job.scope);
  if (!t || !seen || seen!==job.seen || Date.now()-seen.time>30000 ||
      !ses.owned.includes(t.id) || !allowed(t,st,ses,job.scope) || !safeCopy(t,st) ||
      seen.ids.get(t.id)!==identity(t) || job.controller.signal.aborted)
    throw Error('Tab changed or unavailable. Check owned tabs again or use Review tabs.');
  inventories.delete(job.scope);
  job.sentClose=true;
  job.closeTime=performance.now();
  await removeVerified(tabs.filter(a=>a.windowId===t.windowId),[t.id]);
  return {tab:null,msg:'ok: verified close_tab '+t.id};
}

async function listTabs(p = {}) {
  const [tabs, ses, st] = await Promise.all([chrome.tabs.query({}), sessionGet(), settings()]);
  const scope = scopeOf(p);
  const mine = tabs
    .filter((tab) => allowed(tab, st, ses, scope))
    .sort((a, b) => (a.windowId - b.windowId) || ((a.index ?? 0) - (b.index ?? 0)));
  if (await onWindows && !p.background_context) {
    inventories.set(scope,{time:Date.now(),ids:new Map(mine.filter(t=>ses.owned.includes(t.id)).map(t=>[t.id,identity(t)]))});
    if (inventories.size>128) inventories.delete(inventories.keys().next().value);
  }
  return {
    tabs: mine.map((t) => ({
      id: t.id,
      windowId: t.windowId,
      index: t.index ?? 0,
      title: t.title || '',
      url: t.url || '',
      active: t.active,
      owned: ses.owned.includes(t.id),
    })),
    hidden: tabs.length - mine.length,
  };
}

async function pickTab(id, scope = 'default') {
  if (id !== undefined && id !== null) {
    const t = await chrome.tabs.get(id).catch(() => null);
    if (await onWindows && (!t || !await controllable(t,scope))) throw Error('Tab unavailable in this FastUse session.');
    if (!t) throw new Error('no tab ' + id);
    const why = blockedReason(t.pendingUrl || t.url || '');
    if (why) throw new Error(why);
    if (!await onWindows && !(await controllable(t, scope))) throw new Error('tab ' + id + ' is not one the agent may use: open pages with browser_act (navigate), or ask the user to share that tab in the fastuse popup');
    return t;
  }
  const t = await currentTab(scope);
  if (!t) {
    const st = await settings();
    throw new Error(st.paused ? 'the agent is paused in the fastuse popup' : 'no tab yet: use browser_act with a navigate step to open a page (it opens in the "fastuse" tab group)');
  }
  return t;
}

async function currentTab(scope) {
  const ses = await sessionGet();
  const last = lastTabs.get(scope) ?? (scope === 'default' ? ses.last : null);
  if (last !== null) {
    const t = await chrome.tabs.get(last).catch(() => null);
    if (t && (await controllable(t, scope))) return t;
  }
  const [all, st] = await Promise.all([chrome.tabs.query({}), settings()]);
  for (const t of all) if (allowed(t, st, ses, scope)) return t;
  return null;
}

// ---- reading and acting ----------------------------------------------------------------------

async function read(tab, p) {
  tab = await pickTab(tab.id, scopeOf(p));
  let res;
  try {
    res = await chrome.scripting.executeScript({ target: { tabId: tab.id }, func: readPage, args: [{ max: p.max, text: p.text, query: p.query || '', expectedOrigin: originOf(tab.pendingUrl || tab.url), snap: p.snap_next || p.snap || '' }] });
  } catch (e) {
    throw new Error('cannot read tab ' + tab.id + ': ' + (e && e.message ? e.message : e));
  }
  const r = res && res[0] && res[0].result;
  if (!r) throw new Error('the page returned nothing (it may still be loading)');
  await rememberLastTab(scopeOf(p), tab.id);
  const t = await chrome.tabs.get(tab.id).catch(() => tab);
  return { tab: { id: t.id, title: t.title || '', url: t.url || '', active: !!t.active }, page: r };
}

async function pageState(p) {
  if (await onWindows && p.tab == null && !await currentTab(scopeOf(p))) {
    const tabs = await listTabs(p);
    if (!tabs.tabs.length) return {tabs,tab:{},page:{text:'No controllable tabs. For personal copies use Review tabs in FastUse. Never close by index, focus or keyboard.'}};
  }
  const st = await read(await pickTab(p.tab, scopeOf(p)), p);
  st.tabs = await listTabs(p);
  return st;
}

const TAB_TOOLS = new Set(['navigate', 'new_tab', 'close_tab', 'back', 'forward', 'reload', 'switch_tab']);

async function tabStep(s, tab, job) {
  const t = s.tool;
  if (s.focus || s.active) {
    throw new Error('browser tasks cannot activate or focus tabs');
  }
  if (t === 'new_tab') {
    if (!s.url) throw new Error('new_tab needs url');
    const n = await newOwnedTab(normalizeUrl(s.url), job);
    job.tabId = n.id;
    await paintBadge(n).catch(() => {});
    const done = await waitLoaded(n.id, job.controller.signal);
    return { tab: done || n, msg: 'ok: new_tab ' + (done ? done.url : s.url) };
  }
  if (t === 'navigate') {
    if (!s.url) throw new Error('navigate needs url');
    const url = normalizeUrl(s.url);
    const why = blockedReason(url);
    if (why) throw new Error(why);
    if (!tab) return tabStep({ ...s, tool: 'new_tab' }, null, job);
    const ses = await sessionGet();
    if (!ses.owned.includes(tab.id)) return tabStep({ ...s, tool: 'new_tab' }, null, job);
    await chrome.tabs.update(tab.id, { url });
    const done = await waitLoaded(tab.id, job.controller.signal);
    return { tab: done || tab, msg: 'ok: navigate ' + url };
  }
  if (!tab) throw new Error(t + ' needs a tab: start with navigate or new_tab');
  if (['back', 'forward', 'reload'].includes(t) && !(await sessionGet()).owned.includes(tab.id)) {
    throw new Error(t + ' requires a FastUse-owned tab');
  }
  if (t === 'back') await chrome.tabs.goBack(tab.id);
  else if (t === 'forward') await chrome.tabs.goForward(tab.id);
  else if (t === 'reload') await chrome.tabs.reload(tab.id);
  else if (t === 'switch_tab') {
    let targetTab = null;
    if (s.tab !== undefined && s.tab !== null && String(s.tab).trim() !== '') {
      targetTab = await chrome.tabs.get(Number(s.tab)).catch(() => null);
      if (!targetTab || !(await controllable(targetTab, job.scope))) {
        throw new Error('tab ' + s.tab + ' is not one the agent may use');
      }
    } else {
      // Ordered window-aware tab selection (`tab_index: 0` = first tab, `-1` = last tab, `relative`, `title`, `window_id`).
      const [allTabs, ses, st] = await Promise.all([chrome.tabs.query({}), sessionGet(), settings()]);
      let pool = allTabs.filter((cand) => allowed(cand, st, ses, job.scope));
      const targetWinId = s.window_id !== undefined && s.window_id !== null
        ? Number(s.window_id)
        : (tab?.windowId ?? null);
      if (targetWinId !== null && pool.some((cand) => cand.windowId === targetWinId)) {
        pool = pool.filter((cand) => cand.windowId === targetWinId);
      }
      pool.sort((a, b) => (a.windowId - b.windowId) || ((a.index ?? 0) - (b.index ?? 0)));
      if (!pool.length) {
        throw new Error('no controllable browser tabs available in scope ' + job.scope);
      }
      if (typeof s.title === 'string' && s.title.trim()) {
        const needle = s.title.trim().toLowerCase();
        targetTab = pool.find((c) => (c.title || '').toLowerCase().includes(needle) || (c.url || '').toLowerCase().includes(needle)) || null;
        if (!targetTab) throw new Error('no controllable tab matches "' + s.title + '"');
      } else if (s.tab_index !== undefined && s.tab_index !== null) {
        const idx = Number(s.tab_index);
        const resolvedIdx = idx < 0 ? pool.length + idx : idx;
        if (resolvedIdx < 0 || resolvedIdx >= pool.length) {
          throw new Error('tab_index ' + idx + ' out of range (controllable tabs in window: ' + pool.length + ')');
        }
        targetTab = pool[resolvedIdx];
      } else if (typeof s.relative === 'string') {
        const rel = s.relative.trim().toLowerCase();
        const curPos = tab ? pool.findIndex((c) => c.id === tab.id) : 0;
        if (rel === 'first') targetTab = pool[0];
        else if (rel === 'last') targetTab = pool[pool.length - 1];
        else if (rel === 'next') targetTab = pool[(Math.max(0, curPos) + 1) % pool.length];
        else if (rel === 'previous' || rel === 'prev') targetTab = pool[(Math.max(0, curPos) - 1 + pool.length) % pool.length];
      }
      if (!targetTab) throw new Error('switch_tab requires tab, tab_index, relative, or title');
    }
    const verified = await chrome.tabs.get(targetTab.id).catch(() => null);
    if (!verified || !(await controllable(verified, job.scope))) {
      throw new Error('post-switch verification failed for tab ' + targetTab.id);
    }
    return {
      tab: verified,
      msg: `ok: switch_tab ${verified.id} (window=${verified.windowId} index=${verified.index ?? 0} title="${(verified.title || '').slice(0, 48)}")`,
    };
  } else if (t === 'close_tab') {
    if (await onWindows) return closeOwned(job);
    const ses = await sessionGet();
    if (!ses.owned.includes(tab.id)) throw new Error('only tabs the agent opened can be closed by it');
    await chrome.tabs.remove(tab.id);
    return { tab: null, msg: 'ok: close_tab ' + tab.id };
  }
  const done = await waitLoaded(tab.id, job.controller.signal);
  return { tab: done || tab, msg: 'ok: ' + t };
}

function normalizeUrl(u) {
  u = String(u).trim();
  return /^[a-z][a-z0-9+.-]*:/i.test(u) ? u : 'https://' + u;
}

async function actRun(p, msgId = null) {
  const scope = scopeOf(p);
  const windows = await onWindows;
  const closeId = windows ? closeTarget(p) : null;
  const expires = performance.now() + (Number.isFinite(p.deadline_ms) ? Math.min(120000,Math.max(100,p.deadline_ms)) : 30000);
  const seen = inventories.get(scope);
  if (closeId) p = {...p,tab:closeId};
  if (p.focus) throw new Error('browser tasks cannot activate or focus tabs');
  if ((await settings()).paused) throw new Error('the agent is paused in the FastUse popup');

  const requestId = typeof p.request_id === 'string' && p.request_id ? p.request_id : null;
  if (requestId) {
    await ensureCompletedLoaded();
    if (completedRequests.has(requestId)) {
      const cached = completedRequests.get(requestId);
      if (cached?.nonRetryable && cached?.error) {
        throw new Error(cached.error);
      }
      return { ...cached, deduplicated: true };
    }
    if (inFlightRequests.has(requestId)) {
      throw new Error('ambiguous: request_id ' + requestId + ' is already in flight; refusing duplicate execution');
    }
  }

  return serializeScope(scope, async () => {
    if ((await settings()).paused) throw new Error('the agent is paused in the FastUse popup');
    if (requestId) {
      await ensureCompletedLoaded();
      if (completedRequests.has(requestId)) {
        const cached = completedRequests.get(requestId);
        if (cached?.nonRetryable && cached?.error) {
          throw new Error(cached.error);
        }
        return { ...cached, deduplicated: true };
      }
    }
    if (windows && performance.now() >= expires) throw Error('Browser job expired in queue');
    const job = { closeId, seen, id: crypto.randomUUID(), requestId, scope, tabId: null, controller: new AbortController(), progress: null };
    const timer = windows ? setTimeout(()=>cancelJob(job),expires-performance.now()) : null;
    jobs.set(scope, job);
    if (requestId) inFlightRequests.set(requestId, job);
    const started = performance.now();
    try {
      if (closeId && (!seen?.ids.has(closeId) || seen!==inventories.get(scope)))
        throw Error('Select one fresh owned tab ID or use Review tabs in FastUse.');
      const result = await executeBatch(p, job, msgId);
      if (!result.failed) {
        recentBatchTimes.push(performance.now() - started);
        if (recentBatchTimes.length > 50) recentBatchTimes.shift();
      }
      recordCompletedRequest(requestId, result);
      return result;
    } catch (err) {
      if (requestId && (job.sentClose || isNonRetryableError(err))) {
        const msg = String(err && err.message ? err.message : err);
        recordCompletedRequest(requestId, {
          failed: true,
          nonRetryable: true,
          ambiguous: msg.toLowerCase().includes('ambiguous'),
          error: msg,
          log: ['FAILED: ' + msg],
        });
      }
      throw err;
    } finally {
      clearTimeout(timer);
      jobs.delete(scope);
      if (requestId) inFlightRequests.delete(requestId);
      if (job.tabId !== null) {
        const tab = await chrome.tabs.get(job.tabId).catch(() => null);
        await paintBadge(tab).catch(() => {});
      }
    }
  });
}

async function executeBatch(p, job, msgId) {
  const started = performance.now();
  let firstDispatchMs;
  let firstInjectedMs = null;
  let visibility = 'unknown';
  let ambiguous = false;
  const extracted = {};
  const stepReports = [];
  const signal = job.controller.signal;
  let markedTab = null;
  async function mark(tab) {
    job.tabId = tab?.id ?? null;
    if (markedTab?.id === tab?.id) return;
    if (markedTab) await paintBadge(markedTab).catch(() => {});
    markedTab = tab;
    if (tab) await paintBadge(tab).catch(() => {});
  }
  const steps = Array.isArray(p.steps) ? p.steps : [];
  if (!steps.length) throw new Error('steps is empty');
  let tab = p.tab !== undefined && p.tab !== null ? await pickTab(p.tab, job.scope) : await currentTab(job.scope);
  const log = [];
  let failed = false;
  await mark(tab);
  let i = 0;
  while (i < steps.length && !failed) {
    if (signal.aborted) throw new Error('browser task cancelled');
    const s = steps[i];
    if (TAB_TOOLS.has(s.tool)) {
      emitProgress(msgId, job, { step: i + 1, total: steps.length, tool: s.tool, phase: 'acting', detail: s.url || String(s.tab || '') });
      try {
        if (tab) tab = await pickTab(tab.id, scopeOf(p));
        firstDispatchMs ??= performance.now() - started;
        if (!job.closeId && firstInjectedMs === null) firstInjectedMs = firstDispatchMs;
        if (signal.aborted) throw Error('Browser task cancelled');
        const r = await tabStep(s, tab, job);
        if (job.sentClose) firstInjectedMs = job.closeTime - started;
        tab = r.tab;
        await mark(tab);
        if (tab) {
          await rememberLastTab(job.scope, tab.id);
          visibility = tab.active ? 'visible' : 'hidden';
        }
        log.push(i + 1 + '. ' + r.msg);
        stepReports.push({ index: i, tool: s.tool, dispatched: true, ambiguous: false, ok: true });
      } catch (e) {
        log.push(i + 1 + '. FAILED ' + s.tool + ': ' + (e && e.message ? e.message : e));
        if (job.sentClose) { ambiguous = true; firstInjectedMs = job.closeTime - started; }
        stepReports.push({ index: i, tool: s.tool, dispatched: !!job.sentClose, ambiguous: !!job.sentClose, ok: false, error: e?.message || String(e) });
        failed = true;
      }
      i++;
      continue;
    }
    let j = i;
    while (j < steps.length && !TAB_TOOLS.has(steps[j].tool)) {
      if (steps[j].focus || steps[j].active) {
        throw new Error('browser tasks cannot activate or focus tabs');
      }
      j++;
    }
    if (!tab) {
      log.push(i + 1 + '. FAILED ' + s.tool + ': there is no page yet: start with a navigate step');
      failed = true;
      break;
    }
    const why = blockedReason(tab.pendingUrl || tab.url || '');
    if (why || !(await controllable(tab, job.scope))) {
      log.push(i + 1 + '. FAILED ' + s.tool + ': ' + (why || 'the agent may not use this tab'));
      failed = true;
      break;
    }
    emitProgress(msgId, job, { step: i + 1, total: steps.length, tool: s.tool, phase: 'acting', detail: s.target || s.selector || '' });
    let out;
    const beforeUrl = tab.pendingUrl || tab.url || '';
    try {
      tab = await pickTab(tab.id, job.scope);
      if (signal.aborted) throw new Error('browser task cancelled');
      firstDispatchMs ??= performance.now() - started;
      const res = await chrome.scripting.executeScript({
        target: { tabId: tab.id }, func: runSteps,
        args: [steps.slice(i, j), job.id, originOf(tab.pendingUrl || tab.url), p.annotations === true],
      });
      out = res?.[0]?.result;
      if (!out) {
        const live = await chrome.tabs.get(tab.id).catch(() => null);
        const navigated = live && (live.status === 'loading' || !!live.pendingUrl || (live.url && live.url !== beforeUrl));
        if (navigated) {
          const settled = await waitLoaded(tab.id, signal);
          tab = settled || live;
          visibility = tab.active ? 'visible' : 'hidden';
          if (j - i === 1 || steps[i + 1]?.tool === 'wait') {
            log.push(`${i + 1}. ok: ${steps[i].tool} (navigated to ${tab.url || ''})`);
            stepReports.push({ index: i, tool: steps[i].tool, dispatched: true, ambiguous: false, ok: true });
            i = i + 1;
            continue;
          }
          out = {
            log: [`AMBIGUOUS ${steps[i].tool}: page navigated mid-batch; refusing replay`],
            failed: true,
            ambiguous: true,
          };
        } else {
          throw new Error('the page did not answer');
        }
      }
    } catch (e) {
      const msg = e?.message || String(e);
      const live = await chrome.tabs.get(tab.id).catch(() => null);
      const navigated = live && (live.status === 'loading' || !!live.pendingUrl || (live.url && live.url !== beforeUrl));
      if (navigated && (msg.includes('frame was removed') || msg.includes('cannot read') || msg.includes('back/forward cache'))) {
        const settled = await waitLoaded(tab.id, signal);
        tab = settled || live;
        visibility = tab.active ? 'visible' : 'hidden';
        if (j - i === 1 || steps[i + 1]?.tool === 'wait') {
          log.push(`${i + 1}. ok: ${steps[i].tool} (navigated to ${tab.url || ''})`);
          stepReports.push({ index: i, tool: steps[i].tool, dispatched: true, ambiguous: false, ok: true });
          i = i + 1;
          continue;
        }
        out = { log: [`AMBIGUOUS ${steps[i].tool}: page navigated mid-batch; refusing replay`], failed: true, ambiguous: true };
      } else {
        out = { log: ['FAILED ' + steps[i].tool + ': ' + msg], failed: true, ambiguous: false };
      }
    }
    if (out.timing?.first_injected_ms !== null && out.timing?.first_injected_ms !== undefined && firstInjectedMs === null) {
      firstInjectedMs = (firstDispatchMs || 0) + out.timing.first_injected_ms;
    }
    if (out.visibility) visibility = out.visibility;
    if (out.ambiguous) ambiguous = true;
    if (out.extracted) Object.assign(extracted, out.extracted);
    if (Array.isArray(out.stepReports)) {
      for (const rep of out.stepReports) {
        stepReports.push({ ...rep, index: i + (rep.index || 0) });
      }
    }
    out.log.forEach((line, k) => log.push(i + k + 1 + '. ' + line));
    failed = out.failed;
    if (out.cancelled && out.ambiguous) {
      return {
        log,
        failed: true,
        ambiguous: true,
        cancelled: true,
        extracted,
        stepReports,
        visibility,
        timing: { first_dispatch_ms: firstDispatchMs ?? null, first_injected_ms: firstInjectedMs },
      };
    }
    i = j;
    if (!failed && tab && p.observe !== false) {
      emitProgress(msgId, job, { step: j, total: steps.length, tool: steps[j - 1].tool, phase: 'observing', detail: '' });
      tab = await waitLoaded(tab.id, signal);
    }
  }
  if (signal.aborted) throw new Error('browser task cancelled');
  emitProgress(msgId, job, { step: steps.length, total: steps.length, tool: steps[steps.length - 1]?.tool || '', phase: failed ? 'failed' : 'done', detail: '' });
  const result = {
    log,
    failed,
    ambiguous,
    extracted,
    stepReports,
    visibility,
    timing: {
      first_dispatch_ms: firstDispatchMs ?? null,
      first_injected_ms: firstInjectedMs,
      total_ms: Math.round((performance.now() - started) * 100) / 100,
    },
  };
  if (p.observe !== false && tab) {
    const live = await chrome.tabs.get(tab.id).catch(() => null);
    if (live) {
      try {
        const why = blockedReason(live.pendingUrl || live.url || '');
        if (why) result.note = 'the page moved to a blocked site: ' + why;
        else {
          result.state = await read(live, { ...p, snap: p.snap_next });
          if (result.state?.page?.visibility) result.visibility = result.state.page.visibility;
        }
      } catch (e) {
        result.note = String(e && e.message ? e.message : e);
      }
    }
  }
  if (p.observe !== false) result.tabs = await listTabs(p);
  if (failed && job.closeId) inventories.delete(job.scope);
  return result;
}

async function actCancel(p = {}) {
  let count = 0;
  const targetReq = p.request_id || null;
  const targetScope = p.session_id || null;
  for (const job of jobs.values()) {
    if ((targetReq && job.requestId === targetReq) || (targetScope && job.scope === targetScope) || (p.all === true)) {
      await cancelJob(job);
      count++;
    }
  }
  return { cancelled: count };
}

async function guideSet(p = {}) {
  const scope = scopeOf(p);
  const tab = await pickTab(p.tab, scope);
  const [st, ses] = await Promise.all([settings(), sessionGet()]);
  if (!allowed(tab, st, ses, scope)) {
    throw new Error('tab ' + tab.id + ' is not allowed for guide overlay');
  }
  const cues = Array.isArray(p.cues) ? p.cues.slice(0, 24) : [];
  const ttlMs = clampGuideTtl(p.ttl_ms);
  const res = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: setGuideOverlay,
    args: [cues, ttlMs, originOf(tab.pendingUrl || tab.url || '')],
  });
  const out = res?.[0]?.result || {};
  if (cues.length) guidedTabs.add(tab.id);
  else guidedTabs.delete(tab.id);
  return { tabId: tab.id, count: out.count ?? cues.length, ttl_ms: ttlMs, ok: out.ok !== false };
}

async function guideClear(p = {}) {
  if (p.all === true || (p.tab === undefined && p.session_id === undefined)) {
    const cleared = await clearAllGuides();
    return { cleared };
  }
  const scope = scopeOf(p);
  if (p.tab !== undefined && p.tab !== null) {
    const tab = await pickTab(p.tab, scope);
    const [st, ses] = await Promise.all([settings(), sessionGet()]);
    if (!allowed(tab, st, ses, scope)) {
      throw new Error('tab ' + tab.id + ' is not allowed for guide overlay');
    }
    await clearGuideTab(tab.id);
    return { cleared: 1, tabId: tab.id };
  }
  const cleared = await clearAllGuides(scope);
  return { cleared };
}

async function captureScopedVisual(p = {}) {
  const scope = scopeOf(p);
  const tab = await pickTab(p.tab, scope);
  const res = await chrome.scripting.executeScript({
    target: { tabId: tab.id },
    func: captureCanvasVisual,
    args: [p.selector || null, p.quality ? Number(p.quality) / 100 : 0.65],
  });
  const out = res?.[0]?.result;
  if (out && out.dataUrl) {
    return { dataUrl: out.dataUrl, w: out.w, h: out.h, tabId: tab.id, scoped: 'canvas' };
  }
  if (tab.active && p.allow_visible_capture === true) {
    const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, {
      format: 'jpeg',
      quality: Math.min(Math.max(Number(p.quality) || 60, 20), 95),
    });
    return { dataUrl, w: tab.width || 0, h: tab.height || 0, tabId: tab.id, scoped: 'active_owned_tab' };
  }
  throw new Error(out?.error || 'scoped visual capture unavailable for inactive non-canvas tab');
}

async function controlRecording(p = {}) {
  const action = p.action || 'status';
  const scope = scopeOf(p);
  if (action === 'start') {
    recordingState.active = true;
    recordingState.scope = scope;
    recordingState.steps = [];
    const tabs = await listTabs({ session_id: scope });
    for (const t of tabs.tabs) {
      await chrome.scripting.executeScript({
        target: { tabId: t.id }, func: controlPageRecorder, args: ['start'],
      }).catch(() => {});
    }
    return { active: true, count: 0 };
  }
  if (action === 'stop' || action === 'collect') {
    const tabs = await listTabs({ session_id: recordingState.scope });
    for (const t of tabs.tabs) {
      const res = await chrome.scripting.executeScript({
        target: { tabId: t.id }, func: controlPageRecorder, args: [action === 'stop' ? 'stop' : 'collect'],
      }).catch(() => null);
      const got = res?.[0]?.result?.steps;
      if (Array.isArray(got)) recordingState.steps.push(...got);
    }
    const out = [...recordingState.steps];
    if (action === 'stop') {
      recordingState.active = false;
      recordingState.steps = [];
    }
    return { active: recordingState.active, steps: out };
  }
  return { active: recordingState.active, count: recordingState.steps.length };
}

const METHODS = {
  ping: async () => ({ pong: true }),
  'bridge.status': async () => ({
    state: bridgeState,
    connected: !!port,
    reconnectAttempts,
    lastConnectedAt,
    lastError,
  }),
  'ext.reload': async () => {
    setTimeout(() => {
      try { chrome.runtime.reload(); } catch (e) { /* ignore */ }
    }, 60);
    return { reloaded: true };
  },
  'tabs.list': listTabs,
  'page.state': pageState,
  'page.stateScoped': pageState,
  'page.captureScoped': captureScopedVisual,
  'act.run': actRun,
  'act.runScoped': actRun,
  // Dedicated method: older extensions fail closed instead of ignoring step.tab.
  'act.closeOwned': async (p,id) => {
    if (!await onWindows || !closeTarget(p)) throw Error('Expected one owned Windows tab ID');
    return actRun(p,id);
  },
  'act.cancel': actCancel,
  'guide.set': guideSet,
  'guide.clear': guideClear,
  'record.control': controlRecording,
};

async function onMessage(msg) {
  if (!msg || typeof msg.id !== 'number') return;
  try {
    const fn = METHODS[msg.method];
    if (!fn) throw new Error('unknown method ' + msg.method);
    const result = await fn(msg.params || {}, msg.id);
    port && port.postMessage({ id: msg.id, result: { ...result, browser: { name: browserName, extension: VERSION } } });
  } catch (e) {
    port && port.postMessage({ id: msg.id, error: String(e && e.message ? e.message : e) });
  }
}

// ---- popup -----------------------------------------------------------------------------------

chrome.runtime.onMessage.addListener((m, sender, reply) => {
  (async () => {
    if (m.type === 'review' || m.type === 'confirm-review') return reply(await reviewCopies(m,sender));
    const st = await settings();
    const ses = await sessionGet();
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    const tabUrl = tab?.pendingUrl || tab?.url || '';
    const origin = originOf(tabUrl);
    const shareable = Boolean(origin && !blockedReason(tabUrl) && !st.unshared.includes(origin)
      && !ses.owned.includes(tab.id));
    if (m.type === 'toggle-pause') {
      if (!st.paused) {
        await clearAllGuides();
        await Promise.all([...jobs.values()].map(cancelJob));
      }
      await chrome.storage.local.set({ paused: !st.paused });
    }
    if (m.type === 'toggle-share' && shareable) {
      if (ses.shared[tab.id] === origin) {
        await clearGuideTab(tab.id);
        delete ses.shared[tab.id];
        await Promise.all([...jobs.values()].filter((job) => job.tabId === tab.id).map(cancelJob));
      } else {
        ses.shared[tab.id] = origin;
      }
      await updateOwnership((latest) => {
        if (ses.shared[tab.id]) latest.shared[tab.id] = origin;
        else delete latest.shared[tab.id];
        return { sharedTabs: latest.shared };
      });
    }
    const now = await settings();
    if (m.type === 'toggle-pause') {
      const tabs = await chrome.tabs.query({});
      await Promise.allSettled(tabs.map(paintBadge));
    } else {
      await paintBadge(tab);
    }
    const activeJob = [...jobs.values()].find((j) => j.progress) || null;
    reply({
      paused: now.paused,
      shareable,
      shared: shareable && ses.shared[tab.id] === origin,
      owned: ses.owned.length,
      working: jobs.size,
      progress: activeJob ? activeJob.progress : null,
      timing: batchStats(),
      connected: !!port,
      bridgeState,
      reconnectAttempts,
      error: lastError,
      browser: browserName,
      version: VERSION,
    });
  })().catch((error) => reply({ error: String(error), connected: !!port, bridgeState }));
  return true;
});

// ---- connection to the native host -----------------------------------------------------------

async function detectBrowser() {
  try {
    if (navigator.brave && (await navigator.brave.isBrave())) return 'Brave';
  } catch (e) { /* not Brave */ }
  const brands = (navigator.userAgentData && navigator.userAgentData.brands) || [];
  if (brands.some((b) => /Edge/.test(b.brand))) return 'Edge';
  if (brands.some((b) => /Opera/.test(b.brand))) return 'Opera';
  if (brands.some((b) => /Vivaldi/.test(b.brand))) return 'Vivaldi';
  return 'Chrome';
}

let pingTimer = null;

function connect() {
  if (port) return;
  bridgeState = reconnectAttempts > 0 ? 'reconnecting' : 'connecting';
  try {
    port = chrome.runtime.connectNative(HOST);
  } catch (e) {
    lastError = String(e);
    bridgeState = 'disconnected';
    reconnectAttempts++;
    schedule();
    return;
  }
  port.onMessage.addListener(onMessage);
  port.onDisconnect.addListener(() => {
    for (const job of jobs.values()) cancelJob(job).catch(() => {});
    clearAllGuides().catch(() => {});
    lastError = (chrome.runtime.lastError && chrome.runtime.lastError.message) || 'disconnected';
    port = null;
    bridgeState = 'reconnecting';
    reconnectAttempts++;
    clearInterval(pingTimer);
    schedule();
  });
  detectBrowser().then((name) => {
    browserName = name;
    if (port) {
      port.postMessage({ event: 'hello', browser: name, extension: VERSION, id: chrome.runtime.id });
      backoff = 1000;
      reconnectAttempts = 0;
      lastConnectedAt = Date.now();
      bridgeState = 'connected';
      lastError = '';
    }
  });
  // traffic on the port also counts as activity, so the worker is not put to sleep while connected
  clearInterval(pingTimer);
  pingTimer = setInterval(() => port && port.postMessage({ event: 'ping' }), 20000);
}

function schedule() {
  setTimeout(connect, backoff);
  backoff = Math.min(backoff * 2, 15000);
}

// the worker can be stopped by the browser; these wake it up again and reconnect
chrome.alarms.create('fastuse-reconnect', { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener(() => connect());
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);

connect();
