//! Agent 对话循环。
//!
//! 请求模型 → 执行工具 → 回填结果，直到模型不再调用工具。
//! 主代理与子代理共用本循环：区别在会话存储、可用工具与是否向用户发消息。

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::channel::*;
use crate::core::compact;
use crate::core::llm::{ChatRequest, usage_brief};
use crate::core::session;
use crate::log;
use crate::tool::{ToolContext, registry};

/// 保存历史（不含 system）的回调。
pub type SaveFn<'a> = &'a (dyn Fn(&[Value]) -> Result<()> + Send + Sync);

/// 每轮工具调用之后的钩子：返回 `Some` 表示用新消息列表替换当前上下文。
///
/// 子代理用它做「轮间压缩」——长任务在一个回合里连续跑很多轮时，
/// 也能按上下文用量自动压缩，不必等下一次调用。
pub type RoundHook<'a> = &'a (
        dyn Fn(
    Vec<Value>,
    Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + 'static>,
> + Send
            + Sync
    );

/// 一轮完整对话的结果。
pub struct LoopResult {
    /// 本轮所有助手正文（多条时按顺序用换行合并）。
    pub content: String,
    /// 最后一次请求的 usage。
    pub usage: Value,
    /// 本任务途中有没有做过压缩（含硬裁）。
    ///
    /// 压缩会把历史换成摘要并清空 usage，此时最后的 usage 记录的是压缩前的大小，
    /// 再写回去会让下一条消息一进来就白压一次。
    pub compacted: bool,
}

/// 从响应中取出：正文、推理、工具调用。
fn extract_chat_result(chat_result: &Value) -> (String, String, Value) {
    let message = &chat_result["choices"][0]["message"];
    let content = message["content"].as_str().unwrap_or_default();
    let reasoning = message["reasoning_content"].as_str().unwrap_or_default();
    let tool_calls = message
        .get("tool_calls")
        .cloned()
        .unwrap_or_else(|| json!([]));
    (content.to_string(), reasoning.to_string(), tool_calls)
}

/// 并发执行一轮工具调用，返回按原始顺序排列的 tool 消息。
///
/// 结果按下标收集而不是按 `tool_call_id`：部分兼容接口不返回 id（全为空串）
/// 或返回重复 id，按 id 去重会错配、丢结果。
async fn run_tools(ctx: &ToolContext, calls: &[Value]) -> Vec<Value> {
    let mut set = JoinSet::new();

    for (index, call) in calls.iter().enumerate() {
        let name = call["function"]["name"].as_str().unwrap_or("").to_string();
        let args: Value =
            serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or(""))
                .unwrap_or(json!({}));
        let call_ctx = ctx.child();
        // 只有 /stop 和工具自己的 timeout 能结束调用，外层不设兜底超时
        set.spawn(async move {
            let content = registry().call(&name, args, &call_ctx).await;
            (index, content)
        });
    }

    let mut collected: Vec<Option<String>> = vec![None; calls.len()];
    while let Some(res) = set.join_next().await {
        match res {
            Ok((index, content)) => {
                if let Some(slot) = collected.get_mut(index) {
                    *slot = Some(content);
                }
            }
            Err(e) => log::error("tool", format!("工具任务崩溃：{e}")),
        }
    }

    // 每个 tool_call 都必须有一条 tool 消息，否则下一次请求会被接口拒绝
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            let call_id = call["id"].as_str().unwrap_or("");
            let content = collected[index]
                .take()
                .unwrap_or_else(|| "❌ 工具执行崩溃，无输出".to_string());
            json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": content,
            })
        })
        .collect()
}

/// 把多模态消息折叠成文本占位，避免后续请求重复计费。
fn fold_images(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        if !message["content"].is_array() {
            continue;
        }
        let mut texts: Vec<String> = Vec::new();
        let mut images: Vec<String> = Vec::new();
        if let Some(parts) = message["content"].as_array() {
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(text) = part["text"].as_str() {
                            texts.push(text.to_string());
                        }
                    }
                    // 保留 file_id：后续轮次还能按 id 再引用同一张图
                    Some("file") => {
                        images.push(part["file_id"].as_str().unwrap_or("?").to_string())
                    }
                    Some("image_url") => images.push("url".to_string()),
                    _ => {}
                }
            }
        }
        if !images.is_empty() {
            texts.push(format!("[图片 x{}：{}]", images.len(), images.join(", ")));
        }
        message["content"] = json!(texts.join(" "));
    }
}

/// 跑完一轮完整对话。
///
/// - `rx`：主代理的打断通道，子代理传 `None`
/// - 是否向用户发消息由 `ctx.silent` 决定（子代理为 true）
/// - `on_save`：每轮结束后保存历史（不含 system）
pub async fn run_loop(
    ctx: &ToolContext,
    mut request: ChatRequest,
    mut rx: Option<&mut mpsc::UnboundedReceiver<String>>,
    on_save: SaveFn<'_>,
    on_round: Option<RoundHook<'_>>,
) -> Result<LoopResult> {
    let mut contents: Vec<String> = Vec::new();
    let mut last_usage = json!({});
    // 压缩发生在第几轮：只有「压缩后就结束」时才不能写回 usage
    let mut compacted_round: Option<usize> = None;
    let mut round: usize = 0;
    let loop_started = Instant::now();
    // 日志用的短标签：子代理静默执行，单独一个标签便于区分
    let tag = if ctx.silent { "subagent" } else { "agent" };
    let chat = log::chat(&ctx.chat_id);

    // 不设轮次 / 时长上限：什么时候停由模型自己决定，
    // 需要中断时用户用 /stop，子代理用 op_subagent kill
    loop {
        round += 1;
        if !ctx.silent {
            // 提示类消息失败不影响对话本身
            let _ = ctx
                .channel
                .send(
                    OutboundMessage::text(ctx.chat_id.clone(), "🧠思考中...")
                        .kind(MsgKind::Text)
                        .ttl(3),
                )
                .await;
        }

        log::info(
            tag,
            format!(
                "{chat} 第{round}轮 {}条 → {}",
                request.messages.len(),
                request.model()
            ),
        );
        let started = Instant::now();
        let reply: Value = match request.send().await {
            Ok(resp) => resp,
            Err(e) => {
                log::error(
                    tag,
                    format!(
                        "{chat} 第{round}轮请求失败 {:.1}s：{e}",
                        started.elapsed().as_secs_f64()
                    ),
                );
                // 错误消息由上一层统一发（这里再发会变成两条一模一样的报错）
                return Err(e);
            }
        };

        // 部分网关异常时会返回 200 但 choices 为空，不能把空消息写进历史
        if reply["choices"]
            .as_array()
            .is_none_or(|choices| choices.is_empty())
        {
            log::error(tag, format!("{chat} 第{round}轮响应缺少 choices：{reply}"));
            return Err(anyhow::anyhow!("模型响应异常（缺少 choices）"));
        }
        let (content, reasoning, tool_calls) = extract_chat_result(&reply);
        last_usage = reply["usage"].clone();
        log::info(
            tag,
            format!(
                "{chat} 第{round}轮 {:.1}s {}字 推理{}字 工具{}个 {}",
                started.elapsed().as_secs_f64(),
                content.chars().count(),
                reasoning.chars().count(),
                tool_calls.as_array().map(Vec::len).unwrap_or(0),
                usage_brief(&last_usage)
            ),
        );

        // 推理内容按 `/reasoning` 的设置展示：`fold` 折叠成一条消息，
        // 其余取值（`draft` 等）不展示。发送失败只是少一条提示，不该中断对话
        if !ctx.silent
            && !reasoning.is_empty()
            && crate::config::ModelConfig::load()
                .map(|cfg| cfg.show_reasoning == "fold")
                .unwrap_or(false)
        {
            let message = OutboundMessage::text(
                ctx.chat_id.clone(),
                &format!("🧠 推理\n{}", reasoning.trim()),
            )
            .kind(MsgKind::Text)
            .fold();
            let _ = ctx.channel.send(message).await;
        }

        if !content.is_empty() {
            contents.push(content.clone());
            if !ctx.silent {
                // 发送失败只是用户这轮没看到，历史必须照常写下去，
                // 否则模型下一轮会重复生成同样的内容
                let _ = ctx
                    .channel
                    .send(OutboundMessage::text(ctx.chat_id.clone(), &content))
                    .await;
            }
        }

        let mut messages = request.messages.clone();
        // 本轮请求已带上图片，这里折叠成占位，避免后续轮次重复计费
        fold_images(&mut messages);

        // 对话进行中收到新消息：打断当前回复，追加用户输入后重新请求。
        // 本轮回复已经发给用户了，必须先写进历史，否则历史和用户所见分叉；
        // 本轮的 tool_calls 尚未执行，直接丢弃（不要落下没有 tool 回应的调用）。
        if let Some(rx) = rx.as_deref_mut()
            && let Ok(new_msg) = rx.try_recv()
        {
            if !content.is_empty() || !reasoning.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": content.clone(),
                    "reasoning_content": reasoning.clone()
                }));
            }
            messages.push(json!({ "role": "user", "content": new_msg }));
            log::info(
                "agent",
                format!("{chat} 追加 {}", log::preview(&new_msg, 80)),
            );
            request.messages = messages.clone();
            on_save(&messages)?;
            continue;
        }

        if let Some(calls) = tool_calls.as_array()
            && !calls.is_empty()
        {
            messages.push(json!({
                "role": "assistant",
                "content": content,
                "reasoning_content": reasoning,
                "tool_calls": tool_calls
            }));

            let tool_msgs = run_tools(ctx, calls).await;
            messages.extend(tool_msgs);

            // 把本轮查看的图片注入上下文，模型下一轮即可看到
            let images = ctx.take_images().await;
            if !images.is_empty() {
                let mut parts = vec![json!({
                    "type": "text",
                    "text": format!("（已查看 {} 张图片）", images.len())
                })];
                for file_id in &images {
                    parts.push(json!({ "type": "file", "file_id": file_id }));
                }
                messages.push(json!({ "role": "user", "content": parts }));
            }

            request.messages = messages.clone();
            on_save(&messages)?;

            // 轮间检查：子代理可能在一个回合里跑很多轮，按需就地压缩
            if let Some(hook) = on_round
                && let Some(next) = hook(messages.clone(), last_usage.clone()).await
            {
                compacted_round = Some(round);
                messages = next;
                request.messages = messages.clone();
                on_save(&messages)?;
            }
        } else {
            // 收尾前再收一次打断消息：用户可能在最后一段回复时又发了内容，
            // 直接 break 会让这条消息躺在通道里永远没人处理
            if let Some(rx) = rx.as_deref_mut()
                && let Ok(new_msg) = rx.try_recv()
            {
                if !content.is_empty() || !reasoning.is_empty() {
                    messages.push(json!({
                        "role": "assistant",
                        "content": content.clone(),
                        "reasoning_content": reasoning.clone()
                    }));
                }
                messages.push(json!({ "role": "user", "content": new_msg }));
                log::info(
                    "agent",
                    format!("{chat} 追加 {}", log::preview(&new_msg, 80)),
                );
                request.messages = messages.clone();
                on_save(&messages)?;
                continue;
            }
            // 正文为空又没有工具调用：多半是被输出上限截断，静默结束会让用户以为卡住
            if content.is_empty() && !ctx.silent && round == 1 {
                let notice =
                    "⚠️ 模型没有返回内容（可能被输出上限截断），可以再发一次或调大上下文窗口。";
                let _ = ctx
                    .channel
                    .send(OutboundMessage::text(ctx.chat_id.clone(), notice).kind(MsgKind::Plain))
                    .await;
            }
            // 空回复不落历史：严格校验的网关会因为这条空 assistant 一直 400
            if !content.is_empty() || !reasoning.is_empty() {
                messages.push(
                    json!({ "role": "assistant", "content": content, "reasoning_content": reasoning }),
                );
            }
            request.messages = messages.clone();
            on_save(&messages)?;
            break;
        }
    }

    log::info(
        "agent",
        format!(
            "{chat} 完成 {round}轮 {:.1}s",
            loop_started.elapsed().as_secs_f64()
        ),
    );
    Ok(LoopResult {
        content: contents.join("\n"),
        usage: last_usage,
        // 压缩之后就结束：这份 usage 是压缩前的大小，不能写回
        compacted: compacted_round == Some(round),
    })
}

/// 主代理的轮间压缩：一次任务里工具跑很多轮时，用量超阈值就地压缩。
///
/// 除会话目标不同，流程与子代理完全一样，实现在 [`compact::between_rounds`]。
async fn round_compact(chat: &str, messages: Vec<Value>, usage: Value) -> Option<Vec<Value>> {
    compact::between_rounds(&compact::ChatTarget { chat }, &messages, &usage).await
}

/// 主代理入口：从会话历史构建请求，结果写回会话文件。
pub async fn main(
    channel: Arc<dyn Channel>,
    chat_id: String,
    user_input: &str,
    mut rx: mpsc::UnboundedReceiver<String>,
    cancel: Arc<Mutex<CancellationToken>>,
    active: Arc<AtomicUsize>,
) -> Result<()> {
    // 整个会话任务持锁：/compact、/clear 会等它结束，不会互相覆盖历史
    let chat_lock = session::chat_lock(&chat_id).await;
    let _chat_guard = chat_lock.lock_owned().await;

    // 上下文接近窗口上限时先压缩，再处理新消息
    // 阈值按话题取值：本话题单独设置优先，其次全局配置
    match compact::prepare(&compact::ChatTarget { chat: &chat_id }).await? {
        compact::Prepared::Noop => {}
        compact::Prepared::Compacted(report) => log::info(
            "compact",
            format!(
                "{} 自动压缩完成：{} → {} 条",
                log::chat(&chat_id),
                report.before_messages,
                report.after_messages
            ),
        ),
        // 摘要失败、只能硬裁：必须告诉用户早期历史已被裁掉
        compact::Prepared::Trimmed { error, kept } => {
            let notice = format!(
                "⚠️ 上下文压缩失败（{error}），已裁到 {kept} 条较早的历史以继续。需要完整记录可用 /new 开新话题。"
            );
            // 这里还没建出 ToolContext，直接发提示
            let _ = channel
                .send(OutboundMessage::text(chat_id.clone(), &notice).kind(MsgKind::Plain))
                .await;
        }
        compact::Prepared::Failed { error } => {
            let notice = format!(
                "⚠️ 上下文压缩失败（{error}），历史仍可能超出窗口，需要的话请用 /new 开新话题。"
            );
            let _ = channel
                .send(OutboundMessage::text(chat_id.clone(), &notice).kind(MsgKind::Plain))
                .await;
        }
    }

    let request = ChatRequest::init(&chat_id, user_input)?;
    let ctx = ToolContext::new(channel, chat_id.clone(), cancel, active);

    let save_chat = chat_id.clone();
    let on_save = move |messages: &[Value]| session::save(&save_chat, messages);

    // 轮间钩子：长任务在一个回合里连跑很多轮时也能按需压缩
    let hook_chat = chat_id.clone();
    let hook = move |messages: Vec<Value>, usage: Value| {
        let chat = hook_chat.clone();
        Box::pin(async move { round_compact(&chat, messages, usage).await })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + 'static>,
            >
    };

    let result = run_loop(&ctx, request, Some(&mut rx), &on_save, Some(&hook)).await?;
    // 压缩过的这一轮 usage 是压缩前的大小，写回去会让下条消息立刻再压一次
    if !result.compacted {
        session::record_usage(&chat_id, &result.usage)?;
    }
    Ok(())
}
