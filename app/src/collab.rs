use chrono::{DateTime, Duration, Utc};
use std::collections::HashSet;

use crate::model::{AuditEntry, BoardMessage, ProgressEntry, Task};
use crate::store::DataStore;

impl DataStore {
    pub(crate) fn collab_tx<F, T>(&mut self, f: F) -> Result<T, String>
    where
        F: FnOnce(&mut Self) -> Result<T, String>,
    {
        let prev_data = self.data.clone();
        let prev_undo = self.undo_stack.clone();
        match f(self) {
            Ok(res) => {
                if let Err(e) = self.save() {
                    self.data = prev_data;
                    self.undo_stack = prev_undo;
                    return Err(e);
                }
                Ok(res)
            }
            Err(e) => {
                self.data = prev_data;
                self.undo_stack = prev_undo;
                Err(e)
            }
        }
    }

    pub fn list_messages(&self, include_deleted: bool) -> Vec<BoardMessage> {
        let mut out: Vec<BoardMessage> = if include_deleted {
            self.data.messages.clone()
        } else {
            let deleted_ids: HashSet<&str> = self
                .data
                .messages
                .iter()
                .filter(|m| m.deleted_at.is_some())
                .map(|m| m.id.as_str())
                .collect();
            // Replies whose parent was hard-deleted (e.g. by an older
            // purge before the cascade fix) must not resurface either
            // (dbg4 #2).
            let all_ids: HashSet<&str> = self
                .data
                .messages
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            self.data
                .messages
                .iter()
                .filter(|m| {
                    if m.deleted_at.is_some() {
                        return false;
                    }
                    if let Some(pid) = m.parent_id.as_deref() {
                        if deleted_ids.contains(pid) || !all_ids.contains(pid) {
                            return false;
                        }
                    }
                    true
                })
                .cloned()
                .collect()
        };
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    pub fn post_message(
        &mut self,
        author_id: &str,
        body: &str,
        parent_id: Option<&str>,
    ) -> Result<BoardMessage, String> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err("Message body cannot be empty".to_string());
        }
        if trimmed.chars().count() > 4000 {
            return Err("Message body exceeds 4000 characters".to_string());
        }
        if let Some(pid) = parent_id {
            let parent = self
                .data
                .messages
                .iter()
                .find(|m| m.id == pid)
                .ok_or_else(|| "Parent message not found".to_string())?;
            if parent.parent_id.is_some() {
                return Err("Cannot reply to a reply (two levels max)".to_string());
            }
            if parent.deleted_at.is_some() {
                return Err("Cannot reply to a deleted message".to_string());
            }
        }

        let msg = BoardMessage {
            id: uuid::Uuid::new_v4().to_string(),
            parent_id: parent_id.map(|s| s.to_string()),
            author_id: author_id.to_string(),
            body: trimmed.to_string(),
            created_at: Utc::now().to_rfc3339(),
            deleted_at: None,
        };

        self.collab_tx(|store| {
            store.data.messages.push(msg.clone());
            Ok(msg)
        })
    }

    pub fn soft_delete_message(&mut self, id: &str) -> Result<BoardMessage, String> {
        self.collab_tx(|store| {
            let msg = store
                .data
                .messages
                .iter_mut()
                .find(|m| m.id == id)
                .ok_or_else(|| "Message not found".to_string())?;
            if msg.deleted_at.is_some() {
                return Err("Message is already deleted".to_string());
            }
            msg.deleted_at = Some(Utc::now().to_rfc3339());
            Ok(msg.clone())
        })
    }

    pub fn restore_message(&mut self, id: &str) -> Result<BoardMessage, String> {
        self.collab_tx(|store| {
            let msg = store
                .data
                .messages
                .iter_mut()
                .find(|m| m.id == id)
                .ok_or_else(|| "Message not found".to_string())?;
            if msg.deleted_at.is_none() {
                return Err("Message is not deleted".to_string());
            }
            msg.deleted_at = None;
            Ok(msg.clone())
        })
    }

    pub fn purge_by_retention(&mut self, retention_days: Option<i64>) -> Result<usize, String> {
        let Some(days) = retention_days else {
            return Ok(0);
        };
        // Defense in depth: the settings endpoint only ever stores
        // null/7/30, but a non-positive or absurd value must never turn
        // this lazy purge into a wipe (or an overflow panic).
        if days <= 0 || days > 36500 {
            return Ok(0);
        }
        let now = Utc::now();
        let cutoff = now - Duration::days(days);
        let now_str = now.to_rfc3339();

        // No-op fast path: collab_tx always saves, and this runs on
        // every messages_list read — a read must not rewrite the data
        // file (disk-revision bump) when nothing has expired. The scan
        // mirrors the mutation below exactly: unparseable timestamps
        // are never purged.
        let needs_purge = self.data.messages.iter().any(|m| {
            if m.deleted_at.is_none() {
                DateTime::parse_from_rfc3339(&m.created_at)
                    .map(|dt| dt.with_timezone(&Utc) < cutoff)
                    .unwrap_or(false)
            } else {
                m.deleted_at
                    .as_ref()
                    .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
                    .map(|dt| dt.with_timezone(&Utc) < cutoff)
                    .unwrap_or(false)
            }
        });
        if !needs_purge {
            return Ok(0);
        }

        self.collab_tx(|store| {
            let mut affected = 0usize;
            for m in store.data.messages.iter_mut() {
                if m.deleted_at.is_none() {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(&m.created_at) {
                        if dt.with_timezone(&Utc) < cutoff {
                            m.deleted_at = Some(now_str.clone());
                            affected += 1;
                        }
                    }
                }
            }

            let before = store.data.messages.len();
            store.data.messages.retain(|m| {
                let Some(del_str) = &m.deleted_at else {
                    return true;
                };
                match DateTime::parse_from_rfc3339(del_str) {
                    Ok(dt) => dt.with_timezone(&Utc) >= cutoff,
                    Err(_) => true,
                }
            });
            affected += before - store.data.messages.len();
            // Cascade: hard-delete replies whose parent was just purged
            // (or was already gone), so they cannot resurface in the
            // normal board list once the parent is gone (dbg4 #2).
            let surviving: HashSet<String> = store
                .data
                .messages
                .iter()
                .map(|m| m.id.clone())
                .collect();
            let before_cascade = store.data.messages.len();
            store.data.messages.retain(|m| {
                m.parent_id
                    .as_ref()
                    .is_none_or(|pid| surviving.contains(pid))
            });
            affected += before_cascade - store.data.messages.len();
            Ok(affected)
        })
    }

    pub fn list_progress(&self, task_id: Option<&str>) -> Vec<ProgressEntry> {
        let mut out: Vec<ProgressEntry> = self
            .data
            .progress
            .iter()
            .filter(|p| match task_id {
                Some(tid) => p.task_id == tid,
                None => true,
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    pub fn append_progress(
        &mut self,
        task_id: &str,
        author_id: &str,
        body: &str,
    ) -> Result<ProgressEntry, String> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err("Progress body cannot be empty".to_string());
        }
        if trimmed.chars().count() > 4000 {
            return Err("Progress body exceeds 4000 characters".to_string());
        }

        self.collab_tx(|store| {
            if !store.data.tasks.iter().any(|t| t.id == task_id) {
                return Err("Task not found".to_string());
            }
            let entry = ProgressEntry {
                id: uuid::Uuid::new_v4().to_string(),
                task_id: task_id.to_string(),
                author_id: author_id.to_string(),
                body: trimmed.to_string(),
                created_at: Utc::now().to_rfc3339(),
            };
            store.data.progress.push(entry.clone());
            Ok(entry)
        })
    }

    pub fn deliver_task(&mut self, id: &str, actor_id: &str) -> Result<Task, String> {
        self.collab_tx(|store| {
            let task = store
                .data
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| "Task not found".to_string())?;
            if task.completed {
                return Err("Task is already completed".to_string());
            }
            if task.status.as_deref() == Some("delivered") {
                return Err("Task is already delivered".to_string());
            }
            let now = Utc::now().to_rfc3339();
            task.status = Some("delivered".to_string());
            task.updated_at = Some(now.clone());
            let updated = task.clone();

            store.data.audit.push(AuditEntry {
                id: uuid::Uuid::new_v4().to_string(),
                actor_id: actor_id.to_string(),
                channel: "web".to_string(),
                cmd: "tasks_deliver".to_string(),
                summary: format!("deliver task {id}"),
                created_at: now,
            });
            Ok(updated)
        })
    }

    pub fn confirm_delivery(&mut self, id: &str, actor_id: &str) -> Result<Task, String> {
        self.collab_tx(|store| {
            let task = store
                .data
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| "Task not found".to_string())?;
            if task.status.as_deref() != Some("delivered") || task.completed {
                return Err("Task is not in delivered state".to_string());
            }
            let now = Utc::now().to_rfc3339();
            task.completed = true;
            task.completed_at = Some(now.clone());
            task.updated_at = Some(now.clone());
            task.status = None;
            let updated = task.clone();

            store.data.audit.push(AuditEntry {
                id: uuid::Uuid::new_v4().to_string(),
                actor_id: actor_id.to_string(),
                channel: "web".to_string(),
                cmd: "tasks_confirm_delivery".to_string(),
                summary: format!("confirm delivery {id}"),
                created_at: now,
            });
            Ok(updated)
        })
    }

    pub fn return_delivery(
        &mut self,
        id: &str,
        actor_id: &str,
        reason: &str,
    ) -> Result<Task, String> {
        let trimmed_reason = reason.trim();
        if trimmed_reason.is_empty() {
            return Err("Return reason cannot be empty".to_string());
        }
        if trimmed_reason.chars().count() > 4000 {
            return Err("Return reason exceeds 4000 characters".to_string());
        }

        self.collab_tx(|store| {
            let task = store
                .data
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| "Task not found".to_string())?;
            if task.status.as_deref() != Some("delivered") || task.completed {
                return Err("Task is not in delivered state".to_string());
            }
            let now = Utc::now().to_rfc3339();
            task.status = None;
            task.completed = false;
            task.completed_at = None;
            task.updated_at = Some(now.clone());
            let updated = task.clone();

            store.data.progress.push(ProgressEntry {
                id: uuid::Uuid::new_v4().to_string(),
                task_id: id.to_string(),
                author_id: actor_id.to_string(),
                body: format!("退回：{trimmed_reason}"),
                created_at: now.clone(),
            });

            store.data.audit.push(AuditEntry {
                id: uuid::Uuid::new_v4().to_string(),
                actor_id: actor_id.to_string(),
                channel: "web".to_string(),
                cmd: "tasks_return_delivery".to_string(),
                summary: format!("return delivery {id}"),
                created_at: now,
            });
            Ok(updated)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn temp_store() -> (DataStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "module_collab_test_{}.json",
            uuid::Uuid::new_v4()
        ));
        let store = DataStore::for_path(path.clone());
        (store, path)
    }

    fn make_task(id: &str) -> Task {
        Task {
            id: id.to_string(),
            content: "Test task".to_string(),
            deadline: None,
            start_date: None,
            notes: None,
            priority: None,
            status: None,
            parent_id: None,
            order: None,
            completed: false,
            completed_at: None,
            created_at: None,
            updated_at: None,
            extra: HashMap::new(),
        }
    }

    #[test]
    fn deliver_confirm_happy_path() {
        let (mut store, path) = temp_store();
        store.data.tasks.push(make_task("t1"));

        let delivered = store.deliver_task("t1", "u1").unwrap();
        assert_eq!(delivered.status.as_deref(), Some("delivered"));
        assert!(!delivered.completed);

        let confirmed = store.confirm_delivery("t1", "u2").unwrap();
        assert!(confirmed.completed);
        assert!(confirmed.completed_at.is_some());
        assert_eq!(confirmed.status, None);
        assert_eq!(store.data.audit.len(), 2);
        assert_eq!(store.data.audit[0].cmd, "tasks_deliver");
        assert_eq!(store.data.audit[1].cmd, "tasks_confirm_delivery");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn deliver_return_clears_delivered_and_writes_progress() {
        let (mut store, path) = temp_store();
        store.data.tasks.push(make_task("t1"));

        store.deliver_task("t1", "u1").unwrap();
        let returned = store.return_delivery("t1", "u2", "  missing tests  ").unwrap();
        assert_eq!(returned.status, None);
        assert!(!returned.completed);
        assert_eq!(returned.completed_at, None);

        let progress = store.list_progress(Some("t1"));
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].author_id, "u2");
        assert_eq!(progress[0].body, "退回：missing tests");

        assert_eq!(store.data.audit.last().unwrap().cmd, "tasks_return_delivery");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn confirm_without_deliver_errors() {
        let (mut store, path) = temp_store();
        store.data.tasks.push(make_task("t1"));

        let err = store.confirm_delivery("t1", "u1").unwrap_err();
        assert!(!err.is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn post_message_reply_to_reply_errors() {
        let (mut store, path) = temp_store();

        let top = store.post_message("u1", "Top level", None).unwrap();
        let reply = store.post_message("u2", "First reply", Some(&top.id)).unwrap();
        let err = store
            .post_message("u3", "Second reply", Some(&reply.id))
            .unwrap_err();
        assert!(!err.is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn soft_delete_parent_hides_replies_in_normal_list_but_trash_shows_them() {
        let (mut store, path) = temp_store();

        let top = store.post_message("u1", "Parent", None).unwrap();
        let reply = store.post_message("u2", "Child", Some(&top.id)).unwrap();
        store.soft_delete_message(&top.id).unwrap();

        let normal = store.list_messages(false);
        assert!(normal.is_empty());

        let trash = store.list_messages(true);
        assert_eq!(trash.len(), 2);
        assert!(trash.iter().any(|m| m.id == top.id));
        assert!(trash.iter().any(|m| m.id == reply.id));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn purge_none_is_noop() {
        let (mut store, path) = temp_store();
        store.post_message("u1", "Keep me", None).unwrap();

        let affected = store.purge_by_retention(None).unwrap();
        assert_eq!(affected, 0);
        assert_eq!(store.list_messages(true).len(), 1);

        let _ = std::fs::remove_file(path);
    }
}
