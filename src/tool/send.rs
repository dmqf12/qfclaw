use crate::channel::{MsgKind, OutboundMessage};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, notify};

pub struct SendTool;

#[async_trait]
impl Tool for SendTool {
    fn name(&self) -> &str {
        "send_file"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "send_file",
                "description": "向用户发送图片/视频/音频/文件或文本。图片≤10MB，其他≤50MB。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "文件的绝对或相对路径" }
                    },
                    "required": ["file"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        if ctx.silent {
            return "❌ 子代理不能直接向用户发送文件".to_string();
        }
        let file = args["file"].as_str().unwrap_or("");
        // 路径由模型给出：挡住配置/密钥文件，避免提示注入下把 token 发到聊天里
        if crate::util::denied_path(file) {
            return format!("❌ 拒绝发送敏感路径 {file}");
        }
        notify(ctx, &format!("发送{}", file)).await;
        match ctx
            .channel
            .send(OutboundMessage::text(&ctx.chat_id, file).kind(MsgKind::File))
            .await
        {
            Ok(_) => format!("{file}发送成功"),
            Err(e) => format!("{file}发送失败:{e}"),
        }
    }
}
