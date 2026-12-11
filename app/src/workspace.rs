use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::meta::{atomic_write_file, validate_workspace_id, LockLevel, OrderedMutex};
use crate::model::AppData;

pub struct WorkspaceState {
    pub workspace_id: String,
    pub file_path: PathBuf,
    pub doc: AppData,
    pub data_version: String,
}

/// Manages per-workspace JSON documents (`workspaces/<ws_id>/data.json`)
/// with per-workspace locks and SHA-256 `dataVersion` tracking.
pub struct WorkspaceManager {
    base_dir: PathBuf,
    /// Leaf mutex only for map lookup; never held while locking a WorkspaceState.
    locks: Mutex<HashMap<String, Arc<OrderedMutex<WorkspaceState>>>>,
}

impl WorkspaceManager {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn data_path(&self, workspace_id: &str) -> Result<PathBuf, String> {
        validate_workspace_id(workspace_id)?;
        Ok(self.base_dir.join(workspace_id).join("data.json"))
    }

    pub fn compute_version(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(64);
        for b in digest {
            hex.push_str(&format!("{:02x}", b));
        }
        format!("{}-{}", hex, bytes.len())
    }

    pub fn data_version_for(&self, workspace_id: &str) -> Result<String, String> {
        let path = self.data_path(workspace_id)?;
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Self::compute_version(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("none".to_string()),
            Err(e) => Err(format!("unreadable: {}", e)),
        }
    }

    pub fn get_or_load(
        &self,
        workspace_id: &str,
    ) -> Result<Arc<OrderedMutex<WorkspaceState>>, String> {
        validate_workspace_id(workspace_id)?;
        {
            let map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(workspace_id) {
                return Ok(existing.clone());
            }
        }

        let path = self.data_path(workspace_id)?;
        let (doc, version) = match std::fs::read(&path) {
            Ok(bytes) => {
                let version = Self::compute_version(&bytes);
                let doc: AppData = serde_json::from_slice(&bytes).map_err(|e| {
                    format!(
                        "Failed to parse workspace {} data.json: {}",
                        workspace_id, e
                    )
                })?;
                (doc, version)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (AppData::default(), "none".to_string())
            }
            Err(e) => return Err(format!("Failed to read workspace {}: {}", workspace_id, e)),
        };

        let entry = Arc::new(OrderedMutex::new(
            LockLevel::Workspace,
            WorkspaceState {
                workspace_id: workspace_id.to_string(),
                file_path: path,
                doc,
                data_version: version,
            },
        ));

        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        let existing = map
            .entry(workspace_id.to_string())
            .or_insert_with(|| entry.clone());
        Ok(existing.clone())
    }

    pub fn refresh_if_changed(&self, state: &mut WorkspaceState) -> Result<bool, String> {
        let bytes = match std::fs::read(&state.file_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("Failed reading {}: {}", state.file_path.display(), e)),
        };
        let disk_ver = Self::compute_version(&bytes);
        if disk_ver == state.data_version {
            return Ok(false);
        }
        let doc: AppData = serde_json::from_slice(&bytes)
            .map_err(|e| format!("Failed parsing {}: {}", state.file_path.display(), e))?;
        state.doc = doc;
        state.data_version = disk_ver;
        Ok(true)
    }

    pub fn save_atomic(&self, state: &mut WorkspaceState) -> Result<String, String> {
        validate_workspace_id(&state.workspace_id)?;
        let bytes = serde_json::to_vec_pretty(&state.doc)
            .map_err(|e| format!("Failed serializing workspace {}: {}", state.workspace_id, e))?;
        atomic_write_file(&state.file_path, &bytes, true)
            .map_err(|e| format!("Failed writing {}: {}", state.file_path.display(), e))?;
        state.data_version = Self::compute_version(&bytes);
        Ok(state.data_version.clone())
    }
}
