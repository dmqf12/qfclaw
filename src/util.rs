//! 通用工具：JSON 文件读取。

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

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

/// 当前 unix 时间戳（秒）。
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 原子写入 JSON：自动创建父目录，临时文件 + rename。
pub fn write_json_atomic(path: &str, value: &Value) -> Result<()> {
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    // 临时名带 pid + 随机数：并发写同一路径时不会互相踩半截文件
    let tmp = format!("{path}.{}.{}.tmp", std::process::id(), fastrand::u32(..));
    serde_json::to_writer_pretty(std::fs::File::create(&tmp)?, value)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
