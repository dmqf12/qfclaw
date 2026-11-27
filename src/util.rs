//! 通用工具：JSON 文件读写、进程内锁、文件名与路径处理。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use once_cell::sync::Lazy;
use serde_json::Value;

use crate::log;

/// 读取并解析 JSON 文件。
pub fn read_json_file(path: &str) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("读取 {path} 失败"))?;
    serde_json::from_str(&text).with_context(|| format!("解析 {path} 失败"))
}

/// 读取 JSON 文件里的顶层字段（必须是对象）。
pub fn read_json_section(path: &str, key: &str) -> Result<Value> {
    let json = read_json_file(path)?;
    match json.get(key) {
        Some(value) if value.is_object() => Ok(value.clone()),
        Some(_) => Err(anyhow!("{path} 中的 {key} 不是对象")),
        None => Err(anyhow!("{path} 缺少 {key}")),
    }
}

/// 把会话键 / 子代理 id 转成文件名安全的形式（`/`、`\` 会让路径变成子目录）。
pub fn file_key(key: &str) -> String {
    key.replace(['/', '\\'], "_")
}

/// 明显的配置 / 密钥路径：写入、编辑、删除、外发都要拒绝。
pub fn denied_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    const DENIED: &[&str] = &[
        "config/",
        "bot.json",
        "models.json",
        "wss.json",
        ".ssh/",
        ".gnupg/",
        ".env",
        "id_rsa",
    ];
    DENIED.iter().any(|pattern| lower.contains(pattern))
}

/// 当前 unix 时间戳（秒）。
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 原子写入：临时文件 + sync + rename，`fill` 负责往临时文件里写内容。
///
/// 写完 `sync_all` 再 rename：否则掉电可能留下 0 字节的目标文件
/// （读取侧会把损坏文件改名成 `.corrupt`，会话历史就整段丢了）。
fn write_atomic(path: &str, fill: impl FnOnce(&std::fs::File) -> Result<()>) -> Result<()> {
    let parent = std::path::Path::new(path)
        .parent()
        .map(std::path::Path::to_path_buf);
    if let Some(dir) = &parent {
        std::fs::create_dir_all(dir)?;
    }
    // 临时名带 pid + 随机数：并发写同一路径时不会互相踩半截文件
    let tmp = format!("{path}.{}.{}.tmp", std::process::id(), fastrand::u32(..));
    // 沿用已有文件的权限：否则 0600 的密钥会被放宽成 0644，脚本也会丢掉可执行位
    let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    let result = (|| -> Result<()> {
        let file = std::fs::File::create(&tmp)?;
        if let Some(permissions) = permissions.clone() {
            let _ = file.set_permissions(permissions);
        }
        fill(&file)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = result {
        // 失败时清理临时文件，避免 messages/ 下堆积孤儿文件
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // 目录项也落盘，保证 rename 本身持久化（失败不影响正确性）
    if let Some(dir) = parent
        && let Ok(dir) = std::fs::File::open(dir)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// 原子写入文本。
pub fn write_text_atomic(path: &str, text: &str) -> Result<()> {
    use std::io::Write;

    write_atomic(path, |file| {
        let mut file = file;
        file.write_all(text.as_bytes())?;
        Ok(())
    })
}

/// 原子写入 JSON：自动创建父目录，临时文件 + rename。
pub fn write_json_atomic(path: &str, value: &Value) -> Result<()> {
    write_atomic(path, |file| {
        serde_json::to_writer_pretty(file, value)?;
        Ok(())
    })
}

/// 截断过长文本，只保留末尾 `max` 个字符（工具输出、对话摘要都靠它压体积）。
pub fn truncate_tail(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    // 从第 total-max 个字符开始保留，正好留 max 个字符
    let cut = text
        .char_indices()
        .nth(total.saturating_sub(max))
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    text[cut..].to_string()
}

/// 按 key 分配的进程内互斥锁：同一个 key 永远拿到同一把。
///
/// 用来串行化「读文件 → 修改 → 写回」这类读改写。锁不回收——key 的数量
/// 与会话数同阶，为此引入弱引用不值得。
pub fn key_lock(key: &str) -> Arc<Mutex<()>> {
    static LOCKS: Lazy<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
        Lazy::new(|| Mutex::new(HashMap::new()));
    LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 加锁（锁中毒时继续用：数据本身没坏，只是持锁线程 panic 过）。
pub fn lock(lock: &Mutex<()>) -> MutexGuard<'_, ()> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一个 JSON 对象文件。
///
/// 三个存储（会话、长期记忆、子代理）以前各写一份「读 → 补默认值 → 损坏备份
/// → 原子写」，备份策略还不一致；统一到这里，调用方只提供路径与默认结构。
pub struct JsonStore {
    path: String,
}

impl JsonStore {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// 读取文档，文件不存在返回 `None`。
    ///
    /// 内容损坏时备份成 `<path>.corrupt.<随机>` 后返回 `None`（保留证据、不覆盖）；
    /// 其它 IO 错误返回 `Err`——读失败绝不能当成空文档，否则下一次写入
    /// 会用空内容覆盖掉真实数据。
    pub fn read(&self) -> Result<Option<Value>> {
        let path = self.path.as_str();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow!("读取 {path} 失败：{e}")),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.is_object() => Ok(Some(value)),
            _ => {
                let backup = format!("{path}.corrupt.{:08x}", fastrand::u32(..));
                log::error("store", format!("{path} 内容损坏，已备份为 {backup}"));
                if let Err(e) = std::fs::rename(path, &backup) {
                    log::error("store", format!("备份损坏的文件失败 {path}：{e}"));
                }
                Ok(None)
            }
        }
    }

    /// 读取文档，不存在时用 `empty` 生成默认结构。
    pub fn read_or(&self, empty: impl FnOnce() -> Value) -> Result<Value> {
        Ok(self.read()?.unwrap_or_else(empty))
    }

    /// 原子写入（临时文件 + sync + rename，沿用原文件权限）。
    pub fn write(&self, doc: &Value) -> Result<()> {
        write_json_atomic(&self.path, doc)
    }
}
