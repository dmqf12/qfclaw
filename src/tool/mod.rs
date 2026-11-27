//! 工具层。
//!
//! 每个工具实现 [`Tool`]，由 [`ToolRegistry`] 统一注册与分发。
//! 工具通过 [`ToolContext`] 访问消息通道、会话与取消信号。

pub mod exec;
pub mod file;
mod memory;
pub mod send;
pub mod subagent;
pub mod view_image;
pub mod wait;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::channel::{Channel, MsgId, MsgKind, OutboundMessage};
use crate::log;

/// 单次工具输出的字符上限。
pub const MAX_OUTPUT_CHARS: usize = 8_000;

/// 折叠提示消息的显示时长（秒）。
pub const NOTIFY_TTL_SECS: u64 = 10;

/// 短时效工具（看图、发文件）结果的显示时长（秒），比默认更短。
const SHORT_TTL_SECS: u64 = 3;

/// 按工具名取结果显示时长。
fn notify_ttl(name: &str) -> u64 {
    match name {
        "view_image" | "send_file" => SHORT_TTL_SECS,
        _ => NOTIFY_TTL_SECS,
    }
}

/// 回显给用户的工具结果最大字符数（给模型的完整结果不受此限制）。
const NOTIFY_RESULT_CHARS: usize = 2_000;

/// 提示消息的兜底存活时长（秒）。
///
/// 正常情况永远轮不到它：结果回填时会提前把这条消息删掉，
/// 只在工具被兜底超时掐掉、结果不会回填时兜个底。
const NOTICE_FALLBACK_TTL_SECS: u64 = 900;

/// 工具执行上下文。
pub struct ToolContext {
    pub channel: Arc<dyn Channel>,
    pub chat_id: String,
    /// 中止当前工具调用用的令牌（`/stop` 时会整体换成新令牌）。
    cancel: Arc<Mutex<CancellationToken>>,
    /// 子代理上下文：不向用户发送任何提示。
    pub silent: bool,
    /// 嵌套层级：0 为主代理，大于 0 为子代理（禁止再次嵌套）。
    pub depth: u8,
    /// 本轮待注入上下文的图片 file_id（由 `view_image` 填充）。
    images: Arc<Mutex<Vec<String>>>,
    /// 正在执行的工具数量（用于判断 /stop 是否有东西可停）。
    active: Arc<AtomicUsize>,
    /// 本次工具的提示消息：`(消息 ID, 原文)`。
    /// 工具结束时把结果追加到这条消息里（调用内容和结果都能看到）。
    /// 每个工具走各自的 [`ToolContext::child`]，并发调用互不干扰。
    notice: Arc<Mutex<Option<(MsgId, String)>>>,
}

/// 工具执行计数守卫。
struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ToolContext {
    pub fn new(
        channel: Arc<dyn Channel>,
        chat_id: String,
        cancel: Arc<Mutex<CancellationToken>>,
        active: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            channel,
            chat_id,
            cancel,
            silent: false,
            depth: 0,
            images: Arc::new(Mutex::new(Vec::new())),
            active,
            notice: Arc::new(Mutex::new(None)),
        }
    }

    /// 取当前代际的取消令牌。
    pub async fn cancel_token(&self) -> CancellationToken {
        self.cancel.lock().await.clone()
    }

    /// 同层级的新上下文（并发执行工具时用），共享待注入图片列表。
    pub fn child(&self) -> Self {
        Self {
            channel: self.channel.clone(),
            chat_id: self.chat_id.clone(),
            cancel: self.cancel.clone(),
            silent: self.silent,
            depth: self.depth,
            images: self.images.clone(),
            active: self.active.clone(),
            notice: Arc::new(Mutex::new(None)),
        }
    }

    /// 交给子代理的上下文：静默，层级 +1。
    ///
    /// 取消令牌与工具计数都独立：主代理 `/stop` 不该连带杀掉后台子代理正在跑的工具，
    /// 后台子代理干活也不该让主代理的 `/stop` 误判「还有工具在跑」。
    pub fn subagent(&self) -> Self {
        Self {
            channel: self.channel.clone(),
            chat_id: self.chat_id.clone(),
            cancel: Arc::new(Mutex::new(CancellationToken::new())),
            silent: true,
            depth: self.depth + 1,
            images: Arc::new(Mutex::new(Vec::new())),
            active: Arc::new(AtomicUsize::new(0)),
            notice: Arc::new(Mutex::new(None)),
        }
    }

    /// 标记一个工具开始执行：返回的守卫在 drop 时自动减计数，
    /// 工具被 abort / panic 也不会把计数漏掉（否则 `/stop` 会永远以为有工具在跑）。
    fn enter_tool(&self) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        ActiveGuard(self.active.clone())
    }

    /// 记住本次工具的提示消息，结束时会把结果追加进去。
    async fn remember_notice(&self, id: MsgId, text: &str) {
        *self.notice.lock().await = Some((id, text.to_string()));
    }

    /// 本次工具的提示消息 `(ID, 原文)`（还没有则为 `None`）。
    async fn last_notice(&self) -> Option<(MsgId, String)> {
        self.notice.lock().await.clone()
    }

    /// 记录一张待注入上下文的图片。
    pub async fn add_image(&self, file_id: String) {
        self.images.lock().await.push(file_id);
    }

    /// 取走本轮待注入的图片。
    pub async fn take_images(&self) -> Vec<String> {
        std::mem::take(&mut *self.images.lock().await)
    }
}

/// 一个可由模型调用的工具。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 工具名，与模型调用一致。
    fn name(&self) -> &str;

    /// 提供给模型的函数定义。
    fn definition(&self) -> Value;

    /// 执行工具，返回给模型的文本结果。
    async fn call(&self, args: Value, ctx: &ToolContext) -> String;
}

/// 工具注册表。
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    fn new() -> Self {
        Self {
            tools: vec![
                Box::new(file::FileTool),
                Box::new(file::EditTool),
                Box::new(exec::ExecTool),
                Box::new(exec::TaskTool),
                Box::new(wait::WaitTool),
                Box::new(send::SendTool),
                Box::new(subagent::SubagentTool),
                Box::new(subagent::OpSubagentTool),
                Box::new(view_image::ViewImageTool),
                Box::new(memory::MemoryTool),
            ],
        }
    }

    /// 提供给模型的全部工具定义。
    ///
    /// `include_subagent` 为 false 时不暴露 `subagent` / `op_subagent`（子代理内部使用）。
    pub fn definitions(&self, include_subagent: bool) -> Value {
        Value::Array(
            self.tools
                .iter()
                .filter(|t| include_subagent || !matches!(t.name(), "subagent" | "op_subagent"))
                .map(|t| t.definition())
                .collect(),
        )
    }

    /// 按名调用工具。
    pub async fn call(&self, name: &str, args: Value, ctx: &ToolContext) -> String {
        if ctx.depth > 0 && matches!(name, "subagent" | "op_subagent") {
            // 子代理既不能创建子代理，也不能管理（kill/clear）别人的子代理
            return "❌ 子代理不能创建或管理子代理".to_string();
        }
        let chat = log::chat(&ctx.chat_id);
        log::info(
            "tool",
            format!(
                "{chat} 调用 {name} {}",
                log::preview(&args.to_string(), 120)
            ),
        );
        let started = Instant::now();
        let result = {
            let _guard = ctx.enter_tool();
            match self.tools.iter().find(|t| t.name() == name) {
                Some(tool) => tool.call(args, ctx).await,
                None => format!("❌ 未知工具: {name}"),
            }
        };
        log::info(
            "tool",
            format!(
                "{chat} {name} {:.2}s {}字",
                started.elapsed().as_secs_f64(),
                result.chars().count()
            ),
        );
        notify_result(ctx, name, &result).await;
        result
    }
}

static REGISTRY: Lazy<ToolRegistry> = Lazy::new(ToolRegistry::new);

/// 全局工具注册表。
pub fn registry() -> &'static ToolRegistry {
    &REGISTRY
}

/// 发送一条进度提示（短暂展示后自动删除；子代理上下文静默）。
pub async fn notify(ctx: &ToolContext, msg: &str) {
    log::info("tool", format!("{} {msg}", log::chat(&ctx.chat_id)));
    if ctx.silent {
        return;
    }
    // 正常路径下这条提示会在工具结束时被结果原地更新、再由结果流程安排删除；
    // 但工具被兜底超时掐掉或 panic 时没人回收，所以也挂一个远长于单次工具
    // 最长时长的兜底 TTL，保证不会永久留在聊天里。
    if let Ok(id) = ctx
        .channel
        .send(
            OutboundMessage::text(ctx.chat_id.clone(), msg)
                .kind(MsgKind::Text)
                .fold()
                .ttl(NOTICE_FALLBACK_TTL_SECS),
        )
        .await
    {
        ctx.remember_notice(id, msg).await;
    }
}

/// 回显工具执行结果（折叠、自动删除；子代理上下文静默）。
pub async fn notify_result(ctx: &ToolContext, name: &str, result: &str) {
    if ctx.silent {
        return;
    }
    let total = result.chars().count();
    let brief: String = result.chars().take(NOTIFY_RESULT_CHARS).collect();
    let header = if total > NOTIFY_RESULT_CHARS {
        format!("📤 {name} 结果（{total} 字符，已截断）")
    } else {
        format!("📤 {name} 结果")
    };
    let text = format!("{header}:\n{brief}");

    // 把本次工具的提示消息原地更新成结果（不保留提示原文）
    if let Some((id, _)) = ctx.last_notice().await {
        let message = OutboundMessage::text(ctx.chat_id.clone(), &text)
            .kind(MsgKind::Text)
            .fold();
        let edited = ctx.channel.edit(&message, &id).await.is_ok();
        // 更新成功时结果就是这条消息，失败时旧提示也要清掉：两种情况都按下标删除
        let _ = ctx
            .channel
            .delete_later(&ctx.chat_id, &id, notify_ttl(name))
            .await;
        if edited {
            return;
        }
    }

    // 兜底：提示消息已被删除或无法编辑，另发一条带 TTL 的结果消息
    let _ = ctx
        .channel
        .send(
            OutboundMessage::text(ctx.chat_id.clone(), &text)
                .kind(MsgKind::Text)
                .fold()
                .ttl(notify_ttl(name)),
        )
        .await;
}
