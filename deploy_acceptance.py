#!/usr/bin/env python3
"""Deploy acceptance for module-web (MANDATORY after every deploy).

Covers the 2026-12-07 collab2.js incident: a frontend file existed in the
repo but was unreadable by the service user on the server, so it 404'd
after login and killed homepage init.

Checks:
 1. Register a FRESH test account, log in with it.
 2. Fetch the homepage HTML and EVERY static asset it references
    (script src / link href), assert HTTP 200; for .js assets assert a
    JavaScript content type and a non-trivial body.
 3. Also probe every file under views/ referenced or not via the known
    view list, plus settings.html / workspaces.html / today.html.
 4. API-level view smoke with the fresh account: settings (config_get),
    board/collab (messages list), dispatch (dispatch_list), merged
    (merged view invoke), inbox (notifications), reviews, proposals.
 5. Assert GET /views/collab2.js == 200 specifically (regression pin).

Usage: deploy_acceptance.py <base_url>
Exit code 0 = all pass. Run against sandbox first, then production
(with fresh test accounts only; never the owner's real account).
"""
import json, re, sys, time, urllib.request, urllib.error

B = sys.argv[1].rstrip("/")
results = []
def check(name, cond, extra=""):
    results.append(bool(cond))
    print(("PASS " if cond else "FAIL ") + name + (f"  [{extra}]" if extra and not cond else ""))

def req(method, path, body=None, cookie=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(B + path, data=data, method=method)
    r.add_header("Content-Type", "application/json")
    if cookie: r.add_header("Cookie", cookie)
    try:
        with urllib.request.urlopen(r) as resp:
            return resp.status, resp.headers, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read()

def jreq(method, path, body=None, cookie=None):
    s, h, raw = req(method, path, body, cookie)
    try: return s, h, json.loads(raw.decode())
    except Exception: return s, h, {"raw": raw[:200]}

def cookie_of(h):
    c = h.get("Set-Cookie", "").split(";")[0]
    return c if c.startswith("mw_session=") else None

def inv(cookie, cmd, args=None, ws=None):
    body = {"cmd": cmd, "args": args or {}}
    if ws: body["workspaceId"] = ws
    s, _, b = jreq("POST", "/api/invoke", body, cookie)
    return s, b

# ---------- 1. fresh account ----------
uname = f"accept-{int(time.time())}"
s, h, b = jreq("POST", "/api/register", {"username": uname, "password": "accept-pass-123"})
ck = cookie_of(h)
check("register fresh test account", s == 200 and ck, f"{s} {b}")
if not ck:
    print(f"\n{sum(results)}/{len(results)} passed"); sys.exit(1)
s, _, b = jreq("GET", "/api/auth_status", cookie=ck)
check("auth_status after register", s == 200 and b.get("setup") is True, f"{s} {b}")
s, _, w = jreq("GET", "/api/workspaces", cookie=ck)
personal = None
for ws in w.get("workspaces", []):
    if ws.get("mode") == "personal": personal = ws.get("id")
check("personal workspace exists", bool(personal), f"{w}")

# ---------- 2. homepage static assets ----------
s, _, raw = req("GET", "/", cookie=ck)
html = raw.decode("utf-8", "replace")
check("homepage 200", s == 200, f"{s}")
refs = sorted(set(re.findall(r'(?:src|href)="([^"#]+)"', html)))
refs = [r for r in refs if not r.startswith(("http://", "https://", "data:", "mailto:"))]
check("homepage references assets", len(refs) >= 10, f"{len(refs)} refs")
bad = []
for r in refs:
    path = "/" + r.lstrip("/")
    s2, h2, body = req("GET", path, cookie=ck)
    ct = h2.get("Content-Type", "")
    ok = s2 == 200
    if r.endswith(".js"):
        ok = ok and ("javascript" in ct or "ecmascript" in ct) and len(body) > 100
    if not ok: bad.append(f"{r} -> {s2} {ct} {len(body)}B")
check("all homepage assets 200 (+JS type)", not bad, "; ".join(bad))

# regression pin for the incident
s, h, body = req("GET", "/views/collab2.js", cookie=ck)
check("REGRESSION PIN /views/collab2.js 200 + JS",
      s == 200 and "javascript" in h.get("Content-Type", "") and b"DispatchView" in body,
      f"{s} {h.get('Content-Type','')}")

# ---------- 3. all view files + aux pages ----------
for v in ["board", "collab2", "completed", "deadline", "gantt", "hierarchy", "notes", "reports"]:
    s, _, _ = req("GET", f"/views/{v}.js", cookie=ck)
    check(f"view file {v}.js 200", s == 200, f"{s}")
for pg in ["settings.html", "workspaces.html", "today.html", "app.js", "api-bridge.js"]:
    s, _, _ = req("GET", "/" + pg, cookie=ck)
    check(f"page {pg} 200", s == 200, f"{s}")

# ---------- 4. view API smoke ----------
s, b = inv(ck, "config_get", {}, personal)
check("settings view: config_get", s == 200, f"{s} {b}")
s, b = inv(ck, "tasks_get_all", {}, personal)
check("home view: tasks_get_all", s == 200, f"{s} {b}")
s, b = inv(ck, "dispatch_list", {}, personal)
check("dispatch view: dispatch_list", s in (200, 400), f"{s} {b}")  # personal may reject; must not 500/404
s, _, b = jreq("POST", "/api/workspaces", {"name": "AcceptProj", "mode": "project"}, ck)
ws = b.get("id")
check("create project workspace", s == 200 and ws, f"{s} {b}")
if ws:
    s, b = inv(ck, "dispatch_list", {}, ws)
    check("dispatch view in project: dispatch_list 200", s == 200, f"{s} {b}")
    s, b = inv(ck, "messages_list", {}, ws)
    check("collab board: messages_list", s == 200, f"{s} {b}")
    s, b = inv(ck, "proposals_list", {}, ws)
    check("proposals list", s == 200, f"{s} {b}")
    s, b = inv(ck, "reviews_list", {}, ws)
    check("reviews list", s == 200, f"{s} {b}")
s, _, b = jreq("GET", "/api/inbox", cookie=ck)
check("inbox: GET /api/inbox", s == 200, f"{s} {b}")
s, _, b = jreq("GET", "/api/my_tasks", cookie=ck)
check("merged view: GET /api/my_tasks", s == 200, f"{s} {b}")
s, b = inv(ck, "notifications_list", {"recipientId": "self"}, personal)
check("notifications_list invoke responds (no 500)", s in (200, 400), f"{s} {b}")

print(f"\n{sum(results)}/{len(results)} passed")
sys.exit(0 if all(results) else 1)
