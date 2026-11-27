//! 会话存储。
//!
//! 一个会话对应两个文件：
//!
//! - 对话：`messages/<chat>.json`，
//!   结构 `{ "memory": "历史记忆", "memory_snapshot": "长期记忆快照", "messages": [...] }`
//! - 元信息：`messages/meta/<chat>.info.json`，结构
//!   `{ "create_time": 1730000000, "title": "话题标题", "usage": {} }`
//!
//! 压缩前的完整上下文归档到 `messages/archive/<chat>/<时间戳>.json`。
//!
//! `<chat>` 为会话键（`chat_id` 或 `chat_id:thread_id`）。标题 / usage 这类
//! 元数据操作只碰很小的 meta 文件，`/status` 不会解析整份消息历史。
//!
//! 读写约定：
//! - 写路径先读后写，**读失败就报错**——把读失败当成空文档，下一次写入
//!   就会用空内容覆盖掉真实历史；
//! - 只读展示路径（`/status`、system prompt 渲染）可以宽容降级，但要记日志；
//! - 每个会话一把同步锁（消息 + meta 共用），`*_locked` 结尾的函数
//!   表示「调用方已持锁」，不要在别处直接调用。

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use crate::log;
use crate::util::{JsonStore, file_key, key_lock, lock, now};

const MSG_DIR: &str = "../messages";
const META_DIR: &str = "../messages/meta";

/// 每个会话一把同步锁：消息文件与 meta 文件共用，串行化单次读改写。
///
/// 与 [`chat_lock`]（异步，串行化对话任务 / 压缩 / 清空）分工不同：
/// 这里只保护「读 → 改 → 写」这一次操作。
fn chat_file_lock(chat: &str) -> Arc<Mutex<()>> {
    key_lock(&format!("session:{}", file_key(chat)))
}

/// 每个会话一把异步锁：对话任务、上下文压缩、清空/重置互斥。
///
/// 压缩期间到来的新消息会在这里排队，等压缩写完再开始，避免历史被覆盖。
static CHAT_LOCKS: Lazy<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    Lazy::new(|| tokio::sync::Mutex::new(HashMap::new()));

/// 取某个会话的锁（同一个会话返回同一把）。
pub async fn chat_lock(chat: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = CHAT_LOCKS.lock().await;
    locks
        .entry(file_key(chat))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn messages_store(chat: &str) -> JsonStore {
    JsonStore::new(format!("{MSG_DIR}/{}.json", file_key(chat)))
}

fn info_store(chat: &str) -> JsonStore {
    JsonStore::new(format!("{META_DIR}/{}.info.json", file_key(chat)))
}

/// 空状态结构。
fn empty_info() -> Value {
    json!({ "create_time": now(), "title": "", "usage": {}, "extra": false })
}

/// 补全状态字段的默认值。
fn normalize_info(mut info: Value) -> Value {
    if info["create_time"].as_u64().is_none() {
        info["create_time"] = json!(now());
    }
    if !info["title"].is_string() {
        info["title"] = json!("");
    }
    if !info["usage"].is_object() {
        info["usage"] = json!({});
    }
    if info["extra"].as_bool().is_none() {
        info["extra"] = json!(false);
    }
    info
}

// ---- 需要调用方已持锁的底层操作 ----

fn read_info_locked(chat: &str) -> Result<Value> {
    Ok(normalize_info(info_store(chat).read_or(empty_info)?))
}

fn write_info_locked(chat: &str, info: &Value) -> Result<()> {
    info_store(chat).write(info)
}

/// 读取对话文档：`{ "memory": "", "memory_snapshot": "", "messages": [] }`。
fn read_doc_locked(chat: &str) -> Result<Value> {
    let mut doc = messages_store(chat).read_or(|| json!({}))?;
    if !doc["messages"].is_array() {
        doc["messages"] = json!([]);
    }
    if !doc["memory"].is_string() {
        doc["memory"] = json!("");
    }
    if !doc["memory_snapshot"].is_string() {
        doc["memory_snapshot"] = json!("");
    }
    Ok(doc)
}

fn write_doc_locked(chat: &str, doc: &Value) -> Result<()> {
    messages_store(chat).write(doc)
}

/// 读取状态 → 修改 → 原子写回。
fn update_info_locked<F: FnOnce(&mut Value)>(chat: &str, f: F) -> Result<()> {
    let mut info = read_info_locked(chat)?;
    f(&mut info);
    write_info_locked(chat, &info)
}

// ---- 只读接口 ----

/// 读取状态（宽容：读失败记日志并按空状态处理，只用于展示）。
fn info(chat: &str) -> Value {
    match read_info_locked(chat) {
        Ok(info) => info,
        Err(e) => {
            log::error(
                "session",
                format!("{} 读取失败：{e}", info_store(chat).path()),
            );
            normalize_info(empty_info())
        }
    }
}

/// 读取对话文档（宽容：只用于展示与渲染）。
fn chat_doc(chat: &str) -> Value {
    match read_doc_locked(chat) {
        Ok(doc) => doc,
        Err(e) => {
            log::error(
                "session",
                format!("{} 读取失败：{e}", messages_store(chat).path()),
            );
            json!({ "memory": "", "memory_snapshot": "", "messages": [] })
        }
    }
}

/// 读取对话历史（不含 system）。
pub fn load_history(chat: &str) -> Result<Vec<Value>> {
    let doc = read_doc_locked(chat)?;
    Ok(doc["messages"].as_array().cloned().unwrap_or_default())
}

/// 读取长期记忆（存在对话文件里）。
pub fn memory(chat: &str) -> String {
    chat_doc(chat)["memory"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// 长期记忆快照：只在压缩上下文时刷新，避免 system prompt 每轮变化破坏缓存。
pub fn memory_snapshot(chat: &str) -> String {
    chat_doc(chat)["memory_snapshot"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// 对话概览：`(标题, 最近一次请求的总 token)`。
pub fn status(chat: &str) -> (String, u64) {
    let meta = info(chat);
    (
        meta["title"].as_str().unwrap_or_default().to_string(),
        meta["usage"]["total_tokens"].as_u64().unwrap_or(0),
    )
}

/// 本话题单独设置的上下文阈值（0 表示未设置，沿用全局）。
pub fn context_window(chat: &str) -> u64 {
    info(chat)["context_window"].as_u64().unwrap_or(0)
}

/// 当前会话是否启用 `extra.md` 提示词（默认关闭）。
pub fn extra_enabled(chat: &str) -> bool {
    info(chat)["extra"].as_bool().unwrap_or(false)
}

// ---- 写接口 ----

/// 保存对话历史（去掉 system 消息），保留记忆字段。
pub fn save(chat: &str, messages: &[Value]) -> Result<()> {
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    let mut doc = read_doc_locked(chat)?;
    // 按 role 过滤而不是砍首条：调用方万一传入不含 system 的列表，砍首条会丢真实消息
    doc["messages"] = json!(
        messages
            .iter()
            .filter(|message| message["role"].as_str() != Some("system"))
            .cloned()
            .collect::<Vec<_>>()
    );
    // 元信息已迁到 meta 的会话，对话文件只保留记忆与消息
    let doc = if Path::new(info_store(chat).path()).exists() {
        json!({
            "memory": doc["memory"].clone(),
            // 长期记忆快照也要保留，否则保存历史会把它抹掉
            "memory_snapshot": doc["memory_snapshot"].clone(),
            "messages": doc["messages"].clone()
        })
    } else {
        doc
    };
    write_doc_locked(chat, &doc)
}

/// 记录最近一次请求的 usage。
pub fn record_usage(chat: &str, usage: &Value) -> Result<()> {
    if !usage.is_object() {
        return Ok(());
    }
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    update_info_locked(chat, |info| info["usage"] = usage.clone())
}

/// 压缩结果写回：更新记忆并替换消息列表（`messages` 不含 system）。
///
/// 同时清空 `usage`：压缩后上下文已经重建，旧的 token 数不再代表当前大小，
/// 留着会让下一轮再次判定「需要压缩」，从而反复压缩。
pub fn apply_compact(chat: &str, memory: &str, messages: &[Value]) -> Result<()> {
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    let mut doc = read_doc_locked(chat)?;
    // 归档失败就不要覆盖历史：宁可不压缩，也不能让完整上下文凭空消失
    archive(chat, &doc, memory)?;
    doc["memory"] = json!(memory);
    doc["messages"] = json!(messages);
    // 长期记忆只在压缩时并入 system prompt：压缩本来就会重建上下文，
    // 顺带刷新快照不会额外破坏缓存
    doc["memory_snapshot"] = json!(crate::core::memory::render_all(chat));
    write_doc_locked(chat, &doc)?;
    // 消息落盘后再清 usage：反过来的话，消息没写成功就会出现
    // 「history 还是旧的，usage 已清零」，自动压缩从此不再触发
    update_info_locked(chat, |info| info["usage"] = json!({}))
}

/// 压缩前归档完整上下文：`messages/archive/<chat>/<时间戳>.json`。
///
/// 归档内容含压缩前的历史记忆、全部消息、当次摘要与 usage。
fn archive(chat: &str, doc: &Value, summary: &str) -> Result<String> {
    let dir = format!("{MSG_DIR}/archive/{}", file_key(chat));
    fs::create_dir_all(&dir)?;
    let at = now();
    // 加随机后缀：同一秒内两次压缩不会互相覆盖
    let path = format!("{dir}/{at}-{:08x}.json", fastrand::u32(..));
    let meta = info(chat);
    let snapshot = json!({
        "archived_at": at,
        "title": meta["title"].clone(),
        "usage": meta["usage"].clone(),
        "memory": doc["memory"].clone(),
        "summary": summary,
        "messages": doc["messages"].clone(),
    });
    JsonStore::new(path.clone()).write(&snapshot)?;
    prune_archive(&dir, ARCHIVE_KEEP);
    Ok(path)
}

/// 每个会话保留的归档份数：旧的自动删，避免无限增长。
pub const ARCHIVE_KEEP: usize = 20;

/// 只保留最近 `keep` 份归档（文件名以时间戳开头，按名字排序即按时间排序）。
pub fn prune_archive(dir: &str, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for path in &files[..files.len() - keep] {
        let _ = fs::remove_file(path);
    }
}

/// 上下文窗口阈值的上限：再大就等于关掉自动压缩，之后请求必然超窗。
pub const MAX_CONTEXT_WINDOW: u64 = 2_000_000;

/// 设置本话题的上下文阈值；`0` 表示恢复全局默认。
///
/// 回调数据来自客户端，这里必须自己校验上界：
/// 设成天文数字等于永久关掉自动压缩，之后每次请求都会超窗失败。
pub fn set_context_window(chat: &str, value: u64) -> Result<()> {
    if value > MAX_CONTEXT_WINDOW {
        return Err(anyhow!(
            "上下文阈值过大（{value} > {MAX_CONTEXT_WINDOW} tokens）"
        ));
    }
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    update_info_locked(chat, |info| {
        if value == 0 {
            if let Some(map) = info.as_object_mut() {
                map.remove("context_window");
            }
        } else {
            info["context_window"] = json!(value);
        }
    })
}

/// 设置当前会话是否启用 `extra.md` 提示词。
pub fn set_extra(chat: &str, on: bool) -> Result<()> {
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    update_info_locked(chat, |info| info["extra"] = json!(on))
}

/// 记录话题标题（来自 Telegram 的服务消息或建话题的返回值）。
///
/// 比较与写入在同一个临界区里：标题没变时不会重复写文件。
pub fn set_title(chat: &str, name: &str) -> Result<()> {
    let guard = chat_file_lock(chat);
    let _guard = lock(&guard);
    let mut info = read_info_locked(chat)?;
    if info["title"].as_str() == Some(name) {
        return Ok(());
    }
    info["title"] = json!(name);
    write_info_locked(chat, &info)
}

/// 重置对话：清空历史与 usage，重置创建时间；话题标题与话题级阈值保留。
pub fn reset(chat: &str) -> Result<()> {
    {
        let guard = chat_file_lock(chat);
        let _guard = lock(&guard);
        let old = read_info_locked(chat)?;
        let title = old["title"].clone();
        // 话题级设置（上下文阈值）跟着话题保留，不随历史重置
        let context_window = old["context_window"].clone();
        write_doc_locked(chat, &json!({ "memory": "", "messages": [] }))?;
        let mut info = empty_info();
        info["title"] = title;
        if context_window.as_u64().is_some() {
            info["context_window"] = context_window;
        }
        write_info_locked(chat, &info)?;
    }
    // 新对话从空白开始：长期记忆一并清掉，避免旧记忆再次被拼进 system prompt
    forget_memory(chat);
    Ok(())
}

/// 删除当前对话：消息与状态文件移到 `messages/clear/` 下保留。
pub fn clear(chat: &str) -> Result<()> {
    {
        let guard = chat_file_lock(chat);
        let _guard = lock(&guard);
        let dir = format!("{MSG_DIR}/clear");
        fs::create_dir_all(&dir)?;
        let key = file_key(chat);
        for file in [messages_store(chat).path(), info_store(chat).path()] {
            if !Path::new(file).exists() {
                continue;
            }
            let name = Path::new(file)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("{key}.json"));
            let mut dest = format!("{dir}/{name}");
            // 已有同名归档时加时间戳，避免覆盖
            if Path::new(&dest).exists() {
                dest = format!("{dir}/{}.{name}", now());
            }
            fs::rename(file, dest)?;
        }
    }
    // 对话归档后长期记忆也一起清掉，否则下次压缩又把它注入回来
    forget_memory(chat);
    Ok(())
}

/// 清空某个会话的长期记忆（只记日志：清理失败不该让重置/删除失败）。
fn forget_memory(chat: &str) {
    if let Err(e) = crate::core::memory::forget(chat) {
        log::warn(
            "session",
            format!("清空长期记忆失败 {}：{e}", log::chat(chat)),
        );
    }
}
