//! Telegram 平台实现。
//!
//! 负责把 Telegram update 转换成 [`InboundMessage`]，
//! 以及把 [`OutboundMessage`] 渲染成 Telegram 消息（含 MarkdownV2 折叠）。

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use super::{
    Button, Callback, Channel, InboundFile, InboundMessage, MsgId, MsgKind, OutboundMessage,
};
use crate::log;

/// 单条消息的分段阈值（UTF-16 码元），折叠与普通消息统一按此拆分。
const MAX_MESSAGE_UNITS: usize = 4000;
/// 模型用于显式切分超长回复的标记。
const CUT_TAG: &str = "<cut/>";

/// Telegram 按 UTF-16 码元计数（中文算 1，emoji 算 2）。
fn text_units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 按 `<cut/>` 与单条上限切分消息。
///
/// 优先使用模型给出的分段点；单段仍超限时按行、再按字符硬切。
/// 把文本渲染成若干条折叠消息：**先按 MarkdownV2 转义，再按码元切分**。
///
/// 折叠正文会膨胀（特殊字符前面加 `\`、每行行首加 `>`），
/// 所以必须用转义后的长度判断是否超限，否则实际发出的消息会超过 Telegram 上限。
fn fold_markdown_parts(text: &str, max: usize) -> Vec<String> {
    let collapsed = BLANK_LINES.replace_all(text, "\n");
    let escaped = escape_markdown_v2(&collapsed).replace('\n', "\n>");
    let shell = text_units("**>") + text_units("||");
    let mut blocks = Vec::new();
    let mut buf = String::new();
    let mut units = 0usize;
    let mut chars = escaped.chars().peekable();
    while let Some(c) = chars.next() {
        let mut piece = String::new();
        piece.push(c);
        let mut width = c.len_utf16();
        // 不要把 `\X` 拆到两段里，否则解析会错位
        if c == '\\'
            && let Some(next) = chars.next()
        {
            piece.push(next);
            width += next.len_utf16();
        }
        // 换行后面紧跟的 `>` 是渲染时注入的引用标记，必须跟换行留在同一段：
        // 拆开的话下一段会以 `>` 开头，渲染成嵌套引用，整条消息解析失败
        if c == '\n'
            && chars.peek() == Some(&'>')
            && let Some(next) = chars.next()
        {
            piece.push(next);
            width += next.len_utf16();
        }
        if units + width + shell > max && !buf.is_empty() {
            blocks.push(std::mem::take(&mut buf));
            units = 0;
        }
        buf.push_str(&piece);
        units += width;
    }
    if !buf.is_empty() {
        blocks.push(buf);
    }
    blocks
        .into_iter()
        .map(|block| format!("**>{block}||"))
        .collect()
}

fn split_message(text: &str, max: usize) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in text.split(CUT_TAG) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if text_units(part) <= max {
            parts.push(part.to_string());
            continue;
        }
        let mut buf = String::new();
        for line in part.split_inclusive('\n') {
            if !buf.is_empty() && text_units(&buf) + text_units(line) > max {
                parts.push(std::mem::take(&mut buf));
            }
            if text_units(line) > max {
                for ch in line.chars() {
                    if text_units(&buf) + ch.len_utf16() > max {
                        parts.push(std::mem::take(&mut buf));
                    }
                    buf.push(ch);
                }
            } else {
                buf.push_str(line);
            }
        }
        if !buf.is_empty() {
            parts.push(buf);
        }
    }
    // 全是空白（或只含 <cut/>）时退回原文：报"不能发送空消息"会让用户以为对话失败
    if parts.is_empty() && !text.is_empty() {
        parts.push(text.to_string());
    }
    parts
}

/// Telegram API 请求超时（上传大文件需要时间）。
const API_TIMEOUT_SECS: u64 = 180;

/// 附件保存目录（相对工作目录 workspace）。
const FILES_DIR: &str = "files";

/// 附件下载上限：Bot API 的 getFile 只能取 20MB 以内的文件。
const MAX_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;

/// 解析阶段拿到的附件信息，下载在接收循环里完成。
struct PendingFile {
    file_id: String,
    name: String,
    kind: &'static str,
}

/// 把会话键拆成 `(chat_id, 话题 ID)`。
///
/// 普通聊天直接用 `chat_id`；论坛话题（Threaded Mode）用 `chat_id:thread_id`。
fn split_chat(key: &str) -> (&str, Option<i64>) {
    match key.rsplit_once(':') {
        Some((chat, thread)) => match thread.parse::<i64>() {
            Ok(t) => (chat, Some(t)),
            Err(_) => (key, None),
        },
        None => (key, None),
    }
}

/// 由 `chat_id` 与话题 ID 组成会话键。
fn join_chat(chat_id: i64, thread: Option<i64>) -> String {
    match thread {
        Some(t) => format!("{chat_id}:{t}"),
        None => chat_id.to_string(),
    }
}

/// Telegram 平台。
pub struct TelegramChannel {
    token: String,
    base_url: String,
    /// 白名单用户 ID（可配置多个）。
    allow_user_ids: Vec<String>,
    client: Client,
}

/// Bot API 里可以安全重试的方法：重试不会产生重复消息。
fn is_idempotent(method: &str) -> bool {
    matches!(
        method,
        "getUpdates"
            | "getFile"
            | "editMessageText"
            | "deleteMessage"
            | "answerCallbackQuery"
            | "setMyCommands"
            | "sendChatAction"
    )
}

/// 包一层 reqwest 错误：它的 `Display` 带完整 URL，而 Bot API 的 URL 含 token，
/// 直接 `?` 上抛就会把 token 永久写进日志。
fn http_error(context: &str, e: reqwest::Error) -> anyhow::Error {
    anyhow!("{context}: {}", e.without_url())
}

impl TelegramChannel {
    pub fn new() -> Result<Self> {
        let json: Value = crate::util::read_json_section("../config/bot.json", "telegram")?;
        let token = json["token"].as_str().unwrap_or_default();
        if token.is_empty() {
            bail!("未找到token")
        }
        let allow_user_ids = parse_allow_ids(&json["allow_user_id"]);
        log::info(
            "tg",
            format!(
                "Telegram 初始化：bot_id={}，白名单 {} 个用户（{}）",
                // bot id 就是 token 冒号前那段，不必单独配置
                token.split(':').next().unwrap_or_default(),
                allow_user_ids.len(),
                allow_user_ids.join(",")
            ),
        );
        Ok(Self {
            token: token.to_string(),
            base_url: json["base_url"]
                .as_str()
                .unwrap_or("https://api.telegram.org/bot")
                .to_string(),
            allow_user_ids,
            // 统一超时：避免网络异常时请求永久挂起（上传大文件也需要时间）
            client: Client::builder()
                .timeout(Duration::from_secs(API_TIMEOUT_SECS))
                .build()
                .unwrap_or_else(|_| Client::new()),
        })
    }

    /// 调用 Bot API，成功时返回完整响应。
    ///
    /// 429 / 5xx 是临时故障（长回复连发分段时很容易触发限流），
    /// 退避后重试一次；否则 `send_parts` 会回滚已发出的分段，用户一条都收不到。
    async fn api(&self, method: &str, body: &Value) -> Result<Value> {
        let url = format!("{}{}/{}", self.base_url, self.token, method);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let resp = self
                .client
                .post(&url)
                .json(body)
                .send()
                .await
                .map_err(|e| http_error("请求 Telegram 失败", e))?;
            let status = resp.status();
            // 5xx 只对幂等方法重试：SendMessage 之类被网关重放过一次，
            // 再重试就会在聊天里留下两条一模一样的消息
            let retryable =
                status.as_u16() == 429 || (status.is_server_error() && is_idempotent(method));
            if retryable && attempt < 2 {
                log::warn("tg", format!("{method} 返回 HTTP {status}，2 秒后重试一次"));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let value: Value = resp
                .json()
                .await
                .map_err(|e| http_error("解析 Telegram 响应失败", e))?;
            if value["ok"].as_bool() == Some(true) {
                return Ok(value);
            }
            bail!("Telegram API {} 失败: {}", method, value)
        }
    }

    /// 文件下载 URL 前缀：`.../bot` → `.../file/bot`，其它形式按 `<base>/file` 推导。
    fn file_base(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        match base.strip_suffix("/bot") {
            Some(head) => format!("{head}/file/bot"),
            // 自建 API 常把 base_url 配到根路径（不带 /bot）
            None => format!("{base}/file"),
        }
    }

    /// 下载一个附件到 `files/`，返回相对工作目录的路径。
    ///
    /// 超过 20MB 的文件 Bot API 不给下载，直接报错让用户知道。
    async fn download(&self, file: &PendingFile, stem: &str) -> Result<InboundFile> {
        let resp = self
            .api("getFile", &json!({ "file_id": file.file_id }))
            .await?;
        let remote = resp["result"]["file_path"]
            .as_str()
            .ok_or_else(|| anyhow!("getFile 未返回 file_path"))?;

        let url = format!("{}{}/{}", self.file_base(), self.token, remote);
        let mut resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| http_error("下载文件失败", e))?;
        if !resp.status().is_success() {
            bail!("下载失败：HTTP {}", resp.status());
        }

        tokio::fs::create_dir_all(FILES_DIR).await?;
        let dest = format!("{FILES_DIR}/{stem}-{}", sanitize_name(&file.name));
        let mut out = tokio::fs::File::create(&dest).await?;
        // 分块写盘：避免大文件整个读进内存
        let written = async {
            let mut written: u64 = 0;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| http_error("读取下载数据失败", e))?
            {
                written += chunk.len() as u64;
                if written > MAX_DOWNLOAD_BYTES {
                    bail!("文件超过 20MB，Telegram 不允许机器人下载");
                }
                out.write_all(&chunk).await?;
            }
            Ok::<u64, anyhow::Error>(written)
        }
        .await;
        if let Err(e) = written {
            // 中途失败要删掉半截文件，否则 files/ 下会留下"看起来有效"的残文件
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(e);
        }
        Ok(InboundFile {
            path: dest,
            kind: file.kind.to_string(),
        })
    }

    /// 上传本地文件并发送，返回消息 ID。
    ///
    /// `key` 为会话键；话题模式下会把文件发到对应话题。
    ///
    /// 按扩展名自动选择接口：图片走 `sendPhoto`、动图走 `sendAnimation`、
    /// 视频走 `sendVideo`、音频走 `sendAudio`，其余走 `sendDocument`。
    /// 发送前校验体积：图片上限 10MB，其余 50MB。
    ///
    /// 会缓存文件的 `file_id`（见 [`FILE_ID_PATH`]）：内容哈希未变时直接复用
    /// `file_id` 发送，免去重复上传；新上传的 `file_id` 在后台异步落盘。
    pub async fn send_file(&self, key: &str, path: &str) -> Result<MsgId> {
        // 路径由模型给出：挡住明显的配置/密钥文件，
        // 避免提示注入下把 token、私钥原样发到聊天里
        if crate::util::denied_path(path) {
            bail!("拒绝发送敏感路径: {path}");
        }
        let (chat_id, thread) = split_chat(key);
        let (method, field) = media_method(path);
        let size = tokio::fs::metadata(path).await?.len();
        if size == 0 {
            bail!("文件为空: {}", path);
        }
        let limit = if method == "sendPhoto" {
            PHOTO_MAX_BYTES
        } else {
            FILE_MAX_BYTES
        };
        if size > limit {
            bail!("文件过大: {} 字节（{} 上限 {} 字节）", size, method, limit);
        }
        let data = tokio::fs::read(path).await?;
        let hash = hash_bytes(&data);

        // 命中缓存：直接拿 file_id 发送，省掉一次上传。
        if let Some(file_id) = cached_file_id(path, &hash).await {
            log::info(
                "tg",
                format!("{} ↑ 文件 {path} {size}B {method} 缓存", log::chat(key)),
            );
            let mut body = serde_json::Map::new();
            body.insert("chat_id".into(), json!(chat_id));
            body.insert(field.into(), json!(file_id));
            if let Some(t) = thread {
                body.insert("message_thread_id".into(), json!(t));
            }
            let value = self.api(method, &Value::Object(body)).await?;
            return msg_id(&value);
        }

        let file_name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        log::info(
            "tg",
            format!("{} ↑ 文件 {path} {size}B {method} 上传", log::chat(key)),
        );
        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(
                field,
                reqwest::multipart::Part::bytes(data).file_name(file_name),
            );
        if let Some(t) = thread {
            form = form.text("message_thread_id", t.to_string());
        }
        let url = format!("{}{}/{}", self.base_url, self.token, method);
        let value: Value = self
            .client
            .post(url)
            .multipart(form)
            .send()
            .await
            .map_err(|e| http_error("上传文件失败", e))?
            .json()
            .await
            .map_err(|e| http_error("解析上传响应失败", e))?;
        if value["ok"].as_bool() != Some(true) {
            bail!("Telegram {} 失败: {}", method, value)
        }
        // 新 file_id 后台落盘，不阻塞发送。
        if let Some(file_id) = extract_file_id(&value, field) {
            let (path, hash) = (path.to_string(), hash);
            tokio::spawn(async move { save_file_id(path, hash, file_id).await });
        }
        msg_id(&value)
    }

    /// 发送单条文本（调用方保证长度不超限）。
    ///
    /// Markdown 解析失败时自动降级为纯文本重发。
    async fn send_text(
        &self,
        msg: &OutboundMessage,
        text: &str,
        with_buttons: bool,
    ) -> Result<MsgId> {
        let (chat_id, thread) = split_chat(&msg.chat_id);
        let mut body = json!({ "chat_id": chat_id, "text": text });
        if let Some(t) = thread {
            body["message_thread_id"] = json!(t);
        }
        if msg.fold {
            // 调用方（`send`）已按 `fold_markdown_parts` 渲染好，这里不再转义
            body["text"] = json!(text);
            body["parse_mode"] = json!("MarkdownV2");
        } else if msg.kind == MsgKind::Text && (msg.buttons.is_empty() || !with_buttons) {
            // 只有真正带键盘的那一段才跳过 Markdown（解析失败会连带丢键盘）；
            // 多段消息的前面几段没有键盘，照常解析
            body["parse_mode"] = json!("Markdown");
        }
        if with_buttons && !msg.buttons.is_empty() {
            body["reply_markup"] = json!({ "inline_keyboard": buttons_json(&msg.buttons) });
        }
        let resp = match self.api("SendMessage", &body).await {
            Ok(r) => r,
            Err(e) => {
                // 折叠消息的正文是转义后的串：这里降级会把满屏反斜杠发给用户，
                // 交给 send() 回滚后用原文按纯文本重发
                if e.to_string().contains("parse") && !msg.fold {
                    // 空字符串也会被部分 API 当成非法 parse_mode，直接移除字段
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("parse_mode");
                    }
                    self.api("SendMessage", &body).await?
                } else {
                    bail!(e)
                }
            }
        };
        let id = msg_id(&resp)?;
        if let Some(ttl) = msg.ttl {
            self.delete_after(&msg.chat_id, &id, ttl);
        }
        Ok(id)
    }

    /// 延迟删除消息。`key` 为会话键，删除时只取 `chat_id`。
    fn delete_after(&self, key: &str, msg_id: &str, secs: u64) {
        let client = self.client.clone();
        let url = format!("{}{}/deleteMessage", self.base_url, self.token);
        let chat_id = split_chat(key).0.to_string();
        let msg_id = msg_id.to_string();
        // 分段消息要把前面的分段一起删，否则会残留
        let parts_key = format!("{key}|{msg_id}");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            // 分段记录可能来自更早的发送（消息被编辑过），这里保证目标 id 一定在列表里
            let mut ids = match PARTS.lock().await.remove(&parts_key) {
                Some((ids, _)) => ids,
                None => Vec::new(),
            };
            if !ids.contains(&msg_id) {
                ids.push(msg_id);
            }
            for id in ids {
                let _ = client
                    .post(&url)
                    .json(&json!({ "chat_id": chat_id, "message_id": id }))
                    .send()
                    .await;
            }
        });
    }
    /// 依次发送各分段（按钮只挂最后一段），任一段失败就回滚已发出的部分。
    async fn send_parts(
        &self,
        msg: &OutboundMessage,
        parts: &[String],
        last: &str,
    ) -> Result<Vec<MsgId>> {
        let mut ids = Vec::with_capacity(parts.len() + 1);
        for part in parts {
            match self.send_text(msg, part, false).await {
                Ok(id) => ids.push(id),
                Err(e) => {
                    self.rollback(msg, &ids).await;
                    return Err(e);
                }
            }
        }
        match self.send_text(msg, last, true).await {
            Ok(id) => ids.push(id),
            Err(e) => {
                self.rollback(msg, &ids).await;
                return Err(e);
            }
        }
        Ok(ids)
    }

    /// 纯文本重发：不解析 Markdown、不折叠。
    async fn send_plain(&self, msg: &OutboundMessage) -> Result<MsgId> {
        let parts = split_message(&msg.content, MAX_MESSAGE_UNITS);
        let last = parts
            .last()
            .cloned()
            .ok_or_else(|| anyhow!("不能发送空消息"))?;
        let heads = &parts[..parts.len().saturating_sub(1)];
        let mut ids: Vec<MsgId> = Vec::with_capacity(parts.len());
        for part in heads {
            match self.send_plain_text(msg, part, false).await {
                Ok(id) => ids.push(id),
                Err(e) => {
                    self.rollback(msg, &ids).await;
                    return Err(e);
                }
            }
        }
        match self.send_plain_text(msg, &last, true).await {
            Ok(id) => ids.push(id),
            Err(e) => {
                self.rollback(msg, &ids).await;
                return Err(e);
            }
        }
        let last_id = ids.last().cloned().unwrap_or_default();
        self.register_parts(&msg.chat_id, &ids).await;
        Ok(last_id)
    }

    /// 不转义、不带 parse_mode 的单条发送。
    async fn send_plain_text(
        &self,
        msg: &OutboundMessage,
        text: &str,
        with_buttons: bool,
    ) -> Result<MsgId> {
        let (chat_id, thread) = split_chat(&msg.chat_id);
        let mut body = json!({ "chat_id": chat_id, "text": text });
        if let Some(t) = thread {
            body["message_thread_id"] = json!(t);
        }
        if with_buttons && !msg.buttons.is_empty() {
            body["reply_markup"] = json!({ "inline_keyboard": buttons_json(&msg.buttons) });
        }
        let resp = self.api("SendMessage", &body).await?;
        let id = msg_id(&resp)?;
        if let Some(ttl) = msg.ttl {
            self.delete_after(&msg.chat_id, &id, ttl);
        }
        Ok(id)
    }

    /// 删除已发出的分段，个别失败不影响错误返回。
    async fn rollback(&self, msg: &OutboundMessage, ids: &[MsgId]) {
        for id in ids {
            let _ = self.delete(&msg.chat_id, id).await;
        }
    }

    /// 登记分段：删除最后一段时，前面的分段要一起删。
    async fn register_parts(&self, chat_id: &str, ids: &[MsgId]) {
        if ids.len() <= 1 {
            return;
        }
        let key = format!("{chat_id}|{}", ids.last().cloned().unwrap_or_default());
        let mut map = PARTS.lock().await;
        // 惰性淘汰：超过保留时长的条目在下次登记时清掉，避免表无限增长
        map.retain(|_, (_, at)| at.elapsed() < PARTS_TTL);
        map.insert(key, (ids.to_vec(), std::time::Instant::now()));
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    async fn init(&self) -> Result<()> {
        // 菜单直接从指令表生成：新增指令只改 command_spec 一处
        let commands: Vec<Value> = crate::command_spec::SPECS
            .iter()
            .map(|spec| json!({ "command": spec.name, "description": spec.desc }))
            .collect();
        self.api("setMyCommands", &json!({ "commands": commands }))
            .await?;
        Ok(())
    }

    async fn run(&self, tx: mpsc::Sender<InboundMessage>) -> Result<()> {
        let mut offset: i64 = 1;
        // 网络故障时的退避秒数：从 1 秒翻倍到 30 秒，成功后重置
        let mut backoff_secs: u64 = 1;
        loop {
            let url = format!(
                "{}{}/getUpdates?limit=10&offset={}&timeout=60",
                self.base_url, self.token, offset
            );
            let wait = match self
                .client
                .get(&url)
                .timeout(Duration::from_secs(65))
                .send()
                .await
            {
                Ok(resp) => match resp.json::<Value>().await {
                    Ok(json) => {
                        if json["ok"].as_bool() != Some(true) {
                            let code = json["error_code"].as_i64().unwrap_or(0);
                            let desc = json["description"].as_str().unwrap_or("未知错误");
                            // token 失效 / 另一个实例在轮询：重试没有意义，
                            // 直接退出让服务按 on-failure 重启
                            if code == 401 || code == 409 {
                                bail!("getUpdates 被拒（{code}）：{desc}");
                            }
                            if code == 429 {
                                let wait = json["parameters"]["retry_after"]
                                    .as_u64()
                                    .unwrap_or(backoff_secs)
                                    .clamp(1, 60);
                                log::warn("tg", format!("触发限流，{wait}s 后重试：{desc}"));
                                Duration::from_secs(wait)
                            } else {
                                log::warn(
                                    "tg",
                                    format!(
                                        "拉取新消息被拒（{code}）：{desc}，{backoff_secs}s 后重试"
                                    ),
                                );
                                let wait = Duration::from_secs(backoff_secs);
                                backoff_secs = (backoff_secs * 2).min(30);
                                wait
                            }
                        } else {
                            backoff_secs = 1;
                            let results = json["result"].as_array().cloned().unwrap_or_default();
                            for update in results {
                                if let Some(id) = update["update_id"].as_i64() {
                                    offset = id + 1;
                                }
                                // 解析不出业务消息的回调（inline 结果等）也要回一次，
                                // 否则客户端按钮永远在转圈
                                if parse_update(&update).is_none()
                                    && let Some(callback_id) =
                                        update["callback_query"]["id"].as_str()
                                {
                                    let _ = self.ack(callback_id, "").await;
                                }
                                if let Some((mut msg, pending)) = parse_update(&update) {
                                    let prefix = update["update_id"].as_i64().unwrap_or(0);
                                    for (index, file) in pending.iter().enumerate() {
                                        let stem = format!("{prefix}-{}", index + 1);
                                        match self.download(file, &stem).await {
                                            Ok(inbound) => {
                                                log::info(
                                                    "tg",
                                                    format!(
                                                        "下载附件 {} -> {}",
                                                        file.name, inbound.path
                                                    ),
                                                );
                                                msg.files.push(inbound);
                                            }
                                            Err(e) => {
                                                log::warn(
                                                    "tg",
                                                    format!("附件 {} 下载失败：{e}", file.name),
                                                );
                                                msg.content.push_str(&format!(
                                                    "\n[{}下载失败：{e}]",
                                                    file.kind
                                                ));
                                            }
                                        }
                                    }
                                    // 下游关闭说明上层已换代/退出，继续拉取只会不断丢消息
                                    tx.send(msg).await.map_err(|_| anyhow!("消息通道已关闭"))?;
                                }
                            }
                            Duration::from_millis(100)
                        }
                    }
                    Err(e) => {
                        log::warn("tg", format!("解析新消息失败：{e}，{backoff_secs}s 后重试"));
                        let wait = Duration::from_secs(backoff_secs);
                        backoff_secs = (backoff_secs * 2).min(30);
                        wait
                    }
                },
                Err(e) => {
                    log::warn(
                        "tg",
                        format!(
                            "拉取新消息失败（{backoff_secs}s 后重试）：{}",
                            http_error("请求失败", e)
                        ),
                    );
                    let wait = Duration::from_secs(backoff_secs);
                    backoff_secs = (backoff_secs * 2).min(30);
                    wait
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    async fn send(&self, msg: OutboundMessage) -> Result<MsgId> {
        if msg.content.is_empty() {
            bail!("不能发送空消息");
        }
        if msg.kind == MsgKind::File {
            return self.send_file(&msg.chat_id, &msg.content).await;
        }

        // 超长回复逐条发送，按钮只挂在最后一条。
        // 折叠消息先转义再切分，普通消息按 `<cut/>` 与行边界切分。
        let mut parts = if msg.fold {
            fold_markdown_parts(&msg.content, MAX_MESSAGE_UNITS)
        } else {
            split_message(&msg.content, MAX_MESSAGE_UNITS)
        };
        let last = parts.pop().ok_or_else(|| anyhow!("不能发送空消息"))?;
        let mut brief = format!(
            "{} ↑ {}字",
            log::chat(&msg.chat_id),
            msg.content.chars().count()
        );
        if !parts.is_empty() {
            brief.push_str(&format!(" {}段", parts.len() + 1));
        }
        if msg.fold {
            brief.push_str(" 折叠");
        }
        log::info("tg", brief);

        let ids = match self.send_parts(&msg, &parts, &last).await {
            Ok(ids) => ids,
            // 折叠正文是转义后的串，直接降级会吐出一堆反斜杠；
            // 已发分段已在 send_parts 里回滚，这里改用原文按纯文本整条重发
            Err(e) if msg.fold => {
                log::warn("tg", format!("折叠消息发送失败，改发纯文本：{e}"));
                return self.send_plain(&msg).await;
            }
            Err(e) => return Err(e),
        };
        let last_id = ids.last().cloned().unwrap_or_default();
        self.register_parts(&msg.chat_id, &ids).await;
        Ok(last_id)
    }

    async fn delete(&self, chat_id: &str, id: &str) -> Result<()> {
        self.delete_after(chat_id, id, 0);
        Ok(())
    }

    /// 编辑已发送的文本消息：只改文字，不改消息类型（媒体需 editMessageCaption）。
    async fn edit(&self, msg: &OutboundMessage, id: &MsgId) -> Result<()> {
        let message_id = id
            .parse::<i64>()
            .map_err(|_| anyhow!("无效的消息 ID: {id}"))?;
        let (chat_id, _) = split_chat(&msg.chat_id);
        // 折叠要转义、还要包 `**>…||`，渲染后可能比原文长一倍，
        // 所以长度要按真正发出去的文本算
        let rendered = if msg.fold {
            fold_markdown(&msg.content)
        } else {
            msg.content.clone()
        };
        // 编辑不能像发送那样分段：超长时直接报错，让调用方改走「删除 + 重发」
        if text_units(&rendered) > MAX_MESSAGE_UNITS {
            bail!("内容超过单条上限，无法编辑");
        }
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": msg.content,
        });
        if msg.fold {
            body["text"] = json!(rendered);
            body["parse_mode"] = json!("MarkdownV2");
        } else if msg.kind == MsgKind::Text && msg.buttons.is_empty() {
            // 带按钮的菜单不解析 Markdown：解析失败会连带把键盘丢掉
            body["parse_mode"] = json!("Markdown");
        }
        // 按钮必须随编辑一起下发，否则 Telegram 会把整排键盘移除
        if !msg.buttons.is_empty() {
            body["reply_markup"] = json!({ "inline_keyboard": buttons_json(&msg.buttons) });
        }
        match self.api("editMessageText", &body).await {
            Ok(_) => Ok(()),
            // Markdown 解析失败的降级，与 send_text 保持一致
            // 折叠编辑失败同样不能降级成转义串：直接报错，让上层删除后重发原文
            Err(e) if e.to_string().contains("parse") && !msg.fold => {
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("parse_mode");
                }
                self.api("editMessageText", &body).await.map(|_| ())
            }
            Err(e) => Err(e),
        }
    }

    async fn ack(&self, callback_id: &str, text: &str) -> Result<()> {
        let mut body = json!({ "callback_query_id": callback_id });
        if !text.is_empty() {
            body["text"] = json!(text);
        }
        self.api("answerCallbackQuery", &body).await.map(|_| ())
    }

    async fn delete_later(&self, chat_id: &str, id: &MsgId, secs: u64) -> Result<()> {
        self.delete_after(chat_id, id, secs);
        Ok(())
    }

    fn is_allowed(&self, user_id: &str) -> bool {
        self.allow_user_ids.iter().any(|id| id == user_id)
    }

    /// 删除当前话题（连带话题内全部消息）。
    async fn delete_topic(&self, chat_id: &str) -> Result<()> {
        let (chat, thread) = split_chat(chat_id);
        let thread = thread.ok_or_else(|| anyhow!("当前对话不是话题"))?;
        self.api(
            "deleteForumTopic",
            &json!({ "chat_id": chat, "message_thread_id": thread }),
        )
        .await?;
        Ok(())
    }

    /// 创建论坛话题，返回 `chat_id:thread_id` 形式的新会话键。
    ///
    /// 普通群聊 / 私聊不支持话题，Telegram 会返回 `the chat is not a forum`：
    /// 这只是「不支持」，返回 `Ok(None)` 让调用方退化为重置当前对话。
    /// 其它错误（网络、权限）原样上抛——不能当成「不支持」去清用户历史。
    async fn create_topic(&self, chat_id: &str, name: &str) -> Result<Option<super::ChatId>> {
        let (chat, _) = split_chat(chat_id);
        let resp = match self
            .api(
                "createForumTopic",
                &json!({ "chat_id": chat, "name": name }),
            )
            .await
        {
            Ok(resp) => resp,
            Err(e) if e.to_string().contains("not a forum") => {
                log::info(
                    "tg",
                    format!("{} 不是论坛群组，沿用单会话", log::chat(chat_id)),
                );
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let thread_id = resp["result"]["message_thread_id"]
            .as_i64()
            .ok_or_else(|| anyhow!("createForumTopic 未返回 message_thread_id"))?;
        Ok(Some(format!("{chat}:{thread_id}")))
    }
}

/// 图片可上传体积上限（字节）。
const PHOTO_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// 其他文件可上传体积上限（字节）。
const FILE_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// file_id 缓存文件路径。
const FILE_ID_PATH: &str = "../config/telegram/file_id.json";

/// 串行化 file_id 缓存的读改写，避免并发发送时互相覆盖。
static FILE_ID_LOCK: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));

/// 分段消息的分段 ID 表：`会话键|最后一段的 id` → （全部分段 id, 登记时间）。
///
/// 一条超长消息会被拆成多条发送，`send` 只返回最后一条的 id；
/// 删除时按这张表把前面的分段一起删掉，否则会残留。
type PartsMap = std::collections::HashMap<String, (Vec<MsgId>, std::time::Instant)>;

static PARTS: Lazy<tokio::sync::Mutex<PartsMap>> =
    Lazy::new(|| tokio::sync::Mutex::new(std::collections::HashMap::new()));

/// 分段表条目的保留时长：超过后由下一次登记惰性淘汰。
const PARTS_TTL: Duration = Duration::from_secs(24 * 3600);

/// 解析白名单配置：支持 `[123, 456]` 数组，也兼容旧的单个数字/字符串写法。
///
/// 空值、`0` 与非法项会被忽略；解析结果为空时任何人都无法使用。
fn parse_allow_ids(value: &Value) -> Vec<String> {
    let items: Vec<&Value> = match value {
        Value::Array(list) => list.iter().collect(),
        Value::Null => Vec::new(),
        single => vec![single],
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            Value::Number(n) => n.as_i64().map(|n| n.to_string()),
            Value::String(s) => Some(s.trim().to_string()),
            _ => None,
        })
        .filter(|id| !id.is_empty() && id != "0")
        .collect()
}

/// 取响应里的 message_id。
/// 取消息 ID：取不到就是错，返回 `"0"` 会让后续 edit/delete 作用在 0 号消息上。
fn msg_id(value: &Value) -> Result<MsgId> {
    value["result"]["message_id"]
        .as_u64()
        .map(|id| id.to_string())
        .ok_or_else(|| anyhow!("Telegram 响应缺少 message_id"))
}

/// 从发送结果里取 file_id（`photo` 是尺寸数组，取最大的一张）。
fn extract_file_id(value: &Value, field: &str) -> Option<String> {
    let node = value["result"].get(field)?;
    let target = node.as_array().and_then(|a| a.last()).unwrap_or(node);
    target["file_id"].as_str().map(str::to_string)
}

/// SHA-256 哈希，转成十六进制字符串。
fn hash_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// 读取 file_id 缓存；文件缺失或内容损坏时返回空对象。
async fn read_file_id_cache() -> Value {
    tokio::fs::read_to_string(FILE_ID_PATH)
        .await
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// 缓存里存在同一路径且哈希一致时，返回其 file_id。
async fn cached_file_id(path: &str, hash: &str) -> Option<String> {
    let cache = read_file_id_cache().await;
    let entry = cache.get(path)?;
    if entry["sha256"].as_str() == Some(hash) {
        entry["file_id"].as_str().map(str::to_string)
    } else {
        None
    }
}

/// 把 file_id 写入缓存（加锁读改写）。
async fn save_file_id(path: String, hash: String, file_id: String) {
    let _guard = FILE_ID_LOCK.lock().await;
    let mut cache = read_file_id_cache().await;
    if let Some(map) = cache.as_object_mut() {
        map.insert(path, json!({ "sha256": hash, "file_id": file_id }));
    }
    if let Some(dir) = std::path::Path::new(FILE_ID_PATH).parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    if let Err(e) = crate::util::write_json_atomic(FILE_ID_PATH, &cache) {
        log::warn("tg", format!("写入 file_id 缓存失败：{e}"));
    }
}

/// 按扩展名判断媒体类型，返回（API 方法名，表单字段名）。
fn media_method(path: &str) -> (&'static str, &'static str) {
    let ext = std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "bmp" => ("sendPhoto", "photo"),
        // webp 走 sendPhoto 会被 Telegram 转成 jpg（动画与透明都丢），用文档方式原样发送
        "webp" => ("sendDocument", "document"),
        "gif" => ("sendAnimation", "animation"),
        "mp4" | "mov" | "mkv" | "webm" | "avi" => ("sendVideo", "video"),
        "mp3" | "m4a" | "ogg" | "opus" | "wav" | "flac" | "aac" => ("sendAudio", "audio"),
        _ => ("sendDocument", "document"),
    }
}

/// 把 Telegram update 转换成统一消息；无法识别时返回 `None`。
fn parse_update(update: &Value) -> Option<(InboundMessage, Vec<PendingFile>)> {
    // 按钮回调
    if let Some(cq) = update.get("callback_query") {
        let user_id = cq["from"]["id"].as_i64()?;
        // 老消息 / 特殊回调可能没有 message：chat 退回用户 id（私聊），
        // 别让整条 update 消失，否则上面的兜底 ack 也没机会执行
        let chat_id = cq["message"]["chat"]["id"].as_i64().unwrap_or(user_id);
        let thread = cq["message"]["message_thread_id"].as_i64();
        return Some((
            InboundMessage {
                user_id: user_id.to_string(),
                chat_id: join_chat(chat_id, thread),
                content: String::new(),
                callback: Some(Callback {
                    id: cq["id"].as_str().unwrap_or_default().to_string(),
                    data: cq["data"].as_str().unwrap_or_default().to_string(),
                    msg_id: cq["message"]["message_id"]
                        .as_u64()
                        .unwrap_or(0)
                        .to_string(),
                }),
                topic_name: None,
                files: Vec::new(),
            },
            Vec::new(),
        ));
    }
    // 普通消息
    let message = update.get("message")?;
    // 忽略机器人发出的消息：自己创建话题等操作产生的服务消息会以 bot 身份下发，
    // 当成用户消息处理会触发白名单校验。
    if message["from"]["is_bot"].as_bool() == Some(true) {
        return None;
    }
    let user_id = message["from"]["id"].as_i64()?;
    let chat_id = message["chat"]["id"].as_i64()?;
    let thread = message["message_thread_id"].as_i64();
    let key = join_chat(chat_id, thread);

    // 话题创建 / 改名服务消息：只有标题，没有正文
    let created = message["forum_topic_created"]["name"]
        .as_str()
        .or_else(|| message["forum_topic_edited"]["name"].as_str());
    if let Some(name) = created {
        return Some((
            InboundMessage {
                user_id: user_id.to_string(),
                chat_id: key,
                content: String::new(),
                callback: None,
                topic_name: Some(name.to_string()),
                files: Vec::new(),
            },
            Vec::new(),
        ));
    }

    // 附件：正文可能是 caption
    let text = message["text"]
        .as_str()
        .or_else(|| message["caption"].as_str())
        .unwrap_or_default();
    let files = media_files(message);
    if text.is_empty() && files.is_empty() {
        return None;
    }
    // 兜底：话题内消息有时会在 reply_to_message 里带上话题标题
    let topic_name = message["reply_to_message"]["forum_topic_created"]["name"]
        .as_str()
        .map(str::to_string);
    Some((
        InboundMessage {
            user_id: user_id.to_string(),
            chat_id: key,
            content: text.to_string(),
            callback: None,
            topic_name,
            files: Vec::new(),
        },
        files,
    ))
}

/// 从消息里提取可下载的附件（图片取最大尺寸那张）。
fn media_files(message: &Value) -> Vec<PendingFile> {
    if let Some(best) = message["photo"].as_array().and_then(|list| list.last())
        && let Some(file_id) = best["file_id"].as_str()
    {
        return vec![PendingFile {
            file_id: file_id.to_string(),
            name: "photo.jpg".to_string(),
            kind: "图片",
        }];
    }
    // 贴纸：静态 webp 可直接看图，动态（.tgs）与视频（.webm）只存文件
    if let Some(node) = message.get("sticker").filter(|node| node.is_object())
        && let Some(file_id) = node["file_id"].as_str()
    {
        let (name, kind) = if node["is_animated"].as_bool() == Some(true) {
            ("sticker.tgs", "动态贴纸")
        } else if node["is_video"].as_bool() == Some(true) {
            ("sticker.webm", "视频贴纸")
        } else {
            ("sticker.webp", "贴纸")
        };
        return vec![PendingFile {
            file_id: file_id.to_string(),
            name: name.to_string(),
            kind,
        }];
    }
    let kinds = [
        ("document", "file", "文件"),
        ("animation", "animation.gif", "动图"),
        ("video", "video.mp4", "视频"),
        ("audio", "audio.mp3", "音频"),
        ("voice", "voice.ogg", "语音"),
    ];
    for (field, default_name, kind) in kinds {
        let Some(node) = message.get(field).filter(|node| node.is_object()) else {
            continue;
        };
        let Some(file_id) = node["file_id"].as_str() else {
            continue;
        };
        let name = node["file_name"].as_str().unwrap_or(default_name);
        return vec![PendingFile {
            file_id: file_id.to_string(),
            name: name.to_string(),
            kind,
        }];
    }
    Vec::new()
}

/// 文件名消毒：去掉路径分隔符与控制字符，限制长度。
fn sanitize_name(name: &str) -> String {
    // 白名单：只留字母、数字、点、下划线、连字符。
    // 其余（空格、引号、反引号、`$`、控制字符、双向控制符）一律替换，
    // 避免文件名被后续工具拼进命令或造成显示欺骗
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    let cleaned = cleaned.replace("..", "_");
    let trimmed = cleaned.trim_matches('.').trim();
    let name = if trimmed.is_empty() { "file" } else { trimmed };
    name.chars().take(100).collect()
}

/// 转义 MarkdownV2 特殊字符。
fn escape_markdown_v2(text: &str) -> String {
    const SPECIALS: &[char] = &[
        '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}', '.', '!',
        '\\', '$',
    ];
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if SPECIALS.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

static BLANK_LINES: Lazy<Regex> = Lazy::new(|| Regex::new(r"\n{2,}").unwrap());

/// 折叠渲染：压缩空行 → 转义 → 可展开引用 + 剧透。
fn fold_markdown(text: &str) -> String {
    let collapsed = BLANK_LINES.replace_all(text, "\n");
    let escaped = escape_markdown_v2(&collapsed).replace('\n', "\n>");
    format!("**>{}||", escaped)
}

/// 按钮转 Telegram inline_keyboard 结构。
///
/// Bot API 对按钮文字与 `callback_data` 都有 64 字节上限，
/// 超限会让整条消息发送失败，这里统一截断。
fn buttons_json(buttons: &[Vec<Button>]) -> Value {
    Value::Array(
        buttons
            .iter()
            .map(|row| {
                Value::Array(
                    row.iter()
                        .map(|b| {
                            json!({
                                "text": truncate_utf8(&b.text, 64),
                                "callback_data": truncate_utf8(&b.data, 64)
                            })
                        })
                        .collect(),
                )
            })
            .collect(),
    )
}

/// 按字节上限截断，不切断 UTF-8 字符。
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    out
}
