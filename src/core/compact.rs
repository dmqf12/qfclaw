//! 上下文压缩。
//!
//! 触发后向模型发一条「只做总结」的请求（不带业务提示词、不带工具），
//! 把结果写进历史记忆，消息列表替换成最近的一小段。
//!
//! 主会话与子代理的存储位置、system prompt 不同，其余流程完全一样，
//! 差别收在 [`Target`] 里，流程只在这里写一份：
//!
//! - [`prepare`]：新消息 / 新回合开始前，超窗就压缩，摘要失败则硬裁；
//! - [`between_rounds`]：一次任务里连跑很多轮工具时就地压缩；
//! - [`compact`] / [`compress`]：无条件压缩（`/compact`、`op_subagent compact`）。

use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::llm::{ChatRequest, max_tokens_for};
use super::session;
use crate::config::{DEFAULT_CONTEXT_WINDOW, ModelConfig};
use crate::log;

/// 摘要请求的输入字符上限（绝对上限，实际按窗口再收窄）。
const MAX_SUMMARY_INPUT_CHARS: usize = 300_000;

/// 压缩后在保留区前插入的提示：让消息序列以 user 开头，
/// 同时提醒模型更早的进展已经写进 system prompt 里的历史记忆。
pub const KEEP_NOTICE: &str =
    "（更早的对话已压缩进历史记忆，沿用已有进度继续，不要重复已完成的操作）";

/// 压缩摘要（历史记忆）的最大字符数：超出后截断，避免 system prompt 越滚越大。
const MEMORY_MAX_CHARS: usize = 8_000;

/// 可丢掉的旧内容占比低于该值时跳过轮间压缩：
/// 省下的空间还不如一次摘要请求的代价，等历史再长一点更划算。
const MIN_DISCARD_PERCENT: u64 = 25;

/// 硬裁时单条消息至少要留这么多字符，否则干脆整条丢掉。
const MIN_TRIM_CHARS: usize = 500;

/// 压缩提示词。
const SUMMARY_PROMPT: &str = "\
你是对话压缩器。把下面的「历史记忆」和「近期对话」合并成一段详细摘要，作为后续对话的长期记忆。

要求：
- 保留：用户的目标与约束、已确认的事实、进行中的任务与进度、关键文件路径、重要结论与待办事项
- 去掉：寒暄、重复内容、已被推翻的方案
- 用「用户」和「助手」指代双方，按时间顺序叙述
- 只输出摘要正文，不要任何前缀、标题或解释";

/// 一次压缩的结果。
pub struct Report {
    /// 压缩前的消息条数。
    pub before_messages: usize,
    /// 压缩前最近一次请求的 token 数。
    pub before_tokens: u64,
    /// 压缩后保留的消息条数。
    pub after_messages: usize,
    /// 记忆字符数。
    pub memory_chars: usize,
}

/// 会话生效的上下文阈值：本话题单独设置优先，其次全局配置。
pub fn effective_context_window(chat: &str) -> u64 {
    let own = session::context_window(chat);
    if own > 0 {
        return own;
    }
    match ModelConfig::load() {
        Ok(cfg) => cfg.context_window,
        // 配置读不出来时按默认值继续：返回 0 会静默关掉自动压缩，
        // 之后每条消息都超窗失败，比多花一次压缩请求糟得多
        Err(e) => {
            log::error(
                "compact",
                format!("读取模型配置失败，沿用默认上下文窗口：{e}"),
            );
            DEFAULT_CONTEXT_WINDOW
        }
    }
}

/// 字符数与 token 的换算系数。
///
/// 中文约 1~1.5 字符 = 1 token，英文约 4 字符 = 1 token；
/// 取 2 是对中文偏保守的折中，宁可早一点压缩，也别让请求超窗。
const CHARS_PER_TOKEN: u64 = 2;

/// 留给上下文的空间（扣掉输出预算）：输入 + `max_tokens` 不能超过窗口。
fn input_budget_tokens(context_window: u64) -> u64 {
    context_window.saturating_sub(max_tokens_for(context_window) as u64)
}

/// 按消息体积估算是否已经接近窗口上限。
///
/// provider 不返回 usage 时唯一可用的信号，所以宁肯宽松一点：
/// 填到可用空间的 90% 就该压了。
pub fn too_big(messages: &[Value], context_window: u64) -> bool {
    if context_window == 0 {
        return false;
    }
    chars_of(messages) / CHARS_PER_TOKEN as usize
        > (input_budget_tokens(context_window) * 9 / 10) as usize
}

/// 摘要请求能塞多少输入字符。
///
/// 输入 + `max_tokens` 不能超过窗口，否则摘要请求自己就超窗被拒，
/// 压缩永远失败（历史超窗 → 压缩失败 → 对话也失败），所以按窗口动态收窄。
pub fn summary_input_chars(context_window: u64) -> usize {
    if context_window == 0 {
        return MAX_SUMMARY_INPUT_CHARS;
    }
    let budget = (input_budget_tokens(context_window) * CHARS_PER_TOKEN * 9 / 10) as usize;
    // 再受单次摘要请求的绝对上限约束（记忆长度在 summarize 里另行扣掉）
    MAX_SUMMARY_INPUT_CHARS.min(budget)
}

/// 硬裁时保留的字符预算：可用空间再留 20% 给系统提示等固定开销。
pub fn trim_budget_chars(context_window: u64) -> usize {
    if context_window == 0 {
        return MAX_SUMMARY_INPUT_CHARS;
    }
    (input_budget_tokens(context_window) * CHARS_PER_TOKEN * 8 / 10) as usize
}

// ---- 压缩目标 ----

/// 压缩目标：主会话或子代理。
///
/// 只描述「数据在哪、怎么落盘、system 怎么建」，压缩流程完全共用。
pub trait Target: Sync {
    /// 日志里的标识：`#12345` / `#12345|7`。
    fn label(&self) -> String;
    /// 生效的上下文窗口（0 表示不限）。
    fn window(&self) -> u64;
    /// 历史记忆（上次压缩的摘要）。
    fn memory(&self) -> String;
    /// 消息历史（不含 system）。
    fn messages(&self) -> Result<Vec<Value>>;
    /// 最近一次请求的总 token 数（0 表示未知）。
    fn usage_total(&self) -> u64;
    /// 按最新记忆重建的 system 消息。
    fn system(&self) -> Value;
    /// 摘要压缩落盘：记忆替换为 `summary`、消息替换为 `messages`、清空 usage。
    ///
    /// 实现必须先归档再覆盖：归档失败就不能动历史。
    fn save_compact(&self, summary: &str, messages: &[Value]) -> Result<()>;
    /// 硬裁落盘：只替换消息（记忆保持不变）、清空 usage，同样先归档。
    fn save_trim(&self, messages: &[Value]) -> Result<()>;

    /// 硬裁到窗口预算内，返回保留条数。摘要失败时的兜底，逻辑对所有目标通用。
    fn hard_trim(&self, window: u64) -> Result<usize> {
        let messages = self.messages()?;
        if messages.is_empty() {
            return Ok(0);
        }
        let keep = trim_for_budget(&messages, trim_budget_chars(window));
        self.save_trim(&keep)?;
        Ok(keep.len())
    }
}

/// 主会话作为压缩目标。
pub struct ChatTarget<'a> {
    pub chat: &'a str,
}

impl Target for ChatTarget<'_> {
    fn label(&self) -> String {
        log::chat(self.chat)
    }

    fn window(&self) -> u64 {
        effective_context_window(self.chat)
    }

    fn memory(&self) -> String {
        session::memory(self.chat)
    }

    fn messages(&self) -> Result<Vec<Value>> {
        session::load_history(self.chat)
    }

    fn usage_total(&self) -> u64 {
        session::status(self.chat).1
    }

    fn system(&self) -> Value {
        json!({
            "role": "system",
            "content": crate::core::llm::build_system_prompt(self.chat),
        })
    }

    fn save_compact(&self, summary: &str, messages: &[Value]) -> Result<()> {
        session::apply_compact(self.chat, summary, messages)
    }

    fn save_trim(&self, messages: &[Value]) -> Result<()> {
        // 硬裁不动记忆：只把消息换成裁剪后的版本
        session::apply_compact(self.chat, &self.memory(), messages)
    }
}

/// 前置压缩的结果。
pub enum Prepared {
    /// 没到阈值，什么都没动。
    Noop,
    /// 压缩成功。
    Compacted(Report),
    /// 摘要失败，已硬裁掉较早的历史。
    Trimmed { error: String, kept: usize },
    /// 摘要与硬裁都失败：历史原样保留，后续请求很可能仍然超窗。
    Failed { error: String },
}

/// 新消息 / 新回合开始前检查：上下文超窗就压缩，摘要失败则硬裁。
///
/// 调用方已持有会话锁（或本来就独占该会话）。
pub async fn prepare(target: &dyn Target) -> Result<Prepared> {
    let window = target.window();
    if window == 0 {
        return Ok(Prepared::Noop);
    }
    let messages = target.messages()?;
    let used = target.usage_total();
    // usage 可信时按 usage 判断；provider 不返回 usage 时只能看体积
    let over_usage = used > 0 && used > window;
    if !over_usage && !too_big(&messages, window) {
        return Ok(Prepared::Noop);
    }

    log::info(
        "compact",
        format!("{} 用量 {used} 超过阈值 {window}，自动压缩", target.label()),
    );
    match compress(target).await {
        Ok(report) => Ok(Prepared::Compacted(report)),
        Err(error) => {
            log::warn(
                "compact",
                format!("{} 自动压缩失败：{error}", target.label()),
            );
            // 兜底：历史已超窗，不裁这一轮就发不出去
            match target.hard_trim(window) {
                Ok(kept) => {
                    log::warn(
                        "compact",
                        format!("{} 硬裁后保留 {kept} 条，继续对话", target.label()),
                    );
                    Ok(Prepared::Trimmed {
                        error: error.to_string(),
                        kept,
                    })
                }
                Err(e) => {
                    log::error("compact", format!("{} 硬裁历史也失败：{e}", target.label()));
                    Ok(Prepared::Failed {
                        error: format!("{error}；硬裁也失败：{e}"),
                    })
                }
            }
        }
    }
}

/// 轮间压缩：一次任务里连跑很多轮工具时，用量超阈值就地压缩。
///
/// `messages` 是当前完整上下文（首条为 system），`usage` 是最近一次请求的用量。
/// 返回 `Some` 表示上下文已被替换，调用方要用返回值继续后面的轮次。
pub async fn between_rounds(
    target: &dyn Target,
    messages: &[Value],
    usage: &Value,
) -> Option<Vec<Value>> {
    let window = target.window();
    if window == 0 {
        return None;
    }
    let used = usage["total_tokens"].as_u64().unwrap_or(0);
    // usage 超限就压；provider 不返回 usage（0）时只能看体积，这种情况也要压
    let over_usage = used > 0 && used > window;
    if !over_usage && !too_big(messages, window) {
        return None;
    }

    let history = history_of(messages);
    // 保住最近一轮工具调用与结果：模型要能看到刚执行过什么，不重复干活
    let keep = keep_recent_turns(&history, 1);
    if keep.is_empty() || keep.len() >= history.len() {
        // 还没有可丢掉的旧工具轮，等下一轮再说
        return None;
    }
    // 能丢掉的旧内容太少时不值得花一次摘要请求
    let keep_chars = chars_of(&keep);
    let total_chars = chars_of(&history);
    if total_chars > 0 && keep_chars * 100 >= total_chars * (100 - MIN_DISCARD_PERCENT as usize) {
        return None;
    }

    let summary = match summarize(&target.memory(), &history, window).await {
        Ok(summary) => summary,
        Err(e) => {
            log::warn("compact", format!("{} 轮间压缩失败：{e}", target.label()));
            return hard_trim_and_rebuild(target, window);
        }
    };

    let saved = with_keep_notice(keep);
    // 先把新摘要落盘，再用它重建 system：
    // 反过来的话本轮剩下的轮次仍在用旧记忆（被压缩掉的进度就真丢了）
    if let Err(e) = target.save_compact(&summary, &saved) {
        log::warn(
            "compact",
            format!("{} 轮间压缩写回失败：{e}", target.label()),
        );
        return None;
    }
    log::info(
        "compact",
        format!(
            "{} 轮间压缩：{} 条 → {} 条（用量 {used} / 阈值 {window}）",
            target.label(),
            history.len(),
            saved.len()
        ),
    );
    Some(rebuild_context(target, &saved))
}

/// 硬裁后用新历史重建上下文（轮间压缩的兜底）。
fn hard_trim_and_rebuild(target: &dyn Target, window: u64) -> Option<Vec<Value>> {
    match target.hard_trim(window) {
        Ok(kept) => {
            log::warn(
                "compact",
                format!("{} 硬裁后保留 {kept} 条，继续本轮对话", target.label()),
            );
            Some(rebuild_context(target, &target.messages().ok()?))
        }
        Err(e) => {
            log::error("compact", format!("{} 硬裁历史也失败：{e}", target.label()));
            None
        }
    }
}

/// 用 system + 新消息重建上下文。
fn rebuild_context(target: &dyn Target, messages: &[Value]) -> Vec<Value> {
    let mut next = vec![target.system()];
    next.extend_from_slice(messages);
    next
}

/// 压缩指定会话（`/compact`），与对话任务互斥。
pub async fn compact(chat: &str) -> Result<Report> {
    // 与对话任务互斥：压缩期间不让新任务写历史
    let lock = session::chat_lock(chat).await;
    let _guard = lock.lock_owned().await;
    compress(&ChatTarget { chat }).await
}

/// 无条件压缩一次：摘要写入记忆，消息保留最近一段。调用方需已持会话锁。
pub async fn compress(target: &dyn Target) -> Result<Report> {
    let memory = target.memory();
    let messages = target.messages()?;
    let before_tokens = target.usage_total();
    let window = target.window();
    let key = target.label();
    log::info(
        "compact",
        format!(
            "{key} 开始压缩 {}条 记忆{}字 用量{before_tokens}",
            messages.len(),
            memory.chars().count()
        ),
    );

    let started = Instant::now();
    let summary = summarize(&memory, &messages, window).await?;
    // 保留策略与轮间压缩一致：最近一轮工具调用，没有工具轮时留最后一条用户消息
    let keep = keep_for_compact(&messages);
    let saved = with_keep_notice(keep);
    target.save_compact(&summary, &saved)?;

    log::info(
        "compact",
        format!(
            "{key} 压缩完成 {}条→{}条 记忆{}字 {:.1}s",
            messages.len(),
            saved.len(),
            summary.chars().count(),
            started.elapsed().as_secs_f64()
        ),
    );

    Ok(Report {
        before_messages: messages.len(),
        before_tokens,
        after_messages: saved.len(),
        memory_chars: summary.chars().count(),
    })
}

// ---- 硬裁 ----

/// 按字符预算硬裁消息：压缩失败时的兜底，主会话与子代理共用。
///
/// 从最新一条往前装，装不下就截断正文，保证结果总长度不超过预算；
/// 首条不是 user 时补一条 [`KEEP_NOTICE`]（多数接口要求以 user 开头）。
pub fn trim_for_budget(messages: &[Value], budget_chars: usize) -> Vec<Value> {
    // 预留给 KEEP_NOTICE 的位置：它会被插到最前面
    let budget = budget_chars.saturating_sub(KEEP_NOTICE.chars().count() + 32);

    let mut keep = keep_recent_turns(messages, 1);
    if keep.is_empty() {
        keep = keep_last_user(messages);
    }

    let mut used = 0;
    let mut kept: Vec<Value> = Vec::new();
    for message in keep.into_iter().rev() {
        let size = chars_of(std::slice::from_ref(&message));
        let left = budget.saturating_sub(used);
        if size <= left {
            used += size;
            kept.push(message);
            continue;
        }
        // 单条就超预算：正文截到剩余额度，更早的消息已经装不下了
        if left > MIN_TRIM_CHARS
            && let Some(text) = message["content"].as_str().map(str::to_string)
        {
            let mut message = message;
            message["content"] = json!(truncate_tail(&text, left - 16));
            kept.push(message);
        }
        break;
    }
    kept.reverse();

    if kept
        .first()
        .is_some_and(|message| message["role"].as_str() != Some("user"))
    {
        kept.insert(0, json!({ "role": "user", "content": KEEP_NOTICE }));
    }
    kept
}

// ---- 消息挑选 ----

/// 压缩后保留哪些消息：最近一轮工具调用，没有工具轮时退到最后一条用户消息。
fn keep_for_compact(messages: &[Value]) -> Vec<Value> {
    let history = history_of(messages);
    let keep = keep_recent_turns(&history, 1);
    if keep.is_empty() {
        keep_last_user(&history)
    } else {
        keep
    }
}

/// 保留区前补一条 user 提示；保留区为空时保持为空。
fn with_keep_notice(keep: Vec<Value>) -> Vec<Value> {
    if keep.is_empty() {
        return keep;
    }
    let mut saved = vec![json!({ "role": "user", "content": KEEP_NOTICE })];
    saved.extend(keep);
    saved
}

/// 去掉 system 消息（压缩的历史不含系统提示）。
fn history_of(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter(|message| message["role"].as_str() != Some("system"))
        .cloned()
        .collect()
}

/// 消息列表的近似体积（JSON 字符数）。
fn chars_of(messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|message| message.to_string().chars().count())
        .sum()
}

/// 压缩后保留末尾 `turns` 轮「assistant(tool_calls) + tool(...)」交互。
///
/// 一直调用工具的子代理在一个回合里能跑几十轮，如果保留「最后一条 user
/// 之后的全部消息」，保留区就是整段历史，压缩等于什么都没做。
/// 这里按工具轮切：最近的工具轮原样保留（模型能看到刚执行过什么，不会重复执行
/// 有副作用的工具），更早的内容全部进摘要。
///
/// 返回空表示历史里不足 `turns` 轮工具调用，没有可压缩的内容。
pub fn keep_recent_turns(messages: &[Value], turns: usize) -> Vec<Value> {
    let mut seen = 0;
    for (idx, message) in messages.iter().enumerate().rev() {
        let is_tool_turn = message["role"].as_str() == Some("assistant")
            && message["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty());
        if is_tool_turn {
            seen += 1;
            if seen == turns {
                return messages[idx..].to_vec();
            }
        }
    }
    Vec::new()
}

/// 压缩后应当保留的消息：最后一条真实的用户消息。
///
/// 「已查看 N 张图片」这类合成消息的 content 是数组，不是用户提问，
/// 压缩后只留它会把真正的任务描述丢掉。
pub fn keep_last_user(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .rev()
        .find(|message| message["role"].as_str() == Some("user") && message["content"].is_string())
        .or_else(|| {
            messages
                .iter()
                .rev()
                .find(|message| message["role"].as_str() == Some("user"))
        })
        .cloned()
        .into_iter()
        .collect()
}

// ---- 摘要 ----

/// 把「已有记忆 + 消息列表」交给模型，得到合并后的摘要。
pub async fn summarize(memory: &str, messages: &[Value], window: u64) -> Result<String> {
    // 摘要请求的输入 = 提示词 + 历史记忆 + 近期对话，
    // 前两项不能挤掉对话预算，否则摘要请求自己就超窗
    let reserved = SUMMARY_PROMPT.chars().count() + memory.chars().count();
    let max_input_chars = summary_input_chars(window).saturating_sub(reserved);
    let dialog = build_dialog(messages);
    if dialog.trim().is_empty() && memory.trim().is_empty() {
        bail!("没有可压缩的对话内容");
    }
    // 超长时只截「近期对话」的早期部分：历史记忆本身必须完整保留，
    // 否则这次压缩会用不含旧记忆的摘要把它覆盖掉，早期上下文不可逆丢失
    let dialog = truncate_tail(&dialog, max_input_chars);

    let mut source = String::new();
    if !memory.trim().is_empty() {
        source.push_str("## 历史记忆\n");
        source.push_str(memory.trim());
        source.push_str("\n\n");
    }
    source.push_str("## 近期对话\n");
    source.push_str(&dialog);

    // 总结请求：带压缩专用提示，不带业务提示与工具
    let request = ChatRequest::summary(SUMMARY_PROMPT, &source, window)?;
    let reply = request.send().await?;
    let message = &reply["choices"][0]["message"];
    // 极少数模型会把摘要写进 reasoning_content，正文为空时兜底
    let summary = message["content"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| message["reasoning_content"].as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if summary.is_empty() {
        bail!("压缩失败：模型没有返回摘要");
    }
    Ok(truncate_head(&summary, MEMORY_MAX_CHARS))
}

/// 超长文本保留末尾（最新内容更重要），前面加一句省略提示。
fn truncate_tail(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    format!(
        "（早期内容过长已省略）\n{}",
        crate::util::truncate_tail(text, max_chars)
    )
}

/// 超长文本保留开头（用于限制记忆长度）。
fn truncate_head(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}\n（记忆过长，后面部分已截断）", &text[..end]),
        None => text.to_string(),
    }
}

/// 拼接「近期对话」部分：工具调用本身也要写进摘要。
///
/// 只取 content 会让摘要里只剩「工具：输出」，模型不知道执行过哪些有副作用的
/// 操作，压缩后容易重复执行。
fn build_dialog(messages: &[Value]) -> String {
    let mut source = String::new();
    for message in messages {
        let role = match message["role"].as_str() {
            Some("user") => "用户",
            Some("assistant") => "助手",
            Some("tool") => "工具",
            _ => continue,
        };
        let content = message["content"].as_str().unwrap_or_default();
        if !content.trim().is_empty() {
            source.push_str(&format!("{role}：{content}\n"));
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                let name = call["function"]["name"].as_str().unwrap_or("?");
                let arguments = call["function"]["arguments"].as_str().unwrap_or("");
                source.push_str(&format!("助手调用 {name}：{arguments}\n"));
            }
        }
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    #[test]
    fn trim_for_budget_stays_within_budget() {
        let messages: Vec<Value> = (0..20).map(|i| user(&"x".repeat(1_000 + i))).collect();
        let budget = 3_000;
        let keep = trim_for_budget(&messages, budget);
        assert!(!keep.is_empty());
        assert!(
            chars_of(&keep) <= budget,
            "硬裁后 {} 字符，超过预算 {budget}",
            chars_of(&keep)
        );
    }

    #[test]
    fn trim_for_budget_keeps_newest_and_starts_with_user() {
        let messages = vec![user("最旧"), user("中间"), user("最新")];
        let keep = trim_for_budget(&messages, 200);
        assert_eq!(keep.last().unwrap()["content"], "最新");
        assert_eq!(keep[0]["role"], "user");
    }

    #[test]
    fn trim_for_budget_handles_empty_history() {
        assert!(trim_for_budget(&[], 1_000).is_empty());
    }
}
