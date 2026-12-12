pub mod model;
pub mod store;
pub mod mcp;
pub mod xlsx_gantt;
pub mod ai;
pub mod meta;
pub mod workspace;
pub mod gate;
pub mod migration;
pub mod collab;
pub mod features;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::{
    Extension, Json, Router,
    extract::{Query, Request, State},
    http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, Version, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_http::compression::{
    CompressionLayer,
    predicate::{DefaultPredicate, Predicate},
};
use tower_http::services::{ServeDir, ServeFile};
use axum::routing::get_service;
use axum::extract::{ConnectInfo, DefaultBodyLimit};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use chrono::Local;

use crate::gate::{authorize_invoke, authorize_proposal_confirm, authorize_remove_member, resolve_workspace_id, Channel, GateDecision, InvokeCtx};
use crate::meta::{atomic_write_file, InstanceLock, LockLevel, MetaStore, OrderedGuard, OrderedMutex};
use crate::migration::migrate_v1_to_v2;
use crate::model::{McpScope, Role, Task, WorkspaceMode};
use crate::store::DataStore;
use crate::workspace::WorkspaceManager;

type WorkspaceStore = Arc<OrderedMutex<DataStore>>;

#[derive(Deserialize)]
struct InvokeRequest {
    cmd: String,
    #[serde(default)]
    args: Value,
    #[serde(default, alias = "workspaceId")]
    workspace_id: Option<String>,
}

#[derive(Clone, Debug)]
struct AuthUser {
    user_id: String,
    username: String,
}

const UNIMPLEMENTED_M1_COMMANDS: &[&str] = &[
    "dialog_confirm",
    "clipboard_write",
    "data_read_file",
    "gantt_request_save_path",
    "gantt_write_image_buffer",
];

fn get_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    key: &str,
) -> Result<T, (StatusCode, String)> {
    let val = args.get(key).cloned().unwrap_or(Value::Null);
    serde_json::from_value(val).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid or missing argument '{}': {}", key, e),
        )
    })
}

fn to_json<T: serde::Serialize>(val: T) -> Result<Value, (StatusCode, String)> {
    serde_json::to_value(val).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn store_err(msg: String) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg)
}

/// Optional argument: absent/null -> None; present but wrong type -> 400
/// (instead of silently falling back to a default).
fn opt_arg<T: serde::de::DeserializeOwned>(
    args: &Value,
    key: &str,
) -> Result<Option<T>, (StatusCode, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid '{}': {}", key, e),
            )
        }),
    }
}

/// A pending reschedule request only makes sense while the dispatch
/// is still in the planning stage (inbox/accepted/returned — the
/// states decide_reschedule accepts). Leaving that stage (deliver /
/// reject / return / confirm) must settle it, otherwise it stays
/// "pending" forever: decide fails on the new status, a fresh request
/// is refused as duplicate, and after a return the stale request
/// could still be approved and rewrite the deadline (2026-12-12
/// Grok debug #2-1). Auto-reject keeps the record visible.
fn settle_pending_reschedule(d: &mut crate::model::DispatchEntry) {
    if let Some(r) = d.reschedule.as_mut() {
        if r.status == "pending" {
            r.status = "rejected".to_string();
        }
    }
}

fn dispatch_invoke(
    mut store: OrderedGuard<'_, DataStore>,
    cmd: &str,
    args: Value,
) -> Result<Value, (StatusCode, String)> {
    let args = if args.is_null() { json!({}) } else { args };
    if !args.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Field 'args' must be a JSON object".to_string(),
        ));
    }


    // Write commands refresh first, so an external edit to the data file
    // (e.g. by the desktop app) is never silently overwritten from stale
    // in-memory state. Read arms refresh individually; refresh is a no-op
    // when the file has not changed.
    let is_write = !matches!(
        cmd,
        "tasks_get_all"
            | "tasks_get_active"
            | "tasks_get_completed"
            | "notes_list"
            | "config_get"
            | "reports_list"
            | "reports_get"
            | "backups_list"
            | "undo_list"
            | "data_export"
            | "gantt_data"
            | "gantt_export_csv"
            | "gantt_export_excel"
            | "reminder_get_payload"
            | "debug_data_path"
            | "ai_get_config"
            | "ai_list_models"
            | "ai_test_connection"
            | "messages_list"
            | "progress_list"
            | "proposals_list"
            | "reviews_list"
            | "notifications_list"
            | "audit_list"
            | "dispatch_list"
    );
    // Recovery commands replace the data file wholesale and must stay
    // reachable when it is corrupt; unknown and unimplemented commands
    // must answer 404/501 without depending on the store. Decide those
    // before the write pre-refresh below can fail on a bad file.
    if UNIMPLEMENTED_M1_COMMANDS.contains(&cmd) {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            format!("Command '{}' is not implemented in module-web M1", cmd),
        ));
    }
    if !matches!(
        cmd,
        "ai_breakdown_task"
            | "ai_generate_weekly_report"
            | "ai_get_config"
            | "ai_list_models"
            | "ai_notes_to_tasks"
            | "ai_save_config"
            | "ai_test_connection"
            | "app_open_settings"
            | "app_update_tray_language"
            | "app_version"
            | "backups_list"
            | "backups_restore"
            | "config_get"
            | "config_update"
            | "data_export"
            | "data_import"
            | "debug_data_path"
            | "gantt_data"
            | "gantt_export_csv"
            | "gantt_export_excel"
            | "hotkey_get"
            | "hotkey_set"
            | "notes_create"
            | "notes_delete"
            | "notes_list"
            | "notes_reorder"
            | "notes_update"
            | "messages_list"
            | "messages_post"
            | "messages_delete"
            | "messages_restore"
            | "progress_list"
            | "progress_append"
            | "proposals_list"
            | "proposals_create"
            | "proposals_confirm"
            | "proposals_reject"
            | "reviews_list"
            | "reviews_generate"
            | "reviews_confirm"
            | "notifications_list"
            | "notifications_mark_read"
            | "audit_list"
            | "dispatch_list"
            | "dispatch_create"
            | "dispatch_accept"
            | "dispatch_reject"
            | "dispatch_reschedule_request"
            | "dispatch_reschedule_decide"
            | "dispatch_deliver"
            | "dispatch_confirm"
            | "dispatch_return"
            | "tasks_deliver"
            | "tasks_confirm_delivery"
            | "tasks_return_delivery"
            | "reminder_focus_task"
            | "reminder_get_payload"
            | "reminder_open_panel"
            | "reports_current_week_id"
            | "reports_delete"
            | "reports_generate"
            | "reports_get"
            | "reports_last_week_id"
            | "reports_list"
            | "reports_update"
            | "tasks_batch_complete"
            | "tasks_batch_create"
            | "tasks_batch_delete"
            | "tasks_batch_set_priority"
            | "tasks_batch_uncomplete"
            | "tasks_cleanup"
            | "tasks_complete"
            | "tasks_create"
            | "tasks_delete"
            | "tasks_get_active"
            | "tasks_get_all"
            | "tasks_get_completed"
            | "tasks_reorder"
            | "tasks_uncomplete"
            | "tasks_update"
            | "undo_can_undo"
            | "undo_clear"
            | "undo_list"
            | "undo_undo"
            | "widget_focus_main"
            | "widget_get_pinned"
            | "widget_set_always_on_top"
            | "widget_status"
            | "widget_toggle"
            | "window_hide"
    ) {
        return Err((StatusCode::NOT_FOUND, format!("Unknown command: {}", cmd)));
    }
    if is_write && !matches!(cmd, "backups_restore" | "data_import") {
        store.refresh_from_disk().map_err(store_err)?;
    }

    match cmd {
        // ==================== Tasks (15) ====================
        "tasks_get_all" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_all_tasks())
        }
        "tasks_get_active" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_active_tasks())
        }
        "tasks_get_completed" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_completed_tasks())
        }
        "tasks_create" => {
            let task: Task = get_arg(&args, "task")?;
            let res = store.create_task(task).map_err(store_err)?;
            to_json(res)
        }
        "tasks_batch_create" => {
            let tasks: Vec<Task> = get_arg(&args, "tasks")?;
            let res = store.batch_create_tasks(tasks).map_err(store_err)?;
            to_json(res)
        }
        "tasks_update" => {
            let id: String = get_arg(&args, "id")?;
            let updates: Value = get_arg(&args, "updates")?;
            let res = store.update_task(&id, updates).map_err(store_err)?;
            to_json(res)
        }
        "tasks_delete" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.delete_task(&id).map_err(store_err)?;
            Ok(json!({ "deleted": res, "promoted": [], "promotedTasks": [] }))
        }
        "tasks_complete" => {
            let id: String = get_arg(&args, "id")?;
            let (target, affected) = store.complete_task(&id).map_err(store_err)?;
            let mut all_completed = vec![target];
            all_completed.extend(affected);
            to_json(all_completed)
        }
        "tasks_uncomplete" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.uncomplete_task(&id).map_err(store_err)?;
            to_json(res)
        }
        "tasks_batch_complete" => {
            let ids: Vec<String> = get_arg(&args, "ids")?;
            let res = store.batch_complete_tasks(ids).map_err(store_err)?;
            to_json(res)
        }
        "tasks_batch_uncomplete" => {
            let ids: Vec<String> = get_arg(&args, "ids")?;
            let res = store.batch_uncomplete_tasks(ids).map_err(store_err)?;
            to_json(res)
        }
        "tasks_batch_delete" => {
            let ids: Vec<String> = get_arg(&args, "ids")?;
            let count = store.batch_delete_tasks(ids).map_err(store_err)?;
            to_json(count)
        }
        "tasks_batch_set_priority" => {
            let ids: Vec<String> = get_arg(&args, "ids")?;
            // A MISSING priority key must not silently clear every
            // listed task's priority; an explicit null still clears.
            if !args.as_object().map(|o| o.contains_key("priority")).unwrap_or(false) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Field 'priority' is required (use null to clear)".to_string(),
                ));
            }
            let priority: Option<String> = get_arg(&args, "priority")?;
            let count = store
                .batch_set_priority(ids, priority.as_deref())
                .map_err(store_err)?;
            to_json(count)
        }
        "tasks_reorder" => {
            let items: Vec<Value> = get_arg(&args, "items")?;
            let res = store.reorder_tasks(items).map_err(store_err)?;
            to_json(res)
        }
        "tasks_cleanup" => {
            let count = store.cleanup_tasks().map_err(store_err)?;
            Ok(json!({ "removed": count }))
        }

        // ==================== Notes (5) ====================
        "notes_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_notes())
        }
        "notes_create" => {
            let input: Value = get_arg(&args, "input")?;
            let note = store.create_note(input).map_err(store_err)?;
            to_json(note)
        }
        "notes_update" => {
            let id: String = get_arg(&args, "id")?;
            let updates: Value = get_arg(&args, "updates")?;
            let note = store.update_note(&id, updates).map_err(store_err)?;
            to_json(note)
        }
        "notes_delete" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.delete_note(&id).map_err(store_err)?;
            to_json(res)
        }
        "notes_reorder" => {
            let items: Vec<Value> = get_arg(&args, "items")?;
            let res = store.reorder_notes(items).map_err(store_err)?;
            to_json(res)
        }

        // ==================== Collab: messages / progress / delivery ====================
        "messages_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            // Lazy retention: the invoke handler stamps the workspace's
            // retention policy into args; purge errors never fail reads.
            if let Some(d) = args.get("__retentionDays").and_then(|v| v.as_i64()) {
                let _ = store.purge_by_retention(Some(d));
            }
            let include_deleted = args
                .get("includeDeleted")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            to_json(store.list_messages(include_deleted))
        }
        "messages_post" => {
            let body: String = get_arg(&args, "body")?;
            let parent_id: Option<String> = opt_arg(&args, "parentId")?;
            let author_id: String = get_arg(&args, "authorId")?;
            let res = store
                .post_message(&author_id, &body, parent_id.as_deref())
                .map_err(store_err)?;
            to_json(res)
        }
        "messages_delete" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.soft_delete_message(&id).map_err(store_err)?;
            to_json(res)
        }
        "messages_restore" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.restore_message(&id).map_err(store_err)?;
            to_json(res)
        }
        "progress_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            let task_id: Option<String> = opt_arg(&args, "taskId")?;
            to_json(store.list_progress(task_id.as_deref()))
        }
        "progress_append" => {
            let task_id: String = get_arg(&args, "taskId")?;
            let body: String = get_arg(&args, "body")?;
            let author_id: String = get_arg(&args, "authorId")?;
            let res = store
                .append_progress(&task_id, &author_id, &body)
                .map_err(store_err)?;
            to_json(res)
        }
        "tasks_deliver" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let res = store.deliver_task(&id, &actor_id).map_err(store_err)?;
            to_json(res)
        }
        "tasks_confirm_delivery" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let res = store.confirm_delivery(&id, &actor_id).map_err(store_err)?;
            to_json(res)
        }
        "tasks_return_delivery" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let reason: String = get_arg(&args, "reason")?;
            let res = store
                .return_delivery(&id, &actor_id, &reason)
                .map_err(store_err)?;
            to_json(res)
        }


        // ==================== Proposals / Reviews / Notifications / Dispatch ====================
        "proposals_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.list_proposals())
        }
        "proposals_create" => {
            let kind: String = get_arg(&args, "kind").unwrap_or_else(|_| "ops".to_string());
            let title: String = get_arg(&args, "title")?;
            let ops: Vec<Value> = get_arg(&args, "ops")?;
            let author_id: String = get_arg(&args, "authorId")?;
            let res = store
                .create_proposal(&kind, &author_id, "web", &title, ops)
                .map_err(store_err)?;
            to_json(res)
        }
        "proposals_confirm" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let selected: Option<Vec<usize>> = opt_arg(&args, "selected")?;
            let res = store
                .confirm_proposal(&id, &actor_id, selected)
                .map_err(store_err)?;
            to_json(res)
        }
        "proposals_reject" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let res = store.reject_proposal(&id, &actor_id).map_err(store_err)?;
            to_json(res)
        }
        "reviews_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            // Auto-generation: the invoke handler stamps the workspace's
            // configured auto period; failures never fail the read.
            if let Some(kind) = args
                .get("__reviewPeriod")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let _ = store.ensure_auto_review(kind);
            }
            to_json(store.list_reviews())
        }
        "reviews_generate" => {
            let kind: String = get_arg(&args, "periodKind")?;
            let period_id: Option<String> = opt_arg(&args, "periodId")?;
            let res = store
                .generate_review(&kind, period_id.as_deref())
                .map_err(store_err)?;
            to_json(res)
        }
        "reviews_confirm" => {
            let id: String = get_arg(&args, "id")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let res = store.confirm_review(&id, &actor_id).map_err(store_err)?;
            to_json(res)
        }
        "notifications_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            let recipient: String = get_arg(&args, "recipientId")?;
            let kind: Option<String> = opt_arg(&args, "kind")?;
            to_json(store.list_notifications(&recipient, kind.as_deref()))
        }
        "notifications_mark_read" => {
            let id: String = get_arg(&args, "id")?;
            let recipient: String = get_arg(&args, "recipientId")?;
            let res = store
                .mark_notification_read(&recipient, &id)
                .map_err(store_err)?;
            to_json(res)
        }
        "audit_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.data.audit.clone())
        }
        "dispatch_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.list_dispatches())
        }
        "dispatch_create" => {
            let title: String = get_arg(&args, "title")?;
            let body: Option<String> = opt_arg(&args, "body")?;
            let deadline: Option<String> = opt_arg(&args, "deadline")?;
            let priority: Option<String> = opt_arg(&args, "priority")?;
            let assignee: String = get_arg(&args, "assigneeId")?;
            let creator: String = get_arg(&args, "actorId")?;
            let path: Vec<String> = get_arg(&args, "suggestedParentPath")
                .unwrap_or_default();
            let res = store
                .create_dispatch(
                    &title,
                    body.as_deref(),
                    deadline.as_deref(),
                    priority.as_deref(),
                    &assignee,
                    &creator,
                    path,
                )
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_accept" => {
            let id: String = get_arg(&args, "id")?;
            let res = store
                .update_dispatch(&id, |d| {
                    if d.status != "inbox" && d.status != "returned" {
                        return Err(format!(
                            "Cannot accept a dispatch in status {}",
                            d.status
                        ));
                    }
                    d.status = "accepted".to_string();
                    // Re-accept after a return: the return reason no
                    // longer describes the dispatch (it used to ride
                    // along to delivered/confirmed and render as a
                    // stale 理由). Grok debug #2-2.
                    d.reject_reason = None;
                    Ok(())
                })
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_reject" => {
            let id: String = get_arg(&args, "id")?;
            let reason: String = get_arg(&args, "reason")?;
            if reason.trim().is_empty() {
                return Err(store_err("Reject reason cannot be empty".to_string()));
            }
            if reason.trim().chars().count() > 4000 {
                return Err(store_err("Reject reason exceeds 4000 characters".to_string()));
            }
            let res = store
                .update_dispatch(&id, |d| {
                    if d.status != "inbox" {
                        return Err(format!(
                            "Cannot reject a dispatch in status {}",
                            d.status
                        ));
                    }
                    d.status = "rejected".to_string();
                    d.reject_reason = Some(reason.trim().to_string());
                    settle_pending_reschedule(d);
                    Ok(())
                })
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_reschedule_request" => {
            let id: String = get_arg(&args, "id")?;
            let new_deadline: String = get_arg(&args, "newDeadline")?;
            let reason: String = get_arg(&args, "reason")?;
            let res = store
                .request_reschedule(&id, &new_deadline, &reason)
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_reschedule_decide" => {
            let id: String = get_arg(&args, "id")?;
            let approve: bool = get_arg(&args, "approve")?;
            let actor_id: String = get_arg(&args, "actorId")?;
            let res = store
                .decide_reschedule(&id, approve, &actor_id)
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_deliver" => {
            let id: String = get_arg(&args, "id")?;
            let res = store
                .update_dispatch(&id, |d| {
                    if d.status != "accepted" {
                        return Err(format!(
                            "Cannot deliver a dispatch in status {}",
                            d.status
                        ));
                    }
                    d.status = "delivered".to_string();
                    settle_pending_reschedule(d);
                    Ok(())
                })
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_confirm" => {
            let id: String = get_arg(&args, "id")?;
            let res = store
                .update_dispatch(&id, |d| {
                    if d.status != "delivered" {
                        return Err(format!(
                            "Cannot confirm a dispatch in status {}",
                            d.status
                        ));
                    }
                    d.status = "confirmed".to_string();
                    settle_pending_reschedule(d);
                    Ok(())
                })
                .map_err(store_err)?;
            to_json(res)
        }
        "dispatch_return" => {
            let id: String = get_arg(&args, "id")?;
            let reason: String = get_arg(&args, "reason")?;
            if reason.trim().is_empty() {
                return Err(store_err("Return reason cannot be empty".to_string()));
            }
            if reason.trim().chars().count() > 4000 {
                return Err(store_err("Return reason exceeds 4000 characters".to_string()));
            }
            let res = store
                .update_dispatch(&id, |d| {
                    if d.status != "delivered" {
                        return Err(format!(
                            "Cannot return a dispatch in status {}",
                            d.status
                        ));
                    }
                    d.status = "returned".to_string();
                    d.reject_reason = Some(reason.trim().to_string());
                    settle_pending_reschedule(d);
                    Ok(())
                })
                .map_err(store_err)?;
            to_json(res)
        }

        // ==================== Config (2) ====================
        "config_get" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_config())
        }
        "config_update" => {
            let updates: Value = get_arg(&args, "updates")?;
            let res = store.update_config(updates).map_err(store_err)?;
            to_json(res)
        }

        // ==================== Gantt (1) ====================
        "gantt_data" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.get_gantt_data())
        }

        // ==================== Reports (7) ====================
        "reports_list" => {
            store.refresh_from_disk().map_err(store_err)?;
            to_json(store.list_reports())
        }
        "reports_get" => {
            store.refresh_from_disk().map_err(store_err)?;
            let week_id: String = get_arg(&args, "weekId")?;
            // Reports are stored under their canonical week id; an
            // unpadded spelling ("2026-W7") resolves to it.
            let report = store.get_report(&week_id).or_else(|| {
                DataStore::canonical_week_id(&week_id)
                    .ok()
                    .and_then(|c| store.get_report(&c))
            });
            to_json(report)
        }
        "reports_generate" => {
            let week_id: String = get_arg(&args, "weekId")?;
            let res = store.generate_report(&week_id).map_err(store_err)?;
            to_json(res)
        }
        "reports_current_week_id" => to_json(DataStore::current_week_id()),
        "reports_last_week_id" => to_json(DataStore::last_week_id()),
        "reports_delete" => {
            let week_id: String = get_arg(&args, "weekId")?;
            let res = store.delete_report(&week_id).map_err(store_err)?;
            to_json(res)
        }
        "reports_update" => {
            let week_id: String = get_arg(&args, "weekId")?;
            let updates: Value = get_arg(&args, "updates")?;
            let res = store.update_report(&week_id, updates).map_err(store_err)?;
            to_json(res)
        }

        // ==================== Undo (4) ====================
        "undo_list" => {
            let labels: Vec<Value> = store
                .undo_list()
                .into_iter()
                .rev()
                .map(|label| json!({ "label": label }))
                .collect();
            to_json(labels)
        }
        "undo_can_undo" => to_json(store.can_undo()),
        "undo_undo" => {
            let action = store.undo().map_err(store_err)?;
            let remaining = store.undo_stack.len();
            Ok(json!({ "ok": true, "label": action, "restoredAction": action, "remaining": remaining }))
        }
        "undo_clear" => {
            store.clear_undo();
            Ok(Value::Null)
        }

        // ==================== Backups (2) ====================
        "backups_list" => {
            let res = store.list_backups().map_err(store_err)?;
            to_json(res)
        }
        "backups_restore" => {
            let id: String = get_arg(&args, "id")?;
            let res = store.restore_backup(&id).map_err(store_err)?;
            to_json(res)
        }

        // ==================== Debug ====================
        "debug_data_path" => to_json(store.file_path.to_string_lossy().to_string()),

        // ==================== Data export / import ====================
        "data_export" => {
            store.refresh_from_disk().map_err(store_err)?;
            let snapshot = store.export_snapshot();
            let task_count = store.data.tasks.len();
            let content = serde_json::to_string_pretty(&snapshot)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let filename = format!("数据备份-{}.json", Local::now().format("%Y%m%d_%H%M%S"));
            Ok(json!({ "ok": true, "filename": filename, "content": content, "tasks": task_count }))
        }
        "data_import" => {
            let snapshot: Value = get_arg(&args, "snapshot")?;
            let mode: Option<String> = opt_arg(&args, "mode")?;
            // An empty mode string means "not specified", not replace.
            let mode = match mode.as_deref() {
                None | Some("") => "merge",
                Some(m) => m,
            };
            let res = store
                .import_snapshot(snapshot, mode)
                .map_err(store_err)?;
            to_json(res)
        }

        // ==================== Gantt exports (download payloads) ====================
        "gantt_export_csv" => {
            let scope: Option<Vec<String>> = opt_arg(&args, "projectScopeIds")?;
            store.refresh_from_disk().map_err(store_err)?;
            let tasks = store.get_scoped_gantt_data(&scope.unwrap_or_default());
            let mut csv = String::from("\u{FEFF}");
            csv.push_str("任务ID,任务内容,层级,开始日期,截止日期\n");
            let count = tasks.len();
            for t in &tasks {
                csv.push_str(&format!(
                    "\"{}\",\"{}\",{},\"{}\",\"{}\"\n",
                    neutralize_csv_formula(&t.id).replace('"', "\"\""),
                    neutralize_csv_formula(&t.content).replace('"', "\"\""),
                    t.level,
                    neutralize_csv_formula(&t.start).replace('"', "\"\""),
                    neutralize_csv_formula(&t.end).replace('"', "\"\"")
                ));
            }
            let filename = format!("甘特图-{}.csv", Local::now().format("%Y%m%d"));
            Ok(json!({ "success": true, "filename": filename, "base64": B64.encode(csv.as_bytes()), "count": count }))
        }
        "gantt_export_excel" => {
            let scope: Option<Vec<String>> = opt_arg(&args, "projectScopeIds")?;
            store.refresh_from_disk().map_err(store_err)?;
            let tasks = store.get_scoped_gantt_data(&scope.unwrap_or_default());
            let count = tasks.len();
            let mut suffix_bytes = [0u8; 8];
            { use rand_core::RngCore; rand_core::OsRng.fill_bytes(&mut suffix_bytes); }
            let suffix: String = suffix_bytes.iter().map(|b| format!("{:02x}", b)).collect();
            let tmp = std::env::temp_dir().join(format!(
                "module-web-gantt-{}-{}.xlsx",
                std::process::id(),
                suffix
            ));
            crate::xlsx_gantt::export_gantt_xlsx(&tmp, &tasks).map_err(store_err)?;
            let bytes = std::fs::read(&tmp)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let _ = std::fs::remove_file(&tmp);
            let filename = format!("甘特图-{}.xlsx", Local::now().format("%Y%m%d"));
            Ok(json!({ "success": true, "filename": filename, "base64": B64.encode(&bytes), "count": count }))
        }

        // ==================== Reminder ====================
        "reminder_get_payload" => {
            let opts = args.get("opts").cloned().unwrap_or_else(|| json!({}));
            Ok(reminder_payload(&mut store, opts))
        }
        "reminder_open_panel" => Ok(json!({ "ok": true })),
        "reminder_focus_task" => Ok(json!({ "ok": true })),

        // ==================== Desktop-only surfaces: truthful web answers ====================
        "widget_status" => Ok(json!({ "open": false })),
        "widget_toggle" => Ok(json!({ "open": false })),
        "widget_focus_main" => Ok(json!({ "ok": true })),
        "widget_set_always_on_top" => Ok(json!({ "ok": true })),
        "widget_get_pinned" => to_json(false),
        "hotkey_get" => Ok(json!({ "hotkey": Value::Null })),
        "hotkey_set" => {
            let key: Value = get_arg(&args, "key")?;
            Ok(json!({ "ok": true, "hotkey": key }))
        }
        "window_hide" => Ok(json!({ "ok": true })),
        "app_version" => to_json(env!("CARGO_PKG_VERSION").to_string()),
        "app_update_tray_language" => Ok(Value::Null),
        "app_open_settings" => Ok(json!({ "ok": true })),

        // ==================== AI ====================
        // JSON keys are the camelCase names the frontend sends (Tauri's JS form
        // of the desktop Rust parameters). The store guard is dropped before
        // block_on so it is never held across an await.
        "ai_get_config" => {
            let path = ai_secrets_path(&store);
            drop(store);
            let config = crate::ai::load_ai_config(&path).map_err(store_err)?;
            to_json(config.to_public())
        }
        "ai_save_config" => {
            let path = ai_secrets_path(&store);
            let input: crate::ai::AiConfigInput = get_arg(&args, "input")?;
            drop(store);
            let mut config = crate::ai::load_ai_config(&path).map_err(store_err)?;
            config.apply_input(input);
            crate::ai::save_ai_config(&path, &config).map_err(store_err)?;
            to_json(config.to_public())
        }
        "ai_test_connection" => {
            let path = ai_secrets_path(&store);
            let input: Option<crate::ai::AiConfigInput> = get_arg(&args, "input")?;
            drop(store);
            let mut config = crate::ai::load_ai_config(&path).map_err(store_err)?;
            if let Some(inp) = input {
                config.apply_input(inp);
            }
            let msg = block_on_ai(crate::ai::test_connection(&config)).map_err(store_err)?;
            to_json(msg)
        }
        "ai_list_models" => {
            let path = ai_secrets_path(&store);
            let input: Option<crate::ai::AiConfigInput> = get_arg(&args, "input")?;
            drop(store);
            let mut config = crate::ai::load_ai_config(&path).map_err(store_err)?;
            if let Some(inp) = input {
                config.apply_input(inp);
            }
            let models = block_on_ai(crate::ai::list_models(&config)).map_err(store_err)?;
            to_json(models)
        }
        "ai_generate_weekly_report" => {
            let snap = snapshot_weekly_ai(&mut store, &args)?;
            drop(store);
            run_weekly_ai(snap)
        }
        "ai_breakdown_task" => {
            let snap = snapshot_breakdown_ai(&mut store, &args)?;
            drop(store);
            run_breakdown_ai(snap)
        }
        "ai_notes_to_tasks" => {
            let snap = snapshot_notes_ai(&mut store, &args)?;
            drop(store);
            run_notes_ai(snap)
        }

        // ==================== Unimplemented / Unknown ====================
        other if UNIMPLEMENTED_M1_COMMANDS.contains(&other) => Err((
            StatusCode::NOT_IMPLEMENTED,
            format!("Command '{}' is not implemented in module-web M1", other),
        )),
        other => Err((
            StatusCode::NOT_FOUND,
            format!("Unknown command: {}", other),
        )),
    }
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        axum::http::HeaderName::from_static("x-content-type-options"),
        axum::http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        axum::http::HeaderName::from_static("x-frame-options"),
        axum::http::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        axum::http::HeaderName::from_static("referrer-policy"),
        axum::http::HeaderValue::from_static("same-origin"),
    );
    res
}

/// Cache policy + validator for static frontend assets (perf fix 2026-12-08).
///
/// tower-http's ServeDir emits Last-Modified (so If-Modified-Since already
/// yields 304) but no ETag and no Cache-Control, so browsers re-downloaded
/// ~1MB on every open across the 196ms-RTT link. This middleware adds:
/// - HTML documents and the PWA manifest: `Cache-Control: no-cache` —
///   stored but always revalidated, so a fresh deploy takes effect on the
///   next load (a 304 keeps the revalidation cheap).
/// - Other static assets: `public, max-age=600, must-revalidate` — repeat
///   opens within 10 minutes are served locally with zero requests; after
///   that the validator below revalidates.
/// - A weak ETag synthesized from Last-Modified + Content-Length when the
///   inner service sent none. A matching If-None-Match short-circuits to a
///   bodyless 304 here: the file bytes never cross the link. (The ETag is
///   computed on the post-compression response, i.e. it describes the
///   representation actually sent; CompressionLayer strips Content-Length,
///   in which case the validator rests on Last-Modified alone, which is
///   still exact for these deploy-replaced files.)
/// API / MCP / auth-page routes are left untouched.
async fn static_cache_headers(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let if_none_match = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_owned());
    let res = next.run(req).await;
    if (method != Method::GET && method != Method::HEAD)
        || path.starts_with("/api/")
        || path == "/mcp"
        || path == "/login"
        || path == "/setup"
        || (res.status() != StatusCode::OK && res.status() != StatusCode::NOT_MODIFIED)
    {
        return res;
    }
    let is_document = path == "/"
        || path == "/today"
        || path.ends_with(".html")
        || path.ends_with(".webmanifest");
    let cache_value: &'static str = if is_document {
        "no-cache"
    } else {
        "public, max-age=600, must-revalidate"
    };
    if res.status() == StatusCode::NOT_MODIFIED {
        // ServeDir already decided via If-Modified-Since; just attach policy.
        let mut res = res;
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_value));
        return res;
    }
    let mut res = res;
    let etag: Option<String> = match res.headers().get(header::ETAG) {
        Some(existing) => existing.to_str().ok().map(|s| s.to_owned()),
        None => res
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|lm| {
                use std::hash::{Hash, Hasher};
                let len = res
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let mut h = std::collections::hash_map::DefaultHasher::new();
                lm.hash(&mut h);
                len.hash(&mut h);
                format!("W/\"{:x}\"", h.finish())
            }),
    };
    if let Some(tag) = &etag {
        if let Ok(hv) = HeaderValue::from_str(tag) {
            res.headers_mut().insert(header::ETAG, hv);
        }
        if let Some(inm) = &if_none_match {
            let bare = tag.trim_start_matches("W/").trim_matches('"');
            let matched = inm.split(',').any(|t| {
                let t = t.trim().trim_start_matches("W/").trim_matches('"');
                t == "*" || t == bare
            });
            if matched {
                let mut headers = HeaderMap::new();
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_value));
                if let Ok(hv) = HeaderValue::from_str(tag) {
                    headers.insert(header::ETAG, hv);
                }
                if let Some(lm) = res.headers().get(header::LAST_MODIFIED).cloned() {
                    headers.insert(header::LAST_MODIFIED, lm);
                }
                let mut r304 = Response::new(axum::body::Body::empty());
                *r304.status_mut() = StatusCode::NOT_MODIFIED;
                *r304.headers_mut() = headers;
                return r304;
            }
        }
    }
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_value));
    res
}

/// Change detector for live sync: a hash of the data file's contents.
/// The web bridge polls this and replays EXTERNAL_DATA_CHANGED when
/// another client (MCP agent, second tab) modified the data.
/// PWA manifest, served with its proper content type (ServeDir's MIME
/// guess for .webmanifest is not reliable across versions).
async fn handle_manifest() -> Response {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        include_str!("../frontend/manifest.webmanifest"),
    )
        .into_response()
}

/// Spreadsheet formula-injection guard for CSV exports: a cell whose
/// first non-blank character is one of = + - @ is prefixed with a single
/// quote so Excel/Sheets treat it as text, not a formula.
fn neutralize_csv_formula(s: &str) -> String {
    let t = s.trim_start_matches([' ', '\t', '\r', '\n']);
    if t.starts_with(['=', '+', '-', '@']) {
        format!("'{}", s)
    } else {
        s.to_string()
    }
}

#[derive(Deserialize)]
struct DataVersionQuery {
    #[serde(default, alias = "workspaceId")]
    workspace_id: Option<String>,
}

async fn handle_data_version(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Query(q): Query<DataVersionQuery>,
) -> Response {
    let Some(Extension(user)) = auth_user else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    };
    let ws_id = {
        let meta = st.meta.lock();
        match resolve_workspace_id(&meta.data, &user.user_id, q.workspace_id.as_deref()) {
            Ok((id, _, _)) => id,
            Err(e) => {
                let (status, msg) = e.into_http();
                return (status, Json(json!({ "error": msg }))).into_response();
            }
        }
    };
    // Content hash, not mtime+size: a same-length rewrite inside one
    // mtime tick (or a restore that rewinds mtime) must still register
    // as a change for the sync poll.
    match st.ws_manager.data_version_for(&ws_id) {
        Ok(version) => Json(json!({ "version": version })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

/// Nesting cap for a workspace: Personal / Squad trees may go deep
/// (MAX_TASK_LEVEL_DEEP), Project trees keep the classic five tiers.
/// The mode is read from meta.json on disk (data_dir is three levels up
/// from workspaces/<id>/data.json) so this never takes the meta lock
/// while workspace locks may already be held. Unknown mode -> strict cap.
fn workspace_max_task_level(data_file: &std::path::Path, workspace_id: &str) -> usize {
    use crate::store::{MAX_TASK_LEVEL, MAX_TASK_LEVEL_DEEP};
    let meta_path = data_file
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(|p| p.join("meta.json"));
    let mode = meta_path
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| {
            v.get("workspaces")
                .and_then(|w| w.get(workspace_id))
                .and_then(|ws| ws.get("mode"))
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        });
    match mode.as_deref() {
        Some("personal") | Some("squad") => MAX_TASK_LEVEL_DEEP,
        _ => MAX_TASK_LEVEL,
    }
}

fn get_or_load_store(
    st: &ServerState,
    workspace_id: &str,
) -> Result<WorkspaceStore, (StatusCode, String)> {
    let path = st
        .ws_manager
        .data_path(workspace_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let mut map = lock_recover(&st.ws_stores);
    if let Some(existing) = map.get(workspace_id) {
        return Ok(existing.clone());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut store = DataStore::for_path(path);
    store.max_task_level = workspace_max_task_level(&store.file_path, workspace_id);
    store.load();
    store.pending_external_sync = false;
    let arc = Arc::new(OrderedMutex::new(LockLevel::Workspace, store));
    map.insert(workspace_id.to_string(), arc.clone());
    Ok(arc)
}

/// Stamp multi-user authorship fields the gate checks rely on. Personal
/// workspaces are left byte-identical to v1 behaviour.
fn stamp_authorship(mode: WorkspaceMode, role: Role, user_id: &str, cmd: &str, args: &mut Value) {
    // Collab commands carry the actor at the top level of args and are
    // stamped in every mode (the gate checks ownership from ctx, the
    // store records authorship from args).
    match cmd {
        "messages_post" | "progress_append" | "proposals_create" => {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("authorId".to_string(), json!(user_id));
            }
            return;
        }
        "proposals_confirm"
        | "proposals_reject"
        | "reviews_confirm"
        | "dispatch_create"
        | "dispatch_reschedule_decide" => {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("actorId".to_string(), json!(user_id));
            }
            return;
        }
        "notifications_list" | "notifications_mark_read" => {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("recipientId".to_string(), json!(user_id));
            }
            return;
        }
        "tasks_deliver" | "tasks_confirm_delivery" | "tasks_return_delivery" => {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("actorId".to_string(), json!(user_id));
            }
            return;
        }
        _ => {}
    }
    if mode == WorkspaceMode::Personal {
        return;
    }
    match cmd {
        "tasks_create" => {
            if let Some(task) = args.get_mut("task").and_then(|v| v.as_object_mut()) {
                task.insert("createdBy".to_string(), json!(user_id));
                if role == Role::Member
                    && task
                        .get("assignees")
                        .and_then(|v| v.as_array())
                        .map(|a| a.is_empty())
                        .unwrap_or(true)
                {
                    task.insert("assignees".to_string(), json!([user_id]));
                }
            }
        }
        "tasks_batch_create" => {
            if let Some(items) = args.get_mut("tasks").and_then(|v| v.as_array_mut()) {
                for item in items {
                    if let Some(task) = item.as_object_mut() {
                        task.insert("createdBy".to_string(), json!(user_id));
                        if role == Role::Member
                            && task
                                .get("assignees")
                                .and_then(|v| v.as_array())
                                .map(|a| a.is_empty())
                                .unwrap_or(true)
                        {
                            task.insert("assignees".to_string(), json!([user_id]));
                        }
                    }
                }
            }
        }
        "tasks_update" => {
            if let Some(updates) = args.get_mut("updates").and_then(|v| v.as_object_mut()) {
                updates.insert("updatedBy".to_string(), json!(user_id));
            }
        }
        "notes_create" => {
            if let Some(input) = args.get_mut("input").and_then(|v| v.as_object_mut()) {
                input.insert("authorId".to_string(), json!(user_id));
            }
        }
        _ => {}
    }
}

async fn handle_invoke(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(req): Json<InvokeRequest>,
) -> Response {
    let Some(Extension(user)) = auth_user else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let mut args = if req.args.is_null() { json!({}) } else { req.args };
        let (ws_id, mode, role, ws_meta) = {
            let meta = st.meta.lock();
            let (ws_id, mode, role) =
                resolve_workspace_id(&meta.data, &user.user_id, req.workspace_id.as_deref())
                    .map_err(|e| e.into_http())?;
            let ws_meta = meta.data.workspaces.get(&ws_id).cloned();
            (ws_id, mode, role, ws_meta)
        };
        // Archived workspaces are read-only (lifecycle seal).
        if ws_meta
            .as_ref()
            .map(|w| w.archived_at.is_some())
            .unwrap_or(false)
            && crate::gate::is_write_command(&req.cmd)
        {
            return Err((
                StatusCode::FORBIDDEN,
                "Workspace is archived (read-only)".to_string(),
            ));
        }
        // dispatch_create: the assignee must be a member of this
        // workspace. create_dispatch only validates title/body/
        // deadline/priority, so an empty/unknown/non-member
        // assigneeId used to land an inbox dispatch nobody could
        // ever accept (gate requires assignee == caller), while
        // still notifying that user. Grok debug #2-3. Runs after
        // the archived seal (archived writes stay 403) and before
        // the store lock (meta lock ordering).
        if req.cmd == "dispatch_create" {
            let assignee = args
                .get("assigneeId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let is_member = !assignee.trim().is_empty() && {
                let meta = st.meta.lock();
                meta.data
                    .memberships
                    .iter()
                    .any(|m| m.workspace_id == ws_id && m.user_id == assignee)
            };
            if !is_member {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Dispatch assignee is not a member of this workspace".to_string(),
                ));
            }
        }
        let ws_store = get_or_load_store(&st, &ws_id)?;
        let mut store = ws_store.lock();
        // Refresh before authorizing so ownership/depth checks see the
        // same data the command will act on. Recovery commands must
        // stay reachable when the file is corrupt, mirroring dispatch.
        if !matches!(req.cmd.as_str(), "backups_restore" | "data_import") {
            let _ = store.refresh_from_disk();
        }
        let ctx = InvokeCtx {
            user_id: user.user_id.clone(),
            username: user.username.clone(),
            workspace_id: ws_id.clone(),
            mode,
            role,
            channel: Channel::Web,
            expected_version: None,
        };
        match authorize_invoke(&ctx, &req.cmd, &args, Some(&store.data), ws_meta.as_ref())
            .map_err(|e| e.into_http())?
        {
            GateDecision::Allow => {}
            GateDecision::RequireProposal { action, summary } => {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("Action '{}' requires proposal: {}", action, summary),
                ));
            }
        }
        stamp_authorship(mode, role, &user.user_id, &req.cmd, &mut args);
        // dbg1 #5: a proposal confirm re-checks every selected op
        // against the CONFIRMER's permissions; one out-of-scope op
        // refuses the whole confirm and the proposal stays pending.
        if req.cmd == "proposals_confirm" {
            if let Some(pid) = args.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                if let Some(p) = store.data.proposals.iter().find(|p| p.id == pid) {
                    let selected: Option<Vec<usize>> = args
                        .get("selected")
                        .filter(|v| !v.is_null())
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    authorize_proposal_confirm(
                        &ctx,
                        p,
                        selected.as_deref(),
                        Some(&store.data),
                        ws_meta.as_ref(),
                    )
                    .map_err(|e| e.into_http())?;
                }
            }
        }
        // Two-phase AI commands: authorize here, run the model outside
        // the store lock, then persist the result as a proposal /
        // review draft. The AI never writes business data directly.
        if req.cmd == "ai_propose_tasks" || req.cmd == "reviews_set_draft" {
            let ctx2 = InvokeCtx {
                user_id: user.user_id.clone(),
                username: user.username.clone(),
                workspace_id: ws_id.clone(),
                mode,
                role,
                channel: Channel::Web,
                expected_version: None,
            };
            authorize_invoke(&ctx2, &req.cmd, &args, Some(&store.data), ws_meta.as_ref())
                .map_err(|e| e.into_http())?;
            return run_ai_two_phase(&st, &ws_id, &user, &req.cmd, &args, store);
        }
        if req.cmd == "reviews_list" {
            if let Some(obj) = args.as_object_mut() {
                obj.insert(
                    "__reviewPeriod".to_string(),
                    json!(ws_meta.as_ref().and_then(|w| w.review_period.clone())),
                );
            }
        }
        if req.cmd == "messages_list" {
            if let Some(obj) = args.as_object_mut() {
                obj.insert(
                    "__retentionDays".to_string(),
                    json!(ws_meta.as_ref().and_then(|w| w.message_retention_days)),
                );
            }
        }
        let cmd = req.cmd.clone();
        let args_for_hooks = args.clone();
        let result = dispatch_invoke(store, &req.cmd, args);
        if let Ok(val) = &result {
            // Post-hooks run after the workspace store guard is dropped:
            // cross-workspace dispatch sync + inbox notifications.
            post_invoke_hooks(&st, &user, &ws_id, &cmd, &args_for_hooks, val);
        }
        result
    })
    .await;

    match result {
        Ok(Ok(val)) => (StatusCode::OK, Json(val)).into_response(),
        Ok(Err((status, msg))) => (status, Json(json!({ "error": msg }))).into_response(),
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Internal task error: {}", join_err) })),
        )
            .into_response(),
    }
}

#[tokio::main]
async fn main() {
    let data_dir = std::env::var("MODULE_WEB_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "./data".to_string());
    let data_dir_path = PathBuf::from(&data_dir);
    std::fs::create_dir_all(&data_dir_path)
        .unwrap_or_else(|e| panic!("module-web: cannot create data dir {}: {}", data_dir, e));

    let frontend_dir = std::env::var("MODULE_WEB_FRONTEND_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "./frontend".to_string());

    let bind_addr = std::env::var("MODULE_WEB_BIND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:8077".to_string());

    // Single-instance lock, then lossless v1 -> v2 migration (account,
    // sessions, MCP token, AI secrets and task data preserved; a
    // pre-migration backup is kept under backups/).
    let _instance_lock = InstanceLock::acquire(&data_dir_path)
        .unwrap_or_else(|e| panic!("module-web: failed to acquire instance lock: {}", e));
    match migrate_v1_to_v2(&data_dir_path) {
        Ok(rep) if rep.migrated => {
            println!(
                "module-web: migrated v1 data to v2 (workspace: {:?}, backup: {:?})",
                rep.workspace_id, rep.backup_dir
            );
        }
        Ok(_) => {}
        Err(e) => panic!("module-web: v1->v2 migration failed: {}", e),
    }

    // Auth: multi-user meta store (users/sessions/workspaces/invites/
    // MCP tokens) in meta.json. First-run setup happens in the browser
    // (/setup), or via MODULE_WEB_ADMIN_USER/PASSWORD env.
    let meta_path = data_dir_path.join("meta.json");
    let mut meta_store = MetaStore::load(&meta_path);
    if !meta_store.is_setup() {
        if let Ok(pw) = std::env::var("MODULE_WEB_ADMIN_PASSWORD") {
            if !pw.is_empty() {
                if pw != pw.trim() {
                    panic!("module-web: MODULE_WEB_ADMIN_PASSWORD must not have leading or trailing whitespace (it is stored and compared exactly)");
                }
                if pw.chars().count() < 8 {
                    panic!("module-web: MODULE_WEB_ADMIN_PASSWORD must be at least 8 characters");
                }
                let user = std::env::var("MODULE_WEB_ADMIN_USER")
                    .map(|u| u.trim().to_string())
                    .unwrap_or_else(|_| "admin".to_string());
                if user.is_empty() {
                    eprintln!("module-web: WARNING MODULE_WEB_ADMIN_USER is empty after trimming; env account not created");
                } else {
                    match meta_store.create_initial_owner(&user, &pw) {
                        Ok(_) => match meta_store.save() {
                            Ok(()) => {
                                println!("module-web: admin account '{}' created from env", user)
                            }
                            // Fail fast (dbg8 #2): a saved-in-memory-only
                            // admin would vanish on restart and silently
                            // reopen /setup. Same posture as the other
                            // startup failures in this function.
                            Err(e) => panic!(
                                "module-web: failed to persist env admin account: {}",
                                e
                            ),
                        },
                        Err(e) => eprintln!(
                            "module-web: WARNING failed to create env admin account: {}",
                            e
                        ),
                    }
                }
            }
        }
    }
    // MCP bearer token: env override, else a generated token persisted
    // in the data dir (mode 0600). Agents use it via Authorization: Bearer.
    let mcp_token = match std::env::var("MODULE_WEB_MCP_TOKEN") {
        Ok(t) if !t.trim().is_empty() => {
            let t = t.trim().to_string();
            if t.chars().count() < 12 {
                panic!("module-web: MODULE_WEB_MCP_TOKEN must be at least 12 characters (it guards the whole MCP surface and has no failure lockout)");
            }
            t
        }
        _ => {
            let token_path = data_dir_path.join("mcp-token.txt");
            match std::fs::read_to_string(&token_path) {
                Ok(raw) if !raw.trim().is_empty() => {
                    // A token file left over from an older version may be
                    // world-readable; tighten it before use.
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Err(e) = std::fs::set_permissions(
                            &token_path,
                            std::fs::Permissions::from_mode(0o600),
                        ) {
                            eprintln!(
                                "module-web: WARNING could not restrict existing MCP token file permissions: {}",
                                e
                            );
                        }
                    }
                    raw.trim().to_string()
                }
                _ => {
                    use rand_core::RngCore;
                    let mut bytes = [0u8; 32];
                    rand_core::OsRng.fill_bytes(&mut bytes);
                    let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
                    let write_res = atomic_write_file(&token_path, token.as_bytes(), true);
                    match write_res {
                        Ok(()) => {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                if let Err(e) = std::fs::set_permissions(
                                    &token_path,
                                    std::fs::Permissions::from_mode(0o600),
                                ) {
                                    eprintln!(
                                        "module-web: WARNING could not restrict MCP token file permissions: {}",
                                        e
                                    );
                                }
                            }
                        }
                        Err(e) => eprintln!(
                            "module-web: WARNING could not persist MCP token to {}: {} (a new token will be generated on restart)",
                            token_path.display(),
                            e
                        ),
                    }
                    println!("module-web: MCP token generated at {}", token_path.display());
                    token
                }
            }
        }
    };

    // Bind the static MCP token to the owner's Personal workspace in
    // meta (hashed). Before first setup there is no user yet; setup
    // binds it then (see handle_setup).
    if meta_store.is_setup() {
        if let Some(owner_id) = personal_owner_id(&meta_store) {
            match meta_store.ensure_env_mcp_token(&mcp_token, &owner_id) {
                Ok(true) => {
                    if let Err(e) = meta_store.save() {
                        eprintln!(
                            "module-web: WARNING failed to persist MCP token binding: {}",
                            e
                        );
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("module-web: WARNING ensure_env_mcp_token failed: {}", e)
                }
            }
        }
    }

    // First-run setup code: while no account exists, POST /api/setup
    // requires this one-time code (env-pinned via MODULE_WEB_SETUP_CODE,
    // else generated and printed here — visible only in the service log).
    let setup_code: Option<String> = if meta_store.is_setup() {
        None
    } else {
        let code = match std::env::var("MODULE_WEB_SETUP_CODE") {
            Ok(c) if !c.trim().is_empty() => {
                let c = c.trim().to_string();
                if c.chars().count() < 12 {
                    panic!("module-web: MODULE_WEB_SETUP_CODE must be at least 12 characters");
                }
                c
            }
            _ => {
                use rand_core::RngCore;
                let mut bytes = [0u8; 16];
                rand_core::OsRng.fill_bytes(&mut bytes);
                bytes.iter().map(|b| format!("{:02x}", b)).collect()
            }
        };
        println!(
            "module-web: SETUP CODE for first-run account creation: {}",
            code
        );
        Some(code)
    };

    let server_state = ServerState {
        meta: Arc::new(OrderedMutex::new(LockLevel::Meta, meta_store)),
        ws_manager: Arc::new(WorkspaceManager::new(data_dir_path.join("workspaces"))),
        ws_stores: Arc::new(Mutex::new(HashMap::new())),
        login_fails: Arc::new(Mutex::new(HashMap::new())),
        setup_code,
        env_mcp_token: Some(mcp_token),
    };

    let static_service = ServeDir::new(&frontend_dir).append_index_html_on_directories(true);

    let app = Router::new()
        .route(
            "/today",
            get_service(ServeFile::new(PathBuf::from(&frontend_dir).join("today.html"))),
        )
        .route("/manifest.webmanifest", get(handle_manifest))
        .route("/api/invoke", post(handle_invoke))
        .route("/api/data_version", get(handle_data_version))
        .route("/mcp", post(handle_mcp))
        .route("/api/login", post(handle_login).layer(DefaultBodyLimit::max(16 * 1024)))
        .route("/api/setup", post(handle_setup).layer(DefaultBodyLimit::max(16 * 1024)))
        .route("/api/logout", post(handle_logout))
        .route("/api/auth_status", get(handle_auth_status))
        .route("/api/workspaces", get(handle_workspaces_list).post(handle_workspaces_create))
        .route("/api/workspaces/invite", post(handle_workspaces_invite))
        .route("/api/workspaces/accept_invite", post(handle_workspaces_accept_invite))
        .route("/api/workspaces/remove_member", post(handle_workspaces_remove_member))
        .route("/api/workspaces/mcp_token", post(handle_workspaces_mcp_token))
        .route("/api/register", post(handle_register).layer(DefaultBodyLimit::max(16 * 1024)))
        .route("/api/register_invite", post(handle_register_invite).layer(DefaultBodyLimit::max(16 * 1024)))
        .route("/api/workspaces/settings", post(handle_workspaces_settings))
        .route("/api/workspaces/archive", post(handle_workspaces_archive))
        .route("/api/workspaces/unarchive", post(handle_workspaces_unarchive))
        .route("/api/workspaces/delete", post(handle_workspaces_delete))
        .route("/api/workspaces/restore", post(handle_workspaces_restore))
        .route("/api/workspaces/export", get(handle_workspaces_export))
        .route("/api/inbox", get(handle_inbox_list))
        .route("/api/inbox/read", post(handle_inbox_read))
        .route("/api/my_tasks", get(handle_my_tasks))
        .route("/api/member_work_view", get(handle_member_work_view))
        .route("/login", get(serve_auth_page))
        .route("/setup", get(serve_auth_page))
        .fallback_service(static_service)
        .with_state(server_state.clone())
        .layer(middleware::from_fn_with_state(server_state, auth_guard))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(middleware::from_fn(security_headers))
        // Perf fix 2026-12-08: gzip for text responses (JS/CSS/HTML/JSON,
        // incl. /api/invoke). CompressionLayer only encodes when the client
        // advertised gzip in Accept-Encoding, and DefaultPredicate already
        // excludes SSE (text/event-stream), images and <32B bodies; the
        // extra status guard keeps 204/304 bodyless responses untouched.
        // /mcp is plain request/response JSON — no streaming — so negotiated
        // gzip is safe there too (clients that don't offer gzip get identity).
        .layer(CompressionLayer::new().compress_when(
            DefaultPredicate::default().and(
                |status: StatusCode,
                 _version: Version,
                 _headers: &HeaderMap,
                 _extensions: &Extensions| {
                    status != StatusCode::NOT_MODIFIED && status != StatusCode::NO_CONTENT
                },
            ),
        ))
        // Outermost: static-asset Cache-Control/ETag (see fn docs). Runs
        // after compression on the way out, so its 304s are never re-encoded.
        .layer(middleware::from_fn(static_cache_headers));

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| panic!("Failed to bind {}: {}", bind_addr, e));

    println!(
        "module-web-server listening on http://{} (data_dir: {}, frontend: {})",
        bind_addr,
        data_dir_path.display(),
        frontend_dir
    );

    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .expect("server error");
}

const REMINDER_OVERDUE_LIST_CAP: usize = 50;

fn format_parent_chain(task: &Task, task_map: &std::collections::HashMap<&str, &Task>) -> String {
    let mut names: std::collections::VecDeque<&str> = std::collections::VecDeque::new();
    let mut cur = task;
    let mut guard: std::collections::HashSet<&str> = std::collections::HashSet::new();
    while let Some(ref pid) = cur.parent_id {
        if !guard.insert(cur.id.as_str()) {
            break;
        }
        let Some(&parent) = task_map.get(pid.as_str()) else {
            break;
        };
        names.push_front(parent.content.as_str());
        cur = parent;
    }
    names.push_back(task.content.as_str());
    match names.len() {
        0 => String::new(),
        1 => names[0].to_string(),
        2 => format!("{} › {}", names[0], names[1]),
        n => format!("{} › … › {}", names[0], names[n - 1]),
    }
}

fn reminder_rows(list: &[&Task], task_map: &std::collections::HashMap<&str, &Task>) -> Vec<Value> {
    list.iter()
        .map(|t| {
            json!({
                "id": t.id,
                "content": t.content,
                "deadline": t.deadline.as_deref().unwrap_or(""),
                "chain": format_parent_chain(t, task_map),
            })
        })
        .collect()
}

/// Parse a stored deadline as a date (dbg9 #4): deadlines are
/// compared as parsed DATES, not raw strings — a value stored as
/// "2026-12-02T09:00" or with stray whitespace must still compare by
/// its date, and an unparseable deadline behaves like no deadline
/// instead of comparing as overdue ("" < any date as a string).
fn parse_deadline(dl: &str) -> Option<chrono::NaiveDate> {
    let d = dl.trim();
    let prefix: String = d.chars().take(10).collect();
    chrono::NaiveDate::parse_from_str(&prefix, "%Y-%m-%d").ok()
}

fn reminder_payload(store: &mut DataStore, opts: Value) -> Value {
    if let Err(e) = store.refresh_from_disk() {
        eprintln!("module-web: WARNING reminder refresh_from_disk failed: {e}");
    }
    let all_tasks = store.get_all_tasks();
    let cfg = store.get_config();

    let mode = match opts.get("mode").and_then(|v| v.as_str()) {
        Some("near") => "near",
        Some("overdue") => "overdue",
        _ => "full",
    };
    let use_scope = opts.get("useScope").and_then(|v| v.as_bool()).unwrap_or(false);
    let overdue_cap = opts
        .get("overdueCap")
        .and_then(|v| v.as_u64())
        .map(|n| n.min(1000) as usize)
        .unwrap_or(REMINDER_OVERDUE_LIST_CAP);
    let empty_cheer = opts
        .get("emptyCheer")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| mode == "full");

    let tasks: Vec<Task> = if use_scope {
        let scope_ids: Vec<String> = cfg
            .project_scope_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if scope_ids.is_empty() {
            all_tasks
        } else {
            let mut children: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
            for t in &all_tasks {
                if let Some(ref pid) = t.parent_id {
                    children.entry(pid.clone()).or_default().push(t.id.clone());
                }
            }
            let mut visible: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut stack: Vec<String> = scope_ids;
            while let Some(id) = stack.pop() {
                if !visible.insert(id.clone()) {
                    continue;
                }
                if let Some(kids) = children.get(&id) {
                    for kid in kids {
                        stack.push(kid.clone());
                    }
                }
            }
            all_tasks
                .into_iter()
                .filter(|t| visible.contains(&t.id))
                .collect()
        }
    } else {
        all_tasks
    };

    let task_map: std::collections::HashMap<&str, &Task> =
        tasks.iter().map(|t| (t.id.as_str(), t)).collect();

    let today_dt = Local::now().date_naive();
    let tomorrow_dt = today_dt + chrono::Duration::days(1);
    let today_str = today_dt.format("%Y-%m-%d").to_string();
    let tomorrow_str = tomorrow_dt.format("%Y-%m-%d").to_string();

    let mut bucket_today: Vec<&Task> = Vec::new();
    let mut bucket_tomorrow: Vec<&Task> = Vec::new();

    // Deadlines are compared as parsed DATES, not raw strings: a
    // deadline stored as "2026-12-02T09:00" or with stray whitespace
    // must still land in today's bucket, and an unparseable deadline
    // behaves like no deadline instead of comparing as overdue.
    let mut overdue_dated: Vec<(chrono::NaiveDate, &Task)> = Vec::new();
    for t in &tasks {
        if t.completed {
            continue;
        }
        let Some(ref dl) = t.deadline else {
            continue;
        };
        let Some(d) = parse_deadline(dl) else {
            continue;
        };
        if d == today_dt {
            bucket_today.push(t);
        } else if d == tomorrow_dt {
            bucket_tomorrow.push(t);
        } else if d < today_dt {
            overdue_dated.push((d, t));
        }
    }
    overdue_dated.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            a.1.deadline
                .as_deref()
                .unwrap_or("")
                .cmp(b.1.deadline.as_deref().unwrap_or(""))
        })
    });
    let bucket_overdue: Vec<&Task> = overdue_dated.into_iter().map(|(_, t)| t).collect();
    let by_order = |a: &&Task, b: &&Task| {
        let oa = a.order.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ob = b.order.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
        oa.total_cmp(&ob)
    };
    bucket_today.sort_by(by_order);
    bucket_tomorrow.sort_by(by_order);

    let overdue_total = bucket_overdue.len();
    let overdue_shown_len = overdue_total.min(overdue_cap);
    let overdue_shown = &bucket_overdue[..overdue_shown_len];
    let overdue_more = overdue_total.saturating_sub(overdue_shown_len);

    let mut sections: Vec<Value> = Vec::new();
    if mode == "full" || mode == "near" {
        sections.push(json!({
            "key": "today",
            "title": "今天到期",
            "rows": reminder_rows(&bucket_today, &task_map),
        }));
        sections.push(json!({
            "key": "tomorrow",
            "title": "明天到期",
            "rows": reminder_rows(&bucket_tomorrow, &task_map),
        }));
    }
    if mode == "full" || mode == "overdue" {
        sections.push(json!({
            "key": "overdue",
            "title": "已逾期",
            "rows": reminder_rows(overdue_shown, &task_map),
            "more": overdue_more,
        }));
    }

    let total_near = bucket_today.len() + bucket_tomorrow.len();
    let total_all = total_near + overdue_total;
    let total_visible: usize = sections
        .iter()
        .filter_map(|s| s.get("rows").and_then(|r| r.as_array()).map(|a| a.len()))
        .sum();
    let headline_count = match mode {
        "near" => total_near,
        "overdue" => overdue_total,
        _ => total_all,
    };

    let is_en = resolve_tray_language(&cfg.language).starts_with("en");
    // The cheer claims everything is done; that is only true when no
    // incomplete task exists at all — undated or future tasks left in
    // the list must not be celebrated away.
    let any_incomplete = tasks.iter().any(|t| !t.completed);
    let cheer_ok = empty_cheer && !any_incomplete;
    // Near mode renders no overdue section, so a truncated overdue
    // list must not suppress its empty message.
    let nothing_shown = total_visible == 0 && (mode == "near" || overdue_more == 0);
    let empty_message: Option<&str> = if nothing_shown {
        if mode == "full" && cheer_ok {
            Some(if is_en { "All tasks are completed, time to wrap up!" } else { "所有任务都已完成，快下班吧！" })
        } else if mode == "near" {
            Some(if is_en { "No tasks due in the next two days" } else { "近两日没有到期任务" })
        } else if mode == "overdue" {
            Some(if is_en { "No overdue tasks" } else { "没有延期任务" })
        } else {
            Some(if is_en { "No tasks need attention" } else { "没有需要关注的任务" })
        }
    } else {
        None
    };

    json!({
        "mode": mode,
        "todayStr": today_str,
        "tomorrowStr": tomorrow_str,
        "sections": sections,
        "counts": {
            "today": bucket_today.len(),
            "tomorrow": bucket_tomorrow.len(),
            "overdue": overdue_total,
            "near": total_near,
            "all": headline_count,
        },
        "emptyMessage": empty_message,
        "emptyCheer": cheer_ok && mode == "full" && total_all == 0,
    })
}

// ==================== AI command helpers ====================

fn block_on_ai<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    // dispatch_invoke runs on spawn_blocking, outside the server runtime.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to start AI runtime: {e}"))?;
    rt.block_on(fut)
}

fn ai_secrets_path(store: &DataStore) -> PathBuf {
    // Next to this server's data file, not DataStore::resolve_data_path()
    // (that is the desktop OS data dir / MODULE_DATA_PATH).
    crate::ai::secrets_path_for_data_path(&store.file_path)
}

/// Ported from the desktop tray helper. "auto" and unknown tags follow
/// LC_ALL / LC_MESSAGES / LANG, then the Windows UI language, else zh-CN.
fn resolve_tray_language(lang: &str) -> &'static str {
    let trimmed = lang.trim();
    if trimmed == "en-US" || trimmed.starts_with("en") {
        return "en-US";
    }
    if trimmed == "zh-CN" || trimmed.starts_with("zh") {
        return "zh-CN";
    }

    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let lower = val.to_lowercase();
            if lower.starts_with("zh") {
                return "zh-CN";
            }
            if lower.starts_with("en") {
                return "en-US";
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        let primary = lang_id & 0x03ff;
        if primary == 0x09 {
            return "en-US";
        }
        if primary == 0x04 {
            return "zh-CN";
        }
    }

    "zh-CN"
}

fn ai_language<'a>(requested: &'a Option<String>, config_lang: &'a str) -> &'a str {
    requested
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(config_lang)
}

struct WeeklyAiSnap {
    config_lang: String,
    resolved_text: String,
    language: Option<String>,
    secrets_path: PathBuf,
}

fn snapshot_weekly_ai(
    store: &mut DataStore,
    args: &Value,
) -> Result<WeeklyAiSnap, (StatusCode, String)> {
    store.refresh_from_disk().map_err(store_err)?;
    let config_lang = store.get_config().language;
    let week_id: Option<String> = get_arg(args, "weekId")?;
    let report_text: Option<String> = get_arg(args, "reportText")?;
    let language: Option<String> = get_arg(args, "language")?;
    let resolved_text = if let Some(t) = report_text.filter(|s| !s.trim().is_empty()) {
        t
    } else if let Some(wid) = week_id.filter(|s| !s.trim().is_empty()) {
        let rep = store.get_report(&wid).ok_or_else(|| {
            store_err(format!("Weekly report '{}' not found", wid))
        })?;
        let mut lines = vec![
            format!(
                "Week: {} ({} ~ {})",
                rep.week_id, rep.start_date, rep.end_date
            ),
            format!("Completed tasks: {}", rep.count),
        ];
        for e in &rep.entries {
            let parent = e
                .parent_content
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|p| format!("[{}] ", p))
                .unwrap_or_default();
            lines.push(format!("- {}{} ({})", parent, e.content, e.completed_at));
        }
        if let Some(notes) = rep.notes.as_deref().filter(|s| !s.trim().is_empty()) {
            lines.push(format!("Notes:\n{}", notes.trim()));
        }
        lines.join("\n")
    } else {
        return Err(store_err(
            "weekId or reportText is required".to_string(),
        ));
    };
    Ok(WeeklyAiSnap {
        config_lang,
        resolved_text,
        language,
        secrets_path: ai_secrets_path(store),
    })
}

fn run_weekly_ai(snap: WeeklyAiSnap) -> Result<Value, (StatusCode, String)> {
    let lang = resolve_tray_language(ai_language(&snap.language, &snap.config_lang));
    let ai_config = crate::ai::load_ai_config(&snap.secrets_path).map_err(store_err)?;
    let text = block_on_ai(crate::ai::generate_weekly_report(
        &ai_config,
        &snap.resolved_text,
        lang,
    ))
    .map_err(store_err)?;
    to_json(text)
}

struct BreakdownAiSnap {
    config_lang: String,
    content: String,
    notes: Option<String>,
    instruction: Option<String>,
    max_subtasks_depth: usize,
    max_tasks: usize,
    language: Option<String>,
    secrets_path: PathBuf,
}

fn snapshot_breakdown_ai(
    store: &mut DataStore,
    args: &Value,
) -> Result<BreakdownAiSnap, (StatusCode, String)> {
    store.refresh_from_disk().map_err(store_err)?;
    let config_lang = store.get_config().language;
    let task_id: Option<String> = get_arg(args, "taskId")?;
    let task_content: Option<String> = get_arg(args, "taskContent")?;
    let task_notes: Option<String> = get_arg(args, "taskNotes")?;
    let instruction: Option<String> = get_arg(args, "instruction")?;
    let max_subtasks_depth: Option<usize> = get_arg(args, "maxSubtasksDepth")?;
    let max_tasks: Option<usize> = get_arg(args, "maxTasks")?;
    let language: Option<String> = get_arg(args, "language")?;
    let found_task = task_id.as_deref().and_then(|id| {
        store
            .get_all_tasks()
            .into_iter()
            .find(|t| t.id == id)
    });
    let content = task_content
        .filter(|s| !s.trim().is_empty())
        .or_else(|| found_task.as_ref().map(|t| t.content.clone()))
        .ok_or_else(|| store_err("Task content is required".to_string()))?;
    let notes = task_notes.or_else(|| found_task.and_then(|t| t.notes));
    Ok(BreakdownAiSnap {
        config_lang,
        content,
        notes,
        instruction,
        max_subtasks_depth: max_subtasks_depth.unwrap_or(2),
        max_tasks: max_tasks.unwrap_or(5),
        language,
        secrets_path: ai_secrets_path(store),
    })
}

fn run_breakdown_ai(snap: BreakdownAiSnap) -> Result<Value, (StatusCode, String)> {
    let lang = resolve_tray_language(ai_language(&snap.language, &snap.config_lang));
    let ai_config = crate::ai::load_ai_config(&snap.secrets_path).map_err(store_err)?;
    let result = block_on_ai(crate::ai::breakdown_task(
        &ai_config,
        &snap.content,
        snap.notes.as_deref(),
        snap.instruction.as_deref(),
        snap.max_subtasks_depth,
        snap.max_tasks,
        lang,
    ))
    .map_err(store_err)?;
    to_json(result)
}

struct NotesAiSnap {
    config_lang: String,
    content: String,
    language: Option<String>,
    secrets_path: PathBuf,
}

fn snapshot_notes_ai(
    store: &mut DataStore,
    args: &Value,
) -> Result<NotesAiSnap, (StatusCode, String)> {
    store.refresh_from_disk().map_err(store_err)?;
    let config_lang = store.get_config().language;
    let note_id: Option<String> = get_arg(args, "noteId")?;
    let note_content: Option<String> = get_arg(args, "noteContent")?;
    let language: Option<String> = get_arg(args, "language")?;
    let content = if let Some(c) = note_content.filter(|s| !s.trim().is_empty()) {
        c
    } else if let Some(nid) = note_id.filter(|s| !s.trim().is_empty()) {
        let note = store
            .get_notes()
            .into_iter()
            .find(|n| n.id == nid)
            .ok_or_else(|| store_err(format!("Note '{}' not found", nid)))?;
        if note.content.trim().is_empty() {
            return Err(store_err("Note content is empty".to_string()));
        }
        note.content
    } else {
        return Err(store_err(
            "noteId or noteContent is required".to_string(),
        ));
    };
    Ok(NotesAiSnap {
        config_lang,
        content,
        language,
        secrets_path: ai_secrets_path(store),
    })
}

fn run_notes_ai(snap: NotesAiSnap) -> Result<Value, (StatusCode, String)> {
    let lang = resolve_tray_language(ai_language(&snap.language, &snap.config_lang));
    let ai_config = crate::ai::load_ai_config(&snap.secrets_path).map_err(store_err)?;
    let items =
        block_on_ai(crate::ai::notes_to_tasks(&ai_config, &snap.content, lang)).map_err(store_err)?;
    to_json(items)
}


// ==================== Wave-2 helpers: AI two-phase, notifications, dispatch sync ====================

/// Personal workspace id for a user (their private inbox store).
fn personal_workspace_id(meta: &MetaStore, user_id: &str) -> Option<String> {
    meta.data
        .memberships
        .iter()
        .find(|m| {
            m.user_id == user_id
                && meta
                    .data
                    .workspaces
                    .get(&m.workspace_id)
                    .map(|w| w.mode == WorkspaceMode::Personal)
                    .unwrap_or(false)
        })
        .map(|m| m.workspace_id.clone())
}

/// Push a notification into a user's personal-workspace inbox.
/// Best-effort: notification failures never fail the source action.
fn notify_user(st: &ServerState, recipient_id: &str, kind: &str, payload: Value) {
    if recipient_id.is_empty() {
        return;
    }
    let personal_id = {
        let meta = st.meta.lock();
        personal_workspace_id(&meta, recipient_id)
    };
    let Some(ws_id) = personal_id else { return };
    let Ok(store_arc) = get_or_load_store(st, &ws_id) else {
        return;
    };
    let mut store = store_arc.lock();
    let _ = store.refresh_from_disk();
    let _ = store.push_notification(recipient_id, kind, payload);
}

/// Two-phase AI commands (ai_propose_tasks / reviews_set_draft):
/// snapshot under lock -> model call outside the lock -> persist a
/// proposal / draft under lock. AI output is never applied directly.

/// Phase-2 recheck for run_ai_two_phase (dbg9 #1): the model call
/// runs outside the lock, so by the time we write again the workspace
/// may have been archived/deleted or the caller may have lost
/// membership. Re-verify before persisting a proposal or a draft.
/// (Proposal confirmation re-checks the archive seal via
/// authorize_invoke, and set_review_ai_draft refuses confirmed
/// reviews; this keeps stale writes out of the store file itself.)
fn recheck_ai_write(
    st: &ServerState,
    ws_id: &str,
    user: &AuthUser,
) -> Result<(), (StatusCode, String)> {
    let meta = st.meta.lock();
    let ws = meta
        .data
        .workspaces
        .get(ws_id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Workspace not found".to_string()))?;
    if ws.archived_at.is_some() || ws.deleted_at.is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "Workspace is archived (read-only)".to_string(),
        ));
    }
    if !meta
        .data
        .memberships
        .iter()
        .any(|m| m.workspace_id == ws_id && m.user_id == user.user_id)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Not a member of this workspace".to_string(),
        ));
    }
    Ok(())
}

fn run_ai_two_phase(
    st: &ServerState,
    ws_id: &str,
    user: &AuthUser,
    cmd: &str,
    args: &Value,
    mut store: OrderedGuard<'_, DataStore>,
) -> Result<Value, (StatusCode, String)> {
    if cmd == "ai_propose_tasks" {
        let text: String = get_arg(args, "text")?;
        if text.trim().is_empty() || text.chars().count() > 8000 {
            return Err(store_err(
                "text must be 1-8000 characters".to_string(),
            ));
        }
        let parent_id: Option<String> = opt_arg(args, "parentId")?;
        let snap = NotesAiSnap {
            config_lang: store.get_config().language,
            content: text.clone(),
            language: None,
            secrets_path: ai_secrets_path(&store),
        };
        drop(store);
        let lang = resolve_tray_language(ai_language(&snap.language, &snap.config_lang));
        let config = crate::ai::load_ai_config(&snap.secrets_path).map_err(store_err)?;
        let items = block_on_ai(crate::ai::notes_to_tasks(&config, &snap.content, lang))
            .map_err(store_err)?;
        if items.is_empty() {
            return Err(store_err(
                "AI produced no task drafts".to_string(),
            ));
        }
        // Flatten the generated tree: children become their own drafts
        // (a proposal applies ops independently, so generated parent
        // ids cannot be referenced before landing).
        fn flatten(
            items: &[crate::ai::GeneratedTaskItem],
            out: &mut Vec<crate::ai::GeneratedTaskItem>,
        ) {
            for it in items {
                out.push(crate::ai::GeneratedTaskItem {
                    content: it.content.clone(),
                    priority: it.priority.clone(),
                    start_date: it.start_date.clone(),
                    deadline: it.deadline.clone(),
                    children: vec![],
                });
                flatten(&it.children, out);
            }
        }
        let mut flat = Vec::new();
        flatten(&items, &mut flat);
        let mut ops = Vec::new();
        for item in &flat {
            let content = item.content.trim().to_string();
            if content.is_empty() {
                continue;
            }
            let mut task = json!({ "content": content });
            if let Some(pid) = parent_id.as_ref() {
                task["parentId"] = json!(pid);
            }
            if let Some(d) = item.deadline.as_ref() {
                task["deadline"] = json!(d);
            }
            if let Some(sd) = item.start_date.as_ref() {
                task["startDate"] = json!(sd);
            }
            if let Some(pr) = item.priority.as_ref() {
                task["priority"] = json!(pr);
            }
            task["assignees"] = json!([user.user_id]);
            task["createdBy"] = json!(user.user_id);
            ops.push(json!({ "cmd": "tasks_create", "args": { "task": task } }));
        }
        if ops.is_empty() {
            return Err(store_err(
                "AI produced no usable task drafts".to_string(),
            ));
        }
        let store_arc = get_or_load_store(st, ws_id)?;
        // dbg9 #1 (lock-order fix): recheck BEFORE re-locking the store —
        // recheck_ai_write takes the Meta lock (level 1) and the store
        // guard is level 2; locking Meta while holding the store panics
        // the OrderedMutex. The recheck still runs after the model call
        // and before any phase-2 write.
        recheck_ai_write(st, ws_id, user)?;
        let mut store = store_arc.lock();
        let _ = store.refresh_from_disk();
        let proposal = store
            .create_proposal(
                "nl_tasks",
                &user.user_id,
                "web",
                &format!("自然语言建任务：{}", text.chars().take(40).collect::<String>()),
                ops,
            )
            .map_err(store_err)?;
        return to_json(proposal);
    }

    // reviews_set_draft {id}
    let review_id: String = get_arg(args, "id")?;
    let review = store
        .data
        .reviews
        .iter()
        .find(|r| r.id == review_id)
        .cloned()
        .ok_or_else(|| store_err("Review not found".to_string()))?;
    if review.confirmed_by.is_some() {
        return Err(store_err("Review is already published".to_string()));
    }
    let ledger_text = serde_json::to_string_pretty(&review.ledger)
        .map_err(|e| store_err(e.to_string()))?;
    let snap = WeeklyAiSnap {
        config_lang: store.get_config().language,
        resolved_text: format!(
            "项目复盘（{} {}，{} ~ {}）。请综合任务完成情况、待确认交付、逾期、进度备注与留言，归纳进展、卡点、风险与待决策事项：\n{}",
            review.period_kind,
            review.period_id,
            review.ledger.get("start").and_then(|v| v.as_str()).unwrap_or(""),
            review.ledger.get("end").and_then(|v| v.as_str()).unwrap_or(""),
            ledger_text
        ),
        language: None,
        secrets_path: ai_secrets_path(&store),
    };
    drop(store);
    let draft = run_weekly_ai(snap)?;
    let store_arc = get_or_load_store(st, ws_id)?;
    // dbg9 #1 (lock-order fix): see ai_propose_tasks above — recheck
    // before re-locking the store (Meta level 1 < store level 2).
    recheck_ai_write(st, ws_id, user)?;
    let mut store = store_arc.lock();
    let _ = store.refresh_from_disk();
    // Defense in depth: set_review_ai_draft refuses confirmed reviews
    // in its own transaction, but refuse here too so a stale draft
    // never reaches the store at all.
    if store
        .data
        .reviews
        .iter()
        .find(|r| r.id == review_id)
        .map(|r| r.confirmed_by.is_some())
        .unwrap_or(true)
    {
        return Err(store_err("Review is already published".to_string()));
    }
    let text = draft.as_str().unwrap_or_default().to_string();
    let updated = store
        .set_review_ai_draft(&review_id, &text)
        .map_err(store_err)?;
    to_json(updated)
}

/// Resolve a suggested ancestor path (titles, root-first) inside a
/// task list; returns the deepest matching task id.
fn resolve_suggested_parent(tasks: &[Task], path: &[String]) -> Option<String> {
    let mut current_parent: Option<String> = None;
    for title in path {
        let found = tasks
            .iter()
            .find(|t| {
                t.parent_id.as_deref() == current_parent.as_deref()
                    && t.content.trim() == title.trim()
            })
            .or_else(|| {
                tasks
                    .iter()
                    .find(|t| t.content.trim() == title.trim())
            })?;
        current_parent = Some(found.id.clone());
    }
    current_parent
}

/// True when `body` mentions `@username` as a whole token (dbg9 #5):
/// the mention must be followed by end-of-string or a character that
/// cannot continue a username, so `@alice` never notifies user `al`.
/// (Usernames have no charset validation, so the boundary is the
/// conservative alphanumeric / `_` / `-` / `.` set.)
fn mentions_user(body: &str, username: &str) -> bool {
    if username.is_empty() {
        return false;
    }
    let needle = format!("@{}", username);
    let mut rest = body;
    while let Some(pos) = rest.find(needle.as_str()) {
        let after = &rest[pos + needle.len()..];
        match after.chars().next() {
            None => return true,
            Some(c) if !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.') => {
                return true;
            }
            Some(_) => {}
        }
        rest = after;
    }
    false
}

/// After a successful invoke: mirror dispatch state into the member's
/// personal workspace and emit inbox notifications. Best-effort.
fn post_invoke_hooks(
    st: &ServerState,
    user: &AuthUser,
    ws_id: &str,
    cmd: &str,
    args: &Value,
    _result: &Value,
) {
    // ---- assignment / mention / delivery notifications ----
    match cmd {
        "tasks_create" => {
            if let Some(task) = args.get("task") {
                let assignees: Vec<String> = task
                    .get("assignees")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                // Only workspace members may be notified: an assignee
                // id pointing outside the workspace must not leak the
                // task title + workspaceId into a non-member's inbox.
                let member_ids: std::collections::HashSet<String> = {
                    let meta = st.meta.lock();
                    meta.data
                        .memberships
                        .iter()
                        .filter(|m| m.workspace_id == ws_id)
                        .map(|m| m.user_id.clone())
                        .collect()
                };
                for a in assignees {
                    if a != user.user_id && member_ids.contains(&a) {
                        notify_user(
                            st,
                            &a,
                            "assign",
                            json!({
                                "workspaceId": ws_id,
                                "title": task.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                                "by": user.user_id,
                            }),
                        );
                    }
                }
            }
        }
        "messages_post" => {
            let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
            // Only workspace members may be notified: @mentioning a
            // registered user outside this workspace used to deliver
            // the message snippet + workspaceId to their inbox.
            let mentioned: Vec<(String, String)> = {
                let meta = st.meta.lock();
                let member_ids: std::collections::HashSet<&str> = meta
                    .data
                    .memberships
                    .iter()
                    .filter(|m| m.workspace_id == ws_id)
                    .map(|m| m.user_id.as_str())
                    .collect();
                meta.data
                    .users
                    .values()
                    .filter(|u| {
                        member_ids.contains(u.id.as_str())
                            && mentions_user(body, &u.username)
                    })
                    .map(|u| (u.id.clone(), u.username.clone()))
                    .collect()
            };
            for (uid, _) in mentioned {
                if uid != user.user_id {
                    notify_user(
                        st,
                        &uid,
                        "mention",
                        json!({
                            "workspaceId": ws_id,
                            "title": body.chars().take(80).collect::<String>(),
                            "by": user.user_id,
                        }),
                    );
                }
            }
        }
        "tasks_deliver" => {
            let managers: Vec<String> = {
                let meta = st.meta.lock();
                meta.data
                    .memberships
                    .iter()
                    .filter(|m| {
                        m.workspace_id == ws_id
                            && matches!(m.role, Role::Pm | Role::Admin | Role::Owner)
                            && m.user_id != user.user_id
                    })
                    .map(|m| m.user_id.clone())
                    .collect()
            };
            for uid in managers {
                notify_user(
                    st,
                    &uid,
                    "delivery",
                    json!({
                        "workspaceId": ws_id,
                        "taskId": args.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                        "by": user.user_id,
                    }),
                );
            }
        }
        _ => {}
    }

    // ---- dispatch cross-workspace sync ----
    if !cmd.starts_with("dispatch_") {
        return;
    }
    let dispatch_id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
    // For dispatch_create the id is in the result payload.
    let dispatch_id = if cmd == "dispatch_create" {
        _result
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    } else {
        dispatch_id.to_string()
    };
    if dispatch_id.is_empty() {
        return;
    }
    let Ok(ws_store) = get_or_load_store(st, ws_id) else {
        return;
    };
    let dispatch = {
        let mut store = ws_store.lock();
        let _ = store.refresh_from_disk();
        store.get_dispatch(&dispatch_id)
    };
    let Some(d) = dispatch else { return };

    match cmd {
        "dispatch_create" => {
            notify_user(
                st,
                &d.assignee_id,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "deadline": d.deadline,
                    "by": user.user_id,
                }),
            );
        }
        "dispatch_accept" => {
            // Materialize the member's copy in their personal workspace.
            let personal_id = {
                let meta = st.meta.lock();
                personal_workspace_id(&meta, &d.assignee_id)
            };
            let Some(personal_id) = personal_id else {
                return;
            };
            let Ok(pstore) = get_or_load_store(st, &personal_id) else {
                return;
            };
            let mut store = pstore.lock();
            let _ = store.refresh_from_disk();
            // Re-accept after a return reuses the existing copy.
            let reuse = d.member_task_id.as_ref().is_some_and(|tid| {
                store.data.tasks.iter().any(|t| &t.id == tid)
            });
            if reuse {
                drop(store);
                notify_user(
                    st,
                    &d.created_by,
                    "dispatch",
                    json!({
                        "workspaceId": ws_id, "dispatchId": d.id,
                        "title": d.title, "event": "accepted",
                        "by": user.user_id,
                    }),
                );
                return;
            }
            // Accept the suggested parent path if it fully resolves.
            let parent = if d.suggested_parent_path.is_empty() {
                None
            } else {
                resolve_suggested_parent(&store.data.tasks, &d.suggested_parent_path)
            };
            let planned = parent.is_some();
            let mut task = Task {
                id: uuid::Uuid::new_v4().to_string(),
                content: d.title.clone(),
                deadline: d.deadline.clone(),
                start_date: None,
                notes: d.body.clone(),
                priority: d.priority.clone(),
                status: None,
                parent_id: parent,
                order: None,
                completed: false,
                completed_at: None,
                created_at: Some(chrono::Utc::now().to_rfc3339()),
                updated_at: None,
                extra: std::collections::HashMap::new(),
            };
            task.extra.insert(
                "assignees".to_string(),
                json!([d.assignee_id]),
            );
            task.extra
                .insert("createdBy".to_string(), json!(d.created_by));
            task.extra
                .insert("dispatchId".to_string(), json!(d.id));
            task.extra
                .insert("dispatchWorkspaceId".to_string(), json!(ws_id));
            task.extra.insert("planned".to_string(), json!(planned));
            task.extra.insert(
                "suggestedParentPath".to_string(),
                json!(d.suggested_parent_path),
            );
            let created = store.create_task(task).ok();
            drop(store);
            if let Some(task) = created {
                let mut store = ws_store.lock();
                let _ = store.refresh_from_disk();
                let tid = task.id.clone();
                let pid = personal_id.clone();
                let _ = store.update_dispatch(&d.id, move |x| {
                    x.member_task_id = Some(tid);
                    x.member_workspace_id = Some(pid);
                    Ok(())
                });
            }
            notify_user(
                st,
                &d.created_by,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "event": "accepted",
                    "by": user.user_id,
                }),
            );
        }
        "dispatch_reject" | "dispatch_reschedule_request" => {
            notify_user(
                st,
                &d.created_by,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title,
                    "event": if cmd == "dispatch_reject" { "rejected" } else { "reschedule_requested" },
                    "by": user.user_id,
                }),
            );
        }
        "dispatch_deliver" => {
            mirror_dispatch_task(st, &d, "delivered");
            notify_user(
                st,
                &d.created_by,
                "delivery",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "by": user.user_id,
                }),
            );
        }
        "dispatch_confirm" => {
            mirror_dispatch_task(st, &d, "confirmed");
            notify_user(
                st,
                &d.assignee_id,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "event": "confirmed",
                    "by": user.user_id,
                }),
            );
        }
        "dispatch_return" => {
            mirror_dispatch_task(st, &d, "returned");
            notify_user(
                st,
                &d.assignee_id,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "event": "returned",
                    "by": user.user_id,
                }),
            );
        }
        "dispatch_reschedule_decide" => {
            // Sync an approved new deadline onto the member's copy.
            if d.reschedule
                .as_ref()
                .map(|r| r.status == "approved")
                .unwrap_or(false)
            {
                if let (Some(pws), Some(tid)) = (&d.member_workspace_id, &d.member_task_id) {
                    if let Ok(pstore) = get_or_load_store(st, pws) {
                        let mut store = pstore.lock();
                        let _ = store.refresh_from_disk();
                        let _ = store.update_task(
                            tid,
                            json!({ "deadline": d.deadline }),
                        );
                    }
                }
            }
            notify_user(
                st,
                &d.assignee_id,
                "dispatch",
                json!({
                    "workspaceId": ws_id, "dispatchId": d.id,
                    "title": d.title, "event": "reschedule_decided",
                    "by": user.user_id,
                }),
            );
        }
        _ => {}
    }
}

/// Mirror a dispatch delivery state onto the member's personal copy.
fn mirror_dispatch_task(st: &ServerState, d: &crate::model::DispatchEntry, state: &str) {
    let (Some(pws), Some(tid)) = (&d.member_workspace_id, &d.member_task_id) else {
        return;
    };
    let Ok(pstore) = get_or_load_store(st, pws) else {
        return;
    };
    let mut store = pstore.lock();
    let _ = store.refresh_from_disk();
    match state {
        "delivered" => {
            let _ = store.deliver_task(tid, &d.assignee_id);
        }
        "confirmed" => {
            let _ = store.confirm_delivery(tid, &d.created_by);
        }
        "returned" => {
            let reason = d.reject_reason.as_deref().unwrap_or("退回");
            let reason = reason.to_string();
            let _ = store.return_delivery(tid, &d.created_by, &reason);
        }
        _ => {}
    }
}


// ==================== Auth: multi-user meta store + session cookie ====================
use std::collections::HashMap;

const SESSION_COOKIE: &str = "mw_session";
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;

/// Owner of a Personal workspace (the static MCP token binds to them),
/// falling back to any user.
fn personal_owner_id(meta: &MetaStore) -> Option<String> {
    meta.data
        .memberships
        .iter()
        .find(|m| {
            m.role == Role::Owner
                && meta
                    .data
                    .workspaces
                    .get(&m.workspace_id)
                    .map(|ws| ws.mode == WorkspaceMode::Personal)
                    .unwrap_or(false)
        })
        .map(|m| m.user_id.clone())
        .or_else(|| meta.data.users.keys().next().cloned())
}

/// Lock a shared mutex, recovering the guard if a previous holder
/// panicked while holding it. The guarded state (auth store, task
/// store) stays structurally valid across panics — handlers validate
/// before mutating and persistence is write-temp-then-rename — so a
/// recovered guard beats bricking every endpoint until restart.
fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error" })),
    )
        .into_response()
}

/// Compare via fixed-length SHA-256 digests so neither length nor content
/// leaks through timing.
fn constant_time_eq(a: &str, b: &str) -> bool {
    use sha2::Digest;
    let ha = sha2::Sha256::digest(a.as_bytes());
    let hb = sha2::Sha256::digest(b.as_bytes());
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= ha[i] ^ hb[i];
    }
    diff == 0
}

#[derive(Clone)]
struct ServerState {
    meta: Arc<OrderedMutex<MetaStore>>,
    ws_manager: Arc<WorkspaceManager>,
    ws_stores: Arc<Mutex<HashMap<String, WorkspaceStore>>>,
    /// Per-client login attempts: key -> (fail_count, locked_until,
    /// in_flight). Leaf mutex, never held with meta/workspace locks.
    login_fails: Arc<Mutex<HashMap<String, (u32, i64, u32)>>>,
    setup_code: Option<String>,
    env_mcp_token: Option<String>,
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    #[serde(default, alias = "setupCode")]
    setup_code: Option<String>,
    password: String,
}

#[derive(Deserialize)]
struct RegisterRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct RegisterInviteRequest {
    username: String,
    password: String,
    token: String,
}

/// Shared credential rules for public registration, mirroring
/// handle_setup: username non-empty (trimmed) and <= 64 chars; password
/// at least 8 chars, at most 1024 bytes, no leading/trailing spaces
/// (the stored credential is the exact string and there is no reset).
fn validate_new_credentials(
    username: &str,
    password: &str,
) -> Result<String, (StatusCode, String)> {
    let uname = username.trim().to_string();
    if uname.is_empty() || uname.chars().count() > 64 || password.chars().count() < 8 {
        return Err((
            StatusCode::BAD_REQUEST,
            "账号不能为空，密码至少 8 位".to_string(),
        ));
    }
    if password.len() > 1024 {
        return Err((StatusCode::BAD_REQUEST, "密码过长".to_string()));
    }
    if password != password.trim() {
        return Err((
            StatusCode::BAD_REQUEST,
            "密码首尾不能包含空格".to_string(),
        ));
    }
    Ok(uname)
}

/// Registration attempt limiter on the shared login_fails map: every
/// attempt counts; 10 attempts lock the client key for 60 s. The key
/// trusts Tailscale-User-Login only from a loopback peer (same rule as
/// handle_login).
fn register_rate_limited(st: &ServerState, addr: &SocketAddr, headers: &HeaderMap) -> bool {
    let client_key = if addr.ip().is_loopback() {
        headers
            .get("tailscale-user-login")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| addr.ip().to_string())
    } else {
        addr.ip().to_string()
    };
    let key = format!("__register__:{client_key}");
    let now = chrono::Utc::now().timestamp();
    let mut fails = lock_recover(&st.login_fails);
    if fails.len() > 1024 {
        fails.retain(|_, (_, until, _)| *until > now - 3600);
    }
    let entry = fails.entry(key).or_insert((0, 0, 0));
    if entry.1 > now {
        return true;
    }
    entry.0 += 1;
    if entry.0 >= 10 {
        entry.1 = now + 60;
        entry.0 = 0;
        return true;
    }
    false
}

async fn handle_register(
    State(st): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<RegisterRequest>,
) -> Response {
    // First-run bootstrap stays behind the setup code: public
    // registration opens only once an owner account exists.
    if !st.meta.lock().is_setup() {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({ "error": "尚未创建账号" })),
        )
            .into_response();
    }
    let username = match validate_new_credentials(&body.username, &body.password) {
        Ok(u) => u,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };
    if register_rate_limited(&st, &addr, &headers) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "尝试过于频繁，请稍后再试" })),
        )
            .into_response();
    }
    let password = body.password;
    let meta_arc = st.meta.clone();
    let res = tokio::task::spawn_blocking(move || {
        // Argon2 hashing runs before the Meta lock is taken (dbg2 #1):
        // the hash takes ~50ms and the lock gates session validation.
        let hash = match crate::meta::hash_password(&password) {
            Ok(h) => h,
            Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
        };
        let mut meta = meta_arc.lock();
        let snapshot = meta.data.clone();
        let user_id = match meta.register_user_with_hash(&username, &hash) {
            Ok(id) => id,
            Err(e) => {
                meta.data = snapshot;
                return Err((StatusCode::BAD_REQUEST, e));
            }
        };
        let token = meta.create_session(&user_id);
        if meta.save().is_err() {
            meta.data = snapshot;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string()));
        }
        Ok::<String, (StatusCode, String)>(token)
    })
    .await;
    match res {
        Ok(Ok(token)) => {
            let mut res = Json(json!({ "ok": true })).into_response();
            if let Ok(v) = session_cookie_header(&token).parse() {
                res.headers_mut().insert(header::SET_COOKIE, v);
            }
            res
        }
        Ok(Err((status, msg))) => (status, Json(json!({ "error": msg }))).into_response(),
        Err(_) => internal_error(),
    }
}

async fn handle_register_invite(
    State(st): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<RegisterInviteRequest>,
) -> Response {
    if !st.meta.lock().is_setup() {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({ "error": "尚未创建账号" })),
        )
            .into_response();
    }
    let username = match validate_new_credentials(&body.username, &body.password) {
        Ok(u) => u,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };
    if register_rate_limited(&st, &addr, &headers) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "尝试过于频繁，请稍后再试" })),
        )
            .into_response();
    }
    let password = body.password;
    let invite_token = body.token;
    let meta_arc = st.meta.clone();
    let res = tokio::task::spawn_blocking(move || {
        // Hash before the Meta lock is taken (dbg2 #1); peek/accept stay
        // under the lock.
        let hash = match crate::meta::hash_password(&password) {
            Ok(h) => h,
            Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
        };
        let mut meta = meta_arc.lock();
        // Validate first (no consumption), then register + accept under
        // the same lock hold; any failure rolls the whole thing back so
        // a failed attempt never burns the invite or orphans the user.
        meta.peek_invite(&invite_token)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let snapshot = meta.data.clone();
        let user_id = match meta.register_user_with_hash(&username, &hash) {
            Ok(id) => id,
            Err(e) => {
                meta.data = snapshot;
                return Err((StatusCode::BAD_REQUEST, e));
            }
        };
        let ws_id = match meta.accept_invite(&invite_token, &user_id) {
            Ok(id) => id,
            Err(e) => {
                meta.data = snapshot;
                return Err((StatusCode::BAD_REQUEST, e));
            }
        };
        let token = meta.create_session(&user_id);
        if meta.save().is_err() {
            meta.data = snapshot;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string()));
        }
        Ok::<(String, String), (StatusCode, String)>((token, ws_id))
    })
    .await;
    match res {
        Ok(Ok((token, ws_id))) => {
            let mut res = Json(json!({ "ok": true, "workspaceId": ws_id })).into_response();
            if let Ok(v) = session_cookie_header(&token).parse() {
                res.headers_mut().insert(header::SET_COOKIE, v);
            }
            res
        }
        Ok(Err((status, msg))) => (status, Json(json!({ "error": msg }))).into_response(),
        Err(_) => internal_error(),
    }
}

/// Workspace settings (currently the message-board retention period).
/// Spec: PM and Admin may set the cleanup period; the value is null
/// (never), 7 or 30 days. The body is parsed as Value so an absent
/// field (no-op) is distinguishable from an explicit null (clear).

// ==================== Wave-2 REST: inbox / merged view / member work view / lifecycle ====================

fn membership_role(meta: &MetaStore, ws_id: &str, user_id: &str) -> Option<Role> {
    meta.data
        .memberships
        .iter()
        .find(|m| m.workspace_id == ws_id && m.user_id == user_id)
        .map(|m| m.role)
}

/// Lazy due notifications across all of the user's workspaces, then
/// read the personal inbox. Labels: mention | assign | delivery |
/// dispatch | due.
async fn handle_inbox_list(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    req: Request,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let label = req
        .uri()
        .query()
        .and_then(|q| {
            q.split('&').find_map(|kv| {
                kv.strip_prefix("label=").map(|v| v.to_string())
            })
        })
        .filter(|s| !s.is_empty());
    // Sync locks + disk I/O run on a blocking thread (dbg9 #2): these
    // handlers previously blocked Tokio workers directly.
    let res = tokio::task::spawn_blocking(move || {
        let (personal_id, ws_ids) = {
            let meta = st.meta.lock();
            let personal = personal_workspace_id(&meta, &user.user_id);
            // Skip deleted/archived workspaces (dbg9 #3): their tasks
            // must not keep generating due reminders, and an archived
            // workspace is frozen so its reminders have no value.
            let all: Vec<String> = meta
                .data
                .memberships
                .iter()
                .filter(|m| m.user_id == user.user_id)
                .filter(|m| {
                    meta.data
                        .workspaces
                        .get(&m.workspace_id)
                        .map(|w| w.deleted_at.is_none() && w.archived_at.is_none())
                        .unwrap_or(false)
                })
                .map(|m| m.workspace_id.clone())
                .collect();
            (personal, all)
        };
        let Some(personal_id) = personal_id else {
            return (
                StatusCode::OK,
                Json(json!({ "items": [], "unread": 0 })),
            )
                .into_response();
        };
        // Collect due/overdue tasks assigned to the user across workspaces.
        let today_dt = chrono::Local::now().date_naive();
        let today = today_dt.format("%Y-%m-%d").to_string();
        let tomorrow_dt = today_dt + chrono::Duration::days(1);
        let mut due_items: Vec<(String, String, String, Option<String>)> = Vec::new();
        for ws_id in &ws_ids {
            let Ok(store_arc) = get_or_load_store(&st, ws_id) else {
                continue;
            };
            let mut store = store_arc.lock();
            let _ = store.refresh_from_disk();
            for task in &store.data.tasks {
                if task.completed {
                    continue;
                }
                if !crate::features::task_assignees(task).contains(&user.user_id) {
                    continue;
                }
                let Some(dl) = task.deadline.as_deref() else {
                    continue;
                };
                // Parsed-date comparison (dbg9 #4): an empty or
                // unparseable deadline must not count as due.
                if parse_deadline(dl)
                    .map(|d| d <= tomorrow_dt)
                    .unwrap_or(false)
                {
                    due_items.push((
                        format!("{}:{}:{}", ws_id, task.id, today),
                        ws_id.clone(),
                        task.content.clone(),
                        Some(dl.to_string()),
                    ));
                }
            }
        }
        let Ok(pstore) = get_or_load_store(&st, &personal_id) else {
            return internal_error();
        };
        let mut store = pstore.lock();
        let _ = store.refresh_from_disk();
        let _ = store.ensure_due_notifications(&user.user_id, due_items);
        let items = store.list_notifications(&user.user_id, label.as_deref());
        let unread = store
            .list_notifications(&user.user_id, None)
            .iter()
            .filter(|n| !n.read)
            .count();
        (
            StatusCode::OK,
            Json(json!({ "items": items, "unread": unread })),
        )
            .into_response()
    })
    .await;
    match res {
        Ok(r) => r,
        Err(_) => internal_error(),
    }
}

async fn handle_inbox_read(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<Value>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Some(id) = body
        .get("id")
        .and_then(|v| v.as_str())
        .map(|v| v.to_string())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing id" })),
        )
            .into_response();
    };
    // Sync lock + disk I/O on a blocking thread (dbg9 #2).
    let res = tokio::task::spawn_blocking(move || {
        let personal_id = {
            let meta = st.meta.lock();
            personal_workspace_id(&meta, &user.user_id)
        };
        let Some(personal_id) = personal_id else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no personal workspace" })),
            )
                .into_response();
        };
        let Ok(pstore) = get_or_load_store(&st, &personal_id) else {
            return internal_error();
        };
        let mut store = pstore.lock();
        let _ = store.refresh_from_disk();
        match store.mark_notification_read(&user.user_id, &id) {
            Ok(n) => (StatusCode::OK, Json(json!(n))).into_response(),
            Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "error": e }))).into_response(),
        }
    })
    .await;
    match res {
        Ok(r) => r,
        Err(_) => internal_error(),
    }
}

/// Cross-workspace merged view: every task the user is assigned to or
/// created, across all their workspaces. Read-only.
async fn handle_my_tasks(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    // Sync locks + disk I/O on a blocking thread (dbg9 #2).
    let res = tokio::task::spawn_blocking(move || {
        let memberships: Vec<(String, String, String)> = {
            let meta = st.meta.lock();
            meta.data
                .memberships
                .iter()
                .filter(|m| m.user_id == user.user_id)
                .filter_map(|m| {
                    let ws = meta.data.workspaces.get(&m.workspace_id)?;
                    if ws.deleted_at.is_some() {
                        return None;
                    }
                    Some((
                        ws.id.clone(),
                        ws.name.clone(),
                        format!("{:?}", ws.mode).to_lowercase(),
                    ))
                })
                .collect()
        };
        let today_dt = chrono::Local::now().date_naive();
        let mut out: Vec<Value> = Vec::new();
        for (ws_id, ws_name, ws_mode) in memberships {
            let Ok(store_arc) = get_or_load_store(&st, &ws_id) else {
                continue;
            };
            let mut store = store_arc.lock();
            let _ = store.refresh_from_disk();
            for task in &store.data.tasks {
                let assignees = crate::features::task_assignees(task);
                let mine = assignees.contains(&user.user_id)
                    || crate::features::task_created_by(task).as_deref()
                        == Some(user.user_id.as_str());
                if !mine {
                    continue;
                }
                // Parsed-date comparison (dbg9 #4): an empty or
                // unparseable deadline must not count as overdue.
                let overdue = !task.completed
                    && task
                        .deadline
                        .as_deref()
                        .and_then(parse_deadline)
                        .map(|d| d < today_dt)
                        .unwrap_or(false);
                out.push(json!({
                    "workspaceId": ws_id, "workspaceName": ws_name,
                    "workspaceMode": ws_mode,
                    "id": task.id, "content": task.content,
                    "deadline": task.deadline, "priority": task.priority,
                    "status": task.status, "completed": task.completed,
                    "parentId": task.parent_id, "assignees": assignees,
                    "overdue": overdue,
                }));
            }
        }
        out.sort_by(|a, b| {
            a.get("deadline")
                .and_then(|v| v.as_str())
                .unwrap_or("9999")
                .cmp(b.get("deadline").and_then(|v| v.as_str()).unwrap_or("9999"))
        });
        (StatusCode::OK, Json(json!({ "tasks": out }))).into_response()
    })
    .await;
    match res {
        Ok(r) => r,
        Err(_) => internal_error(),
    }
}

/// PM/Admin view of one member's dispatched work: only tasks that
/// originated from dispatches of THIS workspace are exposed — the
/// member's other personal tasks stay private.
async fn handle_member_work_view(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    req: Request,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let query = req.uri().query().unwrap_or("").to_string();
    let param = |key: &str| -> Option<String> {
        query.split('&').find_map(|kv| {
            kv.strip_prefix(&format!("{key}="))
                .map(|v| v.to_string())
        })
    };
    let (Some(ws_id), Some(member_id)) = (param("workspaceId"), param("memberId")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "workspaceId and memberId are required" })),
        )
            .into_response();
    };
    let personal_id = {
        let meta = st.meta.lock();
        let role = membership_role(&meta, &ws_id, &user.user_id);
        if !matches!(role, Some(Role::Pm) | Some(Role::Admin) | Some(Role::Owner)) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "PM/Admin only" })),
            )
                .into_response();
        }
        if membership_role(&meta, &ws_id, &member_id).is_none() {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "member not in workspace" })),
            )
                .into_response();
        }
        personal_workspace_id(&meta, &member_id)
    };
    let Some(personal_id) = personal_id else {
        return (StatusCode::OK, Json(json!({ "tasks": [] }))).into_response();
    };
    let Ok(pstore) = get_or_load_store(&st, &personal_id) else {
        return internal_error();
    };
    let mut store = pstore.lock();
    let _ = store.refresh_from_disk();
    let today = chrono::Local::now().date_naive();
    let mut out = Vec::new();
    for task in &store.data.tasks {
        let origin = task
            .extra
            .get("dispatchWorkspaceId")
            .and_then(|v| v.as_str());
        if origin != Some(ws_id.as_str()) {
            continue;
        }
        let planned = task
            .extra
            .get("planned")
            .and_then(|v| v.as_bool())
            .unwrap_or(task.parent_id.is_some());
        let unplanned_days = if planned {
            None
        } else {
            task.created_at
                .as_deref()
                .and_then(|c| chrono::DateTime::parse_from_rfc3339(c).ok())
                .map(|dt| (today - dt.with_timezone(&chrono::Utc).date_naive()).num_days())
        };
        out.push(json!({
            "id": task.id, "content": task.content,
            "deadline": task.deadline, "priority": task.priority,
            "status": task.status, "completed": task.completed,
            "parentId": task.parent_id, "planned": planned,
            "unplannedDays": unplanned_days,
            "dispatchId": task.extra.get("dispatchId"),
            "suggestedParentPath": task.extra.get("suggestedParentPath"),
        }));
    }
    (StatusCode::OK, Json(json!({ "tasks": out }))).into_response()
}

#[derive(Deserialize)]
struct WorkspaceLifecycleRequest {
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default, alias = "confirmName")]
    confirm_name: Option<String>,
}

/// `allow_deleted` is true only for restore: every other lifecycle
/// operation on a trashed workspace is rejected (dbg10 #7).
fn lifecycle_actor_check(
    meta: &MetaStore,
    ws_id: &str,
    user_id: &str,
    allow_deleted: bool,
) -> Result<crate::meta::WorkspaceRecord, Response> {
    let ws = meta
        .data
        .workspaces
        .get(ws_id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "workspace not found" })),
            )
                .into_response()
        })?;
    if ws.mode == WorkspaceMode::Personal {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "personal workspaces cannot be archived or deleted" })),
        )
            .into_response());
    }
    if !allow_deleted && ws.deleted_at.is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Workspace is in the trash" })),
        )
            .into_response());
    }
    // The creator bypass is gone (dbg10 #7): a creator with no
    // membership role can only come from dirty data, and workspace
    // creation always grants the creator PM/Owner membership.
    let role = membership_role(meta, ws_id, user_id);
    if !matches!(role, Some(Role::Pm) | Some(Role::Owner)) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "only the PM/creator may do this" })),
        )
            .into_response());
    }
    Ok(ws)
}

async fn handle_workspaces_archive(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceLifecycleRequest>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut meta = st.meta.lock();
    if let Err(r) = lifecycle_actor_check(&meta, &body.workspace_id, &user.user_id, false) {
        return r;
    }
    if let Some(ws) = meta.data.workspaces.get_mut(&body.workspace_id) {
        // ag1212: re-archiving must not overwrite the original seal time.
        if ws.archived_at.is_none() {
            ws.archived_at = Some(chrono::Utc::now().timestamp());
        }
    }
    if meta.save().is_err() {
        return internal_error();
    }
    (StatusCode::OK, Json(json!({ "ok": true, "archived": true }))).into_response()
}

async fn handle_workspaces_unarchive(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceLifecycleRequest>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut meta = st.meta.lock();
    if let Err(r) = lifecycle_actor_check(&meta, &body.workspace_id, &user.user_id, false) {
        return r;
    }
    if let Some(ws) = meta.data.workspaces.get_mut(&body.workspace_id) {
        ws.archived_at = None;
    }
    if meta.save().is_err() {
        return internal_error();
    }
    (StatusCode::OK, Json(json!({ "ok": true, "archived": false }))).into_response()
}

/// Soft delete into the trash: requires typing the workspace name as
/// the second confirmation. Restore reverses it.
async fn handle_workspaces_delete(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceLifecycleRequest>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut meta = st.meta.lock();
    let ws = match lifecycle_actor_check(&meta, &body.workspace_id, &user.user_id, false) {
        Ok(w) => w,
        Err(r) => return r,
    };
    // ag1212: an archived workspace is sealed read-only; it must be
    // unarchived before it can be trashed.
    if ws.archived_at.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Workspace is archived; unarchive it before deleting" })),
        )
            .into_response();
    }
    if body.confirm_name.as_deref() != Some(ws.name.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "confirmName must match the workspace name" })),
        )
            .into_response();
    }
    if let Some(ws) = meta.data.workspaces.get_mut(&body.workspace_id) {
        ws.deleted_at = Some(chrono::Utc::now().timestamp());
    }
    if meta.save().is_err() {
        return internal_error();
    }
    (StatusCode::OK, Json(json!({ "ok": true, "deleted": true }))).into_response()
}

async fn handle_workspaces_restore(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceLifecycleRequest>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut meta = st.meta.lock();
    if let Err(r) = lifecycle_actor_check(&meta, &body.workspace_id, &user.user_id, true) {
        return r;
    }
    if let Some(ws) = meta.data.workspaces.get_mut(&body.workspace_id) {
        ws.deleted_at = None;
    }
    if meta.save().is_err() {
        return internal_error();
    }
    (StatusCode::OK, Json(json!({ "ok": true, "deleted": false }))).into_response()
}

/// Whole-workspace export: JSON snapshot download, or the Gantt
/// spreadsheet (base64 payload, same shape as gantt_export_excel).
async fn handle_workspaces_export(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    req: Request,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let query = req.uri().query().unwrap_or("").to_string();
    let param = |key: &str| -> Option<String> {
        query.split('&').find_map(|kv| {
            kv.strip_prefix(&format!("{key}="))
                .map(|v| v.to_string())
        })
    };
    let Some(ws_id) = param("workspaceId") else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "workspaceId is required" })),
        )
            .into_response();
    };
    let format = param("format").unwrap_or_else(|| "json".to_string());
    {
        let meta = st.meta.lock();
        let role = membership_role(&meta, &ws_id, &user.user_id);
        if role.is_none() {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "workspace not found" })),
            )
                .into_response();
        }
        // ag1212: whole-workspace export dumps every task. In a
        // Project workspace a plain Member only sees a scoped slice,
        // so export there is Pm/Admin/Owner only. Personal (owner)
        // and Squad (equal members) keep member export.
        let mode = meta.data.workspaces.get(&ws_id).map(|w| w.mode);
        if mode == Some(crate::model::WorkspaceMode::Project)
            && !matches!(role, Some(Role::Pm) | Some(Role::Admin) | Some(Role::Owner))
        {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Only PM/admin may export a project workspace" })),
            )
                .into_response();
        }
        // A trashed workspace cannot be exported (dbg10 #7); an
        // archived one can — export is a read.
        if meta
            .data
            .workspaces
            .get(&ws_id)
            .map(|w| w.deleted_at.is_some())
            .unwrap_or(false)
        {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Workspace is in the trash" })),
            )
                .into_response();
        }
    }
    let Ok(store_arc) = get_or_load_store(&st, &ws_id) else {
        return internal_error();
    };
    // Build the payload under the store lock, then re-verify
    // membership/trash state before returning it (ag1212): the check
    // above and the store read are not atomic, and a member removed
    // (or a workspace trashed) in between must not receive the export.
    // The store guard drops before the meta lock (lock order).
    let payload: Result<Value, Response> = {
        let mut store = store_arc.lock();
        let _ = store.refresh_from_disk();
        if format == "xlsx" {
            let tasks = store.get_scoped_gantt_data(&[]);
            let count = tasks.len();
            let mut suffix_bytes = [0u8; 8];
            {
                use rand_core::RngCore;
                rand_core::OsRng.fill_bytes(&mut suffix_bytes);
            }
            let mut suffix = String::new();
            for b in suffix_bytes {
                suffix.push_str(&format!("{b:02x}"));
            }
            let tmp = std::env::temp_dir().join(format!(
                "module-web-export-{}-{}.xlsx",
                std::process::id(),
                suffix
            ));
            // Drop guard (dbg10 #9): the temp file is removed on every
            // exit path, including export/read failures that used to leak it.
            struct TempFileGuard(std::path::PathBuf);
            impl Drop for TempFileGuard {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let _tmp_guard = TempFileGuard(tmp.clone());
            match crate::xlsx_gantt::export_gantt_xlsx(&tmp, &tasks) {
                Err(e) => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e })),
                )
                    .into_response()),
                Ok(()) => match std::fs::read(&tmp) {
                    Err(e) => Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                        .into_response()),
                    Ok(bytes) => {
                        use base64::Engine;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        Ok(json!({
                            "success": true, "format": "xlsx",
                            "filename": format!("工作区导出-{}.xlsx", chrono::Local::now().format("%Y%m%d")),
                            "base64": b64, "count": count,
                        }))
                    }
                },
            }
        } else {
            let snapshot = store.export_snapshot();
            match serde_json::to_string_pretty(&snapshot) {
                Ok(content) => Ok(json!({
                    "success": true, "format": "json",
                    "filename": format!("工作区导出-{}.json", chrono::Local::now().format("%Y%m%d_%H%M%S")),
                    "content": content,
                })),
                Err(e) => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response()),
            }
        }
    };
    let payload = match payload {
        Ok(v) => v,
        Err(r) => return r,
    };
    {
        let meta = st.meta.lock();
        // Grok review: the re-check must cover the Project export
        // role gate too — a member demoted (or a workspace switched
        // to Project) mid-export must not receive the full dump.
        let role = membership_role(&meta, &ws_id, &user.user_id);
        let mode = meta.data.workspaces.get(&ws_id).map(|w| w.mode);
        if role.is_none()
            || (mode == Some(WorkspaceMode::Project)
                && !matches!(role, Some(Role::Pm) | Some(Role::Admin) | Some(Role::Owner)))
            || meta
                .data
                .workspaces
                .get(&ws_id)
                .map(|w| w.deleted_at.is_some())
                .unwrap_or(true)
        {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Workspace is in the trash or membership was revoked" })),
            )
                .into_response();
        }
    }
    (StatusCode::OK, Json(payload)).into_response()
}

async fn handle_workspaces_settings(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<Value>,
) -> Response {
    let user = match require_user(&auth_user) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let workspace_id = match body
        .get("workspaceId")
        .or_else(|| body.get("workspace_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(id) => id.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "missing workspaceId" })),
            )
                .into_response()
        }
    };
    let retention_update: Option<Option<u32>> =
        if let Some(val) = body.get("messageRetentionDays").or_else(|| body.get("message_retention_days")) {
            if val.is_null() {
                Some(None)
            } else if let Some(d) = val.as_u64().filter(|&d| d == 7 || d == 30) {
                Some(Some(d as u32))
            } else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "messageRetentionDays must be null, 7, or 30" })),
                )
                    .into_response();
            }
        } else {
            None
        };
    let mut meta = st.meta.lock();
    let membership = meta
        .data
        .memberships
        .iter()
        .find(|m| m.workspace_id == workspace_id && m.user_id == user.user_id)
        .cloned();
    let Some(m) = membership else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "workspace not found" })),
        )
            .into_response();
    };
    if !matches!(m.role, Role::Pm | Role::Owner | Role::Admin) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "insufficient permissions" })),
        )
            .into_response();
    }
    let Some(ws) = meta.data.workspaces.get(&workspace_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "workspace not found" })),
        )
            .into_response();
    };
    // Archived / deleted workspaces are read-only (dbg10 #3; the
    // invite/accept/token endpoints are already sealed inside meta.rs
    // via check_workspace_usable, but settings mutates meta directly).
    if ws.archived_at.is_some() || ws.deleted_at.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Workspace is archived (read-only)" })),
        )
            .into_response();
    }
    let old_retention = ws.message_retention_days;
    let old_member_create = ws.allow_member_create_under_non_assigned;
    let old_review_period = ws.review_period.clone();
    // Validate EVERYTHING into locals before mutating anything
    // (dbg10 #4): the old code applied retention/member-create and
    // only then failed validation, leaving memory dirty.
    let member_create_update: Option<bool> =
        if let Some(v) = body.get("allowMemberCreateUnderNonAssigned") {
            let Some(b) = v.as_bool() else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "allowMemberCreateUnderNonAssigned must be a boolean" })),
                )
                    .into_response();
            };
            Some(b)
        } else {
            None
        };
    // Wave-2 settings: member-create switch + auto review period.
    // Admin may flip the member-create switch; PM settings (review
    // period) stay with PM/Owner per the Mode-1 hierarchy.
    let review_period_update: Option<Option<String>> =
        if let Some(v) = body.get("reviewPeriod") {
            if !matches!(m.role, Role::Pm | Role::Owner) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "review period is a PM setting" })),
                )
                    .into_response();
            }
            if v.is_null() {
                Some(None)
            } else if let Some(s) = v.as_str().filter(|s| matches!(*s, "week" | "month" | "quarter")) {
                Some(Some(s.to_string()))
            } else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "reviewPeriod must be null, week, month, or quarter" })),
                )
                    .into_response();
            }
        } else {
            None
        };
    let Some(ws) = meta.data.workspaces.get_mut(&workspace_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "workspace not found" })),
        )
            .into_response();
    };
    if let Some(new_retention) = retention_update {
        ws.message_retention_days = new_retention;
    }
    if let Some(b) = member_create_update {
        ws.allow_member_create_under_non_assigned = b;
    }
    if let Some(new_period) = review_period_update {
        ws.review_period = new_period;
    }
    let retention_out = ws.message_retention_days;
    let member_create_out = ws.allow_member_create_under_non_assigned;
    let review_period_out = ws.review_period.clone();
    // ws borrow ends at the last use above; save() may fail, in which
    // case the in-memory change must not survive without disk.
    if meta.save().is_err() {
        if let Some(ws) = meta.data.workspaces.get_mut(&workspace_id) {
            ws.message_retention_days = old_retention;
            ws.allow_member_create_under_non_assigned = old_member_create;
            ws.review_period = old_review_period;
        }
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "failed to save workspace settings" })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "messageRetentionDays": retention_out,
            "allowMemberCreateUnderNonAssigned": member_create_out,
            "reviewPeriod": review_period_out,
        })),
    )
        .into_response()
}

fn session_cookie_header(token: &str) -> String {
    let secure = std::env::var("MODULE_WEB_COOKIE_SECURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    format!(
        "{}={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        SESSION_COOKIE,
        token,
        SESSION_TTL_SECS,
        if secure { "; Secure" } else { "" }
    )
}

fn request_session_token(req: &Request) -> Option<String> {
    let raw = req.headers().get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{}=", SESSION_COOKIE)) {
            return Some(v.to_string());
        }
    }
    None
}


#[derive(Deserialize)]
struct WorkspaceCreateRequest {
    name: String,
    mode: String,
}

#[derive(Deserialize)]
struct WorkspaceInviteRequest {
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
struct AcceptInviteRequest {
    token: String,
}

#[derive(Deserialize)]
struct RemoveMemberRequest {
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(alias = "userId")]
    user_id: String,
}

#[derive(Deserialize)]
struct McpTokenRequest {
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

fn require_user(auth_user: &Option<Extension<AuthUser>>) -> Result<AuthUser, Response> {
    match auth_user {
        Some(Extension(u)) => Ok(u.clone()),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()),
    }
}

async fn handle_workspaces_list(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let meta = st.meta.lock();
    let list: Vec<Value> = meta
        .data
        .memberships
        .iter()
        .filter(|m| m.user_id == user.user_id)
        .filter_map(|m| {
            let ws = meta.data.workspaces.get(&m.workspace_id)?;
            let member_list: Vec<Value> = meta
                .data
                .memberships
                .iter()
                .filter(|x| x.workspace_id == ws.id)
                .map(|x| {
                    let uname = meta
                        .data
                        .users
                        .get(&x.user_id)
                        .map(|u| u.username.as_str())
                        .unwrap_or("");
                    json!({
                        "userId": x.user_id,
                        "username": uname,
                        "role": format!("{:?}", x.role).to_lowercase(),
                    })
                })
                .collect();
            Some(json!({
                "id": ws.id,
                "name": ws.name,
                "mode": format!("{:?}", ws.mode).to_lowercase(),
                "role": format!("{:?}", m.role).to_lowercase(),
                "memberCount": member_list.len(),
                "members": member_list,
                "messageRetentionDays": ws.message_retention_days,
                "allowMemberCreateUnderNonAssigned": ws.allow_member_create_under_non_assigned,
                "reviewPeriod": ws.review_period,
                "archivedAt": ws.archived_at,
                "deletedAt": ws.deleted_at,
                "createdAt": ws.created_at,
            }))
        })
        .collect();
    (StatusCode::OK, Json(json!({ "workspaces": list }))).into_response()
}

async fn handle_workspaces_create(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceCreateRequest>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let mode = match body.mode.as_str() {
        "project" => WorkspaceMode::Project,
        "squad" => WorkspaceMode::Squad,
        "personal" => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "personal workspaces are created automatically at signup" })),
            )
                .into_response()
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "mode must be 'project' or 'squad'" })),
            )
                .into_response()
        }
    };
    let name = body.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 100 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name must be 1-100 characters" })),
        )
            .into_response();
    }
    let ws_id = uuid::Uuid::new_v4().to_string();
    {
        let mut meta = st.meta.lock();
        let mine = meta
            .data
            .memberships
            .iter()
            .filter(|m| m.user_id == user.user_id)
            .count();
        if mine >= 30 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "workspace limit reached (30)" })),
            )
                .into_response();
        }
        let role = if mode == WorkspaceMode::Project { Role::Pm } else { Role::Owner };
        meta.data.workspaces.insert(
            ws_id.clone(),
            crate::meta::WorkspaceRecord {
                id: ws_id.clone(),
                name: name.clone(),
                mode,
                privacy_tier: crate::model::PrivacyTier::Standard,
                creator_id: user.user_id.clone(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: chrono::Utc::now().timestamp(),
            },
        );
        meta.data.memberships.push(crate::meta::MembershipRecord {
            workspace_id: ws_id.clone(),
            user_id: user.user_id.clone(),
            role,
            joined_at: chrono::Utc::now().timestamp(),
        });
        if meta.save().is_err() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "failed to save workspace" })),
            )
                .into_response();
        }
    }
    let _ = get_or_load_store(&st, &ws_id);
    (StatusCode::OK, Json(json!({ "id": ws_id, "name": name }))).into_response()
}

async fn handle_workspaces_invite(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<WorkspaceInviteRequest>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let role = match body.role.as_deref().unwrap_or("member") {
        "admin" => Role::Admin,
        "member" => Role::Member,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "role must be 'admin' or 'member'" })),
            )
                .into_response()
        }
    };
    let mut meta = st.meta.lock();
    let snapshot = meta.data.clone();
    match meta.create_invite(&user.user_id, &body.workspace_id, role) {
        Ok(token) => {
            if meta.save().is_err() {
                meta.data = snapshot;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "failed to save invite" })),
                )
                    .into_response();
            }
            (StatusCode::OK, Json(json!({ "inviteToken": token }))).into_response()
        }
        Err(e) => (StatusCode::FORBIDDEN, Json(json!({ "error": e }))).into_response(),
    }
}

async fn handle_workspaces_accept_invite(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<AcceptInviteRequest>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let mut meta = st.meta.lock();
    let snapshot = meta.data.clone();
    match meta.accept_invite(&body.token, &user.user_id) {
        Ok(ws_id) => {
            if meta.save().is_err() {
                meta.data = snapshot;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "failed to save invite acceptance" })),
                )
                    .into_response();
            }
            (StatusCode::OK, Json(json!({ "workspaceId": ws_id }))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn handle_workspaces_remove_member(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<RemoveMemberRequest>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let mut meta = st.meta.lock();
    let actor_role = meta
        .data
        .memberships
        .iter()
        .find(|m| m.workspace_id == body.workspace_id && m.user_id == user.user_id)
        .map(|m| m.role);
    let target = meta
        .data
        .memberships
        .iter()
        .find(|m| m.workspace_id == body.workspace_id && m.user_id == body.user_id)
        .map(|m| m.role);
    let (Some(actor_role), Some(target_role)) = (actor_role, target) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "membership not found" })),
        )
            .into_response();
    };
    // Archived / deleted workspaces are read-only (dbg10 #3).
    if let Some(ws) = meta.data.workspaces.get(&body.workspace_id) {
        if ws.archived_at.is_some() || ws.deleted_at.is_some() {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Workspace is archived (read-only)" })),
            )
                .into_response();
        }
    }
    let creator_id = meta
        .data
        .workspaces
        .get(&body.workspace_id)
        .map(|w| w.creator_id.clone())
        .unwrap_or_default();
    let mode = meta
        .data
        .workspaces
        .get(&body.workspace_id)
        .map(|w| w.mode)
        .unwrap_or(WorkspaceMode::Personal);
    if let Err(e) = authorize_remove_member(
        mode,
        actor_role,
        target_role,
        creator_id == body.user_id,
    ) {
        let (status, msg) = e.into_http();
        return (status, Json(json!({ "error": msg }))).into_response();
    }
    // Snapshot so a save failure can roll the removal back
    // (dbg10 #6): a 200 with the member still on disk would resurrect
    // them at restart, and a revoked token would come back too.
    let snapshot = meta.data.clone();
    meta.data
        .memberships
        .retain(|m| !(m.workspace_id == body.workspace_id && m.user_id == body.user_id));
    // Revoke the removed user's MCP tokens for this workspace.
    meta.data
        .mcp_tokens
        .retain(|_, r| !(r.user_id == body.user_id && r.workspace_id == body.workspace_id));
    if meta.save().is_err() {
        meta.data = snapshot;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "failed to save workspace members" })),
        )
            .into_response();
    }
    (StatusCode::OK, Json(json!({ "removed": true }))).into_response()
}

async fn handle_workspaces_mcp_token(
    State(st): State<ServerState>,
    auth_user: Option<Extension<AuthUser>>,
    Json(body): Json<McpTokenRequest>,
) -> Response {
    let user = match require_user(&auth_user) { Ok(u) => u, Err(r) => return r };
    let scope = match body.scope.as_deref().unwrap_or("write") {
        "read" => McpScope::Read,
        "write" => McpScope::Write,
        "admin" => McpScope::Admin,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "scope must be read|write|admin" })),
            )
                .into_response()
        }
    };
    let mut meta = st.meta.lock();
    let snapshot = meta.data.clone();
    match meta.issue_mcp_token(
        &user.user_id,
        &body.workspace_id,
        scope,
        body.label.as_deref().unwrap_or("web"),
    ) {
        Ok(token) => {
            if meta.save().is_err() {
                meta.data = snapshot;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "failed to save MCP token" })),
                )
                    .into_response();
            }
            (StatusCode::OK, Json(json!({ "mcpToken": token }))).into_response()
        }
        Err(e) => (StatusCode::FORBIDDEN, Json(json!({ "error": e }))).into_response(),
    }
}

async fn handle_login(
    State(st): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginRequest>,
) -> Response {
    if body.password.len() > 1024 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "密码过长" })),
        )
            .into_response();
    }
    // Lockout key: behind Tailscale Serve every connection arrives from
    // 127.0.0.1, so prefer the tailnet identity header Serve injects;
    // fall back to the TCP peer address for direct connections.
    let trusted_header = addr.ip().is_loopback();
    let client_key = (if trusted_header {
        headers.get("tailscale-user-login")
    } else {
        None
    })
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| addr.ip().to_string());
    // Admission control under one lock hold. Each key tracks
    // (fail_count, locked_until, in_flight): in_flight is taken BEFORE
    // the slow argon2 verify so a concurrent burst cannot slip extra
    // parallel guesses past the cap (TOCTOU), but only a CONFIRMED
    // failure increments fail_count and arms the 60 s lock — counting
    // unverified attempts as failures used to reject simultaneous
    // CORRECT logins from one key with 429. Argon2 itself still runs
    // WITHOUT the lock so it cannot stall the auth guard.
    let is_setup = { st.meta.lock().is_setup() };
    let (locked, stored_user_id, stored_hash) = {
        let mut login_fails = lock_recover(&st.login_fails);
        let now = chrono::Utc::now().timestamp();
        // In-flight caps (16 per key / 32 global) bound parallel
        // guessing only; they are deliberately looser than the
        // failure thresholds (5 / 100) so a burst of legitimate
        // simultaneous logins from one key is not rejected.
        let locked = login_fails
            .get(&client_key)
            .map(|(_, until, flying)| *until > now || *flying >= 16)
            .unwrap_or(false)
            || login_fails
                .get("__global__")
                .map(|(_, until, flying)| *until > now || *flying >= 32)
                .unwrap_or(false);
        if !locked && is_setup {
            if login_fails.len() > 1024 {
                login_fails.retain(|_, (_, until, _)| *until > now - 3600);
            }
            login_fails
                .entry(client_key.clone())
                .or_insert((0, 0, 0))
                .2 += 1;
            // Global backstop: the per-key bucket trusts the
            // Tailscale-User-Login header, so cap in-flight attempts
            // across all keys as well. Argon2's own cost rate-limits
            // real brute force far below this.
            login_fails
                .entry("__global__".to_string())
                .or_insert((0, 0, 0))
                .2 += 1;
        }
        let uname = body.username.trim();
        let (uid, hash) = {
            let meta = st.meta.lock();
            match meta.data.users.values().find(|u| u.username == uname) {
                Some(u) => (Some(u.id.clone()), Some(u.password_hash.clone())),
                None => (None, None),
            }
        };
        (locked, uid, hash)
    };
    if locked {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "失败次数过多，请一分钟后再试" })),
        )
            .into_response();
    }
    if !is_setup {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({ "error": "尚未创建账号" })),
        )
            .into_response();
    }
    let pw = body.password.clone();
    let verified = tokio::task::spawn_blocking(move || {
        // Dummy-hash verify for unknown users keeps timing uniform.
        if crate::meta::verify_argon2(stored_hash.as_deref(), &pw) {
            stored_user_id
        } else {
            None
        }
    })
    .await
    .unwrap_or(None);

    if let Some(user_id) = verified {
        // Release the global in-flight slot and forgive one earlier
        // failure, then clear the key's failure state entirely.
        {
            let mut login_fails = lock_recover(&st.login_fails);
            if let Some(g) = login_fails.get_mut("__global__") {
                g.2 = g.2.saturating_sub(1);
                g.0 = g.0.saturating_sub(1);
            }
            login_fails.remove(&client_key);
        }
        let mut meta = st.meta.lock();
        let token = meta.create_session(&user_id);
        if meta.save().is_err() {
            // Do not leave an unpersisted session behind in memory.
            meta.drop_session(&token);
            return internal_error();
        }
        let mut res = Json(json!({ "ok": true })).into_response();
        if let Ok(v) = session_cookie_header(&token).parse() {
            res.headers_mut().insert(header::SET_COOKIE, v);
        }
        res
    } else {
        // Confirmed failure: release the in-flight slots and count
        // toward the lock (5 per key / 100 global, 60 s).
        let now = chrono::Utc::now().timestamp();
        let mut login_fails = lock_recover(&st.login_fails);
        for (key, threshold) in [(client_key.as_str(), 5u32), ("__global__", 100u32)] {
            let e = login_fails
                .entry(key.to_string())
                .or_insert((0, 0, 0));
            e.2 = e.2.saturating_sub(1);
            e.0 += 1;
            if e.0 >= threshold {
                e.1 = now + 60;
                e.0 = 0;
            }
        }
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "账号或密码不正确" })),
        )
            .into_response()
    }
}

async fn handle_setup(State(st): State<ServerState>, Json(body): Json<LoginRequest>) -> Response {
    if body.password.len() > 1024 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "密码过长" })),
        )
            .into_response();
    }
    let username = body.username.trim().to_string();
    if username.is_empty() || body.password.trim().chars().count() < 8 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "账号不能为空，密码至少 8 位" })),
        )
            .into_response();
    }
    // The stored credential is the exact string; a password whose
    // length only passes because surrounding spaces were ignored at
    // setup could never be retyped reliably at login, and this app
    // has no password reset. Reject padding instead of storing it.
    if body.password != body.password.trim() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "密码首尾不能包含空格" })),
        )
            .into_response();
    }
    {
        let meta = st.meta.lock();
        if meta.is_setup() {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "账号已创建" })),
            )
                .into_response();
        }
    }
    if let Some(expected) = &st.setup_code {
        let now = chrono::Utc::now().timestamp();
        let provided = body.setup_code.as_deref().unwrap_or("");
        // Check-and-count under ONE lock hold: with separate holds a
        // parallel burst of wrong codes all sampled "not locked"
        // before any increment landed (TOCTOU).
        enum SetupCheck {
            Ok,
            Locked,
            Wrong,
        }
        let check = {
            let mut login_fails = lock_recover(&st.login_fails);
            let entry = login_fails
                .entry("__setup__".to_string())
                .or_insert((0, 0, 0));
            if entry.1 > now {
                SetupCheck::Locked
            } else if constant_time_eq(provided.trim(), expected) {
                SetupCheck::Ok
            } else {
                entry.0 += 1;
                if entry.0 >= 5 {
                    entry.1 = now + 60;
                    entry.0 = 0;
                }
                SetupCheck::Wrong
            }
        };
        match check {
            SetupCheck::Ok => {}
            SetupCheck::Locked => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({ "error": "尝试过于频繁，请稍后再试" })),
                )
                    .into_response();
            }
            SetupCheck::Wrong => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "初始化码不正确（见服务器启动日志）" })),
                )
                    .into_response();
            }
        }
    }
    // Create the initial owner (argon2 hashing) in a blocking task.
    // Re-check setup under the meta lock so a parallel setup cannot
    // create a second account.
    let meta_arc = st.meta.clone();
    let env_mcp_token = st.env_mcp_token.clone();
    let uname = username.clone();
    let pw = body.password.clone();
    let created = tokio::task::spawn_blocking(move || {
        // Hash before the Meta lock (dbg2 #1).
        let hash = match crate::meta::hash_password(&pw) {
            Ok(h) => h,
            Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
        };
        let mut meta = meta_arc.lock();
        if meta.is_setup() {
            return Err((StatusCode::FORBIDDEN, "账号已创建".to_string()));
        }
        let snapshot = meta.data.clone();
        let user_id = meta
            .create_initial_owner_with_hash(&uname, &hash)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let token = meta.create_session(&user_id);
        if let Some(ref mcp_tok) = env_mcp_token {
            let _ = meta.ensure_env_mcp_token(mcp_tok, &user_id);
        }
        if meta.save().is_err() {
            // Roll back: a failed setup must not leave the process
            // believing an account exists that disk does not have.
            meta.data = snapshot;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string()));
        }
        Ok(token)
    })
    .await;
    let token = match created {
        Ok(Ok(t)) => t,
        Ok(Err((status, msg))) => {
            return (status, Json(json!({ "error": msg }))).into_response();
        }
        Err(_) => return internal_error(),
    };
    let mut res = Json(json!({ "ok": true })).into_response();
    if let Ok(v) = session_cookie_header(&token).parse() {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

async fn handle_logout(State(st): State<ServerState>, req: Request) -> Response {
    // CSRF guard: a cross-site form POST must not be able to log the user out.
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if origin != format!("http://{}", host) && origin != format!("https://{}", host) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "bad origin" })),
            )
                .into_response();
        }
    }
    if let Some(token) = request_session_token(&req) {
        let mut meta = st.meta.lock();
        let snapshot = meta.data.sessions.clone();
        meta.drop_session(&token);
        if meta.save().is_err() {
            // Restore the session in memory too: do not clear the
            // cookie or claim success for a logout that neither
            // disk nor memory has recorded.
            meta.data.sessions = snapshot;
            return internal_error();
        }
    }
    let mut res = Json(json!({ "ok": true })).into_response();
    if let Ok(v) = format!("{}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0", SESSION_COOKIE).parse() {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

async fn handle_auth_status(State(st): State<ServerState>, req: Request) -> Response {
    let mut meta = st.meta.lock();
    let setup = meta.is_setup();
    let authed_user = if setup {
        request_session_token(&req).and_then(|t| meta.validate_session(&t))
    } else {
        None
    };
    Json(json!({
        "setup": setup,
        "authed": authed_user.is_some(),
        "userId": authed_user.as_ref().map(|(id, _)| id),
        "username": authed_user.map(|(_, u)| u),
    }))
    .into_response()
}


/// Map an MCP tool call to the invoke command + gate-shaped args used
/// by `authorize_invoke`. Returns None for unknown tools.
fn mcp_unknown_message(tool: &str, args: &Value) -> String {
    // Mirror the executor's wording for bad sub-actions so clients
    // see the same errors they did before gate routing existed.
    if matches!(tool, "batch_update_tasks" | "manage_notes") {
        if let Some(action) = args.get("action").and_then(|v| v.as_str()) {
            return format!("Error: Unknown action: {}", action);
        }
    }
    format!("Error: unknown MCP tool '{}'", tool)
}

/// Build the exact argument object the MCP executor will read for
/// `tool` (dbg10 #1): only the keys `execute_tool` reads survive, so
/// the executed payload can never contain a field the gate never saw
/// (aliases like `parent_id`, injected `status`/`completed`/`extra`,
/// or stray `authorId`/`actorId` are dropped here). Whole-object
/// forms (update_task / manage_notes flat updates) reproduce the
/// executor's own normalization; the store's field whitelist is the
/// final check for those.
fn mcp_clean_args(tool: &str, args: &Value) -> Value {
    let get = |k: &str| args.get(k).cloned();
    let mut out = json!({});
    let mut pick = |k: &str| {
        if let Some(v) = get(k) {
            out[k] = v;
        }
    };
    match tool {
        "get_tasks" => {
            for k in ["status", "keyword", "priority", "parentId", "limit"] {
                pick(k);
            }
        }
        "get_task_tree" | "get_gantt_data" | "get_config" | "undo" | "undo_list" => {}
        "create_task" => {
            for k in ["content", "deadline", "startDate", "priority", "notes", "parentId"] {
                pick(k);
            }
        }
        "batch_create_tasks" => pick("tasks"),
        "update_task" => {
            pick("id");
            if let Some(u) = get("updates") {
                out["updates"] = u;
            } else {
                // Flat form: everything except the id, exactly as the
                // executor builds it.
                if let Some(obj) = args.as_object() {
                    for (k, v) in obj {
                        if k != "id" {
                            out[k] = v.clone();
                        }
                    }
                }
            }
        }
        "complete_task" | "delete_task" | "deliver_task" | "confirm_delivery" => pick("id"),
        "return_delivery" => {
            pick("id");
            pick("reason");
        }
        "get_deadline_buckets" => pick("today"),
        "get_weekly_report" => pick("weekId"),
        "manage_notes" => {
            pick("action");
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list");
            match action {
                "create" => {
                    if let Some(obj) = args.as_object() {
                        for (k, v) in obj {
                            if k != "action" {
                                out[k] = v.clone();
                            }
                        }
                    }
                }
                "update" => {
                    pick("id");
                    if let Some(u) = get("updates") {
                        out["updates"] = u;
                    } else if let Some(obj) = args.as_object() {
                        for (k, v) in obj {
                            if k != "action" && k != "id" {
                                out[k] = v.clone();
                            }
                        }
                    }
                }
                "delete" => pick("id"),
                _ => {}
            }
        }
        "search_tasks" => pick("query"),
        "batch_update_tasks" => {
            pick("action");
            pick("ids");
            pick("priority");
        }
        "list_messages" => pick("includeDeleted"),
        "post_message" => {
            pick("body");
            pick("parentId");
        }
        "append_progress" => {
            pick("taskId");
            pick("body");
        }
        _ => return args.clone(),
    }
    out
}

fn mcp_tool_gate_map(tool: &str, args: &Value) -> Option<(String, Value)> {
    let s = |v: (String, Value)| -> (String, Value) { v };
    Some(match tool {
        // The gate args must carry everything the executor will
        // read (dbg10 #1): the gate used to see a subset (e.g. only
        // content/parentId/assignees for create_task) while the
        // executor also read deadline/startDate/priority/notes. The
        // gate checks no rules on those fields, but the two
        // representations must agree so a future rule cannot be
        // bypassed by a field the gate never saw.
        "get_tasks" => {
            let mut q = json!({});
            for k in ["status", "keyword", "priority", "parentId", "limit"] {
                if let Some(v) = args.get(k) { q[k] = v.clone(); }
            }
            s(("tasks_get_all".into(), q))
        }
        "get_task_tree" => s(("tasks_get_all".into(), json!({}))),
        "search_tasks" => {
            s(("tasks_get_all".into(), json!({ "query": args.get("query").cloned().unwrap_or(Value::Null) })))
        }
        "get_deadline_buckets" => {
            s(("near".into(), json!({ "today": args.get("today").cloned().unwrap_or(Value::Null) })))
        }
        "get_gantt_data" => s(("gantt_data".into(), json!({}))),
        "get_weekly_report" => {
            s(("reports_get".into(), json!({ "weekId": args.get("weekId").cloned().unwrap_or(Value::Null) })))
        }
        "get_config" => s(("config_get".into(), json!({}))),
        "create_task" => {
            let mut task = json!({});
            if let Some(c) = args.get("content") { task["content"] = c.clone(); }
            if let Some(v) = args.get("parentId") { task["parentId"] = v.clone(); }
            if let Some(v) = args.get("assignees") { task["assignees"] = v.clone(); }
            if let Some(v) = args.get("deadline") { task["deadline"] = v.clone(); }
            if let Some(v) = args.get("startDate") { task["startDate"] = v.clone(); }
            if let Some(v) = args.get("priority") { task["priority"] = v.clone(); }
            if let Some(v) = args.get("notes") { task["notes"] = v.clone(); }
            s(("tasks_create".into(), json!({ "task": task })))
        }
        "batch_create_tasks" => {
            s(("tasks_batch_create".into(), json!({ "tasks": args.get("tasks").cloned().unwrap_or_else(|| json!([])) })))
        }
        "update_task" => {
            let updates = args.get("updates").cloned().unwrap_or_else(|| {
                let mut flat = args.clone();
                if let Some(o) = flat.as_object_mut() { o.remove("id"); }
                flat
            });
            s(("tasks_update".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null), "updates": updates })))
        }
        "complete_task" => s(("tasks_complete".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null) }))),
        "delete_task" => s(("tasks_delete".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null) }))),
        "undo" => s(("undo_undo".into(), json!({}))),
        "undo_list" => s(("undo_list".into(), json!({}))),
        "manage_notes" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list");
            match action {
                "list" => s(("notes_list".into(), json!({}))),
                "create" => {
                    let mut input = args.clone();
                    if let Some(o) = input.as_object_mut() { o.remove("action"); }
                    s(("notes_create".into(), json!({ "input": input })))
                }
                "update" => {
                    let updates = args.get("updates").cloned().unwrap_or_else(|| {
                        let mut flat = args.clone();
                        if let Some(o) = flat.as_object_mut() { o.remove("action"); o.remove("id"); }
                        flat
                    });
                    s(("notes_update".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null), "updates": updates })))
                }
                "delete" => s(("notes_delete".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null) }))),
                _ => return None,
            }
        }
        "batch_update_tasks" => {
            let ids = args.get("ids").cloned().unwrap_or_else(|| json!([]));
            match args.get("action").and_then(|v| v.as_str()).unwrap_or("") {
                "complete" => s(("tasks_batch_complete".into(), json!({ "ids": ids }))),
                "uncomplete" => s(("tasks_batch_uncomplete".into(), json!({ "ids": ids }))),
                "delete" => s(("tasks_batch_delete".into(), json!({ "ids": ids }))),
                "set_priority" => s(("tasks_batch_set_priority".into(), json!({ "ids": ids, "priority": args.get("priority").cloned().unwrap_or(Value::Null) }))),
                _ => return None,
            }
        }
        "list_messages" => s(("messages_list".into(), json!({ "includeDeleted": args.get("includeDeleted").cloned().unwrap_or(json!(false)) }))),
        "post_message" => s(("messages_post".into(), json!({ "body": args.get("body").cloned().unwrap_or(Value::Null), "parentId": args.get("parentId").cloned().unwrap_or(Value::Null) }))),
        "append_progress" => s(("progress_append".into(), json!({ "taskId": args.get("taskId").cloned().unwrap_or(Value::Null), "body": args.get("body").cloned().unwrap_or(Value::Null) }))),
        "deliver_task" => s(("tasks_deliver".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null) }))),
        "confirm_delivery" => s(("tasks_confirm_delivery".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null) }))),
        "return_delivery" => s(("tasks_return_delivery".into(), json!({ "id": args.get("id").cloned().unwrap_or(Value::Null), "reason": args.get("reason").cloned().unwrap_or(Value::Null) }))),
        _ => return None,
    })
}

async fn handle_mcp(State(st): State<ServerState>, req: Request) -> Response {
    // Bearer tokens are bound to (user, workspace, scope) in meta; the
    // static env/file token is bound to the owner's Personal workspace
    // at startup/setup with Admin scope.
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, rest)| rest.trim().to_string());
    let record = bearer.as_deref().and_then(|tok| {
        let meta = st.meta.lock();
        meta.resolve_mcp_token(tok).cloned()
    });
    let Some(record) = record else {
        let mut res = (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid or missing MCP bearer token" })),
        )
            .into_response();
        if let Ok(v) = "Bearer".parse() {
            res.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
        return res;
    };
    let body = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "failed to read body" })),
            )
                .into_response()
        }
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {}", e) }
            }))
            .into_response()
        }
    };
    if !parsed.is_object() {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "Invalid request: expected a JSON-RPC object (batches are not supported)" }
        }))
        .into_response();
    }
    // Membership is re-checked on every call: a token whose user was
    // removed from the workspace stops working immediately.
    let (mode, role, ws_meta) = {
        let meta = st.meta.lock();
        let m = meta
            .data
            .memberships
            .iter()
            .find(|m| m.user_id == record.user_id && m.workspace_id == record.workspace_id);
        match m {
            Some(m) => {
                let ws = meta.data.workspaces.get(&record.workspace_id).cloned();
                match ws {
                    Some(ws) => (ws.mode, m.role, Some(ws)),
                    None => {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": "workspace no longer exists" })),
                        )
                            .into_response()
                    }
                }
            }
            None => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "token owner is no longer a workspace member" })),
                )
                    .into_response()
            }
        }
    };
    // Route tools/call through the same permission gate as /api/invoke.
    // The gate decision, any proposal write, and the execution all run
    // in ONE spawn_blocking critical section under one store lock
    // (dbg10 #5): the old code authorized, dropped the lock, then
    // re-locked to execute, so a concurrent request could change task
    // hierarchy / delivery state in between.
    let method = parsed
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    // JSON-RPC notifications (a method with no "id") are acknowledged
    // with 202 and no body (dbg5: only a request WITH a method counts
    // as a notification — `{}` without a method falls through to the
    // -32601 allowlist rejection below; an id-less tools/call likewise
    // never reaches the gate/executor, so no side effect is invisible
    // to the caller). This must precede the allowlist: MCP clients send
    // `notifications/initialized` on connect, which is not in the
    // allowlist but is a legitimate notification, not an unknown method.
    if parsed.get("id").is_none() && !method.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    // Non-tools/call methods are an explicit allowlist (dbg10 #2):
    // only initialize / ping / tools/list exist, and they return no
    // workspace data. Anything else is rejected before the executor
    // (handle_rpc also returns -32601 for unknown methods; this is the
    // outer layer). Archived workspaces stay reachable here — these
    // methods expose no workspace data and archived workspaces remain
    // readable by design; deleted workspaces never reach this point
    // because token resolution already returns None for them.
    if method != "tools/call"
        && !matches!(method.as_str(), "initialize" | "ping" | "tools/list")
    {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": parsed.get("id").cloned().unwrap_or(Value::Null),
            "error": { "code": -32601, "message": format!("Method not found: {}", method) }
        }))
        .into_response();
    }
    // The request the executor will see: for tools/call its arguments
    // are replaced by the cleaned allowlist (dbg10 #1), so execution
    // can never see a field the gate never saw. The parsed-injection
    // of authorId/actorId that used to live here is gone: the executor
    // takes authorship from CallerContext, never from arguments.
    let mut rpc_parsed = parsed.clone();
    let mut gate_call: Option<(String, Value)> = None;
    if method == "tools/call" {
        let tool = parsed
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let targs = parsed
            .get("params")
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mapped: Option<(String, Value)> = mcp_tool_gate_map(&tool, &targs);
        match mapped {
            None => {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": parsed.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": mcp_unknown_message(&tool, &targs) }]
                    }
                }))
                .into_response();
            }
            Some((cmd, mut gargs)) => {
                // Collab commands take the actor from the token binding,
                // never from client-supplied arguments. This stamp lives
                // in the gate args (and therefore in any stored
                // proposal), not in the executed payload.
                if let Some(obj) = gargs.as_object_mut() {
                    match cmd.as_str() {
                        "messages_post" | "progress_append" => {
                            obj.insert("authorId".to_string(), json!(record.user_id));
                        }
                        "tasks_deliver" | "tasks_confirm_delivery" | "tasks_return_delivery" => {
                            obj.insert("actorId".to_string(), json!(record.user_id));
                        }
                        _ => {}
                    }
                }
                if let Some(params) = rpc_parsed.get_mut("params") {
                    if let Some(arguments) = params.get_mut("arguments") {
                        *arguments = mcp_clean_args(&tool, &targs);
                    }
                }
                gate_call = Some((cmd, gargs));
            }
        }
    }
    let ws_store = match get_or_load_store(&st, &record.workspace_id) {
        Ok(s) => s,
        Err((status, msg)) => {
            return (status, Json(json!({ "error": msg }))).into_response();
        }
    };
    // The executor enforces scope/archived state itself (defence in
    // depth for direct callers); authorship always comes from the token
    // binding, never from client arguments (dbg5 #1/#2).
    let ctx = crate::mcp::CallerContext {
        user_id: record.user_id.clone(),
        scope: record.scope,
        is_archived: ws_meta.as_ref().map(|w| w.archived_at.is_some()).unwrap_or(false),
    };
    let resp = tokio::task::spawn_blocking(move || {
        let mut store = ws_store.lock();
        let _ = store.refresh_from_disk();
        if let Some((cmd, gargs)) = &gate_call {
            let invoke_ctx = InvokeCtx {
                user_id: record.user_id.clone(),
                username: String::new(),
                workspace_id: record.workspace_id.clone(),
                mode,
                role,
                channel: Channel::Mcp(record.scope),
                expected_version: None,
            };
            let decision = authorize_invoke(
                &invoke_ctx,
                cmd,
                gargs,
                Some(&store.data),
                ws_meta.as_ref(),
            );
            // Destructive MCP operations are persisted as proposals
            // (24h) for web confirmation instead of being executed.
            let decision = match &decision {
                Ok(GateDecision::RequireProposal { .. }) => {
                    let title = format!("MCP destructive op: {cmd}");
                    match store.create_proposal(
                        "ops",
                        &record.user_id,
                        "mcp",
                        &title,
                        vec![json!({ "cmd": cmd, "args": gargs })],
                    ) {
                        Ok(prop) => Ok(GateDecision::RequireProposal {
                            action: cmd.clone(),
                            summary: format!(
                                "Stored as proposal {} - confirm it on the web proposals page within 24h",
                                prop.id
                            ),
                        }),
                        Err(e) => Ok(GateDecision::RequireProposal {
                            action: cmd.clone(),
                            summary: format!(
                                "Requires web confirmation (proposal could not be stored: {e})"
                            ),
                        }),
                    }
                }
                _ => decision,
            };
            match decision {
                Ok(GateDecision::Allow) => {}
                Ok(GateDecision::RequireProposal { summary, .. }) => {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": rpc_parsed.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": format!("Error: {}", summary) }]
                        }
                    }))
                    .into_response();
                }
                Err(e) => {
                    let (_status, msg) = e.into_http();
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": rpc_parsed.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": format!("Error: {}", msg) }]
                        }
                    }))
                    .into_response();
                }
            }
        }
        match crate::mcp::handle_rpc(&mut store, &rpc_parsed, &ctx) {
            Some(value) => Json(value).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        }
    })
    .await;
    match resp {
        Ok(r) => r,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Internal task error: {}", e) })),
        )
            .into_response(),
    }
}

async fn serve_auth_page() -> Html<&'static str> {
    Html(include_str!("auth_page.html"))
}

async fn auth_guard(State(st): State<ServerState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if matches!(
        path.as_str(),
        "/login"
            | "/setup"
            | "/api/login"
            | "/api/setup"
            | "/api/register"
            | "/api/register_invite"
            | "/api/auth_status"
            | "/mcp"
            | "/manifest.webmanifest"
            | "/icon@512.png"
            | "/icon@1024.png"
    ) {
        return next.run(req).await;
    }
    // Scope the lock so the std MutexGuard drops before any .await:
    // holding it across next.run() would make this future !Send.
    let (is_setup, authed_user) = {
        let mut meta = st.meta.lock();
        let is_setup = meta.is_setup();
        let authed_user = if is_setup {
            request_session_token(&req).and_then(|t| meta.validate_session(&t))
        } else {
            None
        };
        (is_setup, authed_user)
    };
    if !is_setup {
        if path.starts_with("/api/") {
            return (
                StatusCode::PRECONDITION_REQUIRED,
                Json(json!({ "error": "setup required" })),
            )
                .into_response();
        }
        return Redirect::to("/setup").into_response();
    }
    if let Some((user_id, username)) = authed_user {
        req.extensions_mut().insert(AuthUser { user_id, username });
        return next.run(req).await;
    }
    if path.starts_with("/api/") {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_user_respects_word_boundaries() {
        // dbg9 #5: @alice must not notify user `al`.
        assert!(mentions_user("hi @alice, welcome", "alice"));
        assert!(!mentions_user("hi @alice, welcome", "al"));
        assert!(mentions_user("see @al", "al"));
        assert!(mentions_user("ping @al!", "al"));
        assert!(!mentions_user("mail me@al.com", "al"));
        assert!(!mentions_user("@al.x here", "al"));
        assert!(mentions_user("@al.x here", "al.x"));
        assert!(!mentions_user("hi", "al"));
        assert!(!mentions_user("hi @al", ""));
    }

    #[test]
    fn mcp_clean_args_drops_fields_the_executor_never_reads() {
        // dbg10 #1: aliases / injected status / spoofed authorship
        // must not reach the executor.
        let args = json!({
            "content": "x", "parentId": "p1", "parent_id": "p2",
            "status": "delivered", "completed": true, "extra": {"a": 1},
            "authorId": "spoof", "deadline": "2026-12-01"
        });
        let cleaned = mcp_clean_args("create_task", &args);
        assert_eq!(cleaned.get("content").and_then(|v| v.as_str()), Some("x"));
        assert_eq!(
            cleaned.get("deadline").and_then(|v| v.as_str()),
            Some("2026-12-01")
        );
        assert_eq!(cleaned.get("parentId").and_then(|v| v.as_str()), Some("p1"));
        for dropped in ["parent_id", "status", "completed", "extra", "authorId"] {
            assert!(cleaned.get(dropped).is_none(), "{dropped} survived cleaning");
        }
    }

    #[test]
    fn mcp_gate_map_forwards_what_the_executor_reads() {
        // dbg10 #1: the gate must see deadline/priority/notes too.
        let args = json!({"content": "x", "deadline": "2026-12-01", "priority": "p0", "notes": "n"});
        let (cmd, gargs) = mcp_tool_gate_map("create_task", &args).unwrap();
        assert_eq!(cmd, "tasks_create");
        assert_eq!(gargs["task"]["deadline"].as_str(), Some("2026-12-01"));
        assert_eq!(gargs["task"]["priority"].as_str(), Some("p0"));
        assert_eq!(gargs["task"]["notes"].as_str(), Some("n"));
    }
}
