use std::collections::HashMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// `#[serde(default)]` only covers a *missing* key; an explicit JSON
/// `null` still fails for Vec/struct fields. This helper treats explicit
/// null the same as missing (dbg3 #2).
pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    Personal,
    Project,
    Squad,
}

impl Default for WorkspaceMode {
    fn default() -> Self {
        Self::Personal
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyTier {
    Standard,
    PrivateE2e,
}

impl Default for PrivacyTier {
    fn default() -> Self {
        Self::Standard
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Owner,
    Pm,
    Admin,
    Member,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    Read,
    Write,
    Admin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Value>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn default_color() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeeklyEntry {
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub completed_at: String,
    #[serde(default)]
    pub level: usize,
    #[serde(default)]
    pub parent_content: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeeklyReport {
    #[serde(default)]
    pub week_id: String,
    #[serde(default)]
    pub start_date: String,
    #[serde(default)]
    pub end_date: String,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub entries: Vec<WeeklyEntry>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default = "default_task_retention", skip_serializing_if = "is_default_task_retention")]
    pub task_retention_days: i64,
    #[serde(default = "default_report_retention", skip_serializing_if = "is_default_report_retention")]
    pub report_retention_weeks: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_plan: bool,
    #[serde(default = "default_theme", skip_serializing_if = "is_default_theme")]
    pub theme: String,
    #[serde(default = "default_language", skip_serializing_if = "is_default_language")]
    pub language: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_scope_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub widget_project_scope_ids: Vec<String>,
    #[serde(default = "default_view", skip_serializing_if = "is_default_view")]
    pub last_view: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub daily_reminder_enabled: bool,
    #[serde(default = "default_reminder_hour", skip_serializing_if = "is_default_reminder_hour")]
    pub daily_reminder_hour: u32,
    #[serde(default = "default_reminder_minute", skip_serializing_if = "is_default_reminder_minute")]
    pub daily_reminder_minute: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_daily_reminder_date: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn is_false(v: &bool) -> bool { !*v }
fn is_default_task_retention(v: &i64) -> bool { *v == default_task_retention() }
fn is_default_report_retention(v: &i64) -> bool { *v == default_report_retention() }
fn is_default_theme(v: &str) -> bool { v == default_theme() }
fn is_default_language(v: &str) -> bool { v == default_language() }
fn is_default_view(v: &str) -> bool { v == default_view() }
fn is_default_reminder_hour(v: &u32) -> bool { *v == default_reminder_hour() }
fn is_default_reminder_minute(v: &u32) -> bool { *v == default_reminder_minute() }

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            task_retention_days: 180,
            report_retention_weeks: 22,
            auto_plan: false,
            theme: "light".to_string(),
            language: default_language(),
            project_scope_ids: vec![],
            widget_project_scope_ids: vec![],
            last_view: "hierarchy".to_string(),
            daily_reminder_enabled: false,
            daily_reminder_hour: 17,
            daily_reminder_minute: 0,
            last_daily_reminder_date: None,
            extra: HashMap::new(),
        }
    }
}

fn default_task_retention() -> i64 { 180 }
fn default_report_retention() -> i64 { 22 }
fn default_theme() -> String { "light".to_string() }
fn default_language() -> String { "auto".to_string() }
fn default_view() -> String { "hierarchy".to_string() }
fn default_reminder_hour() -> u32 { 17 }
fn default_reminder_minute() -> u32 { 0 }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEntry {
    pub id: String,
    pub task_id: String,
    pub author_id: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardMessage {
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    pub author_id: String,
    pub body: String,
    pub created_at: String,
    #[serde(default)]
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEntry {
    pub id: String,
    pub recipient_id: String,
    pub kind: String,
    pub payload: Value,
    pub read: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub id: String,
    pub actor_id: String,
    pub channel: String,
    pub cmd: String,
    pub summary: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewEntry {
    pub id: String,
    pub period_kind: String,
    pub period_id: String,
    pub ledger: Value,
    #[serde(default)]
    pub ai_draft: Option<String>,
    #[serde(default)]
    pub confirmed_by: Option<String>,
    pub created_at: String,
}

/// A pending change set that must be confirmed on the web before it
/// lands: NL-generated task drafts, MCP destructive operations.
/// Stored in the workspace document; expires 24h after creation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalEntry {
    pub id: String,
    /// "nl_tasks" | "ops"
    pub kind: String,
    pub author_id: String,
    /// "web" | "mcp"
    pub channel: String,
    pub title: String,
    /// Operations to apply on confirm: [{cmd, args}] using invoke
    /// command names (store-level subset enforced at apply time).
    pub ops: Vec<Value>,
    /// Human-readable diff lines shown on the confirmation page.
    pub summary: Vec<String>,
    /// "pending" | "confirmed" | "rejected" | "expired"
    pub status: String,
    pub created_at: String,
    pub expires_at: String,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub decided_at: Option<String>,
}

/// One dispatched task (Mode 3). Stored in the dispatching (Project)
/// workspace; the member's copy lives in their personal workspace with
/// extra.dispatchId / extra.dispatchWorkspaceId pointing back here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub deadline: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    pub assignee_id: String,
    pub created_by: String,
    /// "inbox" | "accepted" | "rejected" | "delivered" | "confirmed" | "returned"
    pub status: String,
    /// Suggested ancestor titles in the member's personal workspace,
    /// root-first (母任务、母母任务…).
    #[serde(default)]
    pub suggested_parent_path: Vec<String>,
    #[serde(default)]
    pub member_task_id: Option<String>,
    #[serde(default)]
    pub member_workspace_id: Option<String>,
    #[serde(default)]
    pub reject_reason: Option<String>,
    #[serde(default)]
    pub reschedule: Option<RescheduleRequest>,
    pub created_at: String,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RescheduleRequest {
    pub requested_deadline: String,
    pub reason: String,
    /// "pending" | "approved" | "rejected"
    pub status: String,
    pub requested_at: String,
    #[serde(default)]
    pub decided_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedUndoOp {
    pub id: String,
    pub user_id: String,
    pub entity_kind: String,
    pub entity_id: String,
    pub field: String,
    pub before_value: Value,
    pub expected_after_value: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppData {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub tasks: Vec<Task>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub weekly_reports: Vec<WeeklyReport>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub deleted_weekly_reports: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub notes: Vec<Note>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub config: AppConfig,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
    // Shared-workspace collections: default-empty and skipped when empty so
    // personal-workspace data.json stays byte-compatible with v1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress: Vec<ProgressEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<BoardMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notifications: Vec<NotificationEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit: Vec<AuditEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<ReviewEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_undo: Vec<SharedUndoOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<ProposalEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatches: Vec<DispatchEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_blob: Option<String>,
}

impl Default for AppData {
    fn default() -> Self {
        Self {
            tasks: vec![],
            weekly_reports: vec![],
            deleted_weekly_reports: vec![],
            notes: vec![],
            config: AppConfig::default(),
            progress: vec![],
            messages: vec![],
            notifications: vec![],
            audit: vec![],
            reviews: vec![],
            shared_undo: vec![],
            proposals: vec![],
            dispatches: vec![],
            encrypted_blob: None,
            extra: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoEntry {
    pub action: String,
    pub snapshot: UndoSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UndoSnapshot {
    Tasks(Vec<Task>),
    Notes(Vec<Note>),
    Reports(Vec<WeeklyReport>, Vec<String>),
    Import(AppData),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GanttTask {
    pub id: String,
    pub content: String,
    pub start: String,
    pub end: String,
    pub parent_id: Option<String>,
    pub level: usize,
    pub dfs_order: usize,
    pub urgency: Option<String>,
    pub days_left: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEntry {
    pub id: String,
    pub kind: String,
    pub created_at: String,
    pub task_count: usize,
    pub note_count: usize,
    pub report_count: usize,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreBackupResult {
    pub ok: bool,
    pub restored_from: String,
    pub corrupt_backup_path: Option<String>,
    pub undoable: bool,
    pub task_count: usize,
    pub note_count: usize,
}
