//! 上下文压缩：把历史对话总结进 `memory`，清空消息列表。
//!
//! 触发后向模型发送一条「只做总结」的请求（不带系统提示词、不带工具），
//! 把结果写入历史文件的 `memory` 字段，`messages` 只保留最后一条用户消息。
//! 主代理（会话文件）与子代理（子代理文件）共用这里的摘要逻辑。

use anyhow::{Result, bail};
use serde_json::Value;

use super::llm::ChatRequest;
use super::session;
use crate::log;

/// 单次摘要请求的最大输入字符数，超长时只取末尾。
const MAX_SUMMARY_INPUT_CHARS: usize = 300_000;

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

/// 是否需要压缩（基于上一次请求的 token 数）。
pub fn needed(chat: &str, context_window: u64) -> bool {
    session::status(chat).1 > context_window
}

/// 压缩指定会话，返回压缩前后对比。
pub async fn compact(chat: &str) -> Result<Report> {
    // 与对话任务互斥：压缩期间不让新任务写历史
    let lock = session::chat_lock(chat).await;
    let _guard = lock.lock_owned().await;
    compact_unlocked(chat).await
}

/// 调用方已持有会话锁时使用（避免自锁）。
pub async fn compact_unlocked(chat: &str) -> Result<Report> {
    let memory = session::memory(chat);
    let messages = session::load_history(chat)?;
    let before_tokens = session::status(chat).1;
    let key = log::chat(chat);
    log::info(
        "compact",
        format!(
            "{key} 开始压缩 {}条 记忆{}字 用量{}",
            messages.len(),
            memory.chars().count(),
            before_tokens
        ),
    );

    let started = std::time::Instant::now();
    let summary = summarize(&memory, &messages).await?;
    let keep = keep_last_user(&messages);
    session::apply_compact(chat, &summary, &keep)?;

    log::info(
        "compact",
        format!(
            "{key} 压缩完成 {}条→{}条 记忆{}字 {:.1}s",
            messages.len(),
            keep.len(),
            summary.chars().count(),
            started.elapsed().as_secs_f64()
        ),
    );

    Ok(Report {
        before_messages: messages.len(),
        before_tokens,
        after_messages: keep.len(),
        memory_chars: summary.chars().count(),
    })
}

/// 把「已有记忆 + 消息列表」交给模型，得到合并后的摘要。
pub async fn summarize(memory: &str, messages: &[Value]) -> Result<String> {
    let source = build_source(memory, messages);
    if source.trim().is_empty() {
        bail!("没有可压缩的对话内容");
    }
    // 防御：待压缩内容本身超长时整段发过去必然失败，截取末尾（最新内容更重要）
    let source = if source.chars().count() > MAX_SUMMARY_INPUT_CHARS {
        let tail: String = source
            .chars()
            .rev()
            .take(MAX_SUMMARY_INPUT_CHARS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("（早期内容过长已省略）\n{tail}")
    } else {
        source
    };

    // 总结请求：带压缩专用提示，不带业务提示与工具
    let request = ChatRequest::summary(SUMMARY_PROMPT, &source)?;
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
    Ok(summary)
}

/// 压缩后保留末尾 `turns` 轮「assistant(tool_calls) + tool(...)」交互。
///
/// 一直调用工具的子代理在一个回合里能跑几十轮，如果像原来那样保留
/// 「最后一条 user 之后的全部消息」，保留区就是整段历史，压缩等于什么都没做。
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

/// 压缩后应当保留的消息：最后一条用户消息。
pub fn keep_last_user(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .rev()
        .find(|message| message["role"].as_str() == Some("user"))
        .cloned()
        .into_iter()
        .collect()
}

/// 拼接待压缩文本（历史记忆 + 近期对话）。
fn build_source(memory: &str, messages: &[Value]) -> String {
    let mut source = String::new();
    if !memory.trim().is_empty() {
        source.push_str("## 历史记忆\n");
        source.push_str(memory.trim());
        source.push_str("\n\n");
    }
    source.push_str("## 近期对话\n");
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
    }
    source
}
