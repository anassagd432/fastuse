// Reads a page into the compact text tree fastuse uses everywhere:
//   - [N] Role "name" value="..." id=x @(left,top,w,h)      ([N] and @ only for things the agent can act on)
// The elements and their names stay in this frame (globalThis.__fastuse) so actions.js can resolve [N].
// readPage is injected with chrome.scripting.executeScript({func: readPage}), so it must be
// completely self-contained: it may not use anything defined outside its own body.

export function readPage(opts) {
  if (opts.expectedOrigin && location.origin !== opts.expectedOrigin) throw new Error('tab navigated before observation');
  const t0 = performance.now();
  if (!globalThis.__fastuseNavHooked) {
    globalThis.__fastuseNavHooked = true;
    globalThis.__fastuseNavSeq = 0;
    const bumpNav = () => { globalThis.__fastuseNavSeq = (globalThis.__fastuseNavSeq || 0) + 1; };
    window.addEventListener('popstate', bumpNav, true);
    window.addEventListener('hashchange', bumpNav, true);
    try {
      const origPush = history.pushState.bind(history);
      history.pushState = (...a) => { bumpNav(); return origPush(...a); };
      const origReplace = history.replaceState.bind(history);
      history.replaceState = (...a) => { bumpNav(); return origReplace(...a); };
    } catch (e) { /* ignore */ }
  }
  if (!globalThis.__fastuseDomHooked) {
    globalThis.__fastuseDomHooked = true;
    globalThis.__fastuseDomRev = 0;
    let queued = false;
    try {
      const mo = new MutationObserver((records) => {
        if (queued) return;
        for (const r of records) {
          const tgt = r.target && r.target.nodeType === 1 ? r.target : r.target?.parentElement;
          if (tgt && tgt.closest && tgt.closest('[data-fastuse-overlay]')) continue;
          queued = true;
          queueMicrotask(() => {
            queued = false;
            globalThis.__fastuseDomRev = (globalThis.__fastuseDomRev || 0) + 1;
          });
          return;
        }
      });
      if (document.documentElement) {
        mo.observe(document.documentElement, {
          childList: true,
          subtree: true,
          attributes: true,
          attributeFilter: ['id', 'name', 'role', 'href', 'disabled', 'hidden', 'aria-hidden', 'aria-disabled'],
        });
      }
    } catch (e) { /* ignore */ }
  }
  const max = Math.max(10, Math.min(opts.max || 80, 1000));
  const scanCap = Math.min(Math.max(max * 12, 800), 3000);
  const withText = !!opts.text;
  const queryRaw = (opts.query || opts.filter || '').trim().toLowerCase();
  const queryTerms = queryRaw ? queryRaw.split('|').map((s) => s.trim()).filter(Boolean) : [];
  const refs = [];
  const meta = [];
  const rows = [];
  const items = [];
  let truncated = false;
  let interactive = 0;

  const vw = window.innerWidth || 1280;
  const vh = window.innerHeight || 800;
  const SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'META', 'LINK', 'BR', 'WBR']);
  const ACTION_ROLES = new Set([
    'button', 'link', 'checkbox', 'radio', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option',
    'switch', 'combobox', 'textbox', 'searchbox', 'slider', 'spinbutton', 'treeitem',
  ]);
  const ROLE_LABEL = {
    button: 'Button', link: 'Link', checkbox: 'Checkbox', radio: 'Radio', tab: 'Tab', menuitem: 'MenuItem',
    menuitemcheckbox: 'MenuItem', menuitemradio: 'MenuItem', option: 'Option', switch: 'Switch', combobox: 'Combobox',
    textbox: 'Textbox', searchbox: 'Textbox', slider: 'Slider', spinbutton: 'Spinbutton', treeitem: 'TreeItem',
  };
  const LANDMARK = {
    MAIN: 'Main', NAV: 'Navigation', HEADER: 'Header', FOOTER: 'Footer', ASIDE: 'Aside', FORM: 'Form',
    DIALOG: 'Dialog', SECTION: '', ARTICLE: 'Article',
  };
  const TEXT_TAGS = new Set(['P', 'LI', 'TD', 'TH', 'DT', 'DD', 'FIGCAPTION', 'BLOCKQUOTE', 'PRE', 'SUMMARY', 'LABEL']);
  const txt = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const cut = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);
  const rectInView = (r) => r.bottom >= -20 && r.top <= vh + 20 && r.right >= 0 && r.left <= vw;

  function visible(el) {
    try {
      if (!el.checkVisibility || el.checkVisibility({ checkVisibilityCSS: true })) return true;
      const cs = getComputedStyle(el);
      return cs.display === 'contents' && cs.visibility !== 'hidden' && cs.opacity !== '0';
    } catch (e) {
      return true;
    }
  }

  function roleOf(el) {
    const r = (el.getAttribute('role') || '').split(/\s+/)[0].toLowerCase();
    if (r && ACTION_ROLES.has(r)) return r;
    const t = el.tagName;
    if (t === 'A') return el.hasAttribute('href') ? 'link' : (el.hasAttribute('onclick') ? 'button' : '');
    if (t === 'BUTTON' || t === 'SUMMARY') return 'button';
    if (t === 'SELECT') return 'combobox';
    if (t === 'TEXTAREA') return 'textbox';
    if (t === 'INPUT') {
      const ty = (el.type || 'text').toLowerCase();
      if (ty === 'hidden') return '';
      if (ty === 'checkbox') return 'checkbox';
      if (ty === 'radio') return 'radio';
      if (ty === 'range') return 'slider';
      if (ty === 'number') return 'spinbutton';
      if (['button', 'submit', 'reset', 'image', 'file', 'color'].includes(ty)) return 'button';
      return 'textbox';
    }
    if (el.isContentEditable && el.parentElement && !el.parentElement.isContentEditable) return 'textbox';
    if (el.hasAttribute('onclick')) return 'button';
    return '';
  }

  function nameOf(el, role) {
    let n = el.getAttribute('aria-label');
    if (!n) {
      const ids = el.getAttribute('aria-labelledby');
      if (ids) {
        n = ids.split(/\s+/).map((i) => {
          const e = el.getRootNode().getElementById ? el.getRootNode().getElementById(i) : null;
          return e ? e.textContent : '';
        }).join(' ');
      }
    }
    if (!n && el.labels && el.labels.length) n = Array.from(el.labels).map((l) => l.textContent).join(' ');
    const tag = el.tagName;
    if (!n && tag === 'INPUT') {
      const ty = (el.type || '').toLowerCase();
      if (['button', 'submit', 'reset'].includes(ty)) n = el.value;
      else if (ty === 'image') n = el.alt;
    }
    if (!n && (role === 'textbox' || role === 'combobox' || role === 'searchbox')) {
      n = el.getAttribute('placeholder') || el.getAttribute('aria-placeholder');
      if (!n && el.previousElementSibling && el.previousElementSibling.tagName === 'LABEL') {
        n = el.previousElementSibling.textContent;
      }
    }
    if (!n) n = el.getAttribute('title');
    if (!n && tag !== 'INPUT' && tag !== 'SELECT' && tag !== 'TEXTAREA') {
      n = el.textContent;
      if (!txt(n)) {
        const img = el.querySelector('img[alt]');
        if (img) n = img.getAttribute('alt');
        else {
          const t = el.querySelector('svg title');
          if (t) n = t.textContent;
        }
      }
    }
    n = txt(n);
    if (!n) {
      // last resorts so a model never gets a nameless element
      if (tag === 'A') {
        try { n = new URL(el.href, location.href).pathname.split('/').filter(Boolean).pop() || ''; } catch (e) { /* ignore */ }
      }
      if (!n) n = el.getAttribute('name') || el.id || '';
    }
    return cut(n, 80);
  }

  const SECRET_LABEL_RE = /(?:^|[^a-z0-9])(?:tokens?|api.?key|secrets?|passwords?|passwd|cvv|cvc|ssn|otp)(?:[^a-z0-9]|$)/i;

  function isSecretField(el) {
    if (!el || !el.getAttribute) return false;
    const ty = (el.type || '').toLowerCase();
    if (ty === 'password') return true;
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac.includes('cc-') || ac.includes('one-time-code')) return true;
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
  }

  function valueOf(el, role) {
    const t = el.tagName;
    if (t === 'INPUT') {
      const ty = (el.type || 'text').toLowerCase();
      if (ty === 'checkbox' || ty === 'radio') return el.checked ? 'checked' : '';
      if (['button', 'submit', 'reset', 'image'].includes(ty)) return '';
      if (isSecretField(el)) return el.value ? '(hidden)' : '';
      return cut(el.value || '', 100);
    }
    if (t === 'TEXTAREA') {
      if (isSecretField(el)) return el.value ? '(hidden)' : '';
      return cut(el.value || '', 100);
    }
    if (t === 'SELECT') return cut(Array.from(el.selectedOptions || []).map((o) => o.text).join(', '), 100);
    if (role === 'checkbox' || role === 'radio' || role === 'switch' || role === 'tab' || role === 'option') {
      const c = el.getAttribute('aria-checked') || el.getAttribute('aria-selected');
      return c === 'true' ? 'checked' : '';
    }
    if (el.isContentEditable) {
      if (isSecretField(el)) return txt(el.textContent) ? '(hidden)' : '';
      return cut(txt(el.textContent), 100);
    }
    return '';
  }

  function walk(node, depth, ox, oy, region) {
    for (let el = node.firstElementChild; el; el = el.nextElementSibling) {
      if (items.length >= scanCap) {
        truncated = true;
        return;
      }
      visit(el, depth, ox, oy, region);
    }
  }

  function visit(el, depth, ox, oy, region) {
    const tag = el.tagName;
    if (SKIP.has(tag) || el.hasAttribute('hidden') || el.getAttribute('aria-hidden') === 'true') return;
    if (!visible(el)) return;

    let reg = region;
    const rawRole = (el.getAttribute('role') || '').toLowerCase();
    if (tag === 'DIALOG' || rawRole === 'dialog' || rawRole === 'alertdialog') reg = 0;
    else if (tag === 'MAIN' || rawRole === 'main' || tag === 'ARTICLE' || rawRole === 'article') reg = 1;
    else if (reg !== 0 && (tag === 'ASIDE' || tag === 'NAV' || rawRole === 'navigation' || rawRole === 'complementary')) reg = 2;

    const role = roleOf(el);
    if (role) {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) {
        const name = nameOf(el, role);
        const value = valueOf(el, role);
        const exp = el.getAttribute('aria-expanded');
        const flagList = [];
        if (el.disabled || el.getAttribute('aria-disabled') === 'true') flagList.push('disabled');
        if (exp === 'true') flagList.push('expanded');
        else if (exp === 'false') flagList.push('collapsed');
        const flags = flagList.join(' ');
        const id = el.id || el.getAttribute('data-testid') || el.getAttribute('name') || '';
        const isInput = role === 'textbox' || role === 'searchbox' || role === 'combobox';
        items.push({
          act: true,
          el,
          inView: rectInView({ left: r.left + ox, top: r.top + oy, right: r.right + ox, bottom: r.bottom + oy }),
          prio: reg === 0 || isInput ? 0 : reg,
          depth,
          role: ROLE_LABEL[role] || role,
          name,
          value,
          id: id !== name ? id : '',
          rect: [Math.round(r.left + ox), Math.round(r.top + oy), Math.round(r.width), Math.round(r.height)],
          flags,
        });
      }
      if (tag === 'A' || tag === 'BUTTON' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'INPUT') return;
    }

    let d = depth;
    if (/^H[1-6]$/.test(tag)) {
      const t = cut(txt(el.textContent), 100);
      if (t) {
        const r = el.getBoundingClientRect();
        items.push({ act: false, inView: rectInView(r), prio: reg, depth, role: 'Heading[' + tag[1] + ']', name: t, value: '', id: '', rect: null, flags: '' });
      }
    } else if (LANDMARK[tag] !== undefined || rawRole === 'dialog' || rawRole === 'article') {
      const label = LANDMARK[tag] || (rawRole === 'dialog' ? 'Dialog' : rawRole === 'article' ? 'Article' : '');
      const aria = el.getAttribute('aria-label') || '';
      const isArticle = tag === 'ARTICLE' || rawRole === 'article';
      const summary = isArticle ? cut(txt(aria || el.innerText || el.textContent), 180) : cut(txt(aria), 60);
      if (label && (tag !== 'SECTION' || aria)) {
        const r = el.getBoundingClientRect();
        items.push({ act: false, inView: rectInView(r), prio: isArticle ? 1 : reg, depth, role: label, name: summary, value: '', id: '', rect: null, flags: '' });
        d = depth + 1;
      }
    } else if (withText && TEXT_TAGS.has(tag)) {
      const t = cut(txt(el.textContent), 120);
      if (t) {
        const r = el.getBoundingClientRect();
        items.push({ act: false, inView: rectInView(r), prio: reg, depth, role: 'Text', name: t, value: '', id: '', rect: null, flags: '' });
      }
    } else if (tag === 'IMG' && withText) {
      const a = txt(el.getAttribute('alt'));
      if (a) {
        const r = el.getBoundingClientRect();
        items.push({ act: false, inView: rectInView(r), prio: reg, depth, role: 'Image', name: cut(a, 80), value: '', id: '', rect: null, flags: '' });
      }
    }

    if (tag === 'IFRAME' || tag === 'FRAME') {
      let doc = null;
      try { doc = el.contentDocument; } catch (e) { doc = null; }
      if (doc && doc.body) {
        const fr = el.getBoundingClientRect();
        items.push({ act: false, inView: rectInView(fr), prio: reg, depth: d, role: 'Frame', name: cut(el.title || el.name || '', 60), value: '', id: '', rect: null, flags: '' });
        walk(doc.body, d + 1, ox + fr.left, oy + fr.top, reg);
      } else {
        let host = '';
        try { host = new URL(el.src, location.href).host; } catch (e) { /* ignore */ }
        items.push({ act: false, inView: true, prio: reg, depth: d, role: 'Frame', name: cut(el.title || host, 60), value: '', id: '', rect: null, flags: 'cross-origin' });
      }
      return;
    }
    if (el.shadowRoot) walk(el.shadowRoot, d, ox, oy, reg);
    walk(el, d, ox, oy, reg);
  }

  walk(document.documentElement, 0, 0, 0, 1);

  let pool = items;
  if (queryTerms.length) {
    pool = items.filter((it) => {
      const hay = ((it.role || '') + ' ' + (it.name || '') + ' ' + (it.value || '') + ' ' + (it.id || '')).toLowerCase();
      return queryTerms.some((q) => hay.includes(q));
    });
  }

  let selected = pool;
  if (pool.length > max) {
    truncated = true;
    const buckets = [
      pool.filter((x) => x.inView && x.prio === 0),
      pool.filter((x) => x.inView && x.prio === 1),
      pool.filter((x) => x.inView && x.prio === 2),
      pool.filter((x) => !x.inView && x.prio === 0),
      pool.filter((x) => !x.inView && x.prio === 1),
      pool.filter((x) => !x.inView && x.prio === 2),
    ];
    const picked = new Set();
    for (const b of buckets) {
      for (const it of b) {
        if (picked.size >= max) break;
        picked.add(it);
      }
      if (picked.size >= max) break;
    }
    selected = pool.filter((it) => picked.has(it));
  }

  const seenEls = new Set();
  for (const it of selected) {
    let idx = null;
    if (it.act) {
      idx = refs.length;
      refs.push(it.el);
      meta.push({ role: it.role, name: it.name, id: it.id || it.name, tag: it.el.tagName });
      seenEls.add(it.el);
      interactive++;
    }
    let s = '  '.repeat(it.depth) + '- ';
    if (idx !== null) s += '[' + idx + '] ';
    s += it.role;
    if (it.name) s += ' "' + it.name.replace(/"/g, "'") + '"';
    if (it.value) s += ' value="' + it.value.replace(/"/g, "'") + '"';
    if (it.flags) s += ' ' + it.flags;
    if (it.id) s += ' id=' + it.id;
    if (it.rect) s += ' @(' + it.rect.join(',') + ')';
    rows.push(s);
  }

  // Also register off-display interactive elements in globalThis.__fastuse so actions.js can resolve
  // any button/input on the page by name even when truncated from the text output.
  for (const it of items) {
    if (it.act && !seenEls.has(it.el)) {
      refs.push(it.el);
      meta.push({ role: it.role, name: it.name, id: it.id || it.name, tag: it.el.tagName });
      seenEls.add(it.el);
    }
  }

  // the isolated world of this frame keeps the elements so later calls can act on [N] or by name
  globalThis.__fastuse = {
    snap: opts.snap || '',
    url: location.href,
    navSeq: globalThis.__fastuseNavSeq || 0,
    domRev: globalThis.__fastuseDomRev || 0,
    refs,
    meta,
  };

  const de = document.documentElement;
  return {
    url: location.href,
    title: document.title,
    visibility: document.visibilityState || 'unknown',
    viewport: { w: vw, h: vh, scrollX: Math.round(window.scrollX), scrollY: Math.round(window.scrollY), pageH: de.scrollHeight },
    count: interactive,
    rows: rows.length,
    truncated,
    dom_rev: globalThis.__fastuseDomRev || 0,
    text: rows.join('\n'),
    ms: Math.round((performance.now() - t0) * 10) / 10,
  };
}
