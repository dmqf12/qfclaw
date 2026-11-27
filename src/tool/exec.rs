//! 命令执行工具，以及超时/中止后转入后台的任务管理（`op_task`）。

use std::collections::HashMap;
use std::fs;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use once_cell::sync::Lazy;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant, timeout};

use super::{MAX_OUTPUT_CHARS, Tool, ToolContext, notify};
use crate::channel::{MsgKind, OutboundMessage};
use crate::util::truncate_tail;

/// 进程组守卫：工具被中断（子代理被 kill、任务 future 被丢弃）时，
/// 连同 `bash -c` 里的子进程一起结束，避免 `sleep` 之类变成孤儿进程。
struct GroupGuard(Option<u32>);

impl GroupGuard {
    /// 进程已被接管（正常结束或转入后台任务表）时解除守卫。
    fn release(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("kill -KILL -- -{pid} 2>/dev/null"))
                .status();
        }
    }
}

pub struct ExecTool;

/// 追加输出，只保留最新的 `MAX_OUTPUT_CHARS` 个字符；返回是否真的截断过。
async fn push_output(target: &Arc<Mutex<String>>, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut lock = target.lock().await;
    lock.push_str(text);
    if lock.chars().count() > MAX_OUTPUT_CHARS {
        *lock = truncate_tail(&lock, MAX_OUTPUT_CHARS);
        return true;
    }
    false
}

/// 增量 UTF-8 解码器。
///
/// 命令输出按 1024 字节分块读取，多字节字符（中文、emoji）可能正好被切在
/// 两块之间，直接对每块做 `from_utf8_lossy` 会得到 `�`。
/// 这里把没凑齐的尾巴留到下一块再解，只有真正非法的字节才替换成 `�`。
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    /// 送入一块字节，返回其中已经完整、可以显示的部分。
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        self.decode(false)
    }

    /// 输入结束：把剩余字节按尽力而为的方式解码。
    fn finish(&mut self) -> String {
        self.decode(true)
    }

    fn decode(&mut self, finished: bool) -> String {
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.pending.clear();
                    return text;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if let Ok(prefix) = std::str::from_utf8(&self.pending[..valid]) {
                        text.push_str(prefix);
                    }
                    match e.error_len() {
                        // 明确的非法字节：替换后继续
                        Some(len) => {
                            text.push('�');
                            self.pending.drain(..valid + len);
                        }
                        // 只是数据不够：留着等下一块（输入结束时按坏字节处理）
                        None if !finished => {
                            self.pending.drain(..valid);
                            return text;
                        }
                        None => {
                            text.push('�');
                            self.pending.clear();
                            return text;
                        }
                    }
                }
            }
        }
    }
}

/// 命令的结束方式。
enum Outcome {
    Done(std::io::Result<std::process::ExitStatus>),
    Timeout,
    Cancelled,
}

#[async_trait]
impl Tool for ExecTool {
    fn name(&self) -> &str {
        "exec"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "exec",
                "description": "执行命令。如果在指定时间内未完成，将返回当前输出并转入后台运行。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的命令" },
                        "timeout": { "type": "integer", "description": "最大等待时长（秒），默认 10", "default": 10 }
                    },
                    "required": ["command"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        run(&args, ctx).await
    }
}

async fn run(args: &Value, ctx: &ToolContext) -> String {
    // 取消令牌要在最前面拿：等到 spawn 完再拿，落在这段窗口里的 /stop 会被漏掉
    let cancel = ctx.cancel_token().await;
    // 顺手回收已结束的任务（僵尸进程与残留目录）
    prune_tasks().await;

    let cmd_text = args["command"].as_str().unwrap_or("");
    // 钳制到 1–6000 秒：0 等于立刻转后台，超大值会把工具调用挂死
    let timeout_secs = args["timeout"].as_u64().unwrap_or(10).clamp(1, 6000);
    let task_id = format!("{:08x}", fastrand::u32(..));
    // 绝对路径：避免命令内 cd 切换目录后相对路径失效
    let task_dir = match std::env::current_dir() {
        Ok(dir) => dir.join("../qfclawtask").join(&task_id),
        Err(e) => return format!("❌ 无法定位工作目录: {e}"),
    };
    let abs_task_dir = task_dir.to_string_lossy().to_string();

    // 执行提示（子代理上下文不发）：命令结束后这条消息会被结果原地替换，
    // 所以这里不设 TTL，由结果流程统一安排展示时长
    let start_msg = format!("⚡️执行：{}  ⌚️超时：{}", cmd_text, timeout_secs);
    if !ctx.silent
        && let Ok(id) = ctx
            .channel
            .send(
                OutboundMessage::text(ctx.chat_id.clone(), &start_msg)
                    .kind(MsgKind::Text)
                    .fold(),
            )
            .await
    {
        ctx.remember_notice(id, &start_msg).await;
    }

    // 准备脚本：激活虚拟环境后再执行命令
    if let Err(e) = fs::create_dir_all(&abs_task_dir) {
        return format!("❌ 创建任务目录失败: {e}");
    }
    // `exec 2>&1` 把整段脚本的 stderr 并到 stdout：分开读需要先读完一路才会读另一路，
    // 子进程写满 stderr 管道（64KB）就会死锁
    // `exec 2>&1` 放第一行：之后（包括激活虚拟环境）的 stderr 都并入 stdout；
    // 放在 source 后面会让激活失败的信息被丢进 /dev/null
    let script = format!(
        "exec 2>&1\nsource pyvenv/bin/activate || echo '⚠️ venv 激活失败，使用系统 python'\n{cmd_text}\n"
    );
    if let Err(e) = fs::write(format!("{abs_task_dir}/exec.sh"), script) {
        return format!("❌ 写入执行脚本失败: {e}");
    }

    // 启动命令
    let mut child = match Command::new("bash")
        .arg(format!("{abs_task_dir}/exec.sh"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // 独立进程组：取消时可以连同子进程一起结束
        .process_group(0)
        // 任务被取消/超时丢弃时一并结束子进程，避免残留
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return format!("❌ 启动命令失败: {e}"),
    };

    // 进程组 pid 与 bash 一致（process_group(0) 让它成为组长）
    let mut group = GroupGuard(child.id());

    let mut reader = child.stdout.take().unwrap();

    // 异步捕获输出（stderr 已在脚本里并入 stdout），只保留最新部分
    let output = Arc::new(Mutex::new(String::new()));
    // 读取任务是否已读到 EOF
    let read_done = Arc::new(AtomicBool::new(false));
    let read_done_writer = read_done.clone();
    // 是否发生过截断：只有真的丢过内容才给模型加提示
    let truncated = Arc::new(AtomicBool::new(false));
    let truncated_writer = truncated.clone();
    let output_writer = output.clone();
    // 读到 EOF 说明脚本进程的输出端全关了，任务目录没用了，立刻删掉
    // （转后台的任务也走这里，否则要等下次 exec/op_task 触发 refresh 才清）
    let dir_reader = abs_task_dir.clone();
    let mut reader = tokio::spawn(async move {
        let mut decoder = Utf8Decoder::default();
        let mut buf = [0u8; 1024];
        loop {
            let n = match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            if push_output(&output_writer, &decoder.push(&buf[..n])).await {
                truncated_writer.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if push_output(&output_writer, &decoder.finish()).await {
            truncated_writer.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        read_done_writer.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = fs::remove_dir_all(&dir_reader);
    });

    // 等待：正常结束 / 超时 / 取消
    let outcome = tokio::select! {
        _ = cancel.cancelled() => Outcome::Cancelled,
        r = timeout(Duration::from_secs(timeout_secs), child.wait()) => match r {
            Ok(wait) => Outcome::Done(wait),
            Err(_) => Outcome::Timeout,
        },
    };

    // 超时/取消与进程退出可能同时发生：先确认进程是不是真的还在跑，
    // 已退出的命令必须走完成流程（否则会被当成"用户中止"塞进后台任务表）
    let outcome = match outcome {
        Outcome::Done(wait) => Outcome::Done(wait),
        other => match child.try_wait() {
            Ok(Some(status)) => Outcome::Done(Ok(status)),
            _ => other,
        },
    };

    match outcome {
        Outcome::Done(wait) => {
            group.release();
            // 进程退出时管道里可能还有没读完的输出（stderr 尤其明显），
            // 等读取任务读到 EOF 再取结果；最多 2 秒，避免孙进程占着管道不放
            if timeout(Duration::from_secs(2), &mut reader).await.is_err() {
                // 等不到 EOF 就结束读取任务，否则管道读端与缓冲区永远不释放
                reader.abort();
            }
            let log = output.lock().await.clone();
            // code() 为 None 表示被信号终止，不能当成成功
            let code = match wait {
                Ok(status) => exit_code(status),
                Err(_) => -1,
            };
            let _ = fs::remove_dir_all(&abs_task_dir);
            // 输出真的被裁剪过才提示，长度恰好等于上限时不该说"已截断"
            let log = if truncated.load(std::sync::atomic::Ordering::Relaxed) {
                format!("（输出已截断，仅保留最后 {MAX_OUTPUT_CHARS} 字符）\n{log}")
            } else {
                log
            };
            format!("⚡任务完成 ({}):\n{}", code_text(code), log)
        }
        // 超时与用户中止都保留现场：进程转入后台，由 operate_task 继续管理
        outcome @ (Outcome::Timeout | Outcome::Cancelled) => {
            let pid = child.id();
            group.release();
            TASKS.lock().await.insert(
                task_id.clone(),
                TaskHandle {
                    seq: NEXT_SEQ.fetch_add(1, Ordering::Relaxed),
                    chat: ctx.chat_id.clone(),
                    child: Some(child),
                    pid,
                    dir: task_dir.clone(),
                    output: output.clone(),
                    done: read_done.clone(),
                    finished_at: None,
                    finished: None,
                },
            );
            // 插入后再回收一次：批量的短 timeout 会把表撑大
            prune_tasks().await;
            let log = output.lock().await.clone();
            let msg = match outcome {
                Outcome::Timeout => format!("⏳任务超时转入后台，ID: {task_id}"),
                _ => format!("⏸ 用户中止，任务已转入后台，ID: {task_id}"),
            };
            format!("{}\n当前输出:\n{}", msg, log)
        }
    }
}

// ---------------------------------------------------------------------------
// 后台任务：exec 超时/被中止后，进程连同输出留在任务表里，由 `op_task` 接管
// ---------------------------------------------------------------------------

/// 后台任务表上限：模型可以用很短的 timeout 批量转后台，表不能无限长。
const MAX_TASKS: usize = 32;

/// 任务创建序号：超过上限时按它淘汰最早的（HashMap 自身的顺序是随机的）。
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// 转入后台的任务。
struct TaskHandle {
    /// 创建序号，淘汰时用。
    seq: u64,
    /// 所属会话：任务只在创建它的会话里可见。
    chat: String,
    /// 运行中的进程；已结束时置 `None`（进程已被回收）。
    child: Option<Child>,
    /// 最新输出，运行期间由读取任务持续写入。
    output: Arc<Mutex<String>>,
    /// 进程组 id，终止时连同子进程一起结束。
    pid: Option<u32>,
    /// 任务目录（`qfclawtask/<id>`），任务结束后一并删除。
    dir: std::path::PathBuf,
    /// 读取任务是否已经把管道读到 EOF（进程退出后尾部输出可能还在路上）。
    done: Arc<AtomicBool>,
    /// 发现进程退出的时刻：等不到 EOF 时用它兜底，避免永远不冻结快照。
    finished_at: Option<Instant>,
    /// 已结束任务的收尾快照 `(退出码, 输出)`，等 `op_task check` 取回。
    ///
    /// 有快照就说明进程已经回收，此时任务不再是僵尸，
    /// 但输出要留着——模型常在转后台后又跑别的命令，回头才来取结果。
    finished: Option<(i32, String)>,
}

impl TaskHandle {
    /// 进程已结束就回收它并留下输出快照；还在跑则什么都不做。
    ///
    /// 不回收的话 `Child` 会一直留在表里（僵尸进程），目录也不会删。
    async fn refresh(&mut self) {
        if self.finished.is_some() {
            return;
        }
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let Ok(Some(status)) = child.try_wait() else {
            return;
        };
        // 进程退出时管道里可能还有没读完的输出：等读取任务读完（最多 2 秒），
        // 否则快照会缺尾部，而条目随后被删，那些输出就永远读不到了
        let died = *self.finished_at.get_or_insert_with(Instant::now);
        if !self.done.load(Ordering::Relaxed) && died.elapsed() < Duration::from_secs(2) {
            return;
        }
        let log = self.output.lock().await.clone();
        self.finished = Some((exit_code(status), truncate_tail(&log, MAX_OUTPUT_CHARS)));
        self.child = None;
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 全部后台任务，key 为 `task_id`（会话靠 [`TaskHandle::chat`] 区分）。
static TASKS: Lazy<Mutex<HashMap<String, TaskHandle>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// 回收已结束的后台任务，并淘汰超出上限的最早任务。
///
/// 回收是全局的（僵尸进程不能留），但 `op_task` 只看本会话的任务。
async fn prune_tasks() {
    let mut tasks = TASKS.lock().await;
    // 已结束：回收进程、删目录，只留输出快照给 `op_task check`
    for task in tasks.values_mut() {
        task.refresh().await;
    }
    // 超上限时按创建序号淘汰最早的：还在跑的连进程组一起结束
    while tasks.len() > MAX_TASKS {
        let Some(oldest) = tasks
            .iter()
            .min_by_key(|(_, task)| task.seq)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        if let Some(task) = tasks.remove(&oldest) {
            // 已结束的任务进程组早已消失，再 kill 可能误伤复用了同一 pid 的进程
            if task.child.is_some() {
                kill_group(task.pid);
            }
            let _ = fs::remove_dir_all(&task.dir);
        }
    }
}

/// 退出码文案：`code()` 为 `None` 表示被信号杀死。
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

/// 退出码的展示：信号终止时别写成「Code -1」。
fn code_text(code: i32) -> String {
    if code < 0 {
        "被信号终止".to_string()
    } else {
        format!("Code {code}")
    }
}

/// 结束整个进程组（避免 bash 下的子进程残留）。
fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    let _ = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("kill -KILL -- -{pid} 2>/dev/null"))
        .status();
}

pub struct TaskTool;

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "op_task"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "op_task",
                "description": "查看后台任务的输出或终止它。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "exec 函数返回的任务唯一标识符" },
                        "order": { "type": "string", "enum": ["check", "kill"], "description": "操作类型：check 获取输出；kill 终止任务" }
                    },
                    "required": ["task_id", "order"]
                }
            }
        })
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let task_id = args["task_id"].as_str().unwrap_or("");
        let order = args["order"].as_str().unwrap_or("check");
        // 先校验指令：认不出的 order 不能把任务从表里摘掉（否则进程组和目录都会泄漏）
        if !matches!(order, "check" | "kill") {
            return format!("❌ 未知指令：{order}（只能是 check 或 kill）");
        }
        let chat = ctx.chat_id.as_str();
        notify(ctx, &format!("👌🏻查询：{task_id}")).await;

        let mut tasks = TASKS.lock().await;
        // 任务按会话隔离：别的会话的任务既看不到也停不了
        let Some(key) = tasks
            .iter()
            .find(|(id, task)| id.as_str() == task_id && task.chat == chat)
            .map(|(id, _)| id.clone())
        else {
            return "❌ 错误：未找到任务".to_string();
        };
        let Some(mut task) = tasks.remove(&key) else {
            return "❌ 错误：未找到任务".to_string();
        };

        match order {
            "kill" => {
                // 条目已经从表里摘出来，锁内只剩锁本身的持有；真正的等待放到锁外，
                // 否则一个卡死的任务会把所有会话的 exec / op_task 一起堵住
                drop(tasks);
                if let Some(mut child) = task.child.take() {
                    // 连同进程组一起结束，避免 bash 下的命令残留
                    kill_group(task.pid);
                    let _ = child.kill().await;
                    // 等子进程真正回收，再删目录：否则运行中的命令可能在目录里重建文件。
                    // 最多等 3 秒，卡死不响应的进程不能一直占着
                    let _ = timeout(Duration::from_secs(3), child.wait()).await;
                }
                let _ = fs::remove_dir_all(&task.dir);
                // 已结束的任务：把退出码和输出交回去，别让结果凭空消失
                return match task.finished {
                    Some((code, log)) => format!(
                        "✅ 任务已结束 ({}):\n{log}\n（已清理任务 {task_id}）",
                        code_text(code)
                    ),
                    None => format!("🛑 终止任务：{task_id}"),
                };
            }
            "check" => {
                task.refresh().await;
                // 已结束：回传退出码与输出，条目就此移除，避免任务表无限增长
                if let Some((code, log)) = task.finished {
                    return format!("✅ 任务已结束 ({}):\n{log}", code_text(code));
                }
                let log = task.output.lock().await.clone();
                tasks.insert(key, task);
                if log.is_empty() {
                    "等待输出...".to_string()
                } else {
                    truncate_tail(&log, MAX_OUTPUT_CHARS)
                }
            }
            _ => unreachable!("order 已在前面校验"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 进程结束后 `refresh` 要留快照（退出码 + 输出），且解除对 child 的持有。
    #[tokio::test]
    async fn refresh_keeps_output_snapshot() {
        let child = Command::new("bash")
            .arg("-c")
            .arg("echo hello; exit 3")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut task = TaskHandle {
            seq: 1,
            chat: "test".to_string(),
            child: Some(child),
            output: Arc::new(Mutex::new("hello".to_string())),
            pid: None,
            dir: std::path::PathBuf::from("/tmp/qfclaw-nonexistent-dir"),
            done: Arc::new(AtomicBool::new(true)),
            finished_at: None,
            finished: None,
        };
        task.refresh().await;

        let (code, log) = task.finished.clone().expect("应当留下快照");
        assert_eq!(code, 3);
        assert_eq!(log, "hello");
        assert!(task.child.is_none(), "进程应已回收");
    }

    /// 还在跑的任务不能被误判为结束。
    #[tokio::test]
    async fn refresh_ignores_running_process() {
        let child = Command::new("bash")
            .arg("-c")
            .arg("sleep 0.5")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut task = TaskHandle {
            seq: 1,
            chat: "test".to_string(),
            child: Some(child),
            output: Arc::new(Mutex::new(String::new())),
            pid: None,
            dir: std::path::PathBuf::from("/tmp/qfclaw-nonexistent-dir"),
            done: Arc::new(AtomicBool::new(true)),
            finished_at: None,
            finished: None,
        };
        task.refresh().await;
        assert!(task.finished.is_none());
        assert!(task.child.is_some());
        // 清理：别把测试进程留在后台
        if let Some(mut child) = task.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    /// 已结束的任务不能被回收流程删掉：模型可能过一会儿才来取结果。
    #[tokio::test]
    async fn prune_keeps_finished_task() {
        let child = Command::new("bash")
            .arg("-c")
            .arg("echo kept")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        TASKS.lock().await.insert(
            "prune-test".to_string(),
            TaskHandle {
                seq: 1,
                chat: "test".to_string(),
                child: Some(child),
                output: Arc::new(Mutex::new("kept".to_string())),
                pid: None,
                dir: std::path::PathBuf::from("/tmp/qfclaw-nonexistent-dir"),
                done: Arc::new(AtomicBool::new(true)),
                finished_at: None,
                finished: None,
            },
        );

        prune_tasks().await;

        let mut tasks = TASKS.lock().await;
        let task = tasks
            .remove("prune-test")
            .expect("已结束任务应保留到 check 取回");
        let (code, log) = task.finished.expect("应当留下快照");
        assert_eq!(code, 0);
        assert_eq!(log, "kept");
    }

    #[test]
    fn code_text_marks_signal_exit() {
        assert_eq!(code_text(0), "Code 0");
        assert_eq!(code_text(-9), "被信号终止");
    }
}
