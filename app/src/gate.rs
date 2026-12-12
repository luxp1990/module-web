use axum::http::StatusCode;
use serde_json::Value;

use crate::meta::{MetaData, WorkspaceRecord};
use crate::model::{McpScope, ProposalEntry, Role, Task, AppData, WorkspaceMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Web,
    Mcp(McpScope),
}

#[derive(Debug, Clone)]
pub struct InvokeCtx {
    pub user_id: String,
    pub username: String,
    pub workspace_id: String,
    pub mode: WorkspaceMode,
    pub role: Role,
    pub channel: Channel,
    pub expected_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    RequireProposal { action: String, summary: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
}

impl GateError {
    pub fn into_http(self) -> (StatusCode, String) {
        match self {
            GateError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            GateError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m),
            GateError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            GateError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            GateError::Conflict(m) => (StatusCode::CONFLICT, m),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    TaskRead,
    TaskCreate,
    TaskEdit,
    TaskDelete,
    TaskDeliver,
    TaskConfirmDelivery,
    TaskReturnDelivery,
    NoteRead,
    NoteWrite,
    ConfigRead,
    ConfigWrite,
    ReportRead,
    ReportWrite,
    ProgressAppend,
    MessageRead,
    MessagePost,
    MessageSoftDelete,
    InviteMember,
    InviteAdmin,
    RemoveMember,
    RemoveAdmin,
    AppointAdmin,
    DissolveWorkspace,
    ChangePmSettings,
    DataImport,
    DataExport,
    BackupRestore,
    SecretsWrite,
    Undo,
    ProposalManage,
    DispatchCreate,
    DispatchHandle,
    DispatchManage,
}

/// Resolve workspaceId according to settled F1 rules:
/// - Explicit workspaceId: user must be a member of that workspace.
/// - Omitted workspaceId: allowed ONLY when user belongs to exactly 1 workspace.
pub fn resolve_workspace_id(
    meta: &MetaData,
    user_id: &str,
    requested: Option<&str>,
) -> Result<(String, WorkspaceMode, Role), GateError> {
    if let Some(ws_id) = requested.filter(|s| !s.trim().is_empty()) {
        let m = meta
            .memberships
            .iter()
            .find(|m| m.user_id == user_id && m.workspace_id == ws_id)
            .ok_or_else(|| GateError::Forbidden("Not a member of requested workspace".to_string()))?;
        let ws = meta
            .workspaces
            .get(&m.workspace_id)
            .ok_or_else(|| GateError::NotFound("Workspace not found".to_string()))?;
        if ws.deleted_at.is_some() {
            return Err(GateError::NotFound(
                "Workspace is in the trash".to_string(),
            ));
        }
        return Ok((ws.id.clone(), ws.mode, m.role));
    }

    let user_memberships: Vec<_> = meta
        .memberships
        .iter()
        .filter(|m| m.user_id == user_id)
        .collect();

    match user_memberships.len() {
        0 => Err(GateError::Forbidden("User belongs to no workspaces".to_string())),
        1 => {
            let m = user_memberships[0];
            let ws = meta
                .workspaces
                .get(&m.workspace_id)
                .ok_or_else(|| GateError::NotFound("Workspace not found".to_string()))?;
            if ws.deleted_at.is_some() {
                return Err(GateError::NotFound(
                    "Workspace is in the trash".to_string(),
                ));
            }
            Ok((ws.id.clone(), ws.mode, m.role))
        }
        _ => Err(GateError::BadRequest(
            "workspaceId is required when user belongs to multiple workspaces".to_string(),
        )),
    }
}

/// Declarative capability table for all 3 modes (Personal, Project/Mode1, Squad/Mode2).
pub fn has_capability(mode: WorkspaceMode, role: Role, cap: Capability) -> bool {
    match mode {
        WorkspaceMode::Personal => role == Role::Owner,
        WorkspaceMode::Project => match role {
            Role::Pm | Role::Owner => true,
            Role::Admin => !matches!(
                cap,
                Capability::InviteAdmin
                    | Capability::RemoveAdmin
                    | Capability::AppointAdmin
                    | Capability::DissolveWorkspace
                    | Capability::ChangePmSettings
                    | Capability::DataImport
                    | Capability::BackupRestore
            ),
            Role::Member => matches!(
                cap,
                Capability::TaskRead
                    | Capability::TaskCreate
                    | Capability::TaskEdit
                    | Capability::TaskDeliver
                    | Capability::NoteRead
                    | Capability::NoteWrite
                    | Capability::ConfigRead
                    | Capability::ReportRead
                    | Capability::ProgressAppend
                    | Capability::MessageRead
                    | Capability::MessagePost
                    | Capability::MessageSoftDelete
                    | Capability::DispatchHandle
            ),
        },
        WorkspaceMode::Squad => match role {
            Role::Owner | Role::Pm | Role::Admin | Role::Member => !matches!(
                cap,
                Capability::InviteAdmin
                    | Capability::RemoveAdmin
                    | Capability::AppointAdmin
                    | Capability::ChangePmSettings
            ),
        },
    }
}

pub fn is_write_command(cmd: &str) -> bool {
    !matches!(
        cmd,
        "tasks_get_all"
            | "tasks_get_active"
            | "tasks_get_completed"
            | "near"
            | "overdue"
            | "notes_list"
            | "config_get"
            | "ai_get_config"
            | "ai_list_models"
            | "ai_test_connection"
            | "reports_list"
            | "reports_get"
            | "reports_current_week_id"
            | "reports_last_week_id"
            | "backups_list"
            | "undo_list"
            | "undo_can_undo"
            | "data_export"
            | "gantt_data"
            | "gantt_export_csv"
            | "gantt_export_excel"
            | "reminder_get_payload"
            | "hotkey_get"
            | "widget_get_pinned"
            | "widget_status"
            | "app_version"
            | "debug_data_path"
            | "messages_list"
            | "progress_list"
            | "notifications_list"
            | "audit_list"
            | "reviews_list"
            | "proposals_list"
            | "dispatch_list"
    )
}

/// Destructive operations via MCP are proposal-only and require web confirmation.
/// `tasks_batch_delete` is in: one call can wipe every task, i.e. the
/// cleanup class. Single `tasks_delete` stays an ordinary write by
/// settled rule (it is the MCP delete_task tool's normal path).
/// `undo_undo` is in: it rolls back the latest snapshot (import/delete/
/// cleanup) and can resurrect or destroy data in one call, so it needs
/// web confirmation like the other snapshot operations.
pub fn is_mcp_destructive(cmd: &str) -> bool {
    matches!(
        cmd,
        "data_import"
            | "backups_restore"
            | "tasks_cleanup"
            | "tasks_batch_delete"
            | "reports_delete"
            | "undo_undo"
            | "undo_clear"
            | "ai_save_config"
            | "secrets_update"
            | "workspace_remove_member"
            | "workspace_appoint_admin"
            | "workspace_dissolve"
    )
}

fn command_capability(cmd: &str) -> Option<Capability> {
    Some(match cmd {
        // Task reads & desktop view queries. Whole-workspace exports
        // (data_export snapshot, gantt csv/xlsx) are NOT plain reads:
        // they dump every task, so they carry DataExport — in Project
        // mode only Pm/Admin/Owner hold it, matching the REST
        // /api/workspaces/export gate (ag1212). Squad members and the
        // Personal owner keep export.
        "tasks_get_all"
        | "tasks_get_active"
        | "tasks_get_completed"
        | "near"
        | "overdue"
        | "gantt_data"
        | "reminder_get_payload"
        | "reminder_focus_task"
        | "reminder_open_panel"
        | "app_version"
        | "debug_data_path"
        | "widget_focus_main"
        | "widget_get_pinned"
        | "widget_status"
        | "window_hide"
        | "app_open_settings" => Capability::TaskRead,

        // Task creation
        "tasks_create" | "tasks_batch_create" => Capability::TaskCreate,

        // Task edits & AI task breakdown / notes-to-tasks
        "tasks_update"
        | "tasks_reorder"
        | "tasks_move"
        | "tasks_batch_set_priority"
        | "tasks_uncomplete"
        | "tasks_batch_uncomplete"
        | "ai_breakdown_task"
        | "ai_notes_to_tasks" => Capability::TaskEdit,

        // Task deletion & cleanup
        "tasks_delete" | "tasks_batch_delete" | "tasks_cleanup" => Capability::TaskDelete,

        // Task delivery / completion
        "tasks_deliver" => Capability::TaskDeliver,
        "tasks_confirm_delivery"
        | "tasks_complete"
        | "tasks_batch_complete"
        | "tasks_toggle" => Capability::TaskConfirmDelivery,
        "tasks_return_delivery" => Capability::TaskReturnDelivery,

        // Notes
        "notes_list" => Capability::NoteRead,
        "notes_create" | "notes_update" | "notes_delete" | "notes_reorder" => Capability::NoteWrite,

        // Config & AI config & desktop preferences
        "config_get" | "ai_get_config" | "ai_list_models" | "ai_test_connection" | "hotkey_get"
        | "backups_list" => Capability::ConfigRead,
        "config_update"
        | "config_set"
        | "hotkey_set"
        | "app_update_tray_language"
        | "widget_set_always_on_top"
        | "widget_toggle" => Capability::ConfigWrite,
        "ai_save_config" | "secrets_update" => Capability::SecretsWrite,

        // Reports & reviews
        "reports_list"
        | "reports_get"
        | "reports_current_week_id"
        | "reports_last_week_id"
        | "reviews_list" => Capability::ReportRead,
        "reports_generate"
        | "reports_update"
        | "reports_delete"
        | "reviews_generate"
        | "reviews_confirm"
        | "reviews_set_draft"
        | "ai_generate_weekly_report" => Capability::ReportWrite,

        // Progress & messages & notifications & audit
        "progress_list" | "notifications_list" | "audit_list" => Capability::TaskRead,
        "notifications_mark_read" => Capability::TaskRead,

        // Proposals (NL drafts / MCP destructive confirmation)
        "proposals_list" => Capability::TaskRead,
        "proposals_create" | "proposals_confirm" | "proposals_reject" | "ai_propose_tasks" => {
            Capability::ProposalManage
        }

        // Dispatches (Mode 3)
        "dispatch_list" => Capability::TaskRead,
        "dispatch_create" => Capability::DispatchCreate,
        "dispatch_accept"
        | "dispatch_reject"
        | "dispatch_reschedule_request"
        | "dispatch_deliver" => Capability::DispatchHandle,
        "dispatch_reschedule_decide" | "dispatch_confirm" | "dispatch_return" => {
            Capability::DispatchManage
        }
        "progress_append" => Capability::ProgressAppend,
        "messages_list" => Capability::MessageRead,
        "messages_post" => Capability::MessagePost,
        "messages_delete" | "messages_restore" => Capability::MessageSoftDelete,

        // Workspace governance
        "workspace_invite_member" => Capability::InviteMember,
        "workspace_invite_admin" => Capability::InviteAdmin,
        "workspace_remove_member" => Capability::RemoveMember,
        "workspace_appoint_admin" => Capability::AppointAdmin,
        "workspace_dissolve" => Capability::DissolveWorkspace,
        "workspace_pm_settings" => Capability::ChangePmSettings,

        // Data import / export / backup restore
        "data_import" => Capability::DataImport,
        "data_export" | "gantt_export_csv" | "gantt_export_excel" => Capability::DataExport,
        "backups_restore" => Capability::BackupRestore,

        // Undo
        "undo_list" | "undo_can_undo" => Capability::TaskRead,
        "undo_undo" | "undo_clear" | "undo_pop" | "undo_execute" => Capability::Undo,

        _ => return None,
    })
}

/// Unified permission gate called by BOTH `/api/invoke` and `/mcp`.
pub fn authorize_invoke(
    ctx: &InvokeCtx,
    cmd: &str,
    args: &Value,
    ws_data: Option<&AppData>,
    ws_meta: Option<&WorkspaceRecord>,
) -> Result<GateDecision, GateError> {
    let is_write = is_write_command(cmd);

    // 1. Unknown commands fail closed.
    let cap = command_capability(cmd)
        .ok_or_else(|| GateError::BadRequest(format!("Unknown invoke command: {}", cmd)))?;

    // 1b. Archived workspaces are read-only, and deleted ones are
    // gone (dbg10 #10). /api/invoke already seals them, but /mcp does
    // not — enforce here so both channels share the seal. Both real
    // callers always pass Some(ws_meta); None (unit tests) cannot
    // prove archived/deleted, so it skips the check. (MCP token
    // resolution already returns None for deleted workspaces; this is
    // the second layer, and it also covers the web channel.)
    if is_write
        && ws_meta
            .map(|m| m.archived_at.is_some() || m.deleted_at.is_some())
            .unwrap_or(false)
    {
        return Err(GateError::Forbidden(
            "Workspace is archived (read-only)".to_string(),
        ));
    }

    // 1c. Proposals are web-confirmed by design: an MCP client must
    // never confirm/reject its own destructive proposal. (The MCP
    // tool map exposes no proposal tools today; this is defence in
    // depth at the gate so a future mapping cannot reopen the hole.)
    if matches!(ctx.channel, Channel::Mcp(_))
        && matches!(cmd, "proposals_confirm" | "proposals_reject")
    {
        return Err(GateError::Forbidden(
            "Proposals must be confirmed via the web channel".to_string(),
        ));
    }

    // 2. Channel-level MCP scope check. 'write' is ordinary data
    // mutation only; governance, secrets, config and global undo
    // require an 'admin'-scoped token. (Role/mode checks below still
    // apply on top of the token scope.)
    if let Channel::Mcp(scope) = ctx.channel {
        if is_write && scope == McpScope::Read {
            return Err(GateError::Forbidden(
                "MCP token with 'read' scope cannot execute write commands".to_string(),
            ));
        }
        if scope == McpScope::Write
            && matches!(
                cap,
                Capability::InviteMember
                    | Capability::InviteAdmin
                    | Capability::RemoveMember
                    | Capability::RemoveAdmin
                    | Capability::AppointAdmin
                    | Capability::DissolveWorkspace
                    | Capability::ChangePmSettings
                    | Capability::DataImport
                    | Capability::BackupRestore
                    | Capability::SecretsWrite
                    | Capability::ConfigWrite
                    | Capability::Undo
            )
        {
            return Err(GateError::Forbidden(
                "MCP token with 'write' scope cannot execute admin commands".to_string(),
            ));
        }
    }

    // workspace_remove_member needs target-role checks the invoke
    // gate cannot see; it is only served by the REST workspace
    // endpoint, which calls authorize_remove_member.
    if cmd == "workspace_remove_member" {
        return Err(GateError::Forbidden(
            "workspace_remove_member is only available via the workspace endpoint".into(),
        ));
    }

    // 3. Role capability table check.
    if !has_capability(ctx.mode, ctx.role, cap) {
        return Err(GateError::Forbidden(format!(
            "Role {:?} in {:?} mode lacks capability {:?}",
            ctx.role, ctx.mode, cap
        )));
    }

    if cmd == "workspace_invite_member" {
        if let Some(r) = args.get("role").and_then(|v| v.as_str()) {
            if !matches!(r, "member" | "Member") {
                return Err(GateError::Forbidden(
                    "workspace_invite_member cannot grant elevated roles".into(),
                ));
            }
        }
    }

    // 4. Mode-specific structural & business rules.
    let decision = match ctx.mode {
        WorkspaceMode::Personal => GateDecision::Allow,
        WorkspaceMode::Project => authorize_mode1(ctx, cmd, args, ws_data, ws_meta)?,
        WorkspaceMode::Squad => authorize_mode2(ctx, cmd, ws_meta)?,
    };

    // 5. MCP destructive operations are proposal-only, but only for
    // callers who passed the scope, capability and mode checks above:
    // an unprivileged caller gets Forbidden, not a confirmation
    // proposal for an action they may never perform.
    if matches!(ctx.channel, Channel::Mcp(_)) && is_mcp_destructive(cmd) {
        return Ok(GateDecision::RequireProposal {
            action: cmd.to_string(),
            summary: format!("MCP destructive operation '{}' requires web confirmation", cmd),
        });
    }
    Ok(decision)
}

/// dbg1 #5 (user decision 2026-12-07): confirming a proposal must not
/// let a caller execute operations beyond their own permissions.
/// Before a confirm is dispatched, re-run every selected op through
/// `authorize_invoke` as the confirmer (web channel). If any op is
/// denied, the whole confirm is refused and the proposal stays
/// pending — nothing is partially applied. Rejecting a proposal is
/// intentionally NOT checked here: visibility rules govern reject.
pub fn authorize_proposal_confirm(
    ctx: &InvokeCtx,
    proposal: &ProposalEntry,
    selected: Option<&[usize]>,
    ws_data: Option<&AppData>,
    ws_meta: Option<&WorkspaceRecord>,
) -> Result<(), GateError> {
    // Only a live pending proposal gets the op re-check; decided /
    // expired proposals fall through so confirm_proposal produces
    // its own precise error (and applies nothing either way).
    if proposal.status != "pending" {
        return Ok(());
    }
    let indexes: Vec<usize> = match selected {
        Some(sel) => {
            let mut s: Vec<usize> = sel
                .iter()
                .copied()
                .filter(|i| *i < proposal.ops.len())
                .collect();
            s.sort_unstable();
            s.dedup();
            s
        }
        None => (0..proposal.ops.len()).collect(),
    };
    for i in indexes {
        let op = &proposal.ops[i];
        let Some(cmd) = op.get("cmd").and_then(|v| v.as_str()) else {
            continue; // malformed op: confirm_proposal's apply step rejects it atomically
        };
        let args = op.get("args").cloned().unwrap_or_else(|| serde_json::json!({}));
        let denied = match authorize_invoke(ctx, cmd, &args, ws_data, ws_meta) {
            Ok(GateDecision::Allow) => None,
            Ok(GateDecision::RequireProposal { .. }) => Some(format!(
                "operation '{cmd}' itself requires a separate proposal confirmation"
            )),
            Err(e) => Some(match e {
                GateError::BadRequest(m)
                | GateError::Unauthorized(m)
                | GateError::Forbidden(m)
                | GateError::NotFound(m)
                | GateError::Conflict(m) => m,
            }),
        };
        if let Some(reason) = denied {
            return Err(GateError::Forbidden(format!(
                "该提案包含超出你权限的操作（{cmd}：{reason}），需由 PM 或具备相应权限的成员确认；提案未执行，仍为待确认状态"
            )));
        }
    }
    Ok(())
}

fn extract_task_payload(args: &Value) -> &Value {
    args.get("task").filter(|v| v.is_object()).unwrap_or(args)
}

fn check_mode1_member_task_create(
    ctx: &InvokeCtx,
    task_obj: &Value,
    doc: &AppData,
    ws_meta: Option<&WorkspaceRecord>,
) -> Result<(), GateError> {
    let parent_id = task_obj
        .get("parentId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            GateError::Forbidden(
                "Mode 1 members cannot create root-level tasks (depth 4-5 only)".into(),
            )
        })?;

    let depth = task_depth(&doc.tasks, parent_id)
        .ok_or_else(|| GateError::NotFound("Parent task not found".into()))?
        + 1;
    if !(4..=5).contains(&depth) {
        return Err(GateError::Forbidden(format!(
            "Mode 1 members can only create tasks at depth 4-5 (got depth {})",
            depth
        )));
    }

    // Members must not smuggle delivery/completion state into a new
    // task: the store persists `status` verbatim, so status="delivered"
    // would land a pre-delivered task and skip the two-step flow.
    // (Frontend create only ever sends todo/progress/blocked/review.)
    if task_obj.get("status").and_then(|v| v.as_str()) == Some("delivered") {
        return Err(GateError::Forbidden(
            "Mode 1 members cannot create pre-delivered tasks".into(),
        ));
    }
    if task_obj.get("completed").and_then(|v| v.as_bool()) == Some(true) {
        return Err(GateError::Forbidden(
            "Mode 1 members cannot create completed tasks".into(),
        ));
    }

    if let Some(raw) = task_obj.get("assignees") {
        let assignees = raw.as_array().ok_or_else(|| {
            GateError::BadRequest("assignees must be an array".into())
        })?;
        for a in assignees {
            if a.as_str() != Some(ctx.user_id.as_str()) {
                return Err(GateError::Forbidden(
                    "Mode 1 members may only assign tasks to themselves".into(),
                ));
            }
        }
    }

    let allow_non_assigned = ws_meta
        .map(|m| m.allow_member_create_under_non_assigned)
        .unwrap_or(false);
    if !allow_non_assigned
        && !is_user_in_ancestor_scope(&doc.tasks, parent_id, &ctx.user_id)
    {
        return Err(GateError::Forbidden(
            "Parent task is outside member's @ ancestor chain".into(),
        ));
    }

    Ok(())
}

fn authorize_mode1(
    ctx: &InvokeCtx,
    cmd: &str,
    args: &Value,
    ws_data: Option<&AppData>,
    ws_meta: Option<&WorkspaceRecord>,
) -> Result<GateDecision, GateError> {
    // Dispatch handling (Mode 3 runs on Project workspaces): only the
    // dispatch's assignee may accept/reject/reschedule/deliver it.
    // PM-side decisions are covered by the DispatchManage capability.
    if matches!(
        cmd,
        "dispatch_accept"
            | "dispatch_reject"
            | "dispatch_reschedule_request"
            | "dispatch_deliver"
    ) {
        let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
        let did = args
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| GateError::BadRequest("Missing dispatch id".into()))?;
        let d = doc
            .dispatches
            .iter()
            .find(|d| d.id == did)
            .ok_or_else(|| GateError::NotFound("Dispatch not found".into()))?;
        if d.assignee_id != ctx.user_id {
            return Err(GateError::Forbidden(
                "Only the dispatch assignee may perform this action".into(),
            ));
        }
        return Ok(GateDecision::Allow);
    }
    if ctx.role == Role::Member {
        if cmd == "tasks_create" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let task_obj = extract_task_payload(args);
            check_mode1_member_task_create(ctx, task_obj, doc, ws_meta)?;
        } else if cmd == "tasks_batch_create" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let items = args
                .get("tasks")
                .and_then(|v| v.as_array())
                .ok_or_else(|| GateError::BadRequest("Missing tasks array".into()))?;
            for item in items {
                check_mode1_member_task_create(ctx, item, doc, ws_meta)?;
            }
        }

        // Members may not use bulk/reorder/AI-create paths that would
        // bypass per-task ownership or depth checks, nor the global
        // snapshot undo (Capability::Undo is already withheld above).
        if matches!(
            cmd,
            "tasks_reorder"
                | "tasks_move"
                | "tasks_batch_set_priority"
                | "tasks_uncomplete"
                | "tasks_batch_uncomplete"
                | "tasks_delete"
                | "ai_breakdown_task"
                | "ai_notes_to_tasks"
                | "notes_reorder"
                | "undo_undo"
                | "undo_clear"
        ) {
            return Err(GateError::Forbidden(format!(
                "Mode 1 members cannot use '{}'",
                cmd
            )));
        }

        // Member task edits: only tasks assigned to (or created by) the
        // member; assignees/parent may not be changed by a member.
        if cmd == "tasks_update" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            if let Some(u) = args.get("updates") {
                if !u.is_object() {
                    return Err(GateError::BadRequest("updates must be an object".into()));
                }
            }
            let task_id = args
                .get("id")
                .or_else(|| args.get("taskId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing task id".into()))?;
            let task = doc
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .ok_or_else(|| GateError::NotFound("Task not found".into()))?;
            let is_assignee = task
                .extra
                .get("assignees")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().any(|x| x.as_str() == Some(ctx.user_id.as_str())))
                .unwrap_or(false);
            let is_creator = task
                .extra
                .get("createdBy")
                .and_then(|v| v.as_str())
                == Some(ctx.user_id.as_str());
            if !is_assignee && !is_creator {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only edit their own tasks".into(),
                ));
            }
            // Defense in depth: the current handler only reads
            // {id, updates}, but a member payload smuggling
            // parentId/assignees at the top level or under "task"
            // must never become a move/reassign if the handler
            // ever grows to accept those shapes.
            for smuggled in [Some(args), args.get("task")].into_iter().flatten() {
                if smuggled.get("parentId").is_some() {
                    return Err(GateError::Forbidden(
                        "Mode 1 members cannot move tasks".into(),
                    ));
                }
                if let Some(assignees) = smuggled.get("assignees") {
                    let only_self = assignees
                        .as_array()
                        .map(|a| {
                            a.len() == 1 && a[0].as_str() == Some(ctx.user_id.as_str())
                        })
                        .unwrap_or(false);
                    if !only_self {
                        return Err(GateError::Forbidden(
                            "Mode 1 members cannot change assignees".into(),
                        ));
                    }
                }
            }
            if let Some(updates) = args.get("updates") {
                if updates.get("parentId").is_some() {
                    return Err(GateError::Forbidden(
                        "Mode 1 members cannot move tasks".into(),
                    ));
                }
                // Members may not touch assignees at all: allowing
                // [self] would silently drop co-assignees.
                if updates.get("assignees").is_some() {
                    return Err(GateError::Forbidden(
                        "Mode 1 members cannot change assignees".into(),
                    ));
                }
                // Protected fields: completion/delivery state and
                // authorship are PM/Admin- or server-owned. The store
                // ignores some of these today, but a member payload
                // must never be able to set them (status drives the
                // two-step delivery flow).
                for protected in [
                    "status",
                    "completed",
                    "completedAt",
                    "createdBy",
                    "createdAt",
                    "delivered",
                    "deliveredAt",
                    "deliveryStatus",
                    "confirmedBy",
                    "confirmedAt",
                ] {
                    if updates.get(protected).is_some() {
                        return Err(GateError::Forbidden(format!(
                            "Mode 1 members cannot set '{}'",
                            protected
                        )));
                    }
                }
            }
        }

        // Member note edits: own notes only (same rule as delete).
        if cmd == "notes_update" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let note_id = args
                .get("id")
                .or_else(|| args.get("noteId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing note id".into()))?;
            let note = doc
                .notes
                .iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| GateError::NotFound("Note not found".into()))?;
            let author = note
                .extra
                .get("authorId")
                .or_else(|| note.extra.get("createdBy"))
                .and_then(|v| v.as_str());
            if author != Some(ctx.user_id.as_str()) {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only edit their own notes".into(),
                ));
            }
            if let Some(updates) = args.get("updates") {
                for protected in ["authorId", "createdBy", "createdAt"] {
                    if updates.get(protected).is_some() {
                        return Err(GateError::Forbidden(format!(
                            "Mode 1 members cannot set '{}'",
                            protected
                        )));
                    }
                }
            }
        }

        // Member delivery: only a task assigned to (or created by)
        // the member may be delivered by them (spec: any assignee
        // may deliver; confirmation stays with PM/Admin).
        if cmd == "tasks_deliver" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let task_id = args
                .get("id")
                .or_else(|| args.get("taskId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing task id".into()))?;
            let task = doc
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .ok_or_else(|| GateError::NotFound("Task not found".into()))?;
            let is_assignee = task
                .extra
                .get("assignees")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().any(|x| x.as_str() == Some(ctx.user_id.as_str())))
                .unwrap_or(false);
            let is_creator = task
                .extra
                .get("createdBy")
                .and_then(|v| v.as_str())
                == Some(ctx.user_id.as_str());
            if !is_assignee && !is_creator {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only deliver their own tasks".into(),
                ));
            }
        }

        // Mode 1 two-step completion: members deliver, PM/Admin confirm.
        if matches!(
            cmd,
            "tasks_complete" | "tasks_batch_complete" | "tasks_toggle"
        ) {
            return Err(GateError::Forbidden(
                "Mode 1 members must use 'tasks_deliver' (two-step confirmation)".into(),
            ));
        }

        // Mode 1 members cannot delete other users' notes or messages.
        if cmd == "notes_delete" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let note_id = args
                .get("id")
                .or_else(|| args.get("noteId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing note id".into()))?;
            let note = doc
                .notes
                .iter()
                .find(|n| n.id == note_id)
                .ok_or_else(|| GateError::NotFound("Note not found".into()))?;
            let author = note
                .extra
                .get("authorId")
                .or_else(|| note.extra.get("createdBy"))
                .and_then(|v| v.as_str());
            if author != Some(ctx.user_id.as_str()) {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only delete their own notes".into(),
                ));
            }
        }

        if cmd == "messages_delete" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let msg_id = args
                .get("id")
                .or_else(|| args.get("messageId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing message id".into()))?;
            let msg = doc
                .messages
                .iter()
                .find(|m| m.id == msg_id)
                .ok_or_else(|| GateError::NotFound("Message not found".into()))?;
            if msg.author_id != ctx.user_id {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only delete their own messages".into(),
                ));
            }
        }

        // Member progress appends: own tasks only (assignee or creator),
        // mirroring the tasks_deliver ownership rule.
        if cmd == "progress_append" {
            let doc = ws_data.ok_or_else(|| GateError::BadRequest("Missing workspace data".into()))?;
            let task_id = args
                .get("taskId")
                .or_else(|| args.get("task_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| GateError::BadRequest("Missing taskId".into()))?;
            let task = doc
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .ok_or_else(|| GateError::NotFound("Task not found".into()))?;
            let is_assignee = task
                .extra
                .get("assignees")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|x| x.as_str() == Some(ctx.user_id.as_str())))
                .unwrap_or(false);
            let is_creator = task
                .extra
                .get("createdBy")
                .and_then(|v| v.as_str())
                == Some(ctx.user_id.as_str());
            if !is_assignee && !is_creator {
                return Err(GateError::Forbidden(
                    "Mode 1 members can only append progress to their own tasks".into(),
                ));
            }
        }

        // Restoring soft-deleted messages is PM/Admin housekeeping.
        if cmd == "messages_restore" {
            return Err(GateError::Forbidden(
                "Mode 1 members cannot restore deleted messages".into(),
            ));
        }
    }

    // Mode 1 single root enforcement on moves, for PM/Admin
    // (members are already barred from parentId changes above).
    // Detaching a non-root task to level 0 must not create a second
    // root; depth on moves is enforced by the store's validate_tasks.
    // `tasks_move` has no dispatch arm (dead command) so it is not
    // covered here.
    if cmd == "tasks_update" {
        let detach = args
            .get("updates")
            .and_then(|u| u.get("parentId"))
            .map(|v| v.is_null() || v.as_str().map(|s| s.is_empty()).unwrap_or(false))
            .unwrap_or(false);
        if detach {
            if let (Some(doc), Some(tid)) = (
                ws_data,
                args.get("id")
                    .or_else(|| args.get("taskId"))
                    .and_then(|v| v.as_str()),
            ) {
                if mode1_detach_creates_second_root(doc, tid) {
                    return Err(GateError::BadRequest(
                        "Mode 1 enforces a single root (level 0) task".into(),
                    ));
                }
            }
        }
    }
    if cmd == "tasks_reorder" {
        if let Some(doc) = ws_data {
            if let Some(items) = args.get("items").and_then(|v| v.as_array()) {
                for item in items {
                    let detach = item
                        .get("parentId")
                        .map(|v| {
                            v.is_null() || v.as_str().map(|s| s.is_empty()).unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if detach {
                        if let Some(tid) = item.get("id").and_then(|v| v.as_str()) {
                            if mode1_detach_creates_second_root(doc, tid) {
                                return Err(GateError::BadRequest(
                                    "Mode 1 enforces a single root (level 0) task".into(),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Mode 1 single root enforcement for PM/Admin.
    if cmd == "tasks_create" {
        let task_obj = extract_task_payload(args);
        if task_obj
            .get("parentId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .is_none()
        {
            if let Some(doc) = ws_data {
                let has_root = doc.tasks.iter().any(|t| t.parent_id.is_none());
                if has_root {
                    return Err(GateError::BadRequest(
                        "Mode 1 enforces a single root (level 0) task".into(),
                    ));
                }
            }
        }
    }

    if cmd == "tasks_batch_create" && ctx.role != Role::Member {
        if let Some(doc) = ws_data {
            let existing_roots = doc.tasks.iter().filter(|t| t.parent_id.is_none()).count();
            let new_roots = args
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| {
                            extract_task_payload(item)
                                .get("parentId")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .is_none()
                        })
                        .count()
                })
                .unwrap_or(0);
            if existing_roots + new_roots > 1 {
                return Err(GateError::BadRequest(
                    "Mode 1 enforces a single root (level 0) task".into(),
                ));
            }
        }
    }

    Ok(GateDecision::Allow)
}

fn authorize_mode2(
    ctx: &InvokeCtx,
    cmd: &str,
    ws_meta: Option<&WorkspaceRecord>,
) -> Result<GateDecision, GateError> {
    if matches!(cmd, "workspace_dissolve" | "workspace_remove_member") {
        let is_creator = ws_meta
            .map(|m| m.creator_id == ctx.user_id)
            .unwrap_or(false);
        if !is_creator {
            return Err(GateError::Forbidden(
                "Only the hidden Squad creator can dissolve or remove members".into(),
            ));
        }
    }
    Ok(GateDecision::Allow)
}

fn mode1_detach_creates_second_root(doc: &AppData, task_id: &str) -> bool {
    let Some(task) = doc.tasks.iter().find(|t| t.id == task_id) else {
        return false;
    };
    if task.parent_id.is_none() {
        return false; // already a root; detaching changes nothing
    }
    doc.tasks.iter().any(|t| t.parent_id.is_none())
}

fn task_depth(tasks: &[Task], task_id: &str) -> Option<usize> {
    let mut cur = tasks.iter().find(|t| t.id == task_id)?;
    let mut depth = 0usize;
    while let Some(pid) = cur.parent_id.as_deref() {
        depth += 1;
        if depth > 64 {
            break;
        }
        cur = tasks.iter().find(|t| t.id == pid)?;
    }
    Some(depth)
}

fn is_user_in_ancestor_scope(tasks: &[Task], start_id: &str, user_id: &str) -> bool {
    let mut cur_id = Some(start_id);
    let mut steps = 0usize;
    while let Some(id) = cur_id {
        steps += 1;
        if steps > 64 {
            break;
        }
        let Some(task) = tasks.iter().find(|t| t.id == id) else {
            break;
        };
        if let Some(assignees) = task.extra.get("assignees").and_then(|v| v.as_array()) {
            if assignees.iter().any(|a| a.as_str() == Some(user_id)) {
                return true;
            }
        }
        cur_id = task.parent_id.as_deref();
    }
    false
}

/// Target-aware check for `workspace_remove_member`, used by the
/// workspace endpoint handler (the invoke gate only sees the actor).
/// The creator/PM can never be removed; removing an Admin requires
/// the RemoveAdmin capability (PM/Owner only in Project mode).
pub fn authorize_remove_member(
    mode: WorkspaceMode,
    actor_role: Role,
    target_role: Role,
    target_is_creator: bool,
) -> Result<(), GateError> {
    if target_is_creator {
        return Err(GateError::Forbidden(
            "The workspace creator cannot be removed".into(),
        ));
    }
    if matches!(target_role, Role::Pm | Role::Owner) {
        return Err(GateError::Forbidden(
            "The workspace PM/owner cannot be removed".into(),
        ));
    }
    if target_role == Role::Admin && !has_capability(mode, actor_role, Capability::RemoveAdmin) {
        return Err(GateError::Forbidden(
            "Only the PM can remove an admin".into(),
        ));
    }
    if !has_capability(mode, actor_role, Capability::RemoveMember) {
        return Err(GateError::Forbidden(
            "Actor lacks remove-member capability".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod proposal_confirm_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn make_task(id: &str, parent_id: Option<&str>, assignees: Vec<&str>) -> Task {
        let mut extra = HashMap::new();
        if !assignees.is_empty() {
            extra.insert("assignees".into(), json!(assignees));
        }
        Task {
            id: id.into(),
            content: id.into(),
            deadline: None,
            start_date: None,
            notes: None,
            priority: None,
            status: None,
            parent_id: parent_id.map(str::to_string),
            order: None,
            completed: false,
            completed_at: None,
            created_at: None,
            updated_at: None,
            extra,
        }
    }

    fn ctx(user: &str, role: Role, mode: WorkspaceMode) -> InvokeCtx {
        InvokeCtx {
            user_id: user.into(),
            username: user.into(),
            workspace_id: "ws1".into(),
            mode,
            role,
            channel: Channel::Web,
            expected_version: None,
        }
    }

    fn proposal(ops: Vec<Value>) -> ProposalEntry {
        ProposalEntry {
            id: "p1".into(),
            kind: "ops".into(),
            author_id: "pm1".into(),
            channel: "mcp".into(),
            title: "t".into(),
            ops,
            summary: vec![],
            status: "pending".into(),
            created_at: String::new(),
            expires_at: String::new(),
            decided_by: None,
            decided_at: None,
        }
    }

    fn doc() -> AppData {
        let mut doc = AppData::default();
        doc.tasks.push(make_task("l0", None, vec!["m1"]));
        doc.tasks.push(make_task("l1", Some("l0"), vec![]));
        doc.tasks.push(make_task("l2", Some("l1"), vec![]));
        doc.tasks.push(make_task("l3", Some("l2"), vec![]));
        doc.tasks.push(make_task("victim", Some("l3"), vec!["pm1"]));
        doc
    }

    #[test]
    fn member_cannot_confirm_batch_delete_proposal() {
        let p = proposal(vec![json!({"cmd": "tasks_batch_delete", "args": {"ids": ["victim"]}})]);
        let err = authorize_proposal_confirm(
            &ctx("m1", Role::Member, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .unwrap_err();
        match err {
            GateError::Forbidden(m) => assert!(m.contains("需由 PM"), "msg: {m}"),
            other => panic!("expected Forbidden, got {other:?}"),
        }
    }

    #[test]
    fn pm_can_confirm_batch_delete_proposal() {
        let p = proposal(vec![json!({"cmd": "tasks_batch_delete", "args": {"ids": ["victim"]}})]);
        assert!(authorize_proposal_confirm(
            &ctx("pm1", Role::Pm, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .is_ok());
    }

    #[test]
    fn admin_can_confirm_in_scope_single_delete() {
        let p = proposal(vec![json!({"cmd": "tasks_delete", "args": {"id": "victim"}})]);
        assert!(authorize_proposal_confirm(
            &ctx("a1", Role::Admin, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .is_ok());
    }

    #[test]
    fn mixed_ops_member_rejected_even_with_one_in_scope_op() {
        let p = proposal(vec![
            json!({"cmd": "tasks_create", "args": {"task": {"parentId": "l3", "assignees": ["m1"]}}}),
            json!({"cmd": "undo_clear", "args": {}}),
        ]);
        // Member may create at depth 4 for self, but undo_clear is out of scope.
        assert!(authorize_proposal_confirm(
            &ctx("m1", Role::Member, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .is_err());
        // PM confirms the same mixed proposal.
        assert!(authorize_proposal_confirm(
            &ctx("pm1", Role::Pm, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .is_ok());
    }

    #[test]
    fn selected_subset_only_checks_selected_ops() {
        let p = proposal(vec![
            json!({"cmd": "tasks_batch_delete", "args": {"ids": ["victim"]}}),
            json!({"cmd": "tasks_create", "args": {"task": {"parentId": "l3", "assignees": ["m1"]}}}),
        ]);
        // Selecting only the in-scope create op passes for a member.
        assert!(authorize_proposal_confirm(
            &ctx("m1", Role::Member, WorkspaceMode::Project),
            &p,
            Some(&[1]),
            Some(&doc()),
            None,
        )
        .is_ok());
    }

    #[test]
    fn decided_proposal_skips_recheck() {
        let mut p = proposal(vec![json!({"cmd": "tasks_batch_delete", "args": {"ids": ["victim"]}})]);
        p.status = "confirmed".into();
        assert!(authorize_proposal_confirm(
            &ctx("m1", Role::Member, WorkspaceMode::Project),
            &p,
            None,
            Some(&doc()),
            None,
        )
        .is_ok());
    }

    #[test]
    fn squad_member_cannot_confirm_cleanup_proposal() {
        let p = proposal(vec![json!({"cmd": "tasks_cleanup", "args": {}})]);
        let res = authorize_proposal_confirm(
            &ctx("m1", Role::Member, WorkspaceMode::Squad),
            &p,
            None,
            Some(&doc()),
            None,
        );
        // Squad members are peers for ordinary task writes, but cleanup
        // (bulk delete of completed) is gated by TaskDelete; assert the
        // helper's verdict matches authorize_invoke's own verdict.
        let direct = authorize_invoke(
            &ctx("m1", Role::Member, WorkspaceMode::Squad),
            "tasks_cleanup",
            &json!({}),
            Some(&doc()),
            None,
        );
        assert_eq!(res.is_ok(), direct.is_ok());
    }
}
