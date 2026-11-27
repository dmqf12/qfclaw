//! 配置读取。
//!
//! 集中读取 `config/` 下的配置，业务代码不再各自解析 JSON。

use std::sync::Mutex;

use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use serde_json::Value;

/// 未配置（或配置读不出来）时的上下文窗口：太小会频繁压缩，
/// 太大则会撞 provider 的真实上限。800k 对主流长上下文模型是安全的默认值。
pub const DEFAULT_CONTEXT_WINDOW: u64 = 800_000;

const MODELS_FILE: &str = "../config/models.json";

/// 串行化 models.json 的读改写：指令与按钮回调都是 spawn 出去的，
/// 并发点两个按钮会互相覆盖，甚至写出半截配置。
static CONFIG_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

/// 写 models.json 的 `config` 字段（一次写多个键）。
///
/// 读不出来时直接报错，绝不用空对象覆盖（否则会丢掉全部模型配置）。
pub fn update_config(pairs: &[(&str, Value)]) -> Result<()> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut models = crate::util::read_json_file(MODELS_FILE)?;
    for (key, value) in pairs {
        models["config"][*key] = value.clone();
    }
    crate::util::write_json_atomic(MODELS_FILE, &models)
}

/// 模型配置。
pub struct ModelConfig {
    pub api_key: String,
    pub base_url: String,
    /// Files API 根地址（上传图片用），未配置时从 `base_url` 推导。
    pub files_base_url: String,
    pub model_name: String,
    /// 推理模式：enabled / adaptive / disabled。
    pub reasoning: String,
    /// 推理内容怎么显示：`fold` 折叠成一条消息，其它值不显示。
    pub show_reasoning: String,
    /// 上下文窗口阈值：超过该 token 数就先压缩历史。
    pub context_window: u64,
    /// 子代理的上下文窗口阈值，0 表示沿用 `context_window`。
    pub subagent_context_window: u64,
}

impl ModelConfig {
    pub fn load() -> Result<Self> {
        let json = crate::util::read_json_file(MODELS_FILE)
            .map_err(|e| anyhow!("models.json 解析失败: {e}"))?;

        let use_model = json["use_model"].as_str().unwrap_or_default();
        let model = json
            .get(use_model)
            .ok_or_else(|| anyhow!("models.json 中未找到模型: {use_model}"))?;

        let base_url = model["base_url"]
            .as_str()
            .unwrap_or("https://api.deepseek.com/v1")
            .to_string();
        // Files API 根地址：优先取配置，否则从模型地址去掉版本前缀推导
        let files_base_url = json["config"]["files_base_url"]
            .as_str()
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| {
                base_url
                    .trim_end_matches('/')
                    .trim_end_matches("/v1")
                    .to_string()
            });

        let api_key = model["token"].as_str().unwrap_or_default().to_string();
        if api_key.trim().is_empty() {
            return Err(anyhow!("models.json 中 {use_model} 缺少 token"));
        }
        let model_name = model["model_name"].as_str().unwrap_or_default().to_string();
        if model_name.trim().is_empty() {
            return Err(anyhow!("models.json 中 {use_model} 缺少 model_name"));
        }

        Ok(Self {
            api_key,
            base_url,
            files_base_url,
            model_name,
            reasoning: json["config"]["reasoning"]
                .as_str()
                .unwrap_or("disabled")
                .to_string(),
            show_reasoning: json["config"]["show_reasoning"]
                .as_str()
                .unwrap_or("draft")
                .to_string(),
            // 0 等于关掉自动压缩（每条消息都超窗），按默认值处理
            context_window: match json["config"]["context_window"].as_u64() {
                Some(value) if value > 0 => value,
                _ => DEFAULT_CONTEXT_WINDOW,
            },
            subagent_context_window: json["config"]["subagent_context_window"]
                .as_u64()
                .unwrap_or(0),
        })
    }
}
