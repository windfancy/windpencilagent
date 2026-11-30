//! `plan` 组件：结构化任务 DAG（`plan.create` / `plan.update` / `plan.view`）。
//!
//! 与 `todo` 的分工不是"谁更高级"，而是**有没有依赖**：
//! - `todo` 是无序清单，条目之间没有先后，状态只有 pending/doing/done；
//! - `plan` 是 DAG，每一步声明前置，未完成前置不能开工；成环、重复、悬空依赖
//!   在建立计划时就被拒绝，而不是执行到一半才发现。
//!
//! 为什么必须在组件侧做校验：文本计划无法核对。模型把 `s2` 写成 `s3`、把依赖
//! 写成自己、或者 A→B→A 成环，这些都只有结构化之后才检得出来；检不出来时，
//! 表现是"模型一直说快好了"，而不是任何一条错误。
//!
//! 状态刻意做小：只有 `todo / doing / done / blocked` 四态。加 `review`、`failed`
//! 会让"计划整体是否完成"需要额外解释，得不偿失。
//!
//! 编译：
//! ```text
//! cd crates/wasm-host/tests/fixtures/plan-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/plan_component.wasm ../plan.wasm
//! ```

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
// 计划模型
// ---------------------------------------------------------------------------

/// 状态在宿主 kv 里的键。整份计划（含目标）存一个键：分键存会出现
/// "目标写进去了、条目没写进去"的中间态，回读校验也没法一次校验完整。
const KEY_PLAN: &str = "plan.state";

#[derive(Clone)]
struct Item {
    id: String,
    title: String,
    /// 声明的能力标签（可选；执行层可据此核对"这一步需要什么能力"）。
    needs: Vec<String>,
    /// 依赖的前置项 id（必须全部 done 才 ready）。
    deps: Vec<String>,
    /// `todo` / `doing` / `done` / `blocked`，只认这四个值。
    status: String,
    /// 完成/受阻时的一句话说明。
    note: String,
}

impl Item {
    fn mark(&self) -> &'static str {
        match self.status.as_str() {
            "done" => "[x]",
            "doing" => "[>]",
            "blocked" => "[!]",
            _ => "[ ]",
        }
    }
}

#[derive(Clone, Default)]
struct Plan {
    objective: String,
    items: Vec<Item>,
}

fn parse_status(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "todo" | "pending" => Some("todo"),
        "doing" | "in_progress" | "started" => Some("doing"),
        "done" | "completed" | "ok" => Some("done"),
        "blocked" | "stuck" | "failed" => Some("blocked"),
        _ => None,
    }
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn progress(&self) -> (usize, usize) {
        let done = self
            .items
            .iter()
            .filter(|i| i.status == "done")
            .count();
        (done, self.items.len())
    }

    fn all_done(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(|i| i.status == "done")
    }

    /// 依赖已全部完成、自身还没完成的项 = 现在就可以做的那几步。
    fn ready(&self) -> Vec<&Item> {
        let done: Vec<&str> = self
            .items
            .iter()
            .filter(|i| i.status == "done")
            .map(|i| i.id.as_str())
            .collect();
        self.items
            .iter()
            .filter(|i| i.status == "todo" || i.status == "doing")
            .filter(|i| i.deps.iter().all(|d| done.contains(&d.as_str())))
            .collect()
    }

    /// 结构校验：id 唯一非空、依赖存在且不自指、无环。
    fn validate(&self) -> Result<(), String> {
        let mut ids: Vec<&str> = Vec::new();
        for i in &self.items {
            if i.id.trim().is_empty() {
                return Err("存在空 id 的计划项".to_string());
            }
            if ids.contains(&i.id.as_str()) {
                return Err(format!("计划项 id 重复：{}", i.id));
            }
            ids.push(&i.id);
        }
        for i in &self.items {
            for d in &i.deps {
                if d == &i.id {
                    return Err(format!("计划项 {} 依赖了自己", i.id));
                }
                if !ids.contains(&d.as_str()) {
                    return Err(format!("计划项 {} 依赖了不存在的 {}", i.id, d));
                }
            }
        }
        // 三色标记找环（节点数上限 40，递归深度可控）。
        const WHITE: u8 = 0;
        const GREY: u8 = 1;
        const BLACK: u8 = 2;
        fn idx(items: &[Item], id: &str) -> Option<usize> {
            items.iter().position(|i| i.id == id)
        }
        fn visit(items: &[Item], marks: &mut [u8], at: usize) -> Result<(), String> {
            match marks[at] {
                BLACK => return Ok(()),
                GREY => return Err(format!("计划存在循环依赖：{}", items[at].id)),
                _ => {}
            }
            marks[at] = GREY;
            for d in &items[at].deps {
                if let Some(j) = idx(items, d) {
                    visit(items, marks, j)?;
                }
            }
            marks[at] = BLACK;
            Ok(())
        }
        let mut marks = vec![WHITE; self.items.len()];
        for i in 0..self.items.len() {
            visit(&self.items, &mut marks, i)?;
        }
        Ok(())
    }

    /// 回填给模型的计划视图（每轮注入，约 300 字以内）。
    fn render(&self) -> String {
        if self.items.is_empty() {
            return String::new();
        }
        let (done, total) = self.progress();
        let mut s = format!(
            "[当前计划] 目标：{}\n进度 {done}/{total}\n",
            if self.objective.trim().is_empty() {
                "(未写目标)"
            } else {
                &self.objective
            }
        );
        for i in &self.items {
            let deps = if i.deps.is_empty() {
                String::new()
            } else {
                format!("（依赖 {}）", i.deps.join(","))
            };
            let note = if i.note.trim().is_empty() {
                String::new()
            } else {
                format!(" — {}", i.note)
            };
            s.push_str(&format!(
                "{} {} {}{deps}{note}\n",
                i.mark(),
                i.id,
                i.title
            ));
        }
        let ready: Vec<&str> = self.ready().iter().map(|i| i.id.as_str()).collect();
        if self.all_done() {
            s.push_str("全部步骤已完成，可以给出结论。");
        } else if ready.is_empty() {
            s.push_str("当前没有可执行步骤（检查是否有受阻项需要汇报）。");
        } else {
            s.push_str(&format!(
                "可执行的下一步：{}。完成一步后调用 plan.update 标记。",
                ready.join("、")
            ));
        }
        s
    }
}

// ---------------------------------------------------------------------------
// 参数 / 存档解析
// ---------------------------------------------------------------------------

fn str_array(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// 解析 `plan.create` 的参数。任何歧义都报错，不猜：
/// 猜一个默认依赖会让"依赖写错"变成"计划看起来正常但永远不 ready"。
fn parse_create(args: &str) -> Result<Plan, String> {
    let v: serde_json::Value =
        serde_json::from_str(args).map_err(|e| format!("参数不是合法 JSON：{e}"))?;
    let objective = v
        .get("objective")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(tasks) = v.get("tasks").and_then(|x| x.as_array()) else {
        return Err("缺少参数 tasks（任务数组）".to_string());
    };
    if tasks.is_empty() {
        return Err("tasks 不能为空；只读小任务不必建计划".to_string());
    }
    if tasks.len() > 40 {
        return Err("tasks 过多（上限 40），请先收敛目标".to_string());
    }
    let mut items = Vec::with_capacity(tasks.len());
    for (n, t) in tasks.iter().enumerate() {
        let id = t
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("s{}", n + 1));
        let title = t
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() {
            return Err(format!("计划项 {id} 缺少 title"));
        }
        items.push(Item {
            id,
            title,
            needs: str_array(t.get("needs")),
            deps: str_array(t.get("deps")),
            status: "todo".to_string(),
            note: String::new(),
        });
    }
    let plan = Plan { objective, items };
    plan.validate()?;
    Ok(plan)
}

/// 解析**存档格式**（自己写进 kv 的那份）。缺字段的条目跳过而不是整份丢弃：
/// 存档损坏时宁可少一项，也不要把整份计划判成不存在——后者会让模型以为
/// 计划丢了，重新建一份，原有进度全没。
fn parse_stored(raw: &str) -> Plan {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Plan::default();
    };
    let objective = v
        .get("objective")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let mut items = Vec::new();
    if let Some(arr) = v.get("items").and_then(|x| x.as_array()) {
        for it in arr {
            let Some(id) = it.get("id").and_then(|x| x.as_str()) else {
                continue;
            };
            let title = it
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let status = it
                .get("status")
                .and_then(|x| x.as_str())
                .and_then(parse_status)
                .unwrap_or("todo");
            items.push(Item {
                id: id.to_string(),
                title,
                needs: str_array(it.get("needs")),
                deps: str_array(it.get("deps")),
                status: status.to_string(),
                note: it
                    .get("note")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    Plan { objective, items }
}

fn load() -> Plan {
    let Some(ctx) = windpencil::wpa::session::current() else {
        return Plan::default();
    };
    match ctx.get(KEY_PLAN) {
        Some(raw) => parse_stored(&raw),
        None => Plan::default(),
    }
}

fn store(plan: &Plan) -> Result<(), String> {
    let mut items = Vec::with_capacity(plan.items.len());
    for i in &plan.items {
        items.push(serde_json::json!({
            "id": i.id,
            "title": i.title,
            "needs": i.needs,
            "deps": i.deps,
            "status": i.status,
            "note": i.note,
        }));
    }
    let body = serde_json::to_string(&serde_json::json!({
        "objective": plan.objective,
        "items": items,
    }))
    .map_err(|e| format!("序列化失败：{e}"))?;
    let ctx =
        windpencil::wpa::session::current().ok_or_else(|| "不在回合内，无法保存".to_string())?;
    ctx.set(KEY_PLAN, &body);
    // 写后回读：写不进去必须当场报错，而不是让模型以为存上了、
    // 下一回合却看到空计划（这种"静默丢失"最难排查）。
    let back = ctx.get(KEY_PLAN).unwrap_or_default();
    if parse_stored(&back).items.len() != plan.items.len() {
        return Err("计划写入未生效（回读条目数不一致）".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 三个工具的实现
// ---------------------------------------------------------------------------

fn do_create(args: &str) -> Result<String, String> {
    let plan = parse_create(args)?;
    let view = plan.render();
    store(&plan)?;
    Ok(format!("计划已建立。{view}"))
}

fn do_update(args: &str) -> Result<String, String> {
    let v: serde_json::Value =
        serde_json::from_str(args).map_err(|e| format!("参数不是合法 JSON：{e}"))?;
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").trim();
    if id.is_empty() {
        return Err("缺少参数 id（要更新哪一项）".to_string());
    }
    let Some(status) = v
        .get("status")
        .and_then(|x| x.as_str())
        .and_then(parse_status)
    else {
        return Err("status 只能是 todo/doing/done/blocked".to_string());
    };
    let note = v
        .get("note")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut plan = load();
    if plan.is_empty() {
        return Err("还没有计划；先调用 plan.create 建立计划".to_string());
    }
    let Some(idx) = plan.items.iter().position(|i| i.id == id) else {
        let ids: Vec<&str> = plan.items.iter().map(|i| i.id.as_str()).collect();
        return Err(format!(
            "没有 id 为 {id} 的计划项（现有：{}）",
            ids.join(",")
        ));
    };
    // 未完成前置就标 doing/done ⇒ 明确告知，而不是悄悄允许。
    if status == "doing" || status == "done" {
        let missing: Vec<String> = plan.items[idx]
            .deps
            .iter()
            .filter(|d| !plan.items.iter().any(|i| &i.id == *d && i.status == "done"))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "{id} 的前置 {} 尚未完成，先完成前置（或说明为什么可以跳）",
                missing.join(",")
            ));
        }
    }
    plan.items[idx].status = status.to_string();
    if !note.is_empty() {
        plan.items[idx].note = note;
    }
    let view = plan.render();
    store(&plan)?;
    Ok(format!("已更新。{view}"))
}

fn do_view() -> String {
    let plan = load();
    if plan.is_empty() {
        "当前没有计划。".to_string()
    } else {
        plan.render()
    }
}

// ---------------------------------------------------------------------------
// 组件实现
// ---------------------------------------------------------------------------

struct PlanPlugin;

impl CoreGuest for PlanPlugin {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.plan".to_string(),
            name: "任务计划".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.0.0".to_string(),
            sandbox: "standard".to_string(),
            description: "维护带依赖的任务 DAG：建立时校验重复/悬空/成环，每回合注入进度与可执行的下一步"
                .to_string(),
            // 只用 session 接口，不需要 kv/http/fs/process 任何一个能力。
            capabilities: vec![],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            // 与 todo 同档：不拦截工具，只做上下文注入。
            hook_priority: 6,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "plan.create".to_string(),
                brief: "建立任务 DAG（会覆盖旧计划）".to_string(),
                description: "为一个多步骤任务建立结构化计划（任务 DAG），之后每轮都会把计划进度与\
「可执行的下一步」回填给你。参数：objective(必填，一句话目标)；tasks(必填，数组，\
每项 {id,title,deps?,needs?})。id 自己起短名（如 s1/s2）；deps 填前置任务 id，\
无依赖留空。建立时会校验 id 重复、依赖不存在、依赖成环。\
只读小任务不必建计划；重建会覆盖旧计划（已有进度会丢失）。"
                    .to_string(),
                input_schema: r#"{
                    "type": "object",
                    "required": ["objective", "tasks"],
                    "properties": {
                        "objective": {"type": "string", "description": "一句话目标（可验证的终态）"},
                        "tasks": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id", "title"],
                                "properties": {
                                    "id": {"type": "string", "description": "短 id，如 s1"},
                                    "title": {"type": "string", "description": "这一步做什么（可验证）"},
                                    "deps": {"type": "array", "items": {"type": "string"}, "description": "前置任务 id"},
                                    "needs": {"type": "array", "items": {"type": "string"}, "description": "需要的能力标签（可选）"}
                                }
                            }
                        }
                    }
                }"#
                .to_string(),
                capabilities: vec![],
                risk: RiskTier::None,
                concurrency_safe: false,
            },
            ToolSpec {
                name: "plan.update".to_string(),
                brief: "推进/受阻/回退某一步".to_string(),
                description: "更新计划中某一步的状态。参数：id(必填，任务 id)；\
status(必填，doing/done/blocked/todo)；note(可选，一句话说明结果或受阻原因)。\
完成一步就标 done，不要攒到最后一起标——下一步的可用性由依赖关系决定；\
前置未完成时标 doing/done 会被拒绝。"
                    .to_string(),
                input_schema: r#"{
                    "type": "object",
                    "required": ["id", "status"],
                    "properties": {
                        "id": {"type": "string"},
                        "status": {"type": "string", "enum": ["todo", "doing", "done", "blocked"]},
                        "note": {"type": "string", "description": "结果或受阻原因（一句话）"}
                    }
                }"#
                .to_string(),
                capabilities: vec![],
                risk: RiskTier::None,
                concurrency_safe: false,
            },
            ToolSpec {
                name: "plan.view".to_string(),
                brief: "查看当前计划与进度".to_string(),
                description: "查看当前计划与进度（无参数）。计划每轮会自动回填，通常不必主动调用；\
长对话后不确定做到哪一步时再用。"
                    .to_string(),
                input_schema: r#"{"type": "object", "properties": {}}"#.to_string(),
                capabilities: vec![],
                risk: RiskTier::None,
                concurrency_safe: false,
            },
        ]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        // 只改组件自己的状态，不动外部世界：免审。
        RiskTier::None
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        let result = match req.tool.as_str() {
            "plan.create" => do_create(&req.args),
            "plan.update" => do_update(&req.args),
            "plan.view" => Ok(do_view()),
            other => return Err(ToolError::InvalidArgs(format!("未知工具 `{other}`"))),
        };
        match result {
            Ok(summary) => Ok(ToolReply {
                ok: true,
                summary,
                detail: None,
                duration_ms: 0,
            }),
            // 参数/状态类错误用 InvalidArgs：模型能据此改参数重试；
            // 存储失败用 Runtime：那是真出问题了，重试同样的参数也不会好。
            Err(e) if e.contains("写入未生效") => Err(ToolError::Runtime(e)),
            Err(e) => Err(ToolError::InvalidArgs(e)),
        }
    }

    fn prompt_sections() -> Vec<PromptSection> {
        // 刻意留空：计划走 `context` 检查点按需注入。放进常驻提示词的话，
        // 没有计划的会话每轮都要为一个空计划付 token。
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

impl HooksGuest for PlanPlugin {
    fn on_event(ev: PluginEvent) -> Verdict {
        match ev.kind {
            EventKind::Context => {
                let plan = load();
                if plan.is_empty() {
                    // 没有计划就不注入：一个字的 token 也不花。
                    return Verdict::Pass;
                }
                let note = plan.render();
                Verdict::Modify(format!("{}", serde_json::json!({ "note": note })))
            }
            _ => Verdict::Pass,
        }
    }
}

export!(PlanPlugin);
