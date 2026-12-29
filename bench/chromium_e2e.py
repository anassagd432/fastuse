#!/usr/bin/env python3
"""
FastUse v0.2 — Live Chromium V8 DOM & MV3 Extension E2E Verification Harness.

Launches a real disposable Chromium instance (via Playwright persistent context in a temporary
profile directory — never touching personal Brave/Chrome/Edge profiles) with the actual
unpacked FastUse MV3 extension loaded (`extension/`), and executes the real `actions.js` &
`reader.js` functions directly inside Chromium's V8 engine against a live local HTTP app with:
  1. Multi-tab ordering inside a real Chromium window (first tab index=0, last tab index=-1)
  2. Real CSS nested overflow-y sidebar (`<aside#course-sidebar>`) vs tall `<main>` page
     verifying `region: "left"` scrolls `#course-sidebar.scrollTop` while `window.scrollY == 0`
  3. Real Shadow DOM nested scrollable panel & Shadow DOM interactive button
  4. Real blocking modal (`role="dialog" aria-modal="true"`) auto-dismissed by `runSteps`
  5. Real layout-shift stability wait (`waitElementStable`) + semantic fallback click
  6. Real `list_resources` course resource harvester on the live rendered DOM

Usage:
  python bench/chromium_e2e.py [--json-out chromium_e2e_report.json]
"""

import argparse
import http.server
import json
import shutil
import socketserver
import sys
import tempfile
import threading
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

COURSE_HTML = """<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>FastUse Live Course Fixture</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; font-family: system-ui, sans-serif; }
    body { display: flex; min-height: 2400px; background: #0f172a; color: #e2e8f0; }
    aside#course-sidebar {
      width: 300px;
      height: 260px;
      overflow-y: auto;
      border-right: 1px solid #334155;
      padding: 12px;
      position: fixed;
      top: 0;
      left: 0;
      background: #111827;
    }
    aside#course-sidebar a {
      display: block;
      padding: 10px 8px;
      margin-bottom: 6px;
      background: #1e293b;
      color: #93c5fd;
      text-decoration: none;
      border-radius: 6px;
    }
    main#course-main {
      margin-left: 320px;
      padding: 24px;
      width: calc(100% - 340px);
    }
    .modal-backdrop {
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.72);
      display: none;
      align-items: center;
      justify-content: center;
      z-index: 9999;
    }
    .modal-backdrop.open { display: flex; }
    .modal-box {
      background: #1e293b;
      padding: 24px;
      border-radius: 10px;
      border: 1px solid #475569;
    }
    button {
      padding: 10px 16px;
      border-radius: 6px;
      border: none;
      background: #2f6bff;
      color: #ffffff;
      cursor: pointer;
      margin: 6px;
    }
  </style>
</head>
<body>
  <aside id="course-sidebar" aria-label="Course Sidebar">
    <h3>Course Modules & Resources</h3>
    <div id="sidebar-items"></div>
  </aside>

  <main id="course-main">
    <h1>FastUse v0.2 Real Chromium V8 Test Page</h1>
    <p id="status-log">ready</p>
    <button id="download-cert-btn">Download Certificate</button>
    <button id="shift-layout-btn">Shift Layout</button>
    <div id="shadow-host" style="margin-top: 24px;"></div>
    <div style="height: 1800px; margin-top: 40px;">Tall main content spacer</div>
  </main>

  <div id="promo-modal" class="modal-backdrop" role="dialog" aria-modal="true" aria-label="Promo Modal">
    <div class="modal-box">
      <h2>Unexpected Preview Dialog</h2>
      <p>Blocking content behind modal</p>
      <button id="modal-dismiss-btn">Dismiss</button>
    </div>
  </div>

  <script>
    const list = document.getElementById('sidebar-items');
    for (let i = 1; i <= 24; i++) {
      const a = document.createElement('a');
      a.href = `/files/module-${String(i).padStart(2, '0')}.pdf`;
      a.download = `module-${String(i).padStart(2, '0')}.pdf`;
      a.textContent = `Module ${i} — Download PDF`;
      list.appendChild(a);
    }
    const extras = [
      ['skill-03-parallel.zip', 'Skill 03 Parallel Pack'],
      ['skill-04-memory.zip', 'Skill 04 Memory Pack'],
      ['skill-04-memory (1).zip', 'Skill 04 Memory Copy'],
    ];
    for (const [fn, label] of extras) {
      const a = document.createElement('a');
      a.href = `/files/${encodeURIComponent(fn)}`;
      a.download = fn;
      a.textContent = label;
      list.appendChild(a);
    }

    document.getElementById('download-cert-btn').addEventListener('click', () => {
      document.getElementById('status-log').textContent = 'cert_clicked';
    });
    document.getElementById('modal-dismiss-btn').addEventListener('click', () => {
      document.getElementById('promo-modal').classList.remove('open');
      document.getElementById('status-log').textContent = 'modal_dismissed';
    });
    window.openTestModal = () => {
      document.getElementById('promo-modal').classList.add('open');
    };
    window.shiftLayout = () => {
      const btn = document.getElementById('download-cert-btn');
      btn.style.marginLeft = '220px';
      btn.style.marginTop = '80px';
    };

    // Real open Shadow DOM with scrollable container and interactive button
    const host = document.getElementById('shadow-host');
    const sr = host.attachShadow({ mode: 'open' });
    sr.innerHTML = `
      <div id="shadow-scroll" style="width:260px;height:140px;overflow-y:auto;border:1px solid #334155;padding:8px;">
        <div style="height:600px;">
          <button id="shadow-action-btn">Shadow Confirm</button>
          <p id="shadow-status">idle</p>
        </div>
      </div>
    `;
    sr.getElementById('shadow-action-btn').addEventListener('click', () => {
      sr.getElementById('shadow-status').textContent = 'shadow_clicked';
    });
  </script>
</body>
</html>
"""


class FixtureServer:
    def __init__(self, repo_root: Path):
        ext_dir = repo_root / "extension"

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/" or self.path.startswith("/course"):
                    body = COURSE_HTML.encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/tab-first":
                    body = b"<html><head><title>First Tab Dashboard</title></head><body><h1>First Tab</h1></body></html>"
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path.startswith("/ext/"):
                    fname = self.path.split("/ext/", 1)[1]
                    fp = ext_dir / fname
                    if fp.exists() and fp.suffix == ".js":
                        body = fp.read_bytes()
                        self.send_response(200)
                        self.send_header("Content-Type", "application/javascript; charset=utf-8")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                    else:
                        self.send_response(404)
                        self.end_headers()
                else:
                    body = b"RESOURCE_CONTENT"
                    self.send_response(200)
                    self.send_header("Content-Type", "application/octet-stream")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            def log_message(self, format, *args):
                pass

        class ThreadedTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
            allow_reuse_address = True

        self.httpd = ThreadedTCPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def find_chromium_executable():
    import os
    candidates = [
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "BraveSoftware" / "Brave-Browser" / "Application" / "brave.exe",
        Path(os.environ.get("LOCALAPPDATA", "")) / "BraveSoftware" / "Brave-Browser" / "Application" / "brave.exe",
        Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Microsoft" / "Edge" / "Application" / "msedge.exe",
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Google" / "Chrome" / "Application" / "chrome.exe",
        Path(os.environ.get("LOCALAPPDATA", "")) / "Google" / "Chrome" / "Application" / "chrome.exe",
    ]
    for c in candidates:
        if c.exists():
            return str(c)
    return None


def run_chromium_e2e(repo_root: Path):
    ext_dir = (repo_root / "extension").resolve()
    tmp_profile = Path(tempfile.mkdtemp(prefix="fastuse-chromium-e2e-"))
    srv = FixtureServer(repo_root)
    results = []
    browser_exe = find_chromium_executable()

    def rec(name, ok, elapsed_ms, detail):
        results.append({"test": name, "status": "PASS" if ok else "FAIL", "elapsed_ms": round(elapsed_ms, 2), "detail": detail})
        print(f"[{'PASS' if ok else 'FAIL'}] {name} ({elapsed_ms:.1f} ms) — {detail}")

    try:
        with sync_playwright() as p:
            launch_kwargs = dict(
                headless=False,
                viewport={"width": 1280, "height": 800},
                args=[
                    f"--disable-extensions-except={ext_dir}",
                    f"--load-extension={ext_dir}",
                    "--no-first-run",
                    "--no-default-browser-check",
                ],
            )
            if browser_exe:
                launch_kwargs["executable_path"] = browser_exe
                print(f"Using real installed Chromium binary: {browser_exe}")
            ctx = p.chromium.launch_persistent_context(str(tmp_profile), **launch_kwargs)
            try:
                # Wait briefly for MV3 service worker registration in real Chromium
                t_sw = time.perf_counter()
                sw = ctx.service_workers[0] if ctx.service_workers else ctx.wait_for_event("serviceworker", timeout=8000)
                rec("MV3 extension service worker boots cleanly in real Chromium", sw is not None, (time.perf_counter() - t_sw) * 1000, sw.url)

                # Tab 0 (first tab) and Tab 1 (course page)
                page0 = ctx.pages[0] if ctx.pages else ctx.new_page()
                page0.goto(f"{srv.base_url}/tab-first", wait_until="domcontentloaded")
                page = ctx.new_page()
                page.goto(f"{srv.base_url}/course", wait_until="domcontentloaded")

                # 1. Verify chrome.tabs ordering via real MV3 extension service worker
                t0 = time.perf_counter()
                tabs_info = sw.evaluate("""async () => {
                    const tabs = await chrome.tabs.query({});
                    tabs.sort((a, b) => (a.windowId - b.windowId) || (a.index - b.index));
                    return tabs.map(t => ({ id: t.id, windowId: t.windowId, index: t.index, title: t.title }));
                }""")
                first_ok = len(tabs_info) >= 2 and tabs_info[0]["index"] == 0 and "First Tab" in tabs_info[0]["title"]
                rec("Real MV3 chrome.tabs windowId+index ordering identifies first tab", first_ok, (time.perf_counter() - t0) * 1000, json.dumps(tabs_info[:2]))

                # 2. Load real `extension/reader.js` and `extension/actions.js` inside Chromium V8 page context
                t0 = time.perf_counter()
                v8_read = page.evaluate("""async () => {
                    const { readPage } = await import('/ext/reader.js');
                    return readPage({ details: true });
                }""")
                reader_ok = bool(v8_read.get("text")) and ("Download Certificate" in v8_read["text"]) and ("Shadow Confirm" in v8_read["text"])
                rec("Real reader.js scans main DOM + open Shadow DOM in Chromium V8", reader_ok, (time.perf_counter() - t0) * 1000, f"count={v8_read.get('count')}, ms={v8_read.get('ms')}")

                # 3. Spatial left-sidebar scroll (`region: "left"`) verifying `#course-sidebar.scrollTop > 0` while `window.scrollY == 0`
                t0 = time.perf_counter()
                scroll_res = page.evaluate("""async () => {
                    const { runSteps } = await import('/ext/actions.js');
                    const r = await runSteps([{ tool: 'scroll', region: 'left', direction: 'down', amount: 300 }], null, false);
                    return {
                        res: r,
                        sidebarScrollTop: document.getElementById('course-sidebar').scrollTop,
                        windowScrollY: window.scrollY
                    };
                }""")
                sc_ok = (
                    not scroll_res["res"]["failed"]
                    and scroll_res["sidebarScrollTop"] > 0
                    and scroll_res["windowScrollY"] == 0
                    and any("moved=true" in l for l in scroll_res["res"]["log"])
                )
                rec("Real actions.js spatial left-sidebar scroll moves sidebar without moving window", sc_ok, (time.perf_counter() - t0) * 1000, f"sidebarScrollTop={scroll_res['sidebarScrollTop']}, windowScrollY={scroll_res['windowScrollY']}, log={scroll_res['res']['log']}")

                # 4. Real Shadow DOM click via `actions.js`
                t0 = time.perf_counter()
                sh_res = page.evaluate("""async () => {
                    const { runSteps } = await import('/ext/actions.js');
                    const r = await runSteps([{ tool: 'click', target: 'Shadow Confirm' }], null, false);
                    const st = document.getElementById('shadow-host').shadowRoot.getElementById('shadow-status').textContent;
                    return { res: r, shadowStatus: st };
                }""")
                sh_ok = (not sh_res["res"]["failed"]) and sh_res["shadowStatus"] == "shadow_clicked"
                rec("Real actions.js clicks button inside open Shadow DOM", sh_ok, (time.perf_counter() - t0) * 1000, f"shadowStatus={sh_res['shadowStatus']}")

                # 5. Blocking modal auto-dismissal + click target behind it
                t0 = time.perf_counter()
                mod_res = page.evaluate("""async () => {
                    window.openTestModal();
                    const { runSteps } = await import('/ext/actions.js');
                    const r = await runSteps([
                        { tool: 'dismiss_dialog' },
                        { tool: 'click', target: 'Download Certificate' }
                    ], null, false);
                    return {
                        res: r,
                        modalOpen: document.getElementById('promo-modal').classList.contains('open'),
                        status: document.getElementById('status-log').textContent
                    };
                }""")
                mod_ok = (not mod_res["res"]["failed"]) and (not mod_res["modalOpen"]) and mod_res["status"] == "cert_clicked"
                rec("Real actions.js dismisses blocking ARIA modal and clicks underlying target", mod_ok, (time.perf_counter() - t0) * 1000, f"modalOpen={mod_res['modalOpen']}, status={mod_res['status']}")

                # 6. Layout shift + `waitElementStable` + semantic fallback selector recovery
                t0 = time.perf_counter()
                lay_res = page.evaluate("""async () => {
                    document.getElementById('status-log').textContent = 'before_shift';
                    window.shiftLayout();
                    const { runSteps } = await import('/ext/actions.js');
                    const r = await runSteps([{
                        tool: 'click',
                        element_token: 's99999999:99',
                        allow_fallback: true,
                        selectors: [{ type: 'role_name', value: 'Button:Download Certificate' }]
                    }], null, false);
                    return { res: r, status: document.getElementById('status-log').textContent };
                }""")
                lay_ok = (not lay_res["res"]["failed"]) and lay_res["status"] == "cert_clicked"
                rec("Real actions.js recovers from DOM layout shift via semantic fallback", lay_ok, (time.perf_counter() - t0) * 1000, f"status={lay_res['status']}, log={lay_res['res']['log']}")

                # 7. Real `list_resources` auto-scrolling harvester on sidebar
                t0 = time.perf_counter()
                res_list = page.evaluate("""async () => {
                    const { runSteps } = await import('/ext/actions.js');
                    const r = await runSteps([{ tool: 'list_resources', region: 'left', max_scrolls: 8, save_as: 'items' }], null, false);
                    const parsed = JSON.parse((r.extracted && r.extracted.items) || '[]');
                    return { res: r, count: parsed.length, tail: parsed.slice(-3) };
                }""")
                lr_ok = (not res_list["res"]["failed"]) and res_list["count"] >= 20
                rec("Real actions.js list_resources harvests scrollable course sidebar links", lr_ok, (time.perf_counter() - t0) * 1000, f"harvested={res_list['count']} links")
            finally:
                ctx.close()
    finally:
        srv.close()
        shutil.rmtree(tmp_profile, ignore_errors=True)

    passed = sum(1 for r in results if r["status"] == "PASS")
    return {"passed": passed, "total": len(results), "results": results}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()
    repo_root = Path(__file__).resolve().parent.parent
    rep = run_chromium_e2e(repo_root)
    print(f"\nCHROMIUM V8 E2E SUMMARY: {rep['passed']}/{rep['total']} PASSED")
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(rep, indent=2), encoding="utf-8")
    if rep["passed"] != rep["total"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
