//! 桌面审批桥：把内核的 [`Approval`] 接到一个"发卡片 / 等点击"的 UI 上。
//!
//! ## 为什么必须在内核之外
//!
//! 内核只该问"这次调用准不准"，不该知道"准不准"是弹窗问人、还是查白名单。
//! 但审批**又是**唯一会阻塞主循环的环节，所以实现必须满足三条硬约束：
//!
//! 1. **有超时且超时即拒**（fail-closed）：UI 崩了、窗口被关、用户走开，
//!    都不能让回合永远挂在等一个永不到来的点击上；
//! 2. **会话级白名单**：用户点"本会话都允许"之后，同类调用不再打扰——
//!    这是"可用性"与"安全"之间唯一被用户认可的折中；
//! 3. **一次调用一个 id**：同一回合可能有多个工具并行等待审批，
//!    回执必须能精确对上是哪一次的点击，不能靠"最近一个"。
//!
//! ## 与旧链路的关系
//!
//! 旧 `engine_thread` 用"串行门 + 原子状态"实现同样的事，代价是审批期间
//! 整个会话线程被占住。这里是 async oneshot：等待期间不占线程，UI 线程照常跑。

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use wpa_core::approval::risk_name;
use wpa_core::{Approval, ApprovalOutcome, ApprovalRequest};

/// 审批模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// 逐个问（默认）。
    Ask,
    /// 不问，全放。**只在用户显式开启时使用**。
    Auto,
    /// 不问，全拒。无人值守 / 后台任务用。
    Deny,
}

impl ApprovalMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// 推到 UI 的一张审批卡。
///
/// `args` 用 JSON 文本而不是 `serde_json::Value`：UI 层只需要展示，
/// 让它反序列化再序列化一遍没有意义，反而多一处可能失败的类型转换。
#[derive(Debug, Clone)]
pub struct PendingApproval {
    /// 回执用的唯一 id。
    pub id: u64,
    pub tool: String,
    pub args: String,
    pub risk: String,
    /// 组件给出的 `ask` 原因（若有）。
    pub reason: Option<String>,
}

/// 用户的选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// 只放行这一次。
    Once,
    /// 放行，且本会话内同工具不再问。
    Session,
    /// 拒绝。
    Deny,
}

/// 审批桥。UI 持 [`ApprovalBridge::take_requests`] 的接收端，内核持有 `Arc<Self>`。
pub struct ApprovalBridge {
    tx: mpsc::UnboundedSender<PendingApproval>,
    pending: Mutex<HashMap<u64, oneshot::Sender<ApprovalChoice>>>,
    /// 本会话已批准的工具（`Session` 选择累积到这里）。
    allow: RwLock<BTreeSet<String>>,
    mode: RwLock<ApprovalMode>,
    next_id: AtomicU64,
    timeout: Duration,
}

impl ApprovalBridge {
    /// 创建桥与接收端。`timeout` 是单张卡的等待上限。
    pub fn new(timeout: Duration) -> (Arc<Self>, mpsc::UnboundedReceiver<PendingApproval>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let bridge = Arc::new(Self {
            tx,
            pending: Mutex::new(HashMap::new()),
            allow: RwLock::new(BTreeSet::new()),
            mode: RwLock::new(ApprovalMode::Ask),
            next_id: AtomicU64::new(1),
            timeout,
        });
        (bridge, rx)
    }

    pub fn mode(&self) -> ApprovalMode {
        *self.mode.read().unwrap()
    }

    pub fn set_mode(&self, m: ApprovalMode) {
        *self.mode.write().unwrap() = m;
        // 从 Auto/Deny 切回 Ask 时清空会话白名单：用户改主意了，
        // 不该被上一轮"本会话都允许"继续按着放行。
        if m == ApprovalMode::Ask {
            self.allow.write().unwrap().clear();
        }
    }

    /// 清空会话白名单（UI「重置审批」按钮）。
    pub fn clear_session_allow(&self) {
        self.allow.write().unwrap().clear();
    }

    /// 本会话已放行的工具（UI 展示用）。
    pub fn session_allowed(&self) -> Vec<String> {
        self.allow.read().unwrap().iter().cloned().collect()
    }

    /// UI 回执。返回 `false` = 没有这个 id（超时后已移除，或重复点击）。
    pub fn resolve(&self, id: u64, choice: ApprovalChoice) -> bool {
        let tx = self.pending.lock().unwrap().remove(&id);
        match tx {
            Some(tx) => {
                // 接收端可能已经因为超时走了；发送失败不算错误，语义上就是"来晚了"。
                let _ = tx.send(choice);
                true
            }
            None => false,
        }
    }

    /// 当前等待中的审批数（UI 心跳可用）。
    pub fn waiting(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
}

#[async_trait]
impl Approval for ApprovalBridge {
    async fn decide(&self, req: &ApprovalRequest) -> ApprovalOutcome {
        // 模式先于一切：Deny 模式下一个问题都不问，Auto 模式下一个人都不打扰。
        match self.mode() {
            ApprovalMode::Auto => return ApprovalOutcome::Approve,
            ApprovalMode::Deny => {
                return ApprovalOutcome::Deny(format!(
                    "{}（{}）需要审批，但当前为「全部拒绝」模式",
                    req.tool,
                    risk_name(req.risk)
                ))
            }
            ApprovalMode::Ask => {}
        }

        // 会话白名单：命中就不打扰用户。
        if self.allow.read().unwrap().contains(&req.tool) {
            return ApprovalOutcome::Approve;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);

        let card = PendingApproval {
            id,
            tool: req.tool.clone(),
            args: req.args.to_string(),
            risk: risk_name(req.risk).to_string(),
            reason: req.reason.clone(),
        };
        // 发送失败 = UI 接收端已 drop（窗口关闭）。直接拒，不等超时。
        if self.tx.send(card).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return ApprovalOutcome::Deny(format!(
                "{} 需要审批，但审批界面不可用（窗口已关闭）",
                req.tool
            ));
        }

        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(ApprovalChoice::Once)) => ApprovalOutcome::Approve,
            Ok(Ok(ApprovalChoice::Session)) => {
                self.allow.write().unwrap().insert(req.tool.clone());
                ApprovalOutcome::Approve
            }
            Ok(Ok(ApprovalChoice::Deny)) => {
                ApprovalOutcome::Deny(format!("用户在审批卡片上拒绝了 {}", req.tool))
            }
            // 接收端被 drop（UI 异常）：按拒绝处理。
            Ok(Err(_)) => ApprovalOutcome::Deny(format!(
                "{} 的审批回执通道已关闭，按拒绝处理",
                req.tool
            )),
            Err(_) => {
                // 超时：把等待项摘掉，避免 UI 之后点击一个已经不存在的 id。
                self.pending.lock().unwrap().remove(&id);
                ApprovalOutcome::Deny(format!(
                    "{} 等待审批超过 {:.1} 秒，按拒绝处理（fail-closed）",
                    req.tool,
                    self.timeout.as_secs_f64()
                ))
            }
        }
    }
}

/// 便捷构造：全拒模式的桥（无人值守）。
pub fn deny_all_mode(bridge: &ApprovalBridge) {
    bridge.set_mode(ApprovalMode::Deny);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wpa_api::RiskTier;

    fn req(tool: &str, risk: RiskTier) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.into(),
            args: json!({"x": 1}),
            risk,
            reason: None,
        }
    }

    fn bridge(timeout_ms: u64) -> (Arc<ApprovalBridge>, mpsc::UnboundedReceiver<PendingApproval>) {
        ApprovalBridge::new(Duration::from_millis(timeout_ms))
    }

    #[tokio::test]
    async fn auto_mode_approves_without_a_card() {
        let (b, mut rx) = bridge(50);
        b.set_mode(ApprovalMode::Auto);
        assert_eq!(
            b.decide(&req("bash", RiskTier::High)).await,
            ApprovalOutcome::Approve
        );
        assert!(rx.try_recv().is_err(), "Auto 模式不该推卡片");
    }

    #[tokio::test]
    async fn deny_mode_rejects_without_a_card() {
        let (b, mut rx) = bridge(50);
        b.set_mode(ApprovalMode::Deny);
        assert!(matches!(
            b.decide(&req("bash", RiskTier::High)).await,
            ApprovalOutcome::Deny(_)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn once_approves_only_that_call() {
        let (b, mut rx) = bridge(2_000);
        let b2 = b.clone();
        let waiter = tokio::spawn(async move { b2.decide(&req("bash", RiskTier::High)).await });

        let card = rx.recv().await.expect("应收到卡片");
        assert_eq!(card.tool, "bash");
        assert_eq!(card.risk, "high");
        assert!(b.resolve(card.id, ApprovalChoice::Once));

        assert_eq!(waiter.await.unwrap(), ApprovalOutcome::Approve);
        assert!(b.session_allowed().is_empty(), "Once 不进白名单");
    }

    #[tokio::test]
    async fn session_choice_stops_further_cards() {
        let (b, mut rx) = bridge(2_000);
        let b2 = b.clone();
        let waiter = tokio::spawn(async move { b2.decide(&req("bash", RiskTier::High)).await });
        let card = rx.recv().await.unwrap();
        assert!(b.resolve(card.id, ApprovalChoice::Session));
        assert_eq!(waiter.await.unwrap(), ApprovalOutcome::Approve);

        // 第二次：不再发卡片，直接放行。
        assert_eq!(
            b.decide(&req("bash", RiskTier::High)).await,
            ApprovalOutcome::Approve
        );
        assert!(rx.try_recv().is_err(), "会话白名单内不该再打扰");
        assert_eq!(b.session_allowed(), vec!["bash".to_string()]);
    }

    /// 超时是这条链路唯一不能省的保护：UI 崩了不能让回合永远挂着。
    #[tokio::test]
    async fn timeout_denies_and_clears_the_pending_entry() {
        let (b, mut rx) = bridge(60);
        let b2 = b.clone();
        let waiter = tokio::spawn(async move { b2.decide(&req("bash", RiskTier::Critical)).await });
        let card = rx.recv().await.unwrap();

        let out = waiter.await.unwrap();
        assert!(
            matches!(&out, ApprovalOutcome::Deny(w) if w.contains("fail-closed")),
            "{out:?}"
        );
        assert_eq!(b.waiting(), 0, "超时后必须摘掉等待项");
        assert!(!b.resolve(card.id, ApprovalChoice::Once), "过期的 id 不能再命中");
    }

    #[tokio::test]
    async fn dropping_the_ui_receiver_denies_instead_of_hanging() {
        let (b, rx) = bridge(10_000);
        drop(rx);
        let out = b.decide(&req("bash", RiskTier::High)).await;
        assert!(matches!(&out, ApprovalOutcome::Deny(w) if w.contains("不可用")), "{out:?}");
    }

    #[tokio::test]
    async fn switching_back_to_ask_clears_session_allowlist() {
        let (b, _rx) = bridge(50);
        b.allow.write().unwrap().insert("bash".into());
        b.set_mode(ApprovalMode::Auto);
        b.set_mode(ApprovalMode::Ask);
        assert!(b.session_allowed().is_empty(), "回到 Ask 应清空白名单");
    }
}
