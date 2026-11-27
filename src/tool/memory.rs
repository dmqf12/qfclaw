//! 长期记忆工具：让模型自己增删查本会话的长期记忆。

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{MAX_OUTPUT_CHARS, Tool, ToolContext, notify};
use crate::core::memory;
use crate::util::truncate_tail;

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
                "description": "长期记忆（按会话保存，重启后仍在；与压缩生成的「历史记忆」是两套）。add 添加并返回 id；get 按 id 取，传 all 取全部；delete 删除。适合记用户偏好、约定、长期进展。新记忆要等下次压缩上下文才并入系统提示，之前要用就用 get 读。",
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

        // 子代理不允许改写主会话的长期记忆：它只负责当前任务，
        // 读写共享记忆会把任务细节污染成长期偏好
        if ctx.depth > 0 && action != "get" {
            return "❌ 子代理只能读取长期记忆，不能添加或删除".to_string();
        }

        match action {
            "add" => {
                notify(ctx, &format!("🧠 记住：{content}")).await;
                match memory::add(chat, content) {
                    Ok(id) => {
                        format!("🧠 已记（{id}）：{content}（下次压缩后进系统提示）")
                    }
                    Err(e) => format!("❌ 添加记忆失败: {e}"),
                }
            }
            "get" => match memory::get(chat, ids) {
                // 记忆最多 200 条 × 2000 字，一次 get all 能到 40 万字，
                // 不截断会直接把上下文顶爆
                Ok(text) => truncate_tail(&text, MAX_OUTPUT_CHARS),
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
