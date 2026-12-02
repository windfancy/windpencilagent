//! 事件与裁决：内核 ⇄ 组件之间唯一的"流程可被改变"的接口。
//!
//! 这里只放**类型与合并语义**，不放任何分发实现（谁去调组件、怎么加锁，是宿主的
//! 事，在 `wasm-host`）。之所以放在契约层：
//!
//! - `wpa-core` 需要返回/消费 `Decision`，但不该依赖 wasm；
//! - `wasm-host` 需要产生 `Decision`，但不该依赖内核；
//! - 两边共用同一套类型，才不会出现"内核版 Decision 与宿主版字段漂移"。
//!
//! 合并规则（源自 `wit/hooks.wit`，此处是**唯一实现**）：
//! 1. 任一 `deny` 立即终止分发，后续组件不再被调用；
//! 2. `allow` 短路后续 `ask`，但不短路 `deny`；
//! 3. 无 `allow` 且有 `ask` → 交人工审批；
//! 4. `modify` 按 priority 链式，上限 4 次（超出丢弃并计数，供审计）；
//! 5. `steer` / `follow-up` 累加去重，各上限 3 条；
//! 6. 超时 / 熔断 / trap 视作 `pass`，**绝不阻断主循环**。
//!
//! 这个模块刻意不依赖 wasmtime：合并逻辑是纯函数，可以脱离组件单测。

/// 检查点。与 `wit/hooks.wit` 的 `event-kind` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    BeforeLlm,
    AfterLlm,
    BeforeTool,
    AfterTool,
    BeforeCompact,
    Context,
}

impl EventKind {
    pub const ALL: [EventKind; 10] = [
        EventKind::AgentStart,
        EventKind::AgentEnd,
        EventKind::TurnStart,
        EventKind::TurnEnd,
        EventKind::BeforeLlm,
        EventKind::AfterLlm,
        EventKind::BeforeTool,
        EventKind::AfterTool,
        EventKind::BeforeCompact,
        EventKind::Context,
    ];

    /// 契约里的 kebab-case 名，用于审计与日志；与 WIT 变体名严格一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentStart => "agent-start",
            Self::AgentEnd => "agent-end",
            Self::TurnStart => "turn-start",
            Self::TurnEnd => "turn-end",
            Self::BeforeLlm => "before-llm",
            Self::AfterLlm => "after-llm",
            Self::BeforeTool => "before-tool",
            Self::AfterTool => "after-tool",
            Self::BeforeCompact => "before-compact",
            Self::Context => "context",
        }
    }

    /// 该检查点是否**必须**带工具名与风险档。
    /// before/after-tool 之外给 `none` 会让审批链拿到不完整上下文。
    pub fn is_tool_point(self) -> bool {
        matches!(self, Self::BeforeTool | Self::AfterTool)
    }
}

/// 一次投递给插件的检查点事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEvent {
    pub kind: EventKind,
    /// 当前回合序号，从 1 计。非回合内检查点（如 agent-start）为 0。
    pub turn: u64,
    /// 仅工具检查点有值。
    pub tool: Option<String>,
    /// 仅 before-tool 有值：宿主已算好的**参数级**风险，插件不必重算。
    pub risk: Option<String>,
    /// JSON 载荷，结构按 kind 约定。
    pub payload: String,
}

impl PluginEvent {
    pub fn new(kind: EventKind, turn: u64) -> Self {
        Self {
            kind,
            turn,
            tool: None,
            risk: None,
            payload: "{}".to_string(),
        }
    }

    pub fn with_tool(mut self, tool: impl Into<String>, risk: impl Into<String>) -> Self {
        self.tool = Some(tool.into());
        self.risk = Some(risk.into());
        self
    }

    pub fn with_payload(mut self, payload: impl Into<String>) -> Self {
        self.payload = payload.into();
        self
    }
}

/// 单个组件对单个事件的表态。与 WIT `verdict` 逐变体对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 不表态。
    Pass,
    /// 显式放行：压过后续 `ask`，但压不过 `deny`。
    Allow,
    /// 拿不准，交人工审批。载荷是原因。
    Ask(String),
    /// 阻止。载荷是原因。
    Deny(String),
    /// 改写消息 / 工具参数 / 工具结果。载荷是按 kind 约定的 JSON。
    Modify(String),
    /// 中断当前流程，插入一条 steering 消息。
    Steer(String),
    /// 本轮结束后追加一条消息。
    FollowUp(String),
}

impl Verdict {
    /// 审计用的短标签，避免把整段载荷写进日志。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Allow => "allow",
            Self::Ask(_) => "ask",
            Self::Deny(_) => "deny",
            Self::Modify(_) => "modify",
            Self::Steer(_) => "steer",
            Self::FollowUp(_) => "follow-up",
        }
    }
}

/// `modify` 链式上限：超过后丢弃，防止一个劣质插件把消息改得面目全非。
pub const MAX_MODIFIES: usize = 4;
/// `steer` / `follow-up` 各自上限。
pub const MAX_STEERS: usize = 3;
pub const MAX_FOLLOW_UPS: usize = 3;

/// 分发结束后的聚合结果。宿主据此决定：拦截 / 审批 / 改写 / 注入。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// 首个 deny 的原因；有值即必须终止。
    pub deny: Option<String>,
    /// 待人工审批的原因（仅在没有 deny、也没有 allow 时保留）。
    pub ask: Option<String>,
    /// 有任一组件显式放行。
    pub allow: bool,
    /// 依 priority 顺序链式应用的改写载荷。
    pub modifies: Vec<String>,
    /// 中断插入的消息。
    pub steers: Vec<String>,
    /// 结束后追加的消息。
    pub follow_ups: Vec<String>,
    /// 被上限丢弃的条数，用于审计"有插件想改但被限流"。
    pub dropped: usize,
}

impl Decision {
    pub fn is_blocked(&self) -> bool {
        self.deny.is_some()
    }

    pub fn requires_approval(&self) -> bool {
        self.deny.is_none() && !self.allow && self.ask.is_some()
    }

    /// 是否对流程产生了实质影响（用于跳过无意义的后续处理）。
    pub fn is_inert(&self) -> bool {
        !self.is_blocked()
            && !self.requires_approval()
            && self.modifies.is_empty()
            && self.steers.is_empty()
            && self.follow_ups.is_empty()
    }

    /// 应用一个组件的表态。**顺序敏感**：调用方必须按 hook-priority 升序投递。
    pub fn apply(&mut self, v: Verdict) {
        match v {
            Verdict::Pass => {}
            Verdict::Allow => {
                // allow 短路 ask，但已经在场的 deny 不会被撤销（规则 2）。
                self.allow = true;
                self.ask = None;
            }
            Verdict::Ask(reason) => {
                if !self.allow && self.deny.is_none() && self.ask.is_none() {
                    self.ask = Some(reason);
                }
            }
            Verdict::Deny(reason) => {
                // 只记第一个：分发遇到 deny 就会中止，后续不会再进来。
                if self.deny.is_none() {
                    self.deny = Some(reason);
                }
            }
            Verdict::Modify(payload) => {
                if self.modifies.len() < MAX_MODIFIES {
                    self.modifies.push(payload);
                } else {
                    self.dropped += 1;
                }
            }
            Verdict::Steer(msg) => {
                if self.steers.len() < MAX_STEERS && !self.steers.contains(&msg) {
                    self.steers.push(msg);
                } else {
                    self.dropped += 1;
                }
            }
            Verdict::FollowUp(msg) => {
                if self.follow_ups.len() < MAX_FOLLOW_UPS && !self.follow_ups.contains(&msg) {
                    self.follow_ups.push(msg);
                } else {
                    self.dropped += 1;
                }
            }
        }
    }

    /// 连投递带合并的便捷入口：遇到 deny 立即停止（规则 1）。
    pub fn absorb(&mut self, verdicts: impl IntoIterator<Item = Verdict>) {
        for v in verdicts {
            let stop = matches!(v, Verdict::Deny(_));
            self.apply(v);
            if stop {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(vs: Vec<Verdict>) -> Decision {
        let mut out = Decision::default();
        out.absorb(vs);
        out
    }

    #[test]
    fn pass_keeps_everything_inert() {
        assert!(d(vec![Verdict::Pass, Verdict::Pass]).is_inert());
    }

    #[test]
    fn deny_stops_later_verdicts() {
        // 后面那个 Allow 不应该被吸收：分发遇到 deny 已终止。
        let out = d(vec![Verdict::Deny("危险".into()), Verdict::Allow]);
        assert!(out.is_blocked());
        assert_eq!(out.deny.as_deref(), Some("危险"));
        assert!(!out.allow, "deny 之后不应再吸收 allow");
    }

    #[test]
    fn allow_suppresses_ask_but_not_deny() {
        let out = d(vec![Verdict::Ask("不确定".into()), Verdict::Allow]);
        assert!(!out.requires_approval(), "allow 应短路 ask");
        assert!(out.ask.is_none());

        let out = d(vec![Verdict::Allow, Verdict::Deny("越界".into())]);
        assert!(out.is_blocked(), "allow 不能压过 deny");
        assert!(!out.requires_approval());
    }

    #[test]
    fn ask_alone_requires_approval() {
        let out = d(vec![Verdict::Ask("要人工确认".into())]);
        assert!(out.requires_approval());
        assert_eq!(out.ask.as_deref(), Some("要人工确认"));
    }

    #[test]
    fn first_ask_wins() {
        let out = d(vec![
            Verdict::Ask("第一个".into()),
            Verdict::Ask("第二个".into()),
        ]);
        assert_eq!(out.ask.as_deref(), Some("第一个"));
    }

    #[test]
    fn modifies_are_chained_and_capped() {
        let vs: Vec<Verdict> = (0..6)
            .map(|i| Verdict::Modify(format!("m{i}")))
            .collect();
        let out = d(vs);
        assert_eq!(out.modifies.len(), MAX_MODIFIES);
        assert_eq!(out.modifies[0], "m0", "链式必须保序，后者才能见前者结果");
        assert_eq!(out.dropped, 2, "超限要计数，供审计发现劣质插件");
    }

    #[test]
    fn steers_and_follow_ups_are_deduped_and_capped() {
        let out = d(vec![
            Verdict::Steer("停一下".into()),
            Verdict::Steer("停一下".into()),
            Verdict::FollowUp("建议下一步".into()),
            Verdict::FollowUp("建议下一步".into()),
        ]);
        assert_eq!(out.steers, vec!["停一下".to_string()]);
        assert_eq!(out.follow_ups, vec!["建议下一步".to_string()]);
    }

    #[test]
    fn event_kind_names_match_wit_contract() {
        // 名字一旦漂移，审计日志与 WIT 就对不上，排查会失真。
        assert_eq!(EventKind::BeforeTool.as_str(), "before-tool");
        assert_eq!(EventKind::Context.as_str(), "context");
        assert!(EventKind::BeforeTool.is_tool_point());
        assert!(!EventKind::TurnStart.is_tool_point());
    }
}
