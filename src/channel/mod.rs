//! 消息平台抽象层。
//!
//! 各平台通过实现 [`Channel`] 接入。业务层只使用这里的统一消息模型，
//! 不感知具体平台。

pub mod telegram;

use anyhow::{Result, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;

/// 平台消息 ID。各平台类型不同，统一为字符串。
pub type MsgId = String;

/// 会话 ID。
///
/// 形如 `chat_id` 或 `chat_id:thread_id`——后者对应 Telegram 论坛话题
/// （Threaded Mode），业务层把它当作不透明的会话键，
/// 由平台实现负责拼装与拆分。
pub type ChatId = String;

/// 消息用途，决定平台如何呈现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgKind {
    /// 普通文本，按 Markdown 解析。
    Text,
    /// 纯文本，不做任何格式解析（指令回复、错误提示等含特殊字符的内容）。
    Plain,
    /// 文件。
    File,
}

/// 内联按钮。
#[derive(Debug, Clone)]
pub struct Button {
    pub text: String,
    /// 点击后回传的数据。
    pub data: String,
}

impl Button {
    pub fn new(text: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            data: data.into(),
        }
    }
}

/// 按钮回调（用户点击内联按钮时产生）。
#[derive(Debug, Clone)]
pub struct Callback {
    /// 回调 ID（用于回应客户端，消除 loading 并显示提示）。
    pub id: String,
    /// 按钮携带的数据。
    pub data: String,
    /// 被点击消息的 ID。
    pub msg_id: MsgId,
}

/// 用户发来的附件（已下载到本地）。
#[derive(Debug, Clone)]
pub struct InboundFile {
    /// 相对工作目录的路径，如 `files/123-1-report.pdf`。
    pub path: String,
    /// 类型标签，如「图片」「文件」「语音」。
    pub kind: String,
}

/// 收到的消息。
#[derive(Debug, Clone)]
pub struct InboundMessage {
    /// 发送者用户 ID。
    pub user_id: String,
    pub chat_id: ChatId,
    pub content: String,
    /// 若为按钮回调则为 `Some`。
    pub callback: Option<Callback>,
    /// 话题标题（Telegram 的 `forum_topic_created` / `forum_topic_edited`
    /// 服务消息，或消息里 `reply_to_message` 携带的标题）。
    pub topic_name: Option<String>,
    /// 用户随消息发来的附件（已下载到本地）。
    pub files: Vec<InboundFile>,
}

/// 待发送的消息。
#[derive(Debug, Clone)]
pub struct OutboundMessage {
    pub chat_id: ChatId,
    pub content: String,
    pub kind: MsgKind,
    /// 内联按钮（按行分组）。
    pub buttons: Vec<Vec<Button>>,
    /// 是否以折叠形式展示（用于冗长内容）。
    pub fold: bool,
    /// 存活秒数，到期后自动删除；`None` 表示保留。
    pub ttl: Option<u64>,
}

impl OutboundMessage {
    /// 创建一条文本消息。
    pub fn text(chat_id: impl Into<ChatId>, text: &str) -> Self {
        Self {
            chat_id: chat_id.into(),
            content: text.into(),
            kind: MsgKind::Text,
            buttons: Vec::new(),
            fold: false,
            ttl: None,
        }
    }

    /// 设置消息用途。
    pub fn kind(mut self, kind: MsgKind) -> Self {
        self.kind = kind;
        self
    }

    /// 设置内联按钮。
    pub fn buttons(mut self, buttons: Vec<Vec<Button>>) -> Self {
        self.buttons = buttons;
        self
    }

    /// 以折叠形式展示。
    pub fn fold(mut self) -> Self {
        self.fold = true;
        self
    }

    /// 设置存活秒数。
    pub fn ttl(mut self, secs: u64) -> Self {
        self.ttl = Some(secs);
        self
    }
}

/// 消息平台。
///
/// 实现者只负责「收发消息」与「格式转换」，不包含业务逻辑。
#[async_trait]
pub trait Channel: Send + Sync + 'static {
    /// 启动前初始化（注册命令等），默认无操作。
    async fn init(&self) -> Result<()> {
        Ok(())
    }

    /// 启动接收循环：持续拉取消息并推入 `tx`。
    async fn run(&self, tx: mpsc::Sender<InboundMessage>) -> Result<()>;

    /// 当前会话是不是「话题」会话（论坛模式下每个话题独立成为会话）。
    ///
    /// 默认按会话键里有没有话题后缀判断；平台有自己的判断方式时可以覆盖。
    fn is_topic(&self, chat_id: &str) -> bool {
        chat_id.contains(':')
    }

    /// 删除对话对应的话题（含话题内全部消息）。
    ///
    /// 平台不支持话题时返回错误；调用方只在 [`Channel::is_topic`] 为真时调用，
    /// 否则就是在发一个注定失败的请求。
    async fn delete_topic(&self, _chat_id: &str) -> Result<()> {
        bail!("当前平台不支持话题")
    }

    /// 在支持话题（Threaded Mode）的平台创建新话题，返回新会话键。
    ///
    /// `Ok(None)` 表示这个聊天不支持话题（普通群聊 / 私聊），调用方退化为
    /// 重置当前对话；`Err` 表示真的出了故障（网络、权限），此时**不能**
    /// 当成「不支持」去清用户历史。
    async fn create_topic(&self, _chat_id: &str, _name: &str) -> Result<Option<ChatId>> {
        Ok(None)
    }

    /// 发送消息，返回其 ID。
    async fn send(&self, msg: OutboundMessage) -> Result<MsgId>;

    /// 删除消息。
    async fn delete(&self, chat_id: &str, id: &str) -> Result<()>;

    /// 编辑已发送的文本消息（不支持时返回错误，调用方自行退化为新消息）。
    async fn edit(&self, _msg: &OutboundMessage, _id: &MsgId) -> Result<()> {
        bail!("当前平台不支持编辑消息")
    }

    /// 回应按钮回调：消除客户端 loading；`text` 非空时在顶部提示一句。
    ///
    /// 一条回调只能回应一次，业务层拿到回调后应尽快调用。
    async fn ack(&self, _callback_id: &str, _text: &str) -> Result<()> {
        Ok(())
    }

    /// 在指定秒数后删除消息（用于"结果展示 N 秒后消失"）。
    async fn delete_later(&self, _chat_id: &str, _id: &MsgId, _secs: u64) -> Result<()> {
        bail!("当前平台不支持延迟删除")
    }

    /// 是否为白名单用户（支持配置多个）。
    fn is_allowed(&self, user_id: &str) -> bool;
}
