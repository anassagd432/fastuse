"""End-to-end check of the native host and the MCP tool without a real browser.
Plays the role of Chrome (starts `fastuse chrome-extension://...` and speaks native messaging), then
asks a normal fastuse MCP server for browser_state and browser_act with streaming progress.
Usage: python fake_browser.py <path-to-fastuse.exe>"""
import json, os, struct, subprocess, sys, tempfile, threading, time
from mcp import MCP

exe = sys.argv[1]
ORIGIN = "chrome-extension://andnpcpahlilpjlipaogpekbnljedfcb/"

with tempfile.TemporaryDirectory(prefix="fastuse-fake-host-") as data_dir:
    env = dict(os.environ, FASTUSE_DATA_DIR=data_dir, FASTUSE_METRICS_PATH=os.path.join(data_dir, "metrics.jsonl"))
    if sys.platform=="win32":
        # The denial check is headless. Never open a consent card on the operator desktop.
        env["FASTUSE_CURSOR"]="0"
    host = subprocess.Popen([exe, ORIGIN], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0, env=env)
    seen = []

    def send(v):
        b = json.dumps(v).encode()
        host.stdin.write(struct.pack("<I", len(b)) + b)
        host.stdin.flush()

    def recv():
        h = host.stdout.read(4)
        if len(h) < 4:
            return None
        return json.loads(host.stdout.read(struct.unpack("<I", h)[0]))

    def fake_extension():
        send({"event": "hello", "browser": "FakeBrave", "extension": "0.0.2", "id": "andnpcpahlilpjlipaogpekbnljedfcb"})
        while True:
            m = recv()
            if m is None:
                return
            seen.append(m["method"])
            if m["method"] == "act.closeOwned":
                send({"id": m["id"], "error": "unknown method act.closeOwned"})
                continue
            if m["method"] == "tabs.list":
                r = {"tabs": [{"id": 5, "title": "Test page", "url": "https://example.test/", "active": True}], "hidden": 2}
            elif m["method"] in ("act.run", "act.runScoped"):
                send({"id": m["id"], "progress": {"step": 1, "total": 1, "tool": "click", "phase": "acting", "detail": "Go"}})
                r = {
                    "log": ["1. ok: click [0] Button \"Go\""],
                    "failed": False,
                    "ambiguous": False,
                    "visibility": "hidden",
                    "timing": {"first_dispatch_ms": 0.8, "first_injected_ms": 1.1},
                }
            else:
                r = {"tab": {"id": 5}, "page": {"title": "Test page", "url": "https://example.test/", "visibility": "hidden",
                     "viewport": {"w": 1000, "h": 700, "scrollY": 0, "pageH": 900},
                     "count": 1, "rows": 2, "truncated": False, "ms": 1.5, "text": "- Heading[1] \"Hello\"\n- [0] Button \"Go\" @(10,10,50,20)"}}
            r["browser"] = {"name": "FakeBrave", "extension": "0.0.2"}
            send({"id": m["id"], "result": r})

    threading.Thread(target=fake_extension, daemon=True).start()
    time.sleep(0.5)

    # Default MCP server is fail-closed: mutating browser_act must be denied without --approve-tools.
    m_deny = MCP([exe], env)
    _, deny_txt, _, deny_err = m_deny.call(
        "browser_act",
        {"steps": [{"tool": "click", "target": "Go"}], "observe": False},
    )
    m_deny.close()
    assert deny_err, f"expected fail-closed denial without --approve-tools, got: {deny_txt}"

    m = MCP([exe, "--approve-tools"], env)
    ms, text, _, is_err = m.call("browser_state", {"details": True})
    print(f"first browser_state: {ms:.1f} ms, error={is_err}")
    print(text)

    act_ms, act_txt, _, act_err, act_meta, prog = m.call_full(
        "browser_act",
        {"steps": [{"tool": "click", "target": "Go"}], "observe": False},
        progress_token="fake-prog",
    )
    print(f"browser_act with progress: {act_ms:.1f} ms, events={len(prog)}, meta={act_meta}")

    ts = []
    for _ in range(20):
        t, _, _, e = m.call("browser_state", {})
        ts.append(t)
    ts.sort()
    print(f"20 more calls: p50={ts[10]:.1f} ms max={ts[-1]:.1f} ms")
    ok = (
        (not is_err)
        and (not act_err)
        and len(prog) == 1
        and "FakeBrave" in text
        and '[0] Button "Go"' in text
        and any(s in ("page.state", "page.stateScoped") for s in seen)
        and "act.runScoped" in seen
    )
    if sys.platform=="win32":
        before=len(seen)
        _, msg, _, rejected=m.call("browser_act",{"tab":5,"steps":[{"tool":"close_tab"}]})
        only_new_method=seen[before:]==["act.closeOwned"]
        print("legacy extension refusal",rejected,"dedicated method only",only_new_method,msg[:110])
        ok=ok and rejected and only_new_method and "update" in msg
    m.close()
    host.stdin.close()
    time.sleep(0.3)
    hosts_dir = os.path.join(data_dir, "hosts")
    gone = [f for f in os.listdir(hosts_dir) if f == f"{host.pid}.json"] if os.path.isdir(hosts_dir) else []
    host.wait(timeout=5)
    print("host exit code", host.returncode, "| leftover host files:", gone)
    print("PASS" if ok and host.returncode == 0 and not gone else "FAIL")
    if not (ok and host.returncode == 0 and not gone):
        sys.exit(1)
