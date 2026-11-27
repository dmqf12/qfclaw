//! 等待工具：按秒数等待后再返回。
//!
//! 用于「等一会儿再看」的场景（等后台任务、等外部状态变化），
//! 比让模型自己轮询 exec 更省事，也不会占着 shell。

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, notify};

pub struct WaitTool;

/// 解析秒数：`30`、`1.5`、`"30"` 都接受，其它返回 `None`。
fn seconds(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(n) = value.as_f64() {
        return Some(n.max(0.0).round() as u64);
    }
    value
        .as_str()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .map(|n| n.max(0.0).round() as u64)
}

#[async_trait]
impl Tool for WaitTool {
    fn name(&self) -> &str {
        "wait"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "wait",
                "description": "等待指定秒数后返回。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "time": { "type": "integer", "description": "等待时长（秒）" }
                    },
                    "required": ["time"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        // 取消令牌要在等待之前拿：等到 sleep 之后才取会漏掉这段窗口里的 /stop
        let cancel = ctx.cancel_token().await;
        // 接受整数、小数和数字字符串：静默回落成 1 秒会让模型误以为等够了。
        // 不设上限：等多久由调用方决定，中途可以用 /stop 打断
        let secs = match seconds(&args["time"]) {
            Some(secs) => secs.max(1),
            None => return "❌ time 需要是秒数（整数或小数）".to_string(),
        };
        // 等待期间给用户一条提示：否则几十秒里界面上什么都不发生，
        // 容易被当成卡住。这条消息在结束时会被结果原地替换
        notify(ctx, &format!("⏳ 等待 {secs} 秒")).await;

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(secs)) => format!("已等待 {secs} 秒"),
            // 被 /stop 打断时立刻返回，让主循环能及时结束这一轮
            _ = cancel.cancelled() => "已中断等待".to_string(),
        }
    }
}
