// Runs a batch of page steps inside the page. Injected with chrome.scripting.executeScript({func: runSteps}),
// so each exported function must be completely self-contained. Resolves targets against snapshot refs
// (globalThis.__fastuse) or live DOM, supports stable selector fallbacks, scoped target annotations with
// automatic cleanup, post-step verification, and ambiguous-result protection.

export async function runSteps(steps, jobId, expectedOrigin, annotations) {
  const tStart = performance.now();
  if (expectedOrigin && location.origin !== expectedOrigin) throw new Error('tab navigated before execution');
  const controller = new AbortController();
  if (jobId && globalThis.__fastuseCancelled === jobId) controller.abort();
  globalThis.__fastuseJob = { id: jobId, controller };
  const signal = controller.signal;
  globalThis.__fastuseActionsRunning = true;

  function checkCancelled() {
    if (signal.aborted) throw new Error('browser task cancelled');
  }

  function cleanupOverlay() {
    try {
      const ui = globalThis.__fastuseOverlay;
      if (ui?.timer) clearTimeout(ui.timer);
      if (ui?.host?.isConnected) ui.host.remove();
      document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
      globalThis.__fastuseOverlay = null;
    } catch (e) { /* ignore */ }
  }

  window.addEventListener('pagehide', cleanupOverlay, { once: true });

  function waitUntil(check, limit) {
    checkCancelled();
    const ready = check();
    if (ready || limit <= 0) return Promise.resolve(ready);
    return new Promise((resolve, reject) => {
      const finish = (value, error) => {
        observer.disconnect();
        clearTimeout(timer);
        signal.removeEventListener('abort', abort);
        document.removeEventListener('focusin', checkAgain, true);
        if (error) reject(error);
        else resolve(value);
      };
      const abort = () => finish(null, new Error('browser task cancelled'));
      const roots = new Set();
      const observeRoots = () => {
        for (const root of collectInteractiveRoots()) {
          if (roots.has(root)) continue;
          roots.add(root);
          observer.observe(root, { childList: true, subtree: true, attributes: true, characterData: true });
        }
      };
      const checkAgain = () => {
        try {
          const value = check();
          if (!value) observeRoots();
          if (value) finish(value);
        } catch (error) {
          finish(null, error);
        }
      };
      const observer = new MutationObserver(checkAgain);
      const timer = setTimeout(() => {
        try { finish(check()); } catch (error) { finish(null, error); }
      }, limit);
      document.addEventListener('focusin', checkAgain, true);
      signal.addEventListener('abort', abort, { once: true });
      observeRoots();
    });
  }

  const S = globalThis.__fastuse;
  const log = [];
  const stepReports = [];
  const extracted = {};
  let firstInjectedMs = null;
  const lc = (s) => (s || '').toLowerCase();
  const cut = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);

  function markInjected() {
    if (firstInjectedMs === null) {
      firstInjectedMs = Math.round((performance.now() - tStart) * 100) / 100;
    }
  }

  function ensureOverlay() {
    let ui = globalThis.__fastuseOverlay;
    if (!ui || !ui.host || !ui.host.isConnected) {
      const host = document.createElement('div');
      host.setAttribute('data-fastuse-overlay', '1');
      host.setAttribute('aria-hidden', 'true');
      host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;overflow:hidden;';
      const root = host.attachShadow({ mode: 'closed' });
      root.innerHTML = `
        <style>
          .frame { position:fixed; inset:0; pointer-events:none; box-shadow:inset 0 0 28px rgba(47,107,255,0.42), inset 0 0 2px rgba(47,107,255,0.85); transition:opacity .2s ease; opacity:0; }
          .pill { position:fixed; top:10px; left:50%; transform:translateX(-50%); background:rgba(29,66,158,0.92); border:1px solid rgba(151,181,255,0.65); color:#fff; font:600 12px/28px system-ui,-apple-system,sans-serif; padding:0 16px; border-radius:999px; box-shadow:0 4px 14px rgba(0,0,0,0.22); white-space:nowrap; }
          .box { position:fixed; pointer-events:none; border:2px solid #2F6BFF; background:rgba(47,107,255,0.10); border-radius:6px; box-shadow:0 0 0 2px rgba(255,255,255,0.7); opacity:0; transition:all .12s ease; }
          .tag { position:fixed; pointer-events:none; background:#1D429E; color:#fff; font:600 11px/18px system-ui,-apple-system,sans-serif; padding:0 7px; border-radius:4px; opacity:0; white-space:nowrap; }
          .cur { position:fixed; left:0; top:0; width:28px; height:28px; pointer-events:none; opacity:0; transition:transform .14s cubic-bezier(.22,1,.36,1), opacity .2s ease; filter:drop-shadow(0 2px 5px rgba(47,107,255,0.55)); }
          .ring { position:fixed; left:0; top:0; width:26px; height:26px; margin:-13px 0 0 -13px; border:2px solid #2F6BFF; border-radius:50%; opacity:0; pointer-events:none; }
          .ring.pop { animation:fu-pop .28s ease-out; }
          @keyframes fu-pop { 0% { transform:translate(var(--x),var(--y)) scale(.35); opacity:.85; } 100% { transform:translate(var(--x),var(--y)) scale(1.45); opacity:0; } }
        </style>
        <div class="frame"><div class="pill">FastUse scoped tab execution</div></div>
        <div class="box"></div>
        <div class="tag"></div>
        <div class="ring"></div>
        <svg class="cur" viewBox="0 0 24 24"><path d="M2 2 L2 19 L6.2 14.8 L9.3 21.5 L12.2 20.2 L9.2 13.5 L15 13.5 Z" fill="#2F6BFF" stroke="#fff" stroke-width="1.6" stroke-linejoin="round"/></svg>
      `;
      (document.documentElement || document.body).appendChild(host);
      ui = globalThis.__fastuseOverlay = {
        host,
        frame: root.querySelector('.frame'),
        box: root.querySelector('.box'),
        tag: root.querySelector('.tag'),
        cur: root.querySelector('.cur'),
        ring: root.querySelector('.ring'),
        timer: null,
      };
    }
    return ui;
  }

  function showAnnotation(el, stepLabel, isClick, stepAnnotate) {
    if (!(annotations || stepAnnotate)) return;
    try {
      const ui = ensureOverlay();
      if (el && el.getBoundingClientRect) {
        const b = el.getBoundingClientRect();
        const pad = 3;
        ui.box.style.left = `${Math.round(b.left - pad)}px`;
        ui.box.style.top = `${Math.round(b.top - pad)}px`;
        ui.box.style.width = `${Math.max(8, Math.round(b.width + pad * 2))}px`;
        ui.box.style.height = `${Math.max(8, Math.round(b.height + pad * 2))}px`;
        ui.box.style.opacity = '1';
        ui.tag.textContent = stepLabel || 'fastuse';
        ui.tag.style.left = `${Math.max(4, Math.round(b.left))}px`;
        ui.tag.style.top = `${Math.max(4, Math.round(b.top - 22))}px`;
        ui.tag.style.opacity = '1';
        const cx = b.left + b.width / 2;
        const cy = b.top + b.height / 2;
        if (!document.hidden) {
          ui.frame.style.opacity = '1';
          ui.cur.style.opacity = '1';
          ui.cur.style.transform = `translate(${Math.round(cx - 2)}px, ${Math.round(cy - 2)}px)`;
          if (isClick) {
            ui.ring.style.setProperty('--x', `${Math.round(cx)}px`);
            ui.ring.style.setProperty('--y', `${Math.round(cy)}px`);
            ui.ring.classList.remove('pop');
            void ui.ring.offsetWidth;
            ui.ring.classList.add('pop');
          }
        }
      }
    } catch (e) { /* cosmetic */ }
  }

  const vw = () => window.innerWidth || 1280;
  const vh = () => window.innerHeight || 800;
  const inViewport = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && r.bottom >= -10 && r.top <= vh() + 10 && r.right >= 0 && r.left <= vw();
  };
  const isAlive = (el) => {
    if (!el || !el.isConnected) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };
  const inDialog = (el) => !!(el && el.closest && el.closest('dialog, [role="dialog"], [role="alertdialog"]'));
  const inMain = (el) => !!(el && el.closest && el.closest('main, [role="main"]'));

  function pickBestElement(els) {
    const alive = els.filter(isAlive);
    if (!alive.length) return null;
    if (alive.length === 1) return alive[0];
    const dlg = alive.filter(inDialog);
    if (dlg.length === 1) return dlg[0];
    const pool = dlg.length ? dlg : alive;
    const vis = pool.filter(inViewport);
    if (vis.length === 1) return vis[0];
    const vpool = vis.length ? vis : pool;
    const main = vpool.filter(inMain);
    return main.length ? main[0] : vpool[0];
  }

  function liveElementInfo(el) {
    const tag = el.tagName || '';
    const rawRole = lc((el.getAttribute && el.getAttribute('role')) || '').split(/\s+/)[0];
    let role = rawRole;
    if (!role) {
      if (tag === 'A') role = el.hasAttribute('href') ? 'link' : (el.hasAttribute('onclick') ? 'button' : '');
      else if (tag === 'BUTTON' || tag === 'SUMMARY') role = 'button';
      else if (tag === 'SELECT') role = 'combobox';
      else if (tag === 'TEXTAREA') role = 'textbox';
      else if (tag === 'INPUT') {
        const ty = lc(el.type || 'text');
        if (ty === 'hidden') role = '';
        else if (ty === 'checkbox' || ty === 'radio') role = ty;
        else if (['button', 'submit', 'reset', 'image'].includes(ty)) role = 'button';
        else role = 'textbox';
      } else if (el.isContentEditable) role = 'textbox';
      else if (el.hasAttribute && el.hasAttribute('onclick')) role = 'button';
    }
    const ROLE_MAP = {
      button: 'Button', link: 'Link', checkbox: 'Checkbox', radio: 'Radio', tab: 'Tab',
      menuitem: 'MenuItem', option: 'Option', switch: 'Switch', combobox: 'Combobox',
      textbox: 'Textbox', searchbox: 'Textbox',
    };
    const roleLabel = ROLE_MAP[role] || (role ? role[0].toUpperCase() + role.slice(1) : tag);
    const parts = [
      el.getAttribute && el.getAttribute('aria-label'),
      el.getAttribute && el.getAttribute('placeholder'),
      el.getAttribute && el.getAttribute('aria-placeholder'),
      el.getAttribute && el.getAttribute('title'),
      el.getAttribute && el.getAttribute('data-testid'),
      el.getAttribute && el.getAttribute('name'),
      el.id,
      tag === 'INPUT' ? el.value : '',
      tag !== 'INPUT' && tag !== 'SELECT' && tag !== 'TEXTAREA' ? (el.innerText || el.textContent || '') : '',
    ];
    if (el.labels && el.labels.length) {
      parts.unshift(Array.from(el.labels).map((l) => l.textContent || '').join(' '));
    }
    const clean = (s) => String(s || '').replace(/\s+/g, ' ').trim();
    const names = parts.map(clean).filter(Boolean);
    const primary = cut(names[0] || '', 80);
    return { role: roleLabel, name: primary, names: names.map(lc), id: lc(el.id || (el.getAttribute && el.getAttribute('data-testid')) || '') };
  }

  function buildStableSelectors(el, info) {
    const out = [];
    if (!el || !el.getAttribute) return out;
    if (el.id) out.push({ type: 'id', value: el.id });
    const dt = el.getAttribute('data-testid');
    if (dt) out.push({ type: 'testid', value: dt });
    const aria = el.getAttribute('aria-label');
    if (aria) out.push({ type: 'aria', value: aria });
    if (info?.name) out.push({ type: 'role_name', value: `${info.role}:${info.name}` });
    const nameAttr = el.getAttribute('name');
    if (nameAttr) out.push({ type: 'css', value: `${el.tagName.toLowerCase()}[name="${nameAttr.replace(/"/g, '\\"')}"]` });
    const ph = el.getAttribute('placeholder');
    if (ph) out.push({ type: 'css', value: `${el.tagName.toLowerCase()}[placeholder="${ph.replace(/"/g, '\\"')}"]` });
    return out;
  }

  function collectInteractiveRoots() {
    const roots = [document];
    const walkShadow = (root) => {
      const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
      for (const n of all) {
        if (n.shadowRoot) {
          roots.push(n.shadowRoot);
          walkShadow(n.shadowRoot);
        }
        if (n.tagName === 'IFRAME' || n.tagName === 'FRAME') {
          try {
            if (n.contentDocument) {
              roots.push(n.contentDocument);
              walkShadow(n.contentDocument);
            }
          } catch (e) { /* cross-origin */ }
        }
      }
    };
    try { walkShadow(document); } catch (e) { /* ignore */ }
    return roots;
  }

  function findInLiveDom(target, explicitSelector) {
    const roots = collectInteractiveRoots();
    const sel = explicitSelector || (target && target.startsWith('css:') ? target.slice(4).trim() : null);
    if (sel) {
      const found = [];
      for (const r of roots) {
        try { found.push(...Array.from(r.querySelectorAll(sel))); } catch (e) { /* bad selector */ }
      }
      const best = pickBestElement(found);
      if (best) {
        const info = liveElementInfo(best);
        return { el: best, idx: 'live', m: { role: info.role, name: info.name, id: info.id }, info };
      }
      if (explicitSelector) return null;
    }
    if (!target) return null;
    const t = String(target).trim();
    if ((t.startsWith('#') && !/^#\d+$/.test(t)) || t.startsWith('.') || (t.startsWith('[') && !/^\[\d+\]$/.test(t))) {
      const found = [];
      for (const r of roots) {
        try { found.push(...Array.from(r.querySelectorAll(t))); } catch (e) { /* not valid CSS */ }
      }
      const best = pickBestElement(found);
      if (best) {
        const info = liveElementInfo(best);
        return { el: best, idx: 'live', m: { role: info.role, name: info.name, id: info.id }, info };
      }
    }

    let roleWant = null;
    let want = t;
    const c = t.indexOf(':');
    if (c > 0) {
      const prefix = lc(t.slice(0, c).trim());
      if (['button', 'link', 'textbox', 'input', 'searchbox', 'combobox', 'checkbox', 'radio', 'tab', 'menuitem', 'option', 'switch', 'heading'].includes(prefix)) {
        roleWant = prefix === 'input' || prefix === 'searchbox' ? 'textbox' : prefix;
        want = t.slice(c + 1).trim();
      }
    }
    const w = lc(want);
    const query = 'a[href], button, input:not([type="hidden"]), textarea, select, summary, [role], [contenteditable="true"], [onclick], [data-testid]';
    const candidates = [];
    for (const r of roots) {
      try { candidates.push(...Array.from(r.querySelectorAll(query))); } catch (e) { /* ignore */ }
    }
    const alive = candidates.filter(isAlive);
    const scored = [];
    for (const el of alive) {
      const info = liveElementInfo(el);
      const rLc = lc(info.role);
      if (roleWant && rLc !== roleWant) continue;
      if (!w) {
        scored.push({ el, info, exact: true });
        continue;
      }
      const exact = info.id === w || info.names.some((n) => n === w);
      const sub = !exact && (info.id.includes(w) || info.names.some((n) => n.includes(w)));
      if (exact || sub) scored.push({ el, info, exact });
    }
    if (!scored.length) return null;
    const exacts = scored.filter((x) => x.exact);
    const pool = (exacts.length ? exacts : scored).map((x) => x.el);
    const best = pickBestElement(pool);
    if (!best) return null;
    const hit = scored.find((x) => x.el === best) || scored[0];
    return { el: best, idx: 'live', m: { role: hit.info.role, name: hit.info.name, id: hit.info.id }, info: hit.info };
  }

  function snapshotValidForRefs() {
    if (!S || !S.meta || !S.refs) return false;
    if (S.url && S.url !== location.href) return false;
    if (S.navSeq !== undefined && S.navSeq !== (globalThis.__fastuseNavSeq || 0)) return false;
    return true;
  }

  function byName(target) {
    if (!snapshotValidForRefs()) return null;
    const meta = S.meta;
    const t = String(target).trim();
    const bracket = t.startsWith('[') && t.endsWith(']') ? t.slice(1, -1) : t.startsWith('#') ? t.slice(1) : null;
    if (bracket !== null && /^\d+$/.test(bracket.trim())) {
      const idx = parseInt(bracket.trim(), 10);
      if (idx >= 0 && idx < meta.length && isAlive(S.refs[idx])) return idx;
      return null;
    }
    let role = null;
    let want = t;
    const c = t.indexOf(':');
    if (c > 0) {
      const prefix = t.slice(0, c);
      if (/^s\d+$/.test(prefix) && /^\d+$/.test(t.slice(c + 1).trim())) {
        if (prefix !== S.snap) return null;
        const idx = parseInt(t.slice(c + 1).trim(), 10);
        if (idx >= 0 && idx < meta.length && isAlive(S.refs[idx])) return idx;
        return null;
      }
      const pLc = lc(prefix);
      const mapped = pLc === 'input' || pLc === 'searchbox' ? 'textbox' : pLc;
      if (meta.some((m) => lc(m.role) === mapped)) {
        role = mapped;
        want = t.slice(c + 1);
      }
    }
    const w = lc(want.trim());
    const all = meta.map((_, i) => i).filter((i) => isAlive(S.refs[i]) && (!role || lc(meta[i].role) === role));
    let hits = all.filter((i) => lc(meta[i].name) === w || lc(meta[i].id) === w);
    if (!hits.length) hits = all.filter((i) => lc(meta[i].name).includes(w) || lc(meta[i].id).includes(w));
    if (!hits.length) return null;
    if (hits.length === 1) return hits[0];
    const bestEl = pickBestElement(hits.map((i) => S.refs[i]));
    const picked = hits.find((i) => S.refs[i] === bestEl);
    return picked !== undefined ? picked : hits[0];
  }

  function resolveCandidate(cand) {
    if (!cand || !cand.value) return null;
    const v = String(cand.value);
    const ty = lc(cand.type || '');
    if (ty === 'id') return findInLiveDom(null, `#${CSS.escape ? CSS.escape(v) : v}`);
    if (ty === 'testid') return findInLiveDom(null, `[data-testid="${v.replace(/"/g, '\\"')}"]`);
    if (ty === 'aria') return findInLiveDom(null, `[aria-label="${v.replace(/"/g, '\\"')}"]`);
    if (ty === 'css') return findInLiveDom(null, v);
    if (ty === 'role_name' || ty === 'text') return findInLiveDom(v, null);
    return findInLiveDom(v, null);
  }

  function resolveOnce(step) {
    const tok = step.element_token !== undefined ? step.element_token : step.ref;
    if (tok !== undefined && tok !== null && snapshotValidForRefs()) {
      const s = String(tok);
      const parts = s.includes(':') ? s.split(':') : [S.snap, s];
      if (parts[0] === S.snap) {
        const idx = parseInt(parts[1], 10);
        const el = S.refs[idx];
        if (isAlive(el)) return { el, idx, m: S.meta[idx], usedSelector: 'element_token' };
      }
    }
    if (step.selector) {
      const live = findInLiveDom(step.target || '', step.selector);
      if (live) return { ...live, usedSelector: `css:${step.selector}` };
    }
    if (step.target) {
      const idx = byName(String(step.target));
      if (idx !== null && S && isAlive(S.refs[idx])) {
        return { el: S.refs[idx], idx, m: S.meta[idx], usedSelector: `snapshot:${step.target}` };
      }
      const live = findInLiveDom(String(step.target), null);
      if (live) return { ...live, usedSelector: `target:${step.target}` };
    }
    if (Array.isArray(step.selectors)) {
      for (const cand of step.selectors) {
        const hit = resolveCandidate(cand);
        if (hit) return { ...hit, usedSelector: `${cand.type || 'fallback'}:${cand.value}` };
      }
    }
    return null;
  }

  async function waitResolve(step) {
    const hasTarget = step.target || step.selector || step.element_token !== undefined || step.ref !== undefined || (Array.isArray(step.selectors) && step.selectors.length > 0);
    if (!hasTarget) return null;
    const isOpt = !!(step.optional || step.if_present);
    const limit = Math.min(Math.max(Number(step.timeout_ms || step.timeout || (isOpt ? 800 : 3500)), 0), 15000);
    const token = step.element_token ?? step.ref;
    if (token !== undefined && !step.selector && !step.target && (!Array.isArray(step.selectors) || !step.selectors.length) && !resolveOnce(step)) {
      if (S && ((S.url && S.url !== location.href) || (S.navSeq !== undefined && S.navSeq !== (globalThis.__fastuseNavSeq || 0)))) {
        throw new Error('stale element reference after navigation. Read the tab again for a current token.');
      }
      throw new Error('stale element reference. Read the tab again for a current token.');
    }
    const resolved = await waitUntil(() => resolveOnce(step), limit);
    checkCancelled();
    if (resolved) return resolved;
    const desc = step.target || step.selector || step.element_token || step.ref || (step.selectors && step.selectors[0]?.value);
    throw new Error("no visible element matches '" + desc + "' after waiting " + limit + ' ms');
  }

  const label = (r) => '[' + r.idx + '] ' + r.m.role + (r.m.name ? ' "' + cut(r.m.name, 40) + '"' : '');

  function covered(el) {
    const r = el.getBoundingClientRect();
    const doc = el.ownerDocument;
    const top = doc.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    return !!top && top !== el && !el.contains(top) && !top.contains(el);
  }

  function guardWindowTarget(el) {
    const link = el.closest('a[href], area[href]');
    const target = link?.target || (link && document.querySelector('base[target]')?.target);
    if (target && !['_self', '_top', '_parent'].includes(target.toLowerCase())) {
      throw new Error('this link opens a separate window or tab. Use new_tab with its URL for background navigation.');
    }
  }

  async function click(el, kind, stepLabel, stepAnnotate) {
    if (kind !== 'right') guardWindowTarget(el);
    el.scrollIntoView({ block: 'center', inline: 'nearest' });
    showAnnotation(el, stepLabel, true, stepAnnotate);
    const r = el.getBoundingClientRect();
    const x = r.left + r.width / 2;
    const y = r.top + r.height / 2;
    const win = el.ownerDocument.defaultView || window;
    const o = { bubbles: true, cancelable: true, composed: true, view: win, clientX: x, clientY: y, button: kind === 'right' ? 2 : 0, buttons: 1 };
    const fire = (t, C) => el.dispatchEvent(new C(t, o));
    markInjected();
    fire('pointerover', win.PointerEvent);
    fire('mouseover', win.MouseEvent);
    fire('pointermove', win.PointerEvent);
    fire('mousemove', win.MouseEvent);
    fire('pointerdown', win.PointerEvent);
    fire('mousedown', win.MouseEvent);
    if (el.focus) el.focus({ preventScroll: true });
    fire('pointerup', win.PointerEvent);
    fire('mouseup', win.MouseEvent);
    if (kind === 'right') fire('contextmenu', win.MouseEvent);
    else if (kind === 'double') {
      el.click();
      el.click();
      fire('dblclick', win.MouseEvent);
    } else el.click();
  }

  function guardSecret(el) {
    const ty = lc(el.type || '');
    const ac = lc(el.getAttribute && el.getAttribute('autocomplete'));
    if (ty === 'password') throw new Error('refusing to type into a password field: ask the user to enter it');
    if (ac.includes('cc-') || ac.includes('one-time-code')) throw new Error('refusing to type into a payment or one-time-code field: ask the user to enter it');
  }

  function setText(el, text, append) {
    const tag = el.tagName;
    const win = el.ownerDocument.defaultView || window;
    if (tag === 'INPUT' || tag === 'TEXTAREA') {
      guardSecret(el);
      markInjected();
      el.focus({ preventScroll: true });
      const proto = tag === 'INPUT' ? win.HTMLInputElement.prototype : win.HTMLTextAreaElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
      setter.call(el, append ? el.value + text : text);
      el.dispatchEvent(new win.InputEvent('input', { bubbles: true, composed: true, inputType: 'insertText', data: text }));
      el.dispatchEvent(new win.Event('change', { bubbles: true }));
      return;
    }
    if (el.isContentEditable) {
      markInjected();
      el.focus({ preventScroll: true });
      const d = el.ownerDocument;
      if (!append) d.execCommand('selectAll', false);
      d.execCommand('insertText', false, text);
      return;
    }
    throw new Error('element is not a text field');
  }

  const KEYS = {
    enter: ['Enter', 'Enter', 13], tab: ['Tab', 'Tab', 9], escape: ['Escape', 'Escape', 27], esc: ['Escape', 'Escape', 27],
    space: [' ', 'Space', 32], backspace: ['Backspace', 'Backspace', 8], delete: ['Delete', 'Delete', 46],
    arrowup: ['ArrowUp', 'ArrowUp', 38], arrowdown: ['ArrowDown', 'ArrowDown', 40], arrowleft: ['ArrowLeft', 'ArrowLeft', 37],
    arrowright: ['ArrowRight', 'ArrowRight', 39], home: ['Home', 'Home', 36], end: ['End', 'End', 35],
    pageup: ['PageUp', 'PageUp', 33], pagedown: ['PageDown', 'PageDown', 34],
  };

  function press(el, spec) {
    const parts = String(spec).split('+').map((p) => p.trim());
    const k = parts.pop();
    const mods = parts.map(lc);
    const known = KEYS[lc(k)];
    const key = known ? known[0] : k;
    const code = known ? known[1] : k.length === 1 ? 'Key' + k.toUpperCase() : k;
    const kc = known ? known[2] : k.length === 1 ? k.toUpperCase().charCodeAt(0) : 0;
    const win = el.ownerDocument.defaultView || window;
    const o = {
      key, code, keyCode: kc, which: kc, bubbles: true, cancelable: true, composed: true,
      ctrlKey: mods.includes('ctrl') || mods.includes('control'), shiftKey: mods.includes('shift'),
      altKey: mods.includes('alt'), metaKey: mods.includes('meta') || mods.includes('cmd'),
    };
    markInjected();
    const down = new win.KeyboardEvent('keydown', o);
    el.dispatchEvent(down);
    if (!down.defaultPrevented && (key === 'Enter' || key.length === 1)) el.dispatchEvent(new win.KeyboardEvent('keypress', o));
    if (!down.defaultPrevented && key === 'Enter') {
      const tag = el.tagName;
      if (tag === 'INPUT' && el.form && !['button', 'submit', 'reset', 'checkbox', 'radio'].includes(lc(el.type))) {
        if (el.form.requestSubmit) el.form.requestSubmit();
        else el.form.submit();
      } else if (tag === 'BUTTON' || tag === 'A' || lc(el.getAttribute('role')) === 'button') {
        guardWindowTarget(el);
        el.click();
      }
    }
    el.dispatchEvent(new win.KeyboardEvent('keyup', o));
  }

  async function verifyStep(v, el) {
    if (!v || typeof v !== 'object') return { ok: true };
    const limit = Math.min(Math.max(Number(v.timeout_ms || 1500), 0), 8000);
    const check = () => {
      if (v.expect_url_contains && !location.href.toLowerCase().includes(String(v.expect_url_contains).toLowerCase())) return false;
      if (v.expect_text && !(document.body?.innerText || '').includes(String(v.expect_text))) return false;
      if (v.expect_selector && !findInLiveDom(null, String(v.expect_selector))) return false;
      if (v.expect_value !== undefined) {
        const cur = el && ('value' in el ? el.value : el.textContent);
        if (String(cur ?? '') !== String(v.expect_value)) return false;
      }
      return true;
    };
    const ok = await waitUntil(check, limit);
    if (!ok) {
      return { ok: false, reason: 'post-action verification did not match within ' + limit + ' ms' };
    }
    return { ok: true };
  }

  try {
    for (let i = 0; i < steps.length; i++) {
      checkCancelled();
      const s = steps[i];
      const t = s.tool;
      const isOpt = !!(s.optional || s.if_present);
      const stepLabel = `${i + 1}/${steps.length} ${t}`;
      let dispatched = false;
      let resolvedTarget = null;
      try {
        if (t === 'click' || t === 'double_click' || t === 'right_click') {
          const r = await waitResolve(s);
          if (!r) throw new Error('click needs a target, selector, or element_token');
          resolvedTarget = r;
          const note = covered(r.el) ? ' (note: another element covers it; the click was sent to the element itself)' : '';
          dispatched = true;
          await click(r.el, t === 'double_click' ? 'double' : t === 'right_click' ? 'right' : 'single', stepLabel, !!s.annotate);
          log.push('ok: ' + t + ' ' + label(r) + note);
        } else if (t === 'hover') {
          const r = await waitResolve(s);
          if (!r) throw new Error('hover needs a target');
          resolvedTarget = r;
          r.el.scrollIntoView({ block: 'center' });
          showAnnotation(r.el, stepLabel, false, !!s.annotate);
          const b = r.el.getBoundingClientRect();
          const o = { bubbles: true, composed: true, clientX: b.left + b.width / 2, clientY: b.top + b.height / 2 };
          markInjected();
          dispatched = true;
          r.el.dispatchEvent(new MouseEvent('mouseover', o));
          r.el.dispatchEvent(new MouseEvent('mousemove', o));
          log.push('ok: hover ' + label(r));
        } else if (t === 'fill' || t === 'type') {
          const text = s.text !== undefined ? String(s.text) : s.value !== undefined ? String(s.value) : null;
          if (text === null) throw new Error(t + ' needs text');
          const r = await waitResolve(s);
          resolvedTarget = r;
          let el = r ? r.el : null;
          if (!el) {
            el = await waitUntil(() => {
              const active = document.activeElement;
              if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.isContentEditable)) return active;
              return findInLiveDom('Textbox:', null)?.el;
            }, 1000);
            checkCancelled();
          }
          if (!el || el === document.body) throw new Error(t + ' needs a target (or a focused field)');
          showAnnotation(el, stepLabel, false, !!s.annotate);
          dispatched = true;
          setText(el, text, t === 'type');
          log.push('ok: ' + t + ' ' + (r ? label(r) : 'focused field') + ' (' + text.length + ' chars)');
        } else if (t === 'select') {
          const r = await waitResolve(s);
          if (!r) throw new Error('select needs a target');
          resolvedTarget = r;
          const want = lc(String(s.value !== undefined ? s.value : s.text).trim());
          if (r.el.tagName === 'SELECT') {
            const opt = Array.from(r.el.options).find((o) => lc(o.text.trim()) === want || lc(o.value) === want) ||
              Array.from(r.el.options).find((o) => lc(o.text).includes(want));
            if (!opt) throw new Error('no option "' + want + '"; options: ' + Array.from(r.el.options).slice(0, 8).map((o) => o.text.trim()).join(' | '));
            showAnnotation(r.el, stepLabel, true, !!s.annotate);
            markInjected();
            dispatched = true;
            r.el.value = opt.value;
            r.el.dispatchEvent(new Event('input', { bubbles: true }));
            r.el.dispatchEvent(new Event('change', { bubbles: true }));
            log.push('ok: select ' + label(r) + ' = "' + cut(opt.text.trim(), 40) + '"');
          } else {
            dispatched = true;
            await click(r.el, 'single', stepLabel, !!s.annotate);
            const opt = await waitUntil(() => {
              const opts = Array.from(document.querySelectorAll('[role="option"], [role="menuitem"], [role="menuitemradio"], listbox option')).filter(isAlive);
              return opts.find((o) => lc(o.textContent.trim()) === want) || opts.find((o) => lc(o.textContent).includes(want));
            }, 1200);
            checkCancelled();
            if (!opt) throw new Error('no option "' + want + '" in custom dropdown');
            await click(opt, 'single', stepLabel, !!s.annotate);
            log.push('ok: select ' + label(r) + ' = "' + cut(opt.textContent.trim(), 40) + '"');
          }
        } else if (t === 'press') {
          if (!s.key) throw new Error('press needs key, e.g. "Enter"');
          const r = s.target || s.selector || s.element_token !== undefined || s.ref !== undefined ? await waitResolve(s) : null;
          resolvedTarget = r;
          const el = r ? r.el : document.activeElement || document.body;
          if (r) showAnnotation(r.el, stepLabel, false, !!s.annotate);
          dispatched = true;
          press(el, s.key);
          log.push('ok: press ' + s.key + (r ? ' on ' + label(r) : ''));
        } else if (t === 'scroll') {
          const r = s.target || s.selector || s.element_token !== undefined || s.ref !== undefined ? await waitResolve(s) : null;
          resolvedTarget = r;
          const dir = lc(s.direction || 'down');
          const amt = s.amount !== undefined ? Number(s.amount) : 600;
          markInjected();
          dispatched = true;
          if (r && !s.direction) {
            r.el.scrollIntoView({ block: 'center' });
            showAnnotation(r.el, stepLabel, false, !!s.annotate);
            log.push('ok: scrolled to ' + label(r));
          } else {
            const box = r ? r.el : null;
            const dx = dir === 'left' ? -amt : dir === 'right' ? amt : 0;
            const dy = dir === 'up' ? -amt : dir === 'down' ? amt : 0;
            if (box) box.scrollBy(dx, dy);
            else window.scrollBy(dx, dy);
            log.push('ok: scroll ' + dir + ' ' + amt + 'px (scrollY=' + Math.round(window.scrollY) + ')');
          }
        } else if (t === 'extract') {
          const maxChars = Math.min(Math.max(Number(s.max_chars || 600), 80), 4000);
          const clean = (x) => String(x || '').replace(/\s+/g, ' ').trim();
          let outText = '';
          if (s.selector) {
            const nodes = Array.from(document.querySelectorAll(s.selector)).filter(isAlive).slice(0, 15);
            outText = nodes.map((n) => clean(n.innerText || n.textContent || n.value || '')).filter(Boolean).join(' | ');
          } else if (s.target || s.element_token !== undefined || s.ref !== undefined) {
            const r = await waitResolve(s);
            resolvedTarget = r;
            if (r && r.el) {
              showAnnotation(r.el, stepLabel, false, !!s.annotate);
              outText = clean(r.el.value !== undefined && (r.el.tagName === 'INPUT' || r.el.tagName === 'TEXTAREA') ? r.el.value : (r.el.innerText || r.el.textContent || ''));
              if (r.el.href && !s.save_as) outText += (outText ? ' ' : '') + '(' + r.el.href + ')';
            }
          } else {
            const mainEl = document.querySelector('main, [role="main"], article') || document.body;
            outText = clean(document.title + ' — ' + (mainEl ? mainEl.innerText : ''));
          }
          const finalOut = cut(outText || '(empty)', maxChars);
          if (s.save_as) extracted[String(s.save_as)] = outText || '';
          log.push('ok: extract -> ' + finalOut);
        } else if (t === 'wait') {
          if (s.text) {
            const limit = Math.min(Number(s.timeout_ms || s.timeout || 8000), 30000);
            if (!(await waitUntil(() => document.body?.innerText.includes(String(s.text)), limit))) throw new Error('text "' + s.text + '" did not appear within ' + limit + ' ms');
            log.push('ok: waited for text "' + cut(String(s.text), 40) + '"');
          } else if (s.target || s.selector) {
            const r = await waitResolve(s);
            resolvedTarget = r;
            log.push('ok: waited for ' + label(r));
          } else {
            const ms = Math.min(Number(s.ms || 500), 10000);
            await waitUntil(() => false, ms);
            log.push('ok: waited ' + ms + ' ms');
          }
        } else {
          throw new Error('unknown step tool ' + t);
        }

        if (s.verify) {
          const vres = await verifyStep(s.verify, resolvedTarget?.el || null);
          if (!vres.ok) {
            log.push('AMBIGUOUS ' + t + ': action was dispatched but ' + vres.reason);
            stepReports.push({ index: i, tool: t, dispatched: true, ambiguous: true, ok: false, selectors: resolvedTarget ? buildStableSelectors(resolvedTarget.el, resolvedTarget.info || liveElementInfo(resolvedTarget.el)) : [] });
            return { log, failed: true, ambiguous: true, done: i + 1, stepReports, extracted, timing: { first_injected_ms: firstInjectedMs }, visibility: document.visibilityState || 'unknown' };
          }
        }

        const stableSelectors = resolvedTarget ? buildStableSelectors(resolvedTarget.el, resolvedTarget.info || liveElementInfo(resolvedTarget.el)) : [];
        stepReports.push({
          index: i,
          tool: t,
          dispatched,
          ambiguous: false,
          ok: true,
          usedSelector: resolvedTarget?.usedSelector || null,
          selectors: stableSelectors,
        });
      } catch (e) {
        if (signal.aborted) {
          const ambig = dispatched;
          stepReports.push({ index: i, tool: t, dispatched, ambiguous: ambig, ok: false });
          if (ambig) {
            return { log: [...log, 'AMBIGUOUS ' + t + ': cancelled after action dispatch; do not replay'], failed: true, ambiguous: true, cancelled: true, done: i + 1, stepReports, extracted, timing: { first_injected_ms: firstInjectedMs }, visibility: document.visibilityState || 'unknown' };
          }
          throw e;
        }
        if (isOpt && !dispatched) {
          log.push('ok (skipped optional ' + t + '): ' + (e && e.message ? e.message : e));
          stepReports.push({ index: i, tool: t, dispatched: false, ambiguous: false, ok: true, skipped: true });
          continue;
        }
        const msg = e && e.message ? e.message : String(e);
        log.push((dispatched ? 'AMBIGUOUS ' : 'FAILED ') + t + ': ' + msg);
        stepReports.push({ index: i, tool: t, dispatched, ambiguous: dispatched, ok: false, error: msg });
        return { log, failed: true, ambiguous: dispatched, done: i, stepReports, extracted, timing: { first_injected_ms: firstInjectedMs }, visibility: document.visibilityState || 'unknown' };
      }
    }
    return { log, failed: false, ambiguous: false, done: steps.length, stepReports, extracted, timing: { first_injected_ms: firstInjectedMs }, visibility: document.visibilityState || 'unknown' };
  } finally {
    globalThis.__fastuseActionsRunning = false;
    cleanupOverlay();
  }
}

export function captureCanvasVisual(selector, quality = 0.65) {
  let target = null;
  if (selector) {
    const el = document.querySelector(selector);
    if (el) target = el.tagName === 'CANVAS' ? el : el.querySelector('canvas');
  } else {
    target = Array.from(document.querySelectorAll('canvas')).find((c) => {
      const r = c.getBoundingClientRect();
      return r.width > 0 && r.height > 0;
    }) || null;
  }
  if (!target) {
    return { error: 'no visible <canvas> element found in this tab (scoped visual capture refuses to capture other tabs)' };
  }
  try {
    const dataUrl = target.toDataURL('image/jpeg', Math.min(Math.max(Number(quality) || 0.65, 0.2), 0.95));
    return { dataUrl, w: target.width, h: target.height };
  } catch (e) {
    return { error: 'canvas visual capture failed (likely cross-origin tainted): ' + (e && e.message ? e.message : e) };
  }
}

export function controlPageRecorder(action) {
  const cut = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);
  const clean = (s) => String(s || '').replace(/\s+/g, ' ').trim();
  const buildSelectors = (el) => {
    const out = [];
    if (!el || !el.getAttribute) return out;
    if (el.id) out.push({ type: 'id', value: el.id });
    const dt = el.getAttribute('data-testid');
    if (dt) out.push({ type: 'testid', value: dt });
    const aria = el.getAttribute('aria-label');
    if (aria) out.push({ type: 'aria', value: aria });
    const tag = el.tagName || '';
    const role = (el.getAttribute('role') || (tag === 'BUTTON' ? 'Button' : tag === 'A' ? 'Link' : tag === 'INPUT' ? 'Textbox' : tag === 'SELECT' ? 'Combobox' : tag)).toString();
    const nm = cut(clean(aria || el.getAttribute('placeholder') || el.getAttribute('name') || el.innerText || el.textContent || ''), 80);
    if (nm) out.push({ type: 'role_name', value: `${role}:${nm}` });
    const nameAttr = el.getAttribute('name');
    if (nameAttr) out.push({ type: 'css', value: `${tag.toLowerCase()}[name="${nameAttr.replace(/"/g, '\\"')}"]` });
    return out;
  };

  if (action === 'start') {
    if (globalThis.__fastuseRec?.active) return { active: true, count: globalThis.__fastuseRec.steps.length };
    const steps = [];
    const onClick = (ev) => {
      if (!ev.isTrusted || globalThis.__fastuseActionsRunning) return;
      const el = ev.target && ev.target.closest ? ev.target.closest('button, a, [role="button"], input[type="submit"], input[type="button"], [data-testid]') || ev.target : ev.target;
      if (!el || el.tagName === 'INPUT' && !['button', 'submit', 'checkbox', 'radio'].includes((el.type || '').toLowerCase())) return;
      const sels = buildSelectors(el);
      const primary = sels[0] ? (sels[0].type === 'id' ? '#' + sels[0].value : sels[0].value) : '';
      if (!primary) return;
      steps.push({ tool: 'click', target: primary, selectors: sels, url: location.href, verified: true });
    };
    const onChange = (ev) => {
      if (!ev.isTrusted || globalThis.__fastuseActionsRunning) return;
      const el = ev.target;
      if (!el) return;
      if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password') return;
      const sels = buildSelectors(el);
      const primary = sels[0] ? (sels[0].type === 'id' ? '#' + sels[0].value : sels[0].value) : '';
      if (!primary) return;
      if (el.tagName === 'SELECT') {
        steps.push({ tool: 'select', target: primary, value: el.value, selectors: sels, url: location.href, verified: true });
      } else if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') {
        steps.push({ tool: 'fill', target: primary, text: el.value || '', selectors: sels, url: location.href, verified: true });
      }
    };
    document.addEventListener('click', onClick, true);
    document.addEventListener('change', onChange, true);
    globalThis.__fastuseRec = { active: true, steps, onClick, onChange };
    return { active: true, count: 0 };
  }

  const rec = globalThis.__fastuseRec;
  if (!rec) return { active: false, steps: [] };
  const drained = rec.steps.splice(0, rec.steps.length);
  if (action === 'stop') {
    document.removeEventListener('click', rec.onClick, true);
    document.removeEventListener('change', rec.onChange, true);
    globalThis.__fastuseRec = null;
  }
  return { active: action !== 'stop', steps: drained };
}
