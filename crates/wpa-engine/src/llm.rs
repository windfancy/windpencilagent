//! 模型链装配（B-8）：主档 + fallback，失败按序降级。
//!
//! - 单档时直接用原生 provider（保住流式能力）；
//! - 多档时用 [`FallbackProvider`] 包装：`complete` 失败即换下一档，
//!   并在事件流里留痕（`tracing::warn`）。
//!
//! 能力字段（`supports_tools` / `context_window`）在装配期决定两件事：
//! 是否下发工具面、上下文预算基数。

use std::sync::Arc;

use async_trait::async_trait;

use base_llm::{
    ChatMessage, Completion, LlmError, LlmProfile, LlmProvider,
    ToolSchema,
};

use crate::config::AppConfig;

/// 多档降级 provider：按顺序尝试，任一成功即返回。
pub struct FallbackProvider {
    chain: Vec<Arc<dyn LlmProvider>>,
}

impl FallbackProvider {
    /// 从档案链构建；任何一档初始化失败都跳过（不阻断其余档）。
    ///
    /// 返回 `(provider, warnings)`：全部失败时 provider 为 None。
    pub fn build(profiles: &[LlmProfile]) -> (Option<Arc<dyn LlmProvider>>, Vec<String>) {
        let mut chain: Vec<Arc<dyn LlmProvider>> = Vec::new();
        let mut warnings = Vec::new();
        for p in profiles {
            match base_llm::build_provider(p.to_provider_config()) {
                Ok(prov) => chain.push(Arc::from(prov)),
                Err(e) => warnings.push(format!("模型档案 {} 初始化失败（已跳过）：{e}", p.name)),
            }
        }
        match chain.len() {
            0 => (None, warnings),
            1 => {
                let only = chain.pop().expect("len==1");
                (Some(only), warnings)
            }
            _ => (
                Some(Arc::new(FallbackProvider { chain }) as Arc<dyn LlmProvider>),
                warnings,
            ),
        }
    }

    /// 链上模型名（审计/展示用）。
    pub fn model_names(&self) -> Vec<String> {
        self.chain.iter().map(|p| p.model().to_string()).collect()
    }
}

#[async_trait]
impl LlmProvider for FallbackProvider {
    fn provider_name(&self) -> &str {
        self.chain.first().map(|p| p.provider_name()).unwrap_or("fallback")
    }

    fn model(&self) -> &str {
        self.chain.first().map(|p| p.model()).unwrap_or("")
    }

    fn is_agent_mode(&self) -> bool {
        self.chain.first().map(|p| p.is_agent_mode()).unwrap_or(false)
    }

    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        let mut last: Option<LlmError> = None;
        for (i, p) in self.chain.iter().enumerate() {
            match p.complete(messages, tools).await {
                Ok(c) => {
                    if i > 0 {
                        tracing::warn!(model = %p.model(), "主档不可用，已降级到第 {} 档", i + 1);
                    }
                    return Ok(c);
                }
                Err(e) => {
                    tracing::warn!(model = %p.model(), error = %e, "模型档位调用失败，尝试下一档");
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| LlmError::Config("模型链为空".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prof(name: &str, url: &str, model: &str) -> LlmProfile {
        LlmProfile {
            name: name.into(),
            driver: "openai-compatible".into(),
            base_url: url.into(),
            model: model.into(),
            api_key: None,
            temperature: None,
            max_tokens: None,
            enabled: true,
            mode: "agent".into(),
            context_window: None,
            supports_tools: None,
            supports_vision: None,
            cost_per_1k_in: None,
            cost_per_1k_out: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn single_profile_keeps_native_provider() {
        let (p, w) = FallbackProvider::build(&[prof("a", "http://127.0.0.1:1/v1", "m1")]);
        assert!(w.is_empty());
        let p = p.expect("应构造成功");
        assert_eq!(p.model(), "m1");
        assert_eq!(p.provider_name(), "openai-compatible");
    }

    #[test]
    fn multi_profile_wraps_into_chain() {
        let (p, w) = FallbackProvider::build(&[
            prof("a", "http://127.0.0.1:1/v1", "m1"),
            prof("b", "http://127.0.0.1:2/v1", "m2"),
        ]);
        assert!(w.is_empty());
        let p = p.expect("应构造成功");
        assert_eq!(p.model(), "m1", "对外报告主档");
        assert!(p.is_agent_mode());
    }

    #[test]
    fn invalid_profiles_are_skipped() {
        let (p, w) = FallbackProvider::build(&[prof("bad", "", "m0"), prof("ok", "http://x/v1", "m1")]);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("bad"));
        assert_eq!(p.expect("仍有一档可用").model(), "m1");
    }

    #[test]
    fn empty_chain_yields_none() {
        let (p, _) = FallbackProvider::build(&[]);
        assert!(p.is_none());
    }
}

// ---------------------------------------------------------------------------
// 模型档案连通性探测
// ---------------------------------------------------------------------------

/// 真测一次档案连通性（界面上「测试」按钮的语义）。
///
/// 为什么不"等下一轮对话自然验证"：那一轮可能是三分钟后、也可能带着一串工具调用，
/// 用户点了「测试」却得不到任何即时反馈，等于按钮没接线。
///
/// 判定口径（按 HTTP 状态，不解析响应体——不同厂商格式不同，解析只会制造误报）：
/// - 2xx：连通；
/// - 401/403：服务可达但凭证被拒（最需要用户知道的一类失败）；
/// - 404/405：服务可达，只是该厂商没有 `/models` 端点（Anthropic 就是这样）；
/// - 其余：按状态码如实报。
///
/// 密钥只放进请求头，不进日志、不进错误文案。
pub async fn probe_model(cfg: &AppConfig, name: &str) -> Result<String, String> {
    let p = cfg
        .llm
        .profiles
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("档案 {name} 不存在"))?;
    let base = p.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(format!("档案 {name} 没有填 base_url"));
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err(format!("档案 {name} 的 base_url 必须以 http(s):// 开头：{base}"));
    }
    let url = format!("{base}/models");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| format!("HTTP 客户端创建失败：{e}"))?;
    let mut req = client.get(&url);
    if let Some(k) = p.api_key.as_ref().filter(|k| !k.trim().is_empty()) {
        req = req.bearer_auth(k.trim());
    }
    match req.send().await {
        Ok(r) => {
            let code = r.status().as_u16();
            match code {
                200..=299 => Ok(format!("{name} 连通（{base}，HTTP {code}）")),
                401 | 403 => Err(format!("{name} 服务可达但凭证被拒（HTTP {code}）")),
                404 | 405 => Ok(format!(
                    "{name} 服务可达（该厂商没有 /models 端点，HTTP {code}）"
                )),
                _ => Err(format!("{name} 返回 HTTP {code}")),
            }
        }
        Err(e) => Err(format!("{name} 连不上：{e}")),
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    fn profile(name: &str, base: &str) -> LlmProfile {
        LlmProfile {
            name: name.into(),
            driver: "openai".into(),
            base_url: base.into(),
            model: "m".into(),
            api_key: Some("sk-test".into()),
            temperature: None,
            max_tokens: None,
            enabled: true,
            mode: "agent".into(),
            context_window: Some(32_000),
            supports_tools: Some(true),
            supports_vision: Some(false),
            cost_per_1k_in: None,
            cost_per_1k_out: None,
            reasoning_effort: None,
        }
    }

    #[tokio::test]
    async fn unknown_profile_is_an_error() {
        let cfg = AppConfig::default();
        let err = probe_model(&cfg, "nope").await.unwrap_err();
        assert!(err.contains("不存在"), "{err}");
    }

    #[tokio::test]
    async fn empty_base_url_is_an_error() {
        let mut cfg = AppConfig::default();
        cfg.llm.profiles.push(profile("p", "  "));
        let err = probe_model(&cfg, "p").await.unwrap_err();
        assert!(err.contains("base_url"), "{err}");
    }

    #[tokio::test]
    async fn non_http_scheme_is_refused() {
        let mut cfg = AppConfig::default();
        cfg.llm.profiles.push(profile("p", "ftp://example.com"));
        let err = probe_model(&cfg, "p").await.unwrap_err();
        assert!(err.contains("http"), "{err}");
    }
}
