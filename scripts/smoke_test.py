#!/usr/bin/env python3
"""End-to-end check: drives alembic-lsp the way an editor does.

    python3 scripts/smoke_test.py server/target/release/alembic-lsp path/to/versions/some_migration.py [--add-conflicts]

With --add-conflicts (use on a COPY of a versions folder), it then writes three
problem migrations next to the opened file and tells the server they changed.
"""
import json, os, queue, re, subprocess, sys, threading, time

binary, target = sys.argv[1], os.path.abspath(sys.argv[2])
add_conflicts = "--add-conflicts" in sys.argv
folder = os.path.dirname(target)
uri = lambda p: "file://" + p
text = open(target).read()
lines = text.splitlines()
proc = subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
inbox = queue.Queue()


def reader():
    while True:
        header = b""
        while not header.endswith(b"\r\n\r\n"):
            ch = proc.stdout.read(1)
            if not ch:
                return
            header += ch
        n = int(re.search(rb"Content-Length: (\d+)", header).group(1))
        inbox.put(json.loads(proc.stdout.read(n)))


threading.Thread(target=reader, daemon=True).start()
state = {"id": 0, "diags": {}, "registered": False}


def send(msg):
    body = json.dumps(msg).encode()
    proc.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    proc.stdin.flush()


def handle(msg):
    if msg.get("method") == "textDocument/publishDiagnostics":
        state["diags"][msg["params"]["uri"]] = msg["params"]["diagnostics"]
    elif msg.get("method") == "client/registerCapability":
        state["registered"] = True
        send({"jsonrpc": "2.0", "id": msg["id"], "result": None})


def drain(seconds=0.5):
    end = time.time() + seconds
    while time.time() < end:
        try:
            handle(inbox.get(timeout=0.1))
        except queue.Empty:
            pass


def request(method, params):
    state["id"] += 1
    rid = state["id"]
    send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    while True:
        msg = inbox.get(timeout=10)
        if msg.get("id") == rid and "method" not in msg:
            return msg.get("result", msg.get("error"))
        handle(msg)


def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})


def show_diagnostics(title):
    print(f"{title}:")
    found = [(u, d) for u, ds in sorted(state["diags"].items()) for d in ds]
    for u, d in found:
        sev = {1: "error", 2: "warning", 3: "info", 4: "hint"}[d["severity"]]
        print(f"  {os.path.basename(u)}:{d['range']['start']['line'] + 1} [{sev}] {d['message']}")
    if not found:
        print("  (none)")


def find_line(prefix):
    return next(i for i, l in enumerate(lines) if l.startswith(prefix))


request("initialize", {"processId": None, "rootUri": None,
                       "capabilities": {"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": True}}}})
notify("initialized", {})
t0 = time.time()
notify("textDocument/didOpen", {"textDocument": {"uri": uri(target), "languageId": "python", "version": 1, "text": text}})
drain()
print(f"folder: {folder} ({len([f for f in os.listdir(folder) if f.endswith('.py')])} .py files)")
print(f"watching files: {state['registered']}")
show_diagnostics(f"diagnostics after open ({time.time() - t0:.2f}s)")

rev_line = find_line("revision")
down_line = find_line("down_revision")
full = {"start": {"line": 0, "character": 0}, "end": {"line": len(lines), "character": 0}}
hints = request("textDocument/inlayHint", {"textDocument": {"uri": uri(target)}, "range": full})
print("\ninlay hints:")
for h in hints:
    print(f"  line {h['position']['line'] + 1}: {lines[h['position']['line']].strip()[:60]}  [{h['label']}]")

col = lines[down_line].index("'" if "'" in lines[down_line] else '"') + 2
pos = {"line": down_line, "character": col}
hover = request("textDocument/hover", {"textDocument": {"uri": uri(target)}, "position": pos})
print("\nhover on the parent:\n  " + (hover["contents"]["value"].replace("\n", "\n  ") if hover else "(none)"))
loc = request("textDocument/definition", {"textDocument": {"uri": uri(target)}, "position": pos})
print("go to definition:", f"{os.path.basename(loc['uri'])}:{loc['range']['start']['line'] + 1}" if loc else None)
rcol = lines[rev_line].index("'" if "'" in lines[rev_line] else '"') + 2
refs = request("textDocument/references", {"textDocument": {"uri": uri(target)}, "position": {"line": rev_line, "character": rcol},
                                           "context": {"includeDeclaration": False}})
print("children (references to this revision):", [os.path.basename(r["uri"]) for r in refs] or "none")
comp = request("textDocument/completion", {"textDocument": {"uri": uri(target)}, "position": pos})
print("completion in down_revision:", [(c["label"], c["detail"][:40]) for c in comp[:3]], f"... {len(comp)} total")

if add_conflicts:
    own = re.search(r"""^revision[^=]*=\s*['"]([^'"]+)""", text, re.M).group(1)
    parent = re.search(r"""^down_revision[^=]*=\s*['"]([^'"]+)""", text, re.M).group(1)
    made = {
        "zz_second_head.py": f'"""branch from the same parent\n\nRevision ID: zz_second_head\nRevises: {parent}\n"""\nrevision = "zz_second_head"\ndown_revision = "{parent}"\n',
        "zz_missing_parent.py": '"""points at nothing\n"""\nrevision = "zz_orphan"\ndown_revision = "does_not_exist"\n',
        "zz_duplicate.py": f'"""same id as the parent\n"""\nrevision = "{parent}"\ndown_revision = "zz_orphan"\n',
    }
    for name, src in made.items():
        open(os.path.join(folder, name), "w").write(src)
    notify("workspace/didChangeWatchedFiles", {"changes": [{"uri": uri(os.path.join(folder, n)), "type": 1} for n in made]})
    drain()
    show_diagnostics("\nafter adding three problem migrations on disk")
    actions = request("textDocument/codeAction", {"textDocument": {"uri": uri(target)}, "context": {"diagnostics": []},
                      "range": {"start": {"line": rev_line, "character": 0}, "end": {"line": rev_line, "character": 0}}})
    print("\nquick fixes on the open head:", [a["title"] for a in actions])
    for a in actions[:1]:
        for e in list(a["edit"]["changes"].values())[0]:
            r = e["range"]
            print(f"  line {r['start']['line'] + 1}: {lines[r['start']['line']][r['start']['character']:r['end']['character']]!r} -> {e['newText']!r}")
    for name in made:
        os.remove(os.path.join(folder, name))
    notify("workspace/didChangeWatchedFiles", {"changes": [{"uri": uri(os.path.join(folder, n)), "type": 3} for n in made]})
    drain()
    show_diagnostics("\nafter deleting them again")

request("shutdown", None)
notify("exit", None)
proc.wait(timeout=5)
print("\nexit code", proc.returncode, "| stderr:", proc.stderr.read().decode().strip() or "(none)")
