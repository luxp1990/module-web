use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Timelike, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::model::*;

#[cfg(test)]
#[path = "store_audit_tests.rs"]
mod audit_tests;

pub const MAX_TASK_LEVEL: usize = 4;
/// Deep cap for Personal / Squad workspaces (levels 0..=19, twenty tiers).
/// Project workspaces keep MAX_TASK_LEVEL; the Mode-1 member depth rule
/// (levels 4-5) lives in gate.rs and is unaffected by this value.
pub const MAX_TASK_LEVEL_DEEP: usize = 19;
pub const MAX_DAILY_BACKUPS: usize = 10;
pub const MAX_PRE_CHANGE_BACKUPS: usize = 5;

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveBackupMode {
    Normal,
    PreImport,
}

/// Write with 0600 permissions from creation on unix, so task data and
/// backups never sit world-readable between write and chmod.
fn write_bytes_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        // fsync before returning: callers rename the file over the
        // live data/backup, and a crash must not leave it empty.
        f.sync_all()
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        f.write_all(bytes)?;
        // FlushFileBuffers needs a write handle on Windows.
        f.sync_all()
    }
}


/// Multi-user task fields carried in Task.extra (assignees/createdBy/
/// updatedBy). Anything else in extra is still rejected as unknown.
fn validate_task_extra(extra: &HashMap<String, Value>) -> Result<(), String> {
    for (k, v) in extra {
        match k.as_str() {
            "assignees" => {
                let arr = v
                    .as_array()
                    .ok_or_else(|| "invalid type for assignees".to_string())?;
                if arr.len() > 64 || arr.iter().any(|a| !a.is_string()) {
                    return Err("invalid type for assignees".to_string());
                }
            }
            "createdBy" | "updatedBy" | "dispatchId" | "dispatchWorkspaceId" => {
                if !v.is_string() {
                    return Err(format!("invalid type for {k}"));
                }
            }
            "planned" => {
                if !v.is_boolean() {
                    return Err("invalid type for planned".to_string());
                }
            }
            "suggestedParentPath" => {
                let arr = v
                    .as_array()
                    .ok_or_else(|| "invalid type for suggestedParentPath".to_string())?;
                if arr.len() > 16 || arr.iter().any(|a| !a.is_string()) {
                    return Err("invalid type for suggestedParentPath".to_string());
                }
            }
            _ => return Err(format!("unknown task field: {k}")),
        }
    }
    Ok(())
}

pub struct DataStore {
    pub file_path: PathBuf,
    /// Effective nesting cap for this store's workspace (set by the server
    /// from the workspace mode; defaults to the Project cap).
    pub max_task_level: usize,
    pub data: AppData,
    pub undo_stack: Vec<UndoEntry>,
    pub(crate) disk_revision: Option<Vec<u8>>,
    pub(crate) pending_external_sync: bool,
}

impl DataStore {
    pub fn new() -> Self {
        let file_path = Self::resolve_data_path();
        let mut store = Self::for_path(file_path);
        store.load();
        store.pending_external_sync = false;
        store
    }

    pub fn for_path(file_path: PathBuf) -> Self {
        Self {
            file_path,
            max_task_level: MAX_TASK_LEVEL,
            data: AppData::default(),
            undo_stack: Vec::new(),
            disk_revision: None,
            pending_external_sync: false,
        }
    }

    pub fn resolve_data_path() -> PathBuf {
        // Same override as the Node bridge, also useful for isolated diagnostics.
        if let Some(path) = std::env::var_os("MODULE_DATA_PATH").filter(|p| !p.is_empty()) {
            return PathBuf::from(path);
        }
        let appdata = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
        let p1 = appdata.join("task-manager").join("tasks-data.json");
        if p1.exists() {
            return p1;
        }
        let p2 = appdata.join("Module").join("tasks-data.json");
        if p2.exists() {
            return p2;
        }
        p1
    }

    pub fn load(&mut self) {
        // A failed load must not reset data or bless unreadable bytes as a writable revision.
        if let Err(error) = self.refresh_from_disk() {
            log::error!("{}", error);
        }
    }

    pub fn parse_and_validate_app_data(bytes: &[u8]) -> Result<AppData, String> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|e| format!("JSON 格式无效: {}", e))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "数据顶层必须是 JSON 对象".to_string())?;
        if !obj.get("tasks").is_some_and(Value::is_array) {
            return Err("数据缺少有效的 tasks 数组".to_string());
        }
        let data: AppData = serde_json::from_value(value)
            .map_err(|e| format!("数据结构无效: {}", e))?;
        // Load path is permissive (deep cap): per-workspace enforcement
        // happens on mutation paths via DataStore::max_task_level.
        Self::validate_tasks(&data.tasks, MAX_TASK_LEVEL_DEEP)?;
        Ok(data)
    }

    pub fn refresh_from_disk(&mut self) -> Result<(), String> {
        let bytes = match fs::read(&self.file_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.disk_revision.is_none() => return Ok(()),
            Err(e) => return Err(format!("无法读取任务数据（{}），已保留原文件: {}", self.file_path.display(), e)),
        };
        if self.disk_revision.as_ref() != Some(&bytes) {
            let data = Self::parse_and_validate_app_data(&bytes).map_err(|e| {
                format!(
                    "任务数据格式无效（{}），已保留原文件且禁止覆盖，请修复文件或恢复备份: {}",
                    self.file_path.display(),
                    e
                )
            })?;
            self.data = data;
            self.disk_revision = Some(bytes);
            // Old history could overwrite another process's completed work.
            self.undo_stack.clear();
            self.pending_external_sync = true;
        }
        Ok(())
    }

    pub fn check_external_sync(&mut self) -> Result<bool, String> {
        self.refresh_from_disk()?;
        Ok(std::mem::take(&mut self.pending_external_sync))
    }

    pub fn backup_dir_for(file_path: &Path) -> PathBuf {
        let parent = file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("data");
        let safe_stem: String = stem
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let safe_stem = if safe_stem.is_empty() {
            "data".to_string()
        } else {
            safe_stem
        };

        let mut normalized = file_path.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            normalized = normalized.to_lowercase();
        }
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in normalized.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        parent
            .join("backups")
            .join(format!("{}-{:08x}", safe_stem, hash as u32))
    }

    pub fn backup_dir(&self) -> PathBuf {
        Self::backup_dir_for(&self.file_path)
    }

    pub fn validate_backup_id(id: &str) -> Result<&'static str, String> {
        if id.is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || id.contains('\0')
            || id.ends_with(".tmp")
            || !id.ends_with(".json")
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("无效的备份文件名".to_string());
        }

        if let Some(rest) = id.strip_prefix("daily-") {
            if rest.len() > 11
                && rest.as_bytes()[10] == b'_'
                && NaiveDate::parse_from_str(&rest[..10], "%Y-%m-%d").is_ok()
            {
                return Ok("daily");
            }
            return Err("无效的备份文件名".to_string());
        }
        if id.starts_with("pre-import-") {
            return Ok("pre-import");
        }
        if id.starts_with("pre-restore-") {
            return Ok("pre-restore");
        }
        Err("无效的备份文件名".to_string())
    }

    fn backup_sort_key(filename: &str) -> String {
        if let Some(rest) = filename.strip_prefix("daily-") {
            if rest.len() >= 10 {
                return format!("{}{}", rest[..10].replace('-', ""), &rest[10..]);
            }
        }
        if let Some(rest) = filename.strip_prefix("pre-import-") {
            return rest.to_string();
        }
        if let Some(rest) = filename.strip_prefix("pre-restore-") {
            return rest.to_string();
        }
        filename.to_string()
    }

    fn make_backup_filename(kind: &str) -> String {
        let now = Local::now();
        let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed) % 10000;
        let short_id = Uuid::new_v4().simple().to_string();
        let short = &short_id[..6];
        match kind {
            "daily" => format!(
                "daily-{}_{}-{:04}-{}.json",
                now.format("%Y-%m-%d"),
                now.format("%H%M%S%3f"),
                seq,
                short
            ),
            "pre-import" => format!(
                "pre-import-{}_{}-{:04}-{}.json",
                now.format("%Y%m%d"),
                now.format("%H%M%S%3f"),
                seq,
                short
            ),
            _ => format!(
                "pre-restore-{}_{}-{:04}-{}.json",
                now.format("%Y%m%d"),
                now.format("%H%M%S%3f"),
                seq,
                short
            ),
        }
    }

    fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), String> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            target.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
            Uuid::new_v4().simple()
        );
        let tmp_path = parent.join(tmp_name);
        if let Err(e) = write_bytes_0600(&tmp_path, bytes) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        if let Err(e) = fs::rename(&tmp_path, target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        Ok(())
    }

    fn write_backup_bytes(&self, kind: &str, bytes: &[u8]) -> Result<String, String> {
        let dir = self.backup_dir();
        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败: {}", e))?;
        }
        let filename = Self::make_backup_filename(kind);
        let dest = dir.join(&filename);
        Self::atomic_write_bytes(&dest, bytes)
            .map_err(|e| format!("写入自动备份失败: {}", e))?;
        Ok(filename)
    }

    fn rotate_backups_in(dir: &Path) -> Result<(), String> {
        if !dir.exists() {
            return Ok(());
        }
        let mut daily: Vec<String> = Vec::new();
        let mut pre_change: Vec<String> = Vec::new();

        let entries = fs::read_dir(dir).map_err(|e| format!("读取备份目录失败: {}", e))?;
        for entry in entries.flatten() {
            if !entry.path().is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            match Self::validate_backup_id(&name) {
                Ok("daily") => daily.push(name),
                Ok("pre-import") | Ok("pre-restore") => pre_change.push(name),
                _ => {}
            }
        }

        daily.sort_by(|a, b| Self::backup_sort_key(b).cmp(&Self::backup_sort_key(a)));
        for old in daily.into_iter().skip(MAX_DAILY_BACKUPS) {
            let _ = fs::remove_file(dir.join(old));
        }

        pre_change.sort_by(|a, b| Self::backup_sort_key(b).cmp(&Self::backup_sort_key(a)));
        for old in pre_change.into_iter().skip(MAX_PRE_CHANGE_BACKUPS) {
            let _ = fs::remove_file(dir.join(old));
        }

        Ok(())
    }

    fn has_today_daily_backup(dir: &Path, today_prefix: &str) -> Result<bool, String> {
        if !dir.exists() {
            return Ok(false);
        }
        let entries = fs::read_dir(dir).map_err(|e| format!("检查今日备份失败: {}", e))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(today_prefix)
                && Self::validate_backup_id(&name).ok() == Some("daily")
                && fs::read(&path)
                    .ok()
                    .and_then(|bytes| Self::parse_and_validate_app_data(&bytes).ok())
                    .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn maybe_backup_before_save(&self, old_bytes: &[u8], mode: SaveBackupMode) -> Result<(), String> {
        if Self::parse_and_validate_app_data(old_bytes).is_err() {
            return Ok(());
        }
        let dir = self.backup_dir();
        let today_prefix = format!("daily-{}_", Local::now().format("%Y-%m-%d"));
        let has_daily = Self::has_today_daily_backup(&dir, &today_prefix)?;
        if !has_daily {
            self.write_backup_bytes("daily", old_bytes)?;
        }
        if mode == SaveBackupMode::PreImport {
            self.write_backup_bytes("pre-import", old_bytes)?;
        }
        Self::rotate_backups_in(&dir)?;
        Ok(())
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.save_with_mode(SaveBackupMode::Normal)
    }

    fn save_with_mode(&mut self, backup_mode: SaveBackupMode) -> Result<(), String> {
        // A bare filename has parent Some("") — filter it out like
        // backup_dir_for / atomic_write_bytes do (dbg6 #2).
        let parent = self
            .file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // OS locks release on process exit, including crashes. Never unlink the lock file:
        // another process may already hold a handle to it.
        let mut lock_path = self.file_path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_file = fs::OpenOptions::new().read(true).write(true).create(true)
            .open(PathBuf::from(lock_path)).map_err(|e| e.to_string())?;
        lock_file.try_lock().map_err(|_| "另一个进程正在保存任务，请稍后重试".to_string())?;
        let current = match fs::read(&self.file_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        if current != self.disk_revision {
            return Err("任务数据已被其他进程修改，本次保存已取消；请刷新数据或重启程序后再试".to_string());
        }

        if let Some(ref old_bytes) = current {
            self.maybe_backup_before_save(old_bytes, backup_mode)?;
        }

        let content = serde_json::to_string_pretty(&self.data).map_err(|e| e.to_string())?;
        // Reuse atomic_write_bytes for the write + rename step: UUID
        // temp name and cleanup on failure (dbg6 #2). Lock, revision
        // check and backup above are untouched.
        Self::atomic_write_bytes(&self.file_path, content.as_bytes())?;
        self.disk_revision = Some(content.into_bytes());
        Ok(())
    }

    pub fn push_undo(&mut self, action: &str) {
        self.push_snapshot(action, UndoSnapshot::Tasks(self.data.tasks.clone()));
    }

    fn push_snapshot(&mut self, action: &str, snapshot: UndoSnapshot) {
        self.undo_stack.push(UndoEntry {
            action: action.to_string(),
            snapshot,
        });
        if self.undo_stack.len() > 30 {
            self.undo_stack.remove(0);
        }
    }

    pub fn undo(&mut self) -> Result<String, String> {
        let entry = self.undo_stack.last().cloned().ok_or("No actions to undo")?;
        let before = self.data.clone();
        match entry.snapshot {
            UndoSnapshot::Tasks(tasks) => self.data.tasks = tasks,
            UndoSnapshot::Notes(notes) => self.data.notes = notes,
            UndoSnapshot::Reports(reports, deleted) => {
                self.data.weekly_reports = reports;
                self.data.deleted_weekly_reports = deleted;
            }
            UndoSnapshot::Import(mut data) => {
                data.config = self.data.config.clone();
                self.data = data;
            }
        }
        if let Err(e) = self.save() {
            self.data = before;
            return Err(e);
        }
        self.undo_stack.pop();
        Ok(entry.action)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
    }

    pub fn undo_list(&self) -> Vec<String> {
        self.undo_stack.iter().map(|e| e.action.clone()).collect()
    }

    fn transaction<T>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        self.transaction_with_mode(SaveBackupMode::Normal, operation)
    }

    fn transaction_with_mode<T>(&mut self, backup_mode: SaveBackupMode, operation: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let before = self.data.clone();
        let history = self.undo_stack.clone();
        let result = operation(self).and_then(|value| self.save_with_mode(backup_mode).map(|()| value));
        match result {
            Ok(result) => Ok(result),
            Err(error) => { self.data = before; self.undo_stack = history; Err(error) }
        }
    }

    pub fn create_task(&mut self, task: Task) -> Result<Task, String> {
        self.transaction(|store| store.create_task_inner(task))
    }

    pub fn batch_create_tasks(&mut self, tasks: Vec<Task>) -> Result<Vec<Task>, String> {
        self.transaction(|store| store.batch_create_tasks_inner(tasks))
    }

    pub fn update_task(&mut self, id: &str, updates: Value) -> Result<Task, String> {
        self.transaction(|store| store.update_task_inner(id, updates))
    }

    pub fn complete_task(&mut self, id: &str) -> Result<(Task, Vec<Task>), String> {
        self.transaction(|store| store.complete_task_inner(id))
    }

    pub fn uncomplete_task(&mut self, id: &str) -> Result<Task, String> {
        self.transaction(|store| store.uncomplete_task_inner(id))
    }

    pub fn delete_task(&mut self, id: &str) -> Result<Vec<String>, String> {
        self.transaction(|store| store.delete_task_inner(id))
    }

    pub fn batch_complete_tasks(&mut self, ids: Vec<String>) -> Result<Vec<String>, String> {
        // A batch that can match nothing must not push an undo snapshot
        // or rewrite the data file.
        if !ids.iter().any(|id| self.get_task(id).is_some_and(|t| !t.completed)) {
            return Ok(Vec::new());
        }
        self.transaction(|store| store.batch_complete_tasks_inner(ids))
    }

    pub fn batch_uncomplete_tasks(&mut self, ids: Vec<String>) -> Result<Vec<String>, String> {
        if !ids.iter().any(|id| self.get_task(id).is_some_and(|t| t.completed)) {
            return Ok(Vec::new());
        }
        self.transaction(|store| store.batch_uncomplete_tasks_inner(ids))
    }

    pub fn batch_delete_tasks(&mut self, ids: Vec<String>) -> Result<usize, String> {
        if !ids.iter().any(|id| self.get_task(id).is_some()) {
            return Ok(0);
        }
        self.transaction(|store| store.batch_delete_tasks_inner(ids))
    }

    pub fn batch_set_priority(&mut self, ids: Vec<String>, priority: Option<&str>) -> Result<usize, String> {
        let canonical = match priority {
            None => None,
            Some(s) => match Self::canonical_priority(s) {
                Some(p) => Some(p),
                None => return Err("优先级必须是 p0、p1 或 p2".to_string()),
            },
        };
        if !ids.iter().any(|id| self.get_task(id).is_some()) {
            return Ok(0);
        }
        self.transaction(|store| store.batch_set_priority_inner(ids, canonical))
    }

    pub fn reorder_tasks(&mut self, items: Vec<Value>) -> Result<bool, String> {
        self.transaction(|store| store.reorder_tasks_inner(items))
    }

    pub fn cleanup_tasks(&mut self) -> Result<usize, String> {
        // A no-op cleanup must not rewrite the data file (the
        // transaction saves on Ok), so decide before opening it.
        match self.cleanup_plan()? {
            None => Ok(0),
            Some(plan) if !plan.2 => Ok(0),
            _ => self.transaction(|store| store.cleanup_tasks_inner()),
        }
    }

    pub fn generate_report(&mut self, week_id: &str) -> Result<WeeklyReport, String> {
        self.transaction(|store| store.generate_report_inner(week_id))
    }

    pub fn update_report(&mut self, week_id: &str, updates: Value) -> Result<WeeklyReport, String> {
        self.transaction(|store| store.update_report_inner(week_id, updates))
    }

    pub fn delete_report(&mut self, week_id: &str) -> Result<bool, String> {
        self.transaction(|store| store.delete_report_inner(week_id))
    }

    pub fn create_note(&mut self, input: Value) -> Result<Note, String> {
        self.transaction(|store| store.create_note_inner(input))
    }

    pub fn update_note(&mut self, id: &str, updates: Value) -> Result<Note, String> {
        self.transaction(|store| store.update_note_inner(id, updates))
    }

    pub fn delete_note(&mut self, id: &str) -> Result<bool, String> {
        self.transaction(|store| store.delete_note_inner(id))
    }

    pub fn reorder_notes(&mut self, items: Vec<Value>) -> Result<bool, String> {
        self.transaction(|store| store.reorder_notes_inner(items))
    }

    pub fn update_config(&mut self, updates: Value) -> Result<AppConfig, String> {
        self.transaction(|store| store.update_config_inner(updates))
    }

    pub fn import_snapshot(&mut self, snapshot: Value, mode: &str) -> Result<Value, String> {
        let backup_mode = if mode != "merge" {
            SaveBackupMode::PreImport
        } else {
            SaveBackupMode::Normal
        };
        self.transaction_with_mode(backup_mode, |store| store.import_snapshot_inner(snapshot, mode))
    }

    // ==================== Task Queries ====================
    pub fn get_all_tasks(&self) -> Vec<Task> {
        self.data.tasks.clone()
    }

    pub fn get_active_tasks(&self) -> Vec<Task> {
        self.data.tasks.iter().filter(|t| !t.completed).cloned().collect()
    }

    pub fn get_completed_tasks(&self) -> Vec<Task> {
        self.data.tasks.iter().filter(|t| t.completed).cloned().collect()
    }

    pub fn get_task(&self, id: &str) -> Option<&Task> {
        self.data.tasks.iter().find(|t| t.id == id)
    }

    // Validate the proposed tree before changing live state or the undo stack.
    /// IDs are interpolated into HTML attributes by the frontend, so only
    /// a conservative charset is allowed (UUIDs and simple slugs qualify).
    /// Priorities are a closed set in every UI; anything else arriving
    /// via API/MCP/import is dropped so it can never be rendered raw.
    /// Strict `YYYY-Www` shape (e.g. 2026-W07), checked by hand.
    fn valid_week_id(id: &str) -> bool {
        let b = id.as_bytes();
        b.len() == 8
            && b[0..4].iter().all(|c| c.is_ascii_digit())
            && b[4] == b'-'
            && b[5] == b'W'
            && b[6..8].iter().all(|c| c.is_ascii_digit())
    }

    fn valid_priority(v: &str) -> Option<String> {
        match v {
            "p0" | "p1" | "p2" => Some(v.to_string()),
            _ => None,
        }
    }

    pub(crate) fn canonical_priority(v: &str) -> Option<String> {
        match v.to_ascii_lowercase().as_str() {
            "p0" => Some("p0".to_string()),
            "p1" => Some("p1".to_string()),
            "p2" => Some("p2".to_string()),
            _ => None,
        }
    }

    fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    fn validate_tasks(tasks: &[Task], max_level: usize) -> Result<(), String> {
        let mut by_id = HashMap::new();
        for task in tasks {
            if task.id.trim().is_empty() || by_id.insert(task.id.as_str(), task).is_some() {
                return Err("任务 ID 为空或重复".to_string());
            }
        }
        for task in tasks {
            let mut visited = HashSet::from([task.id.as_str()]);
            let mut parent_id = task.parent_id.as_deref();
            let mut level = 0;
            while let Some(pid) = parent_id {
                if !visited.insert(pid) {
                    return Err("任务层级存在循环引用".to_string());
                }
                let parent = by_id.get(pid).ok_or("父任务不存在")?;
                if !task.completed && parent.completed {
                    return Err("未完成任务不能隶属于已完成任务，请先恢复父任务".to_string());
                }
                level += 1;
                parent_id = parent.parent_id.as_deref();
            }
            if !task.completed && level > max_level {
                return Err(format!("此操作会导致任务层级超过{}层限制", max_level + 1));
            }
        }
        Ok(())
    }

    // ==================== Hierarchy & Depth ====================
    pub fn compute_level(&self, task: &Task) -> usize {
        let mut level = 0;
        let mut cur_pid = task.parent_id.as_deref();
        let mut visited = HashSet::new();
        visited.insert(task.id.as_str());

        while let Some(pid) = cur_pid {
            if visited.contains(pid) {
                break;
            }
            visited.insert(pid);
            level += 1;
            if let Some(parent) = self.get_task(pid) {
                cur_pid = parent.parent_id.as_deref();
            } else {
                break;
            }
        }
        level
    }

    pub fn get_subtree_max_depth(&self, task_id: &str) -> usize {
        let mut visited = HashSet::new();
        visited.insert(task_id.to_string());
        self.get_subtree_max_depth_inner(task_id, &mut visited)
    }

    fn get_subtree_max_depth_inner(&self, task_id: &str, visited: &mut HashSet<String>) -> usize {
        let children: Vec<&Task> = self.data.tasks.iter()
            .filter(|t| t.parent_id.as_deref() == Some(task_id) && !t.completed)
            .collect();

        if children.is_empty() {
            return 1;
        }

        let mut max = 1;
        for c in children {
            if visited.contains(&c.id) {
                continue;
            }
            visited.insert(c.id.clone());
            let d = self.get_subtree_max_depth_inner(&c.id, visited);
            if d + 1 > max {
                max = d + 1;
            }
        }
        max
    }

    // ==================== AutoPlan Propagation ====================
    pub fn propagate_dates_to_ancestors(&mut self, start_id: &str, skip_start_id: bool) {
        self.propagate_dates_from_seeds(vec![(start_id.to_string(), skip_start_id)]);
    }

    fn merge_date_range(
        min_start: &mut Option<String>,
        max_deadline: &mut Option<String>,
        sd: Option<&str>,
        dl: Option<&str>,
    ) {
        if let Some(s) = sd {
            if min_start.as_deref().is_none_or(|cur| s < cur) {
                *min_start = Some(s.to_string());
            }
        }
        if let Some(d) = dl {
            if max_deadline.as_deref().is_none_or(|cur| d > cur) {
                *max_deadline = Some(d.to_string());
            }
        }
    }

    fn propagate_dates_from_seeds(&mut self, seeds: Vec<(String, bool)>) {
        if !self.data.config.auto_plan || seeds.is_empty() || self.data.tasks.is_empty() {
            return;
        }

        let n = self.data.tasks.len();
        let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(n);
        for (i, t) in self.data.tasks.iter().enumerate() {
            id_to_idx.insert(t.id.clone(), i);
        }

        let mut parent_idx: Vec<Option<usize>> = vec![None; n];
        let mut active_children: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, t) in self.data.tasks.iter().enumerate() {
            if let Some(ref pid) = t.parent_id {
                if let Some(&p) = id_to_idx.get(pid) {
                    parent_idx[i] = Some(p);
                    if !t.completed {
                        active_children[p].push(i);
                    }
                }
            }
        }

        let mut affected_set: HashSet<usize> = HashSet::new();
        for (seed_id, skip_self) in seeds {
            let mut cur = id_to_idx.get(&seed_id).copied();
            if skip_self {
                cur = cur.and_then(|i| parent_idx[i]);
            }
            while let Some(idx) = cur {
                if !affected_set.insert(idx) {
                    break;
                }
                cur = parent_idx[idx];
            }
        }

        if affected_set.is_empty() {
            return;
        }

        let mut depth: Vec<Option<usize>> = vec![None; n];
        let mut affected_list: Vec<usize> = affected_set.into_iter().collect();
        for &start in &affected_list {
            if depth[start].is_some() {
                continue;
            }
            let mut chain = Vec::new();
            let mut cur = Some(start);
            let mut guard = 0usize;
            let mut base_depth = 0usize;
            while let Some(idx) = cur {
                if let Some(d) = depth[idx] {
                    base_depth = d + 1;
                    break;
                }
                if guard >= n {
                    break;
                }
                chain.push(idx);
                cur = parent_idx[idx];
                guard += 1;
            }
            for (offset, &idx) in chain.iter().rev().enumerate() {
                depth[idx] = Some(base_depth + offset);
            }
        }

        affected_list.sort_by(|&a, &b| depth[b].unwrap_or(0).cmp(&depth[a].unwrap_or(0)));

        // Memoized active subtree (min_start, max_deadline) including the node itself once finalized.
        let mut memo: Vec<Option<(Option<String>, Option<String>)>> = vec![None; n];

        for u in affected_list {
            if active_children[u].is_empty() {
                continue;
            }

            let mut desc_min: Option<String> = None;
            let mut desc_max: Option<String> = None;

            for &child in &active_children[u] {
                if memo[child].is_none() {
                    let mut post_stack: Vec<(usize, bool)> = vec![(child, false)];
                    let mut seen: HashSet<usize> = HashSet::new();
                    while let Some((v, ready)) = post_stack.pop() {
                        if memo[v].is_some() {
                            continue;
                        }
                        if ready {
                            let mut ms = self.data.tasks[v].start_date.clone();
                            let mut md = self.data.tasks[v].deadline.clone();
                            for &gc in &active_children[v] {
                                if let Some((ref cms, ref cmd)) = memo[gc] {
                                    Self::merge_date_range(&mut ms, &mut md, cms.as_deref(), cmd.as_deref());
                                }
                            }
                            memo[v] = Some((ms, md));
                        } else if seen.insert(v) {
                            post_stack.push((v, true));
                            for &gc in &active_children[v] {
                                if memo[gc].is_none() {
                                    post_stack.push((gc, false));
                                }
                            }
                        }
                    }
                }
                if let Some((ref cms, ref cmd)) = memo[child] {
                    Self::merge_date_range(&mut desc_min, &mut desc_max, cms.as_deref(), cmd.as_deref());
                }
            }

            if let Some(ref ms) = desc_min {
                if self.data.tasks[u].start_date.as_ref() != Some(ms) {
                    self.data.tasks[u].start_date = Some(ms.clone());
                }
            }
            if let Some(ref md) = desc_max {
                if self.data.tasks[u].deadline.as_ref() != Some(md) {
                    self.data.tasks[u].deadline = Some(md.clone());
                }
            }

            let mut self_min = self.data.tasks[u].start_date.clone();
            let mut self_max = self.data.tasks[u].deadline.clone();
            Self::merge_date_range(&mut self_min, &mut self_max, desc_min.as_deref(), desc_max.as_deref());
            memo[u] = Some((self_min, self_max));
        }
    }

    // ==================== Task Mutations ====================
    pub(crate) fn normalize_task_date(raw: &str, field_is_deadline: bool) -> Result<Option<String>, String> {
        let err = || {
            if field_is_deadline {
                "截止日期格式无效，应为 YYYY-MM-DD".to_string()
            } else {
                "开始日期格式无效，应为 YYYY-MM-DD".to_string()
            }
        };
        let s = raw.trim();
        if s.is_empty() {
            return Ok(None);
        }
        let bytes = s.as_bytes();
        if bytes.len() < 10
            || !bytes[0..4].iter().all(|b| b.is_ascii_digit())
            || bytes[4] != b'-'
            || !bytes[5..7].iter().all(|b| b.is_ascii_digit())
            || bytes[7] != b'-'
            || !bytes[8..10].iter().all(|b| b.is_ascii_digit())
        {
            return Err(err());
        }
        if chrono::NaiveDate::parse_from_str(&s[..10], "%Y-%m-%d").is_err() {
            return Err(err());
        }
        let rest = &s[10..];
        if rest.is_empty() {
            return Ok(Some(s[..10].to_string()));
        }
        let rb = rest.as_bytes();
        if (rb.len() != 6 && rb.len() != 9)
            || (rb[0] != b'T' && rb[0] != b't')
            || !rb[1].is_ascii_digit()
            || !rb[2].is_ascii_digit()
            || rb[3] != b':'
            || !rb[4].is_ascii_digit()
            || !rb[5].is_ascii_digit()
        {
            return Err(err());
        }
        let hh = (rb[1] - b'0') * 10 + (rb[2] - b'0');
        let mm = (rb[4] - b'0') * 10 + (rb[5] - b'0');
        if hh > 23 || mm > 59 {
            return Err(err());
        }
        if rb.len() == 9 {
            if rb[6] != b':' || !rb[7].is_ascii_digit() || !rb[8].is_ascii_digit() {
                return Err(err());
            }
            let ss = (rb[7] - b'0') * 10 + (rb[8] - b'0');
            if ss > 59 {
                return Err(err());
            }
        }
        Ok(Some(s.to_string()))
    }

    fn create_task_inner(&mut self, mut task: Task) -> Result<Task, String> {
        if task.id.is_empty() {
            task.id = Uuid::new_v4().to_string();
        }
        if !Self::valid_id(&task.id) {
            return Err("任务 ID 包含非法字符".to_string());
        }
        if task.content.trim().is_empty() { return Err("任务内容不能为空".into()); }

        task.priority = match task.priority.take() {
            None => None,
            Some(s) => match Self::canonical_priority(&s) {
                Some(p) => Some(p),
                None => return Err("优先级必须是 p0、p1 或 p2".to_string()),
            },
        };
        validate_task_extra(&task.extra)?;
        if let Some(ref v) = task.order {
            if !v.as_f64().map_or(false, |f| f.is_finite()) {
                return Err("invalid type for order".to_string());
            }
        }
        task.deadline = match task.deadline.take() {
            None => None,
            Some(s) => Self::normalize_task_date(&s, true)?,
        };
        task.start_date = match task.start_date.take() {
            None => None,
            Some(s) => Self::normalize_task_date(&s, false)?,
        };

        // Validate hierarchy limit
        if let Some(ref pid) = task.parent_id {
            if let Some(parent) = self.get_task(pid) {
                let p_level = self.compute_level(parent);
                if p_level >= self.max_task_level {
                    return Err(format!("Cannot add child task: maximum nesting level ({}) reached", self.max_task_level + 1));
                }
            }
        }

        let now = Utc::now().to_rfc3339();
        if task.created_at.is_none() {
            task.created_at = Some(now.clone());
        }
        task.updated_at = Some(now);
        task.completed = false;
        task.completed_at = None;
        // Delivery state must start empty (ag1212 #1, same rule batch
        // create already enforces): a create payload carrying
        // status="delivered" would skip the two-step delivery flow.
        // Other kanban statuses (todo/progress/...) pass through.
        if task.status.as_deref() == Some("delivered") {
            task.status = None;
        }

        let task_id = task.id.clone();
        self.push_undo("创建任务");
        self.data.tasks.push(task.clone());
        Self::validate_tasks(&self.data.tasks, self.max_task_level)?;

        if self.data.config.auto_plan {
            self.propagate_dates_to_ancestors(&task_id, false);
        }

        Ok(task)
    }

    fn batch_create_tasks_inner(&mut self, mut tasks: Vec<Task>) -> Result<Vec<Task>, String> {
        // ag1212: bound batch size so one call cannot balloon the data
        // file / undo snapshot without limit (MCP caps tighter at 500).
        if tasks.len() > 5000 {
            return Err("批量创建一次最多 5000 个任务".to_string());
        }
        // Pre-validate every item before push_undo so a bad item rejects
        // the whole batch with zero trace.
        for t in &mut tasks {
            if !t.id.is_empty() && !Self::valid_id(&t.id) {
                return Err("任务 ID 包含非法字符".to_string());
            }
            if t.content.trim().is_empty() { return Err("任务内容不能为空".into()); }
            t.priority = match t.priority.take() {
                None => None,
                Some(s) => match Self::canonical_priority(&s) {
                    Some(p) => Some(p),
                    None => return Err("优先级必须是 p0、p1 或 p2".to_string()),
                },
            };
            validate_task_extra(&t.extra)?;
            if let Some(ref v) = t.order {
                if !v.as_f64().map_or(false, |f| f.is_finite()) {
                    return Err("invalid type for order".to_string());
                }
            }
            t.deadline = match t.deadline.take() {
                None => None,
                Some(s) => Self::normalize_task_date(&s, true)?,
            };
            t.start_date = match t.start_date.take() {
                None => None,
                Some(s) => Self::normalize_task_date(&s, false)?,
            };
        }

        let mut created = Vec::new();
        self.push_undo("批量创建任务");
        let now = Utc::now().to_rfc3339();

        for mut t in tasks {
            if t.id.is_empty() {
                t.id = Uuid::new_v4().to_string();
            }
            if t.created_at.is_none() {
                t.created_at = Some(now.clone());
            }
            t.updated_at = Some(now.clone());
            t.completed = false;
            t.completed_at = None;
            // Delivery state must start empty: a batch payload carrying
            // status "delivered" would otherwise skip the two-step
            // delivery flow (dbg5 #4).
            t.status = None;
            created.push(t.clone());
            self.data.tasks.push(t);
        }

        Self::validate_tasks(&self.data.tasks, self.max_task_level)?;
        if self.data.config.auto_plan {
            let seeds: Vec<(String, bool)> = created.iter().map(|t| (t.id.clone(), false)).collect();
            self.propagate_dates_from_seeds(seeds);
        }

        Ok(created)
    }

    fn update_task_inner(&mut self, id: &str, updates: Value) -> Result<Task, String> {
        let task_idx = self.data.tasks.iter().position(|t| t.id == id).ok_or_else(|| "Task not found".to_string())?;
        let Value::Object(map) = updates else {
            return Err("updates must be an object".to_string());
        };

        let mut normalized_deadline: Option<Option<String>> = None;
        let mut normalized_start_date: Option<Option<String>> = None;

        // Phase 1: validate every field before push_undo or any mutation.
        for (k, v) in &map {
            match k.as_str() {
                "content" => {
                    if !v.is_string() {
                        return Err("invalid type for content".to_string());
                    }
                }
                "notes" => {
                    if !v.is_string() && !v.is_null() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "deadline" => {
                    if v.is_null() {
                        normalized_deadline = Some(None);
                    } else if let Some(s) = v.as_str() {
                        normalized_deadline = Some(Self::normalize_task_date(s, true)?);
                    } else {
                        return Err("invalid type for deadline".to_string());
                    }
                }
                "startDate" => {
                    if v.is_null() {
                        normalized_start_date = Some(None);
                    } else if let Some(s) = v.as_str() {
                        normalized_start_date = Some(Self::normalize_task_date(s, false)?);
                    } else {
                        return Err("invalid type for startDate".to_string());
                    }
                }
                "priority" => {
                    if v.is_null() {
                        // clears priority
                    } else if let Some(s) = v.as_str() {
                        if Self::canonical_priority(s).is_none() {
                            return Err("优先级必须是 p0、p1 或 p2".to_string());
                        }
                    } else {
                        return Err("invalid type for priority".to_string());
                    }
                }
                "order" => {
                    if !v.is_null() && !v.as_f64().map_or(false, |f| f.is_finite()) {
                        return Err("invalid type for order".to_string());
                    }
                }
                "parentId" => {
                    if !v.is_string() && !v.is_null() {
                        return Err("invalid type for parentId".to_string());
                    }
                }
                "assignees" => {
                    let arr = v
                        .as_array()
                        .ok_or_else(|| "invalid type for assignees".to_string())?;
                    if arr.len() > 64 || arr.iter().any(|a| !a.is_string()) {
                        return Err("invalid type for assignees".to_string());
                    }
                }
                "createdBy" | "updatedBy" | "dispatchId" | "dispatchWorkspaceId" => {
                    if !v.is_string() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "planned" => {
                    if !v.is_boolean() {
                        return Err("invalid type for planned".to_string());
                    }
                }
                "suggestedParentPath" => {
                    // Same rule as validate_task_extra on the create
                    // path (<= 16, all strings) — the update path used
                    // to accept any array (dbg6 #1).
                    let arr = v
                        .as_array()
                        .ok_or_else(|| "invalid type for suggestedParentPath".to_string())?;
                    if arr.len() > 16 || arr.iter().any(|a| !a.is_string()) {
                        return Err("invalid type for suggestedParentPath".to_string());
                    }
                }
                "id" | "completed" | "completedAt" | "createdAt" | "updatedAt" => {}
                _ => {
                    return Err(format!("unknown task field: {k}"));
                }
            }
        }

        // Phase 2: push undo and apply pre-validated updates.
        self.push_undo("更新任务");

        let old_parent = self.data.tasks[task_idx].parent_id.clone();
        let mut new_parent_changed = false;

        {
            let task = &mut self.data.tasks[task_idx];
            for (k, v) in map {
                match k.as_str() {
                    "content" => if let Some(s) = v.as_str() { task.content = s.to_string(); },
                    "notes" => task.notes = v.as_str().map(|s| s.to_string()),
                    "deadline" => {
                        if let Some(val) = normalized_deadline.take() {
                            task.deadline = val;
                        }
                    }
                    "startDate" => {
                        if let Some(val) = normalized_start_date.take() {
                            task.start_date = val;
                        }
                    }
                    "priority" => {
                        if v.is_null() {
                            task.priority = None;
                        } else if let Some(p) = v.as_str().and_then(Self::canonical_priority) {
                            task.priority = Some(p);
                        }
                    }
                    "order" => {
                        task.order = if v.is_null() { None } else { Some(v.clone()) };
                    }
                    "parentId" => {
                        // null and "" both detach (reorder_tasks
                        // treats "" as detach).
                        let np = if v.is_null() {
                            Some(None)
                        } else {
                            v.as_str().map(|s| {
                                if s.is_empty() {
                                    None
                                } else {
                                    Some(s.to_string())
                                }
                            })
                        };
                        if let Some(np) = np {
                            if np != task.parent_id {
                                task.parent_id = np;
                                new_parent_changed = true;
                            }
                        }
                    }
                    "assignees" | "updatedBy" | "dispatchId" | "dispatchWorkspaceId"
                    | "planned" | "suggestedParentPath" => {
                        task.extra.insert(k.clone(), v.clone());
                    }
                    // createdBy is immutable once stamped.
                    "createdBy" => {
                        task.extra.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    "id" | "completed" | "completedAt" | "createdAt" | "updatedAt" => {},
                    _ => {}
                }
            }
            task.updated_at = Some(Utc::now().to_rfc3339());
        }

        Self::validate_tasks(&self.data.tasks, self.max_task_level)?;
        if self.data.tasks[task_idx].content.trim().is_empty() { return Err("任务内容不能为空".into()); }
        if self.data.config.auto_plan {
            let mut seeds = vec![(id.to_string(), true)];
            if new_parent_changed {
                if let Some(ref op) = old_parent {
                    seeds.push((op.clone(), false));
                }
            }
            self.propagate_dates_from_seeds(seeds);
        }

        Ok(self.data.tasks[task_idx].clone())
    }

    fn complete_task_inner(&mut self, id: &str) -> Result<(Task, Vec<Task>), String> {
        let task_idx = self.data.tasks.iter().position(|t| t.id == id).ok_or_else(|| "Task not found".to_string())?;
        self.push_undo("完成任务");

        let now = Utc::now().to_rfc3339();
        self.data.tasks[task_idx].completed = true;
        self.data.tasks[task_idx].completed_at = Some(now.clone());
        self.data.tasks[task_idx].updated_at = Some(now.clone());

        let target_task = self.data.tasks[task_idx].clone();

        // Cascade complete descendants
        let mut affected = Vec::new();
        let mut queue = vec![id.to_string()];
        while let Some(pid) = queue.pop() {
            let child_ids: Vec<String> = self.data.tasks.iter()
                .filter(|t| t.parent_id.as_deref() == Some(&pid) && !t.completed)
                .map(|t| t.id.clone())
                .collect();

            for cid in child_ids {
                if let Some(t) = self.data.tasks.iter_mut().find(|t| t.id == cid) {
                    t.completed = true;
                    t.completed_at = Some(now.clone());
                    t.updated_at = Some(now.clone());
                    affected.push(t.clone());
                }
                queue.push(cid);
            }
        }

        if self.data.config.auto_plan {
            if let Some(ref pid) = target_task.parent_id {
                self.propagate_dates_to_ancestors(pid, false);
            }
        }

        Ok((target_task, affected))
    }

    fn uncomplete_task_inner(&mut self, id: &str) -> Result<Task, String> {
        let task_idx = self.data.tasks.iter().position(|t| t.id == id).ok_or_else(|| "Task not found".to_string())?;
        self.push_undo("恢复任务");

        let old_parent_id = self.data.tasks[task_idx].parent_id.clone();
        let now = Utc::now().to_rfc3339();

        // 自动剥离已完成父级
        let mut detached_from_parent = false;
        if let Some(ref opid) = old_parent_id {
            if let Some(parent) = self.data.tasks.iter().find(|t| t.id == *opid) {
                if parent.completed {
                    let prefix = format!("[原属: {}] ", parent.content);
                    let task = &mut self.data.tasks[task_idx];
                    if !task.content.starts_with(&prefix) {
                        task.content = format!("{}{}", prefix, task.content);
                    }
                    task.parent_id = None;
                    detached_from_parent = true;
                }
            }
        }

        let task = &mut self.data.tasks[task_idx];
        task.completed = false;
        task.completed_at = None;
        task.updated_at = Some(now);

        let res_task = task.clone();
        Self::validate_tasks(&self.data.tasks, self.max_task_level)?;

        if self.data.config.auto_plan {
            self.propagate_dates_to_ancestors(id, false);
            if detached_from_parent {
                if let Some(ref opid) = old_parent_id {
                    self.propagate_dates_to_ancestors(opid, false);
                }
            }
        }

        Ok(res_task)
    }

    fn delete_task_inner(&mut self, id: &str) -> Result<Vec<String>, String> {
        if self.get_task(id).is_none() {
            return Err("Task not found".to_string());
        }
        let parent_id = self.get_task(id).and_then(|t| t.parent_id.clone());
        self.push_undo("删除任务");

        // Collect id and all descendants
        let mut to_delete = HashSet::new();
        to_delete.insert(id.to_string());
        let mut queue = vec![id.to_string()];

        while let Some(pid) = queue.pop() {
            for c in self.data.tasks.iter().filter(|t| t.parent_id.as_deref() == Some(&pid)) {
                if !to_delete.contains(&c.id) {
                    to_delete.insert(c.id.clone());
                    queue.push(c.id.clone());
                }
            }
        }

        let deleted_ids: Vec<String> = to_delete.into_iter().collect();
        self.data.tasks.retain(|t| !deleted_ids.contains(&t.id));

        if self.data.config.auto_plan {
            if let Some(ref pid) = parent_id {
                self.propagate_dates_to_ancestors(pid, false);
            }
        }

        Ok(deleted_ids)
    }

    fn batch_complete_tasks_inner(&mut self, ids: Vec<String>) -> Result<Vec<String>, String> {
        let before = self.data.tasks.clone();
        let undo_len = self.undo_stack.len();
        // Discard per-item snapshots; keep exactly one snapshot for the batch.
        let history = self.undo_stack.clone();
        for id in &ids {
            if self.get_task(id).is_some_and(|t| !t.completed) {
                self.complete_task_inner(id)?;
            }
        }
        self.undo_stack = history;
        debug_assert_eq!(self.undo_stack.len(), undo_len);
        let affected = self.data.tasks.iter().filter(|t| t.completed && before.iter().any(|b| b.id == t.id && !b.completed)).map(|t| t.id.clone()).collect();
        self.push_snapshot("批量完成任务", UndoSnapshot::Tasks(before));
        Ok(affected)
    }

    fn batch_uncomplete_tasks_inner(&mut self, ids: Vec<String>) -> Result<Vec<String>, String> {
        let before = self.data.tasks.clone();
        let history = self.undo_stack.clone();
        let selected: HashSet<&str> = ids.iter().map(String::as_str).collect();
        // Parent-first order prevents a selected child from being detached from a selected parent.
        let mut ordered: Vec<Task> = self.data.tasks.iter().filter(|t| selected.contains(t.id.as_str()) && t.completed).cloned().collect();
        ordered.sort_by_key(|t| self.compute_level(t));
        let mut affected = Vec::new();
        for task in ordered {
            self.uncomplete_task_inner(&task.id)?;
            affected.push(task.id);
        }
        self.undo_stack = history;
        self.push_snapshot("批量恢复任务", UndoSnapshot::Tasks(before));
        Ok(affected)
    }

    fn batch_delete_tasks_inner(&mut self, ids: Vec<String>) -> Result<usize, String> {
        self.push_undo("批量删除任务");
        let initial_len = self.data.tasks.len();
        let mut to_delete = HashSet::new();

        for id in ids {
            to_delete.insert(id.clone());
            let mut queue = vec![id];
            while let Some(pid) = queue.pop() {
                for c in self.data.tasks.iter().filter(|t| t.parent_id.as_deref() == Some(&pid)) {
                    if !to_delete.contains(&c.id) {
                        to_delete.insert(c.id.clone());
                        queue.push(c.id.clone());
                    }
                }
            }
        }

        let affected_parents: HashSet<String> = self.data.tasks.iter()
            .filter(|t| to_delete.contains(&t.id)).filter_map(|t| t.parent_id.clone())
            .filter(|pid| !to_delete.contains(pid)).collect();
        self.data.tasks.retain(|t| !to_delete.contains(&t.id));
        if self.data.config.auto_plan {
            let seeds: Vec<(String, bool)> = affected_parents.into_iter().map(|pid| (pid, false)).collect();
            self.propagate_dates_from_seeds(seeds);
        }
        let count = initial_len - self.data.tasks.len();
        Ok(count)
    }

    fn batch_set_priority_inner(&mut self, ids: Vec<String>, priority: Option<String>) -> Result<usize, String> {
        self.push_undo("批量设置优先级");
        let now = Utc::now().to_rfc3339();
        let mut count = 0;

        for id in ids {
            if let Some(t) = self.data.tasks.iter_mut().find(|t| t.id == id) {
                t.priority = priority.clone();
                t.updated_at = Some(now.clone());
                count += 1;
            }
        }

        Ok(count)
    }

    fn task_order_f64(task: &Task) -> f64 {
        let n = task
            .order
            .as_ref()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        if n == 0.0 { 0.0 } else { n }
    }

    fn renormalize_affected_sibling_orders(&mut self, affected_parents: &HashSet<Option<String>>) {
        for pid in affected_parents {
            let mut indices: Vec<usize> = self
                .data
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, t)| !t.completed && &t.parent_id == pid)
                .map(|(i, _)| i)
                .collect();
            if indices.len() <= 1 {
                continue;
            }
            indices.sort_by(|&a, &b| {
                Self::task_order_f64(&self.data.tasks[a])
                    .total_cmp(&Self::task_order_f64(&self.data.tasks[b]))
            });

            let mut needs_renorm = indices.iter().any(|&i| {
                self.data.tasks[i]
                    .order
                    .as_ref()
                    .and_then(|v| v.as_f64())
                    .is_some_and(|n| !n.is_finite())
            });
            if !needs_renorm {
                for pair in indices.windows(2) {
                    let a = Self::task_order_f64(&self.data.tasks[pair[0]]);
                    let b = Self::task_order_f64(&self.data.tasks[pair[1]]);
                    if (b - a).abs() < 1e-6 {
                        needs_renorm = true;
                        break;
                    }
                }
            }
            if needs_renorm {
                for (pos, idx) in indices.into_iter().enumerate() {
                    self.data.tasks[idx].order = Some(json!((pos as i64) * 1000));
                }
            }
        }
    }

    fn reorder_tasks_inner(&mut self, items: Vec<Value>) -> Result<bool, String> {
        let mut affected_parents: HashSet<Option<String>> = HashSet::new();
        self.push_undo("重新排序任务");
        for item in items {
            let id = item.get("id").and_then(Value::as_str).ok_or("缺少任务 ID")?;
            let task = self.data.tasks.iter_mut().find(|t| t.id == id).ok_or("任务不存在")?;
            affected_parents.insert(task.parent_id.clone());
            if let Some(parent) = item.get("parentId") {
                if !parent.is_null() && !parent.is_string() { return Err("父任务 ID 无效".into()); }
                task.parent_id = parent.as_str().filter(|s| !s.is_empty()).map(str::to_string);
            }
            if let Some(order) = item.get("order") { task.order = Some(order.clone()); }
            affected_parents.insert(task.parent_id.clone());
            task.updated_at = Some(Utc::now().to_rfc3339());
        }
        Self::validate_tasks(&self.data.tasks, self.max_task_level)?;
        self.renormalize_affected_sibling_orders(&affected_parents);
        if self.data.config.auto_plan {
            let seeds: Vec<(String, bool)> = affected_parents
                .into_iter()
                .flatten()
                .map(|pid| (pid, false))
                .collect();
            self.propagate_dates_from_seeds(seeds);
        }
        Ok(true)
    }

    /// The cleanup plan: (removed ids, surviving ids, would_change).
    /// None when retention is disabled.
    fn cleanup_plan(&self) -> Result<Option<(HashSet<String>, HashSet<String>, bool)>, String> {
        let retention_days = self.data.config.task_retention_days;
        if retention_days <= 0 {
            return Ok(None);
        }
        let cutoff = match Duration::try_days(retention_days) {
            Some(d) => Utc::now() - d,
            None => return Err("任务保留天数超出范围".to_string()),
        };
        let expired = |t: &Task| -> bool {
            if !t.completed {
                return false;
            }
            if let Some(ref cat) = t.completed_at {
                if let Ok(dt) = DateTime::parse_from_rfc3339(cat) {
                    return dt.with_timezone(&Utc) < cutoff;
                }
            }
            false
        };
        let removed: HashSet<String> = self
            .data
            .tasks
            .iter()
            .filter(|t| expired(t))
            .map(|t| t.id.clone())
            .collect();
        let surviving_ids: HashSet<String> = self
            .data
            .tasks
            .iter()
            .map(|t| t.id.clone())
            .filter(|id| !removed.contains(id))
            .collect();
        let has_orphan = self
            .data
            .tasks
            .iter()
            .filter(|t| !removed.contains(&t.id))
            .any(|t| t.parent_id.as_ref().is_some_and(|pid| !surviving_ids.contains(pid)));
        let would_change = !removed.is_empty() || has_orphan;
        Ok(Some((removed, surviving_ids, would_change)))
    }

    fn cleanup_tasks_inner(&mut self) -> Result<usize, String> {
        let Some((removed, surviving_ids, would_change)) = self.cleanup_plan()? else {
            return Ok(0);
        };
        if !would_change {
            return Ok(0);
        }
        let initial_len = self.data.tasks.len();

        self.push_undo("清理已归档任务");
        self.data.tasks.retain(|t| !removed.contains(&t.id));

        let mut detached = 0usize;
        for task in &mut self.data.tasks {
            if task.parent_id.as_ref().is_some_and(|pid| !surviving_ids.contains(pid)) {
                task.parent_id = None;
                task.updated_at = Some(Utc::now().to_rfc3339());
                detached += 1;
            }
        }
        // Detached orphans are real mutations: report them instead of
        // Ok(0) (dbg7 #5).
        let count = initial_len - self.data.tasks.len() + detached;
        Ok(count)
    }

    // ==================== Weekly Reports ====================
    pub fn get_week_range(week_id: &str) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
        let parts: Vec<&str> = week_id.split("-W").collect();
        if parts.len() != 2 {
            return Err("Invalid weekId format (expected YYYY-Www)".to_string());
        }
        let year: i32 = parts[0].parse().map_err(|_| "Invalid year")?;
        let week: u32 = parts[1].parse().map_err(|_| "Invalid week number")?;
        if week == 0 || week > 53 {
            return Err("Invalid week number (must be 1-53)".to_string());
        }

        let target_monday = NaiveDate::from_isoywd_opt(year, week, chrono::Weekday::Mon).ok_or("Invalid ISO week")?;
        let target_sunday = target_monday.checked_add_signed(Duration::days(6)).ok_or("Invalid date")?;

        // Local day boundaries converted to UTC to respect user's local timezone
        let naive_start = target_monday.and_hms_opt(0, 0, 0).unwrap();
        let naive_end = target_sunday.and_hms_nano_opt(23, 59, 59, 999_999_999).unwrap();
        let local_start = naive_start.and_local_timezone(Local).earliest().unwrap_or_else(|| naive_start.and_utc().with_timezone(&Local));
        let local_end = naive_end.and_local_timezone(Local).latest().unwrap_or_else(|| naive_end.and_utc().with_timezone(&Local));

        let start_dt = local_start.with_timezone(&Utc);
        let end_dt = local_end.with_timezone(&Utc);
        Ok((start_dt, end_dt))
    }

    /// The canonical "YYYY-Www" key for any accepted week id spelling
    /// ("2026-W7" -> "2026-W07"); errors for ids get_week_range rejects.
    pub fn canonical_week_id(week_id: &str) -> Result<String, String> {
        let (start, _) = Self::get_week_range(week_id)?;
        let monday = start.with_timezone(&Local).date_naive();
        let iso = monday.iso_week();
        Ok(format!("{}-W{:02}", iso.year(), iso.week()))
    }

    pub fn current_week_id() -> String {
        let now = Local::now();
        format!("{}-W{:02}", now.iso_week().year(), now.iso_week().week())
    }

    pub fn last_week_id() -> String {
        let last = Local::now() - Duration::days(7);
        format!("{}-W{:02}", last.iso_week().year(), last.iso_week().week())
    }

    pub fn list_reports(&self) -> Vec<WeeklyReport> {
        let mut reports = self.data.weekly_reports.clone();
        reports.sort_by(|a, b| b.week_id.cmp(&a.week_id));
        let max = self.data.config.report_retention_weeks as usize;
        reports.truncate(max);
        reports
    }

    pub fn is_week_deleted(&self, week_id: &str) -> bool {
        // Reports/tombstones are stored canonical ("2026-W07"); an
        // unpadded lookup ("2026-W7") must resolve to the same week
        // (ag1212), matching the write paths.
        let key = Self::canonical_week_id(week_id).unwrap_or_else(|_| week_id.to_string());
        self.data.deleted_weekly_reports.iter().any(|id| id == &key)
    }

    pub fn get_report(&self, week_id: &str) -> Option<WeeklyReport> {
        let key = Self::canonical_week_id(week_id).unwrap_or_else(|_| week_id.to_string());
        self.data.weekly_reports.iter().find(|r| r.week_id == key).cloned()
    }

    pub fn try_auto_weekly_report(&mut self) -> Vec<String> {
        if let Err(error) = self.refresh_from_disk() {
            log::error!("Auto weekly report skipped: {}", error);
            return Vec::new();
        }
        let mut generated = Vec::new();
        let now = Local::now();
        let weekday = now.weekday();
        let hour = now.hour();
        let min = now.minute();

        // 1. 周五 17:30 之后或周末：触发生成本周周报
        let is_friday_after_cutoff = weekday == chrono::Weekday::Fri && (hour > 17 || (hour == 17 && min >= 30));
        let is_weekend = weekday == chrono::Weekday::Sat || weekday == chrono::Weekday::Sun;
        if is_friday_after_cutoff || is_weekend {
            let cur_week = Self::current_week_id();
            if self.get_report(&cur_week).is_none() && !self.data.deleted_weekly_reports.contains(&cur_week) {
                if let Ok(_) = self.generate_report(&cur_week) {
                    generated.push(cur_week);
                }
            }
        }

        // 2. 跨周补漏与终态收尾：检查上周周报
        let last_week = Self::last_week_id();
        if !self.data.deleted_weekly_reports.contains(&last_week) {
            if let Ok((_start, end)) = Self::get_week_range(&last_week) {
                let now_utc = now.with_timezone(&Utc);
                if now_utc > end {
                    let existing = self.get_report(&last_week);
                    let needs_gen = match existing {
                        None => true,
                        Some(ref r) => {
                            if let Ok(gen_dt) = DateTime::parse_from_rfc3339(&r.generated_at) {
                                gen_dt.with_timezone(&Utc) <= end
                            } else {
                                false
                            }
                        }
                    };
                    if needs_gen {
                        if let Ok(_) = self.generate_report(&last_week) {
                            generated.push(last_week);
                        }
                    }
                }
            }
        }

        generated
    }

    pub fn claim_daily_reminder(&mut self, now: DateTime<Local>) -> Result<bool, String> {
        self.refresh_from_disk()?;
        let today = now.format("%Y-%m-%d").to_string();
        let config = &self.data.config;
        if !config.daily_reminder_enabled || config.last_daily_reminder_date.as_deref() == Some(&today) {
            return Ok(false);
        }
        if now.hour() < config.daily_reminder_hour
            || (now.hour() == config.daily_reminder_hour && now.minute() < config.daily_reminder_minute) {
            return Ok(false);
        }
        self.update_config(json!({ "lastDailyReminderDate": today }))?;
        Ok(true)
    }

    fn generate_report_inner(&mut self, week_id: &str) -> Result<WeeklyReport, String> {
        let (start, end) = Self::get_week_range(week_id)?;
        // Canonicalize the key: an accepted but unpadded id ("2026-W7")
        // must not fork a second report beside "2026-W07".
        let canonical = Self::canonical_week_id(week_id)?;
        let week_id: &str = &canonical;

        let mut entries = Vec::new();
        for t in self.data.tasks.iter().filter(|t| t.completed && t.completed_at.is_some()) {
            if let Some(ref cat) = t.completed_at {
                if let Ok(dt) = DateTime::parse_from_rfc3339(cat) {
                    let dt_utc = dt.with_timezone(&Utc);
                    if dt_utc >= start && dt_utc <= end {
                        let parent = t.parent_id.as_deref().and_then(|pid| self.get_task(pid));
                        entries.push(WeeklyEntry {
                            task_id: t.id.clone(),
                            content: t.content.clone(),
                            completed_at: cat.clone(),
                            level: self.compute_level(t),
                            parent_content: parent.map(|p| p.content.clone()),
                            extra: std::collections::HashMap::new(),
                        });
                    }
                }
            }
        }

        entries.sort_by(|a, b| a.completed_at.cmp(&b.completed_at));

        let existing_notes = self.data.weekly_reports.iter()
            .find(|r| r.week_id == week_id)
            .and_then(|r| r.notes.clone());

        let report = WeeklyReport {
            week_id: week_id.to_string(),
            start_date: start.with_timezone(&Local).format("%Y-%m-%d").to_string(),
            end_date: end.with_timezone(&Local).format("%Y-%m-%d").to_string(),
            generated_at: Utc::now().to_rfc3339(),
            count: entries.len(),
            entries,
            notes: existing_notes,
            extra: std::collections::HashMap::new(),
        };

        self.data.weekly_reports.retain(|r| r.week_id != week_id);
        self.data.weekly_reports.push(report.clone());
        self.data.deleted_weekly_reports.retain(|id| id != week_id);

        let max = self.data.config.report_retention_weeks as usize;
        self.data.weekly_reports.sort_by(|a, b| b.week_id.cmp(&a.week_id));
        self.data.weekly_reports.truncate(max);
        // ag1212: generating a week older than the retention window
        // used to return Ok(report) while truncate silently dropped
        // it. Fail loudly instead; the transaction rolls back.
        if !self.data.weekly_reports.iter().any(|r| r.week_id == week_id) {
            return Err(format!(
                "周报 {week_id} 超出保留范围（最近 {max} 周），未生成"
            ));
        }

        Ok(report)
    }

    fn update_report_inner(&mut self, week_id: &str, updates: Value) -> Result<WeeklyReport, String> {
        // Validate target and payload BEFORE pushing an undo snapshot:
        // the old code snapshotted first, leaving a spurious no-op
        // entry when the report did not exist (dbg7 #4).
        if let Some(v) = updates.get("notes") {
            if !v.is_string() {
                return Err("invalid type for notes".to_string());
            }
        }
        // Accept the canonical spelling as well as the stored one.
        let effective = if self.data.weekly_reports.iter().any(|r| r.week_id == week_id) {
            week_id.to_string()
        } else {
            Self::canonical_week_id(week_id).unwrap_or_else(|_| week_id.to_string())
        };
        if !self.data.weekly_reports.iter().any(|r| r.week_id == effective) {
            return Err("Report not found".to_string());
        }
        self.push_snapshot("更新周报备注", UndoSnapshot::Reports(self.data.weekly_reports.clone(), self.data.deleted_weekly_reports.clone()));
        let report = self.data.weekly_reports.iter_mut().find(|r| r.week_id == effective).ok_or("Report not found")?;
        if let Some(notes) = updates.get("notes").and_then(|v| v.as_str()) {
            report.notes = Some(notes.to_string());
        }
        let report = report.clone();
        Ok(report)
    }

    fn delete_report_inner(&mut self, week_id: &str) -> Result<bool, String> {
        // Resolve the stored key: the raw spelling if present, else
        // its canonical form ("2026-W7" may address a "2026-W07"
        // report). Tombstoning a week that has no report would block
        // that week from ever being auto-generated, so a missing
        // report is an error, not a success.
        let effective = if self.data.weekly_reports.iter().any(|r| r.week_id == week_id) {
            week_id.to_string()
        } else if let Ok(c) = Self::canonical_week_id(week_id) {
            c
        } else {
            return Err(format!("Invalid weekId: {}", week_id));
        };
        if !self.data.weekly_reports.iter().any(|r| r.week_id == effective) {
            return Err("Report not found".to_string());
        }
        self.push_snapshot("删除周报", UndoSnapshot::Reports(self.data.weekly_reports.clone(), self.data.deleted_weekly_reports.clone()));
        self.data.weekly_reports.retain(|r| r.week_id != effective);
        if !self.data.deleted_weekly_reports.contains(&effective) {
            self.data.deleted_weekly_reports.push(effective);
        }
        Ok(true)
    }

    // ==================== Notes CRUD ====================
    pub fn get_notes(&self) -> Vec<Note> {
        let mut notes = self.data.notes.clone();
        notes.sort_by(|a, b| {
            if a.pinned && !b.pinned {
                return std::cmp::Ordering::Less;
            }
            if !a.pinned && b.pinned {
                return std::cmp::Ordering::Greater;
            }
            // Total order (dbg7 #3): the old comparator only used
            // `order` when BOTH notes had one, otherwise fell back to
            // updated_at — mixable into an A<C<B<A cycle. Notes without
            // an order sort after ordered ones.
            let ao = a.order.unwrap_or(i64::MAX);
            let bo = b.order.unwrap_or(i64::MAX);
            ao.cmp(&bo)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        notes
    }

    fn create_note_inner(&mut self, input: Value) -> Result<Note, String> {
        let map = input.as_object().ok_or_else(|| "input must be an object".to_string())?;
        if let Some(key) = map
            .keys()
            .filter(|k| !matches!(k.as_str(), "content" | "color" | "authorId" | "createdBy"))
            .min()
        {
            return Err(format!("unknown note field: {key}"));
        }
        let content = match map.get("content") {
            Some(v) => {
                let s = v.as_str().ok_or_else(|| "invalid type for content".to_string())?;
                let trimmed = s.trim().to_string();
                if trimmed.is_empty() {
                    return Err("便签内容不能为空".to_string());
                }
                trimmed
            }
            None => return Err("便签内容不能为空".to_string()),
        };
        let color = match map.get("color") {
            Some(v) => {
                let col = v.as_str().ok_or_else(|| "invalid type for color".to_string())?;
                if !matches!(col, "default" | "yellow" | "green" | "pink" | "blue") {
                    return Err("未知便签颜色".to_string());
                }
                col.to_string()
            }
            None => "default".to_string(),
        };

        self.push_snapshot("创建便签", UndoSnapshot::Notes(self.data.notes.clone()));
        let max_order = self.data.notes.iter()
            .filter(|n| !n.pinned)
            .filter_map(|n| n.order)
            .max()
            .unwrap_or(0);

        let now = Utc::now().to_rfc3339();
        let note = Note {
            id: Uuid::new_v4().to_string(),
            content,
            color,
            pinned: false,
            order: Some(max_order + 1),
            created_at: now.clone(),
            updated_at: now,
            extra: ["authorId", "createdBy"]
                .iter()
                .filter_map(|k| {
                    map.get(*k)
                        .and_then(|v| v.as_str())
                        .map(|v| (k.to_string(), Value::String(v.to_string())))
                })
                .collect(),
        };

        self.data.notes.push(note.clone());
        Ok(note)
    }

    fn update_note_inner(&mut self, id: &str, updates: Value) -> Result<Note, String> {
        let note_idx = self.data.notes.iter().position(|n| n.id == id).ok_or("备忘录不存在")?;
        let Value::Object(map) = updates else {
            return Err("updates must be an object".to_string());
        };

        // Phase 1: validate every field before push_snapshot or any mutation.
        for (k, v) in &map {
            match k.as_str() {
                "content" => {
                    let s = v.as_str().ok_or_else(|| "invalid type for content".to_string())?;
                    if s.trim().is_empty() {
                        return Err("便签内容不能为空".to_string());
                    }
                }
                "color" => {
                    let col = v.as_str().ok_or_else(|| "invalid type for color".to_string())?;
                    if !matches!(col, "default" | "yellow" | "green" | "pink" | "blue") {
                        return Err("未知便签颜色".to_string());
                    }
                }
                "pinned" => {
                    if !v.is_boolean() {
                        return Err("invalid type for pinned".to_string());
                    }
                }
                "order" => {
                    if v.as_i64().is_none() {
                        return Err("invalid type for order".to_string());
                    }
                }
                "authorId" | "createdBy" => {
                    if !v.is_string() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                _ => {
                    return Err(format!("unknown note field: {k}"));
                }
            }
        }

        // Phase 2: push snapshot and apply pre-validated updates.
        self.push_snapshot("更新便签", UndoSnapshot::Notes(self.data.notes.clone()));
        let note = &mut self.data.notes[note_idx];
        if let Some(c) = map.get("content").and_then(|v| v.as_str()) {
            note.content = c.trim().to_string();
        }
        if let Some(col) = map.get("color").and_then(|v| v.as_str()) {
            note.color = col.to_string();
        }
        if let Some(p) = map.get("pinned").and_then(|v| v.as_bool()) {
            note.pinned = p;
        }
        if let Some(o) = map.get("order").and_then(|v| v.as_i64()) {
            note.order = Some(o);
        }
        note.updated_at = Utc::now().to_rfc3339();
        let note = note.clone();
        Ok(note)
    }

    fn delete_note_inner(&mut self, id: &str) -> Result<bool, String> {
        // Validate first: snapshotting before the existence check left
        // a spurious no-op undo entry on every failed delete (dbg7 #4).
        if !self.data.notes.iter().any(|n| n.id == id) {
            return Err("Note not found".to_string());
        }
        self.push_snapshot("删除便签", UndoSnapshot::Notes(self.data.notes.clone()));
        self.data.notes.retain(|n| n.id != id);
        Ok(true)
    }

    fn reorder_notes_inner(&mut self, items: Vec<Value>) -> Result<bool, String> {
        // Phase 1: validate every item before push_snapshot or any mutation.
        for item in &items {
            if !item.is_object() {
                return Err("排序项格式错误".to_string());
            }
            let id = item.get("id").and_then(|v| v.as_str()).ok_or("排序项格式错误")?;
            if item.get("order").and_then(|v| v.as_i64()).is_none() {
                return Err("排序项格式错误".to_string());
            }
            if !self.data.notes.iter().any(|n| n.id == id) {
                return Err("便签不存在".to_string());
            }
        }

        // Phase 2: push snapshot and apply.
        self.push_snapshot("排序便签", UndoSnapshot::Notes(self.data.notes.clone()));
        for item in items {
            if let (Some(id), Some(order)) = (item.get("id").and_then(|v| v.as_str()), item.get("order").and_then(|v| v.as_i64())) {
                if let Some(n) = self.data.notes.iter_mut().find(|n| n.id == id) {
                    n.order = Some(order);
                }
            }
        }
        Ok(true)
    }

    // ==================== Config ====================
    pub fn get_config(&self) -> AppConfig {
        self.data.config.clone()
    }

    /// The single clamp every config write path must apply (update,
    /// import, restore): retention bounds plus a reminder time that
    /// can actually occur.
    fn clamp_config(cfg: &mut AppConfig) {
        cfg.task_retention_days = cfg.task_retention_days.clamp(0, 36500);
        cfg.report_retention_weeks = cfg.report_retention_weeks.clamp(5, 22);
        cfg.daily_reminder_hour = cfg.daily_reminder_hour.min(23);
        cfg.daily_reminder_minute = cfg.daily_reminder_minute.min(59);
    }

    fn update_config_inner(&mut self, updates: Value) -> Result<AppConfig, String> {
        let Value::Object(map) = updates else {
            return Err("updates must be an object".to_string());
        };

        // Phase 1: validate all keys and types before any mutation.
        for (k, v) in &map {
            match k.as_str() {
                "taskRetentionDays" | "reportRetentionWeeks" => {
                    if v.as_i64().is_none() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "autoPlan" | "dailyReminderEnabled" => {
                    if v.as_bool().is_none() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "theme" | "lastView" => {
                    if v.as_str().is_none() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "language" => {
                    let Some(s) = v.as_str() else {
                        return Err(format!("invalid type for {k}"));
                    };
                    if !matches!(s, "auto" | "zh-CN" | "en-US") {
                        return Err("invalid language".to_string());
                    }
                }
                "projectScopeIds" | "widgetProjectScopeIds" => {
                    let Some(arr) = v.as_array() else {
                        return Err(format!("invalid type for {k}"));
                    };
                    if arr.iter().any(|x| !x.is_string()) {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "dailyReminderHour" | "dailyReminderMinute" => {
                    if v.as_u64().is_none() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                "lastDailyReminderDate" => {
                    if !v.is_null() && !v.is_string() {
                        return Err(format!("invalid type for {k}"));
                    }
                }
                _ => return Err(format!("unknown config key: {k}")),
            }
        }

        // Phase 2: apply validated updates with existing clamps preserved.
        for (k, v) in map {
            match k.as_str() {
                "taskRetentionDays" => if let Some(n) = v.as_i64() { self.data.config.task_retention_days = n.clamp(0, 36500); },
                "reportRetentionWeeks" => if let Some(n) = v.as_i64() { self.data.config.report_retention_weeks = n.clamp(5, 22); },
                "autoPlan" => if let Some(b) = v.as_bool() { self.data.config.auto_plan = b; },
                "theme" => if let Some(s) = v.as_str() { self.data.config.theme = s.to_string(); },
                "language" => if let Some(s) = v.as_str() { self.data.config.language = s.to_string(); },
                "projectScopeIds" => if let Some(arr) = v.as_array() { self.data.config.project_scope_ids = arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect(); },
                "widgetProjectScopeIds" => if let Some(arr) = v.as_array() { self.data.config.widget_project_scope_ids = arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect(); },
                "lastView" => if let Some(s) = v.as_str() { self.data.config.last_view = s.to_string(); },
                "dailyReminderEnabled" => if let Some(b) = v.as_bool() { self.data.config.daily_reminder_enabled = b; },
                "dailyReminderHour" => if let Some(h) = v.as_u64() { self.data.config.daily_reminder_hour = h.min(23) as u32; },
                "dailyReminderMinute" => if let Some(m) = v.as_u64() { self.data.config.daily_reminder_minute = m.min(59) as u32; },
                "lastDailyReminderDate" => self.data.config.last_daily_reminder_date = v.as_str().map(|s| s.to_string()),
                _ => unreachable!(),
            }
        }
        Ok(self.data.config.clone())
    }

    // ==================== Gantt Data ====================
    pub fn get_gantt_data(&self) -> Vec<GanttTask> {
        let active = self.get_active_tasks();
        let mut sorted = active.clone();
        sorted.sort_by(|a, b| Self::task_order_f64(a).total_cmp(&Self::task_order_f64(b)));

        let mut children_map: HashMap<String, Vec<&Task>> = HashMap::new();
        for t in &sorted {
            let pid = t.parent_id.clone().unwrap_or_else(|| "__root__".to_string());
            children_map.entry(pid).or_default().push(t);
        }

        let mut dfs_order: HashMap<String, usize> = HashMap::new();
        let mut dfs_idx = 0;
        fn walk<'a>(
            pid: &str,
            children_map: &HashMap<String, Vec<&'a Task>>,
            dfs_order: &mut HashMap<String, usize>,
            dfs_idx: &mut usize,
        ) {
            if let Some(children) = children_map.get(pid) {
                for c in children {
                    dfs_order.insert(c.id.clone(), *dfs_idx);
                    *dfs_idx += 1;
                    walk(&c.id, children_map, dfs_order, dfs_idx);
                }
            }
        }
        walk("__root__", &children_map, &mut dfs_order, &mut dfs_idx);

        let today = Local::now().naive_local().date();
        let mut result = Vec::new();
        for t in active.iter().filter(|t| t.deadline.is_some()) {
            let end_str = t.deadline.as_ref().unwrap().clone();
            let start_str = if let Some(ref sd) = t.start_date {
                sd.clone()
            } else if let Some(ref cd) = t.created_at {
                // created_at is a UTC RFC3339 timestamp; the gantt
                // start is a LOCAL calendar date (a raw [..10] slice
                // would be the UTC date, one day early for tasks
                // created 00:00–07:59 local).
                let start_date = DateTime::parse_from_rfc3339(cd.trim())
                    .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d").to_string())
                    .ok()
                    .or_else(|| {
                        cd.trim().get(..10).and_then(|p| {
                            NaiveDate::parse_from_str(p, "%Y-%m-%d")
                                .ok()
                                .map(|_| p.to_string())
                        })
                    })
                    .unwrap_or_else(|| end_str.clone());
                if start_date.as_str() > end_str.as_str() {
                    end_str.clone()
                } else {
                    start_date
                }
            } else {
                end_str.clone()
            };

            let level = self.compute_level(t);
            let order_val = dfs_order.get(&t.id).copied().unwrap_or(99999);
            let (urgency, days_left) = if let Ok(dl) = NaiveDate::parse_from_str(end_str.trim().get(..10).unwrap_or(&end_str), "%Y-%m-%d") {
                let diff = (dl - today).num_days();
                let u = if diff < 0 {
                    "overdue"
                } else if diff == 0 {
                    "today"
                } else if diff <= 7 {
                    "due-soon"
                } else {
                    "normal"
                };
                (Some(u.to_string()), Some(diff))
            } else {
                (None, None)
            };

            result.push(GanttTask {
                id: t.id.clone(),
                content: t.content.clone(),
                start: start_str,
                end: end_str,
                parent_id: t.parent_id.clone(),
                level,
                dfs_order: order_val,
                urgency,
                days_left,
            });
        }

        result.sort_by_key(|t| t.dfs_order);
        result
    }

    pub fn get_scoped_gantt_data(&self, scope_ids: &[String]) -> Vec<GanttTask> {
        let mut items = self.get_gantt_data();
        let cleaned_ids: Vec<String> = scope_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned_ids.is_empty() {
            return items;
        }

        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for t in &self.data.tasks {
            if let Some(ref pid) = t.parent_id {
                children.entry(pid.as_str()).or_default().push(t.id.as_str());
            }
        }
        let mut visible: HashSet<&str> = HashSet::new();
        let mut stack: Vec<&str> = cleaned_ids.iter().map(String::as_str).collect();
        while let Some(id) = stack.pop() {
            if !visible.insert(id) {
                continue;
            }
            if let Some(kids) = children.get(id) {
                for kid in kids {
                    stack.push(kid);
                }
            }
        }

        items.retain(|g| visible.contains(g.id.as_str()));
        items
    }

    // ==================== Auto Backups & Recovery ====================
    fn parse_backup_created_at(filename: &str, meta: &fs::Metadata) -> String {
        let stamp_part = Self::backup_sort_key(filename);
        if stamp_part.len() >= 15 && stamp_part.as_bytes()[8] == b'_' {
            let d = &stamp_part[..8];
            let t = &stamp_part[9..15];
            if d.bytes().all(|b| b.is_ascii_digit()) && t.bytes().all(|b| b.is_ascii_digit()) {
                return format!(
                    "{}-{}-{} {}:{}:{}",
                    &d[0..4], &d[4..6], &d[6..8],
                    &t[0..2], &t[2..4], &t[4..6]
                );
            }
        }
        meta.modified()
            .ok()
            .map(|st| DateTime::<Local>::from(st).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default()
    }

    pub fn list_backups(&self) -> Result<Vec<BackupEntry>, String> {
        let dir = self.backup_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&dir).map_err(|e| format!("读取备份目录失败: {}", e))?;
        let mut list = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let kind = match Self::validate_backup_id(&name) {
                Ok(k) => k,
                Err(_) => continue,
            };
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(parsed) = Self::parse_and_validate_app_data(&bytes) else { continue };
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            list.push(BackupEntry {
                created_at: Self::parse_backup_created_at(&name, &meta),
                id: name,
                kind: kind.to_string(),
                task_count: parsed.tasks.len(),
                note_count: parsed.notes.len(),
                report_count: parsed.weekly_reports.len(),
                size_bytes: meta.len(),
            });
        }
        list.sort_by(|a, b| Self::backup_sort_key(&b.id).cmp(&Self::backup_sort_key(&a.id)));
        Ok(list)
    }

    pub fn restore_backup(&mut self, backup_id: &str) -> Result<RestoreBackupResult, String> {
        let _kind = Self::validate_backup_id(backup_id)?;
        let backup_path = self.backup_dir().join(backup_id);
        let backup_bytes = fs::read(&backup_path)
            .map_err(|e| format!("无法读取备份文件 {}: {}", backup_id, e))?;
        let mut restored = Self::parse_and_validate_app_data(&backup_bytes)
            .map_err(|e| format!("备份文件无效: {}", e))?;
        // A backup written by an older version gets the same config
        // clamps as every other write path.
        Self::clamp_config(&mut restored.config);
        // Backups load with the deep (19-level) cap, so a backup holding
        // deep legacy tasks could otherwise re-enter a Project workspace
        // and wedge every later edit behind full-tree validation
        // (dbg6 #4). Reject before any write.
        Self::validate_tasks(&restored.tasks, self.max_task_level).map_err(|e| {
            format!("备份包含超出本工作区层级上限的任务，无法恢复: {}", e)
        })?;

        let parent = self
            .file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut lock_path = self.file_path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(PathBuf::from(lock_path))
            .map_err(|e| e.to_string())?;
        lock_file
            .try_lock()
            .map_err(|_| "另一个进程正在保存任务，请稍后重试".to_string())?;

        let current = match fs::read(&self.file_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取当前任务文件失败: {}", e)),
        };

        let mut corrupt_backup_path: Option<String> = None;
        let mut undo_before: Option<AppData> = None;
        let mut disk_changed_since_load = false;

        if let Some(ref cur_bytes) = current {
            match Self::parse_and_validate_app_data(cur_bytes) {
                Ok(old_data) => {
                    disk_changed_since_load = self.disk_revision.as_ref() != Some(cur_bytes);
                    let dir = self.backup_dir();
                    let today_prefix = format!("daily-{}_", Local::now().format("%Y-%m-%d"));
                    if !Self::has_today_daily_backup(&dir, &today_prefix)? {
                        self.write_backup_bytes("daily", cur_bytes)?;
                    }
                    self.write_backup_bytes("pre-restore", cur_bytes)?;
                    Self::rotate_backups_in(&dir)?;
                    undo_before = Some(old_data);
                }
                Err(_) => {
                    let now = Local::now();
                    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed) % 10000;
                    let file_name = self
                        .file_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("tasks-data.json");
                    let diag_name = format!(
                        "{}.corrupt-{}_{}-{:04}.bak",
                        file_name,
                        now.format("%Y%m%d"),
                        now.format("%H%M%S%3f"),
                        seq
                    );
                    let diag_path = parent.join(diag_name);
                    Self::atomic_write_bytes(&diag_path, cur_bytes)
                        .map_err(|e| format!("保存损坏文件诊断副本失败，已取消恢复: {}", e))?;
                    corrupt_backup_path = Some(diag_path.to_string_lossy().to_string());
                }
            }
        }

        let content = serde_json::to_string_pretty(&restored).map_err(|e| e.to_string())?;
        Self::atomic_write_bytes(&self.file_path, content.as_bytes())
            .map_err(|e| format!("写入恢复数据失败: {}", e))?;

        let task_count = restored.tasks.len();
        let note_count = restored.notes.len();
        self.data = restored;
        self.disk_revision = Some(content.into_bytes());
        self.pending_external_sync = false;

        let undoable = if let Some(old_data) = undo_before {
            if disk_changed_since_load {
                self.undo_stack.clear();
            }
            self.push_snapshot("恢复备份", UndoSnapshot::Import(old_data));
            true
        } else {
            self.undo_stack.clear();
            false
        };

        Ok(RestoreBackupResult {
            ok: true,
            restored_from: backup_id.to_string(),
            corrupt_backup_path,
            undoable,
            task_count,
            note_count,
        })
    }

    // ==================== Export / Import ====================
    pub fn export_snapshot(&self) -> Value {
        json!({
            "version": "2.0.0",
            "exportedAt": Utc::now().to_rfc3339(),
            "tasks": self.data.tasks,
            "weeklyReports": self.data.weekly_reports,
            "deletedWeeklyReports": self.data.deleted_weekly_reports,
            "notes": self.data.notes,
            "config": self.data.config,
        })
    }

    fn import_snapshot_inner(&mut self, snapshot: Value, mode: &str) -> Result<Value, String> {
        if !["replace", "overwrite", "merge"].contains(&mode) {
            return Err(format!("未知导入模式: {}", mode));
        }
        if !snapshot.get("tasks").is_some_and(Value::is_array) {
            return Err("快照必须包含 tasks 数组".into());
        }
        let mut imported: AppData = serde_json::from_value(snapshot).map_err(|e| format!("Invalid snapshot format: {}", e))?;
        for t in &imported.tasks {
            if !Self::valid_id(&t.id) {
                return Err("快照包含非法任务 ID".into());
            }
        }
        for n in &imported.notes {
            if !Self::valid_id(&n.id) {
                return Err("快照包含非法便签 ID".into());
            }
        }
        // Duplicate keys corrupt downstream lookups (delete_note removes
        // EVERY note with the id; reports are keyed by weekId).
        {
            let mut seen = HashSet::new();
            if imported.notes.iter().any(|n| !seen.insert(n.id.clone())) {
                return Err("快照包含重复便签 ID".into());
            }
        }
        // Normalize fields the create/update paths whitelist, so an
        // imported snapshot cannot smuggle values the UI renders raw.
        for t in &mut imported.tasks {
            t.priority = t.priority.take().and_then(|v| Self::valid_priority(&v));
        }
        for n in &mut imported.notes {
            if !matches!(n.color.as_str(), "default" | "yellow" | "green" | "pink" | "blue") {
                n.color = "default".to_string();
            }
        }
        // Weekly reports are keyed by weekId everywhere downstream.
        // Canonicalize each id ("2026-W7" -> "2026-W07") and drop ids
        // that are not real weeks (get_week_range, not the shape-only
        // valid_week_id, so impossible weeks like 2026-W99 go too);
        // afterwards, ids that canonicalize to the same week are
        // duplicates and reject the import.
        for r in &mut imported.weekly_reports {
            if let Ok(c) = Self::canonical_week_id(&r.week_id) {
                r.week_id = c;
            }
        }
        imported
            .weekly_reports
            .retain(|r| Self::get_week_range(&r.week_id).is_ok());
        imported.deleted_weekly_reports = imported
            .deleted_weekly_reports
            .iter()
            .filter_map(|id| Self::canonical_week_id(id).ok())
            .collect();
        {
            let mut seen = HashSet::new();
            if imported
                .weekly_reports
                .iter()
                .any(|r| !seen.insert(r.week_id.clone()))
            {
                return Err("快照包含重复周报 weekId".into());
            }
        }
        // An imported config bypasses update_config's clamps: a
        // reportRetentionWeeks of 0 would let the next generate_report
        // truncate ALL stored reports, and a reminder hour of 99 would
        // silently disable the daily reminder.
        Self::clamp_config(&mut imported.config);
        // Imported dates use the same rule as create/update (dbg4 #1):
        // a non-ASCII or malformed deadline must reject the import
        // instead of landing and panicking review generation.
        for t in &mut imported.tasks {
            t.deadline = match t.deadline.take() {
                None => None,
                Some(d) => Self::normalize_task_date(&d, true)?,
            };
            t.start_date = match t.start_date.take() {
                None => None,
                Some(d) => Self::normalize_task_date(&d, false)?,
            };
        }
        // Blank notes are dropped (dbg7 #6), matching the create path
        // which rejects empty content; the rest are trimmed.
        for n in &mut imported.notes {
            n.content = n.content.trim().to_string();
        }
        imported.notes.retain(|n| !n.content.is_empty());
        // Replace/overwrite: a week cannot be both live and tombstoned
        // in the imported snapshot (dbg7 #2).
        if mode != "merge" {
            let tomb = imported.deleted_weekly_reports.clone();
            imported.weekly_reports.retain(|r| !tomb.contains(&r.week_id));
        }
        // Build the candidate on a clone and validate BEFORE swapping
        // it in (dbg7 #1): the old code mutated self.data first, so a
        // failed validation left memory half-merged with no undo entry.
        // Weeks the import carries as live reports (computed before
        // `imported` is moved into `next` in replace mode).
        let imported_week_ids: HashSet<String> = imported
            .weekly_reports
            .iter()
            .map(|r| r.week_id.clone())
            .collect();
        let before = self.data.clone();
        let mut added_count = 0;
        if mode != "merge" {
            // `next` is the imported document, moved in whole.
            let next = imported;
            Self::validate_tasks(&next.tasks, self.max_task_level)?;
            self.data = next;
        } else {
            let mut next = self.data.clone();
            fn time(values: &[Option<&str>]) -> i64 {
                values.iter().flatten().filter_map(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis()).max().unwrap_or(i64::MIN)
            }
            // A live report beats a foreign tombstone (dbg7 #2 —
            // tombstones carry no timestamp, and regeneration deletes
            // the tombstone on the side that regenerates, so live data
            // is the newer evidence).
            for t in imported.tasks {
                if let Some(existing) = next.tasks.iter_mut().find(|e| e.id == t.id) {
                    if time(&[t.updated_at.as_deref(), t.completed_at.as_deref(), t.created_at.as_deref()]) > time(&[existing.updated_at.as_deref(), existing.completed_at.as_deref(), existing.created_at.as_deref()]) { *existing = t; }
                } else { next.tasks.push(t); added_count += 1; }
            }
            for n in imported.notes {
                if let Some(existing) = next.notes.iter_mut().find(|e| e.id == n.id) {
                    if time(&[Some(&n.updated_at), Some(&n.created_at)]) > time(&[Some(&existing.updated_at), Some(&existing.created_at)]) { *existing = n; }
                } else { next.notes.push(n); }
            }
            for id in imported.deleted_weekly_reports {
                if !next.deleted_weekly_reports.contains(&id) { next.deleted_weekly_reports.push(id); }
            }
            for report in imported.weekly_reports {
                if let Some(existing) = next.weekly_reports.iter_mut().find(|e| e.week_id == report.week_id) {
                    if time(&[Some(&report.generated_at)]) > time(&[Some(&existing.generated_at)]) { *existing = report; }
                } else { next.weekly_reports.push(report); }
            }
            next.weekly_reports.retain(|r| {
                !next.deleted_weekly_reports.contains(&r.week_id)
                    || imported_week_ids.contains(&r.week_id)
            });
            // ag1212: a live imported report beats the tombstone, so
            // drop the tombstone too — a week must not be both live
            // and tombstoned after the merge.
            let live_week_ids: HashSet<String> = next
                .weekly_reports
                .iter()
                .map(|r| r.week_id.clone())
                .collect();
            next.deleted_weekly_reports
                .retain(|id| !live_week_ids.contains(id));
            Self::validate_tasks(&next.tasks, self.max_task_level)?;
            self.data = next;
        }
        self.push_snapshot("导入数据", UndoSnapshot::Import(before));
        Ok(json!({ "mode": mode, "addedTasks": added_count, "taskCount": self.data.tasks.len(), "totalTasks": self.data.tasks.len() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_task(content: &str, parent_id: Option<String>) -> Task {
        Task {
            id: String::new(),
            content: content.to_string(),
            deadline: None,
            start_date: None,
            notes: None,
            priority: None,
            status: None,
            parent_id,
            order: None,
            completed: false,
            completed_at: None,
            created_at: None,
            updated_at: None,
            extra: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn test_deep_nesting_only_when_store_allows() {
        // Default (Project) store: chain of 5 tiers ok, 6th tier rejected.
        let mut store = DataStore::for_path(std::env::temp_dir().join(format!("mw-proj-{}.json", std::process::id())));
        let mut parent: Option<String> = None;
        for i in 0..5 {
            let t = store
                .create_task(bare_task(&format!("tier {i}"), parent.clone()))
                .expect("tiers 0..=4 must be allowed in a Project store");
            parent = Some(t.id);
        }
        let sixth = store.create_task(bare_task("tier 5", parent.clone()));
        assert!(sixth.is_err(), "Project store must reject tier 5");

        // Deep (Personal/Squad) store: at least 8 tiers, single-step completable.
        let mut deep = DataStore::for_path(std::env::temp_dir().join(format!("mw-deep-{}.json", std::process::id())));
        deep.max_task_level = MAX_TASK_LEVEL_DEEP;
        let mut parent: Option<String> = None;
        let mut leaf = String::new();
        for i in 0..8 {
            let t = deep
                .create_task(bare_task(&format!("deep tier {i}"), parent.clone()))
                .expect("deep store must allow tier 7");
            parent = Some(t.id.clone());
            leaf = t.id;
        }
        assert_eq!(deep.compute_level(deep.get_task(&leaf).unwrap()), 7);
        deep.complete_task(&leaf).expect("leaf completes in one step");
    }

    #[test]
    fn test_auto_weekly_report_structure() {
        let mut store = DataStore::for_path(PathBuf::from("dummy.json"));

        let cur_week = DataStore::current_week_id();
        assert!(cur_week.contains("-W"));
        let last_week = DataStore::last_week_id();
        assert!(last_week.contains("-W"));

        // If explicitly deleted, auto generation will not restore it
        store.data.deleted_weekly_reports.push(cur_week.clone());
        store.data.deleted_weekly_reports.push(last_week.clone());
        let generated = store.try_auto_weekly_report();
        assert!(generated.is_empty());
    }
}
