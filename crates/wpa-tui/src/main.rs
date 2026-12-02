//! 终端前端入口。
//!
//! 只做两件事：把命令行参数解析成动作（`cli.rs`），
//! 或者在没有子命令时把 `Vec<PageSpec>` 画成字符界面（`tui.rs`）。
//!
//! 内核（`wpa-core`）不知道本 crate 存在；本 crate 只依赖 engine + ui-model。

mod cli;
mod tui;

fn main() -> anyhow::Result<()> {
    cli::main()
}
