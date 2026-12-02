//! LLM 设置：多 profile 管理 + 国内主流 API 预设。
//!
//! 统一的档案表由 `wpa-engine` 的配置层持有，本模块只提供数据结构与内置预设；
//! 旧的"LLM 设置工具"（`llm.profiles` / `llm.test`）已随 dll 插件树移除（R19）。

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::types::{user_message, ProviderConfig, ToolSchema};

/// 单个 LLM 配置档案。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LlmProfile {
    pub name: String,
    /// 驱动名。缺省 `openai`（OpenAI 兼容），保证旧配置/手写配置不带该字段也能解析。
    #[serde(default = "default_driver")]
    pub driver: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 工作模式：agent（携带 tools 执行工具任务）/ chat（纯对话）。默认 agent。
    #[serde(default = "default_mode")]
    pub mode: String,
    /// 上下文窗口（tokens）。缺省 = 32k（保守值），用于上下文预算分配。
    #[serde(default)]
    pub context_window: Option<u32>,
    /// 是否支持 function calling。缺省 = true；显式 false 时**不下发工具面**。
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// 是否支持视觉输入。缺省 = false。
    #[serde(default)]
    pub supports_vision: Option<bool>,
    /// 计价（可选，元/1k tokens），用于用量估算展示。
    #[serde(default)]
    pub cost_per_1k_in: Option<f32>,
    #[serde(default)]
    pub cost_per_1k_out: Option<f32>,
    /// OpenAI 兼容端推理强度（low/medium/high）。None=不下发。
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

fn default_true() -> bool { true }
fn default_mode() -> String { "agent".into() }
fn default_driver() -> String { "openai".into() }

impl LlmProfile {
    /// 上下文窗口（缺省 32k）。
    pub fn context_window_or_default(&self) -> u32 {
        self.context_window.unwrap_or(32_000)
    }

    /// 是否支持工具调用（缺省支持）。
    pub fn supports_tools(&self) -> bool {
        self.supports_tools.unwrap_or(true)
    }

    /// 是否支持视觉（缺省不支持）。
    pub fn supports_vision(&self) -> bool {
        self.supports_vision.unwrap_or(false)
    }

    /// 该档案下是否应下发工具面：模式为 agent **且** 支持 function calling。
    pub fn tools_enabled(&self) -> bool {
        self.mode != "chat" && self.supports_tools()
    }

    pub fn to_provider_config(&self) -> ProviderConfig {
        ProviderConfig {
            driver: self.driver.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            mode: self.mode.clone(),
            max_retries: 3,
            reasoning_effort: self.reasoning_effort.clone(),
        }
    }

    /// 脱敏展示（api_key 仅留前 4 后 4）。
    pub fn redacted(&self) -> Value {
        let key = self.api_key.as_ref().map(|k| {
            if k.len() <= 8 { "****".to_string() }
            else { format!("{}****{}", &k[..4], &k[k.len()-4..]) }
        });
        json!({
            "name": self.name, "driver": self.driver, "base_url": self.base_url,
            "model": self.model, "api_key": key, "temperature": self.temperature,
            "max_tokens": self.max_tokens, "enabled": self.enabled, "mode": self.mode,
            "context_window": self.context_window_or_default(),
            "supports_tools": self.supports_tools(),
            "supports_vision": self.supports_vision(),
            "cost_per_1k_in": self.cost_per_1k_in,
            "cost_per_1k_out": self.cost_per_1k_out,
        })
    }
}

/// 主流 API 预设（端点 + 典型上下文窗口 + 正确的协议驱动）。
///
/// `driver` 按**协议**填，不按厂商填：只有 Anthropic 与 Google 两家不是 OpenAI 兼容，
/// 其余（含国产大厂与本地推理）全部走 `openai` 驱动。
pub fn builtin_profiles() -> Vec<LlmProfile> {
    let p = |name: &str, driver: &str, url: &str, model: &str, ctx: u32| LlmProfile {
        name: name.into(), driver: driver.into(), base_url: url.into(),
        model: model.into(), api_key: None, temperature: Some(0.2), max_tokens: Some(4096), enabled: true,
        mode: "agent".into(),
        context_window: Some(ctx),
        supports_tools: Some(true),
        supports_vision: Some(false),
        cost_per_1k_in: None,
        cost_per_1k_out: None,
        reasoning_effort: None,
    };
    vec![
        // —— 三家原生协议 ——
        p("openai", "openai", "https://api.openai.com/v1", "gpt-4.1-mini", 128_000),
        p("anthropic", "anthropic", "https://api.anthropic.com", "claude-sonnet-4-5", 200_000),
        p(
            "gemini",
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            "gemini-2.5-pro",
            1_000_000,
        ),
        // —— 国内主流（OpenAI 兼容）——
        p("deepseek", "openai", "https://api.deepseek.com/v1", "deepseek-chat", 65_536),
        p("qwen", "openai", "https://dashscope.aliyuncs.com/compatible-mode/v1", "qwen-plus", 131_072),
        p("doubao", "openai", "https://ark.cn-beijing.volces.com/api/v3", "doubao-pro-32k", 32_768),
        p("zhipu", "openai", "https://open.bigmodel.cn/api/paas/v4", "glm-4-plus", 131_072),
        p("kimi", "openai", "https://api.moonshot.cn/v1", "moonshot-v1-32k", 32_768),
        p("minimax", "openai", "https://api.minimaxi.com/v1", "MiniMax-Text-01", 1_000_000),
        p("wenxin", "openai", "https://qianfan.baidubce.com/v2", "ernie-4.0-8k", 8_192),
        p("hunyuan", "openai", "https://api.hunyuan.cloud.tencent.com/v1", "hunyuan-turbo", 32_768),
        // —— 聚合与本地 ——
        p("openrouter", "openai", "https://openrouter.ai/api/v1", "openai/gpt-4.1-mini", 128_000),
        p("siliconflow", "openai", "https://api.siliconflow.cn/v1", "Qwen/Qwen2.5-72B-Instruct", 32_768),
        p("ollama", "openai", "http://127.0.0.1:11434/v1", "qwen2.5:7b-instruct", 32_768),
        p("vllm", "openai", "http://127.0.0.1:8000/v1", "local-model", 32_768),
        p("lmstudio", "openai", "http://127.0.0.1:1234/v1", "local-model", 32_768),
    ]
}

/// Profile 注册表（内存；TOML 持久化由 app 配置层负责）。
#[derive(Debug, Default)]
pub struct ProfileRegistry {
    profiles: RwLock<HashMap<String, LlmProfile>>,
    active: RwLock<String>,
}

impl ProfileRegistry {
    pub fn new() -> Self { Self::default() }

    /// 载入内置预设（不覆盖已有）。
    pub fn ensure_builtin(&self) {
        let mut map = self.profiles.write().expect("profile lock poisoned");
        for p in builtin_profiles() {
            map.entry(p.name.clone()).or_insert(p);
        }
        if self.active.read().expect("lock").is_empty() {
            *self.active.write().expect("lock") = "deepseek".into();
        }
    }

    pub fn upsert(&self, p: LlmProfile) {
        self.profiles.write().expect("lock").insert(p.name.clone(), p);
    }

    pub fn remove(&self, name: &str) -> bool {
        self.profiles.write().expect("lock").remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<LlmProfile> {
        self.profiles.read().expect("lock").get(name).cloned()
    }

    pub fn active(&self) -> Option<LlmProfile> {
        let name = self.active.read().expect("lock").clone();
        self.get(&name)
    }

    pub fn set_active(&self, name: &str) -> bool {
        if self.get(name).is_some() {
            *self.active.write().expect("lock") = name.to_string();
            true
        } else { false }
    }

    pub fn all(&self) -> Vec<LlmProfile> {
        let mut v: Vec<_> = self.profiles.read().expect("lock").values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// 批量合并（从配置载入）。
    pub fn merge(&self, profiles: Vec<LlmProfile>, active: Option<&str>) {
        for p in profiles { self.upsert(p); }
        if let Some(a) = active { self.set_active(a); }
    }

    /// 联通性测试（问题1/2）：带一个最小 tool 探测 agent 能力，
    /// 不再只测纯 chat——否则"测试通过但工具调用报 function.name 错"。
    /// chat 模式的 profile 由 provider 内部忽略 tools，只验证连通性。
    pub async fn test(&self, name: &str) -> Result<Value, String> {
        let profile = self.get(name).ok_or_else(|| format!("未找到 profile `{name}`"))?;
        let provider = crate::types::build_provider(profile.to_provider_config())
            .map_err(|e| e.to_string())?;
        let probe = ToolSchema {
            name: "probe.ping".into(),
            description: "连通性探测用工具，正常无需调用".into(),
            parameters: json!({"type": "object", "properties": {}}),
        };
        let started = Instant::now();
        let result = provider.complete(
            &[user_message("请只回复 OK 两个字母")],
            &[probe],
        ).await;
        let latency_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(c) => Ok(json!({
                "profile": name,
                "ok": true,
                "latency_ms": latency_ms,
                "model": profile.model,
                "reply": c.content.unwrap_or_default().chars().take(80).collect::<String>(),
                "usage": c.usage,
            })),
            Err(e) => Ok(json!({
                "profile": name,
                "ok": false,
                "latency_ms": latency_ms,
                "model": profile.model,
                "error": format!("{e}"),
            })),
        }
    }
}
