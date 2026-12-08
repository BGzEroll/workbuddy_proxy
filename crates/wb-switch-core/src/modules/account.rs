//! 扫码账号存储、登录标识与原子更新。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use crate::modules::config::{accounts_file, atomic_write};
use crate::modules::variant::WbVariant;

fn stored_accounts(path: &Path) -> std::io::Result<Vec<Value>> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

pub fn read_accounts(path: &Path) -> std::io::Result<Vec<Value>> {
    match stored_accounts(path) {
        Ok(accounts) => Ok(accounts),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

static ACCOUNT_WRITES: Mutex<()> = Mutex::new(());

/// Reconcile derived state against a saved snapshot while logins and edits are serialized.
pub fn inspect_stored_accounts(
    path: &Path,
    inspect: impl FnOnce(&[Value]),
) -> std::io::Result<Vec<Value>> {
    let _guard = ACCOUNT_WRITES.lock().unwrap();
    let accounts = stored_accounts(path)?;
    inspect(&accounts);
    Ok(accounts)
}

/// Wake background jobs when a login or deletion is saved.
pub static LOGIN_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn find_account_at(path: &Path, id: &str) -> Option<Value> {
    load_accounts_at(path)
        .into_iter()
        .find(|entry| entry["id"].as_str() == Some(id))
}

pub fn with_login_at(path: &Path, snapshot: &Value, apply: impl FnOnce()) {
    let _guard = ACCOUNT_WRITES.lock().unwrap();
    if let Some(current) = snapshot["id"]
        .as_str()
        .and_then(|id| find_account_at(path, id))
    {
        if current["loginId"] == snapshot["loginId"] && variant_of(&current) == variant_of(snapshot)
        {
            apply();
        }
    }
}

pub(super) fn edit_accounts<T>(
    edit: impl FnOnce(&mut Vec<Value>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    edit_accounts_at(&accounts_file(), edit)
}

fn edit_accounts_at<T>(
    path: &Path,
    edit: impl FnOnce(&mut Vec<Value>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let _guard = ACCOUNT_WRITES.lock().unwrap();
    let mut accounts = read_accounts(path)?;
    let result = edit(&mut accounts)?;
    atomic_write(path, &serde_json::to_string_pretty(&accounts)?)?;
    Ok(result)
}

pub fn load_accounts_at(path: &Path) -> Vec<Value> {
    read_accounts(path).unwrap_or_else(|error| {
        eprintln!("账号库读取失败: {error}");
        Vec::new()
    })
}

pub fn account_display_name(acc: &Value) -> String {
    get_str(acc, "nickname")
        .or_else(|| get_str(acc, "email"))
        .or_else(|| get_str(acc, "uid"))
        .unwrap_or_else(|| "WorkBuddy".to_owned())
}

pub fn account_meta(acc: &Value) -> Value {
    json!({
        "id": acc["id"],
        "name": account_display_name(acc),
        "email": acc["email"],
        "note": acc["note"],
        "variant": acc["variant"],
        "enterpriseName": acc["enterpriseName"].as_str(),
        "paused": acc["paused"] == true,
        "expiresAt": acc["expiresAt"],
        "refreshExpiresAt": acc["refreshExpiresAt"],
        "refreshedAt": acc["refreshedAt"],
        "needsReloginReason": acc["needs_relogin_reason"],
    })
}

pub fn get_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn variant_of(acc: &Value) -> WbVariant {
    WbVariant::from_account(acc)
}

/// 企业 ID 字段读取（兼容 camelCase `enterpriseId` 与 snake_case `enterprise_id`）。
///
/// 官方客户端以该字段是否存在分流个人版 / 企业版积分接口（issue #167）；
/// 请求头（[`build_auth_headers`]）与积分查询共用同一字段口径，不要各写一份。
pub fn enterprise_id_of(account: &Value) -> Option<String> {
    get_str(account, "enterpriseId").or_else(|| get_str(account, "enterprise_id"))
}

/// 是否企业版账号：有企业 ID 直接命中；历史备份可能只带
/// `type ∈ {ultimate, exclusive}` 而缺 ID（对齐 WorkDaddy 兜底判定），
/// 这类账号仍需走企业分流，取数前补拉企业 ID。
pub fn is_enterprise_account(account: &Value) -> bool {
    enterprise_id_of(account).is_some()
        || matches!(
            get_str(account, "type").as_deref(),
            Some("ultimate" | "exclusive")
        )
}

fn upsert_login(accounts: &mut Vec<Value>, mut login: Value) -> Value {
    let uid = get_str(&login, "uid");
    let email = get_str(&login, "email");
    let previous = accounts.iter_mut().find(|account| {
        if variant_of(account) != variant_of(&login) {
            return false;
        }
        match &uid {
            Some(uid) => account["uid"].as_str() == Some(uid),
            None => email.as_ref().is_some_and(|email| {
                account["email"]
                    .as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case(email))
            }),
        }
    });
    if let Some(previous) = previous {
        for key in ["id", "note", "paused", "createdAt"] {
            if let Some(value) = previous.get(key) {
                login[key] = value.clone();
            }
        }
        *previous = login.clone();
    } else {
        accounts.push(login.clone());
    }
    login
}

pub fn save_collected_account(mut collected: Value) -> std::io::Result<Value> {
    collected["loginId"] = json!(uuid::Uuid::new_v4().to_string());
    let saved = edit_accounts(|accounts| Ok(upsert_login(accounts, collected)))?;
    LOGIN_CHANGED.notify_one();
    Ok(saved)
}

pub(super) fn save_refresh(
    path: &Path,
    previous: &Value,
    refreshed: &Value,
) -> std::io::Result<Option<Value>> {
    edit_accounts_at(path, |accounts| {
        let Some(current) = accounts.iter_mut().find(|entry| {
            entry.get("id") == previous.get("id") && variant_of(entry) == variant_of(previous)
        }) else {
            return Ok(None);
        };
        if same_credentials(previous, current) {
            let map = current.as_object_mut().unwrap();
            for key in [
                "access_token",
                "refresh_token",
                "expiresAt",
                "refreshExpiresAt",
                "refreshedAt",
                "needs_relogin",
                "needs_relogin_reason",
            ] {
                match refreshed.get(key) {
                    Some(value) => {
                        map.insert(key.into(), value.clone());
                    }
                    None => {
                        map.remove(key);
                    }
                }
            }
        }
        Ok(Some(current.clone()))
    })
}

pub(super) fn same_credentials(previous: &Value, current: &Value) -> bool {
    [
        "access_token",
        "refresh_token",
        "refreshedAt",
        "createdAt",
        "loginId",
    ]
    .iter()
    .all(|key| previous.get(key) == current.get(key))
}

pub fn build_auth_headers(account: &Value) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        format!(
            "Bearer {}",
            get_str(account, "access_token").unwrap_or_default()
        ),
    );
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    if let Some(uid) = get_str(account, "uid") {
        headers.insert("X-User-Id".to_string(), uid);
    }
    if let Some(eid) = enterprise_id_of(account) {
        headers.insert("X-Enterprise-Id".to_string(), eid.clone());
        headers.insert("X-Tenant-Id".to_string(), eid);
    }
    if let Some(domain) = get_str(account, "domain") {
        headers.insert("X-Domain".to_string(), domain);
    }
    headers
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountEdit {
    Note(String),
    Pause(bool),
    Up,
    Down,
    Delete,
}

pub fn edit_at(path: &Path, id: &str, edit: AccountEdit) -> std::io::Result<()> {
    let deleted = matches!(edit, AccountEdit::Delete);
    edit_accounts_at(path, |accounts| {
        let index = accounts
            .iter()
            .position(|account| account["id"].as_str() == Some(id))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "账号不存在"))?;
        match edit {
            AccountEdit::Note(note) => accounts[index]["note"] = json!(note),
            AccountEdit::Pause(paused) => accounts[index]["paused"] = json!(paused),
            AccountEdit::Up if index > 0 => accounts.swap(index, index - 1),
            AccountEdit::Down if index + 1 < accounts.len() => accounts.swap(index, index + 1),
            AccountEdit::Delete => {
                accounts.remove(index);
            }
            AccountEdit::Up | AccountEdit::Down => {}
        }
        Ok(())
    })?;
    if deleted {
        LOGIN_CHANGED.notify_one();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reauthorization_preserves_order_and_edits_per_region() {
        let mut accounts = vec![
            json!({"id":"cn","uid":"same","variant":"cn","note":"keep","paused":true,"loginId":"old"}),
            json!({"id":"ai","uid":"same","variant":"ai","loginId":"other"}),
        ];
        let saved = upsert_login(
            &mut accounts,
            json!({"id":"new","uid":"same","variant":"cn","loginId":"current"}),
        );
        assert_eq!(saved["id"], "cn");
        assert_eq!(saved["note"], "keep");
        assert_eq!(saved["paused"], true);
        assert_eq!(accounts[0]["loginId"], "current");
        assert_eq!(accounts[1]["loginId"], "other");
    }
}
