//! 子代理：独立上下文的持久对话。
//!
//! 每个子代理对应一个文件 `messages/subagent/<uid>.<topicid>.<子代理id>.json`
//! （私聊没有话题时 topicid 记为 `0`）：
//!
//! ```json
//! { "memory": "", "usage": {}, "messages": [] }
//! ```
//!
//! 子代理使用与主代理相同的对话循环，但：不向用户发消息、工具表里没有
//! `subagent`（禁止嵌套）、同一 `id` 串行执行。
//!
//! 与主代理一样，上下文超过 `context_window` 时先把历史压缩进 `memory`：
//! 子代理不会触发 `/compact`，只能靠自动压缩控制体积。

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use once_cell::sync::Lazy;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::agent::{LoopResult, run_loop};
use super::compact;
use super::llm::{ChatRequest, build_base_prompt};
use super::session;
use crate::config::ModelConfig;
use crate::log;
use crate::tool::{ToolContext, registry};
use crate::util::{JsonStore, file_key, now};

const DIR: &str = "../messages/subagent";

/// 拿同一 id 的锁最多等多久：等太久纯属空转，直接告诉主代理没提交。
const LOCK_WAIT_SECS: u64 = 10;

/// 会话键 → 文件名前缀：`123:456` → `123.456`，私聊补 `.0` 作 topicid。
fn chat_prefix(chat: &str) -> String {
    let mut key = chat.replace(':', ".");
    if !key.contains('.') {
        key.push_str(".0");
    }
    key
}

/// 子代理文件路径：`<uid>.<topicid>.<子代理 id>.json`。
///
/// `id` 在这里统一 trim + 转义，保证「读」和「写」永远落在同一个文件上。
fn path(chat: &str, id: &str) -> String {
    format!("{DIR}/{}.{}.json", chat_prefix(chat), file_key(id.trim()))
}

fn store(chat: &str, id: &str) -> JsonStore {
    JsonStore::new(path(chat, id))
}

fn empty_doc() -> Value {
    json!({ "memory": "", "usage": {}, "messages": [] })
}

/// 补全字段默认值。
fn normalize_doc(mut doc: Value) -> Value {
    if !doc["messages"].is_array() {
        doc["messages"] = json!([]);
    }
    if !doc["usage"].is_object() {
        doc["usage"] = json!({});
    }
    if !doc["memory"].is_string() {
        doc["memory"] = json!("");
    }
    doc
}

/// 只读路径（status / list）用：读不出来就按空结构处理，不产生写副作用。
fn read_doc(chat: &str, id: &str) -> Value {
    match store(chat, id).read() {
        Ok(Some(doc)) => normalize_doc(doc),
        Ok(None) => empty_doc(),
        Err(e) => {
            log::warn("subagent", format!("读取子代理文件失败：{e}"));
            empty_doc()
        }
    }
}

/// 写入前读取：IO 错误必须上抛，否则会用空文档覆盖掉真实历史。
fn load_doc(chat: &str, id: &str) -> Result<Value> {
    Ok(normalize_doc(store(chat, id).read_or(empty_doc)?))
}

/// 原子写入子代理文件。
fn store_doc(chat: &str, id: &str, doc: &Value) -> Result<()> {
    store(chat, id).write(doc)
}

fn load_messages(chat: &str, id: &str) -> Vec<Value> {
    read_doc(chat, id)["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// 长期记忆（压缩后的历史摘要）。
fn memory(chat: &str, id: &str) -> String {
    read_doc(chat, id)["memory"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// 最近一次请求的总 token 数。
fn usage_total(chat: &str, id: &str) -> u64 {
    read_doc(chat, id)["usage"]["total_tokens"]
        .as_u64()
        .unwrap_or(0)
}

/// 保存历史（去掉 system 消息），保留记忆与 usage。
fn save_messages(chat: &str, id: &str, messages: &[Value]) -> Result<()> {
    let mut doc = load_doc(chat, id)?;
    // 按 role 过滤而不是砍首条：调用方传入的列表可能不含 system
    doc["messages"] = json!(
        messages
            .iter()
            .filter(|message| message["role"].as_str() != Some("system"))
            .cloned()
            .collect::<Vec<_>>()
    );
    store_doc(chat, id, &doc)
}

fn record_usage(chat: &str, id: &str, usage: &Value) -> Result<()> {
    if !usage.is_object() {
        return Ok(());
    }
    let mut doc = load_doc(chat, id)?;
    doc["usage"] = usage.clone();
    store_doc(chat, id, &doc)
}

/// 压缩前归档完整上下文：`messages/subagent/archive/<chat>/<id>/<时间戳>.json`。
///
/// 与主会话一致：压缩会丢掉旧消息，留一份完整快照便于回溯。
fn archive_context(chat: &str, id: &str, doc: &Value, summary: &str) -> Result<()> {
    let dir = format!("{DIR}/archive/{}", chat_prefix(chat));
    fs::create_dir_all(&dir)?;
    let at = now();
    // 加随机后缀：同一秒内两次压缩不会互相覆盖
    let file = format!(
        "{dir}/{}.{at}-{:08x}.json",
        file_key(id.trim()),
        fastrand::u32(..)
    );
    let snapshot = json!({
        "archived_at": at,
        "memory": doc["memory"].clone(),
        "summary": summary,
        "messages": doc["messages"].clone(),
    });
    JsonStore::new(file).write(&snapshot)?;
    // 每个子代理各自保留最近 ARCHIVE_KEEP 份（按文件名里的时间戳排序）
    session::prune_archive(&dir, session::ARCHIVE_KEEP * 5);
    Ok(())
}

/// 子代理作为压缩目标：主会话与它只差「数据在哪、system 怎么建」。
struct SubTarget<'a> {
    chat: &'a str,
    id: &'a str,
}

impl compact::Target for SubTarget<'_> {
    fn label(&self) -> String {
        format!("{} 子代理 {}", log::chat(self.chat), self.id)
    }

    fn window(&self) -> u64 {
        effective_window(self.chat, self.id)
    }

    fn memory(&self) -> String {
        memory(self.chat, self.id)
    }

    fn messages(&self) -> Result<Vec<Value>> {
        Ok(load_doc(self.chat, self.id)?["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    fn usage_total(&self) -> u64 {
        usage_total(self.chat, self.id)
    }

    fn system(&self) -> Value {
        json!({ "role": "system", "content": system_prompt(self.chat, self.id) })
    }

    fn save_compact(&self, summary: &str, messages: &[Value]) -> Result<()> {
        let mut doc = load_doc(self.chat, self.id)?;
        // 归档失败就不覆盖历史：宁可不压缩，也不能让完整上下文凭空消失
        archive_context(self.chat, self.id, &doc, summary)?;
        doc["memory"] = json!(summary);
        doc["messages"] = json!(messages);
        // 压缩后上下文已重建，旧的 usage 不再代表当前大小，留着会反复触发压缩
        doc["usage"] = json!({});
        store_doc(self.chat, self.id, &doc)
    }

    fn save_trim(&self, messages: &[Value]) -> Result<()> {
        let mut doc = load_doc(self.chat, self.id)?;
        archive_context(self.chat, self.id, &doc, "（压缩失败，硬裁历史）")?;
        doc["messages"] = json!(messages);
        doc["usage"] = json!({});
        store_doc(self.chat, self.id, &doc)
    }
}

/// 手动压缩（`op_subagent compact` 用），返回 `(压缩前条数, 压缩后条数)`。
///
/// 取同一把 id 锁：压缩会整体替换消息列表，和正在跑的轮次并发写会互相覆盖。
pub async fn compact_now(chat: &str, id: &str) -> Result<(usize, usize)> {
    let lock = lock_for(chat, id).await;
    let _guard = lock.lock_owned().await;
    let report = compact::compress(&SubTarget { chat, id }).await?;
    Ok((report.before_messages, report.after_messages))
}

/// 轮间钩子：一个回合里连续跑工具时，用量超阈值就地压缩。
async fn round_compact(
    chat: &str,
    id: &str,
    messages: Vec<Value>,
    usage: Value,
) -> Option<Vec<Value>> {
    compact::between_rounds(&SubTarget { chat, id }, &messages, &usage).await
}

/// 子代理生效的上下文压缩阈值：
/// 自己设置的值 > 本话题阈值 > 配置里的 `subagent_context_window` > 全局 `context_window`。
fn effective_window(chat: &str, id: &str) -> u64 {
    let own = read_doc(chat, id)["context_window"].as_u64().unwrap_or(0);
    if own > 0 {
        return own;
    }
    // 话题级阈值优先于全局配置：本话题已经把窗口调小，子代理也按同一标准压
    let chat_window = session::context_window(chat);
    if chat_window > 0 {
        return chat_window;
    }
    match ModelConfig::load() {
        Ok(cfg) if cfg.subagent_context_window > 0 => cfg.subagent_context_window,
        Ok(cfg) => cfg.context_window,
        // 配置读不出来时按默认值继续：返回 0 会静默关掉自动压缩
        Err(e) => {
            log::error(
                "subagent",
                format!("读取模型配置失败，沿用默认上下文窗口：{e}"),
            );
            crate::config::DEFAULT_CONTEXT_WINDOW
        }
    }
}

/// 设置子代理自己的上下文阈值，`0` 表示恢复默认；返回生效值。
///
/// 同样要持 id 锁：读改写整份文件，不能和运行中的轮次并发。
pub async fn set_context_window(chat: &str, id: &str, value: u64) -> Result<u64> {
    // 上界与主会话一致：设成天文数字等于永久关掉自动压缩，
    // 之后每次请求都会超窗失败
    if value > session::MAX_CONTEXT_WINDOW {
        return Err(anyhow::anyhow!(
            "上下文阈值过大（{value} > {} tokens）",
            session::MAX_CONTEXT_WINDOW
        ));
    }
    let lock = lock_for(chat, id).await;
    let _guard = lock.lock_owned().await;
    let mut doc = load_doc(chat, id)?;
    if value == 0 {
        if let Some(map) = doc.as_object_mut() {
            map.remove("context_window");
        }
    } else {
        doc["context_window"] = json!(value);
    }
    store_doc(chat, id, &doc)?;
    Ok(effective_window(chat, id))
}

/// 新回合开始前检查：上下文超窗就压缩，摘要失败则硬裁。
async fn maybe_compact(chat: &str, id: &str) {
    if let Err(e) = compact::prepare(&SubTarget { chat, id }).await {
        log::error("subagent", format!("子代理 {id} 前置压缩失败：{e}"));
    }
}

/// 最新一条助手消息（供 `op_subagent` 拉取）。
pub fn latest(chat: &str, id: &str) -> Option<String> {
    load_messages(chat, id)
        .iter()
        .rev()
        .filter(|m| m["role"].as_str() == Some("assistant"))
        .find_map(|m| {
            m["content"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
}

/// 正在运行的子代理。
struct Running {
    abort: tokio::task::AbortHandle,
    /// 任务是否还活着：任务 future 被 abort 丢弃时由 `AliveGuard` 置 false
    alive: Arc<AtomicBool>,
}

/// 任务退出（正常结束或被 abort 丢弃）时把存活标志置 false。
struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 清理已结束的运行条目（abort 不会执行任务尾部，只能靠存活标志判断）。
async fn prune_running() {
    RUNNING
        .lock()
        .await
        .retain(|_, running| running.alive.load(Ordering::SeqCst));
}

fn alive(running: &Running) -> bool {
    running.alive.load(Ordering::SeqCst)
}

/// 正在运行的子代理（`chat|id` → 句柄），供 `op_subagent` 结束运行。
static RUNNING: Lazy<Mutex<HashMap<String, Running>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn running_key(chat: &str, id: &str) -> String {
    // 与文件名用同一套规范化：`a/b` 和 `a_b` 落到同一个文件，也必须共用一把锁
    format!("{chat}|{}", file_key(id.trim()))
}

/// 子代理是否正在运行。
pub async fn is_running(chat: &str, id: &str) -> bool {
    let key = running_key(chat, id);
    let mut running = RUNNING.lock().await;
    match running.get(&key) {
        Some(entry) if alive(entry) => true,
        Some(_) => {
            // 已结束但还没清理的条目：顺手删掉，避免 status 永远显示「运行中」
            running.remove(&key);
            false
        }
        None => false,
    }
}

/// `kill` 的结果：区分「本来没在跑」「已退出」「还没退干净」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Killed {
    /// 没有在运行的条目。
    NotRunning,
    /// 已结束并释放锁，可以安全删文件。
    Done,
    /// 已发出中止信号，但等 1 秒后任务仍未退出（可能卡在同步阻塞里）。
    Pending,
}

/// 结束正在运行的子代理并等它真正退出。
pub async fn kill(chat: &str, id: &str) -> Killed {
    let Some(running) = RUNNING.lock().await.remove(&running_key(chat, id)) else {
        return Killed::NotRunning;
    };
    running.abort.abort();
    // abort 只在下一个 await 点生效：等存活标志落下再返回，
    // 否则 clear 删完文件后，旧任务仍可能把它写回来
    for _ in 0..50 {
        if !alive(&running) {
            return Killed::Done;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    log::warn(
        "subagent",
        format!("{} 子代理 {id} 中止后 1s 仍未退出", log::chat(chat)),
    );
    Killed::Pending
}

/// 结束某会话下所有正在运行的子代理（`/clear`、`/new` 前调用），返回已退出的个数。
///
/// 不清的话，话题被清空后它们仍在后台跑工具、写文件，
/// 而且下一轮 `save_messages` 会把刚删掉的子代理文件重新建出来。
pub async fn kill_chat(chat: &str) -> usize {
    let prefix = format!("{chat}|");
    let ids: Vec<String> = RUNNING
        .lock()
        .await
        .keys()
        .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
        .collect();
    let mut killed = 0;
    for id in ids {
        if kill(chat, &id).await == Killed::Done {
            killed += 1;
        }
    }
    killed
}

/// 删除子代理的对话文件，返回文件是否存在过。
///
/// 必须持同一把 id 锁：还有 `run` 卡在锁上等的时候，
/// 它拿到锁就会 `save_messages` 把刚删掉的文件重建回来。
pub async fn remove(chat: &str, id: &str) -> Result<bool> {
    let lock = lock_for(chat, id).await;
    let _guard = lock.lock_owned().await;
    match fs::remove_file(path(chat, id)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 子代理状态：是否在运行、消息数、记忆字数、用量、最后活动时间。
pub async fn status(chat: &str, id: &str) -> String {
    let id = id.trim();
    let running = is_running(chat, id).await;
    let file = path(chat, id);
    let exists = fs::metadata(&file).is_ok();
    if !exists && !running {
        return format!("🤖 子代理 {id}：无记录（未运行，也没有对话文件）");
    }
    let doc = read_doc(chat, id);
    let messages = doc["messages"].as_array().map_or(0, |list| list.len());
    let memory = doc["memory"].as_str().unwrap_or_default().chars().count();
    let usage = doc["usage"]["total_tokens"].as_u64().unwrap_or(0);
    let last = match fs::metadata(&file).and_then(|m| m.modified()) {
        Ok(time) => time
            .duration_since(UNIX_EPOCH)
            .map(|d| ago(now().saturating_sub(d.as_secs())))
            .unwrap_or_else(|_| "未知".to_string()),
        Err(_) => "无文件".to_string(),
    };
    format!(
        "🤖 子代理 {id}\n状态：{}\n消息：{messages} 条\n记忆：{memory} 字\n用量：{usage} tokens\n最后活动：{last}",
        if running {
            "🟢 运行中"
        } else {
            "⚪ 空闲"
        }
    )
}

/// 列出本会话的全部子代理及其状态。
pub async fn list(chat: &str) -> String {
    let prefix = format!("{}.", chat_prefix(chat));
    let Ok(dir) = fs::read_dir(DIR) else {
        return "📋 本会话还没有子代理".to_string();
    };

    prune_running().await;
    let running: Vec<String> = RUNNING.lock().await.keys().cloned().collect();
    let mut rows: Vec<(String, bool, usize, u64, String)> = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id) = name
            .strip_prefix(&prefix)
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        let id = id.to_string();
        let is_running = running.contains(&running_key(chat, &id));
        let doc = read_doc(chat, &id);
        let messages = doc["messages"].as_array().map_or(0, |l| l.len());
        let usage = doc["usage"]["total_tokens"].as_u64().unwrap_or(0);
        let last = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| ago(now().saturating_sub(d.as_secs())))
            .unwrap_or_else(|| "未知".to_string());
        rows.push((id, is_running, messages, usage, last));
    }
    if rows.is_empty() {
        return "📋 本会话还没有子代理".to_string();
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = format!("📋 本会话子代理（{} 个）", rows.len());
    for (id, running, messages, usage, last) in rows {
        out.push_str(&format!(
            "\n\n{}{id}\n  消息 {messages} 条 · 用量 {usage} tokens · 最后活动 {last}",
            if running { "🟢 " } else { "⚪ " }
        ));
    }
    out
}

/// 把「距今秒数」格式化成可读文本。
fn ago(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} 秒前"),
        60..=3599 => format!("{} 分钟前", secs / 60),
        3600..=86399 => format!("{} 小时前", secs / 3600),
        _ => format!("{} 天前", secs / 86400),
    }
}

/// 每个子代理一把锁，保证同一 `id` 串行执行。
static LOCKS: Lazy<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

async fn lock_for(chat: &str, id: &str) -> Arc<Mutex<()>> {
    let key = running_key(chat, id);
    let mut locks = LOCKS.lock().await;
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 子代理的 system 提示：人设 + 子代理守则 + 历史记忆。
fn system_prompt(chat: &str, id: &str) -> String {
    let mut prompt = format!(
        "{}\n\n## 子代理\n你是子代理 {id}，独立完成交给你的任务。\n\
         - 你看不到主对话，信息不足时按最合理的假设处理，不要反问。\n\
         - 只输出结论与必要证据，不寒暄。",
        build_base_prompt(session::extra_enabled(chat))
    );
    let memory = memory(chat, id);
    if !memory.trim().is_empty() {
        prompt.push_str("\n\n## 历史记忆\n");
        prompt.push_str(memory.trim());
    }
    prompt
}

/// 执行一次子代理调用，返回给主代理的文本。
///
/// 把 `content` 作为用户消息追加，跑完整对话循环后返回本轮结论；
/// 只读最新消息走 `op_subagent get_msg`，不经过这里。
pub async fn run(ctx: &ToolContext, id: &str, content: &str, wait: bool) -> String {
    let id = id.trim();
    if id.is_empty() {
        return "❌ id 不能为空".to_string();
    }

    let chat = ctx.chat_id.as_str();
    // 顺手清掉上一轮 abort/结束留下的运行条目
    prune_running().await;

    let content = content.trim();
    if content.is_empty() {
        return "❌ content 不能为空".to_string();
    }

    let token = ctx.cancel_token().await;

    // 等锁：同一 id 可能正在后台跑。等结果时最多等 WAIT_TIMEOUT_SECS；
    // 不等结果时拿不到锁就直接返回，不排队。
    let lock = lock_for(chat, id).await;
    let guard = if wait {
        tokio::select! {
            guard = lock.lock_owned() => guard,
            _ = tokio::time::sleep(Duration::from_secs(LOCK_WAIT_SECS)) => {
                // 没有排队机制：明确告诉主代理本次消息没有提交，别让它以为已经投递
                return format!(
                    "⏱ 子代理 {id} 正在运行，等了 {LOCK_WAIT_SECS}s 仍没空出，本次消息未提交。稍后重试，或改用 wait=false"
                );
            }
            _ = token.cancelled() => {
                return format!("🛑 子代理 {id} 正在运行，本次消息未提交（已停止等待）");
            }
        }
    } else {
        match lock.try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => return hint("🔀", id, "已在后台运行（未等待）"),
        }
    };

    maybe_compact(chat, id).await;

    let history = load_messages(chat, id);
    let mut messages = vec![json!({ "role": "system", "content": system_prompt(chat, id) })];
    messages.extend(history);
    messages.push(json!({ "role": "user", "content": content }));

    let window = effective_window(chat, id);
    let mut request = match ChatRequest::from_messages(messages, window) {
        Ok(request) => request,
        Err(e) => return format!("❌ 子代理启动失败: {e}"),
    };
    request.set_tools(registry().definitions(false));

    let sub_ctx = ctx.subagent();
    let (usage_chat, usage_id) = (chat.to_string(), id.to_string());
    let on_save = {
        let (save_chat, save_id) = (chat.to_string(), id.to_string());
        move |messages: &[Value]| save_messages(&save_chat, &save_id, messages)
    };

    // 子代理跑在独立任务里：前台一直等到出结果；`wait=false` 立即返回，
    // `/stop` 打断前台等待但不中断任务，让它继续在后台跑（结果随时可用 `get_msg` 取回）。
    let key = running_key(chat, id);
    let alive = Arc::new(AtomicBool::new(true));
    let task_alive = alive.clone();
    let hook_chat = chat.to_string();
    let hook_id = id.to_string();
    let mut handle = Box::pin(tokio::spawn(async move {
        // 任务 future 被 abort 丢弃时，这个守卫会把存活标志置 false，
        // kill 据此等待任务真正退出
        let _alive = AliveGuard(task_alive);
        let _guard = guard;
        // 轮间钩子：让长任务在一个回合内也能按需压缩
        let hook = move |messages: Vec<Value>, usage: Value| {
            let chat = hook_chat.clone();
            let id = hook_id.clone();
            Box::pin(async move { round_compact(&chat, &id, messages, usage).await })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + 'static>,
                >
        };
        let result = run_loop(&sub_ctx, request, None, &on_save, Some(&hook)).await;
        // 压缩过的这一段 usage 是压缩前的大小，写回去会让下次调用白压一遍
        if let Ok(LoopResult {
            usage, compacted, ..
        }) = &result
            && !*compacted
        {
            let _ = record_usage(&usage_chat, &usage_id, usage);
        }
        result
    }));
    // 登记到运行表，`op_subagent kill` 可随时结束它
    RUNNING.lock().await.insert(
        key.clone(),
        Running {
            abort: handle.abort_handle(),
            alive,
        },
    );
    // 任务可能在登记前就已结束（配置/网络错误）：清掉幽灵条目，
    // 否则 status 永远显示「运行中」、compact 永久被拒
    if handle.is_finished() {
        RUNNING.lock().await.remove(&key);
    }

    // 不等结果：任务已在后台跑起来，立刻返回
    if !wait {
        drop(handle);
        log::info(
            "subagent",
            format!("{} 子代理 {id} 转后台运行（未等待结果）", log::chat(chat)),
        );
        return hint("🔀", id, "已在后台运行");
    }

    let joined = tokio::select! {
        joined = &mut handle => Some(joined),
        _ = token.cancelled() => None,
    };

    if let Some(joined) = joined {
        return match joined {
            Ok(Ok(LoopResult { content, .. })) => {
                if content.is_empty() {
                    "子代理没有返回内容".to_string()
                } else {
                    content
                }
            }
            Ok(Err(e)) => format!("❌ 子代理执行失败: {e}"),
            Err(e) => format!("❌ 子代理任务异常: {e}"),
        };
    }

    // 转后台：drop JoinHandle 只是脱离，不会中止任务
    drop(handle);
    log::info(
        "subagent",
        format!(
            "{} 子代理 {id} 被 /stop 中止前台等待，转入后台继续运行",
            log::chat(chat)
        ),
    );
    hint("🛑", id, "已停止等待，转后台继续运行")
}

/// 没在前台拿到结果时的统一提示。
fn hint(icon: &str, id: &str, what: &str) -> String {
    format!(
        "{icon} 子代理 {id} {what}；用 op_subagent get_msg 取回，继续它就再用相同 id 调 subagent"
    )
}
