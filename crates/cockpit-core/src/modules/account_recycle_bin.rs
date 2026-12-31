//! Recoverable account snapshots for the headless account manager.
use super::{
    account, atomic_write, codex_account, cursor_account, github_copilot_account,
    secure_account_storage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::PathBuf};

#[derive(Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub account_id: String,
    pub email: String,
    pub account_name: Option<String>,
    pub plan_type: Option<String>,
    pub deleted_at: i64,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    summary: Summary,
    encrypted_account: String,
}

fn provider(platform: &str) -> Result<&'static str, String> {
    match platform {
        "codex" => Ok("codex"),
        "cursor" => Ok("cursor"),
        "copilot" => Ok("github_copilot"),
        _ => Err("Unknown platform".into()),
    }
}

fn directory(platform: &str) -> Result<PathBuf, String> {
    Ok(account::get_data_dir()?.join(format!(
        "headless_{}_account_recycle_bin",
        provider(platform)?
    )))
}

fn entry_path(platform: &str, id: &str) -> Result<PathBuf, String> {
    uuid::Uuid::parse_str(id).map_err(|_| "Invalid bin entry ID")?;
    Ok(directory(platform)?.join(format!("{id}.json")))
}

fn read(platform: &str, id: &str) -> Result<Entry, String> {
    let entry: Entry = serde_json::from_str(
        &fs::read_to_string(entry_path(platform, id)?).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if entry.summary.id != id {
        return Err("Bin entry identity mismatch".into());
    }
    Ok(entry)
}

pub fn list(platform: &str) -> Result<Vec<Summary>, String> {
    let entries = match fs::read_dir(directory(platform)?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let mut result = vec![];
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|v| v.to_str())
            .ok_or("Invalid bin entry")?;
        result.push(read(platform, id)?.summary);
    }
    result.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at).then(a.id.cmp(&b.id)));
    Ok(result)
}

fn validate_account_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || id.chars().any(|c| c == '/' || c == '\\' || c.is_control())
    {
        return Err("Invalid account ID".into());
    }
    Ok(())
}

pub fn move_to_bin(platform: &str, id: &str) -> Result<(), String> {
    validate_account_id(id)?;
    let kind = provider(platform)?;
    let path = account::get_data_dir()?
        .join(format!("{kind}_accounts"))
        .join(format!("{id}.json"));
    // Read the entire document so desktop-only fields also survive recovery.
    let value: Value = secure_account_storage::read_account_file(&path)?;
    if value["id"].as_str() != Some(id) {
        return Err("Account identity mismatch".into());
    }
    let entry_id = uuid::Uuid::new_v4().to_string();
    let entry = Entry {
        summary: Summary {
            id: entry_id.clone(),
            account_id: id.into(),
            email: value["email"]
                .as_str()
                .or_else(|| value["github_login"].as_str())
                .unwrap_or(id)
                .into(),
            account_name: value["account_name"].as_str().map(str::to_owned),
            plan_type: value["plan_type"].as_str().map(str::to_owned),
            deleted_at: chrono::Utc::now().timestamp(),
        },
        encrypted_account: secure_account_storage::serialize_account_snapshot(kind, &value)?,
    };
    fs::create_dir_all(directory(platform)?).map_err(|e| e.to_string())?;
    // Publish the recoverable snapshot before touching the live account.
    atomic_write::write_secret_string_atomic(
        &entry_path(platform, &entry_id)?,
        &serde_json::to_string(&entry).map_err(|e| e.to_string())?,
    )?;
    match platform {
        "codex" => codex_account::remove_account(id),
        "cursor" => cursor_account::remove_account(id),
        "copilot" => github_copilot_account::remove_account(id),
        _ => unreachable!(),
    }
}

pub async fn restore(platform: &str, id: &str) -> Result<(), String> {
    let entry = read(platform, id)?;
    let value: Value = secure_account_storage::decode_account_snapshot(&entry.encrypted_account)?;
    if value["id"].as_str() != Some(&entry.summary.account_id) {
        return Err("Bin account identity mismatch".into());
    }
    let account_id = &entry.summary.account_id;
    validate_account_id(account_id)?;
    let kind = provider(platform)?;
    let path = account::get_data_dir()?
        .join(format!("{kind}_accounts"))
        .join(format!("{account_id}.json"));
    let exists = match platform {
        "codex" => codex_account::load_account(account_id).is_some(),
        "cursor" => cursor_account::load_account(account_id).is_some(),
        "copilot" => github_copilot_account::load_account(account_id).is_some(),
        _ => return Err("Unknown platform".into()),
    };
    if exists || path.try_exists().map_err(|e| e.to_string())? {
        return Err("This account already exists; its bin copy was kept".into());
    }
    let content = serde_json::to_string(&value).map_err(|e| e.to_string())?;
    match platform {
        "codex" => {
            let saved: crate::models::codex::CodexAccount =
                serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
            let mut index = codex_account::load_account_index_checked()?;
            codex_account::save_account(&saved)?;
            index.accounts.retain(|a| a.id != saved.id);
            index
                .accounts
                .push(crate::models::codex::CodexAccountSummary {
                    id: saved.id,
                    email: saved.email,
                    plan_type: saved.plan_type,
                    subscription_active_until: value["subscription_active_until"]
                        .as_str()
                        .map(str::to_owned),
                    created_at: saved.created_at,
                    last_used: saved.last_used,
                });
            codex_account::save_account_index(&index)?;
        }
        "cursor" => {
            cursor_account::import_from_json(&content)?;
        }
        "copilot" => {
            github_copilot_account::import_from_json(&content)?;
        }
        _ => unreachable!(),
    }
    // Imports update the shared indexes. Preserve the complete original document too.
    secure_account_storage::write_account_file(&path, kind, &value)?;
    fs::remove_file(entry_path(platform, id)?).map_err(|e| e.to_string())
}
