//! 超时夹具：一个会「跑飞」的 standard world 组件。
//!
//! 用途是验证宿主的 epoch 中断真的能掐断死循环，且掐断之后：
//! - 工具调用返回 `HostError::Timeout`（不是笼统的 `Call` 失败）；
//! - 钩子按 `pass` 处理，主循环完全不受影响；
//! - 同一个实例的后续调用仍然正常（epoch deadline 被重置，实例没被污染）。
//!
//! 触发方式刻意做成"看载荷"：同一份组件既能跑飞也能正常返回，
//! 这样测试可以先用它超时、再用它验证恢复，不必换组件。
//!
//! 编译：
//! ```text
//! cd crates/wasm-host/tests/fixtures/loop-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/loop_component.wasm ../loop.wasm
//! ```

#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../../../../wit",
    world: "standard-plugin",
});

use exports::windpencil::wpa::core::{
    Guest as CoreGuest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply,
    ToolRequest, ToolSpec,
};
use exports::windpencil::wpa::hooks::{EventKind, Guest as HooksGuest, PluginEvent, Verdict};
use windpencil::wpa::types::RiskTier;

// ---------------------------------------------------------------------------
// no_std 运行时配套（与 hello/guard/full 同源）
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

const SPIN: &str = "loop.spin";

/// 真·死循环，且保证不被打包器优化掉。
///
/// 关键在 `write_volatile`：写在栈上的 volatile 存储不可被消除，
/// 所以 LLVM 不能把整个循环折叠成 `unreachable`（那样就成了"崩"而不是"跑飞"，
/// 会让这个夹具验证到错误的分支）。
fn spin() -> ! {
    let mut tick: u64 = 0;
    loop {
        tick = tick.wrapping_add(1);
        unsafe { core::ptr::write_volatile(&mut tick, tick) };
    }
}

struct Loon;

impl CoreGuest for Loon {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "loop.probe".to_string(),
            name: "超时探针".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "standard".to_string(),
            description: "按载荷决定是否进入死循环，用于验证 epoch 中断".to_string(),
            capabilities: vec![],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 30,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: SPIN.to_string(),
            brief: "按需死循环".to_string(),
            description: "args 含 `loop` 时进入死循环，否则立即返回 `fast`。".to_string(),
            input_schema: r#"{"type":"object","properties":{"mode":{"type":"string"}}}"#.to_string(),
            capabilities: vec!["spin".to_string()],
            risk: RiskTier::Low,
            concurrency_safe: false,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        if req.tool != SPIN {
            return Err(ToolError::InvalidArgs(req.tool));
        }
        if req.args.contains("loop") {
            spin();
        }
        Ok(ToolReply {
            ok: true,
            summary: "fast".to_string(),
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

impl HooksGuest for Loon {
    fn on_event(ev: PluginEvent) -> Verdict {
        // 真的读一次回合上下文：wit-bindgen 会消除未使用的 import，而宿主对
        // standard world 的对账要求"必须 import session"——不读它就无法装载。
        let turn = match windpencil::wpa::session::current() {
            Some(ctx) => ctx.turn(),
            None => 0,
        };
        // 不在回合内（静态装配阶段被投递）就没有"跑飞"的意义。
        if turn == 0 {
            return Verdict::Pass;
        }
        // 只让 before-tool 有机会跑飞：这样钩子超时与工具超时是两条独立路径。
        if matches!(ev.kind, EventKind::BeforeTool) && ev.payload.contains("loop") {
            spin();
        }
        Verdict::Pass
    }
}

export!(Loon);
