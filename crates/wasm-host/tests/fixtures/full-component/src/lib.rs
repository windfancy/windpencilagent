//! full world 组件样板：把六个宿主能力全部走一遍，并刻意覆盖"钩子内回调工具"
//! 与"组件自己崩掉"两条边界。
//!
//! 它的用途是**验收宿主闸门**，不是业务示例：
//! - `full.probe` 工具依次调用 log / kv / filesystem / http / process / tools，
//!   把每一步成败编码进 summary，测试据此断言"注入了什么就只拿到什么"；
//! - `turn-start` 钩子里尝试 `tools.invoke`，把结果写进注记——用来证明宿主确实
//!   拒绝了钩子内回调（否则会重入同一 Store 死锁）；
//! - `before-tool` 载荷含 `boom` 时直接 panic，用来证明"组件崩了按 pass 处理、
//!   主循环不受影响"。
//!
//! 编译：
//! ```text
//! cd crates/wasm-host/tests/fixtures/full-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/full_component.wasm ../full.wasm
//! ```

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../../../../wit",
    world: "full-plugin",
});

use exports::windpencil::wpa::core::{
    Guest as CoreGuest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply,
    ToolRequest, ToolSpec,
};
use exports::windpencil::wpa::hooks::{EventKind, Guest as HooksGuest, PluginEvent, Verdict};
use exports::windpencil::wpa::ui::{Guest as UiGuest, View};
use windpencil::wpa::types::RiskTier;

// ---------------------------------------------------------------------------
// no_std 运行时配套（与 hello/guard 同源）
// ---------------------------------------------------------------------------

const HEAP_PAGES: usize = 4;

struct Bump {
    cursor: core::cell::UnsafeCell<usize>,
    limit: core::cell::UnsafeCell<usize>,
}

// wasm 实例内单线程，不存在并发访问；用 UnsafeCell 避免引入任何锁。
unsafe impl Sync for Bump {}

#[global_allocator]
static ALLOC: Bump = Bump {
    cursor: core::cell::UnsafeCell::new(0),
    limit: core::cell::UnsafeCell::new(0),
};

unsafe impl core::alloc::GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let cursor = &mut *self.cursor.get();
        let limit = &mut *self.limit.get();
        if *cursor == 0 {
            let prev = core::arch::wasm32::memory_grow(0, HEAP_PAGES);
            if prev == usize::MAX {
                return core::ptr::null_mut();
            }
            *cursor = prev * 65536;
            *limit = *cursor + HEAP_PAGES * 65536;
        }
        let align = layout.align().max(8);
        let start = (*cursor + align - 1) & !(align - 1);
        let end = match start.checked_add(layout.size()) {
            Some(e) => e,
            None => return core::ptr::null_mut(),
        };
        if end > *limit {
            return core::ptr::null_mut();
        }
        *cursor = end;
        start as *mut u8
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: core::alloc::Layout) {
        // bump 不回收：单次调用结束后整个实例被宿主丢弃。
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    // 这里刻意就是一个 trap：用来验证"组件崩了宿主不受影响"。
    core::arch::wasm32::unreachable()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(
    dest: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    n: usize,
) -> *mut core::ffi::c_void {
    let d = dest as *mut u8;
    let s = src as *const u8;
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(d.add(i), core::ptr::read_volatile(s.add(i)));
        i += 1;
    }
    dest
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(
    dest: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    n: usize,
) -> *mut core::ffi::c_void {
    let d = dest as *mut u8;
    let s = src as *const u8;
    if (d as usize) < (s as usize) {
        let mut i = 0usize;
        while i < n {
            core::ptr::write_volatile(d.add(i), core::ptr::read_volatile(s.add(i)));
            i += 1;
        }
    } else {
        let mut i = n;
        while i > 0 {
            i -= 1;
            core::ptr::write_volatile(d.add(i), core::ptr::read_volatile(s.add(i)));
        }
    }
    dest
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(
    dest: *mut core::ffi::c_void,
    c: i32,
    n: usize,
) -> *mut core::ffi::c_void {
    let d = dest as *mut u8;
    let byte = c as u8;
    let mut i = 0usize;
    while i < n {
        core::ptr::write_volatile(d.add(i), byte);
        i += 1;
    }
    dest
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(
    a: *const core::ffi::c_void,
    b: *const core::ffi::c_void,
    n: usize,
) -> i32 {
    let l = a as *const u8;
    let r = b as *const u8;
    let mut i = 0usize;
    while i < n {
        let x = core::ptr::read_volatile(l.add(i));
        let y = core::ptr::read_volatile(r.add(i));
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

/// Canonical ABI 的分配入口：`no_std` 组件必须自己导出。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cabi_realloc(
    old_ptr: *mut u8,
    old_len: usize,
    align: usize,
    new_len: usize,
) -> *mut u8 {
    let layout = match core::alloc::Layout::from_size_align(new_len, align) {
        Ok(l) => l,
        Err(_) => core::arch::wasm32::unreachable(),
    };
    let new_ptr = alloc::alloc::alloc(layout);
    if new_ptr.is_null() {
        core::arch::wasm32::unreachable();
    }
    if old_len > 0 {
        core::ptr::copy_nonoverlapping(
            old_ptr,
            new_ptr,
            if old_len < new_len { old_len } else { new_len },
        );
    }
    new_ptr
}

// ---------------------------------------------------------------------------
// 组件实现
// ---------------------------------------------------------------------------

/// 工具名：宿主按 `<namespace>.<action>` 约定登记。
const PROBE: &str = "full.probe";

struct Full;

impl CoreGuest for Full {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "full.probe".to_string(),
            name: "全能力探针".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "full".to_string(),
            description: "验收 full world 六个能力闸门与钩子边界".to_string(),
            capabilities: vec![],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 20,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: PROBE.to_string(),
            brief: "逐个探测宿主能力".to_string(),
            description: "依次调用 log/kv/filesystem/http/process/tools，把成败写进 summary。\
                          args 直接当作文件路径使用（样板不做 JSON 解析）。"
                .to_string(),
            input_schema: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#.to_string(),
            capabilities: vec!["probe".to_string()],
            risk: RiskTier::Low,
            concurrency_safe: false,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        if req.tool != PROBE {
            return Err(ToolError::InvalidArgs(format!("未知工具：{}", req.tool)));
        }
        let path = req.args.trim();
        if path.is_empty() {
            return Err(ToolError::InvalidArgs("args 需要是目标文件路径".to_string()));
        }

        // 1) log —— 一律成功，只是往审计总线写一行。
        windpencil::wpa::log::log(windpencil::wpa::log::Level::Info, "probe start");

        // 2) kv —— 写后读回，顺带验证落盘路径可用。
        let kv_ok = windpencil::wpa::kv::set("probe.count", "1").is_ok()
            && matches!(windpencil::wpa::kv::get("probe.count"), Ok(Some(_)));

        // 3) filesystem —— 写 5 字节再读回，长度对不上也算失败。
        let fs_ok = windpencil::wpa::filesystem::write(path, b"hello").is_ok()
            && matches!(windpencil::wpa::filesystem::read(path), Ok(v) if v.len() == 5);

        // 4) http —— 没注入提供者时必须被拒（fail-closed）。
        let http_req = windpencil::wpa::http::Request {
            method: "GET".to_string(),
            url: "https://example.invalid/probe".to_string(),
            headers: vec![],
            body: None,
            timeout_ms: 1_000,
        };
        let http_s = match windpencil::wpa::http::fetch(&http_req) {
            Ok(r) => format!("http={}", r.status),
            Err(_) => "http=denied".to_string(),
        };

        // 5) process —— 同上。
        let exec_req = windpencil::wpa::process::ExecRequest {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), "echo".to_string(), "ok".to_string()],
            cwd: None,
            timeout_ms: 1_000,
        };
        let proc_s = match windpencil::wpa::process::exec(&exec_req) {
            Ok(r) => format!("proc={}", r.status),
            Err(_) => "proc=denied".to_string(),
        };

        // 6) tools —— 回调核心工具；列表里必须不含自己（宿主过滤）。
        let listed = windpencil::wpa::tools::list_tools();
        let has_self = listed.iter().any(|t| t.name == PROBE);
        let tools_s = match windpencil::wpa::tools::invoke("echo.echo", "{\"text\":\"hi\"}") {
            Ok(r) => format!("tools={}", r.summary),
            Err(_) => "tools=denied".to_string(),
        };

        let summary = format!(
            "kv={} fs={} {} {} {} list={} self={}",
            if kv_ok { "ok" } else { "denied" },
            if fs_ok { "ok" } else { "denied" },
            http_s,
            proc_s,
            tools_s,
            listed.len(),
            if has_self { "visible" } else { "hidden" },
        );

        Ok(ToolReply {
            ok: true,
            summary,
            detail: None,
            duration_ms: 0,
        })
    }

    fn prompt_sections() -> Vec<PromptSection> {
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

impl HooksGuest for Full {
    fn on_event(ev: PluginEvent) -> Verdict {
        match ev.kind {
            EventKind::BeforeTool => {
                // 故意崩：验证宿主把 trap 当 pass，主循环继续。
                if ev.payload.contains("boom") {
                    panic!("full: 按脚本崩给你看");
                }
                Verdict::Pass
            }
            EventKind::TurnStart => {
                // 钩子内回调工具：宿主必须拒绝（否则重入同一 Store 死锁）。
                let denied = windpencil::wpa::tools::invoke("echo.echo", "{}").is_err();
                if let Some(ctx) = windpencil::wpa::session::current() {
                    ctx.note(if denied {
                        "full: 钩子内回调已被拒绝"
                    } else {
                        "full: 钩子内回调未被拒绝"
                    });
                }
                Verdict::Pass
            }
            _ => Verdict::Pass,
        }
    }
}

/// 1.1 起 full world 必须导出 `ui`。验收夹具不声明页面，返回空表。
impl UiGuest for Full {
    fn views() -> Vec<View> {
        Vec::new()
    }
}

export!(Full);
