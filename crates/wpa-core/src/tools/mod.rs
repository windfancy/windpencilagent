//! 内置工具：`read` / `write` / `edit` / `bash`，外加一个**条件性**的 `use`。
//!
//! 只保留 pi 式内核必需的最小集合（§2.4 的减法）：
//! 文件读、文件写、文件改、命令执行。其余能力（搜索、抓取、todo、plan …）
//! 一律做成组件——内核不预留"以后可能会用"的钩子。
//!
//! `use` 是例外，但也不破坏这条：它不带任何业务能力，只是"按名字转调一个
//! 已经装好的 [`Tool`]"。没有扩展工具时装配层根本不注册它。

pub mod bash;
pub mod fs;
pub mod r#use;

pub use bash::BashTool;
pub use fs::{EditTool, ReadTool, WriteTool};
pub use r#use::UseTool;

/// 单次工具输出给模型的字符上限。超出被截断并显式标注。
pub const MAX_TOOL_OUTPUT: usize = 16_000;

/// 截断并把"截了多少"写清楚——静默截断会让模型以为看到了全文。
///
/// **保留头尾，砍中间**。只留开头是错的：命令报错、编译失败、堆栈栈顶
/// 几乎都在输出末尾，砍掉尾巴等于把最需要的诊断信息丢给模型看不见。
/// 头部 2/3、尾部 1/3：开头通常是"做了什么"（命令回显、统计摘要），
/// 结尾通常是"结果如何"（错误、退出状态），尾部略少但仍必留。
pub fn truncate(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    // max 极小时也要能各分到一点，避免 head/tail 为 0 导致只剩一行说明。
    let budget = max.max(2);
    let head_n = budget * 2 / 3;
    let tail_n = budget - head_n;
    let head: String = text.chars().take(head_n).collect();
    let tail: String = text.chars().skip(total - tail_n).collect();
    format!(
        "{head}\n…（已截断：原文 {total} 字符，省略中间 {} 字符；此处保留前 {head_n} 与后 {tail_n} 字符）…\n{tail}",
        total.saturating_sub(budget)
    )
}
