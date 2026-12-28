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

  function cleanupActionOverlay() {
    try {
      const ui = globalThis.__fastuseOverlay;
      if (!ui) return;
      if (ui.timer) {
        clearTimeout(ui.timer);
        ui.timer = null;
      }
      if (ui.frame) ui.frame.style.opacity = '0';
      if (ui.box) ui.box.style.opacity = '0';
      if (ui.tag) ui.tag.style.opacity = '0';
      if (ui.cur) ui.cur.style.opacity = '0';
      if (ui.ring) ui.ring.classList.remove('pop');
      ui.actionActive = false;
      if (!ui.guideActive) {
        if (ui.guideTimer) {
          clearTimeout(ui.guideTimer);
          ui.guideTimer = null;
        }
        if (ui.host?.isConnected) ui.host.remove();
        document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
        globalThis.__fastuseOverlay = null;
      }
    } catch (e) { /* ignore */ }
  }

  if (!globalThis.__fastusePagehideHooked) {
    globalThis.__fastusePagehideHooked = true;
    window.addEventListener('pagehide', () => {
      try {
        const ui = globalThis.__fastuseOverlay;
        if (ui?.timer) clearTimeout(ui.timer);
        if (ui?.guideTimer) clearTimeout(ui.guideTimer);
        if (ui?.host?.isConnected) ui.host.remove();
        document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
        globalThis.__fastuseOverlay = null;
      } catch (e) { /* ignore */ }
    });
  }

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
    const SVG_NS = 'http://www.w3.org/2000/svg';
    let ui = globalThis.__fastuseOverlay;
    if (!ui || !ui.host || !ui.host.isConnected || !ui.root) {
      const host = document.createElement('div');
      host.setAttribute('data-fastuse-overlay', '1');
      host.setAttribute('aria-hidden', 'true');
      host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;overflow:hidden;';
      const root = host.attachShadow({ mode: 'closed' });
      const style = document.createElement('style');
      style.textContent = [
        '.frame{position:fixed;inset:0;pointer-events:none;box-shadow:inset 0 0 28px rgba(47,107,255,0.42),inset 0 0 2px rgba(47,107,255,0.85);transition:opacity .2s ease;opacity:0;}',
        '.pill{position:fixed;top:10px;left:50%;transform:translateX(-50%);background:rgba(29,66,158,0.92);border:1px solid rgba(151,181,255,0.65);color:#fff;font:600 12px/28px system-ui,-apple-system,sans-serif;padding:0 16px;border-radius:999px;box-shadow:0 4px 14px rgba(0,0,0,0.22);white-space:nowrap;}',
        '.box{position:fixed;pointer-events:none;border:2px solid #2F6BFF;background:rgba(47,107,255,0.10);border-radius:6px;box-shadow:0 0 0 2px rgba(255,255,255,0.7);opacity:0;transition:all .12s ease;}',
        '.tag{position:fixed;pointer-events:none;background:#1D429E;color:#fff;font:600 11px/18px system-ui,-apple-system,sans-serif;padding:0 7px;border-radius:4px;opacity:0;white-space:nowrap;}',
        '.cur{position:fixed;left:0;top:0;width:28px;height:28px;pointer-events:none;opacity:0;transition:transform .14s cubic-bezier(.22,1,.36,1),opacity .2s ease;filter:drop-shadow(0 2px 5px rgba(47,107,255,0.55));}',
        '.ring{position:fixed;left:0;top:0;width:26px;height:26px;margin:-13px 0 0 -13px;border:2px solid #2F6BFF;border-radius:50%;opacity:0;pointer-events:none;}',
        '.ring.pop{animation:fu-pop .28s ease-out;}',
        '.fu-guide{position:fixed;inset:0;pointer-events:none;overflow:hidden;}',
        '.fu-svg{position:fixed;inset:0;width:100%;height:100%;pointer-events:none;overflow:visible;}',
        '.fu-pin{position:fixed;transform:translate(-50%,-50%);min-width:24px;height:24px;padding:0 6px;border-radius:999px;background:#2F6BFF;border:2px solid #fff;color:#fff;font:700 12px/20px system-ui,-apple-system,sans-serif;text-align:center;box-shadow:0 3px 10px rgba(0,0,0,0.28);pointer-events:none;}',
        '.fu-pill{position:fixed;max-width:280px;background:rgba(15,23,42,0.92);border:1px solid rgba(151,181,255,0.65);color:#fff;font:600 12px/1.35 system-ui,-apple-system,sans-serif;padding:5px 10px;border-radius:8px;box-shadow:0 4px 14px rgba(0,0,0,0.26);pointer-events:none;word-break:break-word;}',
        '@keyframes fu-pop{0%{transform:translate(var(--x),var(--y)) scale(.35);opacity:.85;}100%{transform:translate(var(--x),var(--y)) scale(1.45);opacity:0;}}',
        '@keyframes fu-pulse{0%,100%{opacity:.95;}50%{opacity:.4;}}',
        '.fu-pulse{animation:fu-pulse 1.3s ease-in-out infinite;}',
      ].join('');
      const guideLayer = document.createElement('div');
      guideLayer.className = 'fu-guide';
      root.appendChild(style);
      root.appendChild(guideLayer);
      (document.documentElement || document.body).appendChild(host);
      ui = globalThis.__fastuseOverlay = {
        host,
        root,
        guideLayer,
        guideActive: false,
        guideTimer: null,
        actionActive: false,
        timer: null,
      };
    }
    if (!ui.frame) {
      const frame = document.createElement('div');
      frame.className = 'frame';
      const pill = document.createElement('div');
      pill.className = 'pill';
      pill.textContent = 'FastUse scoped tab execution';
      frame.appendChild(pill);
      const box = document.createElement('div');
      box.className = 'box';
      const tag = document.createElement('div');
      tag.className = 'tag';
      const ring = document.createElement('div');
      ring.className = 'ring';
      const cur = document.createElementNS(SVG_NS, 'svg');
      cur.setAttribute('class', 'cur');
      cur.setAttribute('viewBox', '0 0 24 24');
      const path = document.createElementNS(SVG_NS, 'path');
      path.setAttribute('d', 'M2 2 L2 19 L6.2 14.8 L9.3 21.5 L12.2 20.2 L9.2 13.5 L15 13.5 Z');
      path.setAttribute('fill', '#2F6BFF');
      path.setAttribute('stroke', '#fff');
      path.setAttribute('stroke-width', '1.6');
      path.setAttribute('stroke-linejoin', 'round');
      cur.appendChild(path);
      ui.root.appendChild(frame);
      ui.root.appendChild(box);
      ui.root.appendChild(tag);
      ui.root.appendChild(ring);
      ui.root.appendChild(cur);
      ui.frame = frame;
      ui.box = box;
      ui.tag = tag;
      ui.ring = ring;
      ui.cur = cur;
    }
    ui.actionActive = true;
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

  function snapshotValidForRefs(strictDom = false) {
    if (!S || !S.meta || !S.refs) return false;
    if (S.url && S.url !== location.href) return false;
    if (S.navSeq !== undefined && S.navSeq !== (globalThis.__fastuseNavSeq || 0)) return false;
    if (strictDom && S.domRev !== undefined && S.domRev !== (globalThis.__fastuseDomRev || 0)) return false;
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
    const strictState = step.strict_state === true;
    const tok = step.element_token !== undefined ? step.element_token : step.ref;
    const hasToken = tok !== undefined && tok !== null;
    const allowFallback = !strictState && (step.allow_fallback === true || step.fallback === true);
    if (hasToken) {
      if (snapshotValidForRefs(strictState)) {
        const s = String(tok);
        const parts = s.includes(':') ? s.split(':') : [S.snap, s];
        if (parts[0] === S.snap) {
          const idx = parseInt(parts[1], 10);
          const el = S.refs[idx];
          const meta = S.meta[idx];
          const tagMatches = !strictState || !meta?.tag || meta.tag === el?.tagName;
          if (isAlive(el) && tagMatches) {
            return { el, idx, m: meta, usedSelector: 'element_token' };
          }
        }
      }
      if (!allowFallback) return null;
    }
    if (strictState && S && !snapshotValidForRefs(true)) return null;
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
    const strictState = step.strict_state === true;
    const token = step.element_token !== undefined ? step.element_token : step.ref;
    const hasToken = token !== undefined && token !== null;
    const allowFallback = !strictState && (step.allow_fallback === true || step.fallback === true);
    if ((hasToken && !allowFallback) && !resolveOnce(step)) {
      if (S && ((S.url && S.url !== location.href) || (S.navSeq !== undefined && S.navSeq !== (globalThis.__fastuseNavSeq || 0)))) {
        throw new Error('stale element reference after navigation. Read the tab again for a current token.');
      }
      if (strictState && S && S.domRev !== undefined && S.domRev !== (globalThis.__fastuseDomRev || 0)) {
        throw new Error('stale element reference after DOM mutation (strict_state). Read the tab again for a current token.');
      }
      throw new Error('stale element reference. Read the tab again for a current token.');
    }
    if (strictState && S && !snapshotValidForRefs(true)) {
      if ((S.url && S.url !== location.href) || (S.navSeq !== undefined && S.navSeq !== (globalThis.__fastuseNavSeq || 0))) {
        throw new Error('stale element reference after navigation (strict_state). Read the tab again for a current state.');
      }
      throw new Error('stale element reference after DOM mutation (strict_state). Read the tab again for a current state.');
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

  async function waitElementStable(el, maxMs = 140) {
    if (!el || !el.getBoundingClientRect) return;
    let prev = el.getBoundingClientRect();
    const deadline = performance.now() + maxMs;
    while (performance.now() < deadline) {
      await new Promise((r) => setTimeout(r, 14));
      checkCancelled();
      const cur = el.getBoundingClientRect();
      if (Math.abs(cur.left - prev.left) <= 1.5 && Math.abs(cur.top - prev.top) <= 1.5 &&
          Math.abs(cur.width - prev.width) <= 1.5 && Math.abs(cur.height - prev.height) <= 1.5) {
        return;
      }
      prev = cur;
    }
  }

  function tryDismissBlockingModal(targetEl) {
    const roots = collectInteractiveRoots();
    for (const root of roots) {
      const dialogs = root.querySelectorAll
        ? Array.from(root.querySelectorAll('dialog[open], [role="dialog"], [role="alertdialog"], .modal.show, .modal.open, [data-modal="open"]')).filter(isAlive)
        : [];
      for (const dlg of dialogs) {
        if (targetEl && dlg.contains(targetEl)) continue;
        const closeSelectors = [
          'button[aria-label*="close" i]',
          'button[aria-label*="dismiss" i]',
          '[data-dismiss]',
          '[data-testid*="close" i]',
          '.close',
          '.modal-close',
        ];
        for (const cs of closeSelectors) {
          const btn = dlg.querySelector(cs);
          if (btn && isAlive(btn)) {
            btn.click();
            return `dismissed blocking dialog via ${cs}`;
          }
        }
        const btns = Array.from(dlg.querySelectorAll('button, [role="button"]')).filter(isAlive);
        const byTxt = btns.find((b) => /^(close|dismiss|got it|not now|cancel|skip|×|✕)$/i.test((b.innerText || b.textContent || '').trim()));
        if (byTxt) {
          byTxt.click();
          return `dismissed blocking dialog button "${(byTxt.innerText || byTxt.textContent || '').trim()}"`;
        }
      }
    }
    return null;
  }

  function isScrollableAxis(el, horizontal) {
    if (!el || el === document.documentElement || el === document.body) return false;
    const cs = getComputedStyle(el);
    const ov = horizontal ? cs.overflowX : cs.overflowY;
    if (!['auto', 'scroll', 'overlay'].includes(ov)) return false;
    return horizontal ? (el.scrollWidth > el.clientWidth + 4) : (el.scrollHeight > el.clientHeight + 4);
  }

  function findScrollableContainer(anchorEl, regionRaw, horizontal) {
    // 1. Walk up from explicit target element to its nearest overflow-scrollable ancestor.
    let cur = anchorEl;
    while (cur && cur !== document.body && cur !== document.documentElement) {
      if (cur.nodeType === 1 && isScrollableAxis(cur, horizontal)) return cur;
      cur = cur.parentElement || (cur.getRootNode && cur.getRootNode().host) || null;
    }

    // 2. Spatial region container discovery (`left`, `sidebar`, `right`, `main`).
    const reg = lc(regionRaw || '');
    if (!reg || reg === 'active') return null;
    const W = vw();
    const roots = collectInteractiveRoots();
    const candidates = [];
    for (const root of roots) {
      const all = root.querySelectorAll ? root.querySelectorAll('aside, nav, main, section, div, ul, ol, [role="navigation"], [role="complementary"], [role="main"], [role="listbox"], [role="tree"]') : [];
      for (const el of all) {
        if (!isAlive(el) || !isScrollableAxis(el, horizontal)) continue;
        const r = el.getBoundingClientRect();
        if (r.width < 48 || r.height < 48) continue;
        const cxRel = (r.left + r.width * 0.5) / W;
        const wRatio = r.width / W;
        const tag = el.tagName;
        const role = lc(el.getAttribute('role') || '');
        const isSidebarLike = tag === 'ASIDE' || tag === 'NAV' || role === 'navigation' || role === 'complementary';
        if (reg === 'left' || reg === 'sidebar') {
          if (cxRel <= 0.46 && wRatio <= 0.68) {
            const bonus = isSidebarLike ? 250000 : 0;
            candidates.push({ el, score: r.width * r.height + (1 - cxRel) * 180000 + bonus });
          }
        } else if (reg === 'right') {
          if (cxRel >= 0.54 && wRatio <= 0.68) {
            candidates.push({ el, score: r.width * r.height + cxRel * 180000 });
          }
        } else if (reg === 'main') {
          if (wRatio >= 0.40 || tag === 'MAIN' || role === 'main') {
            const bonus = (tag === 'MAIN' || role === 'main') ? 300000 : 0;
            candidates.push({ el, score: r.width * r.height + bonus });
          }
        }
      }
    }
    candidates.sort((a, b) => b.score - a.score);
    return candidates.length ? candidates[0].el : null;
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

  const SECRET_LABEL_RE = /(?:^|[^a-z0-9])(?:tokens?|api.?key|secrets?|passwords?|passwd|cvv|cvc|ssn|otp)(?:[^a-z0-9]|$)/i;

  function secretFieldReason(el) {
    if (!el || !el.getAttribute) return '';
    const ty = lc(el.type || '');
    const ac = lc(el.getAttribute('autocomplete') || '');
    if (ty === 'password') return 'password';
    if (ac.includes('cc-') || ac.includes('one-time-code')) return 'payment or one-time-code';
    const parts = [
      el.getAttribute('aria-label'),
      el.getAttribute('placeholder'),
      el.getAttribute('aria-placeholder'),
      el.getAttribute('name'),
      el.getAttribute('data-testid'),
      el.getAttribute('title'),
      el.id,
    ];
    if (el.labels && el.labels.length) {
      for (const l of el.labels) parts.push(l.textContent || '');
    }
    const ids = el.getAttribute('aria-labelledby');
    if (ids) {
      const root = el.getRootNode && el.getRootNode();
      for (const id of ids.split(/\s+/)) {
        const ref = root && root.getElementById ? root.getElementById(id) : null;
        if (ref) parts.push(ref.textContent || '');
      }
    }
    const norm = parts.filter(Boolean).join(' ').replace(/([a-z0-9])([A-Z])/g, '$1 $2');
    if (SECRET_LABEL_RE.test(norm)) return 'secret-labeled';
    return '';
  }

  function guardSecret(el) {
    const reason = secretFieldReason(el);
    if (reason === 'password') throw new Error('refusing to type into a password field: ask the user to enter it');
    if (reason === 'payment or one-time-code') throw new Error('refusing to type into a payment or one-time-code field: ask the user to enter it');
    if (reason) throw new Error('refusing to type into a secret-labeled field: ask the user to enter it');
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
      guardSecret(el);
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
          await waitElementStable(r.el);
          let modalNote = '';
          if (covered(r.el) && s.auto_dismiss_modal !== false) {
            const dismissed = tryDismissBlockingModal(r.el);
            if (dismissed) {
              await new Promise((res) => setTimeout(res, 40));
              modalNote = ` (${dismissed})`;
            }
          }
          const note = covered(r.el) ? ' (note: another element covers it; the click was sent to the element itself)' : '';
          dispatched = true;
          await click(r.el, t === 'double_click' ? 'double' : t === 'right_click' ? 'right' : 'single', stepLabel, !!s.annotate);
          log.push('ok: ' + t + ' ' + label(r) + modalNote + note);
        } else if (t === 'dismiss_dialog') {
          markInjected();
          const dismissed = tryDismissBlockingModal(null);
          if (dismissed) {
            dispatched = true;
            log.push('ok: ' + dismissed);
          } else {
            press(document.activeElement || document.body, 'Escape');
            dispatched = true;
            log.push('ok: dismiss_dialog sent Escape');
          }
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
          const rawAmt = s.amount !== undefined ? Number(s.amount) : 480;
          const amt = rawAmt <= 20 ? rawAmt * 110 : rawAmt;
          markInjected();
          dispatched = true;
          if (r && !s.direction && !s.region) {
            r.el.scrollIntoView({ block: 'center' });
            showAnnotation(r.el, stepLabel, false, !!s.annotate);
            log.push('ok: scrolled to ' + label(r));
          } else {
            const horiz = dir === 'left' || dir === 'right';
            const box = findScrollableContainer(r ? r.el : null, s.region, horiz);
            const dx = dir === 'left' ? -amt : dir === 'right' ? amt : 0;
            const dy = dir === 'up' ? -amt : dir === 'down' ? amt : 0;
            if (box) {
              showAnnotation(box, stepLabel, false, !!s.annotate);
              const before = horiz ? box.scrollLeft : box.scrollTop;
              box.scrollBy(dx, dy);
              box.dispatchEvent(new Event('scroll', { bubbles: true }));
              await new Promise((res) => setTimeout(res, 16));
              const after = horiz ? box.scrollLeft : box.scrollTop;
              const delta = Math.round(after - before);
              const moved = Math.abs(delta) > 0;
              const tagDesc = box.tagName.toLowerCase() + (box.id ? '#' + box.id : '');
              log.push(`ok: scroll ${dir} ${amt}px [region=${s.region || 'container'} <${tagDesc}>] (scrollTop: ${Math.round(before)} -> ${Math.round(after)}, delta=${delta}, moved=${moved})`);
            } else {
              const before = horiz ? window.scrollX : window.scrollY;
              window.scrollBy(dx, dy);
              await new Promise((res) => setTimeout(res, 16));
              const after = horiz ? window.scrollX : window.scrollY;
              const delta = Math.round(after - before);
              log.push(`ok: scroll ${dir} ${amt}px [window] (scrollTop: ${Math.round(before)} -> ${Math.round(after)}, delta=${delta}, moved=${Math.abs(delta) > 0})`);
            }
          }
        } else if (t === 'list_resources') {
          markInjected();
          const container = (s.selector ? findInLiveDom(null, s.selector)?.el : null) ||
            findScrollableContainer(null, s.region || 'left', false) ||
            document;
          const seen = new Map();
          const harvest = () => {
            const links = container.querySelectorAll
              ? Array.from(container.querySelectorAll('a[href], [data-download-url], button[data-filename]'))
              : [];
            for (const a of links) {
              if (!isAlive(a)) continue;
              const rawHref = a.getAttribute('data-download-url') || a.href || '';
              const dlAttr = a.getAttribute('download') || a.getAttribute('data-filename') || '';
              let fname = dlAttr.trim();
              if (!fname && rawHref) {
                try {
                  const u = new URL(rawHref, location.href);
                  fname = decodeURIComponent(u.pathname.split('/').filter(Boolean).pop() || '');
                } catch (e) { /* ignore */ }
              }
              const labelTxt = String(a.innerText || a.textContent || fname || '').replace(/\s+/g, ' ').trim();
              const key = (fname || rawHref || labelTxt).toLowerCase();
              if (!key || seen.has(key)) continue;
              seen.set(key, { name: labelTxt, filename: fname || labelTxt, href: rawHref });
            }
          };
          harvest();
          if (container !== document && isScrollableAxis(container, false) && s.auto_scroll !== false) {
            for (let pass = 0; pass < 8; pass++) {
              const prev = container.scrollTop;
              container.scrollBy(0, Math.max(240, container.clientHeight * 0.8));
              container.dispatchEvent(new Event('scroll', { bubbles: true }));
              await new Promise((res) => setTimeout(res, 25));
              harvest();
              if (Math.abs(container.scrollTop - prev) < 2) break;
            }
          }
          const list = [...seen.values()];
          extracted[String(s.save_as || 'resources')] = JSON.stringify(list);
          log.push(`ok: list_resources found ${list.length} item(s)`);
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
    cleanupActionOverlay();
  }
}

export function setGuideOverlay(cues, ttlMs, expectedOrigin) {
  if (expectedOrigin && location.origin !== expectedOrigin) {
    throw new Error('tab navigated before guide overlay');
  }
  const SVG_NS = 'http://www.w3.org/2000/svg';
  const clampedTtl = Number.isFinite(Number(ttlMs)) && Number(ttlMs) > 0
    ? Math.min(Math.max(Math.round(Number(ttlMs)), 500), 60000)
    : 15000;
  const clampCoord = (v) => (Number.isFinite(Number(v)) ? Math.max(-10000, Math.min(10000, Math.round(Number(v)))) : 0);
  const clampSize = (v) => (Number.isFinite(Number(v)) ? Math.max(0, Math.min(10000, Math.round(Number(v)))) : 0);
  const cut = (s, n) => {
    const str = String(s ?? '');
    return str.length > n ? str.slice(0, n - 1) + '…' : str;
  };
  const safeColor = (c, fallback = '#2F6BFF') => {
    if (Array.isArray(c) && c.length === 3 && c.every((n) => Number.isFinite(Number(n)))) {
      const rgb = c.map((n) => Math.max(0, Math.min(255, Math.round(Number(n)))));
      return `rgb(${rgb[0]},${rgb[1]},${rgb[2]})`;
    }
    if (typeof c === 'string' && /^#[0-9a-fA-F]{3}([0-9a-fA-F]{3})?$/.test(c.trim())) {
      return c.trim();
    }
    return fallback;
  };

  function teardownGuide() {
    try {
      const ui = globalThis.__fastuseOverlay;
      if (!ui) return;
      if (ui.guideTimer) {
        clearTimeout(ui.guideTimer);
        ui.guideTimer = null;
      }
      if (ui.guideLayer) {
        while (ui.guideLayer.firstChild) ui.guideLayer.removeChild(ui.guideLayer.firstChild);
      }
      ui.guideActive = false;
      if (!ui.actionActive && !globalThis.__fastuseActionsRunning) {
        if (ui.timer) clearTimeout(ui.timer);
        if (ui.host?.isConnected) ui.host.remove();
        document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
        globalThis.__fastuseOverlay = null;
      }
    } catch (e) { /* ignore */ }
  }

  const list = Array.isArray(cues) ? cues.slice(0, 24) : [];
  if (!list.length) {
    teardownGuide();
    return { ok: true, count: 0, ttl_ms: clampedTtl };
  }

  if (!globalThis.__fastusePagehideHooked) {
    globalThis.__fastusePagehideHooked = true;
    window.addEventListener('pagehide', () => {
      try {
        const ui = globalThis.__fastuseOverlay;
        if (ui?.timer) clearTimeout(ui.timer);
        if (ui?.guideTimer) clearTimeout(ui.guideTimer);
        if (ui?.host?.isConnected) ui.host.remove();
        document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
        globalThis.__fastuseOverlay = null;
      } catch (e) { /* ignore */ }
    });
  }

  let ui = globalThis.__fastuseOverlay;
  if (!ui || !ui.host || !ui.host.isConnected || !ui.root) {
    const host = document.createElement('div');
    host.setAttribute('data-fastuse-overlay', '1');
    host.setAttribute('aria-hidden', 'true');
    host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;overflow:hidden;';
    const root = host.attachShadow({ mode: 'closed' });
    const style = document.createElement('style');
    style.textContent = [
      '.frame{position:fixed;inset:0;pointer-events:none;box-shadow:inset 0 0 28px rgba(47,107,255,0.42),inset 0 0 2px rgba(47,107,255,0.85);transition:opacity .2s ease;opacity:0;}',
      '.pill{position:fixed;top:10px;left:50%;transform:translateX(-50%);background:rgba(29,66,158,0.92);border:1px solid rgba(151,181,255,0.65);color:#fff;font:600 12px/28px system-ui,-apple-system,sans-serif;padding:0 16px;border-radius:999px;box-shadow:0 4px 14px rgba(0,0,0,0.22);white-space:nowrap;}',
      '.box{position:fixed;pointer-events:none;border:2px solid #2F6BFF;background:rgba(47,107,255,0.10);border-radius:6px;box-shadow:0 0 0 2px rgba(255,255,255,0.7);opacity:0;transition:all .12s ease;}',
      '.tag{position:fixed;pointer-events:none;background:#1D429E;color:#fff;font:600 11px/18px system-ui,-apple-system,sans-serif;padding:0 7px;border-radius:4px;opacity:0;white-space:nowrap;}',
      '.cur{position:fixed;left:0;top:0;width:28px;height:28px;pointer-events:none;opacity:0;transition:transform .14s cubic-bezier(.22,1,.36,1),opacity .2s ease;filter:drop-shadow(0 2px 5px rgba(47,107,255,0.55));}',
      '.ring{position:fixed;left:0;top:0;width:26px;height:26px;margin:-13px 0 0 -13px;border:2px solid #2F6BFF;border-radius:50%;opacity:0;pointer-events:none;}',
      '.ring.pop{animation:fu-pop .28s ease-out;}',
      '.fu-guide{position:fixed;inset:0;pointer-events:none;overflow:hidden;}',
      '.fu-svg{position:fixed;inset:0;width:100%;height:100%;pointer-events:none;overflow:visible;}',
      '.fu-pin{position:fixed;transform:translate(-50%,-50%);min-width:24px;height:24px;padding:0 6px;border-radius:999px;background:#2F6BFF;border:2px solid #fff;color:#fff;font:700 12px/20px system-ui,-apple-system,sans-serif;text-align:center;box-shadow:0 3px 10px rgba(0,0,0,0.28);pointer-events:none;}',
      '.fu-pill{position:fixed;max-width:280px;background:rgba(15,23,42,0.92);border:1px solid rgba(151,181,255,0.65);color:#fff;font:600 12px/1.35 system-ui,-apple-system,sans-serif;padding:5px 10px;border-radius:8px;box-shadow:0 4px 14px rgba(0,0,0,0.26);pointer-events:none;word-break:break-word;}',
      '@keyframes fu-pop{0%{transform:translate(var(--x),var(--y)) scale(.35);opacity:.85;}100%{transform:translate(var(--x),var(--y)) scale(1.45);opacity:0;}}',
      '@keyframes fu-pulse{0%,100%{opacity:.95;}50%{opacity:.4;}}',
      '.fu-pulse{animation:fu-pulse 1.3s ease-in-out infinite;}',
    ].join('');
    const guideLayer = document.createElement('div');
    guideLayer.className = 'fu-guide';
    root.appendChild(style);
    root.appendChild(guideLayer);
    (document.documentElement || document.body).appendChild(host);
    ui = globalThis.__fastuseOverlay = {
      host,
      root,
      guideLayer,
      guideActive: false,
      guideTimer: null,
      actionActive: false,
      timer: null,
    };
  }
  if (!ui.guideLayer) {
    const guideLayer = document.createElement('div');
    guideLayer.className = 'fu-guide';
    ui.root.appendChild(guideLayer);
    ui.guideLayer = guideLayer;
  }

  while (ui.guideLayer.firstChild) ui.guideLayer.removeChild(ui.guideLayer.firstChild);
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('class', 'fu-svg');
  svg.setAttribute('aria-hidden', 'true');
  ui.guideLayer.appendChild(svg);

  function addPill(x, y, text, color) {
    const pill = document.createElement('div');
    pill.className = 'fu-pill';
    pill.style.left = `${Math.max(4, clampCoord(x))}px`;
    pill.style.top = `${Math.max(4, clampCoord(y))}px`;
    if (color) pill.style.borderColor = color;
    pill.textContent = cut(text, 160);
    ui.guideLayer.appendChild(pill);
  }

  function normalizeCue(raw) {
    if (!raw || typeof raw !== 'object') return null;
    if (typeof raw.type === 'string') return { ...raw, type: raw.type.toLowerCase() };
    if (typeof raw.kind === 'string') return { ...raw, type: raw.kind.toLowerCase() };
    for (const k of ['Halo', 'Arrow', 'Pin', 'Path', 'Pill']) {
      if (raw[k] && typeof raw[k] === 'object') return { ...raw[k], type: k.toLowerCase() };
    }
    return null;
  }

  let rendered = 0;
  for (const raw of list) {
    const cue = normalizeCue(raw);
    if (!cue) continue;
    const color = safeColor(cue.color, '#2F6BFF');
    if (cue.type === 'halo' && Array.isArray(cue.rect) && cue.rect.length === 4) {
      const [x, y, w, h] = cue.rect;
      const rect = document.createElementNS(SVG_NS, 'rect');
      rect.setAttribute('x', String(clampCoord(x)));
      rect.setAttribute('y', String(clampCoord(y)));
      rect.setAttribute('width', String(clampSize(w)));
      rect.setAttribute('height', String(clampSize(h)));
      rect.setAttribute('rx', '8');
      rect.setAttribute('fill', 'none');
      rect.setAttribute('stroke', color);
      rect.setAttribute('stroke-width', '3');
      if (cue.pulse) rect.setAttribute('class', 'fu-pulse');
      svg.appendChild(rect);
      rendered++;
    } else if (cue.type === 'arrow' && Array.isArray(cue.from) && cue.from.length === 2 && Array.isArray(cue.to) && cue.to.length === 2) {
      const x1 = clampCoord(cue.from[0]);
      const y1 = clampCoord(cue.from[1]);
      const x2 = clampCoord(cue.to[0]);
      const y2 = clampCoord(cue.to[1]);
      const line = document.createElementNS(SVG_NS, 'line');
      line.setAttribute('x1', String(x1));
      line.setAttribute('y1', String(y1));
      line.setAttribute('x2', String(x2));
      line.setAttribute('y2', String(y2));
      line.setAttribute('stroke', color);
      line.setAttribute('stroke-width', '3');
      line.setAttribute('stroke-linecap', 'round');
      svg.appendChild(line);
      const ang = Math.atan2(y2 - y1, x2 - x1);
      const headLen = 11;
      const ax = Math.round(x2 - headLen * Math.cos(ang - Math.PI / 6));
      const ay = Math.round(y2 - headLen * Math.sin(ang - Math.PI / 6));
      const bx = Math.round(x2 - headLen * Math.cos(ang + Math.PI / 6));
      const by = Math.round(y2 - headLen * Math.sin(ang + Math.PI / 6));
      const head = document.createElementNS(SVG_NS, 'polygon');
      head.setAttribute('points', `${x2},${y2} ${ax},${ay} ${bx},${by}`);
      head.setAttribute('fill', color);
      svg.appendChild(head);
      if (cue.label) addPill((x1 + x2) / 2 + 8, (y1 + y2) / 2 - 14, cue.label, color);
      rendered++;
    } else if (cue.type === 'path' && Array.isArray(cue.points) && cue.points.length >= 2) {
      const pts = cue.points
        .slice(0, 128)
        .filter((pt) => Array.isArray(pt) && pt.length === 2)
        .map((pt) => `${clampCoord(pt[0])},${clampCoord(pt[1])}`);
      if (pts.length >= 2) {
        const poly = document.createElementNS(SVG_NS, 'polyline');
        poly.setAttribute('points', pts.join(' '));
        poly.setAttribute('fill', 'none');
        poly.setAttribute('stroke', color);
        poly.setAttribute('stroke-width', '3');
        poly.setAttribute('stroke-linecap', 'round');
        poly.setAttribute('stroke-linejoin', 'round');
        svg.appendChild(poly);
        rendered++;
      }
    } else if (cue.type === 'pin' && Array.isArray(cue.pos) && cue.pos.length === 2) {
      const px = clampCoord(cue.pos[0]);
      const py = clampCoord(cue.pos[1]);
      const pin = document.createElement('div');
      pin.className = 'fu-pin';
      pin.style.left = `${px}px`;
      pin.style.top = `${py}px`;
      pin.style.background = color;
      pin.textContent = String(Number.isFinite(Number(cue.index)) ? Math.round(Number(cue.index)) : rendered + 1);
      ui.guideLayer.appendChild(pin);
      if (cue.label) addPill(px + 16, py - 12, cue.label, color);
      rendered++;
    } else if (cue.type === 'pill' && Array.isArray(cue.pos) && cue.pos.length === 2 && cue.text) {
      addPill(cue.pos[0], cue.pos[1], cue.text, color);
      rendered++;
    }
  }

  if (ui.guideTimer) clearTimeout(ui.guideTimer);
  ui.guideActive = rendered > 0;
  if (rendered > 0) {
    ui.guideTimer = setTimeout(teardownGuide, clampedTtl);
  } else {
    teardownGuide();
  }
  return { ok: true, count: rendered, ttl_ms: clampedTtl };
}

export function clearGuideOverlay() {
  try {
    const ui = globalThis.__fastuseOverlay;
    if (!ui) return { ok: true, cleared: false };
    if (ui.guideTimer) {
      clearTimeout(ui.guideTimer);
      ui.guideTimer = null;
    }
    if (ui.guideLayer) {
      while (ui.guideLayer.firstChild) ui.guideLayer.removeChild(ui.guideLayer.firstChild);
    }
    ui.guideActive = false;
    if (!ui.actionActive && !globalThis.__fastuseActionsRunning) {
      if (ui.timer) clearTimeout(ui.timer);
      if (ui.host?.isConnected) ui.host.remove();
      document.querySelectorAll('[data-fastuse-overlay]').forEach((el) => el.remove());
      globalThis.__fastuseOverlay = null;
    }
    return { ok: true, cleared: true };
  } catch (e) {
    return { ok: false, cleared: false };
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
  const SECRET_LABEL_RE = /(?:^|[^a-z0-9])(?:tokens?|api.?key|secrets?|passwords?|passwd|cvv|cvc|ssn|otp)(?:[^a-z0-9]|$)/i;
  const isSecretInput = (el) => {
    if (!el || !el.getAttribute) return false;
    const ty = String(el.type || '').toLowerCase();
    const ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
    if (ty === 'password' || ac.includes('cc-') || ac.includes('one-time-code')) return true;
    const parts = [
      el.getAttribute('aria-label'),
      el.getAttribute('placeholder'),
      el.getAttribute('aria-placeholder'),
      el.getAttribute('name'),
      el.getAttribute('data-testid'),
      el.getAttribute('title'),
      el.id,
    ];
    if (el.labels && el.labels.length) {
      for (const l of el.labels) parts.push(l.textContent || '');
    }
    const ids = el.getAttribute('aria-labelledby');
    if (ids) {
      const root = el.getRootNode && el.getRootNode();
      for (const id of ids.split(/\s+/)) {
        const ref = root && root.getElementById ? root.getElementById(id) : null;
        if (ref) parts.push(ref.textContent || '');
      }
    }
    const norm = parts.filter(Boolean).join(' ').replace(/([a-z0-9])([A-Z])/g, '$1 $2');
    return SECRET_LABEL_RE.test(norm);
  };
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
      if (isSecretInput(el)) return;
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
