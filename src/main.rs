mod channel;
mod command_spec;
mod config;
mod core;
mod log;
mod service;
mod tool;
mod util;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use channel::{Channel, InboundMessage, MsgKind, OutboundMessage, telegram};
use core::{agent, command, session};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 已经回复过 id 的白名单外用户：只提示一次，避免被刷屏限流。
static REPLIED_OUTSIDERS: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// 后台发一条消息：分发循环不能等网络请求，
/// 否则一个会话发送卡住（或队列满）会让所有会话都停摆。
fn send_bg(channel: Arc<dyn Channel>, msg: OutboundMessage) {
    tokio::spawn(async move {
        if let Err(e) = channel.send(msg).await {
            log::warn("tg", format!("发送消息失败：{e}"));
        }
    });
}

/// 解析斜杠指令名：`/status@mybot 参数` → `status`。
///
/// 用完整词匹配而不是 `starts_with`：否则 `/status2`、`/news` 会被当成指令吞掉，
/// 既不回执也不进模型。
fn command_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('/')?;
    let name = rest.split_whitespace().next()?;
    let name = name.split('@').next().unwrap_or_default();
    (!name.is_empty()).then_some(name)
}

/// 去掉指令的 `@botname` 后缀：群组里从指令菜单点选时 Telegram 会自动带上它。
///
/// 下游用完整文本做精确比较（`/status`、`/compact`…），不归一化的话
/// 带后缀的指令会被当成未知指令或普通消息。
fn normalize_command(text: &str) -> String {
    let Some(rest) = text.strip_prefix('/') else {
        return text.to_string();
    };
    let (head, tail) = match rest.split_once(char::is_whitespace) {
        Some((head, tail)) => (head, Some(tail)),
        None => (rest, None),
    };
    let name = head.split('@').next().unwrap_or(head);
    // 参数整体 trim：Telegram 客户端点选指令会带上尾随空格，
    // 留下 "/stop " 这种形式会让下游的精确比较全部落空
    match tail.map(str::trim).filter(|tail| !tail.is_empty()) {
        Some(tail) => format!("/{name} {tail}"),
        None => format!("/{name}"),
    }
}

/// 一个会话正在运行的对话任务。
struct RunningTask {
    handle: JoinHandle<()>,
    /// 对话进行中注入新消息的通道。
    ///
    /// 用无界通道：分发循环里发消息不能 await（队列满时会卡住所有会话），
    /// 而消息是由人发的，不存在把内存刷爆的风险。
    input: mpsc::UnboundedSender<String>,
    /// 中止当前工具调用用的令牌（可替换）。
    cancel: Arc<Mutex<CancellationToken>>,
    /// 正在执行的工具数量。
    active: Arc<AtomicUsize>,
}

/// 中止会话正在执行的工具调用，返回给用户的提示。
///
/// 只取消「当前这一代」令牌，随后立刻换新令牌，所以后续工具调用不受影响；
/// 已转入后台的任务完全不在这个范围内。
async fn stop_tools(tasks: &HashMap<String, RunningTask>, chat_id: &str) -> &'static str {
    match tasks.get(chat_id) {
        Some(task) if task.active.load(Ordering::SeqCst) > 0 => {
            let mut guard = task.cancel.lock().await;
            guard.cancel();
            *guard = CancellationToken::new();
            "🛑 已中止当前工具调用"
        }
        Some(_) => "⚠️ 当前没有正在执行的工具调用",
        None => "⚠️ 当前没有正在运行的任务",
    }
}

/// 为一个会话启动对话任务。
fn spawn_task(channel: Arc<dyn Channel>, chat_id: String, content: String) -> RunningTask {
    let (tx, rx_chat) = mpsc::unbounded_channel::<String>();
    let cancel = Arc::new(Mutex::new(CancellationToken::new()));
    let active = Arc::new(AtomicUsize::new(0));

    let task_channel = channel.clone();
    let task_chat_id = chat_id.clone();
    let task_cancel = cancel.clone();
    let task_active = active.clone();
    let handle = tokio::spawn(async move {
        if let Err(e) = agent::main(
            task_channel.clone(),
            task_chat_id.clone(),
            &content,
            rx_chat,
            task_cancel,
            task_active,
        )
        .await
        {
            log::error(
                "agent",
                format!("{} 任务失败：{e}", log::chat(&task_chat_id)),
            );
            let _ = task_channel
                .send(
                    OutboundMessage::text(task_chat_id, &format!("对话失败: {e}"))
                        .kind(MsgKind::Plain),
                )
                .await;
        }
    });

    RunningTask {
        handle,
        input: tx,
        cancel,
        active,
    }
}

/// 分发收到的消息：白名单校验 + 斜杠指令 + 按会话调度。
///
/// 会话键为 `chat_id` 或 `chat_id:thread_id`（Telegram 话题），
/// 每个会话各自运行一个对话任务，话题之间互不干扰。
/// 同一会话任务运行期间再收到消息，则通过通道注入，
/// 由对话循环在下一轮请求前合并处理（实现「打断」效果）。
async fn handle_msg(channel: Arc<dyn Channel>, mut rx: mpsc::Receiver<InboundMessage>) {
    let mut tasks: HashMap<String, RunningTask> = HashMap::new();

    while let Some(msg) = rx.recv().await {
        let chat_id = msg.chat_id.clone();
        let chat = log::chat(&chat_id);
        let what = match &msg.callback {
            Some(callback) => format!("⚙ {}", callback.data),
            None => format!("↓ {}", log::preview(&msg.content, 80)),
        };
        log::info("tg", format!("{chat} {what}"));

        // 白名单校验（服务消息、回调不回复，避免刷屏）
        if !channel.is_allowed(&msg.user_id) {
            // 回调必须回一次，否则客户端按钮永远转圈（这条不涉及聊天内容）
            if let Some(callback) = &msg.callback {
                let _ = channel.ack(&callback.id, "").await;
                continue;
            }
            if msg.content.is_empty() {
                continue;
            }
            log::warn("tg", format!("{chat} 白名单外用户 {} 被拒绝", msg.user_id));
            // 第一次告诉对方 id（方便加白名单），之后不再回复：
            // 无节制回复陌生人会被刷屏限流，白名单用户一起遭殃
            let first_time = REPLIED_OUTSIDERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(msg.user_id.clone());
            if first_time {
                send_bg(
                    channel.clone(),
                    OutboundMessage::text(
                        chat_id,
                        &format!("不在白名单，您的id：\n      {}", msg.user_id),
                    )
                    .kind(MsgKind::Plain),
                );
            }
            continue;
        }

        // 话题标题（用户新建/改名话题时由服务消息下发）
        if let Some(name) = &msg.topic_name
            && let Err(e) = session::set_title(&chat_id, name)
        {
            log::error("session", format!("记录话题标题失败：{e}"));
        }

        // 按钮回调交给指令模块（也走后台：回调里可能要发消息，
        // 不能在分发循环里等网络）
        if let Some(callback) = msg.callback.clone() {
            let channel = channel.clone();
            let chat_id = chat_id.clone();
            tokio::spawn(async move {
                if let Err(e) = command::deal_callback(channel.clone(), &chat_id, &callback).await {
                    log::error("cmd", format!("处理回调失败：{e}"));
                    // 只在出错时兜底回应；正常路径各分支已各自 ack，
                    // 重复回应会多打一次必然失败的 API 调用
                    let _ = channel.ack(&callback.id, "").await;
                }
            });
            continue;
        }

        // 只有纯附件、没有文字的消息也要处理
        if msg.content.is_empty() && msg.files.is_empty() {
            continue;
        }

        // 指令统一按去掉 `@botname` 的形式判断与分发
        let cmd_text = normalize_command(&msg.content);
        let spec = command_name(&cmd_text).and_then(command_spec::find);

        if let Some(spec) = spec {
            // 分发层自己处理的指令（目前只有 /stop）
            if spec.in_dispatch {
                let text = stop_tools(&tasks, &chat_id).await;
                log::info("cmd", format!("{chat} /{} {text}", spec.name));
                send_bg(channel.clone(), OutboundMessage::text(chat_id, text));
                continue;
            }

            // 需要空闲的指令：对话还在输出时直接拒绝，否则结果会被它覆盖
            if spec.needs_idle
                && tasks
                    .get(&chat_id)
                    .is_some_and(|task| !task.handle.is_finished())
            {
                log::warn("cmd", format!("{chat} 对话仍在输出，丢弃 /{}", spec.name));
                send_bg(
                    channel.clone(),
                    OutboundMessage::text(
                        chat_id,
                        &format!("⏳ 当前对话仍在输出，已忽略 /{}", spec.name),
                    ),
                );
                continue;
            }

            // 会重置/删除当前会话的指令：先停掉本会话任务，避免旧历史被写回覆盖。
            // 话题模式下的 /new 是新建话题，不影响当前会话（见 Spec::resets_current）
            if spec.resets_current(channel.is_topic(&chat_id))
                && let Some(task) = tasks.remove(&chat_id)
            {
                log::info("cmd", format!("{chat} 重置对话，先中止运行中的任务"));
                task.cancel.lock().await.cancel();
                task.handle.abort();
            }

            log::info("cmd", format!("{chat} {cmd_text}"));
            let channel = channel.clone();
            let chat_id = chat_id.clone();
            let cmd = cmd_text.clone();
            tokio::spawn(async move {
                if let Err(e) = command::exec_cmd(channel.clone(), &chat_id, &cmd).await {
                    log::error("cmd", format!("{chat} 指令 {cmd} 失败：{e}"));
                    let _ = channel
                        .send(
                            OutboundMessage::text(chat_id, &format!("指令执行失败: {e}"))
                                .kind(MsgKind::Plain),
                        )
                        .await;
                }
            });
            continue;
        }

        // 清理该会话已结束的任务
        if tasks
            .get(&chat_id)
            .is_some_and(|task| task.handle.is_finished())
        {
            tasks.remove(&chat_id);
        }

        // 附件以 `[类型]路径` 附在用户消息后面，由模型自行决定怎么处理
        let mut content = msg.content;
        for file in &msg.files {
            if !content.is_empty() {
                content.push('\n');
            }
            // 路径来自文件名：去掉可能干扰结构的 `]`，并限制长度，
            // 避免提示注入把文件名拼成伪指令
            let safe_path: String = file.path.replace(']', "_").chars().take(200).collect();
            content.push_str(&format!("[{}]{}", file.kind, safe_path));
            log::info("tg", format!("{chat} 附件 [{}]{}", file.kind, file.path));
        }

        if let Some(task) = tasks.get(&chat_id) {
            log::info(
                "agent",
                format!("{chat} 追加 {}", log::preview(&content, 80)),
            );
            // 任务可能刚好在这一刻结束（rx 已析构）：这时不能把消息丢掉，
            // 它既不会进历史也不会得到回复，用户只会以为消息没发出去
            if task.input.send(content.clone()).is_ok() {
                continue;
            }
            log::warn(
                "agent",
                format!("{chat} 对话任务已结束，改为新建任务处理这条消息"),
            );
        }

        log::info(
            "agent",
            format!("{chat} 开始 {}", log::preview(&content, 80)),
        );
        tasks.insert(
            chat_id.clone(),
            spawn_task(channel.clone(), chat_id, content),
        );
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 安装模式：`qfclaw --systemd` 只按当前目录生成用户级 systemd 服务，
    // 生成完就退出，不启动对话循环（避免和已在运行的服务抢 Telegram 更新）
    if std::env::args().any(|arg| arg == "--systemd") {
        service::ensure();
        return Ok(());
    }

    std::fs::create_dir_all("workspace/")?;
    // 后续的相对路径（config / messages / workspace）都基于 workspace 目录
    std::env::set_current_dir("workspace/")?;
    // 清理上次运行遗留的临时任务目录（exec 用的是 ../qfclawtask，
    // 必须在 chdir 之后删，否则删错目录、真正残留的反而留着）
    let _ = std::fs::remove_dir_all("../qfclawtask");
    // 附件目录：每次启动清空，避免长期堆积
    let _ = std::fs::remove_dir_all("files");
    std::fs::create_dir_all("files")?;

    log::info(
        "main",
        format!(
            "qfclaw {} 启动，工作目录 {}",
            env!("CARGO_PKG_VERSION"),
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "?".to_string())
        ),
    );
    match config::ModelConfig::load() {
        Ok(cfg) => log::info(
            "main",
            format!(
                "模型 {} @ {}，推理 {}，上下文阈值 {} tokens",
                cfg.model_name, cfg.base_url, cfg.reasoning, cfg.context_window
            ),
        ),
        Err(e) => log::error("main", format!("读取模型配置失败：{e}")),
    }

    let channel: Arc<dyn Channel> = match telegram::TelegramChannel::new() {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            log::error("main", format!("初始化 Telegram 失败：{e}"));
            return Err(e);
        }
    };

    match channel.init().await {
        Ok(_) => log::info("main", "指令注册成功"),
        Err(e) => log::error("main", format!("指令注册失败：{e}")),
    }

    let (tx, rx) = mpsc::channel(32);

    let run_channel = channel.clone();
    let handle_updates = tokio::spawn(async move {
        if let Err(e) = run_channel.run(tx).await {
            log::error("tg", format!("接收循环退出：{e}"));
        }
    });
    let handle_messages = tokio::spawn(handle_msg(channel.clone(), rx));

    let _ = tokio::join!(handle_updates, handle_messages);
    // 接收循环或消息循环结束都说明服务已经不能工作：
    // 返回错误让进程以非 0 退出，交给 systemd 的 Restart=on-failure 拉起
    anyhow::bail!("消息循环已结束")
}
