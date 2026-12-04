#!/usr/bin/env python3
"""End-to-end smoke test for coffee-crab-ls: a small stdlib-only LSP client.

Starts the server on a Java project, waits for the workspace to load and runs every
feature at positions it picks from the project's own sources: an interface with
implementations, a call to one of its methods, a JDK call, a library import, a
generated `Immutable*` type if there is one. Prints results and latencies. Then edits
an open file and checks the diagnostics: a syntax error, a javac type error at the
right range (Gradle projects) and an unused-import hint.

    python3 scripts/lsp_smoke.py /path/to/project [--server target/release/coffee-crab-ls] [--no-javac]
"""

import argparse
import json
import os
import queue
import re
import subprocess
import sys
import threading
import time
from pathlib import Path


class Client:
    def __init__(self, cmd, root, log):
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, cwd=root)
        self.next_id = 0
        self.pending = {}
        self.notifications = queue.Queue()
        self.lock = threading.Lock()
        threading.Thread(target=self._reader, daemon=True).start()

    def _send(self, msg):
        body = json.dumps(msg).encode()
        with self.lock:
            self.proc.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
            self.proc.stdin.flush()

    def _reader(self):
        f = self.proc.stdout
        while True:
            headers = {}
            while True:
                line = f.readline()
                if not line:
                    return
                line = line.strip()
                if not line:
                    break
                k, v = line.decode().split(":", 1)
                headers[k.lower()] = v.strip()
            msg = json.loads(f.read(int(headers["content-length"])))
            if "id" in msg and "method" in msg:
                # server -> client request (progress tokens, registrations)
                self._send({"jsonrpc": "2.0", "id": msg["id"], "result": None})
            elif "id" in msg:
                q = self.pending.pop(msg["id"], None)
                if q:
                    q.put(msg)
            else:
                self.notifications.put(msg)

    def request(self, method, params, timeout=120):
        self.next_id += 1
        q = queue.Queue()
        self.pending[self.next_id] = q
        t0 = time.time()
        self._send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        msg = q.get(timeout=timeout)
        dt = (time.time() - t0) * 1000
        if "error" in msg:
            raise RuntimeError(f"{method}: {msg['error']}")
        return msg.get("result"), dt

    def notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def wait_notification(self, pred, timeout):
        end = time.time() + timeout
        while time.time() < end:
            try:
                m = self.notifications.get(timeout=max(0.1, end - time.time()))
            except queue.Empty:
                break
            if pred(m):
                return m
        return None


def uri(p):
    return Path(p).resolve().as_uri()


SKIP_DIRS = {".git", ".gradle", ".idea", "build", "target", "out", "node_modules"}


def java_files(root):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
        for f in sorted(filenames):
            if f.endswith(".java"):
                yield Path(dirpath) / f


def position(path, line, col):
    """LSP (UTF-16) position one character into the token at `col` of a line."""
    text = Path(path).read_text(errors="replace").splitlines()[line]
    return str(path), {"line": line, "character": len(text[:col].encode("utf-16-le")) // 2 + 1}


def find_in(path, regex, group=1):
    """Position of the regex group in the first matching line of a file."""
    for i, l in enumerate(Path(path).read_text(errors="replace").splitlines()):
        m = re.search(regex, l)
        if m:
            return position(path, i, m.start(group))
    return None


def strip_generics(s):
    prev = None
    while prev != s:
        prev, s = s, re.sub(r"<[^<>]*>", "", s)
    return s


IFACE = re.compile(r"^public\s+interface\s+(\w+)", re.M)
SUPERS = re.compile(r"\b(?:implements|extends)\s+([^{;]+)\{")
ABSTRACT = re.compile(r"^(?: {1,4}|\t)(?![ \t])(?!default\b|static\b|private\b|return\b)(?:public\s+|abstract\s+)*(?:<[^>]+>\s+)?[\w.<>\[\]?, ]+?\s+(\w+)\([^)]*\);\s*$")


def pick_targets(root):
    """An interface with implementations, one of its methods and a call site of it."""
    files = [p for p in java_files(root) if "/src/main/java/" in str(p)] or list(java_files(root))
    texts = {p: p.read_text(errors="replace") for p in files}
    implementors = {}
    for p, t in texts.items():
        for m in SUPERS.finditer(t):
            for name in strip_generics(m.group(1)).split(","):
                words = re.findall(r"[A-Za-z_]\w*", name)
                name = words[-1] if words else ""
                if name:
                    implementors.setdefault(name, set()).add(p)
    ifaces = []
    for p, t in texts.items():
        for m in IFACE.finditer(t):
            n = len(implementors.get(m.group(1), set()) - {p})
            if n >= 2:
                ifaces.append((n, m.group(1), p))
    ifaces.sort(key=lambda x: (-x[0], x[1]))
    for _, name, ipath in ifaces[:200]:
        methods = [m.group(1) for l in texts[ipath].splitlines() if (m := ABSTRACT.match(l))]
        for meth in methods:
            call = re.compile(r"\.(" + re.escape(meth) + r")\(")
            for p, t in texts.items():
                if p == ipath or not re.search(r"\b" + re.escape(name) + r"\b", t) or not call.search(t):
                    continue
                if not re.search(r"^\s*(public\s+|final\s+|abstract\s+)*class\s", t, re.M):
                    continue
                site = find_in(p, call)
                decl = find_in(ipath, r"^public\s+interface\s+(\w+)")
                impl = next(iter(sorted(implementors[name] - {ipath})))
                return {"iface": name, "iface_file": ipath, "iface_decl": decl, "method": meth, "call": site,
                        "call_file": p, "impl_file": impl}
    raise SystemExit("no interface with two implementations and a call site found")


def pick_optional(root, project_types):
    """Positions for library navigation, if the project has them."""
    out = {}
    for p in java_files(root):
        t = p.read_text(errors="replace")
        if "jdk" not in out and re.search(r"\bList\.of\(", t):
            out["jdk"] = find_in(p, r"\bList\.(of)\(")
        if "lib" not in out:
            for m in re.finditer(r"^import\s+((?:org|com|io|net)\.[\w.]+\.([A-Z]\w+));", t, re.M):
                if m.group(2) not in project_types:
                    out["lib"] = find_in(p, r"^import\s+[\w.]+\.(" + m.group(2) + r");")
                    out["lib_name"] = m.group(2)
                    break
        if "gen" not in out:
            m = re.search(r"\b(Immutable\w+)\.builder\(\)", t)
            if m:
                out["gen"] = find_in(p, r"\bImmutable\w+\.(builder)\(\)")
        if len(out) >= 4:
            break
    return out


def short(loc, root):
    if not loc:
        return "-"
    if isinstance(loc, list):
        return f"{len(loc)} locations" + (f", first {short(loc[0], root)}" if loc else "")
    u = loc.get("uri") or loc.get("targetUri")
    r = loc.get("range") or loc.get("targetSelectionRange")
    p = u.replace("file://", "")
    if p.startswith(str(root)):
        p = p[len(str(root)) + 1:]
    elif "/.cache/coffee-crab-ls/" in p:
        rest = p.split("/.cache/coffee-crab-ls/", 1)[1].split("/", 1)[1]
        kind, _, tail = rest.partition("/")
        p = f"<{kind}>/" + (tail.split("/", 2)[-1] if kind == "lib" else tail)
    return f"{p}:{r['start']['line'] + 1}:{r['start']['character'] + 1}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("root")
    ap.add_argument("--server", default=str(Path(__file__).resolve().parent.parent / "target/release/coffee-crab-ls"))
    ap.add_argument("--log", default=os.environ.get("COFFEE_CRAB_SMOKE_LOG", "/dev/null"))
    ap.add_argument("--no-javac", action="store_true", help="do not expect javac diagnostics")
    a = ap.parse_args()
    root = Path(a.root).resolve()
    gradle = any((root / f).is_file() for f in ("settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"))
    expect_javac = gradle and not a.no_javac

    t0 = time.time()
    tg = pick_targets(root)
    project_types = {p.stem for p in java_files(root)}
    opt = pick_optional(root, project_types)
    print(f"targets picked in {time.time() - t0:.1f} s: {tg['iface']}.{tg['method']}() called in {tg['call_file'].relative_to(root)}")

    log = open(a.log, "w")
    c = Client([a.server], root, log)
    t0 = time.time()
    _, dt = c.request("initialize", {
        "processId": os.getpid(),
        "rootUri": uri(root),
        "workspaceFolders": [{"uri": uri(root), "name": root.name}],
        "capabilities": {
            "window": {"workDoneProgress": True},
            "workspace": {"didChangeWatchedFiles": {"dynamicRegistration": True}, "symbol": {}},
            "textDocument": {"hover": {"contentFormat": ["markdown"]}, "definition": {"linkSupport": False}},
            "general": {"positionEncodings": ["utf-16"]},
        },
    })
    c.notify("initialized", {})
    print(f"initialize: {dt:.0f} ms")
    end = c.wait_notification(lambda m: m.get("method") == "$/progress" and m["params"]["value"].get("kind") == "end", 1800)
    print(f"workspace loaded in {time.time() - t0:.1f} s" + ("" if end else " (no progress end seen)"))

    ok = True

    def run(label, method, params, check=None, show=None):
        nonlocal ok
        try:
            res, dt = c.request(method, params)
        except Exception as e:  # noqa
            print(f"FAIL {label}: {e}")
            ok = False
            return None
        good = res is not None and (check is None or check(res))
        ok &= good
        print(f"{'ok  ' if good else 'FAIL'} {label:48} {dt:7.1f} ms  {(show or (lambda r: str(r)[:100]))(res)}")
        return res

    def pos_params(path, pos):
        return {"textDocument": {"uri": uri(path)}, "position": pos}

    def text_at(loc):
        """The source text a location's range covers."""
        loc = loc[0] if isinstance(loc, list) else loc
        if not loc:
            return None
        p = (loc.get("uri") or loc.get("targetUri")).replace("file://", "")
        r = loc.get("range") or loc.get("targetSelectionRange")
        line = Path(p).read_text(errors="replace").splitlines()[r["start"]["line"]]
        utf16 = line.encode("utf-16-le")
        return utf16[r["start"]["character"] * 2:r["end"]["character"] * 2].decode("utf-16-le") if r["start"]["line"] == r["end"]["line"] else line

    in_cache = lambda r: bool(r) and "/.cache/coffee-crab-ls/" in (r[0] if isinstance(r, list) else r)["uri"]
    hover_text = lambda r: (r["contents"]["value"].split("```")[1].strip().splitlines() or [""])[-1][:90] if r and "```" in r["contents"]["value"] else str(r)[:90]
    loc = lambda r: short(r, root)
    iface, meth = tg["iface"], tg["method"]

    # the interface, from an implementation's `implements` clause
    p = find_in(tg["impl_file"], r"\b(" + iface + r")\b")
    run(f"definition {iface} (type)", "textDocument/definition", pos_params(*p), check=lambda r: text_at(r) == iface, show=loc)
    run(f"hover {iface}", "textDocument/hover", pos_params(*p), show=hover_text)

    # a call to one of its methods
    p = tg["call"]
    run(f"definition {meth}() call", "textDocument/definition", pos_params(*p), check=lambda r: text_at(r) == meth, show=loc)
    run(f"hover {meth}", "textDocument/hover", pos_params(*p), check=lambda r: meth in r["contents"]["value"], show=hover_text)
    run(f"references {meth}", "textDocument/references", {**pos_params(*p), "context": {"includeDeclaration": True}}, check=lambda r: len(r) >= 2, show=loc)
    run(f"implementation {meth}", "textDocument/implementation", pos_params(*p), check=lambda r: len(r) >= 1, show=loc)
    items = run(f"prepareCallHierarchy {meth}", "textDocument/prepareCallHierarchy", pos_params(*p), show=lambda r: r[0]["name"] if r else "-")
    if items:
        run("callHierarchy/incomingCalls", "callHierarchy/incomingCalls", {"item": items[0]}, check=lambda r: len(r) >= 1, show=lambda r: f"{len(r)} callers, first {r[0]['from']['name']}")
        run("callHierarchy/outgoingCalls", "callHierarchy/outgoingCalls", {"item": items[0]}, show=lambda r: f"{len(r)} callees")

    th = run(f"prepareTypeHierarchy {iface}", "textDocument/prepareTypeHierarchy", pos_params(*tg["iface_decl"]), show=lambda r: r[0]["name"] if r else "-")
    if th:
        run("typeHierarchy/subtypes", "typeHierarchy/subtypes", {"item": th[0]}, check=lambda r: len(r) >= 2, show=lambda r: ", ".join(x["name"] for x in r)[:100])
        run("typeHierarchy/supertypes", "typeHierarchy/supertypes", {"item": th[0]}, show=lambda r: ", ".join(x["name"] for x in r)[:100])

    if "jdk" in opt:
        run("definition List.of (JDK)", "textDocument/definition", pos_params(*opt["jdk"]), check=lambda r: in_cache(r) and "java/util/List.java" in loc(r), show=loc)
        run("hover List.of (JDK)", "textDocument/hover", pos_params(*opt["jdk"]), show=hover_text)
    if "lib" in opt:
        name = opt["lib_name"]
        run(f"definition {name} (library)", "textDocument/definition", pos_params(*opt["lib"]), check=in_cache, show=loc)
        run(f"hover {name} (library)", "textDocument/hover", pos_params(*opt["lib"]), show=hover_text)
    if "gen" in opt:
        run("definition Immutable*.builder() (generated)", "textDocument/definition", pos_params(*opt["gen"]), check=in_cache, show=loc)

    humps = re.findall(r"[A-Z][a-z0-9]*", iface)
    abbrev = "".join(h[0] for h in humps[:-1]) + humps[-1][:2] if len(humps) >= 2 else iface[:3]
    run(f"workspace/symbol {iface}", "workspace/symbol", {"query": iface}, check=lambda r: any(x["name"] == iface for x in r), show=lambda r: f"{len(r)} hits, first {r[0]['name']}" if r else "-")
    run(f"workspace/symbol {abbrev}", "workspace/symbol", {"query": abbrev}, check=lambda r: any(x["name"] == iface for x in r), show=lambda r: f"{len(r)} hits")
    run(f"documentSymbol {tg['iface_file'].name}", "textDocument/documentSymbol", {"textDocument": {"uri": uri(tg["iface_file"])}}, check=lambda r: len(r) > 0, show=lambda r: f"{len(r)} top-level")

    # edits in the file with the call: shift it down a line and add a broken method
    path = tg["call_file"]
    text = path.read_text()
    lines = text.splitlines()
    pkg_line = next((i for i, l in enumerate(lines) if l.startswith("package ")), -1)
    last_brace = max(i for i, l in enumerate(lines) if l.rstrip().endswith("}"))
    if lines[last_brace].strip() != "}":
        raise SystemExit(f"{path}: the last line with a closing brace holds more than the brace")
    c.notify("textDocument/didOpen", {"textDocument": {"uri": uri(path), "languageId": "java", "version": 1, "text": text}})
    ins = lambda line, s: {"range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 0}}, "text": s}
    method_line = last_brace + 2  # after the comment line, inside the new method
    c.notify("textDocument/didChange", {
        "textDocument": {"uri": uri(path), "version": 2},
        "contentChanges": [ins(pkg_line + 1, "// coffee-crab-ls smoke test\n"),
                           ins(last_brace + 1, "  static void coffeeCrabSmoke() {\n    int broken = ;\n  }\n")],
    })
    d = c.wait_notification(lambda m: m.get("method") == "textDocument/publishDiagnostics" and m["params"].get("version") == 2, 10)
    good = bool(d and d["params"]["diagnostics"])
    ok &= good
    print(f"{'ok  ' if good else 'FAIL'} syntax error diagnostic after edit             {len(d['params']['diagnostics']) if d else 0} diagnostics")
    p = (tg["call"][0], {"line": tg["call"][1]["line"] + 1, "character": tg["call"][1]["character"]})
    run("definition after edit (shifted line)", "textDocument/definition", pos_params(*p), check=lambda r: bool(r), show=loc)

    if expect_javac:
        # a type error: javac reports it at the literal
        t0 = time.time()
        c.notify("textDocument/didChange", {
            "textDocument": {"uri": uri(path), "version": 3},
            "contentChanges": [{"range": {"start": {"line": method_line, "character": 0}, "end": {"line": method_line + 1, "character": 0}}, "text": "    String typeError = 42;\n"}],
        })
        is_javac = lambda m: m.get("method") == "textDocument/publishDiagnostics" and m["params"].get("version") == 3 and any(x.get("source") == "javac" for x in m["params"]["diagnostics"])
        d = c.wait_notification(is_javac, 180)
        errs = [x for x in (d["params"]["diagnostics"] if d else []) if x.get("severity") == 1]
        good = len(errs) == 1 and errs[0]["range"]["start"] == {"line": method_line, "character": 23} and errs[0]["range"]["end"] == {"line": method_line, "character": 25}
        ok &= good
        first = errs[0]["message"].splitlines()[0] if errs else "-"
        print(f"{'ok  ' if good else 'FAIL'} javac type error diagnostic                     {(time.time() - t0) * 1000:7.1f} ms  {len(errs)} errors: {first}")

    # back to the original text plus an unused import: a hint tagged unnecessary, no errors
    t0 = time.time()
    c.notify("textDocument/didChange", {
        "textDocument": {"uri": uri(path), "version": 4},
        "contentChanges": [{"text": "\n".join(lines[:pkg_line + 1] + ["import java.util.concurrent.atomic.AtomicLong;"] + lines[pkg_line + 1:]) + "\n"}],
    })
    has_hint = lambda m: m.get("method") == "textDocument/publishDiagnostics" and m["params"].get("version") == 4 and any(1 in x.get("tags", []) for x in m["params"]["diagnostics"])
    d = c.wait_notification(has_hint, 30)
    good = bool(d) and not any(x.get("severity") == 1 for x in d["params"]["diagnostics"])
    ok &= good
    print(f"{'ok  ' if good else 'FAIL'} unused import hint                              {(time.time() - t0) * 1000:7.1f} ms  {[x['message'] for x in d['params']['diagnostics']][:3] if d else '-'}")
    c.notify("textDocument/didClose", {"textDocument": {"uri": uri(path)}})

    # a branch switch: many files change on disk; requests stay responsive meanwhile
    changed = list(java_files(root))[:1500]
    c.notify("workspace/didChangeWatchedFiles", {"changes": [{"uri": uri(f), "type": 2} for f in changed]})
    run(f"definition while re-indexing {len(changed)} files", "textDocument/definition", pos_params(*tg["call"]), check=lambda r: text_at(r) == meth, show=loc)
    time.sleep(2)
    run("references after re-indexing", "textDocument/references", {**pos_params(*tg["call"]), "context": {"includeDeclaration": True}}, check=lambda r: len(r) >= 2, show=loc)

    try:
        rss = next(l for l in open(f"/proc/{c.proc.pid}/status") if l.startswith("VmRSS")).split()[1]
        print(f"server RSS: {int(rss) // 1024} MB")
    except OSError:
        pass

    c.request("shutdown", None)
    c.notify("exit", None)
    c.proc.wait(timeout=10)
    print("all ok" if ok else "SOME CHECKS FAILED")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
