//! 斜杠指令表：名字、说明、调度属性。
//!
//! 指令菜单（Telegram 的 `setMyCommands`）、消息分发（`main`）与指令实现
//! （`core::command`）都从这里取，新增一条指令只改这张表 + 写实现，
//! 不会出现「菜单里有、分发不认识」或「分发认识、菜单忘了加」。
//!
//! 放在顶层模块而不是 `core` 或 `channel` 里：两边都要用，
//! 谁依赖谁都会让分层变乱。

/// 一条指令。
pub struct Spec {
    /// 指令名（不带斜杠）。
    pub name: &'static str,
    /// 菜单里显示的一句话说明。
    pub desc: &'static str,
    /// 需要会话空闲：对话任务正在跑时直接拒绝（如 `/compact`）。
    pub needs_idle: bool,
    /// 会重置/删除当前会话的历史，分发前要先停掉正在跑的任务。
    pub resets_chat: bool,
    /// 由消息分发层直接处理，不进 `core::command`。
    pub in_dispatch: bool,
}

/// 全部指令，顺序即客户端菜单里的展示顺序。
pub const SPECS: &[Spec] = &[
    Spec {
        name: "new",
        desc: "✅开启新对话",
        needs_idle: false,
        resets_chat: true,
        in_dispatch: false,
    },
    Spec {
        name: "clear",
        desc: "🧹删除当前对话",
        needs_idle: false,
        resets_chat: true,
        in_dispatch: false,
    },
    Spec {
        name: "status",
        desc: "📊查看当前状态",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: false,
    },
    Spec {
        name: "compact",
        desc: "🗜压缩上下文",
        needs_idle: true,
        resets_chat: false,
        in_dispatch: false,
    },
    Spec {
        name: "context",
        desc: "📏设置上下文窗口",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: false,
    },
    Spec {
        name: "stop",
        desc: "🛑停止当前任务",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: true,
    },
    Spec {
        name: "reasoning",
        desc: "🧠选择推理模式",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: false,
    },
    Spec {
        name: "extra",
        desc: "🧩开关 extra 提示词",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: false,
    },
    Spec {
        name: "restart",
        desc: "🔄重新启动网关",
        needs_idle: false,
        resets_chat: false,
        in_dispatch: false,
    },
];

/// 按名字查指令。
pub fn find(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|spec| spec.name == name)
}

impl Spec {
    /// 这条指令会不会重置「当前会话」的历史。
    ///
    /// `/new` 在话题模式下是新建一个话题，当前会话不受影响，不用停任务。
    pub fn resets_current(&self, is_topic: bool) -> bool {
        self.resets_chat && !(self.name == "new" && is_topic)
    }
}
