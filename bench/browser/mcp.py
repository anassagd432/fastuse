"""Tiny MCP stdio client for the browser baselines: works with any server command."""
import json, os, subprocess, time


class MCP:
    def __init__(self, cmd, env=None):
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                  bufsize=0, env=dict(os.environ, **(env or {})))
        self.n = 0
        self.progress = []
        self.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                "clientInfo": {"name": "bench", "version": "0"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, m):
        self.p.stdin.write((json.dumps(m) + "\n").encode())
        self.p.stdin.flush()

    def cancel(self, request_id, reason="cancelled by client"):
        self.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": request_id, "reason": reason}})

    def send_rpc(self, method, params):
        self.n += 1
        req_id = self.n
        self.send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        return req_id

    def wait_rpc(self, req_id):
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("mcp closed: " + self.p.stderr.read().decode(errors="ignore")[:500])
            try:
                r = json.loads(line)
            except ValueError:
                continue
            if r.get("method") == "notifications/progress":
                self.progress.append(r.get("params", {}))
                continue
            if r.get("id") == req_id:
                return r

    def rpc(self, method, params):
        req_id = self.send_rpc(method, params)
        return self.wait_rpc(req_id)

    def tools(self):
        return self.rpc("tools/list", {})["result"]["tools"]

    def call_full(self, name, args=None, progress_token=None):
        """-> (ms, text, n_images, is_error, meta, progress_events)"""
        self.progress.clear()
        t = time.perf_counter()
        params = {"name": name, "arguments": args or {}}
        if progress_token is not None:
            params["_meta"] = {"progressToken": progress_token}
        r = self.rpc("tools/call", params)
        ms = (time.perf_counter() - t) * 1000
        res = r.get("result", {})
        content = res.get("content", [])
        text = "\n".join(c.get("text", "") for c in content if c.get("type") == "text")
        imgs = sum(1 for c in content if c.get("type") == "image")
        meta = res.get("_meta", {}).get("fastuse", {})
        events = list(self.progress)
        if "error" in r:
            return ms, json.dumps(r["error"]), 0, True, meta, events
        return ms, text, imgs, bool(res.get("isError")), meta, events

    def call(self, name, args=None):
        """-> (ms, text, n_images, is_error)"""
        ms, text, imgs, is_err, _, _ = self.call_full(name, args)
        return ms, text, imgs, is_err

    def close(self):
        self.p.kill()
