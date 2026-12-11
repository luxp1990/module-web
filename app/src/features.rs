//! Store-level implementations for the second multi-user wave:
//! proposals (NL / MCP destructive confirmation), project reviews
//! （复盘）, notifications and Mode-3 dispatches. Cross-workspace
//! orchestration lives in main.rs handlers; everything here operates
//! on a single workspace document inside collab_tx (atomic + saved).

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde_json::{json, Value};

use crate::model::{
    DispatchEntry, NotificationEntry, ProposalEntry, RescheduleRequest, ReviewEntry, Task,
};
use crate::store::DataStore;

pub fn task_assignees(task: &Task) -> Vec<String> {
    task.extra
        .get("assignees")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn task_created_by(task: &Task) -> Option<String> {
    task.extra
        .get("createdBy")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn now_str() -> String {
    Utc::now().to_rfc3339()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ============================ Proposals ============================

/// Commands a proposal may apply on confirm. Deliberately a store-level
/// subset: governance/config commands are never proposal-appliable.
pub const PROPOSAL_APPLIABLE: &[&str] = &[
    "tasks_create",
    "tasks_batch_create",
    "tasks_update",
    "tasks_delete",
    "tasks_batch_delete",
    "tasks_complete",
    "tasks_batch_complete",
    "tasks_cleanup",
    "notes_create",
    "notes_update",
    "notes_delete",
    "reports_delete",
    "undo_undo",
    "undo_clear",
    // NOTE (dbg4 #3): "data_import" / "backups_restore" are deliberately
    // NOT proposal-appliable. They replace/restore the whole library and
    // save to disk inside their own transaction, which escapes the
    // confirm_proposal collab_tx rollback; use the Web direct flow.
];

pub fn proposal_summary_for_op(op: &Value) -> String {
    let cmd = op.get("cmd").and_then(|v| v.as_str()).unwrap_or("?");
    let args = op.get("args").cloned().unwrap_or_else(|| json!({}));
    match cmd {
        "tasks_create" => {
            let c = args
                .get("task")
                .and_then(|t| t.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            format!("新建任务：{c}")
        }
        "tasks_batch_create" => {
            let n = args
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            format!("批量新建 {n} 个任务")
        }
        "tasks_update" => format!(
            "修改任务 {}",
            args.get("id").and_then(|v| v.as_str()).unwrap_or("")
        ),
        "tasks_delete" => format!(
            "删除任务 {}",
            args.get("id").and_then(|v| v.as_str()).unwrap_or("")
        ),
        "tasks_batch_delete" => {
            let n = args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            format!("批量删除 {n} 个任务")
        }
        other => format!("执行 {other}"),
    }
}

impl DataStore {
    pub fn create_proposal(
        &mut self,
        kind: &str,
        author_id: &str,
        channel: &str,
        title: &str,
        ops: Vec<Value>,
    ) -> Result<ProposalEntry, String> {
        if ops.is_empty() {
            return Err("Proposal has no operations".to_string());
        }
        if ops.len() > 200 {
            return Err("Proposal has too many operations (max 200)".to_string());
        }
        // Cap + dedup (dbg10 #8): without these, a Write/Admin MCP
        // token can grow the proposal list without bound by repeating
        // the same destructive call. Expired pendings do not count.
        let now_ts = Utc::now();
        let is_live = |p: &ProposalEntry| -> bool {
            p.status == "pending"
                && DateTime::parse_from_rfc3339(&p.expires_at)
                    .map(|d| d > now_ts)
                    .unwrap_or(true)
        };
        let pending: Vec<&ProposalEntry> =
            self.data.proposals.iter().filter(|p| is_live(p)).collect();
        if pending.len() >= 200 {
            return Err(
                "Too many pending proposals (max 200); decide or wait for expiry first"
                    .to_string(),
            );
        }
        // An identical pending proposal already says the same thing;
        // return it instead of stacking a duplicate.
        if let Some(existing) = pending.iter().find(|p| p.ops == ops) {
            return Ok((*existing).clone());
        }
        for op in &ops {
            let cmd = op
                .get("cmd")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Proposal op missing cmd".to_string())?;
            if !PROPOSAL_APPLIABLE.contains(&cmd) {
                return Err(format!("Command '{cmd}' cannot be applied via proposal"));
            }
        }
        let summary: Vec<String> = ops.iter().map(proposal_summary_for_op).collect();
        let now = Utc::now();
        let proposal = ProposalEntry {
            id: new_id(),
            kind: kind.to_string(),
            author_id: author_id.to_string(),
            channel: channel.to_string(),
            title: title.chars().take(200).collect(),
            ops,
            summary,
            status: "pending".to_string(),
            created_at: now.to_rfc3339(),
            expires_at: (now + Duration::hours(24)).to_rfc3339(),
            decided_by: None,
            decided_at: None,
        };
        let out = proposal.clone();
        self.collab_tx(|store| {
            store.data.proposals.push(proposal);
            Ok(out)
        })
    }

    /// Lazily flip overdue pending proposals to "expired" in memory
    /// only — no save. Callers inside a transaction persist the flip
    /// atomically with their own write; read paths never call this
    /// (dbg4 #4).
    fn expire_proposals_in_memory(&mut self) {
        let now = Utc::now();
        for p in self.data.proposals.iter_mut() {
            if p.status == "pending" {
                if let Ok(exp) = DateTime::parse_from_rfc3339(&p.expires_at) {
                    if exp.with_timezone(&Utc) <= now {
                        p.status = "expired".to_string();
                    }
                }
            }
        }
    }

    /// Effective status for display: an overdue pending proposal reads
    /// as "expired" without touching the stored document, so read
    /// endpoints (incl. archived workspaces) never write to disk.
    fn effective_proposal_status(p: &ProposalEntry) -> String {
        if p.status == "pending" {
            if let Ok(exp) = DateTime::parse_from_rfc3339(&p.expires_at) {
                if exp.with_timezone(&Utc) <= Utc::now() {
                    return "expired".to_string();
                }
            }
        }
        p.status.clone()
    }

    pub fn list_proposals(&self) -> Vec<ProposalEntry> {
        let mut out: Vec<ProposalEntry> = self
            .data
            .proposals
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p.status = Self::effective_proposal_status(&p);
                p
            })
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn get_proposal(&self, id: &str) -> Option<ProposalEntry> {
        self.data.proposals.iter().find(|p| p.id == id).map(|p| {
            let mut p = p.clone();
            p.status = Self::effective_proposal_status(&p);
            p
        })
    }

    /// Apply one proposal op at store level. Returns a result line.
    fn apply_proposal_op(&mut self, op: &Value) -> Result<String, String> {
        let cmd = op
            .get("cmd")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "op missing cmd".to_string())?;
        let args = op.get("args").cloned().unwrap_or_else(|| json!({}));
        let summary = proposal_summary_for_op(op);
        match cmd {
            "tasks_create" => {
                let task: Task = serde_json::from_value(
                    args.get("task").cloned().unwrap_or_else(|| json!({})),
                )
                .map_err(|e| format!("tasks_create: {e}"))?;
                self.create_task(task)?;
            }
            "tasks_batch_create" => {
                let tasks: Vec<Task> = serde_json::from_value(
                    args.get("tasks").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("tasks_batch_create: {e}"))?;
                self.batch_create_tasks(tasks)?;
            }
            "tasks_update" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("tasks_update: missing id")?;
                let updates = args
                    .get("updates")
                    .cloned()
                    .ok_or("tasks_update: missing updates")?;
                self.update_task(id, updates)?;
            }
            "tasks_delete" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("tasks_delete: missing id")?;
                self.delete_task(id)?;
            }
            "tasks_batch_delete" => {
                let ids: Vec<String> = serde_json::from_value(
                    args.get("ids").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("tasks_batch_delete: {e}"))?;
                self.batch_delete_tasks(ids)?;
            }
            "tasks_complete" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("tasks_complete: missing id")?;
                self.complete_task(id)?;
            }
            "tasks_batch_complete" => {
                let ids: Vec<String> = serde_json::from_value(
                    args.get("ids").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| format!("tasks_batch_complete: {e}"))?;
                self.batch_complete_tasks(ids)?;
            }
            "tasks_cleanup" => {
                self.cleanup_tasks()?;
            }
            "notes_create" => {
                let input = args
                    .get("input")
                    .cloned()
                    .ok_or("notes_create: missing input")?;
                self.create_note(input)?;
            }
            "notes_update" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("notes_update: missing id")?;
                let updates = args
                    .get("updates")
                    .cloned()
                    .ok_or("notes_update: missing updates")?;
                self.update_note(id, updates)?;
            }
            "notes_delete" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("notes_delete: missing id")?;
                self.delete_note(id)?;
            }
            "reports_delete" => {
                let wid = args
                    .get("weekId")
                    .and_then(|v| v.as_str())
                    .ok_or("reports_delete: missing weekId")?;
                self.delete_report(wid)?;
            }
            "undo_undo" => {
                self.undo()?;
            }
            "undo_clear" => {
                self.clear_undo();
            }
            // "data_import" / "backups_restore" intentionally have no
            // arm here: they are not in PROPOSAL_APPLIABLE (dbg4 #3).
            other => return Err(format!("Command '{other}' cannot be applied via proposal")),
        }
        Ok(summary)
    }

    /// Confirm a proposal: apply selected ops (default: all) atomically
    /// — the whole proposal runs inside one collab_tx snapshot, so a
    /// failing op rolls back every earlier op.
    pub fn confirm_proposal(
        &mut self,
        id: &str,
        decider_id: &str,
        selected: Option<Vec<usize>>,
    ) -> Result<ProposalEntry, String> {
        let proposal = self
            .data
            .proposals
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or_else(|| "Proposal not found".to_string())?;
        if proposal.status == "expired" {
            return Err("Proposal has expired".to_string());
        }
        if proposal.status != "pending" {
            return Err(format!("Proposal is already {}", proposal.status));
        }
        let indexes: Vec<usize> = match selected {
            Some(sel) => {
                let mut s: Vec<usize> = sel
                    .into_iter()
                    .filter(|i| *i < proposal.ops.len())
                    .collect();
                s.sort_unstable();
                s.dedup();
                if s.is_empty() {
                    return Err("No operations selected".to_string());
                }
                s
            }
            None => (0..proposal.ops.len()).collect(),
        };
        let ops: Vec<Value> = indexes
            .iter()
            .map(|i| proposal.ops[*i].clone())
            .collect();
        let pid = id.to_string();
        let decider = decider_id.to_string();
        self.collab_tx(|store| {
            // Expire overdue proposals inside this transaction so the
            // flip persists atomically with the decision (dbg4 #4).
            store.expire_proposals_in_memory();
            // Recheck inside the transaction: the snapshot the closure
            // runs on is authoritative, so a status flip or expiry
            // that landed after the outer check still blocks applying.
            {
                let p = store
                    .data
                    .proposals
                    .iter()
                    .find(|p| p.id == pid)
                    .ok_or_else(|| "Proposal not found".to_string())?;
                if p.status != "pending" {
                    return Err(format!("Proposal is already {}", p.status));
                }
                if let Ok(exp) = DateTime::parse_from_rfc3339(&p.expires_at) {
                    if exp.with_timezone(&Utc) <= Utc::now() {
                        return Err("Proposal has expired".to_string());
                    }
                }
            }
            for op in &ops {
                store.apply_proposal_op(op)?;
            }
            let p = store
                .data
                .proposals
                .iter_mut()
                .find(|p| p.id == pid)
                .ok_or_else(|| "Proposal not found".to_string())?;
            p.status = "confirmed".to_string();
            p.decided_by = Some(decider);
            p.decided_at = Some(now_str());
            Ok(p.clone())
        })
    }

    pub fn reject_proposal(
        &mut self,
        id: &str,
        decider_id: &str,
    ) -> Result<ProposalEntry, String> {
        let decider = decider_id.to_string();
        let pid = id.to_string();
        self.collab_tx(|store| {
            store.expire_proposals_in_memory();
            let p = store
                .data
                .proposals
                .iter_mut()
                .find(|p| p.id == pid)
                .ok_or_else(|| "Proposal not found".to_string())?;
            if p.status == "expired" {
                return Err("Proposal has expired".to_string());
            }
            if p.status != "pending" {
                return Err(format!("Proposal is already {}", p.status));
            }
            p.status = "rejected".to_string();
            p.decided_by = Some(decider);
            p.decided_at = Some(now_str());
            Ok(p.clone())
        })
    }
}

// ============================ Reviews （复盘） ============================

/// (period_id, start, end) for a period kind relative to `today`:
/// offset 0 = current period, -1 = last completed period.
pub fn period_range(kind: &str, today: NaiveDate, offset: i64) -> Option<(String, NaiveDate, NaiveDate)> {
    match kind {
        "week" => {
            let monday = today - Duration::days(today.weekday().num_days_from_monday() as i64);
            let start = monday + Duration::days(offset * 7);
            let end = start + Duration::days(6);
            let iso = start.iso_week();
            Some((format!("{}-W{:02}", iso.year(), iso.week()), start, end))
        }
        "month" => {
            let (mut y, mut m) = (today.year(), today.month() as i64 + offset);
            while m < 1 {
                m += 12;
                y -= 1;
            }
            while m > 12 {
                m -= 12;
                y += 1;
            }
            let start = NaiveDate::from_ymd_opt(y, m as u32, 1)?;
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let end = NaiveDate::from_ymd_opt(ny, nm as u32, 1)? - Duration::days(1);
            Some((format!("{y:04}-{m:02}"), start, end))
        }
        "quarter" => {
            let q = (today.month() - 1) / 3;
            let cur_start_month = q * 3 + 1;
            let base = NaiveDate::from_ymd_opt(today.year(), cur_start_month, 1)?;
            // Shift by whole quarters via month arithmetic.
            let total_months = today.year() * 12 + (cur_start_month as i32 - 1) + (offset as i32) * 3;
            let y = total_months.div_euclid(12);
            let m = (total_months.rem_euclid(12) + 1) as u32;
            let start = NaiveDate::from_ymd_opt(y, m, 1)?;
            let _ = base;
            let (ny, nm) = {
                let t = y * 12 + (m as i32 - 1) + 3;
                (t.div_euclid(12), (t.rem_euclid(12) + 1) as u32)
            };
            let end = NaiveDate::from_ymd_opt(ny, nm, 1)? - Duration::days(1);
            let quarter = (m - 1) / 3 + 1;
            Some((format!("{y:04}-Q{quarter}"), start, end))
        }
        _ => None,
    }
}

fn date_in_range(iso: &str, start: NaiveDate, end: NaiveDate) -> bool {
    // Accepts "YYYY-MM-DD" and RFC3339 timestamps. `iso.get(..10)`
    // returns None when byte 10 splits a multi-byte char (e.g. the
    // '月' in "2026年12月01日"); fall back to the whole string so the
    // parse fails cleanly instead of panicking (dbg4 #1).
    let d = iso.get(..10).unwrap_or(iso);
    match NaiveDate::parse_from_str(d, "%Y-%m-%d") {
        Ok(date) => date >= start && date <= end,
        Err(_) => false,
    }
}

impl DataStore {
    /// Build the classified ledger （分类流水账） for a period. When an AI
    /// draft is attached later it lives in ReviewEntry.ai_draft and the
    /// review stays unpublished until reviews_confirm.
    pub fn generate_review(
        &mut self,
        period_kind: &str,
        period_id_req: Option<&str>,
    ) -> Result<ReviewEntry, String> {
        self.collab_tx(|store| store.generate_review_inner(period_kind, period_id_req, false))
    }

    /// Transaction-free core of generate_review: pushes the review
    /// without saving, so ensure_auto_review can generate + confirm
    /// atomically in one collab_tx (dbg4 #5).
    fn generate_review_inner(
        &mut self,
        period_kind: &str,
        period_id_req: Option<&str>,
        mark_auto: bool,
    ) -> Result<ReviewEntry, String> {
        let today = Utc::now().date_naive();
        // Resolve the requested period: explicit id scans offsets
        // -8..=0, default is the last completed period.
        let mut found: Option<(String, NaiveDate, NaiveDate)> = None;
        for offset in (if period_id_req.is_some() { -8 } else { -1 })..=0 {
            if let Some((pid, s, e)) = period_range(period_kind, today, offset) {
                if period_id_req.map(|r| r == pid).unwrap_or(offset == -1) {
                    found = Some((pid, s, e));
                    break;
                }
            }
        }
        let (period_id, start, end) = found.ok_or_else(|| {
            format!("Cannot resolve period for kind '{period_kind}'")
        })?;
        if self
            .data
            .reviews
            .iter()
            .any(|r| r.period_kind == period_kind && r.period_id == period_id)
        {
            return Err(format!(
                "Review for {period_kind} {period_id} already exists"
            ));
        }
        let start_s = start.format("%Y-%m-%d").to_string();
        let end_s = end.format("%Y-%m-%d").to_string();

        let mut completed = vec![];
        let mut delivered_pending = vec![];
        let mut overdue = vec![];
        let mut created_count = 0usize;
        for t in &self.data.tasks {
            if t.completed {
                if let Some(at) = t.completed_at.as_deref() {
                    if date_in_range(at, start, end) {
                        completed.push(json!({
                            "id": t.id, "content": t.content,
                            "completedAt": at, "assignees": task_assignees(t),
                        }));
                    }
                }
            } else if t.status.as_deref() == Some("delivered") {
                delivered_pending.push(json!({
                    "id": t.id, "content": t.content,
                    "deadline": t.deadline, "assignees": task_assignees(t),
                }));
            }
            if !t.completed {
                if let Some(d) = t.deadline.as_deref() {
                    if date_in_range(d, start, end) && d < today.format("%Y-%m-%d").to_string().as_str() {
                        overdue.push(json!({
                            "id": t.id, "content": t.content,
                            "deadline": d, "assignees": task_assignees(t),
                        }));
                    }
                }
            }
            if let Some(c) = t.created_at.as_deref() {
                if date_in_range(c, start, end) {
                    created_count += 1;
                }
            }
        }
        let progress_in: Vec<Value> = self
            .data
            .progress
            .iter()
            .filter(|p| date_in_range(&p.created_at, start, end))
            .map(|p| {
                json!({
                    "taskId": p.task_id, "authorId": p.author_id,
                    "body": p.body, "createdAt": p.created_at,
                })
            })
            .collect();
        let messages_in: Vec<Value> = self
            .data
            .messages
            .iter()
            .filter(|m| m.deleted_at.is_none() && date_in_range(&m.created_at, start, end))
            .map(|m| {
                json!({
                    "authorId": m.author_id, "body": m.body,
                    "createdAt": m.created_at,
                })
            })
            .collect();

        let ledger = json!({
            "periodKind": period_kind,
            "periodId": period_id,
            "start": start_s,
            "end": end_s,
            "completed": completed,
            "deliveredPending": delivered_pending,
            "overdue": overdue,
            "createdCount": created_count,
            "progress": progress_in,
            "messages": messages_in,
        });
        let mut ledger = ledger;
        if mark_auto {
            if let Some(obj) = ledger.as_object_mut() {
                obj.insert("autoGenerated".to_string(), json!(true));
            }
        }
        let review = ReviewEntry {
            id: new_id(),
            period_kind: period_kind.to_string(),
            period_id,
            ledger,
            ai_draft: None,
            confirmed_by: None,
            created_at: now_str(),
        };
        let out = review.clone();
        self.data.reviews.push(review);
        Ok(out)
    }

    pub fn list_reviews(&self) -> Vec<ReviewEntry> {
        let mut out = self.data.reviews.clone();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn set_review_ai_draft(
        &mut self,
        id: &str,
        draft: &str,
    ) -> Result<ReviewEntry, String> {
        let rid = id.to_string();
        let draft = draft.to_string();
        self.collab_tx(|store| {
            let r = store
                .data
                .reviews
                .iter_mut()
                .find(|r| r.id == rid)
                .ok_or_else(|| "Review not found".to_string())?;
            if r.confirmed_by.is_some() {
                return Err("Review is already published".to_string());
            }
            r.ai_draft = Some(draft);
            Ok(r.clone())
        })
    }

    pub fn confirm_review(
        &mut self,
        id: &str,
        confirmer_id: &str,
    ) -> Result<ReviewEntry, String> {
        self.collab_tx(|store| store.confirm_review_inner(id, confirmer_id))
    }

    /// Transaction-free core of confirm_review (dbg4 #5).
    fn confirm_review_inner(
        &mut self,
        id: &str,
        confirmer_id: &str,
    ) -> Result<ReviewEntry, String> {
        let rid = id.to_string();
        let confirmer = confirmer_id.to_string();
        {
            let r = self
                .data
                .reviews
                .iter_mut()
                .find(|r| r.id == rid)
                .ok_or_else(|| "Review not found".to_string())?;
            if r.confirmed_by.is_some() {
                return Err("Review is already published".to_string());
            }
            r.confirmed_by = Some(confirmer);
            Ok(r.clone())
        }
    }

    /// Auto-generation hook: if an auto period is configured and the
    /// last completed period has no review yet, generate its ledger.
    /// Ledger-only reviews (no AI) are published immediately as the
    /// classified ledger; AI drafts still wait for confirmation.
    pub fn ensure_auto_review(&mut self, period_kind: &str) -> Result<Option<ReviewEntry>, String> {
        let today = Utc::now().date_naive();
        let Some((pid, _, _)) = period_range(period_kind, today, -1) else {
            return Ok(None);
        };
        if let Some(existing) = self
            .data
            .reviews
            .iter()
            .find(|r| r.period_kind == period_kind && r.period_id == pid)
        {
            if existing.confirmed_by.is_some() {
                return Ok(None);
            }
            // A leftover unpublished review from a failed two-step
            // attempt: retry confirming it — but only if it was
            // auto-generated (ledger marker). A user-created draft stays
            // unpublished until the user confirms it (dbg4 #5).
            let auto = existing
                .ledger
                .get("autoGenerated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !auto {
                return Ok(None);
            }
            let rid = existing.id.clone();
            let published = self.confirm_review(&rid, "system")?;
            return Ok(Some(published));
        }
        // Generate + confirm in ONE transaction: a confirm failure no
        // longer leaves a stuck unpublished review behind (dbg4 #5).
        self.collab_tx(|store| {
            let review = store.generate_review_inner(period_kind, Some(&pid), true)?;
            let rid = review.id.clone();
            let published = store.confirm_review_inner(&rid, "system")?;
            Ok(Some(published))
        })
    }
}

// ============================ Notifications ============================

impl DataStore {
    pub fn push_notification(
        &mut self,
        recipient_id: &str,
        kind: &str,
        payload: Value,
    ) -> Result<NotificationEntry, String> {
        let entry = NotificationEntry {
            id: new_id(),
            recipient_id: recipient_id.to_string(),
            kind: kind.to_string(),
            payload,
            read: false,
            created_at: now_str(),
        };
        let out = entry.clone();
        self.collab_tx(|store| {
            store.data.notifications.push(entry);
            // Keep the inbox bounded: newest 500 per recipient.
            let mut mine: Vec<usize> = store
                .data
                .notifications
                .iter()
                .enumerate()
                .filter(|(_, n)| n.recipient_id == recipient_id)
                .map(|(i, _)| i)
                .collect();
            if mine.len() > 500 {
                let drop_n = mine.len() - 500;
                let drop_idx: std::collections::HashSet<usize> =
                    mine.drain(..drop_n).collect();
                let mut idx = 0usize;
                store.data.notifications.retain(|_| {
                    let keep = !drop_idx.contains(&idx);
                    idx += 1;
                    keep
                });
            }
            Ok(out)
        })
    }

    pub fn list_notifications(
        &self,
        recipient_id: &str,
        kind: Option<&str>,
    ) -> Vec<NotificationEntry> {
        let mut out: Vec<NotificationEntry> = self
            .data
            .notifications
            .iter()
            .filter(|n| n.recipient_id == recipient_id)
            .filter(|n| kind.map(|k| n.kind == k).unwrap_or(true))
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn mark_notification_read(
        &mut self,
        recipient_id: &str,
        id: &str,
    ) -> Result<NotificationEntry, String> {
        let rid = recipient_id.to_string();
        let nid = id.to_string();
        self.collab_tx(|store| {
            let n = store
                .data
                .notifications
                .iter_mut()
                .find(|n| n.id == nid && n.recipient_id == rid)
                .ok_or_else(|| "Notification not found".to_string())?;
            n.read = true;
            Ok(n.clone())
        })
    }

    /// Lazy due-soon generation: one "due" notification per task per
    /// day for tasks assigned to the user, due today/tomorrow or
    /// overdue. Dedup key lives in the payload.
    pub fn ensure_due_notifications(
        &mut self,
        recipient_id: &str,
        due_tasks: Vec<(String, String, String, Option<String>)>, // (dedup key, ws id, title, deadline)
    ) -> Result<usize, String> {
        let mut created = 0usize;
        for (key, ws_id, title, deadline) in due_tasks {
            let exists = self.data.notifications.iter().any(|n| {
                n.recipient_id == recipient_id
                    && n.kind == "due"
                    && n.payload.get("dedup").and_then(|v| v.as_str()) == Some(key.as_str())
            });
            if !exists {
                self.push_notification(
                    recipient_id,
                    "due",
                    json!({
                        "workspaceId": ws_id, "title": title,
                        "deadline": deadline, "dedup": key,
                    }),
                )?;
                created += 1;
            }
        }
        Ok(created)
    }
}

// ============================ Dispatches (Mode 3) ============================

impl DataStore {
    pub fn create_dispatch(
        &mut self,
        title: &str,
        body: Option<&str>,
        deadline: Option<&str>,
        priority: Option<&str>,
        assignee_id: &str,
        created_by: &str,
        suggested_parent_path: Vec<String>,
    ) -> Result<DispatchEntry, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("Dispatch title cannot be empty".to_string());
        }
        if title.chars().count() > 500 {
            return Err("Dispatch title exceeds 500 characters".to_string());
        }
        // Same bounds as board messages / progress entries (dbg4 #6).
        let body = match body {
            Some(b) if b.chars().count() > 4000 => {
                return Err("Dispatch body exceeds 4000 characters".to_string());
            }
            other => other,
        };
        let deadline = match deadline {
            Some(d) => Self::normalize_task_date(d, true)?.map(|v| v),
            None => None,
        };
        let priority = match priority {
            Some(p) => match Self::canonical_priority(p) {
                Some(canon) => Some(canon),
                None => return Err("Invalid dispatch priority".to_string()),
            },
            None => None,
        };
        let entry = DispatchEntry {
            id: new_id(),
            title: title.to_string(),
            body: body.map(|s| s.to_string()),
            deadline,
            priority,
            assignee_id: assignee_id.to_string(),
            created_by: created_by.to_string(),
            status: "inbox".to_string(),
            suggested_parent_path,
            member_task_id: None,
            member_workspace_id: None,
            reject_reason: None,
            reschedule: None,
            created_at: now_str(),
            updated_at: None,
        };
        let out = entry.clone();
        self.collab_tx(|store| {
            store.data.dispatches.push(entry);
            Ok(out)
        })
    }

    pub fn list_dispatches(&self) -> Vec<DispatchEntry> {
        let mut out = self.data.dispatches.clone();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn get_dispatch(&self, id: &str) -> Option<DispatchEntry> {
        self.data.dispatches.iter().find(|d| d.id == id).cloned()
    }

    pub fn update_dispatch<F>(&mut self, id: &str, f: F) -> Result<DispatchEntry, String>
    where
        F: FnOnce(&mut DispatchEntry) -> Result<(), String>,
    {
        let did = id.to_string();
        self.collab_tx(|store| {
            let d = store
                .data
                .dispatches
                .iter_mut()
                .find(|d| d.id == did)
                .ok_or_else(|| "Dispatch not found".to_string())?;
            f(d)?;
            d.updated_at = Some(now_str());
            Ok(d.clone())
        })
    }

    pub fn request_reschedule(
        &mut self,
        id: &str,
        new_deadline: &str,
        reason: &str,
    ) -> Result<DispatchEntry, String> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err("Reschedule reason cannot be empty".to_string());
        }
        if reason.chars().count() > 4000 {
            return Err("Reschedule reason exceeds 4000 characters".to_string());
        }
        if new_deadline.trim().is_empty() {
            return Err("New deadline cannot be empty".to_string());
        }
        // Validate the date with the same rule as task dates so a bad
        // value cannot be copied onto the dispatch deadline (dbg4 #6).
        let new_deadline = Self::normalize_task_date(new_deadline, true)?
            .ok_or_else(|| "New deadline cannot be empty".to_string())?;
        let req = RescheduleRequest {
            requested_deadline: new_deadline.to_string(),
            reason: reason.to_string(),
            status: "pending".to_string(),
            requested_at: now_str(),
            decided_by: None,
        };
        self.update_dispatch(id, move |d| {
            if !matches!(d.status.as_str(), "accepted" | "inbox" | "returned") {
                return Err(format!(
                    "Cannot request reschedule while dispatch is {}",
                    d.status
                ));
            }
            if d.reschedule
                .as_ref()
                .map(|r| r.status == "pending")
                .unwrap_or(false)
            {
                return Err("A reschedule request is already pending".to_string());
            }
            d.reschedule = Some(req);
            Ok(())
        })
    }

    pub fn decide_reschedule(
        &mut self,
        id: &str,
        approve: bool,
        decider_id: &str,
    ) -> Result<DispatchEntry, String> {
        let decider = decider_id.to_string();
        self.update_dispatch(id, move |d| {
            // A pending request must not mutate a dispatch that has
            // already moved past the planning stage.
            if !matches!(d.status.as_str(), "accepted" | "inbox" | "returned") {
                return Err(format!(
                    "Cannot decide reschedule while dispatch is {}",
                    d.status
                ));
            }
            let r = d
                .reschedule
                .as_mut()
                .ok_or_else(|| "No reschedule request".to_string())?;
            if r.status != "pending" {
                return Err("Reschedule request already decided".to_string());
            }
            r.status = if approve { "approved" } else { "rejected" }.to_string();
            r.decided_by = Some(decider);
            if approve {
                d.deadline = Some(r.requested_deadline.clone());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DataStore;
    use std::path::PathBuf;

    fn temp_store() -> (DataStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "module_features_test_{}.json",
            uuid::Uuid::new_v4()
        ));
        (DataStore::for_path(path.clone()), path)
    }

    #[test]
    fn proposal_confirm_applies_and_reject_blocks() {
        let (mut store, path) = temp_store();
        let p = store
            .create_proposal(
                "ops",
                "u1",
                "web",
                "t",
                vec![json!({"cmd":"tasks_create","args":{"task":{"content":"hello"}}})],
            )
            .unwrap();
        let confirmed = store.confirm_proposal(&p.id, "u2", None).unwrap();
        assert_eq!(confirmed.status, "confirmed");
        assert_eq!(store.data.tasks.len(), 1);
        assert_eq!(store.data.tasks[0].content, "hello");
        let err = store.confirm_proposal(&p.id, "u2", None).unwrap_err();
        assert!(err.contains("already"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn proposal_dedup_returns_existing_and_cap_blocks_overflow() {
        let (mut store, path) = temp_store();
        let ops = vec![json!({"cmd":"tasks_create","args":{"task":{"content":"hello"}}})];
        let p1 = store
            .create_proposal("ops", "u1", "mcp", "t", ops.clone())
            .unwrap();
        // Same ops from another author/channel is the same proposal.
        let p2 = store
            .create_proposal("ops", "u2", "mcp", "t2", ops.clone())
            .unwrap();
        assert_eq!(p1.id, p2.id);
        assert_eq!(store.data.proposals.len(), 1);
        for i in 0..199 {
            store
                .create_proposal(
                    "ops",
                    "u1",
                    "mcp",
                    "t",
                    vec![json!({"cmd":"tasks_create","args":{"task":{"content":format!("task {i}")}}})],
                )
                .unwrap();
        }
        assert_eq!(store.data.proposals.len(), 200);
        let err = store
            .create_proposal(
                "ops",
                "u1",
                "mcp",
                "t",
                vec![json!({"cmd":"tasks_create","args":{"task":{"content":"one too many"}}})],
            )
            .unwrap_err();
        assert!(err.contains("Too many pending proposals"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn proposal_rejects_unappliable_command() {
        let (mut store, path) = temp_store();
        let err = store
            .create_proposal(
                "ops",
                "u1",
                "mcp",
                "t",
                vec![json!({"cmd":"workspace_dissolve","args":{}})],
            )
            .unwrap_err();
        assert!(err.contains("cannot be applied"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn review_generate_and_confirm() {
        let (mut store, path) = temp_store();
        let r = store.generate_review("month", None).unwrap();
        assert_eq!(r.period_kind, "month");
        assert!(r.confirmed_by.is_none());
        let c = store.confirm_review(&r.id, "pm1").unwrap();
        assert_eq!(c.confirmed_by.as_deref(), Some("pm1"));
        // Duplicate period rejected.
        assert!(store.generate_review("month", Some(&r.period_id)).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn dispatch_reschedule_flow() {
        let (mut store, path) = temp_store();
        let d = store
            .create_dispatch("task", None, Some("2026-12-20"), None, "m1", "pm1", vec![])
            .unwrap();
        store
            .update_dispatch(&d.id, |x| {
                x.status = "accepted".to_string();
                Ok(())
            })
            .unwrap();
        store
            .request_reschedule(&d.id, "2026-12-25", "busy")
            .unwrap();
        let decided = store.decide_reschedule(&d.id, true, "pm1").unwrap();
        assert_eq!(decided.deadline.as_deref(), Some("2026-12-25"));
        assert_eq!(decided.reschedule.unwrap().status, "approved");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn notification_dedup_due() {
        let (mut store, path) = temp_store();
        let items = vec![(
            "k1".to_string(),
            "ws1".to_string(),
            "t".to_string(),
            Some("2026-12-08".to_string()),
        )];
        assert_eq!(store.ensure_due_notifications("u1", items.clone()).unwrap(), 1);
        assert_eq!(store.ensure_due_notifications("u1", items).unwrap(), 0);
        assert_eq!(store.list_notifications("u1", Some("due")).len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn period_ranges() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let (pid, s, e) = period_range("month", today, -1).unwrap();
        assert_eq!(pid, "2026-11");
        assert_eq!(s, NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        assert_eq!(e, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        let (pid, _, _) = period_range("quarter", today, -1).unwrap();
        assert_eq!(pid, "2026-Q3");
        let (pid, _, _) = period_range("week", today, -1).unwrap();
        assert!(pid.starts_with("2026-W"));
    }
}
