//! 长期记忆：按会话保存的条目，由 `memory` 工具增删查。
//!
//! 文件名 `messages/memory/<chat>.json`，结构：
//!
//! ```json
//! { "next_id": 3, "items": [{ "id": "m1", "content": "...", "create_time": 1730000000 }] }
//! ```
//!
//! 记忆按会话隔离，重启后仍在。每个会话一把独立的锁：
//! 不同会话的记忆操作互不阻塞。

use std::sync::Arc;
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::util::{JsonStore, file_key, key_lock, lock, now};

const DIR: &str = "../messages/memory";

/// 单个会话的记忆条数上限：记忆会整段拼进 system prompt，必须有界。
const MAX_ITEMS: usize = 200;

/// 单条记忆的字符上限。
const MAX_ITEM_CHARS: usize = 2_000;

/// 渲染进 system prompt 的总字符上限：记忆再多个也不能把上下文顶爆。
const MAX_RENDER_CHARS: usize = 20_000;

fn store(chat: &str) -> JsonStore {
    JsonStore::new(format!("{DIR}/{}.json", file_key(chat)))
}

/// 每个会话一把锁：串行化记忆文件的读改写。
///
/// key 带 `memory:` 前缀，与会话锁分开——压缩时会话锁里会调用
/// [`render_all`]，两者共用一把锁会自锁。
fn chat_lock(chat: &str) -> Arc<Mutex<()>> {
    key_lock(&format!("memory:{}", file_key(chat)))
}

fn empty_doc() -> Value {
    json!({ "next_id": 1, "items": [] })
}

/// 读取记忆文件。
///
/// 读失败要往上抛：把它当成空文档，下一次 `add`/`delete` 就会用空文档覆盖原文件，
/// 整份长期记忆会悄悄消失。
fn load(chat: &str) -> Result<Value> {
    let mut doc = store(chat).read_or(empty_doc)?;
    if !doc["items"].is_array() {
        doc["items"] = json!([]);
    }
    if doc["next_id"].as_u64().is_none() {
        doc["next_id"] = json!(1);
    }
    Ok(doc)
}

/// 删除某个会话的全部长期记忆（`/clear`、`/new` 时调用）。
pub fn forget(chat: &str) -> Result<()> {
    let guard = chat_lock(chat);
    let _guard = lock(&guard);
    match std::fs::remove_file(store(chat).path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!("删除记忆失败：{e}")),
    }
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
    if content.chars().count() > MAX_ITEM_CHARS {
        return Err(anyhow!(
            "单条记忆过长（{} 字符 > {MAX_ITEM_CHARS}）",
            content.chars().count()
        ));
    }
    let guard = chat_lock(chat);
    let _guard = lock(&guard);
    let mut doc = load(chat)?;
    if doc["items"]
        .as_array()
        .is_some_and(|items| items.len() >= MAX_ITEMS)
    {
        return Err(anyhow!("记忆已满（{MAX_ITEMS} 条），请先删除一些"));
    }
    // next_id 可能与实际条目不一致（文件被外部改过）：取两者较大值，避免 id 重复
    let max_existing = doc["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str())
                .filter_map(|id| id.trim_start_matches('m').parse::<u64>().ok())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let seq = doc["next_id"].as_u64().unwrap_or(1).max(max_existing + 1);
    let id = format!("m{seq}");
    if let Some(items) = doc["items"].as_array_mut() {
        items.push(json!({ "id": id, "content": content, "create_time": now() }));
    }
    doc["next_id"] = json!(seq + 1);
    store(chat).write(&doc)?;
    Ok(id)
}

/// 把所有记忆渲染成一段文本，供压缩时写入系统提示快照；无记忆返回空串。
pub fn render_all(chat: &str) -> String {
    // 读不出来就当没有记忆：这是只读渲染，不能因为一个坏文件挡住整个对话
    let Ok(doc) = load(chat) else {
        return String::new();
    };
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
    // 记忆会整段拼进系统提示，必须有界：超出只留前面的条目
    if out.chars().count() > MAX_RENDER_CHARS {
        out = crate::util::truncate_tail(&out, MAX_RENDER_CHARS);
    }
    out.trim_end().to_string()
}

/// 按 id 取回记忆；`all` 表示全部。
pub fn get(chat: &str, ids: &str) -> Result<String> {
    let doc = load(chat)?;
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
        // 传了 all 但一条记忆都没有：这是空结果，不是参数错误
        if ids.trim().eq_ignore_ascii_case("all") {
            return Ok("（还没有任何长期记忆）".to_string());
        }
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
    let guard = chat_lock(chat);
    let _guard = lock(&guard);
    let mut doc = load(chat)?;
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
    if removed.is_empty() {
        // 什么都没删：不必写回文件（否则会给没用过记忆的会话凭空建一个文件）
        return Ok(format!("🧠 没有找到记忆：{}", wanted.join("、")));
    }
    store(chat).write(&doc)?;
    Ok(format!(
        "🗑 已删除 {} 条记忆：{}",
        removed.len(),
        removed.join("、")
    ))
}
