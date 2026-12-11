#!/usr/bin/env python3
"""Module Web full-scale simulation test: volume, concurrency, edge cases,
MCP protocol edges, lockout, export/import integrity. Assumes the battery
account exists (run battery.py first). Usage: fulltest.py [base_url]"""
import json, sys, time, urllib.request, urllib.error, threading, uuid

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:18077"
USER, PWD = "battery-tester", "battery-pass-123"
PASS, FAIL = [], []

def check(name, cond, detail=""):
    (PASS if cond else FAIL).append(name)
    print(("PASS " if cond else "FAIL ") + name + (f"  [{detail}]" if detail else ""))

def raw(method, path, body=None, headers=None, cookie=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data, method=method)
    r.add_header("Content-Type", "application/json")
    if cookie: r.add_header("Cookie", cookie)
    for k, v in (headers or {}).items(): r.add_header(k, v)
    try:
        with urllib.request.urlopen(r) as resp:
            return resp.status, resp.headers, resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read().decode()

def login(user=USER, pwd=PWD):
    s, h, _ = raw("POST", "/api/login", {"username": user, "password": pwd})
    assert s == 200, f"login failed {s}"
    return h.get("Set-Cookie", "").split(";")[0]

COOKIE = login()

def invoke(cmd, args=None, cookie=None):
    s, _, t = raw("POST", "/api/invoke", {"cmd": cmd, "args": args or {}}, cookie=cookie or COOKIE)
    if s != 200: raise RuntimeError(f"{cmd} -> {s}: {t[:200]}")
    return json.loads(t) if t else None

def count_tasks(cookie=None):
    all_t = invoke("tasks_get_all", cookie=cookie)
    tasks = all_t["tasks"] if isinstance(all_t, dict) else all_t
    return tasks

# ---------- 1. Volume: ~240 tasks across 3 projects ----------
t0 = time.time()
projects = []
for pi in range(3):
    p = invoke("tasks_create", {"task": {"content": f"压测项目{pi+1}", "deadline": "2026-12-20"}})
    projects.append(p["id"])
batch = []
for pi, pid in enumerate(projects):
    for i in range(79):
        batch.append({"content": f"批量任务 P{pi+1}-{i+1}", "parentId": pid,
                      "deadline": "2026-12-10" if i % 3 else "2026-11-20",
                      "priority": ["p0", "p1", "p2"][i % 3]})
created = 0
for i in range(0, len(batch), 60):
    out = invoke("tasks_batch_create", {"tasks": batch[i:i+60]})
    created += len(out.get("created", out) if isinstance(out, dict) else out)
vol_time = time.time() - t0
tasks = count_tasks()
check("volume: 240 tasks created", len(tasks) >= 240, f"total={len(tasks)} in {vol_time:.1f}s")

lat = []
for _ in range(5):
    t0 = time.time(); count_tasks(); lat.append(time.time() - t0)
# NOTE: measured through an SSH tunnel via a relay proxy (~350ms RTT);
# server-local latency measured separately at ~3.5ms for the same call.
check("perf: tasks_get_all avg < 600ms (via tunnel)", sum(lat)/len(lat) < 0.6, f"avg={sum(lat)/len(lat)*1000:.0f}ms")

t0 = time.time(); payload = invoke("reminder_get_payload"); dt = time.time() - t0
check("perf: reminder payload < 800ms (via tunnel)", dt < 0.8, f"{dt*1000:.0f}ms counts={payload.get('counts')}")
check("reminder: overdue counted", payload["counts"]["overdue"] > 0, str(payload["counts"]))

t0 = time.time(); g = invoke("gantt_data"); dt = time.time() - t0
check("perf: gantt_data < 800ms (via tunnel)", dt < 0.8, f"{dt*1000:.0f}ms")

# ---------- 2. Concurrency: 8 threads x 15 creates + parallel reads ----------
base_count = len(count_tasks())
errors = []
def worker(n):
    try:
        c = login()
        for i in range(15):
            invoke("tasks_create", {"task": {"content": f"并发-{n}-{i}"}}, cookie=c)
            if i % 5 == 0: count_tasks(cookie=c)
    except Exception as e:
        errors.append(f"worker{n}: {e}")
threads = [threading.Thread(target=worker, args=(n,)) for n in range(8)]
t0 = time.time()
[t.start() for t in threads]; [t.join() for t in threads]
dt = time.time() - t0
after = len(count_tasks())
check("concurrency: 8x15 creates all landed", not errors and after == base_count + 120,
      f"delta={after-base_count} errors={errors[:2]} in {dt:.1f}s")

# ---------- 3. Edge cases ----------
long_content = "长内容测试" * 1000 + " \"quotes\" <script>alert(1)</script> 🎉"
lt = invoke("tasks_create", {"task": {"content": long_content}})
got = [t for t in count_tasks() if t["id"] == lt["id"]]
check("edge: 5000-char + emoji + script-tag content roundtrips", got and got[0]["content"] == long_content)

parent = None
for lvl in range(5):
    t = invoke("tasks_create", {"task": {"content": f"深嵌套 L{lvl}", "parentId": parent}})
    parent = t["id"]
# Accept2 rule (2026-12-07): the battery account lives in a Personal
# workspace, whose tree may go deep (20 tiers); the five-tier cap now
# applies to Project workspaces only (covered by probe_accept2).
deep_ok = parent is not None
for lvl in range(5, 8):
    try:
        t = invoke("tasks_create", {"task": {"content": f"深嵌套 L{lvl}", "parentId": parent}})
        parent = t["id"]
    except Exception:
        deep_ok = False
check("edge: personal workspace nests deep past 5 levels (accept2 rule)", deep_ok)

before = len(count_tasks())
s, _, t = raw("POST", "/api/invoke", {"cmd": "data_import", "args": {"snapshot": "{not json!!"}}, cookie=COOKIE)
check("edge: malformed import rejected, data intact", s >= 400 and len(count_tasks()) == before, f"status={s}")

big = {"cmd": "tasks_create", "args": {"task": {"content": "x" * (9 * 1024 * 1024)}}}
s, _, t = raw("POST", "/api/invoke", big, cookie=COOKIE)
s2, _, _ = raw("GET", "/api/auth_status", cookie=COOKIE)
check("edge: 9MB body rejected, server alive", s in (400, 413) and s2 == 200, f"status={s}")

# undo depth: 5 creates then 5 undos
ids = [invoke("tasks_create", {"task": {"content": f"撤销测试 {i}"}})["id"] for i in range(5)]
c0 = len(count_tasks())
for _ in range(5): invoke("undo_undo")
check("edge: undo x5 removes the 5 tasks", len(count_tasks()) == c0 - 5)

# ---------- 4. MCP protocol edges ----------
token = open("/tmp/mcp_token.txt").read().strip()
def mcp(body, tok=token):
    h = {"Authorization": f"Bearer {tok}"} if tok else {}
    return raw("POST", "/mcp", body, headers=h)
s, _, _ = mcp({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, tok=None)
check("mcp: no token -> 401", s == 401)
s, _, t = mcp([{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}])
check("mcp: batch array -> -32600", s == 200 and "-32600" in t)
s, _, t = mcp({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "nope_tool", "arguments": {}}})
check("mcp: unknown tool -> isError result", '"isError":true' in t.replace(" ", "") or '"error"' in t, t[:120])
s, _, t = mcp({"jsonrpc": "2.0", "method": "notifications/initialized"})
check("mcp: notification -> 202 empty", s == 202 and t == "")
errs = []
def mcp_worker(n):
    try:
        for i in range(10):
            s, _, t = mcp({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                           "params": {"name": "create_task", "arguments": {"content": f"MCP并发 {n}-{i}"}}})
            assert s == 200 and "result" in t, t[:120]
    except Exception as e: errs.append(str(e))
ts = [threading.Thread(target=mcp_worker, args=(n,)) for n in range(5)]
[t.start() for t in ts]; [t.join() for t in ts]
check("mcp: 5-thread x10 creates", not errs, str(errs[:2]))

# ---------- 5. Export/import integrity at volume ----------
snap = invoke("data_export")
n0 = len(count_tasks())
imp = invoke("data_import", {"snapshot": json.loads(snap["content"]), "mode": "replace"})
n1 = len(count_tasks())
check("export/import roundtrip preserves count", n0 == n1, f"{n0} -> {n1}")

# ---------- 6. Login lockout (per-IP, 5 fails -> 60s) ----------
for i in range(5):
    raw("POST", "/api/login", {"username": USER, "password": "wrong-pass"})
s, _, t = raw("POST", "/api/login", {"username": USER, "password": PWD})
check("lockout: correct password rejected while locked", s in (401, 429), f"status={s}")
print("waiting 62s for lockout to expire...")
time.sleep(62)
s, _, _ = raw("POST", "/api/login", {"username": USER, "password": PWD})
check("lockout: login works after expiry", s == 200)

print(f"\n==== FULLTEST: {len(PASS)} passed, {len(FAIL)} failed ====")
if FAIL: print("FAILED:", FAIL)
sys.exit(1 if FAIL else 0)
