//! 长期记忆：按会话保存的条目，由 `memory` 工具增删查。
//!
//! 文件名 `messages/memory/<chat>.json`，结构：
//!
//! ```json
//! { "next_id": 3, "items": [{ "id": "m1", "content": "...", "create_time": 1730000000 }] }
//! ```
//!
//! 记忆按会话隔离，重启后仍在。

use std::fs;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

const DIR: &str = "../messages/memory";

/// 串行化记忆文件的读改写，避免并发写入互相覆盖。
static LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

fn file_key(chat: &str) -> String {
    chat.replace(['/', '\\'], "_")
}

fn path(chat: &str) -> String {
    format!("{DIR}/{}.json", file_key(chat))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn empty_doc() -> Value {
    json!({ "next_id": 1, "items": [] })
}

fn load(chat: &str) -> Value {
    let file = path(chat);
    let mut doc = match fs::read_to_string(&file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    {
        Some(doc) if doc.is_object() => doc,
        _ => empty_doc(),
    };
    if !doc["items"].is_array() {
        doc["items"] = json!([]);
    }
    if doc["next_id"].as_u64().is_none() {
        doc["next_id"] = json!(1);
    }
    doc
}

fn store(chat: &str, doc: &Value) -> Result<()> {
    fs::create_dir_all(DIR)?;
    let file = path(chat);
    let tmp = format!("{file}.tmp");
    serde_json::to_writer_pretty(fs::File::create(&tmp)?, doc)?;
    fs::rename(&tmp, file)?;
    Ok(())
}

/// 把 `"all"` / `"m1,m2"` / `"1,2"` 解析成 id 列表。
fn parse_ids(text: &str) -> Vec<String> {
    text.split([',', '，', ' ', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let digit = s.trim_start_matches(['m', 'M', '#']);
            if digit.chars().all(|c| c.is_ascii_digit()) && !digit.is_empty() {
                format!("m{digit}")
            } else {
                s.to_string()
            }
        })
        .collect()
}

/// 添加一条记忆，返回它的 id。
pub fn add(chat: &str, content: &str) -> Result<String> {
    let content = content.trim();
    if content.is_empty() {
        return Err(anyhow!("content 不能为空"));
    }
    let _guard = LOCK.lock().map_err(|_| anyhow!("记忆锁中毒"))?;
    let mut doc = load(chat);
    let seq = doc["next_id"].as_u64().unwrap_or(1);
    let id = format!("m{seq}");
    if let Some(items) = doc["items"].as_array_mut() {
        items.push(json!({ "id": id, "content": content, "create_time": now() }));
    }
    doc["next_id"] = json!(seq + 1);
    store(chat, &doc)?;
    Ok(id)
}

/// 把所有记忆渲染成一段文本，供压缩时写入系统提示快照；无记忆返回空串。
pub fn render_all(chat: &str) -> String {
    let doc = load(chat);
    let items = doc["items"].as_array().cloned().unwrap_or_default();
    let mut out = String::new();
    for item in items {
        let content = item["content"].as_str().unwrap_or_default().trim();
        if content.is_empty() {
            continue;
        }
        let id = item["id"].as_str().unwrap_or_default();
        out.push_str(&format!("- [{id}] {content}\n"));
    }
    out.trim_end().to_string()
}

/// 按 id 取回记忆；`all` 表示全部。
pub fn get(chat: &str, ids: &str) -> Result<String> {
    let doc = load(chat);
    let items = doc["items"].as_array().cloned().unwrap_or_default();
    let wanted: Vec<String> = if ids.trim().eq_ignore_ascii_case("all") {
        items
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_string))
            .collect()
    } else {
        parse_ids(ids)
    };
    if wanted.is_empty() {
        return Err(anyhow!("请指定 ids，多个用逗号分隔，或传 all"));
    }

    let mut out = String::new();
    let mut missing = Vec::new();
    for id in &wanted {
        match items.iter().find(|item| item["id"].as_str() == Some(id)) {
            Some(item) => out.push_str(&format!(
                "[{id}] {}\n",
                item["content"].as_str().unwrap_or_default()
            )),
            None => missing.push(id.clone()),
        }
    }
    if out.is_empty() && !missing.is_empty() {
        return Ok(format!("🧠 没有找到记忆：{}", missing.join("、")));
    }
    let mut text = format!("🧠 记忆 {} 条：\n{out}", wanted.len() - missing.len());
    if !missing.is_empty() {
        text.push_str(&format!("（未找到：{}）", missing.join("、")));
    }
    Ok(text)
}

/// 删除指定 id 的记忆，返回删除结果。
pub fn delete(chat: &str, ids: &str) -> Result<String> {
    let wanted = parse_ids(ids);
    if wanted.is_empty() {
        return Err(anyhow!("请指定要删除的 ids，多个用逗号分隔"));
    }
    let _guard = LOCK.lock().map_err(|_| anyhow!("记忆锁中毒"))?;
    let mut doc = load(chat);
    let mut removed = Vec::new();
    if let Some(items) = doc["items"].as_array_mut() {
        items.retain(|item| {
            let id = item["id"].as_str().unwrap_or_default();
            if wanted.iter().any(|w| w == id) {
                removed.push(id.to_string());
                false
            } else {
                true
            }
        });
    }
    store(chat, &doc)?;
    if removed.is_empty() {
        return Ok(format!("🧠 没有找到记忆：{}", wanted.join("、")));
    }
    Ok(format!(
        "🗑 已删除 {} 条记忆：{}",
        removed.len(),
        removed.join("、")
    ))
}
