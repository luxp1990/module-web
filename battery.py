#!/usr/bin/env python3
"""module-web extended API battery. Usage: python3 battery.py [base_url] [--ai]
Assumes the server is in first-run (setup) state. Creates a scratch account,
runs invoke checks against RAW response bodies (no envelope), prints
PASS/FAIL lines and a summary. With --ai, also checks the AI commands
against the mock OpenAI server on the host (127.0.0.1:18099) and restores
the default AI config afterwards.
Leaves the account in place; cleanup is the caller's job.
"""
import base64
import datetime
import json
import sys
import urllib.request
import urllib.error

BASE = "http://127.0.0.1:18077"
DO_AI = "--ai" in sys.argv
for a in sys.argv[1:]:
    if a.startswith("http"):
        BASE = a
USER, PWD = "battery-tester", "battery-pass-123"
results = []


def check(name, cond, extra=""):
    results.append((name, bool(cond)))
    print(("PASS " if cond else "FAIL ") + name + (f"  [{extra}]" if extra and not cond else ""))


def req(method, path, body=None, cookie=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data, method=method)
    r.add_header("Content-Type", "application/json")
    if cookie:
        r.add_header("Cookie", cookie)
    try:
        with urllib.request.urlopen(r) as resp:
            return resp.status, resp.headers, resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read().decode()


def invoke(cmd, args=None, cookie=None):
    s, _, t = req("POST", "/api/invoke", {"cmd": cmd, "args": args or {}}, cookie)
    try:
        return s, json.loads(t)
    except Exception:
        return s, {"raw": t}


def task_list(body):
    if isinstance(body, list):
        return body
    if isinstance(body, dict):
        return body.get("tasks", [])
    return []


def is_err(body):
    return isinstance(body, dict) and "error" in body


def week_id():
    iso = datetime.date.today().isocalendar()
    return f"{iso[0]}-W{iso[1]:02d}"


def main():
    # --- auth flow ---
    s, _, t = req("GET", "/api/auth_status")
    st = json.loads(t)
    check("auth_status answers", s == 200 and "setup" in st)
    import os as _os
    s, h, _ = req("POST", "/api/setup", {"username": USER, "password": PWD, "setupCode": _os.environ.get("MW_SETUP_CODE", "battery-setup-code")})
    check("setup creates account", s == 200, f"status={s}")
    cookie = (h.get("Set-Cookie") or "").split(";")[0]
    check("setup returns session cookie", cookie.startswith("mw_session="))
    s, _, _ = req("POST", "/api/invoke", {"cmd": "tasks_get_all", "args": {}})
    check("invoke without cookie is 401", s == 401, f"status={s}")

    # --- tasks CRUD + hierarchy ---
    s, parent = invoke("tasks_create", {"task": {"content": "电池父任务"}}, cookie)
    pid = parent.get("id") if isinstance(parent, dict) else None
    check("create parent", s == 200 and bool(pid), str(parent)[:120])
    s, child = invoke("tasks_create", {"task": {"content": "电池子任务", "parentId": pid}}, cookie)
    cid = child.get("id") if isinstance(child, dict) else None
    check("create child under parent", s == 200 and bool(cid), str(child)[:120])
    s, allv = invoke("tasks_get_all", {}, cookie)
    tasks = task_list(allv)
    check("get_all returns both", len([t for t in tasks if t.get("id") in (pid, cid)]) == 2)
    kid = [t for t in tasks if t.get("id") == cid]
    check("child parentId correct", bool(kid) and kid[0].get("parentId") == pid)

    # --- complete cascade + undo/redo ---
    s, comp = invoke("tasks_complete", {"id": pid}, cookie)
    check("complete parent ok", s == 200 and not is_err(comp), str(comp)[:120])
    s, allv = invoke("tasks_get_all", {}, cookie)
    tasks = task_list(allv)
    both = [t for t in tasks if t.get("id") in (pid, cid)]
    check("cascade completes child too", len(both) == 2 and all(t.get("completed") for t in both))
    s, ul = invoke("undo_list", {}, cookie)
    check("undo_list has entries", s == 200 and not is_err(ul), str(ul)[:120])
    s, u = invoke("undo_undo", {}, cookie)
    check("undo_undo ok", s == 200 and not is_err(u), str(u)[:120])
    s, allv = invoke("tasks_get_all", {}, cookie)
    tasks = task_list(allv)
    check("undo restores active state", any(t.get("id") == pid and not t.get("completed") for t in tasks))

    # --- notes (arg name is "input") ---
    s, n = invoke("notes_create", {"input": {"content": "电池便签", "color": "yellow"}}, cookie)
    nid = n.get("id") if isinstance(n, dict) else None
    check("create note", s == 200 and bool(nid), str(n)[:120])
    s, notes = invoke("notes_list", {}, cookie)
    nlist = notes if isinstance(notes, list) else (notes.get("notes", []) if isinstance(notes, dict) else [])
    check("list notes contains it", any(x.get("id") == nid for x in nlist))
    s, d = invoke("notes_delete", {"id": nid}, cookie)
    check("delete note", s == 200 and not is_err(d), str(d)[:120])

    # --- config ---
    s, cfg = invoke("config_get", {}, cookie)
    check("config_get is object", s == 200 and isinstance(cfg, dict) and not is_err(cfg))

    # --- reports (weekId required) ---
    wid = week_id()
    s, rep = invoke("reports_generate", {"weekId": wid}, cookie)
    check("reports_generate ok", s == 200 and not is_err(rep), str(rep)[:120])
    s, reps = invoke("reports_list", {}, cookie)
    rlist = reps if isinstance(reps, list) else (reps.get("reports", []) if isinstance(reps, dict) else [])
    check("reports_list non-empty", len(rlist) >= 1)

    # --- backups: automatic snapshots; list + restore ---
    s, bl = invoke("backups_list", {}, cookie)
    blist = bl if isinstance(bl, list) else (bl.get("backups", []) if isinstance(bl, dict) else [])
    check("backups_list has auto entries", len(blist) >= 1, str(bl)[:120])
    if blist:
        bid = blist[0].get("id") or blist[0].get("name") or blist[0].get("filename")
        s, br = invoke("backups_restore", {"id": bid}, cookie)
        check("backups_restore ok", s == 200 and not is_err(br), str(br)[:120])

    # --- export / import round trip (export gives stringified snapshot) ---
    s, exp = invoke("data_export", {}, cookie)
    content = exp.get("content") if isinstance(exp, dict) else None
    check("data_export returns content", s == 200 and bool(content), str(exp)[:120])
    if content:
        snapshot = json.loads(content)
        s, imp = invoke("data_import", {"snapshot": snapshot, "mode": "merge"}, cookie)
        check("data_import merge ok", s == 200 and not is_err(imp), str(imp)[:120])

    # --- gantt exports ---
    s, g = invoke("gantt_data", {}, cookie)
    check("gantt_data ok", s == 200 and not is_err(g), str(g)[:120])
    s, csv = invoke("gantt_export_csv", {}, cookie)
    raw = base64.b64decode(csv.get("base64", "")) if isinstance(csv, dict) else b""
    check("gantt csv decodes with BOM header", raw[:3] == b"\xef\xbb\xbf" and "任务" in raw.decode("utf-8-sig", "ignore"))
    s, xls = invoke("gantt_export_excel", {}, cookie)
    raw = base64.b64decode(xls.get("base64", "")) if isinstance(xls, dict) else b""
    check("gantt excel is a real xlsx (PK zip)", raw[:2] == b"PK")

    # --- reminder payload ---
    s, rem = invoke("reminder_get_payload", {}, cookie)
    check("reminder payload ok", s == 200 and not is_err(rem), str(rem)[:120])

    # --- AI commands against the mock (optional) ---
    if DO_AI:
        s, cfg = invoke("ai_get_config", {}, cookie)
        provider = cfg.get("provider") if isinstance(cfg, dict) else "openai"
        s, saved = invoke("ai_save_config", {"input": {
            "provider": provider, "apiKey": "sk-battery",
            "baseUrl": "http://127.0.0.1:18099/v1", "model": "mock-model-1"}}, cookie)
        check("ai_save_config stores key", s == 200 and saved.get("hasApiKey") is True, str(saved)[:140])
        s, tc = invoke("ai_test_connection", {"input": None}, cookie)
        check("ai_test_connection returns model text", s == 200 and isinstance(tc, str) and len(tc) > 0, str(tc)[:140])
        s, lm = invoke("ai_list_models", {"input": None}, cookie)
        check("ai_list_models from mock", s == 200 and lm == ["mock-model-1", "mock-model-2"], str(lm)[:140])
        s, n = invoke("notes_create", {"input": {"content": "给供应商发询价邮件", "color": "blue"}}, cookie)
        nid2 = n.get("id") if isinstance(n, dict) else None
        s, items = invoke("ai_notes_to_tasks", {"noteId": nid2}, cookie)
        check("ai_notes_to_tasks extracts 2", s == 200 and isinstance(items, list) and len(items) == 2, str(items)[:160])
        s, bd = invoke("ai_breakdown_task", {"taskContent": "开发喷涂装置原型"}, cookie)
        check("ai_breakdown_task items", s == 200 and isinstance(bd, dict) and len(bd.get("items", [])) == 2, str(bd)[:160])
        invoke("reports_generate", {"weekId": wid}, cookie)
        s, wr = invoke("ai_generate_weekly_report", {"weekId": wid}, cookie)
        check("ai weekly report uses mock text", s == 200 and isinstance(wr, str) and "mock" in wr, str(wr)[:160])
        invoke("notes_delete", {"id": nid2}, cookie)
        invoke("ai_save_config", {"input": {"provider": provider, "clearApiKey": True, "baseUrl": "", "model": ""}}, cookie)

    # --- cleanup tasks ---
    invoke("tasks_delete", {"id": pid}, cookie)
    s, allv = invoke("tasks_get_all", {}, cookie)
    tasks = task_list(allv)
    left = [t for t in tasks if t.get("id") in (pid, cid)]
    check("cleanup deletes subtree", len(left) == 0)

    # --- logout ---
    s, _, _ = req("POST", "/api/logout", {}, cookie)
    check("logout ok", s == 200, f"status={s}")
    s, _, _ = req("POST", "/api/invoke", {"cmd": "tasks_get_all", "args": {}}, cookie)
    check("invoke after logout is 401", s == 401, f"status={s}")

    fails = [n for n, ok in results if not ok]
    print(f"\n==== {len(results) - len(fails)}/{len(results)} passed ====")
    if fails:
        print("FAILED:", ", ".join(fails))
        sys.exit(1)


if __name__ == "__main__":
    main()
