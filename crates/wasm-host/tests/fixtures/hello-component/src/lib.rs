//! 最小可用组件：验证 WIT 契约能落地成真实 .wasm。
//!
//! **零 import**（base world）+ `no_std`：产物里没有任何 `wasi:*` 依赖，
//! 宿主用空 linker 就能实例化。这是"最小权限"的样板——想联网或读盘，
//! 必须升 world 并声明能力，而不是在运行时申请一个权限开关。

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../../../../wit",
    world: "base-plugin",
});

use exports::windpencil::wpa::core::{
    Guest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply, ToolRequest,
    ToolSpec,
};
use windpencil::wpa::types::{DetailBody, RiskTier};

// ---------------------------------------------------------------------------
// 极简 bump allocator
// ---------------------------------------------------------------------------

/// 组件是"单次调用、短生命周期"的，不需要通用分配器：线性内存只增不减。
/// 4 页 = 256 KiB，足够本样例的字符串往返。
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

/// no_std 必须有 panic handler。直接 trap，让宿主按"组件崩溃"处理，
/// 而不是静默降级成一个错误码。
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

// ---------------------------------------------------------------------------
// mem* 内建函数 + cabi_realloc
// ---------------------------------------------------------------------------
//
// no_std 下 LLVM 仍会为循环/结构体拷贝生成 `memcpy` / `memset` / `memcmp`
// 调用，而 wasm32-wasip2 的 compiler_builtins 未提供 `mem` 实现，链接会失败。
// 用 volatile 读写确保这些循环不会被 LLVM 再优化回对自身的调用。
//
// `cabi_realloc` 同理：wit-bindgen 对 `target_env = "p2"`（即 wasm32-wasip2）
// 不生成它，默认认为 std 会提供。no_std 组件必须自己导出，否则
// wasm-component-ld 会报 "module does not export a function named cabi_realloc"。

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

/// Canonical ABI 的分配入口。bump 不回收，因此 realloc 用"新分配 + 拷贝"实现。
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
        core::ptr::copy_nonoverlapping(old_ptr, new_ptr, if old_len < new_len { old_len } else { new_len });
    }
    new_ptr
}

// ---------------------------------------------------------------------------
// 插件实现
// ---------------------------------------------------------------------------

struct Hello;

impl Guest for Hello {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "hello.echo".to_string(),
            name: "回声".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "base".to_string(),
            description: "返回你传入的文本，用于验证宿主链路".to_string(),
            capabilities: vec!["text_echo".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "hello.echo".to_string(),
            brief: "原样返回输入".to_string(),
            description: "把 args 里的 text 原样返回。用于连通性验证。".to_string(),
            input_schema: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#.to_string(),
            capabilities: vec!["text_echo".to_string()],
            risk: RiskTier::None,
            concurrency_safe: true,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::None
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        if req.tool != "hello.echo" {
            return Err(ToolError::InvalidArgs(format!("未知工具：{}", req.tool)));
        }
        // 故意不引 serde：组件侧依赖越少，体积与攻击面越小。
        let text = extract_text(&req.args)
            .ok_or_else(|| ToolError::InvalidArgs("缺少 text 字段".to_string()))?;
        Ok(ToolReply {
            ok: true,
            summary: text.clone(),
            detail: Some(DetailBody::Json(req.args)),
            duration_ms: 0, // 宿主会用实测耗时覆盖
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

/// 极简提取：只认 `"text":"..."`，够验证链路用，不引入 JSON 依赖。
fn extract_text(raw: &str) -> Option<String> {
    let key = "\"text\"";
    let i = raw.find(key)? + key.len();
    let rest = raw[i..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            other => out.push(other),
        }
    }
    None
}

export!(Hello);
