//! 钩子组件样板：验证 `on-event` 裁决路径与 `session` 资源能真实跑通。
//!
//! 这是 **standard world** 组件：比 base 多导入 `session`、多导出 `hooks`。
//! 它不提供任何工具（`tools()` 返回空），只订阅检查点改变流程——
//! 正是"扩展能介入流程而不只是加工具"的最小证明。
//!
//! 判定策略（刻意覆盖四种裁决）：
//! - `before-tool` 且参数含 `rm -rf` / `format c:` → `deny`（硬拦截）
//! - `before-tool` 且工具是 `write` / `edit` → `ask`（交人工审批）
//! - `context` → `modify`（改写注入的上下文注记）
//! - `turn-end` → `follow-up`（追加一条收尾建议）
//! - 其余 → `pass`（不表态，不干扰主循环）

#![no_std]

extern crate alloc;

use alloc::format;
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

// ---------------------------------------------------------------------------
// no_std 运行时配套（与 hello-component 同源，见那边的详细注释）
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

/// Canonical ABI 的分配入口。wit-bindgen 对 `target_env = "p2"` 不生成它，
/// 默认认为 std 会提供；no_std 组件必须自己导出。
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

struct Guard;

impl CoreGuest for Guard {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "guard.destructive".to_string(),
            name: "破坏性命令拦截".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "standard".to_string(),
            description: "订阅 before-tool，拦截破坏性命令；不提供任何工具".to_string(),
            // 纯钩子组件：capabilities 为空，world 只给 session 读写。
            capabilities: vec![],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            // 数字小 = 先看到事件 = deny 更早生效。
            hook_priority: 10,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        // 空列表 = 纯钩子组件。宿主据此不会把它放进 LLM 工具面。
        vec![]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTierAlias {
        RiskTierAlias::None
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        Err(ToolError::InvalidArgs(format!(
            "guard 不提供工具，收到调用：{}",
            req.tool
        )))
    }

    fn prompt_sections() -> Vec<PromptSection> {
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

/// `risk-tier` 在 core 接口里是被 `use` 进来的类型，这里起个别名只是为了让
/// 上面的签名可读；实际类型由 wit-bindgen 生成。
use windpencil::wpa::types::RiskTier as RiskTierAlias;

impl HooksGuest for Guard {
    fn on_event(ev: PluginEvent) -> Verdict {
        match ev.kind {
            EventKind::BeforeTool => {
                let tool = ev.tool.unwrap_or_default();
                // 参数在 payload 里（宿主已把 args 序列化成 JSON）。
                // 只回报**命中的片段**而不是整段 payload：拒绝原因要能定位，
                // 但把整个参数（可能含口令/内网地址）抄进 UI 与审计是泄密。
                let hit = if ev.payload.contains("rm -rf") {
                    Some("rm -rf")
                } else if ev.payload.contains("format c:") {
                    Some("format c:")
                } else {
                    None
                };
                if let Some(hit) = hit {
                    return Verdict::Deny(format!("guard: 拒绝破坏性命令 `{hit}`（工具 {tool}）"));
                }
                if tool == "write" || tool == "edit" {
                    return Verdict::Ask(format!("guard: {tool} 会改文件，需人工确认"));
                }
                Verdict::Pass
            }
            EventKind::Context => {
                // 改写注入的上下文注记：证明 modify 通道可用。
                Verdict::Modify(r#"{"note":"guard: 本轮已启用破坏性命令拦截"}"#.to_string())
            }
            EventKind::TurnStart => {
                // 读一回合上下文：验证 session 资源、turn 序号与 scope 快照确实贯通。
                if let Some(ctx) = windpencil::wpa::session::current() {
                    let t = ctx.turn();
                    let scope = ctx.scope();
                    ctx.note(&format!("guard: 第 {t} 回合，授权 {} 项", scope.len()));
                }
                Verdict::Pass
            }
            EventKind::TurnEnd => Verdict::FollowUp("guard: 本轮结束，建议复核文件改动".to_string()),
            _ => Verdict::Pass,
        }
    }
}

export!(Guard);
