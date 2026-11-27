//! 模型（LLM）客户端。

use std::fs;
use std::time::Duration;

use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use reqwest::Client;
use serde_json::{Value, json};

use crate::config::ModelConfig;
use crate::core::compact;
use crate::core::session;
use crate::log;
use crate::tool::registry;

/// 单次回复的最大 token 数。
const MAX_OUTPUT_TOKENS: u32 = 20_480;

/// 单次请求的输出上限：窗口的一半，限定在 1–20480 之间。
///
/// 压缩摘要按它算「输入还能占多少」，所以两处必须用同一个函数。
/// 下界取 1 而不是 1024：窗口本身很小时（如 1500），
/// 给 1024 输出已经超过窗口，接口会直接 400。
pub fn max_tokens_for(window: u64) -> u32 {
    if window == 0 {
        return MAX_OUTPUT_TOKENS;
    }
    (window / 2).clamp(1, MAX_OUTPUT_TOKENS as u64) as u32
}

/// 单次请求的超时（长回复可能生成较久）。
const REQUEST_TIMEOUT_SECS: u64 = 600;

/// 复用的 HTTP 客户端：多轮工具循环里每轮重建连接池+握手会明显拖慢。
static CLIENT: Lazy<Client> = Lazy::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|_| Client::new())
});

/// 一次对话请求。
pub struct ChatRequest {
    base_url: String,
    api_key: String,
    model: String,
    thinking: String,
    pub messages: Vec<Value>,
    tools: Value,
    tool_choice: String,
    max_tokens: u32,
}

impl ChatRequest {
    /// 构造请求：加载该会话历史 + system 提示 + 用户输入。
    ///
    /// `chat` 为会话键（`chat_id` 或 `chat_id:thread_id`）。
    pub fn init(chat: &str, user_input: &str) -> Result<Self> {
        if user_input.is_empty() {
            return Err(anyhow!("空消息"));
        }

        let mut messages = session::load_history(chat)?;
        messages.insert(
            0,
            json!({ "role": "system", "content": build_system_prompt(chat) }),
        );
        messages.push(json!({ "role": "user", "content": user_input }));

        // max_tokens 要按本话题生效的窗口算：话题窗口调小后仍用全局窗口，
        // 「输入 + 输出」就会超过窗口被接口拒绝
        Self::build(messages, compact::effective_context_window(chat))
    }

    /// 当前使用的模型名。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 构造不带工具的压缩请求；`window` 为该会话生效的上下文窗口。
    pub fn summary(system: &str, content: &str, window: u64) -> Result<Self> {
        let mut request = Self::build(
            vec![
                json!({ "role": "system", "content": system }),
                json!({ "role": "user", "content": content }),
            ],
            window,
        )?;
        request.tools = json!([]);
        request.tool_choice = "none".to_string();
        // 摘要请求不需要推理：开着可能只返回 reasoning_content，正文为空
        request.thinking = "disabled".to_string();
        Ok(request)
    }

    fn build(messages: Vec<Value>, window: u64) -> Result<Self> {
        let cfg = ModelConfig::load()?;
        // 输出上限不能超过窗口的一半：小窗口模型给 20480 会被接口直接拒绝
        let max_tokens = max_tokens_for(window);
        Ok(Self {
            model: cfg.model_name,
            thinking: cfg.reasoning,
            messages,
            tools: registry().definitions(true),
            tool_choice: "auto".to_string(),
            max_tokens,
            api_key: cfg.api_key,
            base_url: cfg.base_url,
        })
    }

    /// 用已有消息构造请求（子代理用，不读写会话文件）。
    ///
    /// `messages` 需自带 system 消息。
    pub fn from_messages(messages: Vec<Value>, window: u64) -> Result<Self> {
        if messages.is_empty() {
            return Err(anyhow!("空消息列表"));
        }
        Self::build(messages, window)
    }

    /// 替换可用工具定义。
    pub fn set_tools(&mut self, tools: Value) {
        self.tools = tools;
    }

    /// 发起一次请求，返回模型响应。
    ///
    /// 429 / 5xx 属于临时故障，退避后重试一次；其它错误带上 HTTP 状态，
    /// 错误体不是 JSON（网关 502 HTML 之类）时只回显状态码与截断正文。
    pub async fn send(&self) -> Result<Value> {
        let payload = json!({
            "model": &self.model,
            "thinking": {"type": &self.thinking},
            "messages": &self.messages,
            "tools": &self.tools,
            "tool_choice": &self.tool_choice,
            "max_tokens": &self.max_tokens
        });
        let url = format!("{}/chat/completions", self.base_url);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let response = match CLIENT
                .post(&url)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&payload)
                .send()
                .await
            {
                Ok(response) => response,
                // 网络层错误（超时、连接重置、DNS）同样属于临时故障，
                // 一次就报废整轮对话代价太大，退避后重试一次
                Err(e) if attempt < 2 => {
                    log::warn("llm", format!("请求失败（{e}），2 秒后重试一次"));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                Err(e) => return Err(anyhow!("API 请求失败：{e}")),
            };
            let status = response.status();
            if status.is_success() {
                let body = response.text().await.unwrap_or_default();
                // 200 但不是 JSON（网关错误页）时要给出可读信息，别只抛解析错误
                return serde_json::from_str::<Value>(&body).map_err(|e| {
                    anyhow!("API 返回的不是 JSON（{e}）：{}", log::preview(&body, 200))
                });
            }

            let retryable = status.as_u16() == 429 || status.is_server_error();
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|value| {
                    value["error"]["message"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| value["message"].as_str().map(str::to_string))
                })
                .unwrap_or_else(|| log::preview(&body, 200));
            if retryable && attempt < 2 {
                log::warn(
                    "llm",
                    format!("请求失败（HTTP {status}），2 秒后重试一次：{message}"),
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            return Err(anyhow!("API 请求失败（HTTP {status}）: {message}"));
        }
    }
}

/// usage 摘要（日志用）：`prompt/completion/total`。
pub fn usage_brief(usage: &Value) -> String {
    let field = |key: &str| usage[key].as_u64().unwrap_or(0);
    format!(
        "{}/{}/{}",
        field("prompt_tokens"),
        field("completion_tokens"),
        field("total_tokens")
    )
}

/// 基础 system 提示（Agent / User，可选 extra）。
///
/// `extra` 为该会话的 `/extra` 开关：关着时不拼 `extra.md`（默认关闭）。
pub fn build_base_prompt(extra: bool) -> String {
    let mut files = vec!["../config/Agent.md", "../config/User.md"];
    if extra {
        files.push("../config/extra.md");
    }
    files
        .iter()
        .filter_map(|file| match fs::read_to_string(file) {
            Ok(text) => Some(text),
            Err(e) => {
                // Agent.md 缺失会让模型在没有任何约束的情况下跑工具，必须显眼
                if *file == "../config/Agent.md" {
                    log::error("llm", format!("读取基础提示 {file} 失败：{e}"));
                } else {
                    log::warn("llm", format!("读取提示词 {file} 失败：{e}"));
                }
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 主代理的 system 提示：基础提示 + 该会话的长期记忆。
pub fn build_system_prompt(chat: &str) -> String {
    let mut prompt = build_base_prompt(session::extra_enabled(chat));

    // 压缩摘要（历史记忆）
    let memory = session::memory(chat);
    if !memory.trim().is_empty() {
        prompt.push_str("\n\n## 历史记忆\n");
        prompt.push_str(memory.trim());
    }
    // 长期记忆快照：只在压缩时刷新，平时保持稳定以复用上下文缓存
    let snapshot = session::memory_snapshot(chat);
    if !snapshot.trim().is_empty() {
        prompt.push_str("\n\n## 长期记忆\n");
        prompt.push_str(snapshot.trim());
    }
    prompt
}
