//! 基座配置（`config.toml`）。
//!
//! 设计原则（G-1/G-2）：
//! - 全部字段可缺省，缺省即合法（不带配置文件也能跑）；
//! - **不含任何业务字段**：领域策略/规则/知识都在树（`trees/`）里；
//! - 只留**真有代码读**的段：每个字段都能指出它在哪一行生效。R19 删掉了
//!   `[engine]` / `[plugins]` / `[context]` / `[memory]` / `[net]` 五段——
//!   旧链路删除后它们已无消费者，留着只是在骗用户"我调了这个参数"；
//! - 界面是主入口，`config.toml` 是高级双通道（UI 保存前跑同一套 [`AppConfig::validate`]）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

fn default_llm_mode() -> String {
    "agent".into()
}
fn default_max_tool_rounds() -> usize {
    8
}
fn default_theme() -> String {
    "light".into()
}
fn default_font_size() -> u32 {
    13
}
fn default_window_w() -> f32 {
    1180.0
}
fn default_window_h() -> f32 {
    780.0
}

/// 顶层配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AppConfig {
    pub llm: LlmSection,
    pub scope: ScopeSection,
    pub run: RunSection,
    pub sandbox: SandboxSection,
    /// 外观与窗口（UI 主入口，无需手写配置）。
    pub app: AppSection,
    /// 智能体循环（轮数 / 计划 / 反思 / 子代理 / 并发池）。
    pub agent: AgentSection,
    /// 领域（默认领域目录与激活项）。
    pub domain: DomainSection,
    /// 日志与数据落点。
    pub logging: LoggingSection,
    /// WASM 组件（`components/` 目录）：能力、出站白名单与 kv 落点。
    pub components: ComponentsSection,
}

// R19 起不再有"选哪个引擎"这回事：旧链路（插件树 + ChatSession）整体删除，
// 只剩 `wpa-core::Agent` 一条。`[engine].backend` 保留过一段时间只为兼容老配置，
// 但它已经没有任何分支作用——留着等于给用户一个假旋钮，配着 `legacy` 却跑新内核。
// 因此整段删除；老 config.toml 里残留的 `[engine]` 段会被 serde 忽略（不报错）。
//
// 同理删掉的还有 `[plugins]`（DLL 插件树已删，五个字段无人读）、`[context]`
// （五段预算随旧内核 `context.rs` 一起没了，新内核只有 `context_budget` 一个字符
// 上限）、`[memory]`（注入策略已迁进组件与提示词装配）、`[net]`（工具层 HTTP
// 全随旧工具删除）。这些段留在随包配置里，会让"我调了这个参数"变成一句空话。

/// WASM 组件运行时配置。
///
/// 默认姿态是**能跑但没有对外能力**：目录照扫、组件照装，但 `http_hosts` /
/// `http_hosts` / `net_hosts` 白名单全空 ⇒ 组件拿不到任何出站能力。
/// 这与 `NoServices` 时代的行为一致，区别只是现在"要开就能开"，
/// 而不用改代码。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ComponentsSection {
    /// 组件目录；空 = 自动探测（exe 同级 `components/`，开发态向上找项目根）。
    pub dir: Option<String>,
    /// 是否装载组件。关掉可快速判断"问题是不是某个组件引起的"。
    pub enabled: bool,
    /// 组件 kv 落盘目录；空 = `<数据目录>/components`。每个组件一个 `<id>.json`。
    pub kv_dir: Option<String>,
    /// 组件可见的文件根。空 = 跟随会话工作区根（两者都空 ⇒ 组件文件能力全拒）。
    pub fs_roots: Vec<String>,
    /// 允许组件出站的主机（`api.example.com` / `*.example.com`；空 = 全拒）。
    pub http_hosts: Vec<String>,
    /// 允许的出站方法（空 = 全拒；默认只读）。
    pub http_methods: Vec<String>,
    /// 网络原语（tcp / udp / dns）可连的主机；空 = 全拒。
    ///
    /// 与 `http_hosts` 分开：允许 `https://api.example.com` 的接口调用，
    /// 不等于允许对同一主机扫端口。两张白名单是两个授权面。
    pub net_hosts: Vec<String>,
    /// 网络原语可连的端口：`"443"` 或区间 `"1-1024"`；空 = 全拒。
    pub net_ports: Vec<String>,
    /// 是否允许网络原语连私网/回环地址（默认否；字面量地址还要在白名单里）。
    pub net_allow_private: bool,
    /// 允许的自定义 DNS 解析器（`8.8.8.8` / `1.1.1.1`）；空 = 只能走系统解析。
    pub dns_resolvers: Vec<String>,
    /// 监听器可绑定的地址；空 = 只允许回环（`127.0.0.1` / `::1`）。
    pub listen_bind: Vec<String>,
}

impl Default for ComponentsSection {
    fn default() -> Self {
        Self {
            dir: None,
            enabled: true,
            kv_dir: None,
            fs_roots: Vec::new(),
            http_hosts: Vec::new(),
            // 只读方法：即便用户开了主机白名单，也不会默认具备写能力。
            http_methods: vec!["GET".into(), "HEAD".into()],
            // 网络原语默认全关：开一个端口扫描面，必须由配置者显式写白名单。
            net_hosts: Vec::new(),
            net_ports: Vec::new(),
            net_allow_private: false,
            dns_resolvers: Vec::new(),
            listen_bind: Vec::new(),
        }
    }
}

/// 智能体循环参数（原 `[llm].max_tool_rounds` 升级为独立分区，旧字段继续生效）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentSection {
    /// tool-calling 最大轮数（1..=64）。0 表示"沿用 `[llm].max_tool_rounds`"。
    pub max_tool_rounds: usize,
    /// 计划模式：`auto`（模型自己决定何时建计划）/ `always`（先出计划并过评审门）/ `off`（不装计划层）。
    pub plan_mode: String,
    /// 反思层开关：一轮结束后对失败/偏差做复盘并沉淀经验。
    pub reflect: bool,
    /// 触发反思的最小连续失败数。
    pub reflect_min_failures: usize,
    /// 子代理开关（`subagent.spawn`）。
    pub subagent_enabled: bool,
    /// 子代理工具轮数上限（2..=8）。
    pub subagent_max_rounds: usize,
    /// 并行工具池大小（同一轮多个并发安全工具时的并发度）。
    pub parallel_pool: usize,
    /// 重复调用守卫：同一工具+参数在短窗口内重复时升级为需审批。
    pub dup_guard: bool,
}

impl Default for AgentSection {
    fn default() -> Self {
        Self {
            max_tool_rounds: 0,
            plan_mode: "auto".into(),
            reflect: true,
            reflect_min_failures: 2,
            subagent_enabled: true,
            subagent_max_rounds: 6,
            parallel_pool: 8,
            dup_guard: true,
        }
    }
}

impl AgentSection {
    /// 实际生效的轮数上限（`[agent]` 优先，0 回落到 `[llm]`）。
    pub fn effective_rounds(&self, llm_rounds: usize) -> usize {
        if self.max_tool_rounds == 0 {
            llm_rounds.clamp(1, 64)
        } else {
            self.max_tool_rounds.clamp(1, 64)
        }
    }

    /// 计划层行为（唯一的消费入口）。
    ///
    /// 为什么用枚举而不是在装配处 `if plan_enabled`：字符串配置项一旦被多处各自
    /// `==` 比较，就会漂移成"某处认 `always`、某处只认布尔"。这里一处解析，
    /// 装配与会话都拿同一份判定。
    pub fn plan_behavior(&self) -> PlanMode {
        match self.plan_mode.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" => PlanMode::Off,
            "always" | "force" | "on" => PlanMode::Always,
            // auto 是缺省：写错的值不静默变成"关"，而是回落为最常用的 auto
            _ => PlanMode::Auto,
        }
    }
}

/// 计划层行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMode {
    /// 不装计划层：不注册 `plan.*`，不注入计划视图。
    Off,
    /// 模型自主：装 `plan.*`，由模型判断要不要建计划。
    Auto,
    /// 强制：装 `plan.*` + 评审门 `plan.exit`，并在提示里要求"先出计划再动手"。
    Always,
}

impl PlanMode {
    pub fn label(self) -> &'static str {
        match self {
            PlanMode::Off => "关闭",
            PlanMode::Auto => "自动",
            PlanMode::Always => "强制",
        }
    }
}

/// 领域（描述包）配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct DomainSection {
    /// 领域根目录；空 = exe 同级 `domains/`（开发态向上找项目根）。
    pub dir: Option<String>,
    /// 激活的领域 id（缺省 `default`）。
    pub active: String,
    /// 切换领域时是否保留当前会话（false = 切换即开新会话）。
    pub keep_session: bool,
}

impl Default for DomainSection {
    fn default() -> Self {
        Self { dir: None, active: "default".into(), keep_session: false }
    }
}

/// 日志与数据落点。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LoggingSection {
    /// `error` / `warn` / `info` / `debug` / `trace`。
    pub level: String,
    /// 保留天数（按天滚动）。
    pub keep_days: u32,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self { level: "info".into(), keep_days: 7 }
    }
}

/// LLM 网关配置。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LlmSection {
    pub driver: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// `agent`（携带工具，默认）/ `chat`（纯对话，不携带工具）。
    #[serde(default = "default_llm_mode")]
    pub mode: String,
    #[serde(default = "default_max_tool_rounds")]
    pub max_tool_rounds: usize,
    /// 多档案：`[[llm.profiles]]`。
    #[serde(default)]
    pub profiles: Vec<base_llm::LlmProfile>,
    /// 当前激活档案名。
    #[serde(default)]
    pub active: Option<String>,
    /// fallback 链：主档不可用（未配置/初始化失败/调用失败）时按序遍历的档案名。
    #[serde(default)]
    pub fallback: Vec<String>,
}

impl Default for LlmSection {
    fn default() -> Self {
        Self {
            driver: String::new(),
            base_url: String::new(),
            model: String::new(),
            api_key: None,
            temperature: None,
            max_tokens: None,
            mode: default_llm_mode(),
            max_tool_rounds: default_max_tool_rounds(),
            profiles: vec![],
            active: None,
            fallback: vec![],
        }
    }
}

impl LlmSection {
    pub fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    /// 选中生效配置：激活档案 > 顶层字段。
    pub fn effective(&self) -> base_llm::ProviderConfig {
        if let Some(active) = &self.active {
            if let Some(p) = self.profiles.iter().find(|p| &p.name == active && p.enabled) {
                return p.to_provider_config();
            }
        }
        base_llm::ProviderConfig {
            driver: if self.driver.is_empty() { "openai-compatible".into() } else { self.driver.clone() },
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            mode: self.mode.clone(),
            max_retries: 3,
            reasoning_effort: None,
        }
    }

    /// 当前生效档案（无档案名时 None）。
    pub fn active_profile(&self) -> Option<&base_llm::LlmProfile> {
        self.active
            .as_ref()
            .and_then(|a| self.profiles.iter().find(|p| &p.name == a && p.enabled))
    }

    /// 解析可用模型链：`preferred`（空间绑定）→ 激活档案 → fallback 链 → 其余已启用档案。
    ///
    /// 只返回「填了 base_url + model」的档案；顶层字段视为一条匿名档案排在最后兜底。
    /// 首个即主档，其余在调用失败时按序降级（见 `engine::llm::FallbackProvider`）。
    pub fn resolve_chain(&self, preferred: Option<&str>) -> Vec<base_llm::LlmProfile> {
        let mut out: Vec<base_llm::LlmProfile> = Vec::new();
        let push = |p: &base_llm::LlmProfile, out: &mut Vec<base_llm::LlmProfile>| {
            if p.base_url.trim().is_empty() || p.model.trim().is_empty() {
                return;
            }
            if out.iter().any(|x| x.name == p.name) {
                return;
            }
            out.push(p.clone());
        };

        if let Some(name) = preferred {
            if let Some(p) = self.profiles.iter().find(|p| p.name == name && p.enabled) {
                push(p, &mut out);
            }
        }
        if let Some(p) = self.active_profile() {
            push(p, &mut out);
        }
        for name in &self.fallback {
            if let Some(p) = self.profiles.iter().find(|p| &p.name == name && p.enabled) {
                push(p, &mut out);
            }
        }
        for p in &self.profiles {
            if p.enabled {
                push(p, &mut out);
            }
        }
        // 顶层字段兜底（没有匹配到任何档案时）
        if out.is_empty() && self.is_configured() {
            let cfg = self.effective();
            out.push(base_llm::LlmProfile {
                name: "default".into(),
                driver: cfg.driver,
                base_url: cfg.base_url,
                model: cfg.model,
                api_key: cfg.api_key,
                temperature: cfg.temperature,
                max_tokens: cfg.max_tokens,
                enabled: true,
                mode: cfg.mode,
                context_window: None,
                supports_tools: None,
                supports_vision: None,
                cost_per_1k_in: None,
                cost_per_1k_out: None,
                reasoning_effort: None,
            });
        }
        out
    }
}

/// 授权范围（红线）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ScopeSection {
    /// 允许操作的目标；空表示未声明（fail-closed：工具调用会被拒）。
    pub authorized: Vec<String>,
    /// 拒绝清单（「除这些之外」），优先级高于 authorized。
    pub denylist: Vec<String>,
}

/// 运行参数。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RunSection {
    /// 非交互自动批准（自动化场景；默认 false = 逐次询问）。
    pub auto_approve: bool,
    /// 数据目录（会话库/结果落盘）；缺省 = exe 同级 data/。
    pub data_dir: Option<String>,
    /// 审批超时秒数（超时视为拒绝，fail-closed）。
    pub approval_timeout_secs: Option<u64>,
}

/// 沙箱配置。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SandboxSection {
    /// true = os.exec / sandbox.python 经受限令牌执行（fail-closed）。
    pub restricted_token: bool,
}

/// 外观与窗口（UI 设置页写入，无需手编）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AppSection {
    /// `light` / `dark`
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_font_size")]
    pub font_size: u32,
    #[serde(default = "default_window_w")]
    pub window_w: f32,
    #[serde(default = "default_window_h")]
    pub window_h: f32,
    /// 关闭窗口时是否记住窗口尺寸（M2 恒为 true，字段留给后续）
    pub remember_window: bool,
}

impl Default for AppSection {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            font_size: default_font_size(),
            window_w: default_window_w(),
            window_h: default_window_h(),
            remember_window: true,
        }
    }
}

/// 配置域（G-3）：一次写盘归属于哪个域，决定谁来热更新、是否需要重启。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSection {
    /// 外观（字号、窗口尺寸等需要重建界面的项）。
    App,
    /// 主题（`Theme.is_dark` 是运行期属性，改完立刻重算调色板 ⇒ 热更新）。
    Theme,
    /// 模型档案与降级链。
    Llm,
    /// 智能体循环（轮数 / 计划 / 反思 / 子代理 / 并发池）。
    Agent,
    /// 运行期（数据目录、审批策略）。
    Run,
    /// 授权范围与拒绝清单。
    Scope,
    /// 沙箱与隔离。
    Sandbox,
    /// WASM 组件（目录 / 能力白名单 / kv 落点）。
    Components,
    /// 日志与数据落点。
    Logging,
    /// 领域（描述包）选择。
    Domain,
}

impl ConfigSection {
    /// 全部配置域（「保存配置」按钮用：全量校验 + 全量写盘）。
    pub const ALL: [ConfigSection; 10] = [
        ConfigSection::App,
        ConfigSection::Theme,
        ConfigSection::Llm,
        ConfigSection::Agent,
        ConfigSection::Run,
        ConfigSection::Scope,
        ConfigSection::Sandbox,
        ConfigSection::Components,
        ConfigSection::Logging,
        ConfigSection::Domain,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ConfigSection::App => "app",
            ConfigSection::Theme => "theme",
            ConfigSection::Llm => "llm",
            ConfigSection::Agent => "agent",
            ConfigSection::Run => "run",
            ConfigSection::Scope => "scope",
            ConfigSection::Sandbox => "sandbox",
            ConfigSection::Components => "components",
            ConfigSection::Logging => "logging",
            ConfigSection::Domain => "domain",
        }
    }

    /// 能否在不重启进程的前提下生效。
    ///
    /// - 主题：`ui/kit/tokens.slint` 的 `is_dark` 是 in-out 属性，改完 palette 立即重算；
    /// - 模型/循环/授权：下一次构建会话就能读到；
    /// - 领域：切换领域要换工具面 + 换 prompt，属于装配层的事，只能重新装配（桌面端点「重新装配」）；
    /// - 字号落在各处硬编码的 px 上，数据目录/沙箱/组件/日志在装配阶段固化，都要重启。
    pub fn is_hot(self) -> bool {
        matches!(
            self,
            ConfigSection::Theme
                | ConfigSection::Llm
                | ConfigSection::Agent
                | ConfigSection::Scope
        )
    }
}

/// 一次配置写盘的结果 —— 订阅方据此决定热更新还是提示重启。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeSet {
    pub sections: Vec<ConfigSection>,
}

impl ChangeSet {
    pub fn new(sections: &[ConfigSection]) -> Self {
        let mut d: Vec<ConfigSection> = Vec::new();
        for x in sections {
            if !d.contains(x) {
                d.push(*x);
            }
        }
        Self { sections: d }
    }

    /// 全部域都能热更新。
    pub fn hot(&self) -> bool {
        self.sections.iter().all(|d| d.is_hot())
    }

    /// 需要重启才能生效的域。
    pub fn restart_sections(&self) -> Vec<ConfigSection> {
        self.sections.iter().copied().filter(|d| !d.is_hot()).collect()
    }

    /// 给用户看的一句话（写清楚"生效时机"，避免"保存了但没反应"的困惑）。
    pub fn describe(&self) -> String {
        if self.sections.is_empty() {
            return "配置未变化".into();
        }
        let names: Vec<&str> = self.sections.iter().map(|d| d.as_str()).collect();
        let list = names.join(" / ");
        let restart: Vec<&str> = self
            .restart_sections()
            .iter()
            .map(|d| d.as_str())
            .collect();
        if restart.is_empty() {
            format!("已保存 [{list}]，下一轮会话生效")
        } else {
            format!("已保存 [{list}]；其中 [{}] 需重启生效", restart.join(" / "))
        }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("读取配置失败 {}: {e}", path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("解析 config.toml 失败：{e}"))
    }

    /// 保存（原子写：先写 .tmp 再 rename），保存前跑 [`Self::validate`] 全量校验。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let errs = self.validate();
        if !errs.is_empty() {
            return Err(format!("配置校验失败：\n  {}", errs.join("\n  ")));
        }
        self.write_atomic(path)
    }

    /// 原子写本体（不带校验）：先写 .tmp 再 rename，避免半截文件。
    fn write_atomic(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(|e| format!("序列化配置失败：{e}"))?;
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
            }
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("写入临时配置失败：{e}"))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换配置文件失败：{e}"))?;
        Ok(())
    }

    /// 带回执的保存：按本次涉及的域校验 → 原子写 → 返回 [`ChangeSet`]（G-3 配置变更事件）。
    ///
    /// 只校验 `domains` 覆盖的域：局部编辑不该被文件里别处的存量错误卡住
    /// （那正是"改任意输入框都保存失败"的根因）。调用方把 `domains` 声明清楚，
    /// 订阅方（UI/引擎）据此各自动自己的热更新。
    pub fn commit(&self, path: &Path, domains: &[ConfigSection]) -> Result<ChangeSet, String> {
        let errs: Vec<String> = self
            .validate()
            .into_iter()
            .filter(|e| {
                let sec = e
                    .strip_prefix('[')
                    .and_then(|s| s.split_once(']'))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                domains.iter().any(|d| {
                    sec == d.as_str() || sec.starts_with(&format!("{}.", d.as_str()))
                })
            })
            .collect();
        if !errs.is_empty() {
            return Err(format!("配置校验失败：\n  {}", errs.join("\n  ")));
        }
        self.write_atomic(path)?;
        Ok(ChangeSet::new(domains))
    }

    /// 配置校验（字段级错误；UI 保存前与手工编辑后共用）。
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !matches!(self.llm.mode.as_str(), "agent" | "chat") {
            errs.push(format!("[llm].mode 只能是 agent 或 chat（当前 {:?}）", self.llm.mode));
        }
        if self.llm.max_tool_rounds == 0 || self.llm.max_tool_rounds > 64 {
            errs.push(format!("[llm].max_tool_rounds 需在 1..=64（当前 {}）", self.llm.max_tool_rounds));
        }
        if !matches!(self.app.theme.as_str(), "light" | "dark") {
            errs.push(format!("[app].theme 只能是 light 或 dark（当前 {:?}）", self.app.theme));
        }
        if !(10..=24).contains(&self.app.font_size) {
            errs.push(format!("[app].font_size 需在 10..=24（当前 {}）", self.app.font_size));
        }
        if self.app.window_w < 900.0 || self.app.window_h < 600.0 {
            errs.push(format!(
                "[app] 窗口尺寸不得小于 900x600（当前 {}x{}）",
                self.app.window_w, self.app.window_h
            ));
        }
        // 重名档案
        let mut seen: Vec<&str> = Vec::new();
        for p in &self.llm.profiles {
            if p.name.trim().is_empty() {
                errs.push("[llm.profiles] 存在空 name".into());
            } else if seen.contains(&p.name.as_str()) {
                errs.push(format!("[llm.profiles] 档案重名：{}", p.name));
            } else {
                seen.push(&p.name);
            }
            if p.base_url.trim().is_empty() || p.model.trim().is_empty() {
                errs.push(format!("[llm.profiles] 档案 {} 缺少 base_url 或 model", p.name));
            }
            if let Some(cw) = p.context_window {
                if cw < 1024 {
                    errs.push(format!("[llm.profiles] 档案 {} 的 context_window 过小（{cw}）", p.name));
                }
            }
        }
        // fallback 引用必须存在
        for name in &self.llm.fallback {
            if !self.llm.profiles.iter().any(|p| &p.name == name) {
                errs.push(format!("[llm].fallback 引用了不存在的档案：{name}"));
            }
        }
        if let Some(active) = &self.llm.active {
            if !self.llm.profiles.iter().any(|p| &p.name == active) {
                errs.push(format!("[llm].active 引用了不存在的档案：{active}"));
            }
        }
        // 智能体循环
        if self.agent.max_tool_rounds > 64 {
            errs.push(format!(
                "[agent].max_tool_rounds 不得超过 64（当前 {}）",
                self.agent.max_tool_rounds
            ));
        }
        if !matches!(self.agent.plan_mode.as_str(), "auto" | "always" | "off") {
            errs.push(format!(
                "[agent].plan_mode 只能是 auto / always / off（当前 {:?}）",
                self.agent.plan_mode
            ));
        }
        if !(2..=8).contains(&self.agent.subagent_max_rounds) {
            errs.push(format!(
                "[agent].subagent_max_rounds 需在 2..=8（当前 {}）",
                self.agent.subagent_max_rounds
            ));
        }
        if !(1..=32).contains(&self.agent.parallel_pool) {
            errs.push(format!(
                "[agent].parallel_pool 需在 1..=32（当前 {}）",
                self.agent.parallel_pool
            ));
        }
        if !(1..=10).contains(&self.agent.reflect_min_failures) {
            errs.push(format!(
                "[agent].reflect_min_failures 需在 1..=10（当前 {}）",
                self.agent.reflect_min_failures
            ));
        }
        // 日志
        if !matches!(
            self.logging.level.as_str(),
            "error" | "warn" | "info" | "debug" | "trace"
        ) {
            errs.push(format!(
                "[logging].level 只能是 error/warn/info/debug/trace（当前 {:?}）",
                self.logging.level
            ));
        }
        if !(1..=365).contains(&self.logging.keep_days) {
            errs.push(format!(
                "[logging].keep_days 需在 1..=365（当前 {}）",
                self.logging.keep_days
            ));
        }
        // 领域
        if self.domain.active.trim().is_empty() {
            errs.push("[domain].active 不能为空（缺省 default）".into());
        }
        // WASM 组件：三个白名单都是"写错就等于没开"的项，必须在保存时就报错，
        // 否则用户看到的是"配置了但组件还是被拒"，却不知道少写了一个字符。
        for host in &self.components.http_hosts {
            let h = host.trim();
            if h.is_empty() {
                errs.push("[components].http_hosts 存在空条目".into());
            } else if h.contains("://") || h.contains('/') {
                errs.push(format!(
                    "[components].http_hosts 只写主机名，不要带协议或路径：{h}"
                ));
            }
        }
        for m in &self.components.http_methods {
            let up = m.trim().to_ascii_uppercase();
            if !matches!(up.as_str(), "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE") {
                errs.push(format!(
                    "[components].http_methods 不支持 {m}（可用 GET/HEAD/POST/PUT/PATCH/DELETE）"
                ));
            }
        }
        for h in &self.components.net_hosts {
            let h = h.trim();
            if h.is_empty() {
                continue;
            }
            if h.contains("://") || h.contains('/') || h.contains(':') {
                errs.push(format!(
                    "[components].net_hosts 只写主机名（不带协议、路径、端口）：{h}"
                ));
            }
        }
        for p in &self.components.net_ports {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            if crate::host_net::parse_port_spec(p).is_none() {
                errs.push(format!(
                    "[components].net_ports 里 `{p}` 不是端口或区间（例：443 / 8000-8100）"
                ));
            }
        }
        for r in &self.components.fs_roots {
            // 与装载期同口径：相对路径按 exe 同级解析，不按 cwd。
            // 两边口径不一致的症状是"保存时报不存在、运行却能用"（或反过来）。
            let raw = PathBuf::from(r.trim());
            let path = if raw.is_absolute() {
                raw
            } else {
                crate::config::app_root().join(raw)
            };
            // 只拦"存在但类型不对"（写成了一个文件/快捷方式）——那是真写错了。
            // **不存在不拦**：`data/knowledge` 这类根目录由组件首次运行时创建，
            // 首次启动前一定不存在。以前在这里判 `!is_dir()`，导致随包发布的示例
            // 配置一打开就报一堆错，用户只能去改一个"将来会存在"的路径。
            if path.exists() && !path.is_dir() {
                errs.push(format!(
                    "[components].fs_roots 不是目录：{}（配置值 {r}）",
                    path.display()
                ));
            }
        }
        // 拒绝清单：写错的条目会让 ScopeGuard fail-closed 拒绝**一切**带目标操作
        // （见 kern-core::ScopeGuard::check_target 的第一道判定），落盘等于把用户锁死：
        // 之后无论怎么加授权范围、怎么在界面上点审批，工具调用都过不去。
        // 所以这类值必须在保存前拦下。授权条目写错只是少授权，由装配期提示即可，不阻塞保存。
        for raw in &self.scope.denylist {
            let t = raw.trim();
            if t.is_empty() {
                continue; // 输入框里的空行很常见，装配期会跳过，不算写错
            }
            if !matches!(kern_core::ScopeRule::parse(t), Ok(r) if r.is_effective()) {
                errs.push(format!(
                    "[scope.denylist] 条目 `{t}` 无法生效：拒绝清单写错会拒绝一切带目标操作，\
                     请填 IP（10.0.0.5）、网段（10.0.0.0/24）或域名（example.com），或删掉这一条"
                ));
            }
        }
        errs
    }

    /// 只校验单个字段：复用 [`Self::validate`] 的逐字段规则，再按 key 过滤无关错误。
    ///
    /// SetField 场景里用户一次只改一项；若整表还有别的存量错误（例如手编配置写歪了
    /// 档案引用），不该因此卡住这一次修改。返回空 Vec = 该字段通过。
    ///
    /// 匹配口径：校验错误统一以 `[section]` 或 `[section.field]` 开头，取 key 的前两段
    /// 比对；段级聚合错误（`[app] 窗口尺寸`）单独映射到相关字段。
    pub fn validate_field(&self, key: &str) -> Vec<String> {
        let key = key.trim();
        let mut parts = key.split('.');
        let section = parts.next().unwrap_or("");
        let field = parts.next().unwrap_or("");
        if section.is_empty() {
            return Vec::new();
        }
        let token = if field.is_empty() {
            String::new()
        } else {
            format!(".{field}")
        };
        self.validate()
            .into_iter()
            .filter(|e| {
                let err_section = e
                    .strip_prefix('[')
                    .and_then(|s| s.split_once(']'))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                let section_ok = err_section == section
                    || (!field.is_empty() && err_section == format!("{section}.{field}"));
                if !section_ok {
                    return false;
                }
                if token.is_empty() || e.contains(&token) {
                    return true;
                }
                match (section, field) {
                    ("app", "window_w" | "window_h") => e.contains("窗口尺寸"),
                    _ => false,
                }
            })
            .collect()
    }

    /// 授权范围优先级：CLI `--target` > 空间授权范围 > 配置文件。
    pub fn merged_scope(&self, cli_targets: &[String]) -> Vec<String> {
        if cli_targets.is_empty() {
            self.scope.authorized.clone()
        } else {
            cli_targets.to_vec()
        }
    }

    pub fn data_root(&self) -> PathBuf {
        match &self.run.data_dir {
            Some(d) if !d.trim().is_empty() => PathBuf::from(d),
            _ => app_root().join("data"),
        }
    }

    /// 空间注册表根目录（exe 同级 `workspaces/`）。
    pub fn workspaces_root(&self) -> PathBuf {
        app_root().join("workspaces")
    }

    /// 树包根目录（exe 同级 `trees/`）。
    pub fn trees_root(&self) -> PathBuf {
        app_root().join("trees")
    }

    /// 按内置预设新增并激活一个模型档案。
    ///
    /// 语义刻意保守：同名档案已存在时**只切换，不覆盖**——用户填过的密钥和改过的
    /// 模型名比"重置成预设"重要得多。要重置请先在「模型」页删掉该档案。
    pub fn add_llm_preset(&mut self, preset: &str) -> Result<(), String> {
        let p = base_llm::builtin_profiles()
            .into_iter()
            .find(|x| x.name == preset)
            .ok_or_else(|| format!("未知模型预设：{preset}"))?;
        let name = p.name.clone();
        if !self.llm.profiles.iter().any(|x| x.name == name) {
            self.llm.profiles.push(p);
        }
        self.llm.active = Some(name);
        Ok(())
    }

    /// 领域根目录。
    ///
    /// 顺序：配置项 → exe 同级 `domains/` → 向上 1~3 级找 `domains/`（开发态
    /// exe 在 `target/<profile>/`，项目根才是真位置）。
    pub fn domains_root(&self) -> PathBuf {
        if let Some(d) = &self.domain.dir {
            if !d.trim().is_empty() {
                return PathBuf::from(d);
            }
        }
        let root = app_root();
        let direct = root.join("domains");
        if direct.is_dir() {
            return direct;
        }
        for up in [2usize, 1, 3] {
            let mut p = root.clone();
            for _ in 0..up {
                match p.parent() {
                    Some(parent) => p = parent.to_path_buf(),
                    None => break,
                }
            }
            let cand = p.join("domains");
            if cand.is_dir() {
                return cand;
            }
        }
        direct
    }

    /// 当前激活领域的目录。
    pub fn active_domain_dir(&self) -> PathBuf {
        self.domains_root().join(&self.domain.active)
    }

    /// 日志目录（缺省 `<data>/logs`）。
    pub fn logs_dir(&self) -> PathBuf {
        self.data_root().join("logs")
    }

    /// WASM 组件目录。
    ///
    /// 顺序：配置项 → exe 同级 `components/` → 向上 1~3 级（开发态 exe 在
    /// `target/<profile>/`）。
    pub fn components_root(&self) -> PathBuf {
        if let Some(d) = &self.components.dir {
            if !d.trim().is_empty() {
                return PathBuf::from(d);
            }
        }
        let root = app_root();
        let direct = root.join("components");
        if direct.is_dir() {
            return direct;
        }
        for up in [2usize, 1, 3] {
            let mut p = root.clone();
            for _ in 0..up {
                match p.parent() {
                    Some(parent) => p = parent.to_path_buf(),
                    None => break,
                }
            }
            let cand = p.join("components");
            if cand.is_dir() {
                return cand;
            }
        }
        direct
    }

    /// 组件 kv 落盘目录（缺省 `<data>/components`）。
    pub fn components_kv_dir(&self) -> PathBuf {
        match &self.components.kv_dir {
            Some(d) if !d.trim().is_empty() => PathBuf::from(d),
            _ => self.data_root().join("components"),
        }
    }

}

/// exe 同级目录（数据/配置默认落点，便于整体搬移）。
pub fn app_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `windpencilagent-tui init` 输出的示例配置。
///
/// 每一项都在「配置 → 内置能力」的卡片里有对应控件；本文件是高级双通道入口，
/// 保存时 UI 会跑同一套 [`AppConfig::validate`]。
pub const SAMPLE_CONFIG: &str = r#"# windpencilagent 基座配置（TOML）
# 界面是主入口；本文件是高级双通道入口，保存时 UI 会跑同一套校验。
# 基座不含任何业务配置：领域策略/规则/知识都在 domains/ 里。

[app]
theme = "light"          # light / dark
font_size = 13           # 10-24
window_w = 1180
window_h = 780
remember_window = true

[llm]
driver = "openai"        # openai / anthropic / gemini
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5:7b-instruct"
# api_key = "sk-..."
mode = "agent"           # agent（携带工具）/ chat（纯对话）
# max_tool_rounds = 8    # 已迁移到 [agent]，此字段保留兼容
# fallback = ["ollama"]  # 主档不可用时按序降级（引用下面的档案名）

# 模型档案（界面「配置 → 模型」可增删改；此处为示例）
# [[llm.profiles]]
# name = "deepseek"
# driver = "openai"
# base_url = "https://api.deepseek.com/v1"
# model = "deepseek-chat"
# api_key = "sk-..."
# context_window = 65536
# supports_tools = true
# supports_vision = false

[agent]
max_tool_rounds = 0      # 0 = 沿用 [llm].max_tool_rounds
plan_mode = "auto"       # auto / always / off
reflect = true
reflect_min_failures = 2
subagent_enabled = true
subagent_max_rounds = 6
parallel_pool = 8
dup_guard = true

[domain]
active = "default"
keep_session = false

[scope]
# 红线：只允许操作列出的目标（空 = 未声明，工具调用会被拒）
authorized = []
denylist = []

[run]
auto_approve = false
# data_dir = "data"
# approval_timeout_secs = 300

[sandbox]
# true = os.exec / sandbox.python 经 Windows 受限令牌执行
restricted_token = false

[logging]
level = "info"
keep_days = 7

[components]
# WASM 组件（外挂能力）：目录里的 .wasm 装进来后，它注册的工具直接出现在模型面前。
enabled = true
# dir = "components"       # 空 = exe 同级 components/（开发态向上找项目根）
# kv_dir = "data/components"  # 空 = <数据目录>/components
fs_roots = []              # 额外的组件文件根（相对路径按 exe 同级解析）。
                           # <数据目录>/{memory,knowledge,skills} 三个组件数据区
                           # 已由装配层**无条件**授权并自动建出，不必写在这里。
http_hosts = []            # 出站主机；空 = 全拒（只写主机名，如 api.example.com）
http_methods = ["GET", "HEAD"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sample() {
        let cfg: AppConfig = toml::from_str(SAMPLE_CONFIG).unwrap();
        assert!(cfg.scope.authorized.is_empty());
        assert_eq!(cfg.llm.mode, "agent");
        assert!(!cfg.run.auto_approve);
        assert_eq!(cfg.app.theme, "light");
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
    }

    #[test]
    fn validate_rejects_broken_denylist_entry() {
        // 拒绝清单写错会让 ScopeGuard fail-closed 拒绝一切带目标操作，
        // 这种值一旦落盘用户就再也调不动工具，必须在保存闸门处拦下。
        let mut cfg: AppConfig = toml::from_str(SAMPLE_CONFIG).unwrap();
        cfg.scope.denylist = vec!["·".into()];
        let errs = cfg.validate();
        assert!(
            errs.iter().any(|e| e.starts_with("[scope.denylist]")),
            "{errs:?}"
        );

        // 合法条目放行：IP / 网段 / 域名 / 空行
        cfg.scope.denylist = vec![
            "10.0.0.5".into(),
            "10.0.0.0/24".into(),
            "example.com".into(),
            "  ".into(),
        ];
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
    }

    #[test]
    fn broken_denylist_blocks_only_scope_section() {
        // 分区校验：坏条目只卡 scope 域，不牵连别的页面（否则用户改字体也存不下去）
        let mut cfg: AppConfig = toml::from_str(SAMPLE_CONFIG).unwrap();
        cfg.scope.denylist = vec!["·".into()];
        let scope_errs: Vec<String> = cfg
            .validate()
            .into_iter()
            .filter(|e| e.starts_with("[scope"))
            .collect();
        assert!(!scope_errs.is_empty(), "scope 域应被拦");
        assert!(
            !cfg.validate().iter().any(|e| e.starts_with("[app]")),
            "app 域不应受影响：{:?}",
            cfg.validate()
        );
    }

    #[test]
    fn empty_defaults_are_valid() {
        let cfg = AppConfig::default();
        assert!(!cfg.llm.is_configured());
        assert_eq!(cfg.llm.max_tool_rounds, 8);
        assert_eq!(cfg.app.font_size, 13);
        assert!(cfg.validate().is_empty());
    }

    #[test]
    fn cli_target_overrides_config() {
        let cfg: AppConfig = toml::from_str("[scope]\nauthorized=[\"127.0.0.1\"]\n").unwrap();
        assert_eq!(cfg.merged_scope(&[]), vec!["127.0.0.1".to_string()]);
        assert_eq!(cfg.merged_scope(&["10.0.0.1".into()]), vec!["10.0.0.1".to_string()]);
    }

    #[test]
    fn active_profile_wins() {
        let raw = r#"
[llm]
base_url = "http://a/v1"
model = "m1"
active = "b"

[[llm.profiles]]
name = "a"
driver = "openai-compatible"
base_url = "http://a/v1"
model = "m1"

[[llm.profiles]]
name = "b"
driver = "openai-compatible"
base_url = "http://b/v1"
model = "m2"
"#;
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        let eff = cfg.llm.effective();
        assert_eq!(eff.base_url, "http://b/v1");
        assert_eq!(eff.model, "m2");
    }

    #[test]
    fn resolve_chain_prefers_space_then_active_then_fallback() {
        let raw = r#"
[llm]
active = "a"
fallback = ["c"]

[[llm.profiles]]
name = "a"
base_url = "http://a/v1"
model = "ma"

[[llm.profiles]]
name = "b"
base_url = "http://b/v1"
model = "mb"

[[llm.profiles]]
name = "c"
base_url = "http://c/v1"
model = "mc"
"#;
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        let chain = cfg.llm.resolve_chain(Some("b"));
        let names: Vec<&str> = chain.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["b", "a", "c"]);
        // 未激活、无 fallback 时取已启用档案顺序
        let chain = cfg.llm.resolve_chain(None);
        assert_eq!(chain[0].name, "a");
    }

    #[test]
    fn capability_fields_are_backward_compatible() {
        // 旧配置（无能力字段）仍可解析，缺省 abilities 走保守默认
        let p: base_llm::LlmProfile = toml::from_str(
            r#"name="old"
base_url="http://x/v1"
model="m""#,
        )
        .unwrap();
        assert!(p.context_window.is_none());
        assert!(p.supports_tools());
        assert_eq!(p.context_window_or_default(), 32_000);
    }

    #[test]
    fn validate_rejects_bad_values() {
        let mut cfg = AppConfig::default();
        cfg.llm.mode = "weird".into();
        cfg.app.font_size = 40;
        cfg.app.window_w = 100.0;
        let errs = cfg.validate();
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("mode")));
        assert!(errs.iter().any(|e| e.contains("font_size")));
        assert!(errs.iter().any(|e| e.contains("窗口尺寸")));
    }

    #[test]
    fn validate_checks_profile_refs() {
        let raw = r#"
[llm]
active = "nope"
fallback = ["ghost"]

[[llm.profiles]]
name = "a"
base_url = "http://a/v1"
model = "ma"
"#;
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        let errs = cfg.validate();
        assert!(errs.iter().any(|e| e.contains("active")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("fallback")), "{errs:?}");
    }

    #[test]
    fn validate_field_only_reports_the_edited_field() {
        let mut cfg = AppConfig::default();
        assert!(cfg.validate_field("llm.mode").is_empty());
        assert!(cfg.validate_field("sandbox.restricted_token").is_empty());
        assert!(cfg.validate_field("components.http_hosts").is_empty());

        // 两个字段同时非法：整表报两条，单字段各只报自己的一条
        cfg.llm.mode = "weird".into();
        cfg.app.font_size = 40;
        assert_eq!(cfg.validate().len(), 2, "{:?}", cfg.validate());
        let mode_errs = cfg.validate_field("llm.mode");
        assert_eq!(mode_errs.len(), 1, "{mode_errs:?}");
        assert!(mode_errs[0].contains("mode"));
        let font_errs = cfg.validate_field("app.font_size");
        assert_eq!(font_errs.len(), 1, "{font_errs:?}");
        assert!(font_errs[0].contains("font_size"));
        // 同一段内的别的字段、以及无校验规则的新路径字段都不被牵连
        assert!(cfg.validate_field("app.theme").is_empty());
        assert!(cfg.validate_field("sandbox.restricted_token").is_empty());

        cfg.llm.mode = "agent".into();
        assert!(cfg.validate_field("llm.mode").is_empty());
        assert_eq!(cfg.validate_field("app.font_size").len(), 1);
    }

    #[test]
    fn validate_field_maps_section_level_aggregate_errors() {
        let mut cfg = AppConfig::default();
        cfg.app.window_w = 100.0;
        assert_eq!(cfg.validate_field("app.window_w").len(), 1);
        assert_eq!(cfg.validate_field("app.window_h").len(), 1);
        assert!(cfg.validate_field("app.theme").is_empty());

        let mut cfg = AppConfig::default();
        cfg.scope.denylist = vec!["  ".into()]; // 空行不算写错
        assert!(cfg.validate_field("scope.authorized").is_empty());
        cfg.scope.denylist = vec!["不是个地址!!!".into()];
        let errs = cfg.validate_field("scope.denylist");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("无法生效"));
    }

    #[test]
    fn save_roundtrip() {
        let dir = std::env::temp_dir().join(format!("windpencilagent_cfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.llm.base_url = "http://127.0.0.1:1/v1".into();
        cfg.llm.model = "m".into();
        cfg.app.theme = "dark".into();
        cfg.save(&path).unwrap();
        let back = AppConfig::load(&path).unwrap();
        assert_eq!(back.app.theme, "dark");
        assert_eq!(back.llm.model, "m");
        assert!(!dir.join("config.toml.tmp").exists(), "临时文件应已 rename");
    }

    #[test]
    fn commit_reports_change_domains() {
        let dir = std::env::temp_dir().join(format!("windpencilagent_cfg_cs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let cfg = AppConfig::default();

        // 模型域是热更新：不提示重启
        let cs = cfg.commit(&path, &[ConfigSection::Llm]).unwrap();
        assert!(cs.hot());
        assert!(cs.describe().contains("下一轮"));
        assert!(!cs.describe().contains("重启"));

        // 外观域必须提示重启
        let cs = cfg.commit(&path, &[ConfigSection::App, ConfigSection::Llm]).unwrap();
        assert!(!cs.hot());
        assert_eq!(cs.restart_sections(), vec![ConfigSection::App]);
        assert!(cs.describe().contains("重启"));

        // 重复域去重（用仍是热更新的 Llm 域，避免与"热/冷"判定混在一起断言）
        let cs = cfg.commit(&path, &[ConfigSection::Llm, ConfigSection::Llm]).unwrap();
        assert_eq!(cs.sections, vec![ConfigSection::Llm]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scope_domain_roundtrips_through_commit() {
        // 设置页保存授权范围走的就是这条路径：改内存 → commit([Scope]) → 重新加载
        let dir = std::env::temp_dir().join(format!("windpencilagent_cfg_scope_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.scope.authorized = vec!["127.0.0.1".into(), "10.0.0.0/24".into()];
        let cs = cfg.commit(&path, &[ConfigSection::Scope]).unwrap();
        assert!(cs.hot(), "授权范围下次会话即生效，不该提示重启");
        let back = AppConfig::load(&path).unwrap();
        assert_eq!(back.scope.authorized, vec!["127.0.0.1", "10.0.0.0/24"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_rejects_invalid_config_before_writing() {
        let dir = std::env::temp_dir().join(format!("windpencilagent_cfg_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut cfg = AppConfig::default();
        cfg.app.font_size = 99; // 非法
        assert!(cfg.commit(&path, &[ConfigSection::App]).is_err());
        assert!(!path.exists(), "校验失败不得落盘");
    }
}
