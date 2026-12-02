//! 工作空间（workspace-core）：多空间隔离的任务环境，属基座能力，无业务语义。
//!
//! `workspace-manager` 组件 + 8 个 `ws.*` 工具：create/list/switch/remove/info/record/
//! memory.append/memory.read。每个空间 = exe 同级 `workspaces/<name>/` 独立目录（data/
//! 供记忆与统计）+ 权限集（read/write/network/exec）+ 授权范围 + LLM profile 引用 +
//! 启用技能 / 树包 / 工具白名单。空间定义持久化于 `workspaces/workspaces.toml`；
//! 会话 token 用量落 `workspaces/<name>/data/stats.json`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use thiserror::Error;


pub mod memory;

/// 空间初始化时写入工作区根的 AGENTS.md 模板（已存在则不覆盖）。
const AGENTS_TEMPLATE: &str = r#"# 工作区约定

本目录是当前空间的工作区根：文件的读写、命令的执行都以这里为基准。

- 脚本写 `scripts/`
- 报告与交付产物写 `output/`
- 数据文件写 `data/`
- 本文件每轮都会被读取并作为「工作区指令」注入，修改后下一轮即生效

## 项目说明

（在这里补充项目背景、目录约定、验收标准与禁止事项）
"#;

#[derive(Debug, Error)]
pub enum WsError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("序列化错误: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("非法参数: {0}")]
    Invalid(String),
}

/// 操作权限集：四类能力开关。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspacePerms {
    /// 允许读取文件 / 检索
    pub read: bool,
    /// 允许写入文件 / 落盘
    pub write: bool,
    /// 允许网络访问（扫描 / HTTP / DNS）
    pub network: bool,
    /// 允许执行命令 / 脚本
    pub exec: bool,
}

impl Default for WorkspacePerms {
    fn default() -> Self {
        // 缺省全开；由创建者按需收紧
        Self { read: true, write: true, network: true, exec: true }
    }
}

/// 工作空间定义（v2：dsh Profile 装配语义）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workspace {
    pub name: String,
    #[serde(default)]
    pub perms: WorkspacePerms,
    /// 关联 LLM profile 名（空 = 用全局 active）
    #[serde(default)]
    pub llm_profile: String,
    /// 启用技能名列表（空 = 用全局技能设置）
    #[serde(default)]
    pub skills: Vec<String>,
    /// 空间工作目录（dsh profile 目录语义：shell 初始 cwd / 文件工具默认落点；空 = 继承全局）
    #[serde(default)]
    pub cwd: String,
    /// 启用工具/组件 id 清单（Profile bundle 装配语义：非空时 executor 白名单过滤；空 = 全部注册）。
    /// 允许两种写法：**组 id**（展开为组内全部工具）与**工具名**（精确匹配）。
    #[serde(default)]
    pub plugins: Vec<String>,
    /// 该空间启用哪些树包 id（空 = 全部已启用树包）。构成"树包 → 空间 → 工具白名单"三级生效面。
    #[serde(default)]
    pub trees: Vec<String>,
    /// 简述
    #[serde(default)]
    pub note: String,
    /// 权限模式：false = 默认全局（继承全局授权范围），true = 允许完全访问
    /// （解除全部限制：授权范围、拒绝清单、知识约束红线一律跳过）。
    #[serde(default)]
    pub unrestricted: bool,
    /// 沙箱开关：None = 跟随全局 `[sandbox] restricted_token`，
    /// Some(true) = 启用受限令牌沙箱，Some(false) = 关闭。
    /// UI 只暴露「启用 / 关闭」两项，None 在打开编辑面板时按全局当前值归一显示。
    #[serde(default)]
    pub sandbox_enabled: Option<bool>,
    /// 高风险工具开关：None = 跟随领域 `[params] allow_high_risk`，
    /// Some(true) = 本空间显式允许 High/Critical 工具（含子代理），
    /// Some(false) = 本空间显式禁止（即使领域允许）。
    #[serde(default)]
    pub allow_high_risk: Option<bool>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_active: u64,
}

impl Workspace {
    /// 高风险工具是否放行：空间显式设置优先，否则跟随领域默认。
    pub fn high_risk_allowed(&self, domain_default: bool) -> bool {
        self.allow_high_risk.unwrap_or(domain_default)
    }

    /// 高风险开关的展示态：`domain`（跟随领域）/ `on` / `off`。
    pub fn high_risk_label(&self) -> &'static str {
        match self.allow_high_risk {
            Some(true) => "on",
            Some(false) => "off",
            None => "domain",
        }
    }

    /// 工具面白名单展开（B-3）：`plugins` 里的条目既可以是**组 id** 也可以是**工具名**。
    ///
    /// - `plugins` 为空 → 返回 `all_tools`（不设白名单）。
    /// - `group_tools` = 当前已挂载的「组 id → 组内工具名」，用于把组 id 展开成具体工具。
    /// - 无法识别（既不是已挂载组、也不是已知工具）的条目原样保留，由装配层给出警告
    ///   （不静默丢配置，也不擅自放行）。
    pub fn effective_tools(
        &self,
        group_tools: &BTreeMap<String, Vec<String>>,
        all_tools: &[String],
    ) -> Vec<String> {
        if self.plugins.is_empty() {
            return all_tools.to_vec();
        }
        let mut out: Vec<String> = Vec::new();
        for item in &self.plugins {
            let mut hit = false;
            if let Some(list) = group_tools.get(item) {
                for t in list {
                    if !out.contains(t) {
                        out.push(t.clone());
                    }
                }
                hit = true;
            }
            if !hit && all_tools.iter().any(|t| t == item) && !out.contains(item) {
                out.push(item.clone());
            }
            if !hit && !all_tools.iter().any(|t| t == item) {
                // 未识别条目：保留以便上层告警（装配层据此提示"空间引用了不存在的组/工具"）
                out.push(item.clone());
            }
        }
        out
    }

    /// 该空间是否启用某个树包（`trees` 为空 = 全部启用）。
    pub fn uses_tree(&self, tree_id: &str) -> bool {
        self.trees.is_empty() || self.trees.iter().any(|t| t == tree_id)
    }

    /// 生效授权目标：默认全局 = 直接继承全局清单；完全访问 = 通配一切（`*`）。
    ///
    /// 注意：这里**不能**用"清空清单"表达完全访问——`ScopeGuard` 对空授权是
    /// fail-closed（拒绝一切），只有显式 `Any` 规则才表示"不限制目标"。
    pub fn effective_scope(&self, global: &[String]) -> Vec<String> {
        if self.unrestricted {
            vec!["*".to_string()]
        } else {
            global.to_vec()
        }
    }

    /// 生效红线：默认全局 = 继承全局拒绝清单；完全访问 = 清空（不设任何红线）。
    pub fn effective_deny(&self, global: &[String]) -> Vec<String> {
        if self.unrestricted {
            Vec::new()
        } else {
            global.to_vec()
        }
    }

    /// 是否自动跳过审批：完全访问模式下无需逐次确认。
    pub fn auto_approve(&self) -> bool {
        self.unrestricted
    }

    /// 生效沙箱开关：空间未显式设置时跟随全局。
    pub fn effective_sandbox(&self, global: bool) -> bool {
        self.sandbox_enabled.unwrap_or(global)
    }

    /// 权限展示值（给 UI 下拉用）：`"unrestricted"` / `"global"`。
    pub fn permission_label(&self) -> &'static str {
        if self.unrestricted { "unrestricted" } else { "global" }
    }

    /// 沙箱展示值（给 UI 下拉用）：`"on"` / `"off"`（未设置时按全局归一）。
    pub fn sandbox_label(&self, global: bool) -> &'static str {
        if self.effective_sandbox(global) { "on" } else { "off" }
    }
}

/// 会话用量统计（token 速度 / 上下文使用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageStats {
    pub sessions: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub elapsed_ms: u64,
}

impl UsageStats {
    /// 综合补全速度 tok/s。
    pub fn tok_per_sec(&self) -> f64 {
        if self.elapsed_ms == 0 { 0.0 } else {
            self.completion_tokens as f64 / (self.elapsed_ms as f64 / 1000.0)
        }
    }
}

/// 空间集合的持久化形态。
#[derive(Debug, Default, Serialize, Deserialize)]
struct WorkspaceStore {
    active: String,
    workspaces: BTreeMap<String, Workspace>,
}

/// 工作空间注册表：TOML 持久化 + 活跃空间运行时视图。
pub struct WorkspaceRegistry {
    root: PathBuf,
    inner: RwLock<WorkspaceStore>,
}

impl WorkspaceRegistry {
    /// 打开（或初始化）注册表。root = exe 同级 `workspaces/`。
    pub fn open(root: impl AsRef<Path>) -> Result<Self, WsError> {
        let root = root.as_ref().to_path_buf();
        let file = root.join("workspaces.toml");
        let store: WorkspaceStore = if file.is_file() {
            let text = std::fs::read_to_string(&file)?;
            toml::from_str(&text)?
        } else {
            WorkspaceStore::default()
        };
        let reg = Self { root, inner: RwLock::new(store) };
        // 活跃空间目录自愈：确保存在
        if let Ok(active) = reg.active_name() {
            let _ = std::fs::create_dir_all(reg.workspace_dir(&active));
        }
        reg.save()?;
        Ok(reg)
    }

    fn save(&self) -> Result<(), WsError> {
        std::fs::create_dir_all(&self.root)?;
        let inner = self.inner.read().expect("lock");
        let text = toml::to_string(&*inner).map_err(|e| WsError::Invalid(format!("{e}")))?;
        std::fs::write(self.root.join("workspaces.toml"), text)?;
        Ok(())
    }

    pub fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn sanitize_name(name: &str) -> Result<(), WsError> {
        let ok = !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            && name != "." && name != "..";
        if ok { Ok(()) } else {
            Err(WsError::Invalid(format!("空间名只允许字母数字-_., 长度 1-64: {name:?}")))
        }
    }

    /// 空间目录：root/<name>/。
    pub fn workspace_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// 空间数据分库目录：root/<name>/data/。
    pub fn data_dir(&self, name: &str) -> PathBuf {
        self.workspace_dir(name).join("data")
    }

    /// 空间记忆目录：root/<name>/data/memory/。
    pub fn memory_dir_of(&self, name: &str) -> PathBuf {
        memory::memory_dir(&self.root, name)
    }

    /// 工作区根：空间配置了 cwd 用它，否则用空间目录 `root/<name>/`。
    pub fn workspace_root_of(&self, name: &str) -> PathBuf {
        match self.get(name) {
            Some(w) if !w.cwd.trim().is_empty() => PathBuf::from(w.cwd.trim()),
            _ => self.workspace_dir(name),
        }
    }

    /// 校验工作区目录：拒绝盘根与程序目录（避免把 scripts/output 建到系统或安装目录里）。
    pub fn validate_workspace_cwd(p: &Path) -> Result<(), WsError> {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        // 盘根：`D:` / `D:\`（trim 后长度为 2 且第二字符是冒号）
        if trimmed.len() <= 2 && trimmed.as_bytes().get(1) == Some(&b':') {
            return Err(WsError::Invalid(format!(
                "工作区目录不能是盘根: {}",
                p.display()
            )));
        }
        if p.parent().is_none() {
            return Err(WsError::Invalid(format!(
                "工作区目录不能是盘根: {}",
                p.display()
            )));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if dir == p {
                    return Err(WsError::Invalid(
                        "工作区目录不能是程序安装目录（会与程序自带 scripts/ 冲突）".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// 初始化空间目录骨架：工作区根下 `scripts/`（脚本）、`output/`（报告产物）、
    /// `AGENTS.md`（工作区指令模板），以及空间数据目录下 `data/memory/`。
    /// 已存在的文件/目录不覆盖；返回本次新建的路径（相对展示用）。
    pub fn init_layout(&self, name: &str) -> Result<Vec<String>, WsError> {
        let w = self
            .get(name)
            .ok_or_else(|| WsError::Invalid(format!("空间不存在: {name}")))?;
        let root = self.workspace_root_of(name);
        if !w.cwd.trim().is_empty() {
            Self::validate_workspace_cwd(&root)?;
        }
        let mut created = Vec::new();
        for sub in ["scripts", "output"] {
            let d = root.join(sub);
            if !d.is_dir() {
                std::fs::create_dir_all(&d)?;
                created.push(format!("{}/", root.join(sub).display()));
            }
        }
        let agents = root.join("AGENTS.md");
        if !agents.exists() {
            std::fs::write(&agents, AGENTS_TEMPLATE)?;
            created.push(agents.display().to_string());
        }
        let mem = self.memory_dir_of(name);
        if !mem.is_dir() {
            std::fs::create_dir_all(&mem)?;
            created.push(mem.display().to_string());
        }
        Ok(created)
    }

    /// 读取空间精炼笔记 MEMORY.md（无文件或无空间返回空串）。
    pub fn read_memory_curated(&self, name: &str) -> String {
        memory::read_curated(&self.root, name).unwrap_or_default()
    }

    /// 读取空间某日工作日志（无文件返回空串）。
    pub fn read_memory_daily(&self, name: &str, date: &str) -> Result<String, WsError> {
        memory::read_daily(&self.root, name, date)
            .map_err(|e| WsError::Invalid(format!("读取日志失败: {e}")))
    }

    /// 追加空间每日日志（UI 快捷记录用；自动带 HH:MM 时间戳）。
    pub fn append_memory_daily(&self, name: &str, text: &str) -> Result<String, WsError> {
        memory::append_daily(&self.root, name, &memory::today_date(), text)
            .map_err(|e| WsError::Invalid(format!("写入日志失败: {e}")))
    }

    /// 追加空间精炼笔记（3000 字符限额）。
    pub fn append_memory_curated(&self, name: &str, text: &str) -> Result<String, WsError> {
        memory::append_curated(&self.root, name, text)
            .map_err(|e| WsError::Invalid(format!("写入精炼笔记失败: {e}")))
    }

    /// 空间每日日志日期列表（新的在前）。
    pub fn list_memory_dates(&self, name: &str) -> Vec<String> {
        let mut dates = memory::list_dates(&self.root, name);
        dates.sort();
        dates.reverse();
        dates
    }

    /// 活跃空间名（无空间时为空串）。
    pub fn active_name(&self) -> Result<String, WsError> {
        Ok(self.inner.read().expect("lock").active.clone())
    }

    /// 活跃空间定义（无空间时 None）。
    pub fn active(&self) -> Option<Workspace> {
        let inner = self.inner.read().expect("lock");
        inner.workspaces.get(&inner.active).cloned()
    }

    /// 创建空间（重名报错）。目录与 data/ 子目录立即创建。
    pub fn create(&self, mut w: Workspace) -> Result<Workspace, WsError> {
        Self::sanitize_name(&w.name)?;
        {
            let inner = self.inner.read().expect("lock");
            if inner.workspaces.contains_key(&w.name) {
                return Err(WsError::Invalid(format!("空间已存在: {}", w.name)));
            }
        }
        w.created_at = Self::now_secs();
        w.last_active = 0;
        std::fs::create_dir_all(self.data_dir(&w.name))?;
        let name = w.name.clone();
        self.inner.write().expect("lock").workspaces.insert(name.clone(), w.clone());
        self.save()?;
        // 骨架失败不阻断创建：工作区目录可能暂时不可写，UI 可再点「初始化目录」重试。
        let _ = self.init_layout(&name);
        Ok(w)
    }

    /// 删除空间（目录保留，定义移除；活跃空间被删则清空活跃态）。
    pub fn remove(&self, name: &str) -> Result<bool, WsError> {
        let removed = {
            let mut inner = self.inner.write().expect("lock");
            let r = inner.workspaces.remove(name).is_some();
            if r && inner.active == name { inner.active.clear(); }
            r
        };
        if removed { self.save()?; }
        Ok(removed)
    }

    /// 退出空间回到全局模式（仅清空活跃标记，空间定义与数据保留）。
    pub fn deactivate(&self, name: &str) -> Result<(), WsError> {
        let changed = {
            let mut inner = self.inner.write().expect("lock");
            if inner.active == name {
                inner.active.clear();
                true
            } else {
                false
            }
        };
        if changed {
            self.save()?;
        }
        Ok(())
    }

    /// 切换活跃空间（更新 last_active）。
    pub fn switch(&self, name: &str) -> Result<Workspace, WsError> {
        let snapshot = {
            let mut inner = self.inner.write().expect("lock");
            if !inner.workspaces.contains_key(name) {
                return Err(WsError::Invalid(format!("空间不存在: {name}")));
            }
            inner.active = name.to_string();
            let w = inner.workspaces.get_mut(name).expect("checked");
            w.last_active = Self::now_secs();
            w.clone()
        };
        std::fs::create_dir_all(self.data_dir(name))?;
        self.save()?;
        // 首次进入时补齐工作区骨架（已存在则不动）。
        let _ = self.init_layout(name);
        Ok(snapshot)
    }

    /// 列出全部空间。
    pub fn list(&self) -> Vec<Workspace> {
        self.inner.read().expect("lock").workspaces.values().cloned().collect()
    }

    /// 空间详情。
    pub fn get(&self, name: &str) -> Option<Workspace> {
        self.inner.read().expect("lock").workspaces.get(name).cloned()
    }

    /// 更新一个已存在空间的可编辑字段（#9/#14/#15）。
    /// 名字是主键不可改；整条替换，保留未暴露字段由调用方先 get 再改。
    pub fn update(&self, w: Workspace) -> Result<(), WsError> {
        let existed = self.inner.read().expect("lock").workspaces.contains_key(&w.name);
        if !existed {
            return Err(WsError::Invalid(format!("空间不存在: {}", w.name)));
        }
        // 改了 cwd 先校验：盘根/程序目录会污染系统，直接拒绝（不落盘）。
        if !w.cwd.trim().is_empty() {
            Self::validate_workspace_cwd(&PathBuf::from(w.cwd.trim()))?;
        }
        let name = w.name.clone();
        self.inner.write().expect("lock").workspaces.insert(w.name.clone(), w);
        self.save()?;
        // cwd 变更后补齐新工作区骨架；非 cwd 编辑时也幂等重建缺失目录。
        let _ = self.init_layout(&name);
        Ok(())
    }

    /// 读取空间用量统计（不存在则空表）。
    pub fn usage(&self, name: &str) -> UsageStats {
        let f = self.data_dir(name).join("stats.json");
        std::fs::read_to_string(f)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// 累加用量统计（活跃空间；无活跃空间则忽略）。
    pub fn record_usage(&self, prompt: u64, completion: u64, elapsed_ms: u64) {
        let active = self.active_name().unwrap_or_default();
        if active.is_empty() { return; }
        let dir = self.data_dir(&active);
        if std::fs::create_dir_all(&dir).is_err() { return; }
        let f = dir.join("stats.json");
        let mut s: UsageStats = std::fs::read_to_string(&f)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.sessions += 1;
        s.prompt_tokens += prompt;
        s.completion_tokens += completion;
        s.elapsed_ms += elapsed_ms;
        if let Ok(text) = serde_json::to_string_pretty(&s) {
            let _ = std::fs::write(f, text);
        }
    }
}

