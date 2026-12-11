use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{McpScope, PrivacyTier, Role, WorkspaceMode};

const INVITE_TTL_SECS: i64 = 7 * 24 * 3600;
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Argon2 PHC of a throwaway password, used only to keep verify timing
/// uniform for unknown usernames.
const DUMMY_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$pcJDTxULEprG5Iaolvb0Ww$za/YI3BZQ2YuzhYANhVp+utxPxVcFjYvv6Cg+Vwv+a0";

/// Strict lock hierarchy: Meta (1) -> Workspace (2) -> Secrets (3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LockLevel {
    None = 0,
    Meta = 1,
    Workspace = 2,
    Secrets = 3,
}

thread_local! {
    static LOCK_STACK: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Mutex wrapper that enforces `meta -> workspace -> secrets` lock ordering at runtime.
pub struct OrderedMutex<T> {
    level: LockLevel,
    inner: Mutex<T>,
}

pub struct OrderedGuard<'a, T> {
    level: u8,
    guard: MutexGuard<'a, T>,
}

impl<T> OrderedMutex<T> {
    pub fn new(level: LockLevel, val: T) -> Self {
        Self {
            level,
            inner: Mutex::new(val),
        }
    }

    pub fn lock(&self) -> OrderedGuard<'_, T> {
        let target = self.level as u8;
        LOCK_STACK.with(|s| {
            let mut stack = s.borrow_mut();
            let cur = stack.last().copied().unwrap_or(0);
            assert!(
                cur < target,
                "Lock order violation: attempted to acquire {:?} ({}) while holding level {}",
                self.level,
                target,
                cur
            );
            stack.push(target);
        });
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        OrderedGuard {
            level: target,
            guard,
        }
    }
}

impl<T> Deref for OrderedGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for OrderedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> Drop for OrderedGuard<'_, T> {
    fn drop(&mut self) {
        // Remove the last matching level, wherever it sits: guards may
        // be dropped out of order, and restoring a single scalar used
        // to lose track of still-held higher-level locks.
        LOCK_STACK.with(|s| {
            let mut stack = s.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|&l| l == self.level) {
                stack.remove(pos);
            }
        });
    }
}

/// Startup single-instance flock guard on `<data_dir>/.instance.lock`.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        let lock_path = data_dir.join(".instance.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("Failed to open instance lock {}: {}", lock_path.display(), e))?;

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            const LOCK_EX: std::os::raw::c_int = 2;
            const LOCK_NB: std::os::raw::c_int = 4;
            unsafe extern "C" {
                fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
            }
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc != 0 {
                return Err(format!(
                    "Another module-web-server instance is already running for {}",
                    data_dir.display()
                ));
            }
        }

        Ok(Self { _file: file })
    }
}

/// Validate workspace_id to prevent path traversal and invalid filenames.
pub fn validate_workspace_id(workspace_id: &str) -> Result<(), String> {
    if workspace_id.is_empty()
        || workspace_id.len() > 128
        || !workspace_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("Invalid workspace_id: {:?}", workspace_id));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub user_id: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub mode: WorkspaceMode,
    #[serde(default)]
    pub privacy_tier: PrivacyTier,
    /// Hidden creator fallback for Squad (Mode 2) dissolve / member removal,
    /// and initial PM for Project (Mode 1) / Owner for Personal.
    pub creator_id: String,
    #[serde(default)]
    pub allow_member_create_under_non_assigned: bool,
    /// Message board retention in days: None = never expire (default), Some(7 | 30).
    #[serde(default)]
    pub message_retention_days: Option<u32>,
    /// Lifecycle: archived workspaces are read-only; deleted ones are in
    /// the trash (hidden from resolve, restorable by creator/PM).
    #[serde(default)]
    pub archived_at: Option<i64>,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    /// Auto review period: "week" | "month" | "quarter" (None = manual only).
    #[serde(default)]
    pub review_period: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipRecord {
    pub workspace_id: String,
    pub user_id: String,
    pub role: Role,
    pub joined_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteRecord {
    pub token_hash: String,
    pub workspace_id: String,
    pub role: Role,
    pub created_by: String,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub used_at: Option<i64>,
    #[serde(default)]
    pub used_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTokenRecord {
    pub token_hash: String,
    pub user_id: String,
    pub workspace_id: String,
    pub scope: McpScope,
    pub label: String,
    /// True only for the static environment token mapped by
    /// ensure_env_mcp_token. The label is user-controllable, so rotation
    /// must filter on this flag, never on the label (dbg2 #2).
    #[serde(default)]
    pub is_env_token: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaData {
    pub schema_version: u32,
    #[serde(default)]
    pub users: HashMap<String, UserRecord>,
    /// Keyed by sha256_hex(session_token).
    #[serde(default)]
    pub sessions: HashMap<String, SessionRecord>,
    #[serde(default)]
    pub workspaces: HashMap<String, WorkspaceRecord>,
    #[serde(default)]
    pub memberships: Vec<MembershipRecord>,
    /// Keyed by sha256_hex(invite_token).
    #[serde(default)]
    pub invites: HashMap<String, InviteRecord>,
    /// Keyed by sha256_hex(mcp_bearer_token).
    #[serde(default)]
    pub mcp_tokens: HashMap<String, McpTokenRecord>,
}

impl Default for MetaData {
    fn default() -> Self {
        Self {
            schema_version: 2,
            users: HashMap::new(),
            sessions: HashMap::new(),
            workspaces: HashMap::new(),
            memberships: Vec::new(),
            invites: HashMap::new(),
            mcp_tokens: HashMap::new(),
        }
    }
}

pub struct MetaStore {
    pub path: PathBuf,
    pub data: MetaData,
}

impl MetaStore {
    pub fn load(path: &Path) -> Self {
        let data = match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
                panic!(
                    "module-web: {} is corrupted ({}); refusing to start with empty meta store",
                    path.display(),
                    e
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => MetaData::default(),
            Err(e) => panic!("module-web: cannot read {}: {}", path.display(), e),
        };
        Self {
            path: path.to_path_buf(),
            data,
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let raw = serde_json::to_string_pretty(&self.data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        atomic_write_file(&self.path, raw.as_bytes(), true)
    }

    pub fn is_setup(&self) -> bool {
        !self.data.users.is_empty()
    }

    pub fn create_initial_owner(&mut self, username: &str, password: &str) -> Result<String, String> {
        // Hash outside the Meta lock when possible: Argon2 takes ~50ms
        // and the lock gates every session validation (dbg2 #1). Callers
        // in spawn_blocking should hash first, then use the _with_hash
        // variant while holding the lock.
        let hash = hash_password(password)?;
        self.create_initial_owner_with_hash(username, &hash)
    }

    pub fn create_initial_owner_with_hash(&mut self, username: &str, hash: &str) -> Result<String, String> {
        if self.data.users.values().any(|u| u.username == username) {
            return Err("Username already exists".to_string());
        }
        let user_id = uuid::Uuid::new_v4().to_string();
        // Adopt a migrated Personal workspace that has no members yet
        // (v1 data migrated before any account existed) instead of
        // creating a second empty one and orphaning the migrated data.
        let adopt_ws_id = self
            .data
            .workspaces
            .values()
            .find(|ws| {
                ws.mode == WorkspaceMode::Personal
                    && !self
                        .data
                        .memberships
                        .iter()
                        .any(|m| m.workspace_id == ws.id)
            })
            .map(|ws| ws.id.clone());
        let ws_id = adopt_ws_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let now = chrono::Utc::now().timestamp();

        self.data.users.insert(
            user_id.clone(),
            UserRecord {
                id: user_id.clone(),
                username: username.to_string(),
                password_hash: hash.to_string(),
                created_at: now,
            },
        );
        if adopt_ws_id.is_some() {
            if let Some(ws) = self.data.workspaces.get_mut(&ws_id) {
                ws.creator_id = user_id.clone();
            }
            // Claim MCP tokens migrated without an account (dbg3 #1):
            // they were stored with an empty user_id bound to the
            // adopted workspace. Only tokens bound to this workspace
            // are claimed; other unclaimed tokens stay unclaimed.
            for rec in self.data.mcp_tokens.values_mut() {
                if rec.workspace_id == ws_id && rec.user_id.is_empty() {
                    rec.user_id = user_id.clone();
                    if rec.label == "migrated-v1-unclaimed" {
                        rec.label = "migrated-v1".to_string();
                    }
                }
            }
        } else {
            self.data.workspaces.insert(
                ws_id.clone(),
                WorkspaceRecord {
                    id: ws_id.clone(),
                    name: "Personal".to_string(),
                    mode: WorkspaceMode::Personal,
                    privacy_tier: PrivacyTier::Standard,
                    creator_id: user_id.clone(),
                    allow_member_create_under_non_assigned: false,
                    message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                    created_at: now,
                },
            );
        }
        self.data.memberships.push(MembershipRecord {
            workspace_id: ws_id,
            user_id: user_id.clone(),
            role: Role::Owner,
            joined_at: now,
        });
        Ok(user_id)
    }

    /// Public self-registration: create a user plus a fresh Personal
    /// workspace (Owner). Unlike create_initial_owner this never adopts
    /// an orphaned migrated workspace.
    pub fn register_user(&mut self, username: &str, password: &str) -> Result<String, String> {
        let hash = hash_password(password)?;
        self.register_user_with_hash(username, &hash)
    }

    pub fn register_user_with_hash(&mut self, username: &str, hash: &str) -> Result<String, String> {
        if self.data.users.values().any(|u| u.username == username) {
            return Err("Username already exists".to_string());
        }
        let user_id = uuid::Uuid::new_v4().to_string();
        let ws_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();

        self.data.users.insert(
            user_id.clone(),
            UserRecord {
                id: user_id.clone(),
                username: username.to_string(),
                password_hash: hash.to_string(),
                created_at: now,
            },
        );
        self.data.workspaces.insert(
            ws_id.clone(),
            WorkspaceRecord {
                id: ws_id.clone(),
                name: "Personal".to_string(),
                mode: WorkspaceMode::Personal,
                privacy_tier: PrivacyTier::Standard,
                creator_id: user_id.clone(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: now,
            },
        );
        self.data.memberships.push(MembershipRecord {
            workspace_id: ws_id,
            user_id: user_id.clone(),
            role: Role::Owner,
            joined_at: now,
        });
        Ok(user_id)
    }

    /// Validate an invite WITHOUT consuming it (used by the
    /// register-with-invite flow, which then calls accept_invite under
    /// the same lock hold).
    /// Reject invites/tokens bound to a missing, archived or deleted
    /// workspace (dbg2 #3). Archived workspaces are read-only; deleted
    /// ones are gone.
    fn check_workspace_usable(&self, workspace_id: &str) -> Result<(), String> {
        let ws = self
            .data
            .workspaces
            .get(workspace_id)
            .ok_or_else(|| "Workspace not found".to_string())?;
        if ws.deleted_at.is_some() {
            return Err("Workspace is deleted".to_string());
        }
        if ws.archived_at.is_some() {
            return Err("Workspace is archived".to_string());
        }
        Ok(())
    }

    pub fn peek_invite(&self, token: &str) -> Result<(String, Role), String> {
        let now = chrono::Utc::now().timestamp();
        let key = sha256_hex(token);
        let inv = self
            .data
            .invites
            .get(&key)
            .ok_or_else(|| "Invalid invite token".to_string())?;
        if inv.used_at.is_some() {
            return Err("Invite token already used".to_string());
        }
        if inv.expires_at <= now {
            return Err("Invite token expired".to_string());
        }
        self.check_workspace_usable(&inv.workspace_id)?;
        Ok((inv.workspace_id.clone(), inv.role))
    }

    pub fn create_session(&mut self, user_id: &str) -> String {
        let token = random_hex_token(32);
        let now = chrono::Utc::now().timestamp();
        self.data.sessions.retain(|_, s| s.expires_at > now);
        // Invites never expire out of meta.json on their own (dbg2 #6):
        // drop expired ones on every login; used ones are pruned when a
        // new invite is created (create_invite).
        self.data.invites.retain(|_, inv| inv.expires_at > now);
        self.data.sessions.insert(
            sha256_hex(&token),
            SessionRecord {
                user_id: user_id.to_string(),
                expires_at: now + SESSION_TTL_SECS,
            },
        );
        token
    }

    pub fn validate_session(&mut self, token: &str) -> Option<(String, String)> {
        let now = chrono::Utc::now().timestamp();
        let key = sha256_hex(token);
        let user_id = match self.data.sessions.get(&key) {
            Some(s) if s.expires_at > now => s.user_id.clone(),
            Some(_) => {
                self.data.sessions.remove(&key);
                return None;
            }
            None => return None,
        };
        let username = self.data.users.get(&user_id)?.username.clone();
        Some((user_id, username))
    }

    pub fn drop_session(&mut self, token: &str) {
        self.data.sessions.remove(&sha256_hex(token));
    }

    /// Create a 7-day single-use invite. Stores SHA-256 hash only.
    /// Enforces: only PM can invite Admin; Admin can invite Member only; Squad members can invite Member.
    pub fn create_invite(
        &mut self,
        actor_id: &str,
        workspace_id: &str,
        target_role: Role,
    ) -> Result<String, String> {
        self.check_workspace_usable(workspace_id)?;
        // Prune expired/used invites so meta.json does not grow
        // unboundedly (dbg2 #6).
        let now_prune = chrono::Utc::now().timestamp();
        self.data
            .invites
            .retain(|_, inv| inv.used_at.is_none() && inv.expires_at > now_prune);
        let ws = self
            .data
            .workspaces
            .get(workspace_id)
            .ok_or_else(|| "Workspace not found".to_string())?;
        let actor_role = self
            .data
            .memberships
            .iter()
            .find(|m| m.workspace_id == workspace_id && m.user_id == actor_id)
            .map(|m| m.role)
            .ok_or_else(|| "Actor is not a workspace member".to_string())?;

        match ws.mode {
            WorkspaceMode::Personal => {
                return Err("Personal workspace does not support invites".to_string());
            }
            WorkspaceMode::Project => match (actor_role, target_role) {
                (Role::Pm | Role::Owner, Role::Admin | Role::Member) => {}
                (Role::Admin, Role::Member) => {}
                _ => {
                    return Err("Insufficient role to create invite for target role".to_string());
                }
            },
            WorkspaceMode::Squad => {
                if target_role != Role::Member {
                    return Err("Squad workspace only invites Member role".to_string());
                }
            }
        }

        let token = random_hex_token(24);
        let now = chrono::Utc::now().timestamp();
        let hash = sha256_hex(&token);
        self.data.invites.insert(
            hash.clone(),
            InviteRecord {
                token_hash: hash,
                workspace_id: workspace_id.to_string(),
                role: target_role,
                created_by: actor_id.to_string(),
                created_at: now,
                expires_at: now + INVITE_TTL_SECS,
                used_at: None,
                used_by: None,
            },
        );
        Ok(token)
    }

    /// Accept a 7-day single-use invite.
    /// Does NOT consume the invite if the user is already a member of the target workspace.
    pub fn accept_invite(&mut self, token: &str, user_id: &str) -> Result<String, String> {
        let now = chrono::Utc::now().timestamp();
        let key = sha256_hex(token);
        let (ws_id, role) = {
            let inv = self
                .data
                .invites
                .get(&key)
                .ok_or_else(|| "Invalid invite token".to_string())?;
            if inv.used_at.is_some() {
                return Err("Invite token already used".to_string());
            }
            if inv.expires_at <= now {
                return Err("Invite token expired".to_string());
            }
            (inv.workspace_id.clone(), inv.role)
        };

        self.check_workspace_usable(&ws_id)?;
        let already = self
            .data
            .memberships
            .iter()
            .any(|m| m.workspace_id == ws_id && m.user_id == user_id);
        if already {
            return Err("User is already a member of this workspace".to_string());
        }

        let inv = self
            .data
            .invites
            .get_mut(&key)
            .ok_or_else(|| "Invalid invite token".to_string())?;
        inv.used_at = Some(now);
        inv.used_by = Some(user_id.to_string());

        self.data.memberships.push(MembershipRecord {
            workspace_id: ws_id.clone(),
            user_id: user_id.to_string(),
            role,
            joined_at: now,
        });
        Ok(ws_id)
    }

    pub fn resolve_mcp_token(&self, bearer: &str) -> Option<&McpTokenRecord> {
        let rec = self.data.mcp_tokens.get(&sha256_hex(bearer))?;
        // A token bound to a deleted (or missing) workspace resolves to
        // nothing: MCP must not operate on soft-deleted workspaces
        // (dbg2 #3 / dbg10 #10). Archived workspaces stay resolvable for
        // reads; the gate blocks writes on them.
        match self.data.workspaces.get(&rec.workspace_id) {
            Some(ws) if ws.deleted_at.is_none() => Some(rec),
            _ => None,
        }
    }

    /// Issue an MCP bearer token bound to `(user_id, workspace_id)`.
    /// Verifies that the workspace exists and the user is a member.
    pub fn issue_mcp_token(
        &mut self,
        user_id: &str,
        workspace_id: &str,
        scope: McpScope,
        label: &str,
    ) -> Result<String, String> {
        self.check_workspace_usable(workspace_id)?;
        let is_member = self
            .data
            .memberships
            .iter()
            .any(|m| m.workspace_id == workspace_id && m.user_id == user_id);
        if !is_member {
            return Err("User is not a member of the target workspace".to_string());
        }

        let token = random_hex_token(32);
        let hash = sha256_hex(&token);
        self.data.mcp_tokens.insert(
            hash.clone(),
            McpTokenRecord {
                token_hash: hash,
                user_id: user_id.to_string(),
                workspace_id: workspace_id.to_string(),
                scope,
                label: label.to_string(),
                is_env_token: false,
                created_at: chrono::Utc::now().timestamp(),
            },
        );
        Ok(token)
    }

    /// Map a static environment MCP token into `meta.mcp_tokens` (SHA-256 hashed,
    /// bound to the user's Personal workspace, no plaintext rotation).
    /// Idempotent: returns `Ok(true)` if newly inserted, `Ok(false)` if already mapped.
    pub fn ensure_env_mcp_token(&mut self, env_token: &str, user_id: &str) -> Result<bool, String> {
        let tok = env_token.trim();
        if tok.len() < 32 {
            return Err("Environment MCP token must be at least 32 characters".to_string());
        }
        if !self.data.users.contains_key(user_id) {
            return Err("User not found".to_string());
        }
        let hash = sha256_hex(tok);
        if let Some(existing) = self.data.mcp_tokens.get(&hash) {
            // An existing record for this hash must actually be the env
            // token for this user; a user-issued token that happens to
            // share the hash must not be silently adopted (dbg2 #2).
            if existing.is_env_token && existing.user_id == user_id {
                return Ok(false);
            }
            return Err("Environment MCP token collides with an existing token".to_string());
        }
        // Rotation revokes: drop any OTHER env-token bindings so a
        // rotated-out static token stops working. Filter on the flag,
        // never on the user-controllable label (dbg2 #2).
        self.data.mcp_tokens.retain(|_, r| !r.is_env_token);

        let personal_ws_id = self
            .data
            .memberships
            .iter()
            .filter(|m| m.user_id == user_id)
            .find_map(|m| {
                self.data
                    .workspaces
                    .get(&m.workspace_id)
                    .filter(|ws| ws.mode == WorkspaceMode::Personal)
                    .map(|ws| ws.id.clone())
            })
            .ok_or_else(|| "User has no Personal workspace".to_string())?;

        self.data.mcp_tokens.insert(
            hash.clone(),
            McpTokenRecord {
                token_hash: hash,
                user_id: user_id.to_string(),
                workspace_id: personal_ws_id,
                scope: McpScope::Admin,
                label: "env-mcp-token".to_string(),
                is_env_token: true,
                created_at: chrono::Utc::now().timestamp(),
            },
        );
        Ok(true)
    }
}

/// Per-workspace AI secrets stored in `secrets/<workspace_id>.json` (mode 0600).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSecrets {
    #[serde(default)]
    pub ai_provider: Option<String>,
    #[serde(default)]
    pub ai_api_key: Option<String>,
    #[serde(default)]
    pub ai_base_url: Option<String>,
    #[serde(default)]
    pub ai_model: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

pub struct SecretsStore {
    dir: PathBuf,
}

impl SecretsStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path_for(&self, workspace_id: &str) -> Result<PathBuf, String> {
        validate_workspace_id(workspace_id)?;
        Ok(self.dir.join(format!("{}.json", workspace_id)))
    }

    pub fn load_workspace(&self, workspace_id: &str) -> Result<WorkspaceSecrets, String> {
        let path = self.path_for(workspace_id)?;
        match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("Corrupt secrets for {}: {}", workspace_id, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WorkspaceSecrets::default()),
            Err(e) => Err(format!("Failed reading secrets: {}", e)),
        }
    }

    pub fn save_workspace(
        &self,
        workspace_id: &str,
        secrets: &WorkspaceSecrets,
    ) -> Result<(), String> {
        let path = self.path_for(workspace_id)?;
        let raw = serde_json::to_string_pretty(secrets)
            .map_err(|e| format!("Failed serializing secrets: {}", e))?;
        atomic_write_file(&path, raw.as_bytes(), true)
            .map_err(|e| format!("Failed writing secrets: {}", e))
    }
}

pub fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

pub fn verify_argon2(stored_hash: Option<&str>, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash.unwrap_or(DUMMY_PASSWORD_HASH)) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
        && stored_hash.is_some()
}

pub fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

pub fn random_hex_token(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Atomic write: process/thread-unique tmp + fsync + rename.
/// When `mode_0600` is true, enforces `0700` on the parent directory and `0600` on the file (Unix).
pub fn atomic_write_file(path: &Path, bytes: &[u8], mode_0600: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if mode_0600 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = path.with_file_name(format!(".{}.tmp.{}.{}", file_name, pid, seq));

    let write_res = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            if mode_0600 {
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            if mode_0600 {
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = mode_0600;
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_ok() {
        // A rename is not durable until the parent directory entry is
        // synced; without this a crash can lose the rename (dbg2 #5).
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}
