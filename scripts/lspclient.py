"""Minimal stdlib-only LSP client used for smoke tests."""
import json
import os
import queue
import subprocess
import threading
import time


def path_uri(p):
    from urllib.parse import quote
    return "file://" + quote(os.path.abspath(p))


class Client:
    def __init__(self, cmd, root, env=None, stderr=None):
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=stderr, env=env)
        self.root = root
        self.next_id = 1
        self.responses = {}
        self.notifications = queue.Queue()
        self.cv = threading.Condition()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        f = self.proc.stdout
        while True:
            headers = {}
            while True:
                line = f.readline()
                if not line:
                    return
                line = line.decode().strip()
                if not line:
                    break
                k, v = line.split(":", 1)
                headers[k.lower()] = v.strip()
            body = f.read(int(headers["content-length"]))
            msg = json.loads(body)
            if "id" in msg and ("result" in msg or "error" in msg):
                with self.cv:
                    self.responses[msg["id"]] = msg
                    self.cv.notify_all()
            elif "id" in msg:  # server -> client request
                self._send({"jsonrpc": "2.0", "id": msg["id"], "result": None})
                self.notifications.put(msg)
            else:
                self.notifications.put(msg)

    def _send(self, msg):
        data = json.dumps(msg).encode()
        self.proc.stdin.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)
        self.proc.stdin.flush()

    def request(self, method, params, timeout=120):
        i = self.next_id
        self.next_id += 1
        t0 = time.time()
        self._send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        with self.cv:
            while i not in self.responses:
                if not self.cv.wait(timeout=timeout):
                    raise TimeoutError(method)
            msg = self.responses.pop(i)
        dt = (time.time() - t0) * 1000
        if "error" in msg:
            raise RuntimeError(f"{method}: {msg['error']}")
        return msg["result"], dt

    def notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def initialize(self, init_options=None):
        res, dt = self.request("initialize", {
            "processId": os.getpid(),
            "rootUri": path_uri(self.root),
            "workspaceFolders": [{"uri": path_uri(self.root), "name": os.path.basename(self.root)}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "window": {"workDoneProgress": True},
                "workspace": {"didChangeWatchedFiles": {"dynamicRegistration": True}, "symbol": {"resolveSupport": {"properties": ["location.range"]}}},
                "textDocument": {"hover": {"contentFormat": ["markdown", "plaintext"]},
                                 "documentSymbol": {"hierarchicalDocumentSymbolSupport": True},
                                 "publishDiagnostics": {"versionSupport": True}},
            },
            "initializationOptions": init_options or {},
        })
        self.notify("initialized", {})
        return res, dt

    def wait_notification(self, pred, timeout=300):
        deadline = time.time() + timeout
        skipped = []
        try:
            while time.time() < deadline:
                try:
                    msg = self.notifications.get(timeout=max(0.01, deadline - time.time()))
                except queue.Empty:
                    break
                if pred(msg):
                    return msg
                skipped.append(msg)
        finally:
            for m in skipped:
                self.notifications.put(m)
        return None

    def open(self, path):
        with open(path, encoding="utf-8") as f:
            text = f.read()
        self.notify("textDocument/didOpen", {"textDocument": {"uri": path_uri(path), "languageId": "java", "version": 1, "text": text}})
        return text

    def shutdown(self):
        try:
            self.request("shutdown", None, timeout=10)
            self.notify("exit", None)
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()
