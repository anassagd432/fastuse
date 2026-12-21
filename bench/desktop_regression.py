"""Desktop, Incremental UIA, Takeover/Cancellation, Cross-App Coordination & Report regression.

Starts a large (~200-control) WinForms fixture window, exercises passive reads,
incremental vs full UIA profiling, stale token invalidation on title change,
background vs foreground overlay dismissal (<500ms), MCP cancellation mid-wait,
cross-app browser->desktop coordination, deterministic workflow routing, and
the combined browser + desktop performance dashboard (`fastuse report`).
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import threading
import time

from playwright.sync_api import sync_playwright

import sys
sys.path.insert(0, str(Path(__file__).resolve().parent / "browser"))
from mcp import MCP


PS_FIXTURE = r"""
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$f = New-Object Windows.Forms.Form
$f.Text = "FastUseLargeFixture"
$f.Width = 760; $f.Height = 560
$f.StartPosition = "Manual"; $f.Location = New-Object Drawing.Point(60, 60)

$tb = New-Object Windows.Forms.TextBox
$tb.Name = "input"; $tb.AccessibleName = "input"
$tb.Left = 20; $tb.Top = 16; $tb.Width = 340

$lb = New-Object Windows.Forms.Label
$lb.Name = "count"
$lb.Text = "clicks=0"; $lb.Left = 380; $lb.Top = 19; $lb.Width = 140

$bt = New-Object Windows.Forms.Button
$bt.Name = "go"; $bt.AccessibleName = "Go"; $bt.Text = "Go"
$bt.Left = 20; $bt.Top = 50; $bt.Width = 90

$addBt = New-Object Windows.Forms.Button
$addBt.Name = "add"; $addBt.AccessibleName = "AddControl"; $addBt.Text = "AddControl"
$addBt.Left = 120; $addBt.Top = 50; $addBt.Width = 110

$navBt = New-Object Windows.Forms.Button
$navBt.Name = "nav"; $navBt.AccessibleName = "NavTitle"; $navBt.Text = "NavTitle"
$navBt.Left = 240; $navBt.Top = 50; $navBt.Width = 110

$script:n = 0
$bt.Add_Click({
    $script:n++
    $lb.Text = "clicks=$script:n"
    $tb.Text = "clicks=$script:n"
})
$addBt.Add_Click({
    $dyn = New-Object Windows.Forms.Button
    $dyn.Name = "late_btn"; $dyn.AccessibleName = "LateButton"; $dyn.Text = "LateButton"
    $dyn.Left = 370; $dyn.Top = 50; $dyn.Width = 110
    $f.Controls.Add($dyn)
})
$navBt.Add_Click({
    $f.Text = "FastUseLargeFixture - Page2"
})

$f.Controls.AddRange(@($tb, $lb, $bt, $addBt, $navBt))

# Populate 180 extra controls inside a panel to benchmark full vs incremental UIA on a large tree.
$panel = New-Object Windows.Forms.Panel
$panel.Left = 20; $panel.Top = 90; $panel.Width = 700; $panel.Height = 410; $panel.AutoScroll = $true
for ($i = 0; $i -lt 90; $i++) {
    $row = [int]($i / 6)
    $col = $i % 6
    $lbl = New-Object Windows.Forms.Label
    $lbl.Text = "Row$i"
    $lbl.Left = $col * 112
    $lbl.Top = $row * 26
    $lbl.Width = 52
    $btn = New-Object Windows.Forms.Button
    $btn.Text = "Item$i"
    $btn.AccessibleName = "Item$i"
    $btn.Left = $col * 112 + 54
    $btn.Top = $row * 26
    $btn.Width = 54; $btn.Height = 22
    $panel.Controls.Add($lbl)
    $panel.Controls.Add($btn)
}
$f.Controls.Add($panel)
[Windows.Forms.Application]::Run($f)
"""


HTML_PAGE = b"""<!doctype html><title>CrossApp Source</title>
<div id="token">XFER-9472-OK</div>
<button id="go" onclick="document.querySelector('#token').textContent='XFER-9472-CLICKED'">Bump</button>
"""


class CrossAppHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(HTML_PAGE)

    def log_message(self, *_):
        pass


def wait_for_window(mcp, title_sub, timeout=10.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        _, txt, _, err = mcp.call("list_windows", {})
        if not err:
            for line in txt.splitlines():
                if title_sub in line:
                    m = re.search(r"window_id: (\d+)", line)
                    if m:
                        return int(m.group(1))
        time.sleep(0.1)
    raise AssertionError(f"window '{title_sub}' did not appear")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fastuse", type=Path)
    parser.add_argument("browser", type=Path)
    parser.add_argument("--extension-dir", type=Path, default=None)
    args = parser.parse_args()
    exe = str(args.fastuse.resolve())
    extension = args.extension_dir.resolve() if args.extension_dir else (Path(__file__).resolve().parents[1] / "extension")

    with tempfile.TemporaryDirectory(prefix="fastuse-desk-reg-") as tmpdir:
        tmp = Path(tmpdir)
        ps_file = tmp / "fixture.ps1"
        ps_file.write_text(PS_FIXTURE, encoding="utf-8")
        data_dir = tmp / "data"
        data_dir.mkdir()
        metrics_file = data_dir / "metrics.jsonl"
        macros_dir = data_dir / "macros"
        dash_file = tmp / "dashboard.html"

        env_base = {
            "FASTUSE_DATA_DIR": str(data_dir),
            "FASTUSE_METRICS_PATH": str(metrics_file),
            "FASTUSE_MACROS_DIR": str(macros_dir),
            "FASTUSE_NO_AUTOLAUNCH": "1",
        }

        ps = subprocess.Popen(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ps_file)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            # 1. Profile full UIA vs incremental UIA on large (~200 controls) window
            mcp_full = MCP([exe], dict(env_base, FASTUSE_NO_INCREMENTAL_UIA="1"))
            wid = wait_for_window(mcp_full, "FastUseLargeFixture")
            full_times = []
            full_bytes = 0
            for _ in range(5):
                _, txt, _, err, meta, _ = mcp_full.call_full(
                    "get_window_state", {"window_id": wid, "max_elements": 250, "max_depth": 15, "details": True}
                )
                assert not err, txt
                assert meta.get("incremental") is False, meta
                full_bytes = len(txt.encode("utf-8"))
                m = re.search(r"uia_build=([\d.]+)", txt)
                full_times.append(float(m.group(1)))
            mcp_full.close()

            mcp = MCP([exe], env_base)
            # Cold read (incremental cache build) then incremental reads
            _, cold_txt, _, err, cold_meta, _ = mcp.call_full(
                "get_window_state", {"window_id": wid, "max_elements": 250, "max_depth": 15, "details": True}
            )
            assert not err, cold_txt
            assert cold_meta.get("incremental") is False

            inc_times = []
            inc_bytes = 0
            for _ in range(8):
                _, txt, _, err, meta, _ = mcp.call_full(
                    "get_window_state", {"window_id": wid, "max_elements": 250, "max_depth": 15, "details": True}
                )
                assert not err, txt
                assert meta.get("incremental") is True, meta
                inc_bytes = len(txt.encode("utf-8"))
                m = re.search(r"uia_build=([\d.]+)", txt)
                inc_times.append(float(m.group(1)))

            _, diff_txt, _, err, _, _ = mcp.call_full(
                "get_window_state", {"window_id": wid, "max_elements": 250, "max_depth": 15, "diff": True}
            )
            assert not err and "no UI change" in diff_txt, diff_txt
            diff_bytes = len(diff_txt.encode("utf-8"))
            assert diff_bytes < inc_bytes / 4, (diff_bytes, inc_bytes)

            print(
                f"UIA profile (200+ controls): full uia_build p50={statistics.median(full_times):.2f}ms ({full_bytes}B) | "
                f"incr uia_build p50={statistics.median(inc_times):.2f}ms ({inc_bytes}B) | diff={diff_bytes}B"
            )

            # 2. Dynamic value & StructureChanged refresh + background action (no overlay dismissal)
            _, bg_txt, _, err, bg_meta, prog_events = mcp.call_full(
                "act",
                {"window_id": wid, "steps": [{"tool": "click", "target": "Go"}], "max_elements": 250},
                progress_token="desk-bg",
            )
            assert not err, bg_txt
            assert bg_meta.get("dismissal_ms") is None, f"background action must not trigger foreground frame: {bg_meta}"
            assert "clicks=1" in bg_txt, bg_txt
            assert len(prog_events) >= 2, prog_events

            # Dynamic StructureChanged: AddControl adds LateButton
            _, add_txt, _, err = mcp.call(
                "act", {"window_id": wid, "steps": [{"tool": "click", "target": "AddControl"}], "max_elements": 250}
            )
            assert not err, add_txt
            # Force fresh full read after WinForms dynamic control addition
            time.sleep(0.05)
            _, state_after_add, _, err = mcp.call(
                "get_window_state", {"window_id": wid, "max_elements": 250, "max_depth": 15}
            )
            assert not err and "LateButton" in state_after_add, state_after_add

            # 3. Foreground action + frame dismissal < 500ms + scoped annotation cleanup
            _, fg_txt, _, err, fg_meta, _ = mcp.call_full(
                "act",
                {
                    "window_id": wid,
                    "annotations": True,
                    "steps": [
                        {"tool": "click", "target": "Go", "delivery_mode": "foreground"},
                    ],
                    "observe": False,
                },
            )
            assert not err, fg_txt
            d_ms = fg_meta.get("dismissal_ms")
            assert d_ms is not None and d_ms < 500.0, f"foreground dismissal_ms invalid: {fg_meta}"
            print(f"Desktop foreground frame dismissal_ms={d_ms:.2f}ms (<500ms gate PASS)")

            # 4. Cancellation mid-wait via MCP notifications/cancelled
            with ThreadPoolExecutor(1) as pool:
                req_id = mcp.send_rpc(
                    "tools/call",
                    {
                        "name": "act",
                        "arguments": {
                            "window_id": wid,
                            "steps": [
                                {"tool": "wait", "ms": 8000},
                                {"tool": "click", "target": "Go"},
                            ],
                            "observe": False,
                        },
                    },
                )
                time.sleep(0.15)
                t_cancel = time.perf_counter()
                mcp.cancel(req_id, "test cancel")
                resp = mcp.wait_rpc(req_id)
                cancel_ms = (time.perf_counter() - t_cancel) * 1000.0
                res_txt = "\n".join(c["text"] for c in resp["result"]["content"] if c["type"] == "text")
                assert resp["result"].get("isError") and "cancel" in res_txt.lower(), res_txt
                assert cancel_ms < 600.0, f"cancel took too long: {cancel_ms}ms"
                print(f"Desktop mid-wait cancellation latency={cancel_ms:.1f}ms")

            # Verify the post-wait click step NEVER ran (clicks still 2)
            _, chk_txt, _, _ = mcp.call("get_window_state", {"window_id": wid, "filter": "clicks="})
            assert "clicks=2" in chk_txt, chk_txt

            # 4b. Desktop foreground takeover when user switches foreground window mid-batch
            other_ps = subprocess.Popen(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; $f=New-Object Windows.Forms.Form; $f.Text='TakeoverWindow'; $f.Width=220; $f.Height=140; $f.StartPosition='Manual'; $f.Location=New-Object Drawing.Point(900,100); [Windows.Forms.Application]::Run($f)",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                other_wid = wait_for_window(mcp, "TakeoverWindow")
                req_id = mcp.send_rpc(
                    "tools/call",
                    {
                        "name": "act",
                        "_meta": {"progressToken": "fg-takeover"},
                        "arguments": {
                            "window_id": wid,
                            "steps": [
                                {"tool": "click", "target": "Go", "delivery_mode": "foreground"},
                                {"tool": "wait", "ms": 4000},
                                {"tool": "click", "target": "Go", "delivery_mode": "foreground"},
                            ],
                            "observe": False,
                        },
                    },
                )
                # Wait for live step-level progress to reach step 2 (wait) after step 1 (foreground click)
                deadline_p = time.monotonic() + 5.0
                while time.monotonic() < deadline_p:
                    line = mcp.p.stdout.readline()
                    if not line:
                        raise AssertionError("mcp closed while waiting for progress")
                    msg = json.loads(line)
                    if msg.get("method") == "notifications/progress" and msg.get("params", {}).get("progress") == 2:
                        break
                # Simulate real user mouse click on TakeoverWindow while step 2 (wait) is active
                subprocess.run(
                    [
                        "powershell",
                        "-NoProfile",
                        "-Command",
                        f"""
Add-Type 'using System;using System.Runtime.InteropServices;public class U{{
  [StructLayout(LayoutKind.Sequential)]public struct RECT{{public int L,T,R,B;}}
  [DllImport("user32.dll")]public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")]public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")]public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
}}';
$r = New-Object U+RECT
[void][U]::GetWindowRect([IntPtr]{other_wid}, [ref]$r)
$cx = [int](($r.L + $r.R) / 2); $cy = [int](($r.T + $r.B) / 2)
[void][U]::SetCursorPos($cx, $cy)
[U]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
[U]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
""",
                    ],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                resp = mcp.wait_rpc(req_id)
                fg_takeover_txt = "\n".join(c["text"] for c in resp["result"]["content"] if c["type"] == "text")
                fg_takeover_err = bool(resp["result"].get("isError"))
                fg_takeover_meta = resp["result"].get("_meta", {}).get("fastuse", {})
                assert fg_takeover_err and "cancelled" in fg_takeover_txt.lower(), fg_takeover_txt
                td = fg_takeover_meta.get("dismissal_ms")
                assert td is not None and td < 500.0, fg_takeover_meta
                print(f"Desktop foreground focus-takeover PASS (dismissal_ms={td:.2f}ms)")
            finally:
                other_ps.terminate()
                other_ps.wait(timeout=5)

            # Verify third click in takeover batch did NOT run (clicks should be 3: 2 earlier + 1 before wait)
            _, chk2_txt, _, _ = mcp.call("get_window_state", {"window_id": wid, "filter": "clicks="})
            assert "clicks=3" in chk2_txt, chk2_txt

            # 5. Stale token invalidation when window title changes
            _, st_tok_txt, _, _ = mcp.call(
                "get_window_state", {"window_id": wid, "max_elements": 60, "details": True}
            )
            sid = re.search(r"snapshot_id=(s\d+)", st_tok_txt).group(1)
            go_idx = re.search(r'\[(\d+)\] Button "Go"', st_tok_txt).group(1)
            _, _, _, err = mcp.call("act", {"window_id": wid, "steps": [{"tool": "click", "target": "NavTitle"}], "observe": False})
            assert not err
            _, stale_res, _, stale_err = mcp.call(
                "click", {"window_id": wid, "element_token": f"{sid}:{go_idx}"}
            )
            assert stale_err and "stale element_token" in stale_res, stale_res

            # 6. Cross-app coordination: Browser -> Desktop + unclear transition guard
            with ThreadingHTTPServer(("127.0.0.1", 0), CrossAppHandler) as srv, tempfile.TemporaryDirectory(
                prefix="fastuse-xapp-prof-"
            ) as profile, sync_playwright() as pw:
                threading.Thread(target=srv.serve_forever, daemon=True).start()
                base = f"http://127.0.0.1:{srv.server_port}"
                context = pw.chromium.launch_persistent_context(
                    profile,
                    executable_path=str(args.browser.resolve()),
                    headless=True,
                    env=dict(os.environ, FASTUSE_DATA_DIR=str(data_dir)),
                    ignore_default_args=["--disable-extensions"],
                    args=[f"--disable-extensions-except={extension}", f"--load-extension={extension}"],
                )
                try:
                    _ = context.service_workers[0] if context.service_workers else context.wait_for_event("serviceworker")
                    # Wait for bridge registration ("no tab yet" means host + worker are connected)
                    for _ in range(80):
                        _, b_txt, _, b_err = mcp.call("browser_state", {"session_id": "xapp"})
                        if b_err and "no tab yet" in b_txt:
                            break
                        time.sleep(0.1)
                    else:
                        raise AssertionError("browser bridge did not connect for cross-app test")
                    _, coord_txt, _, coord_err = mcp.call(
                        "coordinate",
                        {
                            "stages": [
                                {
                                    "name": "read-browser-token",
                                    "kind": "browser",
                                    "session_id": "xapp",
                                    "steps": [{"tool": "new_tab", "url": base + "/page"}],
                                    "extract": {"var": "token_code", "selector": "#token"},
                                    "verify": {"expect_state_nonempty": ["token_code"]},
                                },
                                {
                                    "name": "write-desktop-input",
                                    "kind": "desktop",
                                    "window_id": wid,
                                    "steps": [{"tool": "set_value", "target": "Edit:input", "value": "{{token_code}}"}],
                                    "verify": {"expect_text": "XFER-9472-OK"},
                                },
                            ]
                        },
                    )
                    assert not coord_err and "2/2 stage(s) verified" in coord_txt, coord_txt

                    # Unclear/missing destination transition must stop immediately
                    _, bad_coord, _, bad_err = mcp.call(
                        "coordinate",
                        {
                            "stages": [
                                {
                                    "name": "ok-browser",
                                    "kind": "browser",
                                    "session_id": "xapp",
                                    "steps": [{"tool": "click", "selector": "#go"}],
                                    "extract": {"var": "token_code", "selector": "#token"},
                                },
                                {
                                    "name": "missing-desktop",
                                    "kind": "desktop",
                                    "window": "NonExistentWindowXYZ999",
                                    "steps": [{"tool": "type_text", "text": "{{token_code}}"}],
                                },
                            ]
                        },
                    )
                    assert bad_err and "stopped at stage 2/2" in bad_coord, bad_coord
                    print("Cross-app browser->desktop coordination & transition stop PASS")
                finally:
                    context.close()
                    srv.shutdown()

            # 7. Deterministic workflow routing via `fastuse run --workflow ...`
            _, wf_save, _, wf_err = mcp.call(
                "workflow",
                {
                    "action": "save",
                    "name": "det_click_go",
                    "surface": "desktop",
                    "steps": [{"tool": "click", "target": "Go"}],
                },
            )
            assert not wf_err, wf_save
            run_proc = subprocess.run(
                [exe, "run", "--workflow", "det_click_go", json.dumps({"window_id": wid})],
                env=dict(os.environ, **env_base),
                capture_output=True,
                text=True,
                timeout=10,
            )
            assert run_proc.returncode == 0, run_proc.stderr
            run_meta1 = json.loads(run_proc.stderr.strip().splitlines()[-1])
            assert run_meta1["deterministic_routed"] is True and run_meta1["model_ms"] == 0.0, run_meta1

            run_proc2 = subprocess.run(
                [exe, "run", f'workflow:det_click_go {{"window_id": {wid}}}'],
                env=dict(os.environ, **env_base),
                capture_output=True,
                text=True,
                timeout=10,
            )
            assert run_proc2.returncode == 0, run_proc2.stderr
            run_meta = json.loads(run_proc2.stderr.strip().splitlines()[-1])
            assert run_meta["deterministic_routed"] is True and run_meta["model_ms"] == 0.0, run_meta
            print(f"Deterministic workflow route PASS (total_ms={run_meta['total_ms']}, injected_ms={run_meta['first_action_injected_ms']})")

            # 8. Combined browser + desktop local performance report & HTML dashboard
            rep_proc = subprocess.run(
                [exe, "report", "--json", "--html", str(dash_file)],
                env=dict(os.environ, **env_base),
                capture_output=True,
                text=True,
                timeout=10,
            )
            assert rep_proc.returncode == 0, rep_proc.stderr
            summary = json.loads(rep_proc.stdout)
            assert summary["desktop"]["reads_incremental"]["count"] >= 5, summary
            assert summary["desktop"]["dismissal_ms"]["p95_ms"] < 500.0, summary
            assert summary["cross_app"]["count"] >= 1, summary
            dash_html = dash_file.read_text(encoding="utf-8")
            assert "FastUse Combined Performance Dashboard" in dash_html
            assert "XFER-9472-OK" not in metrics_file.read_text(encoding="utf-8")  # zero PII/page contents stored
            assert "FastUseLargeFixture" not in metrics_file.read_text(encoding="utf-8")
            print("Combined performance report & privacy check PASS")

            mcp.close()
        finally:
            ps.terminate()
            ps.wait(timeout=5)


if __name__ == "__main__":
    main()
