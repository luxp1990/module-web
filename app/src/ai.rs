use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::store::DataStore;

pub const AI_SECRETS_FILENAME: &str = "ai-secrets.json";
const HTTP_TIMEOUT_SECS: u64 = 45;
pub const MAX_AI_PROMPT_CHARS: usize = 60_000;

const TASK_JSON_SCHEMA_LOCK: &str = r#"
[NON-EDITABLE OUTPUT SCHEMA]
Output ONLY compact minified JSON (no markdown fences, no commentary).
Fill ONLY the fixed fields below for each task in {"tasks":[...]} (or a JSON array):
- "content": string (required, concise actionable title)
- "priority": "p0"|"p1"|"p2"|null (p0=urgent/high, p1=medium, p2=low)
- "startDate": "YYYY-MM-DD"|null (resolve relative dates from Current local date)
- "deadline": "YYYY-MM-DD"|null (resolve relative dates from Current local date)
- "children": array of same objects (omit or [] if none)
- For task breakdown: output ONLY the subtasks; NEVER repeat or wrap the target parent task itself as a node."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    #[default]
    Openai,
    Deepseek,
    Gemini,
    Anthropic,
    Siliconflow,
    Qwen,
    Moonshot,
    Zhipu,
    Ollama,
    #[serde(other)]
    Custom,
}

impl AiProvider {
    pub fn default_base_url(&self) -> &'static str {
        match self {
            Self::Openai => "https://api.openai.com/v1",
            Self::Deepseek => "https://api.deepseek.com/v1",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Siliconflow => "https://api.siliconflow.cn/v1",
            Self::Qwen => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Self::Moonshot => "https://api.moonshot.cn/v1",
            Self::Zhipu => "https://open.bigmodel.cn/api/paas/v4",
            Self::Ollama => "http://localhost:11434/v1",
            Self::Custom => "",
        }
    }

    pub fn default_model(&self) -> &'static str {
        match self {
            Self::Openai => "gpt-4o-mini",
            Self::Deepseek => "deepseek-chat",
            Self::Gemini => "gemini-2.5-flash",
            Self::Anthropic => "claude-sonnet-4-5-20250929",
            Self::Siliconflow => "Qwen/Qwen2.5-72B-Instruct",
            Self::Qwen => "qwen-plus",
            Self::Moonshot => "moonshot-v1-8k",
            Self::Zhipu => "glm-4-flash",
            Self::Ollama => "qwen2.5:7b",
            Self::Custom => "gpt-4o-mini",
        }
    }
}

pub fn default_weekly_report_prompt() -> String {
    "You are a concise, structured work-report assistant. Summarize the completed tasks into a clear weekly report grouped by theme or project, highlighting key outcomes and next steps. Respond in the requested language (Chinese if \"zh\"/Chinese, otherwise English).".to_string()
}

pub fn default_task_breakdown_prompt() -> String {
    "You are an expert project planner. Based on the task title, task description/notes, and any extra instruction, decide if the task genuinely benefits from decomposition. If it has clear multi-step scope, break it down into concrete, actionable subtasks within the requested maximum task count and nesting depth. Output ONLY the subtasks; NEVER repeat or wrap the target parent task itself as a node. If the task is already atomic, trivial, or lacks enough context/description (e.g., a vague short noun with no notes or instructions), DO NOT force a breakdown—return an empty array [] instead of inventing filler steps. Respond in the requested language (Chinese if \"zh\"/Chinese, otherwise English).".to_string()
}

pub fn default_notes_to_tasks_prompt() -> String {
    "You are an expert productivity assistant. Extract actionable tasks, priorities, and any implied dates from the provided note content. Respond in the requested language (Chinese if \"zh\"/Chinese, otherwise English).".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiPrompts {
    #[serde(default = "default_weekly_report_prompt")]
    pub weekly_report: String,
    #[serde(default = "default_task_breakdown_prompt")]
    pub task_breakdown: String,
    #[serde(default = "default_notes_to_tasks_prompt")]
    pub notes_to_tasks: String,
}

impl Default for AiPrompts {
    fn default() -> Self {
        Self {
            weekly_report: default_weekly_report_prompt(),
            task_breakdown: default_task_breakdown_prompt(),
            notes_to_tasks: default_notes_to_tasks_prompt(),
        }
    }
}

// NOTE: no derived Debug — a derived impl would print the API key
// in plain text (dbg11 #4). See the manual impl below.
#[derive(Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiConfig {
    #[serde(default)]
    pub provider: AiProvider,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompts: AiPrompts,
}

impl std::fmt::Debug for AiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiConfig")
            .field("provider", &self.provider)
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("prompts", &self.prompts)
            .finish()
    }
}

impl std::fmt::Debug for AiConfigInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiConfigInput")
            .field("provider", &self.provider)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("clear_api_key", &self.clear_api_key)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("prompts", &self.prompts)
            .finish()
    }
}

impl std::fmt::Debug for AiSecretsDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiSecretsDisk")
            .field("provider", &self.provider)
            .field("api_key", &"[REDACTED]")
            .field("api_key_enc", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("prompts", &self.prompts)
            .finish()
    }
}

impl AiConfig {
    pub fn effective_base_url(&self) -> String {
        let trimmed = self.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            self.provider.default_base_url().to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn effective_model(&self) -> String {
        let trimmed = self.model.trim();
        if trimmed.is_empty() {
            self.provider.default_model().to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn to_public(&self) -> AiConfigPublic {
        let trimmed_key = self.api_key.trim();
        AiConfigPublic {
            provider: self.provider,
            has_api_key: !trimmed_key.is_empty(),
            api_key_masked: mask_api_key(trimmed_key),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            effective_base_url: self.effective_base_url(),
            effective_model: self.effective_model(),
            prompts: self.prompts.clone(),
            default_prompts: AiPrompts::default(),
        }
    }

    pub fn apply_input(&mut self, input: AiConfigInput) {
        let old_effective = self.effective_base_url();
        self.provider = input.provider;
        let mut fresh_key = false;
        if input.clear_api_key {
            self.api_key.clear();
        } else if let Some(key) = input.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                self.api_key = trimmed.to_string();
                fresh_key = true;
            }
        }
        self.base_url = input.base_url.trim().to_string();
        // A saved key belongs to the endpoint it was entered for: if the
        // effective endpoint changes and no fresh key was supplied, drop
        // the old key instead of silently sending it to the new host.
        if !fresh_key && self.effective_base_url() != old_effective {
            self.api_key.clear();
        }
        self.model = input.model.trim().to_string();
        if let Some(prompts) = input.prompts {
            self.prompts = AiPrompts {
                weekly_report: non_empty_or(prompts.weekly_report, default_weekly_report_prompt),
                task_breakdown: non_empty_or(prompts.task_breakdown, default_task_breakdown_prompt),
                notes_to_tasks: non_empty_or(prompts.notes_to_tasks, default_notes_to_tasks_prompt),
            };
        }
    }
}

fn non_empty_or(value: String, fallback: fn() -> String) -> String {
    if value.trim().is_empty() {
        fallback()
    } else {
        value
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AiConfigPublic {
    pub provider: AiProvider,
    pub has_api_key: bool,
    pub api_key_masked: String,
    pub base_url: String,
    pub model: String,
    pub effective_base_url: String,
    pub effective_model: String,
    pub prompts: AiPrompts,
    pub default_prompts: AiPrompts,
}

// NOTE: no derived Debug — see AiConfig (dbg11 #4).
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConfigInput {
    pub provider: AiProvider,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompts: Option<AiPrompts>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedTaskItem {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub content: String,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub deadline: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub children: Vec<GeneratedTaskItem>,
}

pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    // Short keys expose too much with a 4+4 split (a 9-char key
    // showed 8 of 9 chars); mask fully up to 12 chars (dbg11 #5).
    if chars.len() <= 12 {
        return "****".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}****{suffix}")
}

pub fn secrets_path_for_data_path(data_path: &Path) -> PathBuf {
    let parent = data_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(AI_SECRETS_FILENAME)
}

pub fn resolve_secrets_path() -> PathBuf {
    // Desktop location (MODULE_DATA_PATH or the OS data dir). Web commands pass
    // DataStore::file_path instead; that is the server's tasks-data.json.
    secrets_path_for_data_path(&DataStore::resolve_data_path())
}

const DPAPI_PREFIX: &str = "dpapi:";
const FALLBACK_ENC_PREFIX: &str = "b64:";
#[cfg(not(windows))]
const KEYRING_PREFIX: &str = "keyring:";
// Desktop OS-keyring path. This web edition does not enable `os-keyring`
// (no secret-service daemon). The constants below exist so that path still
// compiles when the feature and the `keyring` crate are both turned on.
#[cfg(all(not(windows), feature = "os-keyring"))]
const KEYRING_SERVICE: &str = "com.module.taskmanager";
#[cfg(all(not(windows), feature = "os-keyring", not(test)))]
const KEYRING_ACCOUNT: &str = "ai-api-key";
#[cfg(all(not(windows), feature = "os-keyring", test))]
const KEYRING_ACCOUNT: &str = "ai-api-key-test";

// NOTE: no derived Debug — see AiConfig (dbg11 #4).
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AiSecretsDisk {
    #[serde(default)]
    provider: AiProvider,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api_key_enc: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    prompts: AiPrompts,
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn decode_char(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.len() % 4 != 0 {
        return Err("Invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.chunks_exact(4).enumerate() {
        let is_last = idx == cleaned.len() / 4 - 1;
        let pad = if chunk[3] == b'=' {
            if chunk[2] == b'=' { 2 } else { 1 }
        } else {
            0
        };
        if !is_last && pad > 0 {
            return Err("Invalid base64 padding".to_string());
        }
        let v0 = decode_char(chunk[0]).ok_or_else(|| "Invalid base64 character".to_string())?;
        let v1 = decode_char(chunk[1]).ok_or_else(|| "Invalid base64 character".to_string())?;
        let v2 = if pad == 2 {
            0
        } else {
            decode_char(chunk[2]).ok_or_else(|| "Invalid base64 character".to_string())?
        };
        let v3 = if pad >= 1 {
            0
        } else {
            decode_char(chunk[3]).ok_or_else(|| "Invalid base64 character".to_string())?
        };

        let triple = ((v0 as u32) << 18) | ((v1 as u32) << 12) | ((v2 as u32) << 6) | (v3 as u32);
        out.push(((triple >> 16) & 0xFF) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if pad == 0 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub fn protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut in_buf = plaintext.to_vec();
        let in_blob = DataBlob {
            cb_data: u32::try_from(in_buf.len()).map_err(|_| "API key too long".to_string())?,
            pb_data: if in_buf.is_empty() {
                std::ptr::null_mut()
            } else {
                in_buf.as_mut_ptr()
            },
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };

        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err(format!(
                "DPAPI CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let protected = unsafe {
            let result = if out_blob.pb_data.is_null() || out_blob.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize).to_vec()
            };
            if !out_blob.pb_data.is_null() {
                LocalFree(out_blob.pb_data as *mut c_void);
            }
            result
        };
        Ok(protected)
    }

    pub fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let mut in_buf = ciphertext.to_vec();
        let in_blob = DataBlob {
            cb_data: u32::try_from(in_buf.len()).map_err(|_| "Encrypted key too long".to_string())?,
            pb_data: if in_buf.is_empty() {
                std::ptr::null_mut()
            } else {
                in_buf.as_mut_ptr()
            },
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };

        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err(format!(
                "DPAPI CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let plaintext = unsafe {
            let result = if out_blob.pb_data.is_null() || out_blob.cb_data == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize).to_vec()
            };
            if !out_blob.pb_data.is_null() {
                LocalFree(out_blob.pb_data as *mut c_void);
            }
            result
        };
        Ok(plaintext)
    }
}

#[cfg(windows)]
fn protect_api_key(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let encrypted = dpapi::protect(plaintext.as_bytes())?;
    Ok(format!("{DPAPI_PREFIX}{}", base64_encode(&encrypted)))
}

#[cfg(all(not(windows), feature = "os-keyring"))]
fn store_api_key_in_keyring(plaintext: &str) -> Result<String, String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .map_err(|e| format!("Failed to access OS credential store: {e}"))?;
    entry
        .set_password(plaintext)
        .map_err(|e| format!("Failed to store API key in OS credential store: {e}"))?;
    Ok(format!("{KEYRING_PREFIX}{KEYRING_ACCOUNT}"))
}

#[cfg(all(not(windows), feature = "os-keyring"))]
fn load_api_key_from_keyring(account: &str) -> Result<String, String> {
    let target_account = if account.trim().is_empty() {
        KEYRING_ACCOUNT
    } else {
        account.trim()
    };
    let entry = keyring::Entry::new(KEYRING_SERVICE, target_account)
        .map_err(|e| format!("Failed to access OS credential store: {e}"))?;
    match entry.get_password() {
        Ok(secret) => Ok(secret),
        Err(keyring::Error::NoEntry) => Ok(String::new()),
        Err(e) => Err(format!("Failed to read API key from OS credential store: {e}")),
    }
}

#[cfg(all(not(windows), feature = "os-keyring"))]
fn delete_api_key_from_keyring() {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT) {
        let _ = entry.delete_credential();
    }
}

#[cfg(all(not(windows), feature = "os-keyring"))]
fn protect_api_key(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    match store_api_key_in_keyring(plaintext) {
        Ok(keyring_ref) => Ok(keyring_ref),
        Err(err) => {
            log::warn!("OS credential store unavailable, falling back to b64 storage: {err}");
            Ok(format!("{FALLBACK_ENC_PREFIX}{}", base64_encode(plaintext.as_bytes())))
        }
    }
}

// Web-edition adaptation: this headless server has no secret-service daemon,
// so the OS keyring path above is compiled out (`os-keyring` is off). The API
// key is stored in the secrets file next to the data file, as a b64: payload.
// write_ai_secrets_disk restricts that file to mode 0600 on unix.
#[cfg(all(not(windows), not(feature = "os-keyring")))]
fn protect_api_key(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        "{FALLBACK_ENC_PREFIX}{}",
        base64_encode(plaintext.as_bytes())
    ))
}

fn unprotect_api_key(encoded: &str) -> Result<String, String> {
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if let Some(payload) = trimmed.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            let bytes = base64_decode(payload)?;
            let plain = dpapi::unprotect(&bytes)?;
            return String::from_utf8(plain)
                .map_err(|e| format!("Decrypted API key is not valid UTF-8: {e}"));
        }
        #[cfg(not(windows))]
        {
            let _ = payload;
            return Err("DPAPI encrypted key cannot be decrypted on non-Windows platform".to_string());
        }
    }
    #[cfg(not(windows))]
    if let Some(account) = trimmed.strip_prefix(KEYRING_PREFIX) {
        #[cfg(feature = "os-keyring")]
        {
            return load_api_key_from_keyring(account);
        }
        #[cfg(not(feature = "os-keyring"))]
        {
            // Web-edition adaptation: a desktop file may say `keyring:<account>`,
            // but nothing here can open the OS keyring. Drop only the key so the
            // rest of the config still loads and Settings can save a new one.
            log::warn!(
                "OS keyring API key ({KEYRING_PREFIX}{account}) cannot be read in the web edition; treating it as unset"
            );
            return Ok(String::new());
        }
    }
    if let Some(payload) = trimmed.strip_prefix(FALLBACK_ENC_PREFIX) {
        let bytes = base64_decode(payload)?;
        return String::from_utf8(bytes)
            .map_err(|e| format!("Decoded API key is not valid UTF-8: {e}"));
    }
    Ok(trimmed.to_string())
}

/// Process-wide lock for ai-secrets.json writes (dbg11 #1): two
/// concurrent saves used the same `{file}.tmp.{pid}` name and truncated
/// each other. The lock serializes writers; the unique tmp name +
/// create_new below is the second layer for writers outside this
/// process. Reads are safe without it: the rename is atomic, so a
/// reader sees the old or the new complete file, never a torn one.
static SECRETS_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static SECRETS_TMP_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn write_ai_secrets_disk(path: &Path, disk: &AiSecretsDisk) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create AI config directory ({}): {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(disk)
        .map_err(|e| format!("Failed to serialize AI config: {e}"))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(AI_SECRETS_FILENAME);
    // Serialize writers in-process; a poisoned lock still guards the
    // file (its contents are meaningless here).
    let _write_guard = SECRETS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Unique tmp name per write + create_new (O_EXCL): a stale tmp
    // file from a crashed writer can no longer be truncated over.
    // Retry with a fresh counter value on collision.
    let mut tmp_path = PathBuf::new();
    let mut f = None;
    for _ in 0..10 {
        let n = SECRETS_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = path.with_file_name(format!(
            "{file_name}.tmp.{}-{}",
            std::process::id(),
            n
        ));
        #[cfg(unix)]
        let attempt = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&candidate)
        };
        #[cfg(not(unix))]
        let attempt = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate);
        match attempt {
            Ok(file) => {
                tmp_path = candidate;
                f = Some(file);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to write temporary AI config ({}): {e}",
                    candidate.display()
                ));
            }
        }
    }
    let mut f = f.ok_or_else(|| {
        "Failed to write temporary AI config: too many collisions".to_string()
    })?;
    {
        use std::io::Write;
        f.write_all(json.as_bytes()).map_err(|e| {
            format!(
                "Failed to write temporary AI config ({}): {e}",
                tmp_path.display()
            )
        })?;
    }
    // Close before rename (Windows cannot rename an open file; on
    // Unix this is only hygiene).
    drop(f);
    // Web-edition adaptation: the API key lives in this file. Restrict it
    // before rename so the secret is never left group/world-readable.
    #[cfg(unix)]
    if let Err(e) = set_secrets_file_mode(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to replace AI config ({}): {e}", path.display()));
    }
    #[cfg(unix)]
    set_secrets_file_mode(path)?;
    Ok(())
}

#[cfg(unix)]
fn set_secrets_file_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| {
        format!(
            "Failed to set AI secrets file mode to 0600 ({}): {e}",
            path.display()
        )
    })
}

/// Environment-supplied API key (dbg11 #3): when
/// `MODULE_AI_API_KEY` is set it wins over the disk key and is never
/// written to ai-secrets.json. Unsetting the variable falls back to
/// the stored key. The `_with_env` variants below exist so tests can
/// exercise the precedence without mutating process-global env vars.
pub const ENV_AI_API_KEY: &str = "MODULE_AI_API_KEY";

pub fn env_api_key() -> Option<String> {
    std::env::var(ENV_AI_API_KEY)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn load_ai_config(path: &Path) -> Result<AiConfig, String> {
    load_ai_config_with_env(path, env_api_key().as_deref())
}

fn load_ai_config_with_env(path: &Path, env_key: Option<&str>) -> Result<AiConfig, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AiConfig::default()),
        Err(e) => return Err(format!("Failed to read AI config ({}): {e}", path.display())),
    };
    // `mut` is only needed when the desktop keyring migration below is compiled in.
    #[allow(unused_mut)]
    let mut disk: AiSecretsDisk = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid AI config JSON ({}): {e}", path.display()))?;

    let enc_trimmed = disk.api_key_enc.trim();
    let legacy_trimmed = disk.api_key.trim();
    let disk_key = if !enc_trimmed.is_empty() {
        unprotect_api_key(enc_trimmed)?
    } else if !legacy_trimmed.is_empty() {
        legacy_trimmed.to_string()
    } else {
        String::new()
    };
    // An environment key wins over the stored key (dbg11 #3).
    let api_key = match env_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => k.to_string(),
        None => disk_key,
    };

    #[cfg(all(not(windows), feature = "os-keyring"))]
    if !api_key.is_empty() && !enc_trimmed.starts_with(KEYRING_PREFIX) {
        if let Ok(keyring_ref) = store_api_key_in_keyring(&api_key) {
            disk.api_key = String::new();
            disk.api_key_enc = keyring_ref;
            if let Err(err) = write_ai_secrets_disk(path, &disk) {
                log::warn!("Failed to persist migrated keyring reference to {}: {err}", path.display());
            }
        }
    }

    Ok(AiConfig {
        provider: disk.provider,
        api_key,
        base_url: disk.base_url,
        model: disk.model,
        prompts: disk.prompts,
    })
}

/// The `api_key_enc` value already on disk, if any. Used by the
/// env-key save path so an environment key never overwrites it.
fn read_existing_disk_enc(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let Ok(disk) = serde_json::from_slice::<AiSecretsDisk>(&bytes) else {
        return String::new();
    };
    disk.api_key_enc
}

pub fn save_ai_config(path: &Path, config: &AiConfig) -> Result<(), String> {
    save_ai_config_with_env(path, config, env_api_key().as_deref())
}

fn save_ai_config_with_env(
    path: &Path,
    config: &AiConfig,
    env_key: Option<&str>,
) -> Result<(), String> {
    let env_active = env_key.map(str::trim).filter(|k| !k.is_empty()).is_some();
    let api_key_enc = if env_active {
        // The env key must never land in ai-secrets.json (dbg11 #3):
        // keep whatever the disk already stored (possibly nothing)
        // so saving other settings does not clobber the stored key.
        read_existing_disk_enc(path)
    } else {
        let trimmed_key = config.api_key.trim();
        if trimmed_key.is_empty() {
            #[cfg(all(not(windows), feature = "os-keyring"))]
            delete_api_key_from_keyring();
            String::new()
        } else {
            protect_api_key(trimmed_key)?
        }
    };
    let disk = AiSecretsDisk {
        provider: config.provider,
        api_key: String::new(),
        api_key_enc,
        base_url: config.base_url.clone(),
        model: config.model.clone(),
        prompts: config.prompts.clone(),
    };
    write_ai_secrets_disk(path, &disk)
}

pub fn build_weekly_report_prompt(
    config: &AiConfig,
    report_text: &str,
    language: &str,
) -> (String, String) {
    let system_prompt = config.prompts.weekly_report.trim().to_string();
    let user_prompt = format!(
        "Target language: {language}\n\nCompleted tasks / raw report:\n{report_text}"
    );
    (system_prompt, user_prompt)
}

pub fn build_task_breakdown_prompt(
    config: &AiConfig,
    task_content: &str,
    task_notes: Option<&str>,
    instruction: Option<&str>,
    max_subtasks_depth: usize,
    language: &str,
) -> (String, String) {
    let editable = config.prompts.task_breakdown.trim();
    let system_prompt = format!("{editable}\n{TASK_JSON_SCHEMA_LOCK}");
    let notes_section = task_notes
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(none)");
    let instruction_section = instruction
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(none)");
    let today = chrono::Local::now().format("%Y-%m-%d (%A)").to_string();
    let user_prompt = format!(
        "Current local date: {today}\nTarget language: {language}\nMax nesting depth: {max_subtasks_depth}\nTask: {task_content}\nNotes: {notes_section}\nExtra instruction: {instruction_section}"
    );
    (system_prompt, user_prompt)
}

pub fn build_notes_to_tasks_prompt(
    config: &AiConfig,
    note_content: &str,
    language: &str,
) -> (String, String) {
    let editable = config.prompts.notes_to_tasks.trim();
    let system_prompt = format!("{editable}\n{TASK_JSON_SCHEMA_LOCK}");
    let today = chrono::Local::now().format("%Y-%m-%d (%A)").to_string();
    let user_prompt = format!("Current local date: {today}\nTarget language: {language}\n\nNote content:\n{note_content}");
    (system_prompt, user_prompt)
}

pub fn extract_json_str(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = strip_markdown_fence(trimmed) {
        return after_open;
    }
    let Some(start) = trimmed.find(|c| c == '{' || c == '[') else {
        return trimmed;
    };
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        InString,
        InStringEscape,
        InLineComment,
        InBlockComment,
    }
    let mut depth: usize = 0;
    let mut state = State::Normal;
    let mut chars = trimmed[start..].char_indices().peekable();
    while let Some((rel_idx, ch)) = chars.next() {
        match state {
            State::Normal => match ch {
                '"' => state = State::InString,
                '/' => match chars.peek() {
                    Some(&(_, '/')) => {
                        chars.next();
                        state = State::InLineComment;
                    }
                    Some(&(_, '*')) => {
                        chars.next();
                        state = State::InBlockComment;
                    }
                    _ => {}
                },
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let end = start + rel_idx + ch.len_utf8();
                        return trimmed[start..end].trim();
                    }
                }
                _ => {}
            },
            State::InString => {
                if ch == '\\' {
                    state = State::InStringEscape;
                } else if ch == '"' {
                    state = State::Normal;
                }
            }
            State::InStringEscape => {
                state = State::InString;
            }
            State::InLineComment => {
                if ch == '\n' || ch == '\r' {
                    state = State::Normal;
                }
            }
            State::InBlockComment => {
                if ch == '*' {
                    if let Some(&(_, '/')) = chars.peek() {
                        chars.next();
                        state = State::Normal;
                    }
                }
            }
        }
    }
    trimmed[start..].trim()
}

fn strip_markdown_fence(input: &str) -> Option<&str> {
    let fence_start = input.find("```")?;
    let after_ticks = &input[fence_start + 3..];
    let header_end = after_ticks.find('\n')?;
    let body = &after_ticks[header_end + 1..];
    let fence_end = body.find("```")?;
    Some(body[..fence_end].trim())
}

fn strip_json_comments(input: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        InString,
        InStringEscape,
        InLineComment,
        InBlockComment,
    }

    let mut out = String::with_capacity(input.len());
    let mut state = State::Normal;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match state {
            State::Normal => {
                if ch == '"' {
                    out.push(ch);
                    state = State::InString;
                } else if ch == '/' {
                    match chars.peek() {
                        Some(&'/') => {
                            chars.next();
                            state = State::InLineComment;
                        }
                        Some(&'*') => {
                            chars.next();
                            state = State::InBlockComment;
                        }
                        _ => out.push(ch),
                    }
                } else {
                    out.push(ch);
                }
            }
            State::InString => {
                out.push(ch);
                if ch == '\\' {
                    state = State::InStringEscape;
                } else if ch == '"' {
                    state = State::Normal;
                }
            }
            State::InStringEscape => {
                out.push(ch);
                state = State::InString;
            }
            State::InLineComment => {
                if ch == '\n' || ch == '\r' {
                    out.push(ch);
                    state = State::Normal;
                }
            }
            State::InBlockComment => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    state = State::Normal;
                }
            }
        }
    }

    out
}

pub fn parse_generated_tasks(raw: &str) -> Result<Vec<GeneratedTaskItem>, String> {
    let json_str = extract_json_str(raw);
    let cleaned_json = strip_json_comments(json_str);
    let value: Value = serde_json::from_str(&cleaned_json)
        .map_err(|e| format!("Failed to parse AI task JSON: {e}"))?;

    let items: Vec<GeneratedTaskItem> = if value.is_array() {
        serde_json::from_value(value)
            .map_err(|e| format!("Invalid task array structure: {e}"))?
    } else if let Some(tasks_val) = value.get("tasks").filter(|v| v.is_array()) {
        serde_json::from_value(tasks_val.clone())
            .map_err(|e| format!("Invalid tasks field structure: {e}"))?
    } else {
        return Err("AI response JSON must be an array or an object with a 'tasks' array".to_string());
    };

    Ok(sanitize_tasks(items))
}

fn sanitize_tasks(items: Vec<GeneratedTaskItem>) -> Vec<GeneratedTaskItem> {
    items
        .into_iter()
        .filter_map(|mut item| {
            let trimmed = item.content.trim().to_string();
            if trimmed.is_empty() {
                return None;
            }
            item.content = trimmed;
            item.children = sanitize_tasks(item.children);
            Some(item)
        })
        .collect()
}

/// Validated DNS pin for a hostname base_url (ag1212): the exact
/// socket addresses check_base_url_host_public approved, forced on
/// the HTTP client so reqwest cannot re-resolve the name to a
/// different (private) address between check and connect.
type DnsPin = Option<(String, Vec<std::net::SocketAddr>)>;

fn http_client(pin: &DnsPin) -> Result<Client, String> {
    // Web-edition adaptation: each AI command is block_on'd on a short-lived
    // current-thread runtime (see main.rs). A process-global client would be
    // bound to the first of those runtimes and fail after that runtime is dropped.
    // Build the client inside the call so it lives and dies with that runtime.
    // Timeouts, redirects, and request shape match the desktop client.
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS));
    if let Some((host, addrs)) = pin {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))
}

fn validate_prompt_size(system_prompt: &str, user_prompt: &str) -> Result<(), String> {
    let total_chars = system_prompt.chars().count() + user_prompt.chars().count();
    if total_chars > MAX_AI_PROMPT_CHARS {
        return Err(format!(
            "ERR_INPUT_TOO_LARGE ({total_chars} chars > {MAX_AI_PROMPT_CHARS} max)"
        ));
    }
    Ok(())
}

fn sanitize_error_message(msg: &str, api_key: &str) -> String {
    let mut sanitized = msg.to_string();
    let trimmed = api_key.trim();
    if !trimmed.is_empty() {
        sanitized = sanitized.replace(trimmed, "[REDACTED]");
    }
    for param in ["?key=", "&key=", "?api_key=", "&api_key="] {
        let mut search_from = 0;
        while let Some(rel_idx) = sanitized[search_from..].find(param) {
            let value_start = search_from + rel_idx + param.len();
            let value_end = sanitized[value_start..]
                .find(|c: char| c == '&' || c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']'))
                .map(|rel| value_start + rel)
                .unwrap_or(sanitized.len());
            sanitized.replace_range(value_start..value_end, "[REDACTED]");
            search_from = value_start + "[REDACTED]".len();
        }
    }
    sanitized
}

fn validate_model_name(provider: AiProvider, model: &str) -> Result<(), String> {
    if model.is_empty()
        || model.contains('?')
        || model.contains('#')
        || model.contains('\\')
        || model.contains("..")
        || (provider == AiProvider::Gemini && model.contains('/'))
    {
        return Err("Invalid model name".to_string());
    }
    Ok(())
}

/// Whether an IP may be the target of an AI request (dbg12 #2).
/// Only the loopback exceptions the HTTPS rule already allows
/// (127.0.0.1, ::1) pass; the rest of 127/8, RFC1918, link-local,
/// unique-local, unspecified and multicast addresses are refused.
/// Tailscale CGNAT (100.64/10) is NOT in this list: it is not RFC1918
/// and the verdict scopes the block to RFC1918 / link-local / 0/8.
fn ip_is_allowed_ai_destination(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            if v4.octets() == [127, 0, 0, 1] {
                return true;
            }
            if v4.octets()[0] == 127 {
                return false; // the rest of 127/8 is not an exception
            }
            if v4.is_unspecified() || v4.octets()[0] == 0 {
                return false; // 0.0.0.0/8
            }
            if v4.is_private() || v4.is_link_local() || v4.is_multicast() {
                return false;
            }
            // 198.18/15 benchmarking range (non-routable; no stable
            // std helper for it on this toolchain).
            let o = v4.octets();
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return false;
            }
            true
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true; // ::1
            }
            // ag1212: IPv4-mapped/compatible forms (::ffff:a.b.c.d,
            // ::a.b.c.d) route to the embedded IPv4 address on
            // dual-stack hosts — judge them by the IPv4 rules, or
            // [::ffff:169.254.169.254] sails past every v4 block.
            if let Some(v4) = v6.to_ipv4() {
                return ip_is_allowed_ai_destination(std::net::IpAddr::V4(v4));
            }
            let seg = v6.segments();
            if v6.is_unspecified() {
                return false; // ::
            }
            if seg[0] & 0xfe00 == 0xfc00 {
                return false; // fc00::/7 unique-local
            }
            if seg[0] & 0xffc0 == 0xfe80 {
                return false; // fe80::/10 link-local
            }
            if seg[0] & 0xff00 == 0xff00 {
                return false; // ff00::/8 multicast
            }
            true
        }
    }
}

/// Reject a base_url host that is not a public destination (dbg12 #2).
fn check_base_url_host_public(host: Option<&str>, port: Option<u16>) -> Result<DnsPin, String> {
    use std::net::ToSocketAddrs;
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return Err("Base URL must have a host".to_string());
    };
    // IPv6 literals arrive bracketed from Url::host_str ("[::1]").
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip_is_allowed_ai_destination(ip) {
            return Ok(None); // literal IP: nothing to pin
        }
        return Err(format!(
            "Base URL host {host} is not a public address (SSRF guard)"
        ));
    }
    // Hostname: resolve it; every resolved address must be public.
    // DNS here is deliberate (dbg12 #2): a literal-host check alone
    // can be bypassed by a name that resolves to a private IP.
    let port = port.unwrap_or(443);
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("Base URL host {host} could not be resolved: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Base URL host {host} could not be resolved"));
    }
    for sa in &addrs {
        if !ip_is_allowed_ai_destination(sa.ip()) {
            return Err(format!(
                "Base URL host {host} resolves to a non-public address (SSRF guard)"
            ));
        }
    }
    // Pin the validated addresses (ag1212 DNS-rebinding TOCTOU):
    // the client must connect to these, not re-resolve the name.
    Ok(Some((host.to_string(), addrs)))
}

fn require_api_key_and_base_url<'a>(
    config: &'a AiConfig,
) -> Result<(&'a str, String, DnsPin), String> {
    let api_key = config.api_key.trim();
    if api_key.is_empty() && !matches!(config.provider, AiProvider::Ollama | AiProvider::Custom) {
        return Err("ERR_API_KEY_MISSING".to_string());
    }
    let base_url = config.effective_base_url();
    if base_url.is_empty() {
        return Err("Base URL is required".to_string());
    }
    let parsed = reqwest::Url::parse(&base_url)
        .map_err(|e| format!("Invalid Base URL: {e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err("Base URL must use http or https".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Base URL must not contain embedded credentials".to_string());
    }
    let is_loopback = matches!(
        parsed.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    );
    if !api_key.is_empty() && scheme != "https" && !is_loopback {
        return Err("API key requires HTTPS Base URL (except localhost/loopback)".to_string());
    }
    // SSRF guard (dbg12 #2; overturns dbg11 #2's Low): any workspace
    // member can reach this choke point with UNSAVED input via
    // ai_test_connection / ai_list_models (ConfigRead only), so the
    // destination itself must be public. Literal IPs are judged
    // directly; hostnames are resolved and every resolved address
    // must be public; unresolvable hosts fail closed.
    let pin = check_base_url_host_public(parsed.host_str(), parsed.port_or_known_default())?;
    Ok((api_key, base_url, pin))
}

async fn call_llm(
    config: &AiConfig,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<String, String> {
    let (api_key, base_url, pin) = require_api_key_and_base_url(config)?;
    let client = http_client(&pin)?;
    let model = config.effective_model();
    validate_model_name(config.provider, &model)?;

    match config.provider {
        AiProvider::Gemini => {
            let url = format!("{base_url}/models/{model}:generateContent");
            let body = json!({
                "systemInstruction": {
                    "parts": [{ "text": system_prompt }]
                },
                "contents": [
                    {
                        "role": "user",
                        "parts": [{ "text": user_prompt }]
                    }
                ],
                "generationConfig": {
                    "temperature": 0.3
                }
            });

            let resp = client
                .post(&url)
                .header("x-goog-api-key", api_key)
                .json(&body)
                .send()
                .await
                .map_err(|e| sanitize_error_message(&format!("Gemini request failed: {e}"), api_key))?;

            let payload = read_json_response(resp, "Gemini", api_key).await?;

            let parts = payload
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
                .ok_or_else(|| "Gemini response missing candidates[0].content.parts".to_string())?;

            let text: String = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");

            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                return Err("Gemini response returned empty text".to_string());
            }
            Ok(trimmed)
        }
        AiProvider::Anthropic => {
            let url = format!("{base_url}/messages");
            let body = json!({
                "model": model,
                "max_tokens": 4096,
                "system": system_prompt,
                "messages": [
                    { "role": "user", "content": user_prompt }
                ],
                "temperature": 0.3
            });

            let resp = client
                .post(&url)
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
                .send()
                .await
                .map_err(|e| sanitize_error_message(&format!("Anthropic request failed: {e}"), api_key))?;

            let payload = read_json_response(resp, "Anthropic", api_key).await?;

            let parts = payload
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| "Anthropic response missing content".to_string())?;

            let text: String = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) != Some("thinking"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");

            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                return Err("Anthropic response returned empty text".to_string());
            }
            Ok(trimmed)
        }
        AiProvider::Openai
        | AiProvider::Deepseek
        | AiProvider::Siliconflow
        | AiProvider::Qwen
        | AiProvider::Moonshot
        | AiProvider::Zhipu
        | AiProvider::Ollama
        | AiProvider::Custom => {
            let url = format!("{base_url}/chat/completions");
            let body = json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt }
                ],
                "temperature": 0.3
            });

            let mut req = client.post(&url).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| sanitize_error_message(&format!("AI request failed: {e}"), api_key))?;

            let payload = read_json_response(resp, "AI", api_key).await?;

            payload
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "AI response missing choices[0].message.content".to_string())
        }
    }
}

pub async fn list_models(config: &AiConfig) -> Result<Vec<String>, String> {
    let (api_key, base_url, pin) = require_api_key_and_base_url(config)?;
    let client = http_client(&pin)?;
    let url = format!("{base_url}/models");

    let mut req = client.get(&url);
    match config.provider {
        AiProvider::Gemini => {
            req = req.header("x-goog-api-key", api_key);
        }
        AiProvider::Anthropic => {
            req = req
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01");
        }
        _ => {
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key);
            }
        }
    }

    let resp = req
        .send()
        .await
        .map_err(|e| sanitize_error_message(&format!("Failed to fetch models: {e}"), api_key))?;

    let payload = read_json_response(resp, "models", api_key).await?;

    let mut models: Vec<String> = match config.provider {
        AiProvider::Gemini => payload
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("name").and_then(Value::as_str))
                    .map(|name| name.strip_prefix("models/").unwrap_or(name).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        _ => {
            if let Some(arr) = payload.get("data").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str))
                    .map(|id| id.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else if let Some(arr) = payload.get("models").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(|m| {
                        m.get("id")
                            .or_else(|| m.get("name"))
                            .and_then(Value::as_str)
                    })
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                Vec::new()
            }
        }
    };

    models.sort();
    models.dedup();
    Ok(models)
}

/// Hard response-body caps (dbg12 #5): the 45 s client timeout
/// bounds duration but not volume, and a fast huge body could still
/// fill memory. Error bodies are capped at 64 KiB (only 300 chars are
/// ever surfaced), success JSON at 4 MiB.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Read a response body chunk by chunk, failing once `limit` bytes
/// have been exceeded instead of buffering an unbounded body.
async fn read_capped_body(resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    let mut resp = resp;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len() + chunk.len() > limit {
                    return Err(format!(
                        "Response body exceeds the {limit} byte limit"
                    ));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

async fn read_json_response(
    resp: reqwest::Response,
    label: &str,
    api_key: &str,
) -> Result<Value, String> {
    let status = resp.status();
    if !status.is_success() {
        let body_text = match read_capped_body(resp, MAX_ERROR_BODY_BYTES).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                let err_msg = sanitize_error_message(&e, api_key);
                let truncated: String = err_msg.chars().take(300).collect();
                return Err(format!(
                    "AI API error (HTTP {}): <failed to read response body: {}>",
                    status.as_u16(),
                    truncated
                ));
            }
        };
        return Err(format_api_error_text(status.as_u16(), &body_text, api_key));
    }

    let bytes = read_capped_body(resp, MAX_JSON_BODY_BYTES)
        .await
        .map_err(|e| sanitize_error_message(&format!("Failed to read {label} response ({status}): {e}"), api_key))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| sanitize_error_message(&format!("Failed to read {label} response ({status}): {e}"), api_key))
}

fn format_api_error_text(status: u16, body_text: &str, api_key: &str) -> String {
    let extracted = serde_json::from_str::<Value>(body_text)
        .ok()
        .and_then(|payload| {
            payload
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| payload.get("error").and_then(Value::as_str))
                .or_else(|| payload.get("message").and_then(Value::as_str))
                .or_else(|| payload.get("detail").and_then(Value::as_str))
                .or_else(|| payload.pointer("/0/error/message").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let raw_msg = extracted.unwrap_or_else(|| {
        let trimmed = body_text.trim();
        if trimmed.is_empty() {
            "<empty response body>".to_string()
        } else {
            trimmed.to_string()
        }
    });
    let sanitized = sanitize_error_message(&raw_msg, api_key);
    let truncated: String = sanitized.chars().take(300).collect();
    format!("AI API error (HTTP {status}): {truncated}")
}

pub async fn test_connection(config: &AiConfig) -> Result<String, String> {
    call_llm(
        config,
        "You are a connectivity check assistant. Reply briefly with OK.",
        "Ping",
    )
    .await
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BreakdownResult {
    pub items: Vec<GeneratedTaskItem>,
    pub total_before_cap: usize,
    pub dropped_count: usize,
}

fn count_generated_tasks(items: &[GeneratedTaskItem]) -> usize {
    items
        .iter()
        .map(|item| 1 + count_generated_tasks(&item.children))
        .sum()
}

/// Depth of a generated tree: top-level items are depth 1. Used by
/// both breakdown_task (caller-supplied max) and notes_to_tasks
/// (store max level) so the two paths share one meaning (dbg12 #1/#3).
fn generated_tree_depth(items: &[GeneratedTaskItem]) -> usize {
    items
        .iter()
        .map(|item| 1 + generated_tree_depth(&item.children))
        .max()
        .unwrap_or(0)
}

/// Drop every node deeper than `max_depth` (top-level items are depth
/// 1), pruning whole subtrees. Must run AFTER unwrap_and_dedup_parent
/// (dbg12 #1): that step promotes a single root's children one level
/// up, which changes depths.
fn cap_task_depth(items: &mut Vec<GeneratedTaskItem>, max_depth: usize) {
    fn prune(items: &mut Vec<GeneratedTaskItem>, depth: usize, max_depth: usize) {
        if depth >= max_depth {
            for item in items.iter_mut() {
                item.children.clear();
            }
            return;
        }
        for item in items.iter_mut() {
            prune(&mut item.children, depth + 1, max_depth);
        }
    }
    if max_depth == 0 {
        items.clear();
        return;
    }
    prune(items, 1, max_depth);
}

pub async fn generate_weekly_report(
    config: &AiConfig,
    report_text: &str,
    language: &str,
) -> Result<String, String> {
    let (system_prompt, user_prompt) = build_weekly_report_prompt(config, report_text, language);
    validate_prompt_size(&system_prompt, &user_prompt)?;
    call_llm(config, &system_prompt, &user_prompt).await
}

pub async fn breakdown_task(
    config: &AiConfig,
    task_content: &str,
    task_notes: Option<&str>,
    instruction: Option<&str>,
    max_subtasks_depth: usize,
    max_tasks: usize,
    language: &str,
) -> Result<BreakdownResult, String> {
    let limit = max_tasks.clamp(1, 20);
    // A zero depth budget means "no breakdown": return empty without
    // spending an LLM call (dbg12 #1).
    if max_subtasks_depth == 0 {
        return Ok(BreakdownResult {
            items: Vec::new(),
            total_before_cap: 0,
            dropped_count: 0,
        });
    }
    let (system_prompt, mut user_prompt) = build_task_breakdown_prompt(
        config,
        task_content,
        task_notes,
        instruction,
        max_subtasks_depth,
        language,
    );
    user_prompt.push_str(&format!(
        "\nMaximum total subtasks (strictly <= {limit}, or 0 / [] if no breakdown is meaningful): {limit}"
    ));
    validate_prompt_size(&system_prompt, &user_prompt)?;
    let raw = call_llm(config, &system_prompt, &user_prompt).await?;
    let mut items = parse_generated_tasks(&raw)?;
    unwrap_and_dedup_parent(&mut items, task_content);
    let total_before_cap = count_generated_tasks(&items);
    // Depth cap AFTER the unwrap (dbg12 #1), then the count cap; both
    // feed the same dropped_count.
    cap_task_depth(&mut items, max_subtasks_depth);
    cap_generated_tasks(&mut items, limit);
    let total_after_cap = count_generated_tasks(&items);
    let dropped_count = total_before_cap.saturating_sub(total_after_cap);
    Ok(BreakdownResult {
        items,
        total_before_cap,
        dropped_count,
    })
}

fn unwrap_and_dedup_parent(items: &mut Vec<GeneratedTaskItem>, task_content: &str) {
    let target = task_content.trim();
    if target.is_empty() {
        return;
    }
    if items.len() == 1
        && items[0].content.trim().eq_ignore_ascii_case(target)
        && !items[0].children.is_empty()
    {
        let parent = items.remove(0);
        *items = parent.children;
    }
    items.retain(|item| {
        !(item.children.is_empty() && item.content.trim().eq_ignore_ascii_case(target))
    });
}

fn cap_generated_tasks(items: &mut Vec<GeneratedTaskItem>, limit: usize) {
    // Breadth-first budget (dbg12 #4): the old DFS spent the whole
    // budget inside the first top-level item's subtree, silently
    // starving later top-level siblings. Count nodes per depth,
    // allocate the budget level by level, then prune.
    let mut counts: Vec<usize> = Vec::new();
    let mut level: Vec<&GeneratedTaskItem> = items.iter().collect();
    while !level.is_empty() {
        counts.push(level.len());
        level = level.iter().flat_map(|it| it.children.iter()).collect();
    }
    let mut remaining = limit;
    let keep: Vec<usize> = counts
        .iter()
        .map(|&c| {
            let k = c.min(remaining);
            remaining -= k;
            k
        })
        .collect();
    fn prune(
        items: &mut Vec<GeneratedTaskItem>,
        depth: usize,
        keep: &[usize],
        used: &mut [usize],
    ) {
        if depth >= keep.len() {
            items.clear();
            return;
        }
        let mut kept = Vec::new();
        for mut item in items.drain(..) {
            if used[depth] >= keep[depth] {
                continue; // drops the whole subtree
            }
            used[depth] += 1;
            prune(&mut item.children, depth + 1, keep, used);
            kept.push(item);
        }
        *items = kept;
    }
    let mut used = vec![0usize; counts.len()];
    prune(items, 0, &keep, &mut used);
}

pub async fn notes_to_tasks(
    config: &AiConfig,
    note_content: &str,
    language: &str,
) -> Result<Vec<GeneratedTaskItem>, String> {
    let (system_prompt, user_prompt) = build_notes_to_tasks_prompt(config, note_content, language);
    validate_prompt_size(&system_prompt, &user_prompt)?;
    let raw = call_llm(config, &system_prompt, &user_prompt).await?;
    let mut items = parse_generated_tasks(&raw)?;
    // Same bounding as breakdown_task (dbg12 #3): at most 20 nodes,
    // no deeper than the store's max task level. The count cap also
    // protects the downstream proposal (ops cap 200) from a runaway
    // model output.
    cap_task_depth(&mut items, crate::store::MAX_TASK_LEVEL);
    cap_generated_tasks(&mut items, 20);
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AppData;
    use uuid::Uuid;

    #[test]
    fn secrets_file_is_isolated_from_app_data() {
        let dir = std::env::temp_dir().join(format!("module-ai-test-{}", Uuid::new_v4()));
        let data_path = dir.join("tasks-data.json");
        let secrets_path = secrets_path_for_data_path(&data_path);

        assert_eq!(secrets_path, dir.join(AI_SECRETS_FILENAME));
        assert_ne!(secrets_path, data_path);

        let config = AiConfig {
            provider: AiProvider::Deepseek,
            api_key: "sk-secret-value-9876".to_string(),
            base_url: String::new(),
            model: String::new(),
            prompts: AiPrompts::default(),
        };
        save_ai_config(&secrets_path, &config).expect("save ai config");

        let disk_json = fs::read_to_string(&secrets_path).expect("read secrets json");
        assert!(!disk_json.contains("sk-secret-value-9876"));
        assert!(disk_json.contains("apiKeyEnc"));
        #[cfg(windows)]
        assert!(disk_json.contains("dpapi:"));
        // Web-edition adaptation: the secrets file is owner-read/write only.
        #[cfg(all(unix, not(feature = "os-keyring")))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secrets_path)
                .expect("stat secrets")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(disk_json.contains("b64:"));
        }

        let loaded = load_ai_config(&secrets_path).expect("load ai config");
        assert_eq!(loaded, config);

        let app_data_json = serde_json::to_string(&AppData::default()).expect("serialize AppData");
        assert!(!app_data_json.contains("sk-secret-value-9876"));
        assert!(!app_data_json.contains("apiKey"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_key_protection_roundtrip_and_legacy_migration() {
        let secret = "sk-live-test-key-0123456789-中文";
        let protected = protect_api_key(secret).expect("protect key");
        assert!(!protected.contains(secret));
        let unprotected = unprotect_api_key(&protected).expect("unprotect key");
        assert_eq!(unprotected, secret);

        // Legacy plaintext migration on next save
        let dir = std::env::temp_dir().join(format!("module-ai-legacy-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let secrets_path = dir.join(AI_SECRETS_FILENAME);
        let legacy_json = serde_json::json!({
            "provider": "openai",
            "apiKey": "sk-legacy-plaintext-9999",
            "baseUrl": "",
            "model": ""
        });
        fs::write(&secrets_path, serde_json::to_string(&legacy_json).unwrap()).expect("write legacy");

        let loaded = load_ai_config(&secrets_path).expect("load legacy");
        assert_eq!(loaded.api_key, "sk-legacy-plaintext-9999");

        save_ai_config(&secrets_path, &loaded).expect("resave migrated");
        let migrated_disk = fs::read_to_string(&secrets_path).expect("read migrated");
        assert!(!migrated_disk.contains("sk-legacy-plaintext-9999"));
        assert!(migrated_disk.contains("apiKeyEnc"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_sanitization_and_missing_key_check() {
        let leaked = "error sending request for url (https://generativelanguage.googleapis.com/v1beta/models?key=AIzaSecret123&alt=json) with sk-abc123";
        let sanitized = sanitize_error_message(leaked, "sk-abc123");
        assert!(!sanitized.contains("AIzaSecret123"));
        assert!(!sanitized.contains("sk-abc123"));
        assert!(sanitized.contains("[REDACTED]"));

        let missing_openai = AiConfig {
            provider: AiProvider::Openai,
            api_key: String::new(),
            ..AiConfig::default()
        };
        assert_eq!(
            require_api_key_and_base_url(&missing_openai).unwrap_err(),
            "ERR_API_KEY_MISSING"
        );

        let ollama_no_key = AiConfig {
            provider: AiProvider::Ollama,
            api_key: String::new(),
            ..AiConfig::default()
        };
        assert!(require_api_key_and_base_url(&ollama_no_key).is_ok());

        let custom_no_key = AiConfig {
            provider: AiProvider::Custom,
            api_key: String::new(),
            base_url: "http://localhost:1234/v1".to_string(),
            ..AiConfig::default()
        };
        assert!(require_api_key_and_base_url(&custom_no_key).is_ok());

        let unknown_provider: AiProvider = serde_json::from_str("\"some_unknown_provider\"").unwrap();
        assert_eq!(unknown_provider, AiProvider::Custom);
    }

    #[test]
    fn public_config_masks_api_key_and_preserves_on_empty_input() {
        let mut config = AiConfig {
            provider: AiProvider::Openai,
            api_key: "sk-1234567890abcdef".to_string(),
            base_url: String::new(),
            model: String::new(),
            prompts: AiPrompts::default(),
        };

        let public = config.to_public();
        assert!(public.has_api_key);
        assert_eq!(public.api_key_masked, "sk-1****cdef");
        assert_eq!(public.effective_base_url, "https://api.openai.com/v1");
        assert_eq!(public.effective_model, "gpt-4o-mini");

        let public_json = serde_json::to_string(&public).expect("serialize public config");
        assert!(!public_json.contains("sk-1234567890abcdef"));

        // Empty / None api_key with clear_api_key=false preserves existing key.
        config.apply_input(AiConfigInput {
            provider: AiProvider::Openai,
            api_key: Some("   ".to_string()),
            clear_api_key: false,
            base_url: String::new(),
            model: String::new(),
            prompts: None,
        });
        assert_eq!(config.api_key, "sk-1234567890abcdef");
        assert_eq!(config.provider, AiProvider::Openai);

        // Switching endpoint with no fresh key drops the saved key
        // instead of sending it to the new host.
        config.apply_input(AiConfigInput {
            provider: AiProvider::Gemini,
            api_key: Some(" ".to_string()),
            clear_api_key: false,
            base_url: "https://example.com/v1beta/".to_string(),
            model: "gemini-2.5-pro".to_string(),
            prompts: None,
        });
        assert!(config.api_key.is_empty());
        assert_eq!(config.provider, AiProvider::Gemini);

        // clear_api_key=true clears the key.
        config.apply_input(AiConfigInput {
            provider: AiProvider::Gemini,
            api_key: None,
            clear_api_key: true,
            base_url: String::new(),
            model: String::new(),
            prompts: None,
        });
        assert!(config.api_key.is_empty());
        assert!(!config.to_public().has_api_key);
        assert_eq!(mask_api_key("short"), "****");
    }

    #[test]
    fn two_layer_prompt_appends_non_editable_json_schema() {
        let config = AiConfig {
            prompts: AiPrompts {
                weekly_report: "Custom weekly".to_string(),
                task_breakdown: "Custom breakdown prompt".to_string(),
                notes_to_tasks: "Custom notes prompt".to_string(),
            },
            ..AiConfig::default()
        };

        let (breakdown_sys, _) =
            build_task_breakdown_prompt(&config, "Build feature", None, None, 2, "zh");
        assert!(breakdown_sys.starts_with("Custom breakdown prompt"));
        assert!(breakdown_sys.ends_with(TASK_JSON_SCHEMA_LOCK.trim_end()));
        assert!(breakdown_sys.contains("\"startDate\""));
        assert!(breakdown_sys.contains("\"children\""));

        let (notes_sys, _) = build_notes_to_tasks_prompt(&config, "Buy milk tomorrow", "en");
        assert!(notes_sys.starts_with("Custom notes prompt"));
        assert!(notes_sys.ends_with(TASK_JSON_SCHEMA_LOCK.trim_end()));
    }

    #[test]
    fn json_fence_stripping_and_task_parsing() {
        let fenced = r#"Here is the plan:
```json
[
  {
    "content": "Design API",
    "priority": "high",
    "startDate": "2026-11-26",
    "deadline": "2026-11-28",
    "children": [
      {
        "content": "Define endpoints",
        "priority": "medium",
        "startDate": null,
        "deadline": null,
        "children": []
      }
    ]
  }
]
```
Hope this helps!"#;

        let tasks = parse_generated_tasks(fenced).expect("parse fenced json");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Design API");
        assert_eq!(tasks[0].priority.as_deref(), Some("high"));
        assert_eq!(tasks[0].start_date.as_deref(), Some("2026-11-26"));
        assert_eq!(tasks[0].children.len(), 1);
        assert_eq!(tasks[0].children[0].content, "Define endpoints");

        let wrapped = r#"```
{"tasks": [{"content": "Single task"}]}
```"#;
        let wrapped_tasks = parse_generated_tasks(wrapped).expect("parse wrapped tasks");
        assert_eq!(wrapped_tasks.len(), 1);
        assert_eq!(wrapped_tasks[0].content, "Single task");
    }

    #[test]
    fn unwrap_and_dedup_parent_handles_wrapped_and_duplicate_parent() {
        let make_item = |content: &str, children: Vec<GeneratedTaskItem>| GeneratedTaskItem {
            content: content.to_string(),
            priority: None,
            start_date: None,
            deadline: None,
            children,
        };

        // Case 1: Single wrapper node matching parent (case-insensitive & trimmed) with children -> unwrapped
        let mut wrapped = vec![make_item(
            "  build feature ",
            vec![make_item("Step 1", vec![]), make_item("Step 2", vec![])],
        )];
        unwrap_and_dedup_parent(&mut wrapped, "Build Feature");
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0].content, "Step 1");
        assert_eq!(wrapped[1].content, "Step 2");

        // Case 2: Top-level duplicate leaf matching parent -> removed, other items preserved
        let mut with_dup = vec![
            make_item("Build Feature", vec![]),
            make_item("Step 1", vec![]),
            make_item("  Build Feature ", vec![]),
        ];
        unwrap_and_dedup_parent(&mut with_dup, "Build Feature");
        assert_eq!(with_dup.len(), 1);
        assert_eq!(with_dup[0].content, "Step 1");

        // Case 3: Single node not matching parent -> untouched
        let mut unrelated = vec![make_item("Other task", vec![make_item("Sub", vec![])])];
        unwrap_and_dedup_parent(&mut unrelated, "Build Feature");
        assert_eq!(unrelated.len(), 1);
        assert_eq!(unrelated[0].content, "Other task");
    }

    #[test]
    fn unfenced_object_with_brackets_in_string_field_parses_correctly() {
        let raw = r#"Here are the tasks: {"tasks":[{"content":"Check item [1]","priority":"p1"}]}"#;
        let tasks = parse_generated_tasks(raw).expect("parse unfenced object with [1]");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Check item [1]");
        assert_eq!(tasks[0].priority.as_deref(), Some("p1"));
    }

    #[test]
    fn multiple_fences_and_trailing_annotations_parse_correctly() {
        let multi_fence = r#"Here is the plan:
```json
[{"content": "First block task"}]
```
Notes:
```json
[{"content": "Second block task"}]
```"#;
        let tasks = parse_generated_tasks(multi_fence).expect("parse first fenced block");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "First block task");

        let trailing_footnote = r#"Here are the tasks:
[{"content": "Item with \"quoted [braces]\" and \\ slash", "priority": "high"}] [1]
[1] Reference note."#;
        let footnote_tasks =
            parse_generated_tasks(trailing_footnote).expect("parse json with trailing footnote");
        assert_eq!(footnote_tasks.len(), 1);
        assert_eq!(
            footnote_tasks[0].content,
            r#"Item with "quoted [braces]" and \ slash"#
        );
    }

    #[test]
    fn null_children_and_null_content_are_tolerated() {
        let raw = r#"[
            {"content": "Task A", "priority": null, "startDate": null, "deadline": null, "children": null},
            {"content": null, "children": null}
        ]"#;
        let tasks = parse_generated_tasks(raw).expect("parse tasks with null children");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task A");
        assert!(tasks[0].children.is_empty());
    }

    #[test]
    fn format_api_error_text_handles_html_json_and_redaction() {
        let json_err = format_api_error_text(401, r#"{"error":{"message":"Invalid key sk-secret-123"}}"#, "sk-secret-123");
        assert_eq!(json_err, "AI API error (HTTP 401): Invalid key [REDACTED]");

        let html_body = format!("<html><body>502 Bad Gateway {}</body></html>", "x".repeat(400));
        let html_err = format_api_error_text(502, &html_body, "sk-secret-123");
        assert!(html_err.starts_with("AI API error (HTTP 502): <html><body>502 Bad Gateway "));
        let prefix = "AI API error (HTTP 502): ";
        assert_eq!(html_err[prefix.len()..].chars().count(), 300);

        let empty_err = format_api_error_text(503, "   ", "");
        assert_eq!(empty_err, "AI API error (HTTP 503): <empty response body>");
    }

    #[test]
    fn url_and_model_validation_rejects_unsafe_inputs() {
        let non_https = AiConfig {
            provider: AiProvider::Custom,
            api_key: "sk-secret".to_string(),
            base_url: "http://api.example.com/v1".to_string(),
            ..AiConfig::default()
        };
        assert!(require_api_key_and_base_url(&non_https).is_err());

        let loopback_http = AiConfig {
            provider: AiProvider::Custom,
            api_key: "sk-secret".to_string(),
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            ..AiConfig::default()
        };
        assert!(require_api_key_and_base_url(&loopback_http).is_ok());

        let embedded_creds = AiConfig {
            provider: AiProvider::Custom,
            api_key: "sk-secret".to_string(),
            base_url: "https://user:pass@api.example.com/v1".to_string(),
            ..AiConfig::default()
        };
        assert!(require_api_key_and_base_url(&embedded_creds).is_err());

        assert!(validate_model_name(AiProvider::Openai, "gpt-4o-mini?foo=1").is_err());
        assert!(validate_model_name(AiProvider::Openai, "gpt-4o-mini#frag").is_err());
        assert!(validate_model_name(AiProvider::Openai, "../secret").is_err());
        assert!(validate_model_name(AiProvider::Gemini, "models/gemini-2.5-flash").is_err());
        assert!(validate_model_name(AiProvider::Siliconflow, "Qwen/Qwen2.5-72B-Instruct").is_ok());
    }

    #[test]
    #[ignore]
    fn live_deepseek_smoke() {
        // Web-edition adaptation: this crate has no tauri runtime.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let path = resolve_secrets_path();
            let cfg = load_ai_config(&path).expect("load_ai_config");
            assert!(!cfg.api_key.is_empty(), "No API key configured in {:?}", path);

            let conn = test_connection(&cfg).await.expect("test_connection");
            println!("[1] test_connection OK: {}", conn);

            let models = list_models(&cfg).await.expect("list_models");
            println!("[2] list_models OK ({}): {:?}", models.len(), models);

            let rep = generate_weekly_report(
                &cfg,
                "Week: 2026-W41 (2026-10-05 ~ 2026-10-11)\nCompleted tasks: 3\n- 组管 (2026-10-08)\n- 喷洒枪变速箱问题处理 (2026-10-08)\n- 静电防护报告撰写 (2026-10-08)",
                "zh-CN",
            ).await.expect("generate_weekly_report");
            println!("[3] generate_weekly_report OK ({} chars)", rep.chars().count());

            let n2t = notes_to_tasks(
                &cfg,
                "周五前完成静电防护报告终稿，明天上午联系供应商确认喷洒枪变速箱配件交期。",
                "zh-CN",
            ).await.expect("notes_to_tasks");
            println!("[4] notes_to_tasks OK ({} tasks): {:?}", n2t.len(), n2t.iter().map(|t| &t.content).collect::<Vec<_>>());
            assert!(!n2t.is_empty());

            let bd = breakdown_task(
                &cfg,
                "喷洒枪变速箱问题处理",
                Some("排查异响并给出整改方案"),
                Some("拆分为3个可执行子任务"),
                2,
                3,
                "zh-CN",
            ).await.expect("breakdown_task");
            println!(
                "[5] breakdown_task OK ({} subtasks, dropped {}): {:?}",
                bd.items.len(),
                bd.dropped_count,
                bd.items.iter().map(|t| &t.content).collect::<Vec<_>>()
            );
            assert!(!bd.items.is_empty());
        });
    }

    #[test]
    fn b64_secrets_load_backward_compatible() {
        let dir = std::env::temp_dir().join(format!("module-ai-b64-compat-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let secrets_path = dir.join(AI_SECRETS_FILENAME);
        let secret = "sk-legacy-b64-compat-1234";
        let b64_enc = format!("{FALLBACK_ENC_PREFIX}{}", base64_encode(secret.as_bytes()));
        let json = serde_json::json!({
            "provider": "openai",
            "apiKeyEnc": b64_enc,
            "baseUrl": "",
            "model": ""
        });
        fs::write(&secrets_path, serde_json::to_string(&json).unwrap()).expect("write b64 json");

        let loaded = load_ai_config(&secrets_path).expect("load b64 config");
        assert_eq!(loaded.api_key, secret);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_size_guard_rejects_oversized_input() {
        let ok_res = validate_prompt_size("sys", "user");
        assert!(ok_res.is_ok());

        let oversized = "x".repeat(MAX_AI_PROMPT_CHARS + 1);
        let err = validate_prompt_size("sys", &oversized).unwrap_err();
        assert!(err.starts_with("ERR_INPUT_TOO_LARGE"), "got: {err}");
    }

    #[test]
    fn breakdown_cap_tracks_dropped_count_accurately() {
        let make_item = |name: &str| GeneratedTaskItem {
            content: name.to_string(),
            priority: None,
            start_date: None,
            deadline: None,
            children: Vec::new(),
        };

        let mut exact = vec![make_item("a"), make_item("b"), make_item("c")];
        let before_exact = count_generated_tasks(&exact);
        cap_generated_tasks(&mut exact, 3);
        let dropped_exact = before_exact.saturating_sub(count_generated_tasks(&exact));
        assert_eq!(dropped_exact, 0);

        let mut over = vec![
            make_item("a"),
            make_item("b"),
            make_item("c"),
            make_item("d"),
            make_item("e"),
        ];
        let before_over = count_generated_tasks(&over);
        cap_generated_tasks(&mut over, 3);
        let dropped_over = before_over.saturating_sub(count_generated_tasks(&over));
        assert_eq!(dropped_over, 2);
    }

    #[test]
    fn mask_api_key_masks_short_keys_fully() {
        // dbg11 #5: a 9-char key used to expose 8 of 9 chars.
        assert_eq!(mask_api_key("short"), "****");
        assert_eq!(mask_api_key("123456789"), "****");
        assert_eq!(mask_api_key("123456789012"), "****");
        assert_eq!(mask_api_key("1234567890123"), "1234****0123");
    }

    #[test]
    fn debug_impls_redact_api_keys() {
        // dbg11 #4: a derived Debug would print the key in plain text.
        let mut cfg = AiConfig::default();
        cfg.provider = AiProvider::Custom;
        cfg.api_key = format!("{}-{}", "sk", "secret-123");
        let dbg = format!("{:?}", cfg);
        assert!(!dbg.contains("secret-123"));
        assert!(dbg.contains("[REDACTED]"));
        let input = AiConfigInput {
            provider: AiProvider::Custom,
            api_key: Some(format!("{}-{}", "sk", "secret-456")),
            clear_api_key: false,
            base_url: String::new(),
            model: String::new(),
            prompts: None,
        };
        let dbg_in = format!("{:?}", input);
        assert!(!dbg_in.contains("secret-456"));
        assert!(dbg_in.contains("[REDACTED]"));
    }

    #[test]
    fn base_url_ssrf_guard_blocks_private_destinations() {
        // dbg12 #2: the choke point is require_api_key_and_base_url,
        // shared by call_llm / test_connection / list_models.
        let cfg = |url: &str| AiConfig {
            provider: AiProvider::Custom,
            api_key: String::new(),
            base_url: url.to_string(),
            ..AiConfig::default()
        };
        // Loopback stays open (Ollama).
        assert!(require_api_key_and_base_url(&cfg("http://127.0.0.1:11434/v1")).is_ok());
        assert!(require_api_key_and_base_url(&cfg("http://localhost:11434/v1")).is_ok());
        assert!(require_api_key_and_base_url(&cfg("https://[::1]:8080/v1")).is_ok());
        // Metadata service, RFC1918, 0.0.0.0/8, other 127/8.
        assert!(require_api_key_and_base_url(&cfg("http://169.254.169.254/latest/meta-data/")).is_err());
        assert!(require_api_key_and_base_url(&cfg("https://192.168.1.10:8443/v1")).is_err());
        assert!(require_api_key_and_base_url(&cfg("https://10.0.0.5/v1")).is_err());
        assert!(require_api_key_and_base_url(&cfg("https://172.16.0.9/v1")).is_err());
        assert!(require_api_key_and_base_url(&cfg("http://0.0.0.0:8080/v1")).is_err());
        assert!(require_api_key_and_base_url(&cfg("http://127.0.0.2:8080/v1")).is_err());
        // ag1212: IPv4-mapped/compatible IPv6 forms judge by v4 rules.
        assert!(require_api_key_and_base_url(&cfg("http://[::ffff:169.254.169.254]/latest")).is_err());
        assert!(require_api_key_and_base_url(&cfg("https://[::ffff:10.0.0.1]/v1")).is_err());
        assert!(require_api_key_and_base_url(&cfg("http://[::ffff:127.0.0.2]:8080/v1")).is_err());
        // Unresolvable hosts fail closed. (This sandbox's DNS is a
        // wildcard resolver, so the name uses a 64-char label, over
        // the 63-char DNS limit, which cannot resolve anywhere.)
        let unresolvable = format!("https://{}.example/v1", "a".repeat(64));
        assert!(require_api_key_and_base_url(&cfg(&unresolvable)).is_err());
    }

    #[test]
    fn cap_task_depth_prunes_deeper_levels() {
        // dbg12 #1.
        let make = |name: &str, children: Vec<GeneratedTaskItem>| GeneratedTaskItem {
            content: name.to_string(),
            priority: None,
            start_date: None,
            deadline: None,
            children,
        };
        let mut items = vec![
            make("a", vec![make("a1", vec![make("a1x", vec![])])]),
            make("b", vec![]),
        ];
        assert_eq!(generated_tree_depth(&items), 3);
        cap_task_depth(&mut items, 2);
        assert_eq!(generated_tree_depth(&items), 2);
        assert!(items[0].children[0].children.is_empty());
        cap_task_depth(&mut items, 1);
        assert_eq!(generated_tree_depth(&items), 1);
        assert!(items.iter().all(|i| i.children.is_empty()));
        let mut zero = vec![make("a", vec![make("a1", vec![])])];
        cap_task_depth(&mut zero, 0);
        assert!(zero.is_empty());
    }

    #[test]
    fn cap_generated_tasks_is_breadth_first() {
        // dbg12 #4: limit 3 with a 4-child first item — DFS kept the
        // first item plus 2 of its children and dropped top-level 2, 3.
        let make = |name: &str, children: Vec<GeneratedTaskItem>| GeneratedTaskItem {
            content: name.to_string(),
            priority: None,
            start_date: None,
            deadline: None,
            children,
        };
        let mut items = vec![
            make(
                "1",
                vec![
                    make("1a", vec![]),
                    make("1b", vec![]),
                    make("1c", vec![]),
                    make("1d", vec![]),
                ],
            ),
            make("2", vec![]),
            make("3", vec![]),
        ];
        cap_generated_tasks(&mut items, 3);
        let names: Vec<&str> = items.iter().map(|i| i.content.as_str()).collect();
        assert_eq!(names, vec!["1", "2", "3"]);
        assert!(items[0].children.is_empty());
    }

    #[test]
    fn env_api_key_overrides_disk_and_is_never_persisted() {
        // dbg11 #3, via the _with_env variants (no process-global env
        // mutation, so parallel tests cannot observe it).
        let dir = std::env::temp_dir().join(format!("module-ai-env-{}", Uuid::new_v4()));
        let path = dir.join(AI_SECRETS_FILENAME);
        let disk_key = format!("{}-{}", "sk", "disk");
        let env_key = format!("{}-{}", "sk", "env");
        let mut disk_cfg = AiConfig::default();
        disk_cfg.provider = AiProvider::Custom;
        disk_cfg.api_key = disk_key.clone();
        save_ai_config(&path, &disk_cfg).expect("save disk config");
        // Load with an env key: the env key wins.
        let loaded = load_ai_config_with_env(&path, Some(&env_key)).expect("load with env");
        assert_eq!(loaded.api_key, env_key);
        // Save with an env key: the disk keeps its old blob, the env
        // key is never written.
        let mut env_cfg = loaded.clone();
        env_cfg.model = "env-model".to_string();
        save_ai_config_with_env(&path, &env_cfg, Some(&env_key)).expect("save with env");
        let disk_json = fs::read_to_string(&path).expect("read secrets json");
        assert!(!disk_json.contains(&env_key));
        assert!(disk_json.contains("apiKeyEnc"));
        // Load without env: the stored disk key (and the saved model)
        // are back.
        let reloaded = load_ai_config_with_env(&path, None).expect("reload without env");
        assert_eq!(reloaded.api_key, disk_key);
        assert_eq!(reloaded.model, "env-model");
        // Fresh path with only an env key: nothing key-like persists.
        let fresh = dir.join("fresh-secrets.json");
        let mut fresh_cfg = AiConfig::default();
        fresh_cfg.provider = AiProvider::Custom;
        fresh_cfg.api_key = env_key.clone();
        save_ai_config_with_env(&fresh, &fresh_cfg, Some(&env_key)).expect("save fresh with env");
        let fresh_json = fs::read_to_string(&fresh).expect("read fresh secrets json");
        assert!(!fresh_json.contains(&env_key));
        assert!(!fresh_json.contains("apiKeyEnc"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_saves_leave_a_parseable_config() {
        // dbg11 #1: two writers used to share one tmp file and
        // truncate each other.
        let dir = std::env::temp_dir().join(format!("module-ai-race-{}", Uuid::new_v4()));
        let path = std::sync::Arc::new(dir.join(AI_SECRETS_FILENAME));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = std::sync::Arc::clone(&path);
                std::thread::spawn(move || {
                    let mut cfg = AiConfig::default();
                    cfg.provider = AiProvider::Custom;
                    cfg.model = format!("model-{i}");
                    save_ai_config(&p, &cfg).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let loaded = load_ai_config(&path).expect("load after concurrent saves");
        assert!(loaded.model.starts_with("model-"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_generated_tasks_strips_line_and_block_comments() {
        let raw = r#"```json
{
  // leading line comment
  "tasks": [
    {
      "content": "Task A", // inline comment
      /* block comment
         spanning multiple lines */
      "priority": "p1"
    }
  ]
}
// trailing comment after JSON value
```"#;
        let tasks = parse_generated_tasks(raw).expect("should parse JSON with comments");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task A");
        assert_eq!(tasks[0].priority.as_deref(), Some("p1"));
    }

    #[test]
    fn parse_generated_tasks_preserves_comment_sequences_in_strings() {
        let raw = r#"[
  {
    "content": "Check https://example.com // keep \" /* also keep */",
    "priority": "p0"
  }
] /* trailing block comment */"#;
        let tasks = parse_generated_tasks(raw).expect("should preserve comment-like sequences inside strings");
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].content,
            r#"Check https://example.com // keep " /* also keep */"#
        );

        let stripped = strip_json_comments(raw);
        let parsed: Value = serde_json::from_str(&stripped).expect("stripped JSON with trailing comment should parse");
        assert_eq!(parsed.as_array().unwrap().len(), 1);
    }

    #[test]
    fn extract_json_str_ignores_unmatched_open_brace_in_line_comment() {
        let raw = "Plan:\n[\n  // comment with unmatched {\n  {\"content\": \"Task 1\"}\n]\nTrailing }";
        let extracted = extract_json_str(raw);
        assert!(extracted.starts_with('['));
        assert!(extracted.ends_with(']'));
        let tasks = parse_generated_tasks(raw).expect("should parse despite unmatched '{' in comment");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task 1");
    }

    #[test]
    fn extract_json_str_ignores_quote_in_line_comment() {
        let raw = "[\n  // comment with unmatched \"\n  {\"content\": \"Task 2\"}\n]\nTrailing text";
        let extracted = extract_json_str(raw);
        assert!(extracted.ends_with(']'));
        let tasks = parse_generated_tasks(raw).expect("should parse despite '\"' in comment");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task 2");
    }

    #[test]
    fn extract_json_str_ignores_braces_in_block_comment_near_close() {
        let raw = "[\n  {\"content\": \"Task 3\"} /* } ] still inside comment */\n]\nTrailing }";
        let extracted = extract_json_str(raw);
        assert!(extracted.ends_with(']'));
        let tasks = parse_generated_tasks(raw).expect("should parse despite block comment spanning closing brace region");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task 3");
    }

    #[test]
    fn extract_json_str_preserves_fenced_response() {
        let raw = "Here you go:\n```json\n[{\"content\": \"Task 4\", \"priority\": \"p2\"}]\n```";
        let extracted = extract_json_str(raw);
        assert_eq!(extracted, "[{\"content\": \"Task 4\", \"priority\": \"p2\"}]");
        let tasks = parse_generated_tasks(raw).expect("should parse normal fenced response");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].content, "Task 4");
        assert_eq!(tasks[0].priority.as_deref(), Some("p2"));
    }

}
