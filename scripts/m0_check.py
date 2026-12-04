import sys, os
sys.path.insert(0, os.path.dirname(__file__))
from lspclient import Client, path_uri
root = sys.argv[1]
f = os.path.join(root, sys.argv[2])
c = Client([os.environ.get("COFFEE_CRAB_LS", "target/debug/coffee-crab-ls")], root)
print(c.initialize()[0]["capabilities"])
text = c.open(f)
d = c.wait_notification(lambda m: m.get("method") == "textDocument/publishDiagnostics", timeout=10)
print("diags:", len(d["params"]["diagnostics"]))
res, dt = c.request("textDocument/documentSymbol", {"textDocument": {"uri": path_uri(f)}})
def show(s, ind=0):
    for x in s:
        print("  " * ind + f"{x['name']} {x.get('detail') or ''} kind={x['kind']} L{x['selectionRange']['start']['line']+1}")
        show(x.get("children") or [], ind + 1)
show(res[:1]); print(f"{dt:.1f} ms")
# introduce a syntax error
c.notify("textDocument/didChange", {"textDocument": {"uri": path_uri(f), "version": 2}, "contentChanges": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "text": "class {{ "}]})
d = c.wait_notification(lambda m: m.get("method") == "textDocument/publishDiagnostics" and m["params"].get("version") == 2, timeout=10)
print("after edit:", [(x["range"]["start"], x["message"]) for x in d["params"]["diagnostics"]][:3])
c.shutdown()
