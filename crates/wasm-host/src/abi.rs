//! 组件契约绑定（bindgen）：wt 两套 world + 最小 WASI 子集。
//!
//! ## 为什么是两套 world
//!
//! `wt@1.0.0` 的 `plugin` world 只导出 `core`；本仓库给 `ui`（页面声明）与
//! `hooks`（事件钩子）各加了一个接口，并放在 `plugin-full` world 里。
//! 纯工具组件（windtoolkit 的 14 个）按 `plugin` 装载，带页面的组件按
//! `plugin-full` 装载——**没有第三种组合**：一个组件要么只有工具，要么
//! 工具 + 页面 + 钩子。
//!
//! 装载顺序是先试 `plugin-full`、失败再退 `plugin`：`plugin` 的导出面是
//! `plugin-full` 的子集，所以"导出多的"必须先试，否则带页面的组件会被
//! 当成纯工具装载、页面永远拿不到。
//!
//! ## 为什么不引 wasmtime-wasi
//!
//! 它的 p2 feature 硬绑 `wasmtime/async`，会拉进 wasmtime-internal-fiber
//! （含 C 文件，必须 MSVC 编译）。这里只实现组件 std 真正 import 的那几个
//! WASI 接口（clocks / poll / random），cli 与 streams 是资源桩——**没有
//! `wasi:filesystem`，没有 `wasi:sockets`**，组件拿不到文件与套接字，
//! 只能走 `host.call`。

/// 纯工具组件（导出 core，导入 host）。
pub mod wt {
    wasmtime::component::bindgen!({
        path: "wit-wt",
        world: "plugin",
        imports: { default: trappable },
    });
}

/// 带页面与钩子的组件（导出 core + ui + hooks）。
pub mod wt_full {
    wasmtime::component::bindgen!({
        path: "wit-wt",
        world: "plugin-full",
        imports: { default: trappable },
    });
}

/// 组件 std 需要的 WASI 子集。只实现时钟、轮询与随机种子。
pub mod wasi {
    wasmtime::component::bindgen!({
        path: "wit-wasi",
        world: "wasi-min",
        imports: { default: trappable },
        with: {
            "wasi:io/poll.pollable": crate::wasi_shim::Pollable,
            "wasi:io/error.error": crate::wasi_shim::WasiError,
            "wasi:io/streams.input-stream": crate::wasi_shim::InputStream,
            "wasi:io/streams.output-stream": crate::wasi_shim::OutputStream,
            "wasi:cli/terminal-input.terminal-input": crate::wasi_shim::TerminalInput,
            "wasi:cli/terminal-output.terminal-output": crate::wasi_shim::TerminalOutput,
        },
    });
}
