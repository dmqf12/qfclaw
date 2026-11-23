//! 模型（LLM）客户端。

use std::fs;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use serde_json::{Value, json};

use crate::config::ModelConfig;
use crate::core::session;
use crate::tool::registry;

/// 单次回复的最大 token 数。
const MAX_OUTPUT_TOKENS: u32 = 20_480;

/// 单次请求的超时（长回复可能生成较久）。
const REQUEST_TIMEOUT_SECS: u64 = 600;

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

        Self::build(messages)
    }

    /// 当前使用的模型名。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 构造不带工具的压缩请求。
    pub fn summary(system: &str, content: &str) -> Result<Self> {
        let mut request = Self::build(vec![
            json!({ "role": "system", "content": system }),
            json!({ "role": "user", "content": content }),
        ])?;
        request.tools = json!([]);
        request.tool_choice = "none".to_string();
        // 摘要请求不需要推理：开着可能只返回 reasoning_content，正文为空
        request.thinking = "disabled".to_string();
        Ok(request)
    }

    fn build(messages: Vec<Value>) -> Result<Self> {
        let cfg = ModelConfig::load()?;
        Ok(Self {
            model: cfg.model_name,
            thinking: cfg.reasoning,
            messages,
            tools: registry().definitions(true),
            tool_choice: "auto".to_string(),
            max_tokens: MAX_OUTPUT_TOKENS,
            api_key: cfg.api_key,
            base_url: cfg.base_url,
        })
    }

    /// 用已有消息构造请求（子代理用，不读写会话文件）。
    ///
    /// `messages` 需自带 system 消息。
    pub fn from_messages(messages: Vec<Value>) -> Result<Self> {
        if messages.is_empty() {
            return Err(anyhow!("空消息列表"));
        }
        Self::build(messages)
    }

    /// 替换可用工具定义。
    pub fn set_tools(&mut self, tools: Value) {
        self.tools = tools;
    }

    /// 发起一次请求，返回模型响应。
    pub async fn send(&self) -> Result<Value> {
        let payload = json!({
            "model": &self.model,
            "thinking": {"type": &self.thinking},
            "messages": &self.messages,
            "tools": &self.tools,
            "tool_choice": &self.tool_choice,
            "max_tokens": &self.max_tokens
        });
        // 长回复可能生成较久，用超时兜底避免请求永久挂起
        let client = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| Client::new());
        let url = format!("{}/chat/completions", self.base_url);
        let response = client
            .post(url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let error_json: Value = response.json().await.context("请求失败")?;
            let message = error_json["error"]["message"]
                .as_str()
                .unwrap_or("请求失败");
            return Err(anyhow!("API 请求失败（HTTP {status}）: {message}"));
        }

        Ok(response.json().await?)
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
        .filter_map(|f| fs::read_to_string(f).ok())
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
