use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::meta::{
    atomic_write_file, sha256_hex, validate_workspace_id, McpTokenRecord, MembershipRecord,
    MetaData, SessionRecord, UserRecord, WorkspaceRecord,
};
use crate::model::{AppData, McpScope, PrivacyTier, Role, WorkspaceMode};

#[derive(Debug, Clone)]
pub struct MigrationReport {
    pub migrated: bool,
    pub backup_dir: Option<PathBuf>,
    pub workspace_id: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct V1AuthStore {
    username: Option<String>,
    password_hash: Option<String>,
    #[serde(default)]
    sessions: HashMap<String, i64>,
}

fn set_dir_0700(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed setting 0700 on {}: {}", path.display(), e))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Advisory migration lock (dbg3 #7, hardened ag1212): an OS file
/// lock on `.migration.lock` so two concurrent startups cannot both
/// migrate and orphan a `workspaces/<id>` directory. The previous
/// O_EXCL + stale-unlink scheme had a TOCTOU window where a second
/// process could unlink the first's fresh lock; an OS lock is
/// released automatically if the holder crashes, so no stale
/// reclaim is needed. The lock file itself is left in place.
struct MigrationLock {
    _file: std::fs::File,
}

impl MigrationLock {
    fn acquire(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join(".migration.lock");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("Failed acquiring migration lock: {}", e))?;
        file.try_lock().map_err(|_| {
            "Another migration is already in progress (.migration.lock held)".to_string()
        })?;
        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn create_dir_0700(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("Failed creating dir {}: {}", path.display(), e))
}

#[cfg(not(unix))]
fn create_dir_0700(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|e| format!("Failed creating dir {}: {}", path.display(), e))
}

/// Copy a file creating the destination with mode 0600 from the start
/// (dbg3 #6): the old copy-then-chmod left a world-readable window.
fn copy_file_0600(src: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut src_f = std::fs::File::open(src)
            .map_err(|e| format!("Failed opening {}: {}", src.display(), e))?;
        let mut dst_f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dst)
            .map_err(|e| format!("Failed creating {}: {}", dst.display(), e))?;
        std::io::copy(&mut src_f, &mut dst_f)
            .map_err(|e| format!("Failed copying {}: {}", src.display(), e))?;
        dst_f.sync_all().map_err(|e| format!("Failed syncing {}: {}", dst.display(), e))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(src, dst)
            .map_err(|e| format!("Failed copying {}: {}", src.display(), e))?;
    }
    Ok(())
}

/// Validate merged AI secrets against the AiSecretsDisk schema shape
/// (dbg3 #4): known keys must have the right JSON types, otherwise
/// ai.rs fails to load the migrated secrets at runtime. Unknown keys
/// are kept (forward-compat) but must not be null-typed scalars.
/// NOTE: AiSecretsDisk has `rename_all = "camelCase"`, so the on-disk
/// keys are apiKey/baseUrl/apiKeyEnc — the dbg3 verdict's claim that
/// the struct uses snake_case was wrong; normalize to camelCase.
fn validate_ai_secrets_shape(merged: &serde_json::Value) -> Result<(), String> {
    let obj = merged
        .as_object()
        .ok_or_else(|| "AI secrets must be a JSON object".to_string())?;
    for key in ["apiKey", "apiKeyEnc", "baseUrl", "model", "provider"] {
        if let Some(v) = obj.get(key) {
            if !v.is_string() {
                return Err(format!("AI secrets field '{}' must be a string", key));
            }
        }
    }
    if let Some(v) = obj.get("prompts") {
        if !v.is_object() {
            return Err("AI secrets field 'prompts' must be an object".to_string());
        }
    }
    Ok(())
}

fn set_file_0600(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed setting 0600 on {}: {}", path.display(), e))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Lossless v1 -> v2 migration with pre-migration backup and full rollback on error.
/// Preserves existing account, argon2 password hash, session cookies, MCP bearer token,
/// AI secrets, and tasks/notes/weeklyReports/config.
/// Even when no v1 account exists, registers the Personal workspace in `meta.json`
/// so no orphan `data.json` is left behind.
pub fn migrate_v1_to_v2(data_dir: &Path) -> Result<MigrationReport, String> {
    let meta_path = data_dir.join("meta.json");
    if meta_path.exists() {
        return Ok(MigrationReport {
            migrated: false,
            backup_dir: None,
            workspace_id: None,
            user_id: None,
        });
    }

    let v1_tasks = data_dir.join("tasks-data.json");
    let v1_auth = data_dir.join("auth.json");
    let v1_mcp = data_dir.join("mcp-token.txt");
    let v1_ai_candidates = [
        data_dir.join("ai-secrets.json"),
        data_dir.join("ai-config.json"),
        data_dir.join("secrets.json"),
    ];
    let v1_ai_file = v1_ai_candidates.iter().find(|p| p.exists()).cloned();

    if !v1_tasks.exists() && !v1_auth.exists() && !v1_mcp.exists() && v1_ai_file.is_none() {
        return Ok(MigrationReport {
            migrated: false,
            backup_dir: None,
            workspace_id: None,
            user_id: None,
        });
    }

    // Lock before any directory is created so concurrent startups
    // serialize here instead of both migrating (dbg3 #7).
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("Failed creating data dir: {}", e))?;
    let _migration_lock = MigrationLock::acquire(data_dir)?;
    // ag1212: re-check under the lock — a concurrent startup may have
    // completed the migration between our meta.json check above and
    // acquiring the lock; re-running would overwrite meta.json with
    // fresh ids and orphan the first workspace directory.
    if meta_path.exists() {
        return Ok(MigrationReport {
            migrated: false,
            backup_dir: None,
            workspace_id: None,
            user_id: None,
        });
    }

    let ts = chrono::Utc::now().timestamp();
    let backups_root = data_dir.join("backups");
    // Millis + short uuid: a same-second retry no longer collides with
    // (and overwrites) the previous attempt's backup (dbg3 #6).
    let backup_dir = backups_root.join(format!(
        "pre-v2-migration-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    create_dir_0700(&backups_root)?;
    create_dir_0700(&backup_dir)?;

    let mut backup_sources: Vec<&Path> = vec![&v1_tasks, &v1_auth, &v1_mcp];
    // Back up EVERY existing AI-config candidate, not just the first
    // match that gets migrated.
    for cand in &v1_ai_candidates {
        if cand.exists() {
            backup_sources.push(cand.as_path());
        }
    }
    for src in backup_sources {
        if src.exists() {
            let dst = backup_dir.join(src.file_name().unwrap());
            copy_file_0600(src, &dst)?;
        }
    }

    let ws_id = uuid::Uuid::new_v4().to_string();
    validate_workspace_id(&ws_id)?;
    let ws_dir = data_dir.join("workspaces").join(&ws_id);

    let res = (|| -> Result<MigrationReport, String> {
        let mut meta = MetaData::default();
        let mut migrated_user_id: Option<String> = None;

        if v1_auth.exists() {
            let raw_auth = std::fs::read_to_string(&v1_auth)
                .map_err(|e| format!("Cannot read v1 auth.json: {}", e))?;
            let v1: V1AuthStore = serde_json::from_str(&raw_auth)
                .map_err(|e| format!("Corrupt v1 auth.json: {}", e))?;
            if let (Some(username), Some(password_hash)) = (v1.username, v1.password_hash) {
                let uid = uuid::Uuid::new_v4().to_string();
                meta.users.insert(
                    uid.clone(),
                    UserRecord {
                        id: uid.clone(),
                        username,
                        password_hash,
                        created_at: ts,
                    },
                );
                for (sess_hash, exp) in v1.sessions {
                    meta.sessions.insert(
                        sess_hash,
                        SessionRecord {
                            user_id: uid.clone(),
                            expires_at: exp,
                        },
                    );
                }
                migrated_user_id = Some(uid);
            } else if !v1.sessions.is_empty() || !raw_auth.trim().is_empty() && raw_auth.trim() != "{}" {
                // Sessions without a user (or any non-empty auth file
                // without credentials) must fail the migration and roll
                // back, not silently drop the sessions (dbg3 #5).
                return Err(
                    "Corrupt v1 auth.json: username/password_hash missing but sessions present"
                        .to_string(),
                );
            }
        }

        // Always register the migrated workspace in meta.json so no orphan data.json exists.
        meta.workspaces.insert(
            ws_id.clone(),
            WorkspaceRecord {
                id: ws_id.clone(),
                name: "Personal".to_string(),
                mode: WorkspaceMode::Personal,
                privacy_tier: PrivacyTier::Standard,
                creator_id: migrated_user_id.clone().unwrap_or_default(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: ts,
            },
        );
        if let Some(ref uid) = migrated_user_id {
            meta.memberships.push(MembershipRecord {
                workspace_id: ws_id.clone(),
                user_id: uid.clone(),
                role: Role::Owner,
                joined_at: ts,
            });
        }

        if v1_mcp.exists() {
            // A read error must abort the migration and roll back, not
            // silently drop the token (dbg3 #1).
            let raw_tok = std::fs::read_to_string(&v1_mcp)
                .map_err(|e| format!("Cannot read v1 mcp-token.txt: {}", e))?;
            let tok = raw_tok.trim();
            if !tok.is_empty() {
                let hash = sha256_hex(tok);
                // No account yet: keep the token as unclaimed (empty
                // user_id) bound to the migrated workspace; the first
                // account creation claims it (see create_initial_owner).
                let (user_id, label) = match migrated_user_id.as_ref() {
                    Some(uid) => (uid.clone(), "migrated-v1".to_string()),
                    None => (String::new(), "migrated-v1-unclaimed".to_string()),
                };
                meta.mcp_tokens.insert(
                    hash.clone(),
                    McpTokenRecord {
                        token_hash: hash,
                        user_id,
                        workspace_id: ws_id.clone(),
                        scope: McpScope::Admin,
                        label,
                        is_env_token: false,
                        created_at: ts,
                    },
                );
            }
        }

        // Tighten the workspace directory before any secret/data
        // file lands in it (atomic_write_file also sets 0700 on the
        // parent, but do not rely on write order).
        std::fs::create_dir_all(&ws_dir)
            .map_err(|e| format!("Failed creating workspace dir: {}", e))?;
        if let Some(parent) = ws_dir.parent() {
            set_dir_0700(parent)?;
        }
        set_dir_0700(&ws_dir)?;

        // Merge EVERY AI-secret candidate (dbg3 #4): previously only
        // the first existing file was migrated and the rest only backed
        // up. First file wins per key; legacy snake_case spellings are
        // normalized to the camelCase keys AiSecretsDisk reads.
        {
            let mut merged: Option<serde_json::Map<String, serde_json::Value>> = None;
            for cand in &v1_ai_candidates {
                if !cand.exists() {
                    continue;
                }
                let raw_ai = std::fs::read(cand).map_err(|e| {
                    format!("Cannot read v1 AI secrets {}: {}", cand.display(), e)
                })?;
                let val: serde_json::Value = serde_json::from_slice(&raw_ai).map_err(|e| {
                    format!("Corrupt v1 AI secrets {}: {}", cand.display(), e)
                })?;
                let obj = val.as_object().ok_or_else(|| {
                    format!("v1 AI secrets {} is not a JSON object", cand.display())
                })?;
                let map = merged.get_or_insert_with(serde_json::Map::new);
                for (k, v) in obj {
                    let canon = match k.as_str() {
                        "api_key" => "apiKey",
                        "api_key_enc" => "apiKeyEnc",
                        "base_url" => "baseUrl",
                        other => other,
                    };
                    // ag1212: a null optional field must not block a
                    // later candidate file's real value, nor abort the
                    // whole migration in validate_ai_secrets_shape.
                    if v.is_null() {
                        continue;
                    }
                    map.entry(canon.to_string()).or_insert_with(|| v.clone());
                }
            }
            if let Some(map) = merged {
                let merged_val = serde_json::Value::Object(map);
                validate_ai_secrets_shape(&merged_val)?;
                let raw = serde_json::to_vec_pretty(&merged_val)
                    .map_err(|e| format!("Failed serializing migrated AI secrets: {}", e))?;
                atomic_write_file(&ws_dir.join("ai-secrets.json"), &raw, true)
                    .map_err(|e| format!("Failed writing migrated AI secrets: {}", e))?;
            }
        }

        let app_data: AppData = if v1_tasks.exists() {
            let raw_tasks = std::fs::read_to_string(&v1_tasks)
                .map_err(|e| format!("Cannot read v1 tasks-data.json: {}", e))?;
            serde_json::from_str(&raw_tasks)
                .map_err(|e| format!("Corrupt v1 tasks-data.json: {}", e))?
        } else {
            AppData::default()
        };

        let doc = app_data;
        let ws_bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|e| format!("Failed serializing migrated workspace: {}", e))?;
        atomic_write_file(&ws_dir.join("data.json"), &ws_bytes, true)
            .map_err(|e| format!("Failed writing migrated workspace data.json: {}", e))?;

        let meta_bytes = serde_json::to_vec_pretty(&meta)
            .map_err(|e| format!("Failed serializing meta.json: {}", e))?;
        atomic_write_file(&meta_path, &meta_bytes, true)
            .map_err(|e| format!("Failed writing meta.json: {}", e))?;

        // Tighten permissions on the original v1 files (dbg3 #3):
        // tasks-data.json holds task/note content and was previously
        // left at its old mode. Key-file chmod failures now propagate
        // instead of being silently ignored.
        for f in [&v1_auth, &v1_mcp, &v1_tasks] {
            if f.exists() {
                set_file_0600(f)?;
            }
        }
        for cand in &v1_ai_candidates {
            if cand.exists() {
                set_file_0600(cand)?;
            }
        }
        set_dir_0700(data_dir)?;
        Ok(MigrationReport {
            migrated: true,
            backup_dir: Some(backup_dir.clone()),
            workspace_id: Some(ws_id.clone()),
            user_id: migrated_user_id,
        })
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(&meta_path);
        let _ = std::fs::remove_dir_all(&ws_dir);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{
        authorize_invoke, is_write_command, resolve_workspace_id, Channel, GateDecision, GateError,
        InvokeCtx,
    };
    use crate::meta::{validate_workspace_id, LockLevel, MetaStore, OrderedMutex};
    use crate::model::{BoardMessage, Note, Task};

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mw_test_{}_{}", name, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn make_task(id: &str, parent_id: Option<&str>, assignees: Vec<&str>) -> Task {
        let mut extra = HashMap::new();
        if !assignees.is_empty() {
            extra.insert(
                "assignees".into(),
                serde_json::json!(assignees),
            );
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

    #[test]
    fn test_v1_to_v2_migration_preserves_state_and_secrets_and_perms() {
        let dir = temp_dir("happy");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"username":"alice","password_hash":"$argon2id$hash","sessions":{"sesshash1":9999999999}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("tasks-data.json"),
            r#"{"tasks":[{"id":"t1","content":"Hello"}],"weeklyReports":[],"deletedWeeklyReports":[],"notes":[],"config":{}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("mcp-token.txt"), "secret-mcp-token-12345\n").unwrap();
        std::fs::write(
            dir.join("ai-secrets.json"),
            r#"{"provider":"openai","apiKey":"sk-test-123","model":"gpt-4o"}"#,
        )
        .unwrap();

        let rep = migrate_v1_to_v2(&dir).unwrap();
        assert!(rep.migrated);
        let ws_id = rep.workspace_id.clone().unwrap();
        let bdir = rep.backup_dir.clone().unwrap();
        assert!(dir.join("meta.json").exists());
        assert!(bdir.join("tasks-data.json").exists());
        assert!(bdir.join("ai-secrets.json").exists());

        let meta = MetaStore::load(&dir.join("meta.json"));
        assert_eq!(meta.data.users.len(), 1);
        assert!(meta.data.workspaces.contains_key(&ws_id));
        assert!(meta.data.sessions.contains_key("sesshash1"));
        assert!(meta.resolve_mcp_token("secret-mcp-token-12345").is_some());

        let migrated_ai = std::fs::read_to_string(
            dir.join("workspaces").join(&ws_id).join("ai-secrets.json"),
        )
        .unwrap();
        assert!(migrated_ai.contains("sk-test-123"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let data_mode = std::fs::metadata(dir.join("workspaces").join(&ws_id).join("data.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(data_mode, 0o600);
            let backup_file_mode = std::fs::metadata(bdir.join("tasks-data.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(backup_file_mode, 0o600);
            let bdir_mode = std::fs::metadata(&bdir).unwrap().permissions().mode() & 0o777;
            assert_eq!(bdir_mode, 0o700);
        }

        // Idempotent second run
        let rep2 = migrate_v1_to_v2(&dir).unwrap();
        assert!(!rep2.migrated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v1_to_v2_migration_no_account_registers_workspace_in_meta() {
        let dir = temp_dir("no_account");
        std::fs::write(
            dir.join("tasks-data.json"),
            r#"{"tasks":[{"id":"t1","content":"Orphan check"}],"weeklyReports":[],"deletedWeeklyReports":[],"notes":[],"config":{}}"#,
        )
        .unwrap();

        let rep = migrate_v1_to_v2(&dir).unwrap();
        assert!(rep.migrated);
        assert!(rep.user_id.is_none());
        let ws_id = rep.workspace_id.unwrap();

        let meta = MetaStore::load(&dir.join("meta.json"));
        assert!(meta.data.users.is_empty());
        assert!(meta.data.workspaces.contains_key(&ws_id));
        assert!(dir.join("workspaces").join(&ws_id).join("data.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v1_to_v2_rollback_on_corrupt_tasks() {
        let dir = temp_dir("rollback");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"username":"alice","password_hash":"h","sessions":{}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("tasks-data.json"), "{corrupt json").unwrap();

        let err = migrate_v1_to_v2(&dir).unwrap_err();
        assert!(err.contains("Corrupt v1 tasks-data.json"));
        assert!(!dir.join("meta.json").exists());
        assert!(dir.join("tasks-data.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_accept_invite_already_member_does_not_consume_and_mcp_membership() {
        let mut meta = MetaStore {
            path: PathBuf::from("/tmp/unused.json"),
            data: MetaData::default(),
        };
        let pm = "pm1".to_string();
        let mem = "m1".to_string();
        meta.data.workspaces.insert(
            "ws1".into(),
            WorkspaceRecord {
                id: "ws1".into(),
                name: "Proj".into(),
                mode: WorkspaceMode::Project,
                privacy_tier: PrivacyTier::Standard,
                creator_id: pm.clone(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: 0,
            },
        );
        meta.data.memberships.push(MembershipRecord {
            workspace_id: "ws1".into(),
            user_id: pm.clone(),
            role: Role::Pm,
            joined_at: 0,
        });
        meta.data.memberships.push(MembershipRecord {
            workspace_id: "ws1".into(),
            user_id: mem.clone(),
            role: Role::Member,
            joined_at: 0,
        });

        let inv_tok = meta.create_invite(&pm, "ws1", Role::Member).unwrap();
        // Already-member fails and does NOT consume the invite.
        assert!(meta.accept_invite(&inv_tok, &mem).is_err());
        // A non-member can still accept the same invite.
        assert_eq!(meta.accept_invite(&inv_tok, "m2").unwrap(), "ws1");

        // issue_mcp_token requires membership.
        assert!(meta
            .issue_mcp_token("outsider", "ws1", McpScope::Read, "x")
            .is_err());
        assert!(meta
            .issue_mcp_token(&mem, "ws1", McpScope::Read, "ok")
            .is_ok());

        // env MCP token maps to user's Personal workspace idempotently.
        let owner = meta.create_initial_owner("alice", "pw123456").unwrap();
        assert!(meta.ensure_env_mcp_token("env-secret-token-0123456789abcdef", &owner).unwrap());
        assert!(!meta.ensure_env_mcp_token("env-secret-token-0123456789abcdef", &owner).unwrap());
        assert!(meta.resolve_mcp_token("env-secret-token-0123456789abcdef").is_some());
    }

    #[test]
    fn test_validate_workspace_id_blocks_traversal() {
        assert!(validate_workspace_id("ws-123_abc").is_ok());
        assert!(validate_workspace_id("../etc").is_err());
        assert!(validate_workspace_id("a/b").is_err());
        assert!(validate_workspace_id("").is_err());
    }

    #[test]
    fn test_workspace_id_resolution_rules() {
        let mut meta = MetaData::default();
        let uid = "u1".to_string();
        meta.workspaces.insert(
            "ws1".into(),
            WorkspaceRecord {
                id: "ws1".into(),
                name: "P".into(),
                mode: WorkspaceMode::Personal,
                privacy_tier: PrivacyTier::Standard,
                creator_id: uid.clone(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: 0,
            },
        );
        meta.memberships.push(MembershipRecord {
            workspace_id: "ws1".into(),
            user_id: uid.clone(),
            role: Role::Owner,
            joined_at: 0,
        });

        assert_eq!(resolve_workspace_id(&meta, &uid, None).unwrap().0, "ws1");

        meta.workspaces.insert(
            "ws2".into(),
            WorkspaceRecord {
                id: "ws2".into(),
                name: "S".into(),
                mode: WorkspaceMode::Squad,
                privacy_tier: PrivacyTier::Standard,
                creator_id: uid.clone(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: 0,
            },
        );
        meta.memberships.push(MembershipRecord {
            workspace_id: "ws2".into(),
            user_id: uid.clone(),
            role: Role::Member,
            joined_at: 0,
        });
        assert!(matches!(
            resolve_workspace_id(&meta, &uid, None),
            Err(GateError::BadRequest(_))
        ));
        assert_eq!(resolve_workspace_id(&meta, &uid, Some("ws2")).unwrap().0, "ws2");
    }

    #[test]
    fn test_gate_matrix_real_commands_and_mode1_member_restrictions() {
        let mut doc = AppData::default();
        doc.tasks.push(make_task("l0", None, vec!["m1"]));
        doc.tasks.push(make_task("l1", Some("l0"), vec![]));
        doc.tasks.push(make_task("l2", Some("l1"), vec![]));
        doc.tasks.push(make_task("l3", Some("l2"), vec![]));
        doc.notes.push(Note {
            id: "n_other".into(),
            content: "other".into(),
            color: "default".into(),
            pinned: false,
            order: None,
            created_at: String::new(),
            updated_at: String::new(),
            extra: HashMap::from([("authorId".into(), serde_json::json!("pm1"))]),
        });
        doc.messages.push(BoardMessage {
            id: "msg_other".into(),
            parent_id: None,
            author_id: "pm1".into(),
            body: "hi".into(),
            created_at: String::new(),
            deleted_at: None,
        });

        doc.tasks.push(make_task("own", Some("l3"), vec!["m1"]));
        doc.notes.push(Note {
            id: "n_own".into(),
            content: "own".into(),
            color: "default".into(),
            pinned: false,
            order: None,
            created_at: String::new(),
            updated_at: String::new(),
            extra: HashMap::from([("authorId".into(), serde_json::json!("m1"))]),
        });

        let ctx_mem = InvokeCtx {
            user_id: "m1".into(),
            username: "mem".into(),
            workspace_id: "ws1".into(),
            mode: WorkspaceMode::Project,
            role: Role::Member,
            channel: Channel::Web,
            expected_version: None,
        };

        // Nested {"task": {...}} payload at depth 1 is forbidden (4-5 only).
        assert!(matches!(
            authorize_invoke(
                &ctx_mem,
                "tasks_create",
                &serde_json::json!({"task": {"parentId": "l0", "assignees": ["m1"]}}),
                Some(&doc),
                None,
            ),
            Err(GateError::Forbidden(_))
        ));

        // Nested {"task": {...}} payload at depth 4 with self-assignee succeeds.
        assert_eq!(
            authorize_invoke(
                &ctx_mem,
                "tasks_create",
                &serde_json::json!({"task": {"parentId": "l3", "assignees": ["m1"]}}),
                Some(&doc),
                None,
            )
            .unwrap(),
            GateDecision::Allow
        );

        // Mode 1 member blocked from batch delete, cleanup, data_import, backups_restore, config/AI writes, other's note/message delete.
        for blocked_cmd in [
            "tasks_batch_delete",
            "tasks_cleanup",
            "data_import",
            "backups_restore",
            "config_update",
            "ai_save_config",
            "ai_generate_weekly_report",
        ] {
            assert!(
                matches!(
                    authorize_invoke(&ctx_mem, blocked_cmd, &serde_json::json!({}), Some(&doc), None),
                    Err(GateError::Forbidden(_))
                ),
                "Expected {} to be forbidden for Mode 1 member",
                blocked_cmd
            );
        }
        assert!(matches!(
            authorize_invoke(
                &ctx_mem,
                "notes_delete",
                &serde_json::json!({"id": "n_other"}),
                Some(&doc),
                None,
            ),
            Err(GateError::Forbidden(_))
        ));
        assert!(matches!(
            authorize_invoke(
                &ctx_mem,
                "messages_delete",
                &serde_json::json!({"id": "msg_other"}),
                Some(&doc),
                None,
            ),
            Err(GateError::Forbidden(_))
        ));

        // Unknown command fails closed with 400.
        assert!(matches!(
            authorize_invoke(&ctx_mem, "nonexistent_cmd", &serde_json::json!({}), None, None),
            Err(GateError::BadRequest(_))
        ));

        // Read-only commands allowed under MCP Read scope.
        let ctx_mcp_read = InvokeCtx {
            channel: Channel::Mcp(McpScope::Read),
            ..ctx_mem.clone()
        };
        for ro in ["near", "overdue", "ai_get_config", "reports_current_week_id", "undo_can_undo"] {
            assert!(!is_write_command(ro));
            assert_eq!(
                authorize_invoke(&ctx_mcp_read, ro, &serde_json::json!({}), Some(&doc), None).unwrap(),
                GateDecision::Allow
            );
        }

        // Member cannot edit others' tasks/notes, move tasks, change
        // assignees, or use global undo; own task/note edits pass.
        for (cmd, args) in [
            ("tasks_update", serde_json::json!({"id": "l1", "updates": {"content": "x"}})),
            ("tasks_update", serde_json::json!({"id": "own", "updates": {"parentId": "l0"}})),
            ("tasks_update", serde_json::json!({"id": "own", "updates": {"assignees": ["pm1"]}})),
            ("notes_update", serde_json::json!({"id": "n_other", "updates": {"content": "x"}})),
            ("undo_undo", serde_json::json!({})),
            ("undo_clear", serde_json::json!({})),
            ("tasks_reorder", serde_json::json!({"items": []})),
            ("tasks_move", serde_json::json!({"id": "own", "parentId": "l0"})),
            ("tasks_deliver", serde_json::json!({"id": "l1"})),
            ("tasks_update", serde_json::json!({"id": "own", "parentId": "l0", "updates": {"content": "x"}})),
            ("tasks_update", serde_json::json!({"id": "own", "task": {"assignees": ["pm1"]}, "updates": {"content": "x"}})),
        ] {
            assert!(
                matches!(
                    authorize_invoke(&ctx_mem, cmd, &args, Some(&doc), None),
                    Err(GateError::Forbidden(_))
                ),
                "Expected member {} to be forbidden",
                cmd
            );
        }
        assert_eq!(
            authorize_invoke(
                &ctx_mem,
                "tasks_update",
                &serde_json::json!({"id": "own", "updates": {"content": "x"}}),
                Some(&doc),
                None,
            )
            .unwrap(),
            GateDecision::Allow
        );
        assert_eq!(
            authorize_invoke(
                &ctx_mem,
                "notes_update",
                &serde_json::json!({"id": "n_own", "updates": {"content": "x"}}),
                Some(&doc),
                None,
            )
            .unwrap(),
            GateDecision::Allow
        );

        // Member may deliver own task.
        assert_eq!(
            authorize_invoke(
                &ctx_mem,
                "tasks_deliver",
                &serde_json::json!({"id": "own"}),
                Some(&doc),
                None,
            )
            .unwrap(),
            GateDecision::Allow
        );

        // PM batch_create may not introduce a second root.
        let ctx_pm = InvokeCtx {
            user_id: "pm1".into(),
            username: "pm".into(),
            workspace_id: "ws1".into(),
            mode: WorkspaceMode::Project,
            role: Role::Pm,
            channel: Channel::Web,
            expected_version: None,
        };
        assert!(matches!(
            authorize_invoke(
                &ctx_pm,
                "tasks_batch_create",
                &serde_json::json!({"tasks": [{"content": "root2"}]}),
                Some(&doc),
                None,
            ),
            Err(GateError::BadRequest(_))
        ));

        // MCP destructive commands require proposal for PM.
        let ctx_mcp_pm = InvokeCtx {
            user_id: "pm1".into(),
            username: "pm".into(),
            workspace_id: "ws1".into(),
            mode: WorkspaceMode::Project,
            role: Role::Pm,
            channel: Channel::Mcp(McpScope::Admin),
            expected_version: None,
        };
        assert!(matches!(
            authorize_invoke(&ctx_mcp_pm, "workspace_dissolve", &serde_json::json!({}), None, None).unwrap(),
            GateDecision::RequireProposal { .. }
        ));

        // Unprivileged MCP callers get Forbidden, not a destructive
        // proposal: member dissolve, and 'write'-scope secrets.
        let ctx_mcp_mem = InvokeCtx {
            channel: Channel::Mcp(McpScope::Admin),
            ..ctx_mem.clone()
        };
        assert!(matches!(
            authorize_invoke(&ctx_mcp_mem, "workspace_dissolve", &serde_json::json!({}), Some(&doc), None),
            Err(GateError::Forbidden(_))
        ));
        let ctx_mcp_write_pm = InvokeCtx {
            channel: Channel::Mcp(McpScope::Write),
            ..ctx_pm.clone()
        };
        assert!(matches!(
            authorize_invoke(&ctx_mcp_write_pm, "secrets_update", &serde_json::json!({}), Some(&doc), None),
            Err(GateError::Forbidden(_))
        ));
        // Single-item delete via MCP is an ordinary write and lands
        // directly (settled rule: only data_import / backups_restore /
        // cleanup-class operations are proposal-only).
        assert_eq!(
            authorize_invoke(&ctx_mcp_pm, "tasks_delete", &serde_json::json!({"id": "own"}), Some(&doc), None).unwrap(),
            GateDecision::Allow
        );
    }

    #[test]
    fn test_dbg1_gate_fixes() {
        // dbg1 chunk-1 adjudication: MCP self-confirm, archived seal,
        // batch-delete proposals, member pre-delivered create, and
        // single-root on move.
        let mut doc = AppData::default();
        doc.tasks.push(make_task("l0", None, vec!["m1"]));
        doc.tasks.push(make_task("l1", Some("l0"), vec![]));
        doc.tasks.push(make_task("l2", Some("l1"), vec![]));
        doc.tasks.push(make_task("l3", Some("l2"), vec![]));

        let archived_meta = WorkspaceRecord {
            id: "ws1".into(),
            name: "Proj".into(),
            mode: WorkspaceMode::Project,
            privacy_tier: PrivacyTier::Standard,
            creator_id: "pm1".into(),
            allow_member_create_under_non_assigned: false,
            message_retention_days: None,
            archived_at: Some(1),
            deleted_at: None,
            review_period: None,
            created_at: 0,
        };
        let live_meta = WorkspaceRecord {
            archived_at: None,
            ..archived_meta.clone()
        };

        let ctx_pm = InvokeCtx {
            user_id: "pm1".into(),
            username: "pm".into(),
            workspace_id: "ws1".into(),
            mode: WorkspaceMode::Project,
            role: Role::Pm,
            channel: Channel::Web,
            expected_version: None,
        };
        let ctx_mcp_pm = InvokeCtx {
            channel: Channel::Mcp(McpScope::Admin),
            ..ctx_pm.clone()
        };
        let ctx_mem = InvokeCtx {
            user_id: "m1".into(),
            username: "mem".into(),
            workspace_id: "ws1".into(),
            mode: WorkspaceMode::Project,
            role: Role::Member,
            channel: Channel::Web,
            expected_version: None,
        };

        // 1. proposals_confirm/reject are web-only: forbidden on MCP
        // (even for a PM with an Admin token), allowed on Web.
        for cmd in ["proposals_confirm", "proposals_reject"] {
            assert!(
                matches!(
                    authorize_invoke(
                        &ctx_mcp_pm,
                        cmd,
                        &serde_json::json!({"id": "p1"}),
                        Some(&doc),
                        Some(&live_meta),
                    ),
                    Err(GateError::Forbidden(_))
                ),
                "Expected MCP {} to be forbidden",
                cmd
            );
            assert_eq!(
                authorize_invoke(
                    &ctx_pm,
                    cmd,
                    &serde_json::json!({"id": "p1"}),
                    Some(&doc),
                    Some(&live_meta),
                )
                .unwrap(),
                GateDecision::Allow
            );
        }

        // 2. Archived workspace: writes 403 on Web and MCP, reads pass.
        // (Web /api/invoke already seals; /mcp had no seal at all.)
        for (ctx, label) in [(&ctx_pm, "web"), (&ctx_mcp_pm, "mcp")] {
            assert!(
                matches!(
                    authorize_invoke(
                        ctx,
                        "tasks_create",
                        &serde_json::json!({"task": {"parentId": "l0"}}),
                        Some(&doc),
                        Some(&archived_meta),
                    ),
                    Err(GateError::Forbidden(_))
                ),
                "Expected archived write to be forbidden via {}",
                label
            );
        }
        assert_eq!(
            authorize_invoke(
                &ctx_pm,
                "tasks_get_all",
                &serde_json::json!({}),
                Some(&doc),
                Some(&archived_meta),
            )
            .unwrap(),
            GateDecision::Allow
        );

        // 3. Batch delete via MCP is proposal-only; single delete stays
        // an ordinary write (settled rule, see gate test above).
        assert!(matches!(
            authorize_invoke(
                &ctx_mcp_pm,
                "tasks_batch_delete",
                &serde_json::json!({"ids": ["l1", "l2"]}),
                Some(&doc),
                Some(&live_meta),
            )
            .unwrap(),
            GateDecision::RequireProposal { .. }
        ));

        // 4. Mode 1 member cannot create a pre-delivered / completed
        // task; a normal status is still allowed.
        assert!(matches!(
            authorize_invoke(
                &ctx_mem,
                "tasks_create",
                &serde_json::json!({"task": {"parentId": "l3", "assignees": ["m1"], "status": "delivered"}}),
                Some(&doc),
                None,
            ),
            Err(GateError::Forbidden(_))
        ));
        assert!(matches!(
            authorize_invoke(
                &ctx_mem,
                "tasks_create",
                &serde_json::json!({"task": {"parentId": "l3", "assignees": ["m1"], "completed": true}}),
                Some(&doc),
                None,
            ),
            Err(GateError::Forbidden(_))
        ));
        assert_eq!(
            authorize_invoke(
                &ctx_mem,
                "tasks_create",
                &serde_json::json!({"task": {"parentId": "l3", "assignees": ["m1"], "status": "todo"}}),
                Some(&doc),
                None,
            )
            .unwrap(),
            GateDecision::Allow
        );

        // 5. Single root on move: PM detaching a non-root task to
        // level 0 is rejected while a root exists; detaching the
        // root itself, or moving under a parent, is allowed.
        assert!(matches!(
            authorize_invoke(
                &ctx_pm,
                "tasks_update",
                &serde_json::json!({"id": "l1", "updates": {"parentId": null}}),
                Some(&doc),
                Some(&live_meta),
            ),
            Err(GateError::BadRequest(_))
        ));
        assert_eq!(
            authorize_invoke(
                &ctx_pm,
                "tasks_update",
                &serde_json::json!({"id": "l0", "updates": {"parentId": null}}),
                Some(&doc),
                Some(&live_meta),
            )
            .unwrap(),
            GateDecision::Allow
        );
        assert_eq!(
            authorize_invoke(
                &ctx_pm,
                "tasks_update",
                &serde_json::json!({"id": "l1", "updates": {"parentId": "l2"}}),
                Some(&doc),
                Some(&live_meta),
            )
            .unwrap(),
            GateDecision::Allow
        );
        assert!(matches!(
            authorize_invoke(
                &ctx_pm,
                "tasks_reorder",
                &serde_json::json!({"items": [{"id": "l1", "parentId": null}]}),
                Some(&doc),
                Some(&live_meta),
            ),
            Err(GateError::BadRequest(_))
        ));
        assert_eq!(
            authorize_invoke(
                &ctx_pm,
                "tasks_reorder",
                &serde_json::json!({"items": [{"id": "l1", "parentId": "l2"}]}),
                Some(&doc),
                Some(&live_meta),
            )
            .unwrap(),
            GateDecision::Allow
        );
    }

    #[test]
    #[should_panic(expected = "Lock order violation")]
    fn test_lock_order_enforced() {
        let ws = OrderedMutex::new(LockLevel::Workspace, ());
        let meta = OrderedMutex::new(LockLevel::Meta, ());
        let _g_ws = ws.lock();
        let _g_meta = meta.lock();
    }

    #[test]
    fn test_create_initial_owner_adopts_orphan_personal_workspace() {
        let mut meta = MetaStore {
            path: PathBuf::from("/tmp/unused2.json"),
            data: MetaData::default(),
        };
        meta.data.workspaces.insert(
            "orphan-ws".into(),
            WorkspaceRecord {
                id: "orphan-ws".into(),
                name: "Personal".into(),
                mode: WorkspaceMode::Personal,
                privacy_tier: PrivacyTier::Standard,
                creator_id: String::new(),
                allow_member_create_under_non_assigned: false,
                message_retention_days: None,
                archived_at: None,
                deleted_at: None,
                review_period: None,
                created_at: 0,
            },
        );
        let uid = meta.create_initial_owner("alice", "pw123456").unwrap();
        assert_eq!(meta.data.workspaces.len(), 1);
        assert_eq!(meta.data.workspaces["orphan-ws"].creator_id, uid);
        assert!(meta
            .data
            .memberships
            .iter()
            .any(|m| m.workspace_id == "orphan-ws" && m.user_id == uid && m.role == Role::Owner));
    }
}
