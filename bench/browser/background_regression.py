"""Exercise the unpacked extension in a disposable Chromium profile.

Requires Playwright for Python, a Chromium-family executable and a registered
FastUse native messaging host. Run with the rebuilt FastUse executable.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import socket
import statistics
import tempfile
import threading
import time

from playwright.sync_api import sync_playwright

from mcp import MCP


FIXTURE = b"""<!doctype html><title>FastUse fixture</title>
<button id="count" onclick="this.textContent = Number(this.textContent) + 1">0</button>
<button id="show" onclick="setTimeout(() => {
  const field = document.createElement('input'); field.id = 'late';
  document.body.appendChild(field);
}, 50)">Show field</button>
<a id="navlink" href="/navdest">Next Page</a>
<canvas id="art" width="120" height="60"></canvas>
<script>
const ctx = document.getElementById('art').getContext('2d');
ctx.fillStyle = '#2F6BFF'; ctx.fillRect(0, 0, 120, 60);
</script>
"""

NAVDEST = b"""<!doctype html><title>FastUse Nav Dest</title>
<div id="dest">Arrived at Nav Dest</div>
<button id="spa" onclick="history.pushState({}, '', '/spa-next')">SPA Nav</button>
"""

WF_V1 = b"""<!doctype html><title>Workflow v1</title>
<input id="wf_field" data-testid="wf-input" placeholder="Enter value">
<button id="wf_btn" data-testid="wf-submit" onclick="document.querySelector('#wf_out').textContent = document.querySelector('#wf_field').value + ':' + (++window.__c || (window.__c=1))">Submit v1</button>
<div id="wf_out_wrap"><p id="wf_out"></p></div>
"""

WF_V2 = b"""<!doctype html><title>Workflow v2 Changed Layout</title>
<div class="wrapper"><div class="nested">
  <input placeholder="Decoy field">
  <section><input data-testid="wf-input" placeholder="Different placeholder"></section>
  <aside>
    <button data-testid="wf-submit" onclick="document.querySelector('#wf_out').textContent = document.querySelector('[data-testid=wf-input]').value + ':' + (++window.__c || (window.__c=1))">Changed Label</button>
  </aside>
</div></div>
<div id="wf_out_wrap"><p id="wf_out"></p></div>
"""

AMBIG_FIXTURE = b"""<!doctype html><title>Ambiguous Guard</title>
<button id="ambig_btn" onclick="this.dataset.hits = String(Number(this.dataset.hits || 0) + 1)">Fire Once</button>
"""


class FixtureHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        routes = {
            "/fixture": FIXTURE,
            "/navdest": NAVDEST,
            "/wf-v1": WF_V1,
            "/wf-v2": WF_V2,
            "/ambig": AMBIG_FIXTURE,
        }
        page = routes.get(self.path, b"<title>Personal fixture</title><div id='secret'>PERSONAL</div>")
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(page)

    def log_message(self, *_):
        pass


def host_rpc(data_dir, method, params=None):
    if not hasattr(socket, "AF_UNIX"):
        return None
    hosts_dir = Path(data_dir) / "hosts"
    files = sorted(hosts_dir.glob("*.json"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not files:
        raise AssertionError(f"no native host files found in {hosts_dir}")
    endpoint = json.loads(files[0].read_text(encoding="utf-8"))["endpoint"]
    req = json.dumps({"id": 1, "method": method, "params": params or {}}) + "\n"
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(5.0)
        sock.connect(endpoint)
        sock.sendall(req.encode("utf-8"))
        data = b""
        while b"\n" not in data:
            chunk = sock.recv(65536)
            if not chunk:
                break
            data += chunk
    line = data.split(b"\n", 1)[0].decode("utf-8")
    return json.loads(line)


def act(client, steps, session_id="bench", **kwargs):
    ms, result, _, error = client.call(
        "browser_act", dict(steps=steps, session_id=session_id, **kwargs)
    )
    assert not error and "FAILED" not in result, result
    return ms, result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fastuse", type=Path)
    parser.add_argument("browser", type=Path)
    parser.add_argument("--headed", action="store_true", help="Launch a visible browser window")
    parser.add_argument("--extension-dir", type=Path, default=None, help="Override unpacked extension directory")
    args = parser.parse_args()
    extension = args.extension_dir.resolve() if args.extension_dir else (Path(__file__).resolve().parents[2] / "extension")
    expected_ext_version = json.loads((extension / "manifest.json").read_text(encoding="utf-8"))["version"]
    with ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_port}"
        with tempfile.TemporaryDirectory(prefix="fastuse-browser-test-") as profile, \
             tempfile.TemporaryDirectory(prefix="fastuse-data-") as data_dir, \
             sync_playwright() as pw:
            macros_dir = str(Path(data_dir) / "macros")
            metrics_path = str(Path(data_dir) / "metrics.jsonl")
            env = {
                "FASTUSE_DATA_DIR": data_dir,
                "FASTUSE_NO_AUTOLAUNCH": "1",
                "FASTUSE_SCREENSHOT": "1",
                "FASTUSE_MACROS_DIR": macros_dir,
                "FASTUSE_METRICS_PATH": metrics_path,
            }
            import os
            ctx_env = dict(os.environ, FASTUSE_DATA_DIR=data_dir)
            context = pw.chromium.launch_persistent_context(
                profile, executable_path=str(args.browser.resolve()), headless=not args.headed,
                env=ctx_env,
                ignore_default_args=["--disable-extensions", "--disable-background-timer-throttling",
                                     "--disable-renderer-backgrounding", "--disable-backgrounding-occluded-windows"],
                args=[f"--disable-extensions-except={extension}", f"--load-extension={extension}"],
            )
            clients = []
            try:
                page = context.pages[0]
                page.goto(base + "/personal")
                worker = context.service_workers[0] if context.service_workers else context.wait_for_event("serviceworker")
                assert worker.evaluate("chrome.runtime.getManifest().version") == expected_ext_version
                client = MCP([str(args.fastuse.resolve())], env)
                other = MCP([str(args.fastuse.resolve())], env)
                clients.extend((client, other))

                deadline = time.monotonic() + 10
                while True:
                    _, result, _, error = client.call("browser_state", {"session_id": "bench"})
                    if error and "no tab yet" in result:
                        break
                    if time.monotonic() >= deadline:
                        raise AssertionError(result)
                    time.sleep(0.1)

                personal_id = worker.evaluate(
                    "async (url) => (await chrome.tabs.query({})).find(tab => tab.url === url).id",
                    base + "/personal",
                )
                # 1. Personal tab rejected before sharing
                _, result, _, error = client.call("browser_state", {"tab": personal_id})
                assert error and "not one the agent may use" in result, result

                # 2. Explicit sharing granted & then revoked
                origin = base
                worker.evaluate(
                    """async ({id, origin}) => {
                        const s = await chrome.storage.session.get(['sharedTabs']);
                        const shared = s.sharedTabs || {};
                        shared[id] = origin;
                        await chrome.storage.session.set({sharedTabs: shared});
                    }""",
                    {"id": personal_id, "origin": origin},
                )
                _, shared_read, _, shared_err = client.call("browser_state", {"tab": personal_id, "text": True})
                assert not shared_err and ("tab=" in shared_read), shared_read
                # Revoke explicit share
                worker.evaluate(
                    """async (id) => {
                        const s = await chrome.storage.session.get(['sharedTabs']);
                        const shared = s.sharedTabs || {};
                        delete shared[id];
                        await chrome.storage.session.set({sharedTabs: shared});
                    }""",
                    personal_id,
                )
                _, revoked_read, _, revoked_err = client.call("browser_state", {"tab": personal_id})
                assert revoked_err and "not one the agent may use" in revoked_read, revoked_read

                # 3. Focus rejection
                _, focus_res, _, focus_err = client.call(
                    "browser_act",
                    {"session_id": "bench", "steps": [{"tool": "new_tab", "url": base + "/fixture", "focus": True}]},
                )
                assert focus_err and "focus" in focus_res.lower(), focus_res

                # 4. Concurrent named scopes while personal tab stays active
                new_tab = {"tool": "new_tab", "url": base + "/fixture"}
                with ThreadPoolExecutor(2) as pool:
                    first = pool.submit(act, client, [new_tab], "bench")
                    second = pool.submit(act, other, [new_tab], "other")
                    _, opened = first.result()
                    second.result()
                tab = int(re.search(r'tab=(\d+) "FastUse fixture"', opened)[1])
                _, result, _, error = other.call("browser_state", {"session_id": "other", "tab": tab})
                assert error and "not one the agent may use" in result, result

                # 5. Four-click hidden-tab latency (<150ms goal) + timing telemetry
                durations = []
                for _ in range(10):
                    ms, res, _, err, meta, _ = client.call_full(
                        "browser_act",
                        {"steps": [{"tool": "click", "selector": "#count"}] * 4, "session_id": "bench", "tab": tab, "observe": False, "timing": True},
                    )
                    assert not err and "FAILED" not in res, res
                    assert meta.get("bridge_state") == "warm", meta
                    durations.append(ms)

                # 6. Same-scope serialization (two concurrent requests on 'bench' both succeed sequentially)
                with ThreadPoolExecutor(2) as pool:
                    s1 = pool.submit(act, client, [{"tool": "click", "selector": "#count"}], "bench", tab=tab, observe=False)
                    s2 = pool.submit(act, other, [{"tool": "click", "selector": "#count"}], "bench", tab=tab, observe=False)
                    s1.result()
                    s2.result()

                # 7. Dynamic DOM wait (#show -> #late)
                act(client, [
                    {"tool": "click", "selector": "#show"},
                    {"tool": "fill", "selector": "#late", "text": "ready", "timeout_ms": 4000},
                ], tab=tab)

                # 8. Bounded timeout fixture
                t_to = time.monotonic()
                _, to_res, _, to_err = client.call(
                    "browser_act",
                    {"session_id": "bench", "tab": tab, "steps": [{"tool": "wait", "selector": "#never_exists", "timeout_ms": 220}], "observe": False},
                )
                to_ms = (time.monotonic() - t_to) * 1000.0
                assert to_err and "220 ms" in to_res and to_ms < 1500.0, (to_ms, to_res)

                # 9. Scoped annotations + automatic cleanup + progress streaming
                _, ann_res, _, ann_err, _, prog_events = client.call_full(
                    "browser_act",
                    {"session_id": "bench", "tab": tab, "annotations": True, "steps": [{"tool": "click", "selector": "#count"}], "observe": False},
                    progress_token="br-prog",
                )
                assert not ann_err, ann_res
                assert len(prog_events) >= 2, prog_events

                # 10. Scoped visual fallback on <canvas> inside hidden tab
                _, shot_txt, n_imgs, shot_err = client.call(
                    "screenshot", {"session_id": "bench", "tab": tab, "selector": "#art"}
                )
                assert not shot_err and n_imgs == 1 and "scoped=canvas" in shot_txt, (shot_err, n_imgs, shot_txt)

                fixture = worker.evaluate("""async (id) => {
                    const [read] = await chrome.scripting.executeScript({
                        target: {tabId: id},
                        func: () => [
                            document.querySelector('#count').textContent,
                            document.querySelector('#late').value,
                            document.visibilityState,
                            document.querySelectorAll('[data-fastuse-overlay]').length
                        ],
                    });
                    return read.result;
                }""", tab)
                assert fixture[0] == "43" and fixture[1] == "ready", fixture
                assert fixture[3] == 0, f"annotation overlay was not cleaned up: {fixture}"
                assert worker.evaluate("async (id) => !(await chrome.tabs.get(id)).active", tab)
                assert page.url == base + "/personal"
                assert worker.evaluate("async (id) => (await chrome.tabs.get(id)).active", personal_id)

                # 11. Navigation fixture & stale token invalidation on SPA history.pushState
                act(client, [
                    {"tool": "click", "selector": "#navlink"},
                    {"tool": "wait", "selector": "#dest", "timeout_ms": 4000},
                ], tab=tab)
                _, nav_st, _, nav_err = client.call("browser_state", {"session_id": "bench", "tab": tab, "details": True})
                assert not nav_err and ("Arrived at Nav Dest" in nav_st or "SPA Nav" in nav_st), nav_st
                sid = re.search(r"snapshot_id=(s\d+)", nav_st).group(1)
                spa_idx = re.search(r'\[(\d+)\] Button "SPA Nav"', nav_st).group(1)
                act(client, [{"tool": "click", "element_token": f"{sid}:{spa_idx}"}], tab=tab, observe=False)
                # After pushState to /spa-next, old token must be rejected as stale!
                _, stale_res, _, stale_err = client.call(
                    "browser_act",
                    {"session_id": "bench", "tab": tab, "steps": [{"tool": "click", "element_token": f"{sid}:{spa_idx}"}], "observe": False},
                )
                assert stale_err and "stale element reference" in stale_res, stale_res

                # 12. Verified workflow recording & replay across changed layout + ambiguous non-replay
                act(client, [{"tool": "navigate", "url": base + "/wf-v1"}], tab=tab)
                _, rec_s, _, rec_e = client.call("workflow", {"action": "record_start", "name": "wf_layout_test", "surface": "browser", "session_id": "bench"})
                assert not rec_e, rec_s
                act(client, [
                    {"tool": "fill", "target": "Enter value", "text": "hello-wf"},
                    {"tool": "click", "target": "Submit v1"},
                ], tab=tab)
                _, rec_stop, _, rec_stop_e = client.call("workflow", {"action": "record_stop", "session_id": "bench"})
                assert not rec_stop_e and "2 step(s)" in rec_stop, rec_stop

                # Move to changed layout v2 (wrapped divs, changed label, changed placeholder; data-testid preserved)
                act(client, [{"tool": "navigate", "url": base + "/wf-v2"}], tab=tab)
                _, rep_res, _, rep_err = client.call(
                    "workflow", {"action": "replay", "name": "wf_layout_test", "session_id": "bench", "tab": tab, "text": True}
                )
                assert not rep_err and "hello-wf:1" in rep_res, rep_res

                # Ambiguous post-dispatch result must NOT be replayed
                act(client, [{"tool": "navigate", "url": base + "/ambig"}], tab=tab)
                _, amb_res, _, amb_err = client.call(
                    "browser_act",
                    {
                        "session_id": "bench",
                        "tab": tab,
                        "steps": [{"tool": "click", "selector": "#ambig_btn", "verify": {"expect_text": "IMPOSSIBLE_TEXT", "timeout_ms": 150}}],
                        "observe": False,
                    },
                )
                assert amb_err and "AMBIGUOUS" in amb_res, amb_res
                hits = worker.evaluate("""async (id) => {
                    const [r] = await chrome.scripting.executeScript({
                        target: {tabId: id},
                        func: () => document.querySelector('#ambig_btn').dataset.hits,
                    });
                    return r.result;
                }""", tab)
                assert hits == "1", f"ambiguous step replayed unexpectedly: hits={hits}"

                # 13. Takeover cancellation mid-wait (activating tab cancels batch; second step never runs)
                with ThreadPoolExecutor(1) as pool:
                    wait = pool.submit(client.call, "browser_act", {
                        "tab": tab, "session_id": "bench",
                        "steps": [{"tool": "wait", "selector": "#never", "timeout_ms": 10000},
                                  {"tool": "click", "selector": "#count"}],
                    })
                    worker.evaluate("""async (id) => {
                        const deadline = Date.now() + 3000;
                        while (await chrome.action.getBadgeText({tabId: id}) !== 'RUN') {
                            if (Date.now() > deadline) throw new Error('batch did not start');
                            await new Promise(resolve => setTimeout(resolve, 10));
                        }
                        await chrome.tabs.update(id, {active: true});
                    }""", tab)
                    _, result, _, error = wait.result(timeout=5)
                    assert error and "cancelled" in result, result

                # 14. Scoped cancel + guide.set / guide.clear TTL & XSS safety (via Unix native host IPC)
                if hasattr(socket, "AF_UNIX"):
                    with ThreadPoolExecutor(1) as pool:
                        wait = pool.submit(client.call, "browser_act", {
                            "tab": tab, "session_id": "bench",
                            "steps": [{"tool": "wait", "selector": "#never", "timeout_ms": 10000}],
                        })
                        worker.evaluate("""async (id) => {
                            const deadline = Date.now() + 3000;
                            while (await chrome.action.getBadgeText({tabId: id}) !== 'RUN') {
                                if (Date.now() > deadline) throw new Error('scoped cancel job did not start');
                                await new Promise(resolve => setTimeout(resolve, 10));
                            }
                        }""", tab)
                        empty_cancel = host_rpc(data_dir, "act.cancel", {})
                        assert empty_cancel["result"]["cancelled"] == 0, empty_cancel
                        other_cancel = host_rpc(data_dir, "act.cancel", {"session_id": "other"})
                        assert other_cancel["result"]["cancelled"] == 0, other_cancel
                        scoped_cancel = host_rpc(data_dir, "act.cancel", {"session_id": "bench"})
                        assert scoped_cancel["result"]["cancelled"] == 1, scoped_cancel
                        _, cancel_res, _, cancel_err = wait.result(timeout=5)
                        assert cancel_err and "cancelled" in cancel_res, cancel_res

                    blocked_guide = host_rpc(data_dir, "guide.set", {
                        "tab": personal_id,
                        "cues": [{"type": "pill", "pos": [10, 10], "text": "nope"}],
                    })
                    assert "error" in blocked_guide, blocked_guide

                    xss_payload = '<img src=x onerror="window.__fu_xss=1">'
                    g_res = host_rpc(data_dir, "guide.set", {
                        "tab": tab,
                        "session_id": "bench",
                        "ttl_ms": 700,
                        "cues": [
                            {"type": "halo", "rect": [10, 10, 120, 40], "pulse": True},
                            {"type": "pill", "pos": [20, 60], "text": xss_payload},
                        ],
                    })
                    assert g_res.get("result", {}).get("count") == 2, g_res
                    act(client, [{"tool": "wait", "ms": 20}], session_id="bench", tab=tab, observe=False)
                    guide_state = worker.evaluate("""async (id) => {
                        const [r] = await chrome.scripting.executeScript({
                            target: {tabId: id},
                            func: () => [document.querySelectorAll('[data-fastuse-overlay]').length, window.__fu_xss === undefined],
                        });
                        return r.result;
                    }""", tab)
                    assert guide_state == [1, True], f"guide overlay lost or XSS ran: {guide_state}"
                    time.sleep(0.95)
                    after_ttl = worker.evaluate("""async (id) => {
                        const [r] = await chrome.scripting.executeScript({
                            target: {tabId: id},
                            func: () => document.querySelectorAll('[data-fastuse-overlay]').length,
                        });
                        return r.result;
                    }""", tab)
                    assert after_ttl == 0, f"guide overlay did not expire after TTL: {after_ttl}"
                    host_rpc(data_dir, "guide.set", {
                        "tab": tab,
                        "session_id": "bench",
                        "ttl_ms": 15000,
                        "cues": [{"type": "pin", "index": 1, "pos": [40, 40], "label": "Clear me"}],
                    })
                    g_clear = host_rpc(data_dir, "guide.clear", {"tab": tab, "session_id": "bench"})
                    assert g_clear.get("result", {}).get("cleared") == 1, g_clear
                    after_clear = worker.evaluate("""async (id) => {
                        const [r] = await chrome.scripting.executeScript({
                            target: {tabId: id},
                            func: () => document.querySelectorAll('[data-fastuse-overlay]').length,
                        });
                        return r.result;
                    }""", tab)
                    assert after_clear == 0, f"guide.clear did not remove overlay: {after_clear}"

                print(f"Four-click batch median {statistics.median(durations):.1f} ms, "
                      f"max {max(durations):.1f} ms ({fixture[2]} tab)")
                print("Verified tab isolation, share/revoke, focus rejection, scope serialization, concurrent scopes, "
                      "dynamic DOM/navigation waits, stale SPA tokens, annotations cleanup, progress streaming, "
                      "canvas visual fallback, layout-resilient workflow replay, ambiguous guard, takeover, "
                      "scoped cancel, and guide TTL/XSS safety.")
            finally:
                for client in clients:
                    client.close()
                context.close()
                server.shutdown()


if __name__ == "__main__":
    main()
