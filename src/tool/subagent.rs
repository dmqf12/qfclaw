//! 子代理工具：把自包含的子任务交给独立上下文的子代理。

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, notify};
use crate::core::subagent;

pub struct SubagentTool;

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "subagent",
                "description": "把子任务交给子代理执行并取回结论。同一 id 反复调用即为追加消息，它会带着已有上下文继续；要继续、追问、补信息就直接用同一 id，不要 kill 或换新 id。子代理看不到本对话，content 必须自包含。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "content": {
                            "type": "string",
                            "description": "发给子代理的消息，必须自包含"
                        },
                        "id": {
                            "type": "string",
                            "description": "子代理 id，相同 id 复用同一份上下文"
                        },
                        "get_msg": {
                            "type": "boolean",
                            "description": "只读最新一条消息，不干活；要它继续就正常传 content"
                        },
                        "wait": {
                            "type": "boolean",
                            "description": "是否在前台等结果，默认 true；false 则立即转后台，用 op_subagent get_msg 取回"
                        }
                    },
                    "required": ["id"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let id = args["id"].as_str().unwrap_or_default();
        let content = args["content"].as_str().unwrap_or_default();
        let get_msg = args["get_msg"].as_bool().unwrap_or(false);
        let wait = args["wait"].as_bool().unwrap_or(true);

        if get_msg {
            notify(ctx, &format!("🤖 取回子代理 {id} 的最新消息")).await;
        } else {
            notify(
                ctx,
                &format!(
                    "🤖 子代理 {id}  {}\n{content}",
                    if wait {
                        "⌚️等待结果"
                    } else {
                        "🔀后台运行"
                    }
                ),
            )
            .await;
        }

        subagent::run(ctx, id, content, get_msg, wait).await
    }
}

/// 子代理管理：结束运行、删除对话文件、拉取最新消息。
pub struct OpSubagentTool;

#[async_trait]
impl Tool for OpSubagentTool {
    fn name(&self) -> &str {
        "op_subagent"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "op_subagent",
                "description": "管理子代理（不与它对话）。list 列出全部；status 看运行状态与上下文用量；context 设压缩阈值；compact 立即压缩历史；get_msg 拉最新消息；kill 结束运行（上下文保留）；clear 删除对话文件。要追加消息请直接用 subagent 复用 id。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "子代理 id；list 之外的操作必填"
                        },
                        "action": {
                            "type": "string",
                            "enum": ["list", "status", "context", "compact", "get_msg", "kill", "clear"],
                            "description": "操作类型"
                        },
                        "value": {
                            "type": "integer",
                            "description": "context 操作时的上下文阈值（tokens），0 表示恢复默认"
                        }
                    },
                    "required": ["action"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let id = args["id"].as_str().unwrap_or_default().trim().to_string();
        let action = args["action"].as_str().unwrap_or("status");
        let chat = ctx.chat_id.as_str();

        // list 面向整个会话，不需要 id
        if action == "list" {
            notify(ctx, "📋 列出子代理").await;
            return subagent::list(chat).await;
        }

        if id.is_empty() {
            return "❌ id 不能为空".to_string();
        }

        match action {
            "status" => subagent::status(chat, &id).await,
            "context" => {
                let value = args["value"].as_u64().unwrap_or(0);
                notify(ctx, &format!("📏 子代理 {id} 上下文阈值：{value}")).await;
                match subagent::set_context_window(chat, &id, value) {
                    Ok(limit) if value == 0 => {
                        format!("📏 {id} 已恢复默认阈值 {}K", limit / 1000)
                    }
                    Ok(limit) => {
                        format!("📏 {id} 的阈值已设为 {}K tokens", limit / 1000)
                    }
                    Err(e) => format!("❌ 设置失败: {e}"),
                }
            }
            "kill" => {
                notify(ctx, &format!("🛑 结束子代理 {id}")).await;
                if subagent::kill(chat, &id).await {
                    format!("🛑 已结束 {id} 的运行（对话保留）")
                } else {
                    format!("⚠️ {id} 当前没有在运行")
                }
            }
            "clear" => {
                notify(ctx, &format!("🧹 删除子代理 {id} 的对话文件")).await;
                // kill 内部会等子代理真正退出，之后删文件才不会被子代理回写
                let killed = subagent::kill(chat, &id).await;
                match subagent::remove(chat, &id) {
                    Ok(true) => format!(
                        "🧹 已删除 {id} 的对话文件{}",
                        if killed { "（并结束运行）" } else { "" }
                    ),
                    Ok(false) => format!("⚠️ {id} 没有对话文件"),
                    Err(e) => format!("❌ 删除失败: {e}"),
                }
            }
            "compact" => {
                if subagent::is_running(chat, &id).await {
                    return format!("⚠️ {id} 正在运行，先 kill 再压缩（或等它自己轮间压缩）");
                }
                notify(ctx, &format!("🗜 压缩子代理 {id}")).await;
                match subagent::compact_now(chat, &id).await {
                    Ok((before, after)) => {
                        format!("🗜 已压缩 {id}：{before} → {after} 条")
                    }
                    Err(e) => format!("❌ 压缩失败: {e}"),
                }
            }
            "get_msg" => match subagent::latest(chat, &id) {
                Some(text) => text,
                None => format!("{id} 暂无可返回的消息"),
            },
            other => format!("❌ 未知操作: {other}"),
        }
    }
}
