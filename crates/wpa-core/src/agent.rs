//! ReAct 主循环。
//!
//! 一次 [`Agent::turn`] 的形状：
//!
//! ```text
//! turn-start ─┐
//!             ├─ before-llm → LLM → after-llm ─┐
//!             │                                 ├─ 有 tool_calls？
//!             │        before-tool → 工具 → after-tool ─┘
//!             └─ 无 tool_calls → turn-end
//! ```
//!
//! 十条检查点全部经过 `ComponentHost::emit`，返回的 [`Decision`] 决定：
//! 拦截 / 审批 / 改写参数 / 注入消息。**组件失败绝不阻断主循环**——那是宿主
//! 的责任（trap 按 pass 处理），内核不重复兜底。
//!
//! 刻意不做的事：不做规划、不做反思、不压缩出"摘要"、不维护 todo。
//! 这些都在组件里；内核一旦内置其中任何一项，就又会变成"改不动的胖核心"。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base_llm::{
    system_message, user_message, ChatMessage, ChatRole, CompletionUsage, LlmProvider, ToolCall,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wasm_host::{ComponentHost, Decision, EventKind, PluginEvent};
use wpa_api::{RiskTier, ToolCtx, ToolResult};

use crate::approval::{risk_name, Approval, ApprovalOutcome, ApprovalRequest, DenyAll};
use crate::component::ComponentTool;
use crate::events::{AgentEvent, EventSink};
use crate::filter::{ToolFilter, WorkspaceRoot};
use crate::prompt;
use crate::registry::{RegistryError, ToolRegistry};
use crate::tools::{truncate, BashTool, EditTool, ReadTool, WriteTool};

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("LLM 调用失败：{0}")]
    Llm(String),
    #[error("回合被拒绝：{0}")]
    Denied(String),
    #[error("工具注册失败：{0}")]
    Registry(#[from] RegistryError),
    #[error("组件工具不可用：{0}")]
    Component(String),
    #[error("已达到 {0} 步上限仍未结束，回合中止（可能是工具反复失败或提示词不足）")]
    StepBudget(usize),
    /// 用户主动停止。**不是失败**：不写历史、不占轮次，UI 应显示"已取消"而非报错。
    #[error("已取消本轮生成")]
    Cancelled,
    /// 会话快照的序列化/校验失败。
    #[error("{0}")]
    Session(String),
}

/// 会话快照。字段刻意少：只保留"重放这一轮对话必须知道的东西"。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    /// 已完成的回合数。恢复后下一回合从这里继续加一，
    /// 否则组件看到的回合号会从头开始，"本回合新增"这类增量逻辑会算错。
    pub turn: u64,
    pub history: Vec<ChatMessage>,
}

/// 校验历史形状：`tool` 消息必须能对应到前面某个 `assistant.tool_calls` 的 id。
///
/// 只做这一条——它是 provider 唯一会直接判 400 的形状错误，其余（空内容、
/// 角色交替）各家宽容度不同，内核不该替 provider 定规矩。
fn validate_history(history: &[ChatMessage]) -> Result<(), AgentError> {
    let mut open: Vec<&str> = Vec::new();
    for (i, m) in history.iter().enumerate() {
        match m.role {
            ChatRole::Assistant => {
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        open.push(c.id.as_str());
                    }
                }
            }
            ChatRole::Tool => {
                let id = m.tool_call_id.as_deref().unwrap_or_default();
                if id.is_empty() {
                    return Err(AgentError::Session(format!(
                        "第 {i} 条 tool 消息缺少 tool_call_id"
                    )));
                }
                if let Some(pos) = open.iter().position(|x| *x == id) {
                    open.remove(pos);
                } else {
                    return Err(AgentError::Session(format!(
                        "第 {i} 条 tool 消息的 id `{id}` 没有对应的 assistant 调用"
                    )));
                }
            }
            ChatRole::System | ChatRole::User => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// 单回合最多几次 LLM 往返。超限中止而不是无限循环。
    pub max_steps: usize,
    /// 单条工具输出进上下文的字符上限。
    pub max_tool_output: usize,
    /// 历史消息的字符预算，超出时从最早的"组"开始丢弃。
    pub context_budget: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 24,
            max_tool_output: 16_000,
            context_budget: 120_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
    pub steps: usize,
    pub tool_calls: usize,
    pub usage: CompletionUsage,
}

/// 极简 Agent。
pub struct Agent {
    provider: Arc<dyn LlmProvider>,
    /// 工具表。用 `Arc` 共享：组件回调（`tools.invoke`）要看到同一张表。
    registry: Arc<ToolRegistry>,
    host: Option<Arc<ComponentHost>>,
    approval: Arc<dyn Approval>,
    cfg: AgentConfig,
    sink: Option<EventSink>,

    session_id: String,
    root: Option<PathBuf>,
    /// 每回合重解析工作区根。`None` = 用构造期给死的 `root`。
    ///
    /// 分开存而不是替换 `root`：resolver 每回合可能返回 `None`（用户切到"无空间"），
    /// 这时必须**清空** root 让文件工具 fail-closed，而不是悄悄退回上一次的根。
    root_resolver: Option<Arc<dyn WorkspaceRoot>>,
    /// 每轮可见的工具面。`None` = 不过滤。
    filter: Option<Arc<dyn ToolFilter>>,
    scope: Vec<String>,
    denylist: Vec<String>,
    read_only: bool,

    history: Vec<ChatMessage>,
    /// 角色设定（领域 persona）。装配期定，回合内不变。
    persona: String,
    /// 装配层注入的提示词段（领域工作范式/红线、空间记忆、阶段状态……）。
    ///
    /// 内核只负责**摆放位置**，不理解段的含义，也不认识产生它们的子系统；
    /// 这样领域包/记忆/技能都能换成组件，提示词骨架不用跟着改。
    prompt_sections: Vec<String>,
    /// 组件提供的提示词段（技能目录、知识库指引……）。
    ///
    /// 与 `prompt_sections` **分开存**：后者每回合被装配层整段替换（AGENTS.md 改了
    /// 下回合生效），若把组件段混进去，刷新时会连带把技能目录抹掉——症状是
    /// "改了个 AGENTS.md，模型突然不知道有哪些技能"。
    component_sections: Vec<String>,
    /// 本回合组件注入的上下文注记（跨检查点累积，回合结束清空）。
    notes: Vec<String>,
    /// `turn-end` 给出的后续消息，下一回合开头作为用户消息注入。
    pending_follow_ups: Vec<String>,
    turn_no: u64,
    started: bool,
    compacted_groups: u64,
    /// 取消标志。UI 点"停止"置 `true`，本回合在下一个检查点退出。
    ///
    /// 用 `Arc<AtomicBool>` 而不是 channel：停止是幂等**状态**而非消息，
    /// 置位多次与置位一次等价；channel 还需要额外一次调度才能被看到，
    /// 而工具是同步阻塞的，慢一步就意味着白等一次工具执行。
    cancel: Arc<AtomicBool>,
}

impl Agent {
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            provider,
            registry: Arc::new(ToolRegistry::new()),
            host: None,
            approval: Arc::new(DenyAll),
            cfg: AgentConfig::default(),
            sink: None,
            session_id: "default".to_string(),
            root: None,
            root_resolver: None,
            filter: None,
            scope: Vec::new(),
            denylist: Vec::new(),
            read_only: false,
            history: Vec::new(),
            persona: String::new(),
            prompt_sections: Vec::new(),
            component_sections: Vec::new(),
            notes: Vec::new(),
            pending_follow_ups: Vec::new(),
            turn_no: 0,
            started: false,
            compacted_groups: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 取消令牌。UI 持有这个句柄，置 `true` 即请求停止当前回合。
    ///
    /// 语义边界：停止**等到**下一个检查点才生效。正在跑的 LLM 请求与正在跑的
    /// 工具不会被打断（那需要贯穿 provider 与子进程的取消能力），但之后不会
    /// 再发起新的调用——对用户来说"点了停止就不再往下走"是可接受的，
    /// 而"点了停止还继续调三次工具"是不可接受的。
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// 换成一个外部提供的取消令牌。
    ///
    /// 为什么需要：UI 层通常先创建令牌、把它交给停止按钮，再创建 Agent；
    /// 若 Agent 总是自造令牌，按钮拿到的就是另一个原子量——点了没反应，
    /// 而这种"没反应"在测试里也不会报错，只会在真机上表现为"停止失效"。
    pub fn with_cancel_token(mut self, token: Arc<AtomicBool>) -> Self {
        self.cancel = token;
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn check_cancel(&self) -> Result<(), AgentError> {
        if self.cancelled() {
            Err(AgentError::Cancelled)
        } else {
            Ok(())
        }
    }

    // -- 装配 --------------------------------------------------------------

    pub fn with_config(mut self, cfg: AgentConfig) -> Self {
        self.cfg = cfg;
        self
    }

    pub fn with_session(mut self, id: impl Into<String>) -> Self {
        self.session_id = id.into();
        self
    }

    /// 工作区根目录。会在装配时 canonicalize（策略判定依赖真实前缀）。
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        let p = root.into();
        self.root = Some(std::fs::canonicalize(&p).unwrap_or(p));
        self
    }

    /// 每回合重解析工作区根（`ws.switch` 之后下一回合自动生效）。
    ///
    /// 与 `with_root` 可同时存在：resolver 优先，且它返回 `None` 时 root 会被清空
    /// ——"切到没有空间"必须真的变成"没有空间"，不能退回旧值。
    pub fn with_root_resolver(mut self, resolver: Arc<dyn WorkspaceRoot>) -> Self {
        self.root_resolver = Some(resolver);
        self
    }

    /// 每轮可见工具面（阶段/空间/领域组约束）。
    ///
    /// 只在"取工具表"与"调用现场"两处生效，不影响注册表本身：组件回调面用的是
    /// 另一套（`InvokePolicy`），两者刻意分开——模型的可见面与组件的能力面不是一回事。
    pub fn with_tool_filter(mut self, filter: Arc<dyn ToolFilter>) -> Self {
        self.filter = Some(filter);
        self
    }

    /// 当前一轮的可见工具名集合。`None` = 全部可见。
    fn visible_names(&self) -> Option<std::collections::BTreeSet<String>> {
        self.filter.as_ref().and_then(|f| f.visible())
    }

    fn is_visible(&self, name: &str) -> bool {
        match self.visible_names() {
            Some(set) => set.contains(name),
            None => true,
        }
    }

    /// 按 resolver 刷新本回合的工作区根。
    fn refresh_root(&mut self) {
        let Some(resolver) = &self.root_resolver else {
            return;
        };
        match resolver.resolve() {
            Some(p) => {
                let p = std::fs::canonicalize(&p).unwrap_or(p);
                if self.root.as_deref() != Some(p.as_path()) {
                    self.root = Some(p);
                }
            }
            // 显式无根：清空，让 `Policy` 按 fail-closed 拒绝文件访问。
            None => self.root = None,
        }
    }

    /// 本回合的工作区根（UI 展示 / 轨迹核对用）。
    pub fn workspace_root(&self) -> Option<&std::path::Path> {
        self.root.as_deref()
    }

    pub fn with_scope(mut self, scope: Vec<String>) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_denylist(mut self, denylist: Vec<String>) -> Self {
        self.denylist = denylist;
        self
    }

    pub fn with_read_only(mut self, yes: bool) -> Self {
        self.read_only = yes;
        self
    }

    pub fn with_approval(mut self, approval: Arc<dyn Approval>) -> Self {
        self.approval = approval;
        self
    }

    pub fn with_events(mut self, sink: EventSink) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn with_host(mut self, host: Arc<ComponentHost>) -> Self {
        self.host = Some(host);
        self
    }

    /// 角色设定（领域 persona）。放在骨架**之前**：先定"你是谁"，再讲"怎么做"。
    ///
    /// 传空串等于不设，骨架会顶上——不要让领域包用一句"你是助手"覆盖掉
    /// 骨架里的工作方式，那会把 ReAct 约束一起抹掉。
    pub fn with_persona(mut self, persona: impl Into<String>) -> Self {
        self.persona = persona.into();
        self
    }

    /// 追加提示词段（领域工作范式/红线、空间记忆、阶段状态、知识目录……）。
    ///
    /// 顺序即优先级：装配层按"先约束、后素材"排好再传进来，内核不再排序——
    /// 内核不知道哪段是约束、哪段是素材，猜错就会把红线排到工作范式后面。
    pub fn with_prompt_sections(mut self, sections: impl IntoIterator<Item = String>) -> Self {
        self.prompt_sections = sections.into_iter().collect();
        self
    }

    /// 替换提示词段（每回合刷新用：AGENTS.md 改了下回合就生效）。
    ///
    /// 与 [`with_prompt_sections`](Self::with_prompt_sections) 的差别只是所有权：
    /// 装配层已经持有 `&mut Agent` 时，为了换一段提示词把历史与工具表搬进新
    /// Agent 没有意义，也容易漏搬（漏了就静默丢历史）。
    pub fn set_prompt_sections(&mut self, sections: impl IntoIterator<Item = String>) {
        self.prompt_sections = sections.into_iter().collect();
    }

    /// 设置组件提供的提示词段（装配期装完组件后调一次）。
    ///
    /// 与 [`set_prompt_sections`](Self::set_prompt_sections) 分离，见字段注释：
    /// 装配层每回合刷新 AGENTS.md 时不该顺手把组件段一起清掉。
    pub fn set_component_sections(&mut self, sections: impl IntoIterator<Item = String>) {
        self.component_sections = sections
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
    }

    /// 当前组件段的条数（自检/测试用，不参与推理）。
    pub fn component_section_count(&self) -> usize {
        self.component_sections.len()
    }

    /// 挂上组件宿主（装配期用：先造 Agent，再按需装组件）。
    ///
    /// 与 `with_host` 的区别只是所有权：装配层已经拿到 `&mut Agent` 时，
    /// 再造一个新 Agent 搬一遍历史/工具表没有意义。
    pub fn set_host(&mut self, host: Arc<ComponentHost>) {
        self.host = Some(host);
    }

    /// 注册四个内置工具。
    pub fn with_builtin_tools(mut self) -> Result<Self, AgentError> {
        self.add_tool(Arc::new(ReadTool))?;
        self.add_tool(Arc::new(WriteTool))?;
        self.add_tool(Arc::new(EditTool))?;
        self.add_tool(Arc::new(BashTool))?;
        Ok(self)
    }

    pub fn add_tool(&mut self, tool: Arc<dyn wpa_api::Tool>) -> Result<(), AgentError> {
        self.registry.insert(tool)?;
        Ok(())
    }

    /// 把一个已装载组件的工具全部接进注册表。
    ///
    /// 返回接入了几个。组件不存在/工具面读不出来时返回错误——不静默当"零个工具"，
    /// 否则用户会看到"组件装好了但模型从不调用它"，且没有任何线索。
    pub fn add_component_tools(&mut self, id: &str) -> Result<usize, AgentError> {
        let host = self
            .host
            .clone()
            .ok_or_else(|| AgentError::Component("尚未装配 ComponentHost".into()))?;
        let specs = host
            .tools(id)
            .map_err(|e| AgentError::Component(format!("{id}: {e}")))?;
        let mut n = 0;
        for spec in specs {
            let tool = ComponentTool::new(host.clone(), id, spec)
                .map_err(AgentError::Component)?;
            self.registry.insert(Arc::new(tool))?;
            n += 1;
        }
        Ok(n)
    }

    /// 工具表句柄：装配层用它构造 `RegistryServices`（组件回调面）。
    pub fn registry_handle(&self) -> Arc<ToolRegistry> {
        self.registry.clone()
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn history(&self) -> &[ChatMessage] {
        &self.history
    }

    pub fn restore_history(&mut self, history: Vec<ChatMessage>, turn_no: u64) {
        self.history = history;
        self.turn_no = turn_no;
    }

    pub fn turn_no(&self) -> u64 {
        self.turn_no
    }

    // -- 事件总线 ----------------------------------------------------------

    fn checkpoint(
        &self,
        kind: EventKind,
        turn: u64,
        tool: Option<&str>,
        risk: Option<&str>,
        payload: Value,
    ) -> Decision {
        let Some(host) = &self.host else {
            return Decision::default();
        };
        let mut ev = PluginEvent::new(kind, turn).with_payload(payload.to_string());
        if let Some(t) = tool {
            ev = ev.with_tool(t, risk.unwrap_or("none"));
        }
        host.emit(&ev)
    }

    fn emit(&self, e: AgentEvent) {
        if let Some(sink) = &self.sink {
            sink(&e);
        }
    }

    /// 把检查点的副作用落到会话上（拦截由调用方处理）。
    fn absorb_side(&mut self, d: &Decision) {
        for s in &d.steers {
            self.history
                .push(user_message(format!("（运行时注入的纠正）{s}")));
        }
        for f in &d.follow_ups {
            self.pending_follow_ups.push(f.clone());
        }
        for m in &d.modifies {
            // `context` 检查点的约定载荷是 `{"note": "..."}`：直接取 note 文本，
            // 避免把一段 JSON 原样塞进系统提示词。
            let text = serde_json::from_str::<Value>(m)
                .ok()
                .and_then(|v| {
                    v.get("note")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("组件改写：{m}"));
            self.notes.push(text);
        }
        if d.dropped > 0 {
            self.emit(AgentEvent::Notice(format!(
                "有组件想施加更多改动，被上限丢弃 {} 条",
                d.dropped
            )));
        }
    }

    fn collect_notes(&mut self) {
        if let Some(host) = &self.host {
            self.notes.extend(host.drain_notes());
        }
    }

    // -- 上下文 ------------------------------------------------------------

    fn system_text(&self) -> String {
        let mut s = String::new();
        let persona = self.persona.trim();
        if !persona.is_empty() {
            s.push_str(persona);
            s.push_str("\n\n");
        }
        s.push_str(&prompt::system_prompt());

        // 注入段排在骨架之后、工具表之前：工具表是"能做什么"的索引，
        // 放最后便于模型在读完约束/素材后立刻看到可用手段。
        for section in &self.prompt_sections {
            let t = section.trim();
            if t.is_empty() {
                continue;
            }
            s.push_str("\n\n");
            s.push_str(t);
        }

        // 组件段排在装配层段落之后：前者是"约束/素材"，后者是"工具目录/检索指引"，
        // 模型读到最后一条时正好紧邻工具表。
        for section in &self.component_sections {
            let t = section.trim();
            if t.is_empty() {
                continue;
            }
            s.push_str("\n\n");
            s.push_str(t);
        }

        let briefs = self.registry.briefs();
        let briefs = match self.visible_names() {
            Some(set) => briefs.into_iter().filter(|(n, _, _)| set.contains(n)).collect(),
            None => briefs,
        };
        let list = prompt::render_tool_list(
            briefs
                .iter()
                .map(|(n, b, r)| (n.as_str(), b.as_str(), r.as_str())),
        );
        s.push_str("\n\n");
        s.push_str(&list);

        if !self.notes.is_empty() {
            s.push_str("\n## 本回合上下文注记\n");
            for n in &self.notes {
                s.push_str(&format!("- {n}\n"));
            }
        }
        s
    }

    /// 当前上下文占用估算（token）。UI 进度条用。
    ///
    /// 口径：系统提示词（含工具表与注入段）+ 全部历史。**不是**累计消耗——
    /// 累计消耗由 `TurnOutcome.usage` 给出。两者混用会让进度条显示 200%，
    /// 而用户看到的是"上下文要爆了"的假警报。
    pub fn context_tokens(&self) -> u64 {
        let system = crate::tokens::estimate(&self.system_text());
        let history: usize = self
            .history
            .iter()
            .map(|m| {
                crate::tokens::estimate(&m.content)
                    + m.tool_calls
                        .as_ref()
                        .map(|cs| cs.iter().map(|c| crate::tokens::estimate(&c.arguments)).sum())
                        .unwrap_or(0)
            })
            .sum();
        (system + history) as u64
    }

    // -- 会话快照 ----------------------------------------------------------

    /// 导出当前会话（会话号 + 回合号 + 全部历史）。
    ///
    /// 内核**只管形状，不管落盘**：写到哪个文件、用 json 还是 sqlite、什么时候
    /// 清旧记录，全由装配层决定。内核一旦认识"会话目录"，就又要为一个产品形态
    /// 背一份 IO 逻辑。
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id.clone(),
            turn: self.turn_no,
            history: self.history.clone(),
        }
    }

    /// 导出成 JSON 文本（落盘/跨进程传递用）。
    pub fn export_session(&self) -> Result<String, AgentError> {
        serde_json::to_string(&self.snapshot())
            .map_err(|e| AgentError::Session(format!("会话序列化失败：{e}")))
    }

    /// 从 [`Agent::export_session`] 的产物恢复。
    ///
    /// 恢复是**整体替换**而非合并：会话号、回合号、历史一起换掉。
    /// 合并会让"打开旧会话"变成"把旧会话接到当前对话后面"，
    /// 历史里出现两段互不相关的 tool 链，provider 会直接判 400。
    ///
    /// 恢复前会校验历史形状（tool 消息必须紧跟带 `tool_call_id` 的调用），
    /// 因为一份被手工编辑过的会话文件若带着孤立 tool 消息，错误会迟到一个
    /// 完整回合之后才由 provider 报出来，届时归因已经很难。
    pub fn restore_session(&mut self, json: &str) -> Result<(), AgentError> {
        let snap: SessionSnapshot = serde_json::from_str(json)
            .map_err(|e| AgentError::Session(format!("会话反序列化失败：{e}")))?;
        validate_history(&snap.history)?;
        self.session_id = snap.session_id;
        self.turn_no = snap.turn;
        self.history = snap.history;
        // 恢复后不再补发 agent-start：那是"新会话开始"的语义，
        // 旧会话恢复时组件不该被要求重新初始化（它们的状态本来就还在 kv 里）。
        self.started = true;
        self.notes.clear();
        self.pending_follow_ups.clear();
        Ok(())
    }

    fn build_messages(&self) -> Vec<ChatMessage> {
        let mut out = Vec::with_capacity(self.history.len() + 1);
        out.push(system_message(self.system_text()));
        out.extend(self.history.iter().cloned());
        out
    }

    fn history_chars(&self) -> usize {
        self.history.iter().map(|m| m.content.chars().count()).sum()
    }

    /// 上下文超预算时从最早的"组"开始丢。
    ///
    /// 一组 = 一条 user 消息及其后的 assistant/tool 消息。按组丢是为了保证
    /// 不会留下"孤立的 tool 结果"——那种历史会被 provider 直接判 400。
    fn compact(&mut self) {
        let budget = self.cfg.context_budget;
        if self.history_chars() <= budget {
            return;
        }

        // 压缩前必须给组件一次否决机会：压缩会丢历史，而组件可能正是靠历史工作的。
        let d = self.checkpoint(
            EventKind::BeforeCompact,
            0,
            None,
            None,
            json!({"chars": self.history_chars(), "budget": budget}),
        );
        if let Some(reason) = d.deny.clone() {
            self.emit(AgentEvent::Notice(format!(
                "组件拒绝压缩上下文（{reason}），本轮按原样发送"
            )));
            return;
        }
        self.absorb_side(&d);

        let mut dropped = false;
        while self.history_chars() > budget && self.history.len() > 2 {
            let end = self
                .history
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, m)| m.role == ChatRole::User)
                .map(|(i, _)| i)
                .unwrap_or(self.history.len());
            if end >= self.history.len() {
                // 只剩当前这一组：不能再丢，否则等于丢掉用户刚说的话。
                break;
            }
            self.history.drain(0..end);
            self.compacted_groups += 1;
            dropped = true;
        }
        if dropped {
            // 结构化事件而不是 Notice：UI 要的是"已折叠 N 组"这个可数状态，
            // 文本提示没法拿来做折叠徽标或展开历史。
            self.emit(AgentEvent::Compacted {
                turn: self.turn_no,
                dropped: self.compacted_groups,
                kept_messages: self.history.len(),
            });
        }
    }

    fn tool_ctx(&self, turn: u64) -> ToolCtx {
        ToolCtx {
            session_id: self.session_id.clone(),
            turn,
            workspace_root: self.root.clone(),
            scope: self.scope.clone(),
            denylist: self.denylist.clone(),
            read_only: self.read_only,
        }
    }

    // -- 主循环 ------------------------------------------------------------

    pub async fn turn(&mut self, input: &str) -> Result<TurnOutcome, AgentError> {
        // 取消必须"不写历史、不占轮次"：进入前拍快照，取消时原样回滚。
        // 用包装函数而不是在每个 `?` 前各写一次回滚，是因为回滚点会随主循环
        // 增删而漂移——集中一处才不会出现"某个新加的检查点忘了回滚"。
        let mark = (self.history.len(), self.turn_no);
        match self.run_turn(input).await {
            Err(AgentError::Cancelled) => {
                self.history.truncate(mark.0);
                self.turn_no = mark.1;
                self.emit(AgentEvent::Notice("已取消本轮生成。".into()));
                Err(AgentError::Cancelled)
            }
            other => other,
        }
    }

    async fn run_turn(&mut self, input: &str) -> Result<TurnOutcome, AgentError> {
        // 上一回合遗留的取消标志在这里拦下：否则"停止"会把下一回合一起吞掉。
        self.check_cancel()?;
        // 工作区根每回合重解析：`ws.switch` 之后下一回合自动生效。
        // 放在 turn_no 自增之前：本回合所有工具与检查点看到的是同一个根。
        self.refresh_root();
        self.turn_no += 1;
        let turn = self.turn_no;
        self.history.push(user_message(input));
        self.notes.clear();
        self.emit(AgentEvent::TurnStart { turn });

        if !self.started {
            self.started = true;
            let d = self.checkpoint(
                EventKind::AgentStart,
                0,
                None,
                None,
                json!({"session": self.session_id}),
            );
            if let Some(reason) = d.deny.clone() {
                return Err(AgentError::Denied(reason));
            }
            self.absorb_side(&d);
        }

        if !self.pending_follow_ups.is_empty() {
            let ups = std::mem::take(&mut self.pending_follow_ups);
            for u in ups {
                self.history
                    .push(user_message(format!("（上一回合的后续要求）{u}")));
            }
        }

        let d = self.checkpoint(
            EventKind::TurnStart,
            turn,
            None,
            None,
            json!({"input": input}),
        );
        if let Some(reason) = d.deny.clone() {
            return Err(AgentError::Denied(reason));
        }
        self.absorb_side(&d);

        // 上下文装配检查点：组件在这里注入「本轮要知道的事」。
        // 放在 turn-start 之后、第一次 LLM 调用之前，保证模型第一次就能看到。
        let d = self.checkpoint(
            EventKind::Context,
            turn,
            None,
            None,
            json!({"messages": self.history.len()}),
        );
        if let Some(reason) = d.deny.clone() {
            return Err(AgentError::Denied(reason));
        }
        self.absorb_side(&d);

        let mut steps = 0usize;
        let mut tool_calls = 0usize;
        let mut usage = CompletionUsage::default();
        let text;

        loop {
            self.check_cancel()?;
            if steps >= self.cfg.max_steps {
                return Err(AgentError::StepBudget(self.cfg.max_steps));
            }
            steps += 1;

            self.collect_notes();
            self.compact();

            let messages = self.build_messages();
            let d = self.checkpoint(
                EventKind::BeforeLlm,
                turn,
                None,
                None,
                json!({"messages": messages.len(), "chars": self.history_chars()}),
            );
            if let Some(reason) = d.deny.clone() {
                return Err(AgentError::Denied(reason));
            }
            self.absorb_side(&d);

            // before-llm 的 steer 已经进历史；重新构建一次，保证模型看到的就是最新上下文。
            let messages = self.build_messages();
            // 工具面在这里现算，而不是装配期裁死：阶段推进/空间切换之后，
            // 下一轮就该看到新的工具集（旧链路只能单向收缩，是个真实缺陷）。
            let schemas = match self.visible_names() {
                Some(set) => self
                    .registry
                    .schemas()
                    .into_iter()
                    .filter(|s| set.contains(&s.name))
                    .collect(),
                None => self.registry.schemas(),
            };
            // 流式优先：provider 支持 SSE 就逐字上屏（UI 才有"正在打字"的反馈），
            // 不支持则退回一次返回。两条路径产出同一个 `Completion`，后续逻辑不分叉。
            //
            // 为什么把 provider / sink 先 clone 出来：`as_streamer()` 借的是 provider，
            // 而 await 期间不能同时持有 `&mut self`。克隆 Arc 是为了让借用在本地结束。
            let provider = self.provider.clone();
            let sink = self.sink.clone();
            let completion = match provider.as_streamer() {
                Some(streamer) => {
                    let on_delta = move |d: &str| {
                        if let Some(sink) = &sink {
                            sink(&AgentEvent::AssistantDelta {
                                turn,
                                delta: d.to_string(),
                            });
                        }
                    };
                    streamer
                        .stream_complete(&messages, &schemas, &on_delta)
                        .await
                }
                None => provider.complete(&messages, &schemas).await,
            }
            .map_err(|e| AgentError::Llm(e.to_string()))?;
            usage.prompt_tokens += completion.usage.prompt_tokens;
            usage.completion_tokens += completion.usage.completion_tokens;

            // 请求期间用户可能已经点了停止：结果照收（token 已花掉），
            // 但不再据此发起任何工具调用，直接退回给 UI 显示"已取消"。
            self.check_cancel()?;

            let content = completion.content.clone().unwrap_or_default();
            let calls = completion.tool_calls.clone();

            // 原生推理只用于展示，不回注历史——回注会让下一轮模型把自己
            // 上一次的草稿当成事实复述，且各家的 reasoning 格式互不兼容。
            if let Some(r) = completion.reasoning.clone() {
                if !r.trim().is_empty() {
                    self.emit(AgentEvent::Reasoning { turn, text: r });
                }
            }

            let d = self.checkpoint(
                EventKind::AfterLlm,
                turn,
                None,
                None,
                json!({
                    "content": truncate(&content, 2_000),
                    "tool_calls": calls.len(),
                }),
            );
            if let Some(reason) = d.deny.clone() {
                return Err(AgentError::Denied(reason));
            }
            self.absorb_side(&d);

            self.history.push(ChatMessage {
                role: ChatRole::Assistant,
                content: content.clone(),
                tool_calls: if calls.is_empty() {
                    None
                } else {
                    Some(calls.clone())
                },
                tool_call_id: None,
            });

            if !content.trim().is_empty() {
                self.emit(AgentEvent::AssistantText {
                    turn,
                    text: content.clone(),
                });
            }

            if calls.is_empty() {
                text = content;
                break;
            }

            for call in calls {
                tool_calls += 1;
                let msg = self.run_one_tool(turn, call).await;
                self.history.push(msg);
            }
        }

        let d = self.checkpoint(
            EventKind::TurnEnd,
            turn,
            None,
            None,
            json!({"steps": steps, "tool_calls": tool_calls}),
        );
        self.absorb_side(&d);
        // follow-up 已进 `pending_follow_ups`，下一回合开头生效。
        self.notes.clear();

        self.emit(AgentEvent::TurnEnd {
            turn,
            steps,
            ok: true,
        });

        Ok(TurnOutcome {
            text,
            steps,
            tool_calls,
            usage,
        })
    }

    /// 执行一次工具调用，返回要写进历史的 `tool` 消息。
    async fn run_one_tool(&mut self, turn: u64, call: ToolCall) -> ChatMessage {
        let tool_msg = |id: &str, content: String| ChatMessage {
            role: ChatRole::Tool,
            content,
            tool_calls: None,
            tool_call_id: Some(id.to_string()),
        };

        // 一次响应里可能带多个工具调用，用户可能在中间点了停止：
        // 剩下的不再执行。这条消息会随整回合回滚，只用于让 UI 轨迹有交代。
        if self.cancelled() {
            return tool_msg(&call.id, "（用户已停止，本次调用未执行）".to_string());
        }

        // 不可见 = 不可调。这条必须在"工具是否存在"之前判：
        // 模型可能从上一轮的上下文里记住了一个已被阶段裁掉的工具名，
        // 那种调用不该报"工具不存在"（它会以为是自己写错了名字），
        // 而应报"本轮工具面里没有它"（它会知道要换个办法）。
        if !self.is_visible(&call.name) {
            let msg = format!(
                "工具 `{}` 不在本轮可用工具面内（阶段或空间限制），本次未执行",
                call.name
            );
            self.emit(AgentEvent::ToolEnd {
                turn,
                tool: call.name.clone(),
                ok: false,
                preview: msg.clone(),
                duration_ms: 0,
            });
            return tool_msg(&call.id, msg);
        }

        // 工具不存在必须**先报**，不能交给风险判定兜底。
        // 旧路径把未知工具当 `Critical` 去走审批，用户看到的是"未获审批"——
        // 一个"根本没这个工具"的问题被说成"风险太高被拒"，归因完全错位。
        let Some(tool) = self.registry.get(&call.name) else {
            let msg = format!("工具 `{}` 不存在（可能在装配后被卸载）", call.name);
            self.emit(AgentEvent::ToolEnd {
                turn,
                tool: call.name.clone(),
                ok: false,
                preview: msg.clone(),
                duration_ms: 0,
            });
            return tool_msg(&call.id, msg);
        };

        let mut args: Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("参数不是合法 JSON：{e}");
                self.emit(AgentEvent::ToolEnd {
                    turn,
                    tool: call.name.clone(),
                    ok: false,
                    preview: msg.clone(),
                    duration_ms: 0,
                });
                return tool_msg(&call.id, msg);
            }
        };

        let risk = self.registry.risk_for(&call.name, &args);
        self.emit(AgentEvent::ToolStart {
            turn,
            tool: call.name.clone(),
            args: truncate(&args.to_string(), 500),
            risk: risk_name(risk).to_string(),
        });

        let d = self.checkpoint(
            EventKind::BeforeTool,
            turn,
            Some(&call.name),
            Some(risk_name(risk)),
            json!({"args": args}),
        );

        // 组件改写工具参数：只接受 JSON 对象，按浅合并覆盖同名字段。
        for m in &d.modifies {
            match serde_json::from_str::<Value>(m) {
                Ok(Value::Object(obj)) if args.is_object() => {
                    let target = args.as_object_mut().expect("已判定是对象");
                    for (k, v) in obj {
                        target.insert(k, v);
                    }
                }
                Ok(Value::Object(_)) => {
                    self.notes.push(format!("组件试图改写 `{}` 的参数但参数不是对象", call.name));
                }
                _ => {
                    self.notes
                        .push(format!("组件对 `{}` 的改写不是 JSON 对象，已忽略", call.name));
                }
            }
        }
        for s in &d.steers {
            self.history
                .push(user_message(format!("（运行时注入的纠正）{s}")));
        }

        let mut blocked: Option<String> = d.deny.clone().map(|r| format!("被组件拒绝：{r}"));

        // 参数校验放在组件改写之后：让 modify 补参数算数（这正是它的用途）。
        // 放在审批之前：缺参的调用注定失败，不该再打断用户要一次点击。
        if blocked.is_none() {
            let missing = self.registry.missing_required(&call.name, &args);
            if !missing.is_empty() {
                blocked = Some(format!(
                    "缺少必填参数：{}（本次未执行）",
                    missing.join("、")
                ));
            }
        }

        if blocked.is_none() && (d.requires_approval() || risk.needs_approval()) {
            let req = ApprovalRequest {
                tool: call.name.clone(),
                args: args.clone(),
                risk,
                reason: d.ask.clone(),
            };
            match self.approval.decide(&req).await {
                ApprovalOutcome::Approve => {}
                ApprovalOutcome::Deny(why) => blocked = Some(format!("未获审批：{why}")),
            }
        }

        let result = match blocked {
            Some(reason) => ToolResult::failure(reason),
            None => {
                let ctx = self.tool_ctx(turn);
                tool.call(&ctx, args).await
            }
        };

        let result = self.cap_output(result);

        let d = self.checkpoint(
            EventKind::AfterTool,
            turn,
            Some(&call.name),
            Some(risk_name(risk)),
            json!({"ok": result.ok, "summary": truncate(&result.content, 1_000)}),
        );
        self.absorb_side(&d);

        let preview = truncate(&result.content, 300);
        self.emit(AgentEvent::ToolEnd {
            turn,
            tool: call.name.clone(),
            ok: result.ok,
            preview,
            duration_ms: result.duration_ms,
        });

        let body = if result.ok {
            result.content
        } else {
            format!("工具执行失败：{}", result.content)
        };
        tool_msg(&call.id, body)
    }

    fn cap_output(&self, mut r: ToolResult) -> ToolResult {
        let max = self.cfg.max_tool_output;
        if r.content.chars().count() > max {
            r.content = truncate(&r.content, max);
        }
        r
    }

    /// 回合结束后释放：通知组件"智能体结束"，便于它们落盘/清理。
    pub fn finish(&mut self) {
        if self.host.is_some() {
            let d = self.checkpoint(EventKind::AgentEnd, 0, None, None, json!({}));
            self.absorb_side(&d);
        }
    }

    /// 当前会话的 `read_only` 与风险档一起决定"这个工具现在能不能用"，
    /// 供 UI 置灰按钮（内核不据此拦截，拦截在调用现场）。
    pub fn tool_usable(&self, name: &str, args: &Value) -> Option<RiskTier> {
        if !self.registry.contains(name) {
            return None;
        }
        Some(self.registry.risk_for(name, args))
    }
}
