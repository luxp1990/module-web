// MCP tool surface for module-web (HTTP transport lives in main.rs).
// The tool table and executor are ported verbatim from the desktop app's
// stdio MCP server (src-tauri/src/mcp.rs) so both editions expose the
// exact same tools to agents.
use serde_json::{json, Value};

use crate::model::{McpScope, Task};
use crate::store::DataStore;
use chrono::{Local, NaiveDate};

/// Who is calling, from the token binding in main.rs. The MCP executor
/// must never trust client-supplied identities: author/actor ids always
/// come from here (dbg5 #1/#2). main.rs also gates every tools/call,
/// but the executor itself must fail closed for any direct caller
/// (desktop stdio, tests, future entry points).
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub user_id: String,
    pub scope: McpScope,
    pub is_archived: bool,
}

fn is_write_tool(name: &str) -> bool {
    !matches!(
        name,
        "get_tasks"
            | "get_task_tree"
            | "search_tasks"
            | "get_deadline_buckets"
            | "get_gantt_data"
            | "get_weekly_report"
            | "get_config"
            | "undo_list"
            | "list_messages"
    )
}

/// Handle one JSON-RPC request object. Returns None for notifications.
pub fn handle_rpc(store: &mut DataStore, req: &Value, ctx: &CallerContext) -> Option<Value> {
    // A non-object request (e.g. a batch array) is malformed, not a
    // notification to swallow (dbg5 #9).
    if !req.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "Invalid request: expected a JSON-RPC object (batches are not supported)" }
        }));
    }
    // JSON-RPC notifications carry no "id" and expect no response.
    if req.get("id").is_none() {
        return None;
    }
    let Some(method) = req.get("method").and_then(|v| v.as_str()) else {
        // Missing or non-string method is a malformed request (-32600),
        // not "method not found". (Requests without an id already
        // returned above as notifications.)
        return Some(json!({
            "jsonrpc": "2.0",
            "id": req.get("id").cloned().unwrap_or(Value::Null),
            "error": { "code": -32600, "message": "Invalid request: missing method" }
        }));
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let result: Result<Value, String> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "Module-MCP-Server", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": get_tools_list() })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if tool_name.is_empty() {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "Invalid params: tools/call requires a non-empty params.name" }
                }));
            }
            // Missing/null arguments normalize to {}; any other
            // non-object shape is a -32602 (dbg5 #9).
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "Invalid params: arguments must be an object" }
                    }));
                }
            };
            // Defence in depth: the HTTP gate already enforces scope and
            // archived state, but the executor must not execute a write
            // for a read-scoped token or into an archived workspace even
            // when called directly (dbg5 #1).
            if is_write_tool(tool_name) {
                if ctx.scope == McpScope::Read {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": "Error: MCP token with 'read' scope cannot execute write tools" }]
                        }
                    }));
                }
                if ctx.is_archived {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": "Error: workspace is archived" }]
                        }
                    }));
                }
            }
            match store
                .refresh_from_disk()
                .and_then(|()| execute_tool(store, tool_name, arguments, ctx))
            {
                Ok(val) => {
                    let text = serde_json::to_string_pretty(&val).unwrap_or_default();
                    Ok(json!({ "content": [{ "type": "text", "text": text }] }))
                }
                Err(err) => Ok(json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": format!("Error: {}", err) }]
                })),
            }
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {}", method) }
            }));
        }
    };
    match result {
        Ok(r) => Some(json!({ "jsonrpc": "2.0", "id": id, "result": r })),
        Err(e) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32000, "message": e.to_string() }
        })),
    }
}

pub fn get_tools_list() -> Value {
    json!([
        {
            "name": "get_tasks",
            "description": "查询任务列表，支持按完成状态、优先级、父任务、关键词过滤以及数量限制。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["active", "completed", "all"] },
                    "priority": { "type": "string", "enum": ["p0", "p1", "p2"] },
                    "parentId": { "type": "string" },
                    "keyword": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "get_task_tree",
            "description": "以递归多叉树结构获取当前全部活动任务层级树。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "create_task",
            "description": "创建新任务，支持指定母任务ID、开始/截止日期、优先级、备注等。",
            "inputSchema": {
                "type": "object",
                "required": ["content"],
                "properties": {
                    "content": { "type": "string" },
                    "parentId": { "type": "string" },
                    "startDate": { "type": "string" },
                    "deadline": { "type": "string" },
                    "priority": { "type": "string" },
                    "notes": { "type": "string" }
                }
            }
        },
        {
            "name": "batch_create_tasks",
            "description": "批量创建多个任务，常用于拆解项目生成多条子任务。",
            "inputSchema": {
                "type": "object",
                "required": ["tasks"],
                "properties": { "tasks": { "type": "array" } }
            }
        },
        {
            "name": "update_task",
            "description": "更新指定任务的信息（标题、时间、优先级、归属母任务、备注等）。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" }, "updates": { "type": "object" } }
            }
        },
        {
            "name": "complete_task",
            "description": "完成指定任务，并级联将其名下所有活跃子任务一并标记完成。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "delete_task",
            "description": "删除指定任务及其所有子孙后代任务。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "get_deadline_buckets",
            "description": "按到期时间桶分类统计待办任务：已逾期、今天、明天、本周、下周、未来、无截止日。",
            "inputSchema": { "type": "object", "properties": { "today": { "type": "string", "description": "可选：YYYY-MM-DD，缺省用服务器本地日期。" } } }
        },
        {
            "name": "get_gantt_data",
            "description": "获取用于甘特图呈现的任务条目与DFS树序结构。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "get_weekly_report",
            "description": "获取或生成指定 ISO 周报（例如 2026-W45），缺省时自动计算本周。",
            "inputSchema": {
                "type": "object",
                "properties": { "weekId": { "type": "string" } }
            }
        },
        {
            "name": "manage_notes",
            "description": "备忘录/便签管理工具，支持 list / create / update / delete。",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "create", "update", "delete"] },
                    "id": { "type": "string" },
                    "content": { "type": "string" },
                    "color": { "type": "string" },
                    "pinned": { "type": "boolean" }
                }
            }
        },
        {
            "name": "undo",
            "description": "Undo the most recent reversible action.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "undo_list",
            "description": "List available undoable actions in order from oldest to newest.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "search_tasks",
            "description": "Search all tasks (including completed) by case-insensitive substring match on content and notes.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" }
                }
            }
        },
        {
            "name": "get_config",
            "description": "Get the current application configuration.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "batch_update_tasks",
            "description": "Batch update tasks (complete, uncomplete, delete, or set_priority). Unknown task IDs are skipped rather than failing. Complete and delete cascade to descendant tasks, so affected counts/IDs may exceed the requested IDs; set_priority does not cascade.",
            "inputSchema": {
                "type": "object",
                "required": ["action", "ids"],
                "properties": {
                    "action": { "type": "string", "enum": ["complete", "uncomplete", "delete", "set_priority"] },
                    "ids": { "type": "array", "items": { "type": "string" } },
                    "priority": { "type": ["string", "null"] }
                }
            }
        },
        {
            "name": "list_messages",
            "description": "列出工作区留言板留言（两级）。",
            "inputSchema": { "type": "object", "properties": { "includeDeleted": { "type": "boolean" } } }
        },
        {
            "name": "post_message",
            "description": "在工作区留言板发留言，可回复一级留言（parentId）。作者由 token 绑定用户决定。",
            "inputSchema": {
                "type": "object",
                "required": ["body"],
                "properties": { "body": { "type": "string" }, "parentId": { "type": "string" } }
            }
        },
        {
            "name": "append_progress",
            "description": "给任务追加一条进度备注（只追加，不覆盖）。",
            "inputSchema": {
                "type": "object",
                "required": ["taskId", "body"],
                "properties": { "taskId": { "type": "string" }, "body": { "type": "string" } }
            }
        },
        {
            "name": "deliver_task",
            "description": "两段式交付第一步：把任务标记为已交付，等待 PM/管理员确认。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "confirm_delivery",
            "description": "两段式交付第二步（PM/管理员）：确认已交付任务并完成它。",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "return_delivery",
            "description": "两段式交付退回（PM/管理员）：附理由退回已交付任务。",
            "inputSchema": {
                "type": "object",
                "required": ["id", "reason"],
                "properties": { "id": { "type": "string" }, "reason": { "type": "string" } }
            }
        }
    ])
}

fn optional_str(args: &Value, field: &str) -> Result<Option<String>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{} must be a string", field)),
    }
}

pub fn execute_tool(store: &mut DataStore, name: &str, args: Value, ctx: &CallerContext) -> Result<Value, String> {
    // ag1212: fail closed in the executor itself, not only in
    // handle_rpc — CallerContext's contract is that any direct
    // caller (desktop stdio, tests, future entry points) is gated.
    if is_write_tool(name) {
        if ctx.scope == McpScope::Read {
            return Err("MCP token with 'read' scope cannot execute write tools".to_string());
        }
        if ctx.is_archived {
            return Err("workspace is archived".to_string());
        }
    }
    match name {
        "get_tasks" => {
            // Invalid filters fail loudly instead of silently falling
            // back to defaults (dbg5 #8).
            let status_owned = optional_str(&args, "status")?;
            let status = status_owned.as_deref().unwrap_or("active");
            if !matches!(status, "active" | "completed" | "all") {
                return Err("status must be one of: active, completed, all".to_string());
            }
            let keyword = optional_str(&args, "keyword")?;
            let priority = optional_str(&args, "priority")?;
            if let Some(p) = priority.as_deref() {
                if !matches!(p, "p0" | "p1" | "p2") {
                    return Err("priority must be one of: p0, p1, p2".to_string());
                }
            }
            let parent_id = optional_str(&args, "parentId")?;
            let limit = match args.get("limit") {
                None | Some(Value::Null) => 50usize,
                Some(v) => match v.as_u64() {
                    Some(n) if (1..=1000).contains(&n) => n as usize,
                    _ => return Err("limit must be an integer between 1 and 1000".to_string()),
                },
            };

            let mut tasks: Vec<Task> = match status {
                "completed" => store.get_completed_tasks(),
                "all" => store.get_all_tasks(),
                _ => store.get_active_tasks(),
            };

            if let Some(kw) = keyword.as_deref() {
                let kw_lower = kw.to_lowercase();
                tasks.retain(|t| {
                    t.content.to_lowercase().contains(&kw_lower)
                        || t.notes.as_ref().map(|n| n.to_lowercase().contains(&kw_lower)).unwrap_or(false)
                });
            }

            if let Some(p) = priority.as_deref() {
                tasks.retain(|t| t.priority.as_deref() == Some(p));
            }

            if let Some(pid) = parent_id.as_deref() {
                if pid == "root" {
                    tasks.retain(|t| t.parent_id.is_none());
                } else {
                    tasks.retain(|t| t.parent_id.as_deref() == Some(pid));
                }
            }

            let total = tasks.len();
            tasks.truncate(limit);
            Ok(json!({ "total": total, "tasks": tasks }))
        }
        "get_task_tree" => {
            let active = store.get_active_tasks();
            // ag1212: an active task whose parent is not itself active
            // (completed/missing) is a root here, not silently dropped.
            let active_ids: std::collections::HashSet<&str> =
                active.iter().map(|t| t.id.as_str()).collect();
            let mut visited = std::collections::HashSet::new();
            let mut roots = Vec::new();
            for t in &active {
                if t.parent_id
                    .as_deref()
                    .map(|pid| !active_ids.contains(pid))
                    .unwrap_or(true)
                {
                    roots.push(build_tree_node(t, &active, &mut visited, 0));
                }
            }
            Ok(json!({ "tree": roots }))
        }
        "create_task" => {
            let content = args.get("content").and_then(|v| v.as_str()).ok_or("content is required")?;
            let deadline = optional_str(&args, "deadline")?;
            let start_date = optional_str(&args, "startDate")?;
            let priority = optional_str(&args, "priority")?;
            let notes = optional_str(&args, "notes")?;
            let parent_id = optional_str(&args, "parentId")?;
            let task = Task {
                id: String::new(),
                content: content.to_string(),
                deadline,
                start_date,
                notes,
                priority,
                status: None,
                parent_id,
                order: None,
                completed: false,
                completed_at: None,
                created_at: None,
                updated_at: None,
                extra: std::collections::HashMap::new(),
            };
            let created = store.create_task(task)?;
            Ok(json!(created))
        }
        "batch_create_tasks" => {
            let arr = args.get("tasks").and_then(|v| v.as_array()).ok_or("tasks array is required")?;
            if arr.len() > 500 {
                return Err("tasks must contain at most 500 entries".to_string());
            }
            // ag1212: build tasks from allowlisted fields like
            // create_task does — direct Task deserialization let
            // callers inject extra{createdBy,assignees,...},
            // createdAt and order. id/parentId stay so intra-batch
            // parent linking keeps working (store validates ids).
            let mut to_create = Vec::new();
            for item in arr {
                let content = item.get("content").and_then(|v| v.as_str())
                    .ok_or("each task requires content")?;
                to_create.push(Task {
                    id: optional_str(item, "id")?.unwrap_or_default(),
                    content: content.to_string(),
                    deadline: optional_str(item, "deadline")?,
                    start_date: optional_str(item, "startDate")?,
                    notes: optional_str(item, "notes")?,
                    priority: optional_str(item, "priority")?,
                    status: None,
                    parent_id: optional_str(item, "parentId")?,
                    order: None,
                    completed: false,
                    completed_at: None,
                    created_at: None,
                    updated_at: None,
                    extra: std::collections::HashMap::new(),
                });
            }
            let res = store.batch_create_tasks(to_create)?;
            Ok(json!({ "createdCount": res.len(), "tasks": res }))
        }
        "update_task" => {
            let id = args.get("id").and_then(|v| v.as_str()).ok_or("id is required")?;
            let updates = match args.get("updates") {
                Some(u) => u.clone(),
                None => {
                    let mut flat = args.clone();
                    if let Some(obj) = flat.as_object_mut() {
                        obj.remove("id");
                    }
                    flat
                }
            };
            let updated = store.update_task(id, updates)?;
            Ok(json!(updated))
        }
        "complete_task" => {
            let id = args.get("id").and_then(|v| v.as_str()).ok_or("id is required")?;
            let (target, affected) = store.complete_task(id)?;
            Ok(json!({ "task": target, "affectedDescendants": affected.len() }))
        }
        "delete_task" => {
            let id = args.get("id").and_then(|v| v.as_str()).ok_or("id is required")?;
            let deleted = store.delete_task(id)?;
            Ok(json!({ "deletedIds": deleted, "count": deleted.len() }))
        }
        "get_deadline_buckets" => {
            let active = store.get_active_tasks();
            // Optional caller-supplied "today" (YYYY-MM-DD); defaults
            // to the server-local date (dbg5 #13).
            let today_owned = optional_str(&args, "today")?;
            let today = match today_owned.as_deref() {
                Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|_| "today must be YYYY-MM-DD".to_string())?,
                None => Local::now().naive_local().date(),
            };

            let mut overdue = Vec::new();
            let mut today_tasks = Vec::new();
            let mut tomorrow_tasks = Vec::new();
            let mut this_week = Vec::new();
            let mut next_week = Vec::new();
            let mut future = Vec::new();
            let mut no_date = Vec::new();

            for t in active {
                if let Some(ref dl_str) = t.deadline {
                    // Same lenient prefix rule as the gantt view: a
                    // deadline with a time suffix is still that date,
                    // not "no date".
                    let prefix: String = dl_str.trim().chars().take(10).collect();
                    if let Ok(dl_date) = NaiveDate::parse_from_str(&prefix, "%Y-%m-%d") {
                        let diff = (dl_date - today).num_days();
                        if diff < 0 {
                            overdue.push(t);
                        } else if diff == 0 {
                            today_tasks.push(t);
                        } else if diff == 1 {
                            tomorrow_tasks.push(t);
                        } else if diff <= 7 {
                            this_week.push(t);
                        } else if diff <= 14 {
                            next_week.push(t);
                        } else {
                            future.push(t);
                        }
                    } else {
                        no_date.push(t);
                    }
                } else {
                    no_date.push(t);
                }
            }

            Ok(json!({
                "overdue": overdue,
                "today": today_tasks,
                "tomorrow": tomorrow_tasks,
                "thisWeek": this_week,
                "nextWeek": next_week,
                "future": future,
                "noDate": no_date
            }))
        }
        "get_gantt_data" => {
            let data = store.get_gantt_data();
            Ok(json!(data))
        }
        "get_weekly_report" => {
            let week_id = optional_str(&args, "weekId")?
                .unwrap_or_else(DataStore::current_week_id);
            let week_id = DataStore::canonical_week_id(&week_id)?;

            if let Some(report) = store.get_report(&week_id) {
                Ok(json!(report))
            } else if store.is_week_deleted(&week_id) {
                // A deleted week must stay deleted; only an explicit
                // reports_generate in the app may recreate it.
                Err(format!("Weekly report '{}' was deleted", week_id))
            } else if ctx.scope == McpScope::Read || ctx.is_archived {
                // ag1212: generating a missing report is a WRITE (it
                // persists, and retention truncation can evict other
                // reports) — a read-scoped token or an archived
                // workspace must not trigger it via this read tool.
                Err(format!(
                    "Weekly report '{}' does not exist (read-only access cannot generate it)",
                    week_id
                ))
            } else {
                let rep = store.generate_report(&week_id)?;
                Ok(json!(rep))
            }
        }
        "manage_notes" => {
            let action_owned = optional_str(&args, "action")?;
            let action = action_owned.as_deref().unwrap_or("list");
            match action {
                "list" => {
                    let notes = store.get_notes();
                    Ok(json!({ "total": notes.len(), "notes": notes }))
                }
                "create" => {
                    let mut payload = args;
                    if let Some(obj) = payload.as_object_mut() {
                        obj.remove("action");
                    }
                    let note = store.create_note(payload)?;
                    Ok(json!(note))
                }
                "update" => {
                    let id = args.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()).ok_or("id is required")?;
                    // Mirror update_task: a wrapped `updates` object
                    // wins; flat fields remain accepted.
                    let updates = match args.get("updates") {
                        Some(u) => u.clone(),
                        None => {
                            let mut flat = args;
                            if let Some(obj) = flat.as_object_mut() {
                                obj.remove("action");
                                obj.remove("id");
                            }
                            flat
                        }
                    };
                    let note = store.update_note(&id, updates)?;
                    Ok(json!(note))
                }
                "delete" => {
                    let id = args.get("id").and_then(|v| v.as_str()).ok_or("id is required")?;
                    let res = store.delete_note(id)?;
                    Ok(json!({ "success": res }))
                }
                _ => Err(format!("Unknown action: {}", action)),
            }
        }
        "undo" => {
            let label = store.undo()?;
            Ok(json!({ "undone": label }))
        }
        "undo_list" => {
            let actions = store.undo_list();
            Ok(json!({ "actions": actions }))
        }
        "search_tasks" => {
            let query = args.get("query").and_then(|v| v.as_str()).ok_or("query is required")?;
            let trimmed = query.trim();
            if trimmed.is_empty() {
                return Err("query must be non-empty".to_string());
            }
            let q_lower = trimmed.to_lowercase();
            let mut tasks = store.get_all_tasks();
            tasks.retain(|t| {
                t.content.to_lowercase().contains(&q_lower)
                    || t.notes.as_ref().map(|n| n.to_lowercase().contains(&q_lower)).unwrap_or(false)
            });
            let total = tasks.len();
            Ok(json!({ "total": total, "tasks": tasks }))
        }
        "get_config" => Ok(json!(store.get_config())),
        "batch_update_tasks" => {
            let action = args.get("action").and_then(|v| v.as_str()).ok_or("action is required")?;
            let ids_arr = args
                .get("ids")
                .and_then(|v| v.as_array())
                .filter(|arr| !arr.is_empty())
                .ok_or("ids must be a non-empty array")?;
            if ids_arr.len() > 500 {
                return Err("ids must contain at most 500 entries".to_string());
            }
            let mut ids = Vec::with_capacity(ids_arr.len());
            for item in ids_arr {
                let s = item.as_str().ok_or("ids must contain only strings")?;
                ids.push(s.to_string());
            }
            match action {
                "complete" => {
                    let affected = store.batch_complete_tasks(ids)?;
                    Ok(json!({
                        "action": action,
                        "count": affected.len(),
                        "affectedIds": affected
                    }))
                }
                "uncomplete" => {
                    let affected = store.batch_uncomplete_tasks(ids)?;
                    Ok(json!({
                        "action": action,
                        "count": affected.len(),
                        "affectedIds": affected
                    }))
                }
                "delete" => {
                    let count = store.batch_delete_tasks(ids)?;
                    Ok(json!({
                        "action": action,
                        "count": count
                    }))
                }
                "set_priority" => {
                    let priority = optional_str(&args, "priority")?;
                    let count = store.batch_set_priority(ids, priority.as_deref())?;
                    Ok(json!({
                        "action": action,
                        "count": count,
                        "priority": priority
                    }))
                }
                _ => Err(format!("Unknown action: {}", action)),
            }
        }
        "list_messages" => {
            let include = match args.get("includeDeleted") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err("includeDeleted must be a boolean".to_string()),
            };
            Ok(json!(store.list_messages(include)))
        }
        "post_message" => {
            let body = optional_str(&args, "body")?
                .ok_or_else(|| "body is required".to_string())?;
            let parent = optional_str(&args, "parentId")?;
            // Authorship always comes from the token binding, never
            // from client-supplied authorId (dbg5 #2). The schema
            // already says so; the old code contradicted it.
            let msg = store.post_message(&ctx.user_id, &body, parent.as_deref())?;
            Ok(json!(msg))
        }
        "append_progress" => {
            let task_id = optional_str(&args, "taskId")?
                .ok_or_else(|| "taskId is required".to_string())?;
            let body = optional_str(&args, "body")?
                .ok_or_else(|| "body is required".to_string())?;
            let entry = store.append_progress(&task_id, &ctx.user_id, &body)?;
            Ok(json!(entry))
        }
        "deliver_task" => {
            let id = optional_str(&args, "id")?
                .ok_or_else(|| "id is required".to_string())?;
            let task = store.deliver_task(&id, &ctx.user_id)?;
            Ok(json!(task))
        }
        "confirm_delivery" => {
            let id = optional_str(&args, "id")?
                .ok_or_else(|| "id is required".to_string())?;
            let task = store.confirm_delivery(&id, &ctx.user_id)?;
            Ok(json!(task))
        }
        "return_delivery" => {
            let id = optional_str(&args, "id")?
                .ok_or_else(|| "id is required".to_string())?;
            let reason = optional_str(&args, "reason")?
                .ok_or_else(|| "reason is required".to_string())?;
            let task = store.return_delivery(&id, &ctx.user_id, &reason)?;
            Ok(json!(task))
        }
        _ => Err(format!("Unknown tool: {}", name)),
    }
}

const MAX_TREE_DEPTH: usize = 25;

fn build_tree_node(
    task: &Task,
    all_tasks: &[Task],
    visited: &mut std::collections::HashSet<String>,
    depth: usize,
) -> Value {
    // Corrupt hand-edited data can contain parent cycles; without a
    // visited set + depth cap this recursed until stack overflow and
    // aborted the whole server process (dbg5 #6).
    if depth > MAX_TREE_DEPTH || !visited.insert(task.id.clone()) {
        return json!({
            "id": task.id,
            "content": task.content,
            "deadline": task.deadline,
            "startDate": task.start_date,
            "priority": task.priority,
            "notes": task.notes,
            "children": []
        });
    }
    let children: Vec<Value> = all_tasks
        .iter()
        .filter(|t| t.parent_id.as_deref() == Some(&task.id))
        .map(|c| build_tree_node(c, all_tasks, visited, depth + 1))
        .collect();

    json!({
        "id": task.id,
        "content": task.content,
        "deadline": task.deadline,
        "startDate": task.start_date,
        "priority": task.priority,
        "notes": task.notes,
        "children": children
    })
}
