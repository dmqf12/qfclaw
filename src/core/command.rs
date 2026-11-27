//! 斜杠指令与按钮回调处理。
//!
//! 指令名与调度属性在 [`crate::command_spec`] 里，这里只负责实现。
//! 每个指令一个函数，`exec_cmd` 只做分发。

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::json;

use crate::channel::*;
use crate::config::ModelConfig;
use crate::core::compact;
use crate::core::session;
use crate::core::subagent;
use crate::log;

/// 发送一条纯文本消息（不解析 Markdown）。
async fn reply(channel: &Arc<dyn Channel>, chat_id: &str, text: &str) -> Result<MsgId> {
    channel
        .send(OutboundMessage::text(chat_id.to_string(), text).kind(MsgKind::Plain))
        .await
}

/// 拆成 `(指令名, 参数)`：`/context 200000` → `("context", "200000")`。
fn split_command(text: &str) -> (&str, &str) {
    let rest = text.strip_prefix('/').unwrap_or(text);
    match rest.split_once(char::is_whitespace) {
        Some((name, arg)) => (name, arg.trim()),
        None => (rest, ""),
    }
}

/// 执行一条斜杠指令。
pub async fn exec_cmd(channel: Arc<dyn Channel>, chat_id: &str, cmd_text: &str) -> Result<()> {
    let (name, arg) = split_command(cmd_text);
    match name {
        "new" => new_chat(channel, chat_id, arg).await,
        "clear" => clear_chat(channel, chat_id).await,
        "compact" => compact_chat(channel, chat_id).await,
        "restart" => restart(channel, chat_id).await,
        "status" => show_status(channel, chat_id).await,
        "reasoning" => show_reasoning_menu(channel, chat_id).await,
        "context" => context_cmd(channel, chat_id, arg).await,
        "extra" => extra_cmd(channel, chat_id, arg).await,
        // 分发层按指令表过滤过，走到这里说明表和实现不同步
        other => {
            log::error("cmd", format!("未实现的指令：/{other}"));
            reply(&channel, chat_id, "❓ 这条指令还没实现").await?;
            Ok(())
        }
    }
}

/// `/new [标题]`：话题会话新建话题，其它会话重置当前对话。
async fn new_chat(channel: Arc<dyn Channel>, chat_id: &str, title: &str) -> Result<()> {
    // 私聊 / 普通群聊没有「新建话题」这回事：直接重置，不发注定失败的请求
    if !channel.is_topic(chat_id) {
        reset_chat(chat_id).await?;
        reply(&channel, chat_id, "✅ 新对话已开始").await?;
        return Ok(());
    }
    let title = if title.is_empty() { "新对话" } else { title };
    match channel.create_topic(chat_id, title).await {
        // 新话题的历史天然是空的，只需记下标题
        Ok(Some(new_chat)) => {
            session::set_title(&new_chat, title)?;
            log::info(
                "cmd",
                format!("{} 新建话题 {new_chat}「{title}」", log::chat(chat_id)),
            );
            channel
                .send(OutboundMessage::text(new_chat, "✅ 新对话已开始"))
                .await?;
            Ok(())
        }
        // 这个聊天不支持话题：退化成重置当前对话
        Ok(None) => {
            reset_chat(chat_id).await?;
            reply(&channel, chat_id, "✅ 新对话已开始").await?;
            Ok(())
        }
        // 真故障（网络、权限）：历史保持不动，只报错
        Err(e) => {
            log::error("cmd", format!("{} 新建话题失败：{e}", log::chat(chat_id)));
            reply(
                &channel,
                chat_id,
                &format!("❌ 新建对话失败（历史未清空）：{e}"),
            )
            .await?;
            Ok(())
        }
    }
}

/// 重置当前对话：先停掉子代理（否则它们会把历史写回来），再清空。
async fn reset_chat(chat_id: &str) -> Result<()> {
    subagent::kill_chat(chat_id).await;
    let lock = session::chat_lock(chat_id).await;
    let _guard = lock.lock_owned().await;
    session::reset(chat_id)
}

/// `/clear`：归档并删除当前对话，话题会话连同话题一起删除。
async fn clear_chat(channel: Arc<dyn Channel>, chat_id: &str) -> Result<()> {
    let killed = subagent::kill_chat(chat_id).await;
    if killed > 0 {
        log::info(
            "cmd",
            format!(
                "{} /clear 结束 {killed} 个运行中的子代理",
                log::chat(chat_id)
            ),
        );
    }
    {
        let lock = session::chat_lock(chat_id).await;
        let _guard = lock.lock_owned().await;
        session::clear(chat_id)?;
    }
    log::info("cmd", format!("{} 对话已归档", log::chat(chat_id)));
    // 话题删掉后就没法再往里发消息了，只有没删（不支持话题或失败）才回执
    if !channel.is_topic(chat_id) || channel.delete_topic(chat_id).await.is_err() {
        reply(&channel, chat_id, "🧹 当前对话已清除").await?;
    }
    Ok(())
}

/// `/compact`：把历史总结进记忆，消息只留最近一段。
async fn compact_chat(channel: Arc<dyn Channel>, chat_id: &str) -> Result<()> {
    // 已是最小状态时不必再调模型
    let (_, used) = session::status(chat_id);
    if used == 0 && session::load_history(chat_id)?.len() <= 1 {
        log::info(
            "cmd",
            format!("{} 上下文已是最小，跳过压缩", log::chat(chat_id)),
        );
        reply(&channel, chat_id, "🗜 当前上下文已是最小，无需压缩").await?;
        return Ok(());
    }
    // 压缩要调用一次模型，可能几十秒，先回执避免用户以为没反应
    let notice = reply(&channel, chat_id, "🗜 正在压缩上下文…").await.ok();
    let result = compact::compact(chat_id).await;
    if let Some(id) = &notice {
        let _ = channel.delete(chat_id, id).await;
    }
    let report = result?;
    log::info("cmd", format!("{} 手动压缩", log::chat(chat_id)));
    reply(
        &channel,
        chat_id,
        &format!(
            "🗜 压缩完成\n消息：{} → {} 条\n记忆：{} 字\n压缩前上下文：{:.1}K tokens",
            report.before_messages,
            report.after_messages,
            report.memory_chars,
            report.before_tokens as f64 / 1000.0
        ),
    )
    .await?;
    Ok(())
}

/// `/restart`：重启 systemd 服务。
async fn restart(channel: Arc<dyn Channel>, chat_id: &str) -> Result<()> {
    log::info("cmd", format!("{} 请求重启服务", log::chat(chat_id)));
    let _ = channel
        .send(OutboundMessage::text(chat_id.to_string(), "🔄重启中").ttl(3))
        .await;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let output = Command::new("bash")
        .arg("-c")
        .arg("systemctl --user restart qfclaw")
        .output()
        .map_err(|e| anyhow!("重启失败: {e}"))?;
    log::info(
        "cmd",
        format!(
            "systemctl restart 退出码 {:?}：{}",
            output.status.code(),
            log::preview(&String::from_utf8_lossy(&output.stderr), 200)
        ),
    );
    // 容器 / 无 user bus / 自定义 unit 名时重启会失败，必须告诉用户，
    // 否则只看到「🔄重启中」，进程其实没动
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        reply(
            &channel,
            chat_id,
            &format!(
                "❌ 重启失败（退出码 {:?}）：{}",
                output.status.code(),
                log::preview(stderr.trim(), 300)
            ),
        )
        .await?;
    }
    Ok(())
}

/// `/status`：话题 ID、标题与上下文用量。
async fn show_status(channel: Arc<dyn Channel>, chat_id: &str) -> Result<()> {
    let (title, used) = session::status(chat_id);
    let title = if title.is_empty() {
        "（无标题）"
    } else {
        &title
    };
    // 分母取本话题生效的阈值；读不到配置时只显示已用量，不编造上限
    let window = compact::effective_context_window(chat_id);
    let text = if window > 0 {
        format!(
            "🆔 {chat_id}\n🏷 {title}\n📚 Context: {}/{} ({:.1}%)",
            human_tokens(used),
            human_tokens(window),
            used as f64 / window as f64 * 100.0
        )
    } else {
        format!(
            "🆔 {chat_id}\n🏷 {title}\n📚 Context: {}",
            human_tokens(used)
        )
    };
    log::info("cmd", format!("{} /status {used}", log::chat(chat_id)));
    reply(&channel, chat_id, &text).await?;
    Ok(())
}

/// `/reasoning`：选择推理显示的按钮菜单。
async fn show_reasoning_menu(channel: Arc<dyn Channel>, chat_id: &str) -> Result<()> {
    let keyboard = vec![
        vec![
            Button::new("隐藏", "reasoning_set_draft"),
            Button::new("关闭", "reasoning_disabled"),
        ],
        vec![Button::new("折叠", "reasoning_set_fold")],
    ];
    channel
        .send(OutboundMessage::text(chat_id.to_string(), "是否显示推理过程").buttons(keyboard))
        .await?;
    Ok(())
}

/// `/context [tokens]`：省略参数弹按钮菜单，带数字时直接设置。
async fn context_cmd(channel: Arc<dyn Channel>, chat_id: &str, arg: &str) -> Result<()> {
    if arg.is_empty() {
        let (text, keyboard) = context_menu(chat_id);
        channel
            .send(OutboundMessage::text(chat_id.to_string(), &text).buttons(keyboard))
            .await?;
        return Ok(());
    }
    match arg.parse::<u64>() {
        Ok(value) if (1..=session::MAX_CONTEXT_WINDOW).contains(&value) => {
            save_context_window(chat_id, value)?;
            reply(
                &channel,
                chat_id,
                &format!("📏 上下文窗口已设为 {}", human_tokens(value)),
            )
            .await?;
        }
        _ => {
            reply(
                &channel,
                chat_id,
                &format!(
                    "❌ 用法：/context [tokens]，取值范围 1–{}",
                    session::MAX_CONTEXT_WINDOW
                ),
            )
            .await?;
        }
    }
    Ok(())
}

/// `/extra [on|off]`：开关 extra.md 提示词（按会话保存，默认关闭）。
async fn extra_cmd(channel: Arc<dyn Channel>, chat_id: &str, arg: &str) -> Result<()> {
    match arg {
        "" => {
            let text = format!(
                "🧩 extra.md 提示词：{}\n开启后本会话的系统提示会额外带上 config/extra.md",
                if session::extra_enabled(chat_id) {
                    "已开启"
                } else {
                    "已关闭（默认）"
                }
            );
            let keyboard = vec![vec![
                Button::new("开启", "extra_on"),
                Button::new("关闭", "extra_off"),
            ]];
            channel
                .send(OutboundMessage::text(chat_id.to_string(), &text).buttons(keyboard))
                .await?;
        }
        "on" | "off" => {
            let on = arg == "on";
            session::set_extra(chat_id, on)?;
            reply(&channel, chat_id, &extra_reply(on)).await?;
        }
        _ => {
            reply(&channel, chat_id, "❌ 用法：/extra [on|off]").await?;
        }
    }
    Ok(())
}

/// 处理按钮回调。
pub async fn deal_callback(channel: Arc<dyn Channel>, chat_id: &str, cb: &Callback) -> Result<()> {
    let data = cb.data.as_str();

    // 一级按钮：展开二级选择（隐藏 / 折叠）
    if let Some(show) = data.strip_prefix("reasoning_set_") {
        // 只接受已知取值：拼进新按钮的 data 超过 64 字节会让发送失败
        if !matches!(show, "draft" | "fold") {
            let _ = channel.ack(&cb.id, "").await;
            return Ok(());
        }
        let _ = channel.ack(&cb.id, "").await;
        let keyboard = vec![vec![
            Button::new("开启", format!("reasoning_{show}_enabled")),
            Button::new("适应", format!("reasoning_{show}_adaptive")),
        ]];
        let _ = channel.delete(chat_id, &cb.msg_id).await;
        let _ = channel
            .send(OutboundMessage::text(chat_id.to_string(), "请选择推理模式").buttons(keyboard))
            .await;
        return Ok(());
    }

    // 上下文窗口按钮
    if let Some(value) = data.strip_prefix("context_set_") {
        let value = value.parse::<u64>().unwrap_or(0);
        if (1..=session::MAX_CONTEXT_WINDOW).contains(&value) {
            save_context_window(chat_id, value)?;
            let _ = channel.ack(&cb.id, "").await;
            // 先删按钮消息，再发结果
            let _ = channel.delete(chat_id, &cb.msg_id).await;
            let _ = channel
                .send(OutboundMessage::text(
                    chat_id.to_string(),
                    &format!("已设置 {}", human_tokens(value)),
                ))
                .await;
        } else {
            let _ = channel.ack(&cb.id, "无效的阈值").await;
        }
        return Ok(());
    }

    // 返回 `/context` 主菜单
    if data == "context_menu" {
        let _ = channel.ack(&cb.id, "").await;
        let (text, keyboard) = context_menu(chat_id);
        replace_menu(&channel, chat_id, &cb.msg_id, &text, keyboard).await;
        return Ok(());
    }

    // 展开全局阈值选择
    if data == "context_global" {
        let _ = channel.ack(&cb.id, "").await;
        let (text, keyboard) = context_global_menu();
        replace_menu(&channel, chat_id, &cb.msg_id, &text, keyboard).await;
        return Ok(());
    }

    // 写入全局默认阈值
    if let Some(value) = data.strip_prefix("context_gset_") {
        if let Ok(value) = value.parse::<u64>()
            && (1..=session::MAX_CONTEXT_WINDOW).contains(&value)
        {
            save_global_context_window(value)?;
            let _ = channel.ack(&cb.id, "").await;
            let _ = channel.delete(chat_id, &cb.msg_id).await;
            let _ = channel
                .send(OutboundMessage::text(
                    chat_id.to_string(),
                    &format!("全局默认已设置 {}", human_tokens(value)),
                ))
                .await;
        } else {
            let _ = channel.ack(&cb.id, "无效的阈值").await;
        }
        return Ok(());
    }

    // extra.md 提示词开关按钮
    if data == "extra_on" || data == "extra_off" {
        let on = data == "extra_on";
        let _ = channel.ack(&cb.id, "").await;
        session::set_extra(chat_id, on)?;
        let _ = channel.delete(chat_id, &cb.msg_id).await;
        let _ = channel
            .send(OutboundMessage::text(chat_id.to_string(), &extra_reply(on)).ttl(3))
            .await;
        return Ok(());
    }

    // 一级按钮：关闭推理
    if data == "reasoning_disabled" {
        let _ = channel.ack(&cb.id, "").await;
        save_reasoning("disabled", None)?;
        done(&channel, chat_id, &cb.msg_id).await;
        return Ok(());
    }

    // 二级按钮：reasoning_<显示方式>_<模式>
    if let Some((show, mode)) = parse_mode_button(data) {
        let _ = channel.ack(&cb.id, "").await;
        save_reasoning(mode, Some(show))?;
        done(&channel, chat_id, &cb.msg_id).await;
        return Ok(());
    }

    // 不认识的 data（旧消息上的按钮）：也要回一次，避免客户端一直转圈
    let _ = channel.ack(&cb.id, "").await;
    Ok(())
}

/// 原地替换菜单消息：编辑失败（消息太旧）时删除后重发。
async fn replace_menu(
    channel: &Arc<dyn Channel>,
    chat_id: &str,
    msg_id: &MsgId,
    text: &str,
    keyboard: Vec<Vec<Button>>,
) {
    let msg = OutboundMessage::text(chat_id.to_string(), text).buttons(keyboard);
    match channel.edit(&msg, msg_id).await {
        Ok(()) => {}
        // 内容完全一致时 Telegram 返回 not modified：这不是错误
        Err(e) if e.to_string().contains("not modified") => {}
        Err(_) => {
            let _ = channel.delete(chat_id, msg_id).await;
            let _ = channel.send(msg).await;
        }
    }
}

/// 上下文窗口档位按钮（两行三列），`prefix` 决定回调前缀：
/// 本话题用 `context_set_`，全局用 `context_gset_`。
fn context_buttons(prefix: &str) -> Vec<Vec<Button>> {
    let button = |n: u64| Button::new(human_tokens(n), format!("{prefix}{n}"));
    vec![
        vec![button(100_000), button(300_000), button(500_000)],
        vec![button(700_000), button(900_000), button(1_000_000)],
    ]
}

/// `/context` 主菜单：本话题阈值按钮 + 全局入口。
fn context_menu(chat_id: &str) -> (String, Vec<Vec<Button>>) {
    let global = ModelConfig::load().map(|c| c.context_window).unwrap_or(0);
    let own = session::context_window(chat_id);
    let current = if own > 0 { own } else { global };
    let mut keyboard = context_buttons("context_set_");
    keyboard.push(vec![Button::new("设置全局默认", "context_global")]);
    (
        format!("当前对话上下文窗口：{}", human_tokens(current)),
        keyboard,
    )
}

/// 全局默认阈值的选择菜单。
fn context_global_menu() -> (String, Vec<Vec<Button>>) {
    let global = ModelConfig::load().map(|c| c.context_window).unwrap_or(0);
    let mut keyboard = context_buttons("context_gset_");
    keyboard.push(vec![Button::new("返回", "context_menu")]);
    (format!("全局默认：{}", human_tokens(global)), keyboard)
}

/// extra.md 开关回执。
fn extra_reply(on: bool) -> String {
    if on {
        "🧩 extra.md 提示词已开启，下一条消息生效".to_string()
    } else {
        "🧩 extra.md 提示词已关闭，下一条消息生效".to_string()
    }
}

/// token 数的中文易读写法：18000 → `1.8万`，300000 → `30万`。
fn human_tokens(n: u64) -> String {
    if n < 10_000 {
        return n.to_string();
    }
    let text = format!("{:.1}", n as f64 / 10_000.0);
    format!("{}万", text.trim_end_matches(".0"))
}

/// 解析二级按钮数据，返回 `(显示方式, 推理模式)`。
///
/// 数据形如 `reasoning_draft_enabled`、`reasoning_fold_adaptive`。
fn parse_mode_button(data: &str) -> Option<(&str, &str)> {
    let (show, mode) = data.strip_prefix("reasoning_")?.split_once('_')?;
    let valid_show = matches!(show, "draft" | "fold");
    let valid_mode = matches!(mode, "enabled" | "adaptive");
    (valid_show && valid_mode).then_some((show, mode))
}

/// 回调处理完成：删除原消息并回执。
async fn done(channel: &Arc<dyn Channel>, chat_id: &str, msg_id: &MsgId) {
    let _ = channel.delete(chat_id, msg_id).await;
    let _ = channel
        .send(OutboundMessage::text(chat_id.to_string(), "✅操作成功").ttl(3))
        .await;
}

/// 写入推理配置（两个键一次写完，避免中途只写一半）。
fn save_reasoning(reasoning: &str, show: Option<&str>) -> Result<()> {
    let mut pairs = vec![("reasoning", json!(reasoning))];
    if let Some(show) = show {
        pairs.push(("show_reasoning", json!(show)));
    }
    crate::config::update_config(&pairs)?;
    log::info(
        "cmd",
        format!(
            "推理设置已保存：reasoning={reasoning} show={}",
            show.unwrap_or("不变")
        ),
    );
    Ok(())
}

/// 写入全局默认上下文阈值（models.json 的 `config.context_window`）。
fn save_global_context_window(tokens: u64) -> Result<()> {
    crate::config::update_config(&[("context_window", json!(tokens))])?;
    log::info("cmd", format!("全局上下文窗口阈值设为 {tokens} tokens"));
    Ok(())
}

/// 写入本话题的上下文压缩阈值（只影响当前话题，不改全局配置）。
fn save_context_window(chat: &str, tokens: u64) -> Result<()> {
    session::set_context_window(chat, tokens)?;
    log::info(
        "cmd",
        format!(
            "{} 上下文窗口阈值设为 {tokens} tokens（本话题）",
            log::chat(chat)
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_command;

    #[test]
    fn split_command_separates_name_and_argument() {
        assert_eq!(split_command("/context 200000"), ("context", "200000"));
        assert_eq!(split_command("/status"), ("status", ""));
        assert_eq!(
            split_command("/new 带 空格 的标题"),
            ("new", "带 空格 的标题")
        );
    }
}
