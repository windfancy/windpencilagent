//! `todo` 组件：**内核完全不认识"待办"这个词**，但待办能力完整可用。
//!
//! 这是 Phase 2 的第一个真实业务组件，用来证明三件事：
//! 1. 能力可以完全住在组件里——内核只提供"工具 + 检查点"两个通道；
//! 2. 状态可以跨回合存活——清单存在宿主的 kv 里，重开进程也在；
//! 3. 上下文注入可以按需——清单只在 `context` 检查点注入，不常驻提示词，
//!    没有待办时一个 token 都不花。
//!
//! 设计取舍：**全量覆盖写入**，不做 add/done/remove 三个动作。
//! 理由：模型每轮都能看到完整清单（context 注入），全量覆盖天然幂等，
//! 也不需要组件维护"项 id"；而增量操作一旦漏写 id 就会产生重复项。
//! 代价是模型每轮要重写整份清单——几行文本，比调试重复项便宜得多。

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
use windpencil::wpa::types::RiskTier;

// ---------------------------------------------------------------------------
// no_std 运行时配套（与 hello-component 同源，见那边的详细注释）
// ---------------------------------------------------------------------------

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
// 待办模型
// ---------------------------------------------------------------------------

/// 状态在宿主 kv 里的键。加前缀是为了将来同组件存别的东西时命名不打架。
const KEY_ITEMS: &str = "todo.items";

#[derive(Clone)]
struct Item {
    text: String,
    /// `pending` / `doing` / `done`，只认这三个值。
    status: String,
}

impl Item {
    fn mark(&self) -> &'static str {
        match self.status.as_str() {
            "done" => "x",
            "doing" => "~",
            _ => " ",
        }
    }
}

/// 把 JSON 数组解成条目。字段缺失或状态非法时**报错而不是猜**：
/// 猜一个默认状态会让模型以为写成功了，实际清单没变。
fn parse_items(raw: &str) -> Result<Vec<Item>, String> {
    let v: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("参数不是合法 JSON：{e}"))?;
    let arr = v
        .get("items")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "缺少 `items` 数组".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, it) in arr.iter().enumerate() {
        let text = it
            .get("text")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("第 {} 项缺少非空的 `text`", i + 1))?;
        let status = it
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("pending");
        if !matches!(status, "pending" | "doing" | "done") {
            return Err(format!(
                "第 {} 项状态 `{status}` 非法（只允许 pending / doing / done）",
                i + 1
            ));
        }
        out.push(Item {
            text: text.to_string(),
            status: status.to_string(),
        });
    }
    Ok(out)
}

/// 解析**存储格式**：kv 里存的是裸数组，没有外层 `items`。
///
/// 与 [`parse_items`] 分开是刻意的：那个解析的是"工具参数"，这个是"自己写的
/// 存档"。两者格式不同，共用一个函数就会像这次一样——写入成功、读回来全是空，
/// 而且不报错，表面上一切正常。
fn parse_stored(raw: &str) -> Vec<Item> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for it in arr {
        let text = match it.get("text").and_then(|x| x.as_str()) {
            Some(t) => t,
            None => continue,
        };
        let status = it
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("pending");
        out.push(Item {
            text: text.to_string(),
            status: status.to_string(),
        });
    }
    out
}

/// 渲染成给模型看的清单。空清单返回空串——调用方据此决定不注入。
fn render(items: &[Item]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let done = items.iter().filter(|i| i.status == "done").count();
    let mut s = String::from("### 待办清单\n");
    for it in items {
        s.push_str(&format!("- [{}] {}\n", it.mark(), it.text));
    }
    s.push_str(&format!(
        "\n共 {} 项，已完成 {done}。每次改动请全量重写（`todo` 工具）。",
        items.len()
    ));
    s
}

fn load() -> Vec<Item> {
    let Some(ctx) = windpencil::wpa::session::current() else {
        return Vec::new();
    };
    match ctx.get(KEY_ITEMS) {
        Some(raw) => parse_stored(&raw),
        None => Vec::new(),
    }
}

fn store(items: &[Item]) -> Result<(), String> {
    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        arr.push(serde_json::json!({"text": it.text, "status": it.status}));
    }
    let body = serde_json::to_string(&arr).map_err(|e| format!("序列化失败：{e}"))?;
    let ctx = windpencil::wpa::session::current().ok_or_else(|| "不在回合内，无法保存".to_string())?;
    ctx.set(KEY_ITEMS, &body);
    // 写后回读：写不进去必须当场报错，而不是让模型以为存上了、
    // 下一回合却看到空清单（这种"静默丢失"最难排查）。
    if ctx.get(KEY_ITEMS).is_none() {
        return Err("待办写入未生效（回读为空）".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 组件实现
// ---------------------------------------------------------------------------

struct Todo;

impl CoreGuest for Todo {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.todo".to_string(),
            name: "待办清单".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "standard".to_string(),
            description: "维护跨回合待办：模型全量写入，清单每回合自动注入上下文".to_string(),
            // 只用 session 接口，不需要 kv/http/fs/process 任何一个能力。
            capabilities: vec![],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            // 比 guard（10）小：先看到 before-tool，拦截才有机会发生在待办写入之前。
            hook_priority: 5,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "todo".to_string(),
            brief: "写入待办清单（全量覆盖）".to_string(),
            description: "把完整待办清单写回会话状态。每次调用都必须给出全部条目，\
                          未列出的条目会被删除；状态只有 pending / doing / done。\
                          清单会在下一轮自动出现在上下文里，不需要再读一次。"
                .to_string(),
            input_schema: r#"{
                "type": "object",
                "required": ["items"],
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["text"],
                            "properties": {
                                "text": {"type": "string", "description": "任务描述"},
                                "status": {"type": "string", "enum": ["pending", "doing", "done"]}
                            }
                        }
                    }
                }
            }"#
            .to_string(),
            capabilities: vec![],
            // 只改组件自己的状态，不动外部世界：免审。
            risk: RiskTier::None,
            concurrency_safe: false,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        // 参数级也不升级：写待办不可能造成外部影响。
        RiskTier::None
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        if req.tool != "todo" {
            return Err(ToolError::InvalidArgs(format!("未知工具 `{}`", req.tool)));
        }
        let items = parse_items(&req.args).map_err(ToolError::InvalidArgs)?;
        store(&items).map_err(ToolError::Runtime)?;
        Ok(ToolReply {
            ok: true,
            summary: render(&items),
            detail: None,
            duration_ms: 0,
        })
    }

    fn prompt_sections() -> Vec<PromptSection> {
        // 刻意留空：清单走 `context` 检查点按需注入。
        // 放进常驻提示词的话，没有待办的会话每轮都要为一个空清单付 token。
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

impl HooksGuest for Todo {
    fn on_event(ev: PluginEvent) -> Verdict {
        match ev.kind {
            EventKind::Context => {
                let items = load();
                if items.is_empty() {
                    // 没有待办就不注入：一个字的 token 也不花。
                    return Verdict::Pass;
                }
                let note = render(&items);
                Verdict::Modify(format!(
                    "{}",
                    serde_json::json!({ "note": note })
                ))
            }
            EventKind::TurnEnd => {
                let items = load();
                let doing: Vec<&Item> = items.iter().filter(|i| i.status == "doing").collect();
                let pending = items.iter().filter(|i| i.status == "pending").count();
                if !doing.is_empty() {
                    return Verdict::FollowUp(format!(
                        "还有 {} 项在办（{}），{} 项待办未开始：继续推进或更新状态。",
                        doing.len(),
                        doing
                            .iter()
                            .map(|i| i.text.as_str())
                            .collect::<Vec<_>>()
                            .join("、"),
                        pending
                    ));
                }
                Verdict::Pass
            }
            _ => Verdict::Pass,
        }
    }
}

export!(Todo);
