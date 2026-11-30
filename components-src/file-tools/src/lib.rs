//! `file` 能力组（wasm 版）：替代原来的三个 dll 插件
//! （`file.demo` / `file.path_info` / `file.text_upper`）。
//!
//! ## 为什么不是三个组件
//!
//! 组是**装配期**的分组，不是运行期边界。这三个工具都是纯计算、零 import，
//! 合成一个 base world 组件有三个实际好处：一次实例化、一份 256KiB 线性内存、
//! 一个清单里把组关系写清楚。拆成三个只会让装载期多两次 wasm 实例化，
//! 而权限面完全相同。
//!
//! ## 零 import 的代价与收益
//!
//! 收益：宿主 linker 为空就能实例化，产物里没有任何 `wasi:*` —— 组件读不到
//! 环境变量、开不了 socket、碰不到文件系统。这三个工具**本来就不需要**这些。
//! 代价：`no_std`，要自带分配器与 `mem*`/`cabi_realloc`（见下）。
//!
//! ## 与 dll 版的语义对齐
//!
//! 工具名、必填参数、返回摘要格式都保持原样，这样模型侧的提示词与已有的
//! 会话记录不会因为"插件换了载体"而失配。
//!
//! 编译（在 `components/file-tools/` 下）：
//! ```text
//! cargo build --target wasm32-wasip2 --release
//! ```
//! 产物 `target/wasm32-wasip2/release/file_tools.wasm` 是**裸组件**（不含清单），
//! 由 `wpa-cli components pack` 烧入 `wpa.manifest` 后放进 `components/`。

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../wit",
    world: "base-plugin",
});

use exports::windpencil::wpa::core::{
    Guest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply, ToolRequest,
    ToolSpec,
};
use windpencil::wpa::types::{DetailBody, RiskTier};

// ---------------------------------------------------------------------------
// no_std 运行时（与 crates/wasm-host/tests/fixtures/hello-component 同源）
// ---------------------------------------------------------------------------

/// 单次调用、短生命周期，不需要通用分配器：线性内存只增不减。
/// 8 页 = 512 KiB：本组件要拼 JSON 与路径字符串，比 echo 样例宽裕一些。
const HEAP_PAGES: usize = 8;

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

// no_std 下 LLVM 仍会为循环/结构体拷贝生成 mem* 调用，而 wasm32-wasip2 的
// compiler_builtins 不提供这些符号；`cabi_realloc` 同理（wit-bindgen 认为
// std 会提供）。不导出就会在链接阶段失败。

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
// 工具实现
// ---------------------------------------------------------------------------

/// 三个工具名。**与旧 dll 插件完全同名**：换载体不该让提示词与历史记录失配。
const TOOL_DEMO: &str = "file.demo";
const TOOL_PATH_INFO: &str = "file.path_info";
const TOOL_TEXT_UPPER: &str = "file.text_upper";

struct FileTools;

impl Guest for FileTools {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "file.tools".to_string(),
            name: "文件基础工具".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "base".to_string(),
            description: "路径拆解、文本转大写、回声示例（纯计算，零 import）".to_string(),
            capabilities: vec!["file".to_string(), "text".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: TOOL_PATH_INFO.to_string(),
                brief: "把路径拆成目录/文件名/主名/扩展名".to_string(),
                description: "把路径拆成目录、文件名、主名、扩展名与层级，并规范化分隔符。\
                              纯字符串计算，不访问磁盘——所以对不存在的路径同样可用。"
                    .to_string(),
                input_schema: r#"{"type":"object","required":["path"],"properties":{"path":{"type":"string","description":"要解析的路径（相对或绝对都可以）"}}}"#
                    .to_string(),
                capabilities: vec!["file".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_TEXT_UPPER.to_string(),
                brief: "把输入文本转大写".to_string(),
                description: "把输入文本转成大写。用于验证文本类工具链路。".to_string(),
                input_schema: r#"{"type":"object","required":["text"],"properties":{"text":{"type":"string","description":"要转大写的文本"}}}"#
                    .to_string(),
                capabilities: vec!["text".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_DEMO.to_string(),
                brief: "回声示例".to_string(),
                description: "把输入的 input 原样返回，用于验证组件链路是否接通。".to_string(),
                input_schema: r#"{"type":"object","required":["input"],"properties":{"input":{"type":"string","description":"输入"}}}"#
                    .to_string(),
                capabilities: vec!["text".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
        ]
    }

    /// 三个工具都是纯计算，参数不影响风险档。
    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            TOOL_PATH_INFO => path_info(&req.args),
            TOOL_TEXT_UPPER => text_upper(&req.args),
            TOOL_DEMO => demo(&req.args),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    fn prompt_sections() -> Vec<PromptSection> {
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

/// 路径拆解：纯字符串，不碰磁盘（对不存在的路径也能给出结构）。
fn path_info(args: &str) -> Result<ToolReply, ToolError> {
    let raw = arg_str(args, "path")?;
    let normalized = normalize(&raw);
    let (dir, file) = split_dir_file(&normalized);
    let (stem, ext) = split_stem_ext(file);
    let depth = if dir.is_empty() {
        0
    } else {
        dir.split('/').filter(|s| !s.is_empty()).count()
    };

    let detail = format!(
        r#"{{"path":"{}","dir":"{}","file":"{}","stem":"{}","ext":"{}","depth":{}}}"#,
        escape(&raw),
        escape(dir),
        escape(file),
        escape(stem),
        escape(ext),
        depth
    );
    Ok(ToolReply {
        ok: true,
        summary: format!(
            "目录 {dir}；文件名 {file}；主名 {stem}；扩展名 {}；层级 {depth}",
            if ext.is_empty() { "（无）" } else { ext }
        ),
        detail: Some(DetailBody::Json(detail)),
        duration_ms: 0,
    })
}

fn text_upper(args: &str) -> Result<ToolReply, ToolError> {
    let text = arg_str(args, "text")?;
    let up = text.to_uppercase();
    Ok(ToolReply {
        ok: true,
        summary: up.clone(),
        detail: Some(DetailBody::Json(format!(
            r#"{{"text":"{}"}}"#,
            escape(&up)
        ))),
        duration_ms: 0,
    })
}

fn demo(args: &str) -> Result<ToolReply, ToolError> {
    let input = arg_str(args, "input")?;
    Ok(ToolReply {
        ok: true,
        summary: format!("收到：{input}"),
        detail: Some(DetailBody::Json(format!(
            r#"{{"input":"{}"}}"#,
            escape(&input)
        ))),
        duration_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// 极简 JSON 取值 / 转义（不引 serde：组件侧依赖越少，体积与攻击面越小）
// ---------------------------------------------------------------------------

/// 取字符串字段。缺失 / 非字符串一律报错——**不静默回落到空串**：
/// 一个把"参数没传"当"参数是空"的工具，会让模型以为调用成功了。
fn arg_str(raw: &str, key: &str) -> Result<String, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    let rest = rest
        .strip_prefix('"')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 必须是字符串")))?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    Err(ToolError::InvalidArgs(format!("{key} 的字符串未闭合")))
}

/// JSON 字符串转义。只处理必须处理的四个字符 + 控制字符：
/// 多做的转义会让中文变成 `\uXXXX`，人读不了。
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// 统一分隔符为 `/`，并消解 `.` 与 `..`（纯词法，不问磁盘）。
///
/// 与宿主侧 `wpa_core::policy::normalize` 同口径：两边对"同一个路径"的判断
/// 必须一致，否则组件展示的目录与宿主的越界判定会打架。
fn normalize(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let prefix = if unified.starts_with('/') { "/" } else { "" };
    let mut parts: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() && prefix.is_empty() {
                    // 相对路径冲过头：保留一个 `..`，与 OS 行为一致。
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if prefix.is_empty() {
        joined
    } else {
        format!("/{joined}")
    }
}

fn split_dir_file(p: &str) -> (&str, &str) {
    match p.rfind('/') {
        Some(i) => (&p[..i], &p[i + 1..]),
        None => ("", p),
    }
}

/// 拆分主名与扩展名。
///
/// 隐藏文件（`.gitignore`）按"无扩展名、主名即全名"处理 —— 这是 POSIX 惯例，
/// 也是用户预期：没人认为 `.gitignore` 的扩展名是 `gitignore`。
fn split_stem_ext(file: &str) -> (&str, &str) {
    match file.rfind('.') {
        Some(0) | None => (file, ""),
        Some(i) => (&file[..i], &file[i + 1..]),
    }
}

export!(FileTools);
