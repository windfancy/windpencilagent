//! 内置四件套：`read` / `write` / `edit` / `bash`。
//!
//! 只保留 pi 式内核必需的最小集合（§2.4 的减法）：
//! 文件读、文件写、文件改、命令执行。其余能力（搜索、抓取、todo、plan …）
//! 一律做成组件——内核不预留"以后可能会用"的钩子。

pub mod bash;
pub mod fs;

pub use bash::BashTool;
pub use fs::{EditTool, ReadTool, WriteTool};

/// 单次工具输出给模型的字符上限。超出被截断并显式标注。
pub const MAX_TOOL_OUTPUT: usize = 16_000;

/// 截断并把"截了多少"写清楚——静默截断会让模型以为看到了全文。
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!(
        "{head}\n…（已截断：原文 {} 字符，此处显示前 {max} 字符）",
        text.chars().count()
    )
}
