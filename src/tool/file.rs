//! 文件操作工具：读取 / 写入 / 删除 / 精确编辑。

use std::fs;
use std::io::{BufRead, BufReader, Read};

use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde_json::{Value, json};

use super::{Tool, ToolContext, notify};

/// 读取内容的字符上限。
const MAX_READ_CHARS: usize = 80_000;
/// 写入内容的字符上限。
const MAX_WRITE_CHARS: usize = 80_000;
/// 二进制探测读取的字节数。
const BINARY_PROBE_BYTES: u64 = 8 * 1024;

/// `edit_file` 允许处理的最大文件：整份读进内存 + 生成两份副本，
/// 太大的文件会把内存打爆，也会卡住运行时线程。
const MAX_EDIT_BYTES: u64 = 8 * 1024 * 1024;

/// 串行化「读改写」编辑，避免两个并发工具调用丢更新。
static EDIT_LOCK: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));

/// 探测文件是否为二进制：包含 NUL 字节即视为二进制。
fn is_binary(file: &str) -> Result<bool, String> {
    let mut probe = Vec::new();
    fs::File::open(file)
        .map_err(|e| format!("无法读取文件 {file}: {e}"))?
        .take(BINARY_PROBE_BYTES)
        .read_to_end(&mut probe)
        .map_err(|e| format!("无法读取文件 {file}: {e}"))?;
    Ok(probe.contains(&0))
}

/// 字节位置所在的行号（1 起）。
fn line_of(content: &str, pos: usize) -> usize {
    content[..pos].bytes().filter(|b| *b == b'\n').count() + 1
}

/// 取指定行前后的片段（带行号），用于定位差异。
fn context_around(content: &str, line: usize, span: usize) -> String {
    let start = line.saturating_sub(span).max(1);
    let end = line + span;
    content
        .lines()
        .enumerate()
        .filter(|(i, _)| {
            let n = i + 1;
            n >= start && n <= end
        })
        .map(|(i, l)| format!("{}| {l}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 消息里展示的参数摘要：过长时截断并注明总长度。
fn preview(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…（共 {total} 字符）")
}

/// 读取文本文件，返回带行号的内容。
///
/// `offset` 为起始行（1 起），`limit` 为最多读取行数；并按字符上限截断。
fn read_text(file: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    match is_binary(file) {
        Err(e) => return e,
        Ok(true) => return format!("❌ 无法读取 {file}：这是二进制文件"),
        Ok(false) => {}
    }

    let start = offset.unwrap_or(1).max(1);
    let max_lines = limit.unwrap_or(usize::MAX);

    let handle = match fs::File::open(file) {
        Ok(f) => f,
        Err(e) => return format!("无法读取文件 {file}: {e}"),
    };

    let mut out = String::new();
    let mut chars = 0usize;
    let mut line_no = 0usize;
    let mut truncated = false;

    for line in BufReader::new(handle).lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => return format!("读取失败 {file}: {e}"),
        };
        line_no += 1;
        if line_no < start {
            continue;
        }
        if line_no >= start.saturating_add(max_lines) {
            truncated = true;
            break;
        }
        let entry = format!("{line_no}| {line}\n");
        let entry_chars = entry.chars().count();
        if chars + entry_chars > MAX_READ_CHARS {
            // 单行本身就超过上限（压缩过的 JSON、单行配置）：
            // 截断这一行显示，否则模型加 offset/limit 也永远读不到内容
            if out.is_empty() && entry_chars > MAX_READ_CHARS {
                let head: String = entry.chars().take(MAX_READ_CHARS).collect();
                out.push_str(&head);
                out.push_str("\n…（本行过长，已截断）\n");
            }
            truncated = true;
            break;
        }
        chars += entry_chars;
        out.push_str(&entry);
    }

    // 文件读完了还没到起始行：明确告诉模型越界，别让它以为文件是空的
    if !truncated && line_no < start {
        return format!("❌ 起始行 {start} 超出文件末尾（共 {line_no} 行）");
    }
    if truncated {
        out.push_str("…（已截断，可用 offset/limit 继续读取）");
    }
    out.trim_end().to_string()
}

/// 读取 / 写入 / 删除文件。
pub struct FileTool;

#[async_trait]
impl Tool for FileTool {
    fn name(&self) -> &str {
        "operate_file"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "operate_file",
                "description": "读取、写入或删除本地文件系统中的文件。仅支持文本文件。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "文件的绝对或相对路径" },
                        "operation": { "type": "string", "description": "要进行的操作：read / write / delete" },
                        "content": { "type": "string", "description": "write 时写入的内容，留空则创建空文件" },
                        "offset": { "type": "integer", "description": "read 时的起始行（1 起），默认 1" },
                        "limit": { "type": "integer", "description": "read 时最多读取的行数，默认不限" }
                    },
                    "required": ["file", "operation"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let file = args["file"].as_str().unwrap_or("");
        let operation = args["operation"].as_str().unwrap_or("");
        match operation {
            "read" => {
                let offset = args["offset"].as_u64().map(|v| v as usize);
                let limit = args["limit"].as_u64().map(|v| v as usize);
                notify(ctx, &format!("🔧读取：{file}")).await;
                read_text(file, offset, limit)
            }
            "write" => {
                if crate::util::denied_path(file) {
                    return format!("❌ 拒绝写入敏感路径 {file}（配置/密钥文件，请手动修改）");
                }
                // content 缺失或为 null 时都不能把已有文件清空，必须显式给空串才允许覆盖
                if args["content"].as_str().is_none()
                    && fs::metadata(file).map(|m| m.len() > 0).unwrap_or(false)
                {
                    return format!(
                        "❌ 未提供 content，拒绝覆盖非空文件 {file}（要清空请显式传空字符串）"
                    );
                }
                let content = args["content"].as_str().unwrap_or("");
                if content.chars().count() > MAX_WRITE_CHARS {
                    return format!(
                        "❌ 写入内容过长（{} 字符 > {MAX_WRITE_CHARS}）",
                        content.chars().count()
                    );
                }
                // 文件已存在时先确认不是二进制，避免覆盖破坏数据；不存在则允许新建
                if fs::metadata(file).is_ok() {
                    match is_binary(file) {
                        Err(e) => return e,
                        Ok(true) => return format!("❌ 无法写入 {file}：这是二进制文件"),
                        Ok(false) => {}
                    }
                }
                let brief = match content.is_empty() {
                    true => "(空内容)".to_string(),
                    false => preview(content, 300),
                };
                notify(ctx, &format!("✏️写入：{file}\n{brief}")).await;
                // 与 edit_file 共用一把锁：否则「edit 读旧内容 → write 覆盖 → edit 写回」
                // 会让写入凭空消失
                let _guard = EDIT_LOCK.lock().await;
                match crate::util::write_text_atomic(file, content) {
                    Ok(_) => format!("写入成功: {file}"),
                    Err(e) => format!("写入失败 {file}: {e}"),
                }
            }
            "delete" => {
                if crate::util::denied_path(file) {
                    return format!("❌ 拒绝删除敏感路径 {file}（配置/密钥文件）");
                }
                notify(ctx, &format!("🗑️删除：{file}")).await;
                match fs::remove_file(file) {
                    Ok(_) => format!("✅删除成功: {file}"),
                    Err(e) => format!("❌删除失败 {file}: {e}"),
                }
            }
            _ => format!("未知操作: {operation}"),
        }
    }
}

/// 精确字符串替换，只输出改动片段，节省 token。
pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "精确替换文件中的一段文本。old_string 必须在文件中唯一出现。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "文件的绝对或相对路径" },
                        "old_string": { "type": "string", "description": "要被替换的原文，必须唯一" },
                        "new_string": { "type": "string", "description": "替换后的内容" }
                    },
                    "required": ["file", "old_string", "new_string"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let file = args["file"].as_str().unwrap_or("");
        let old = args["old_string"].as_str().unwrap_or("");
        let new = args["new_string"].as_str().unwrap_or("");

        if crate::util::denied_path(file) {
            return format!("❌ 拒绝编辑敏感路径 {file}（配置/密钥文件，请手动修改）");
        }
        if old.is_empty() {
            return "❌ old_string 不能为空".to_string();
        }
        if new.chars().count() > MAX_WRITE_CHARS {
            return format!(
                "❌ new_string 过长（{} 字符 > {MAX_WRITE_CHARS}）",
                new.chars().count()
            );
        }
        if !std::path::Path::new(file).exists() {
            return format!("❌ 文件不存在: {file}");
        }
        // 大小先看一眼：整个文件要读进内存，还要再生成两份副本
        if let Ok(meta) = fs::metadata(file)
            && meta.len() > MAX_EDIT_BYTES
        {
            return format!(
                "❌ 文件过大（{:.1}MB > {}MB），edit_file 不适合改这么大的文件",
                meta.len() as f64 / 1024.0 / 1024.0,
                MAX_EDIT_BYTES / 1024 / 1024
            );
        }
        match is_binary(file) {
            Err(e) => return e,
            Ok(true) => return format!("❌ 无法编辑 {file}：这是二进制文件"),
            Ok(false) => {}
        }

        notify(
            ctx,
            &format!(
                "📝编辑：{file}\n{} → {}",
                preview(old, 150),
                preview(new, 150)
            ),
        )
        .await;

        let _guard = EDIT_LOCK.lock().await;
        let raw = match fs::read_to_string(file) {
            Ok(c) => c,
            Err(e) => return format!("读取失败 {file}: {e}"),
        };
        // CRLF 文件：读取时统一成 \n 再匹配，写回时还原，
        // 否则模型照读到内容构造的 old_string 在 CRLF 文件里永远匹配不上
        let crlf = raw.contains("\r\n");
        let content = if crlf { raw.replace("\r\n", "\n") } else { raw };
        let old = if crlf {
            old.replace("\r\n", "\n")
        } else {
            old.to_string()
        };
        let new = if crlf {
            new.replace("\r\n", "\n")
        } else {
            new.to_string()
        };
        let old = old.as_str();
        let new = new.as_str();

        // 定位：只允许唯一匹配，避免改错位置
        let pos = match content.matches(old).count() {
            0 => {
                // 用首行定位，方便排查空白 / 换行 / 全角半角差异
                let first_line = old.lines().next().unwrap_or(old);
                let hint = match content.find(first_line) {
                    Some(hit) => {
                        let line = line_of(&content, hit);
                        format!(
                            "文件第 {line} 行有相同的开头，请检查空白或换行差异：\n{}",
                            context_around(&content, line, 2)
                        )
                    }
                    None => format!("old_string 的首行在文件中不存在：{first_line}"),
                };
                return format!(
                    "❌ 未找到要替换的内容，请确认 old_string 与文件完全一致。\n{hint}"
                );
            }
            1 => content.find(old).unwrap_or(0),
            n => return format!("❌ old_string 匹配到 {n} 处，请提供更长的唯一上下文"),
        };

        let start = line_of(&content, pos);
        let end = start + old.lines().count().saturating_sub(1);
        let updated = content.replacen(old, new, 1);
        let updated = if crlf {
            updated.replace('\n', "\r\n")
        } else {
            updated
        };
        match crate::util::write_text_atomic(file, &updated) {
            Ok(_) if start == end => format!("✅ 编辑成功: {file}（第 {start} 行）"),
            Ok(_) => format!("✅ 编辑成功: {file}（第 {start}-{end} 行）"),
            Err(e) => format!("写入失败 {file}: {e}"),
        }
    }
}
