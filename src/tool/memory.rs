//! 长期记忆工具：让模型自己增删查本会话的长期记忆。

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Tool, ToolContext, notify};
use crate::core::memory;

pub struct MemoryTool;

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "memory",
                "description": "管理你的长期记忆（按会话保存，重启后仍在；与压缩产生的「历史记忆」是两套东西）。add 添加一条记忆并返回其 id；get 按 id 取回记忆内容，传 all 取回全部；delete 删除指定记忆。适合记录用户偏好、约定、长期任务进展。注意：记忆不会立刻出现在系统提示里，要等下次压缩上下文时才并入；这期间需要用到就用 get 读取。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["add", "get", "delete"],
                            "description": "操作类型：add 添加；get 读取；delete 删除"
                        },
                        "content": {
                            "type": "string",
                            "description": "add 时要记住的内容"
                        },
                        "ids": {
                            "type": "string",
                            "description": "get/delete 时的记忆 id，多个用逗号分隔；get 时传 all 表示全部"
                        }
                    },
                    "required": ["action"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let action = args["action"].as_str().unwrap_or("get");
        let content = args["content"].as_str().unwrap_or_default();
        let ids = args["ids"].as_str().unwrap_or_default();
        let chat = ctx.chat_id.as_str();

        match action {
            "add" => {
                notify(ctx, &format!("🧠 记住：{content}")).await;
                match memory::add(chat, content) {
                    Ok(id) => {
                        format!("🧠 已记住（{id}）：{content}（下次压缩上下文后并入系统提示）")
                    }
                    Err(e) => format!("❌ 添加记忆失败: {e}"),
                }
            }
            "get" => match memory::get(chat, ids) {
                Ok(text) => text,
                Err(e) => format!("❌ 读取记忆失败: {e}"),
            },
            "delete" => {
                notify(ctx, &format!("🧠 删除记忆：{ids}")).await;
                match memory::delete(chat, ids) {
                    Ok(text) => text,
                    Err(e) => format!("❌ 删除记忆失败: {e}"),
                }
            }
            other => format!("❌ 未知操作: {other}"),
        }
    }
}
