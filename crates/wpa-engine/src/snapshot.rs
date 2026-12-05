//! UI 数据契约（UiSnapshot）：引擎 → 界面 的**只读**视图。
//!
//! 界面只消费这些结构，不直接触碰注册表/存储，保证 UI 与引擎解耦：
//! 以后换 UI 技术栈或加管理端点都只改这一层。

use serde::Serialize;

/// 单个工具行（工具页 / 树包页）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ToolRow {
    pub name: String,
    /// 归属组 id；`base` = 基座通用工具。
    pub group: String,
    /// 风险档位（展示用字符串，如 `High`）。
    pub risk: String,
    pub description: String,
}

/// 工作区里的一个文件/目录（空间页文件列表）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct FileRow {
    pub name: String,
    pub is_dir: bool,
    /// 人类可读大小（目录为空串）
    pub size: String,
}

/// 单个空间行（空间页）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SpaceRow {
    pub name: String,
    pub active: bool,
    pub cwd: String,
    /// 工作区根（cwd 为空时回落到空间数据目录）
    pub root: String,
    /// 工作区顶层文件（最多 100 条，目录在前）
    pub files: Vec<FileRow>,
    /// 顶层条目总数（可能大于 files.len()）
    pub file_total: usize,
    pub trees: Vec<String>,
    /// 工具白名单明细（组 id / 工具名）
    pub whitelist: Vec<String>,
    /// 权限模式：global（默认继承全局）/ unrestricted（允许完全访问）
    pub permission: String,
    /// 沙箱：on / off（未显式设置时按全局归一）
    pub sandbox: String,
    /// 高风险工具：domain（跟随领域）/ on / off
    pub high_risk: String,
    /// 工具白名单条数（0 = 全部）
    pub plugins: usize,
    pub skills: usize,
    pub note: String,
}

/// 列出工作区顶层条目：目录在前、名称升序，最多 `limit` 条。
/// 返回 (条目, 顶层总数)；读目录失败返回空（UI 显示"无法读取"由 root 判断）。
pub fn list_workspace_files(root: &std::path::Path, limit: usize) -> (Vec<FileRow>, usize) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return (Vec::new(), 0);
    };
    let mut dirs: Vec<FileRow> = Vec::new();
    let mut files: Vec<FileRow> = Vec::new();
    let mut total = 0usize;
    for ent in rd.flatten() {
        total += 1;
        let name = ent.file_name().to_string_lossy().into_owned();
        let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            if dirs.len() < limit {
                dirs.push(FileRow { name, is_dir: true, size: String::new() });
            }
        } else if files.len() < limit {
            let size = ent
                .metadata()
                .map(|m| human_size(m.len()))
                .unwrap_or_default();
            files.push(FileRow { name, is_dir: false, size });
        }
    }
    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());
    let mut out = dirs;
    out.extend(files);
    out.truncate(limit);
    (out, total)
}

fn human_size(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f < KB {
        format!("{n}B")
    } else if f < KB * KB {
        format!("{:.1}KB", f / KB)
    } else if f < KB * KB * KB {
        format!("{:.1}MB", f / (KB * KB))
    } else {
        format!("{:.2}GB", f / (KB * KB * KB))
    }
}

/// 单条会话（会话页列表）。
///
/// 数据源是 `base-store` 的 `sess` 库（`SessionPersist::list`）。UI 只需要
/// "标题 / 时间 / 轮次 / 归属空间"四件事，不要在界面层接触到 `SessionRecord`
/// ——它是存储结构，字段会随落盘格式变。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    /// 最后更新时间（毫秒时间戳；0 = 未知）
    pub updated_ms: u64,
    pub turns: u64,
    /// 归属空间名（空 = 全局）
    pub workspace: String,
    /// 归属模型档案（空 = 未配置）
    pub profile: String,
}

/// 单个模型档案行（模型页）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelRow {
    pub name: String,
    pub model: String,
    pub base_url: String,
    /// 上下文窗口（tokens）
    pub context_window: u32,
    /// 是否支持 function calling
    pub tools_ok: bool,
    pub vision: bool,
    /// 是否当前生效档案
    pub active: bool,
    pub enabled: bool,
    /// 是否在 fallback 链上
    pub fallback: bool,
}

/// 单个技能行（技能页：名字 + 触发场景 + 安装状态 + 所属组）。
///
/// 字段刻意与「能力页条目」对齐：技能就是 `skills` 组里的声明式条目，
/// 安装/启用的语义完全一样，UI 也照同一套操作来做。
#[derive(Debug, Clone, Default, Serialize)]
pub struct SkillRow {
    /// 条目 id（`skills.<name>`）
    pub id: String,
    pub name: String,
    /// 触发场景（进 system prompt 目录的那句话）
    pub trigger: String,
    /// 所属组 id（固定 `skills`；保留字段是为了与工具条目同一口径）
    pub domain: String,
    pub version: String,
    /// 技能目录（绝对路径）
    pub dir: String,
    /// SKILL.md 正文长度（字符）
    pub chars: usize,
    /// 目录里除 SKILL.md / PnC.toml 外还有资源文件
    pub has_assets: bool,
    pub installed: bool,
    pub enabled: bool,
    pub group_enabled: bool,
    pub broken: bool,
    /// ok / broken / discovered
    pub status: String,
    pub note: String,
}

/// 单个领域行（领域页：列表 + 组引用 + 工具面预览）。
///
/// 与 `domain::DomainRow` 字段一致，但这里**只保留 UI 需要的**：`error` 变成
/// 可直接显示的一句话，组引用已展开成名字列表（UI 不做 `groups` 计数推测）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct DomainCardRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub summary: String,
    /// 该领域声明的组件 id（领域页的组件引用 chip，`core` = 内置工具）
    pub components: Vec<String>,
    /// 该领域声明的技能（领域页的「引用的技能」chip）
    pub skills: Vec<String>,
    /// 该领域最终装配出来的工具数（0 且 components 非空 = 组件名写错了）
    pub tools: usize,
    pub knowledge_entries: usize,
    /// 说明书三段原文（领域页并列编辑框的初值，随快照下发避免异步读回）
    pub persona: String,
    pub workflow_text: String,
    pub constraints_text: String,
    /// 知识库只读清单（`domain.toml` 的 `[[kb]]`，类型/位置/用途/条目数）
    pub kb: Vec<crate::domain::KbRow>,
    /// 领域私有外部工具清单（`domain.toml` 的 `[[external]]`）
    pub external: Vec<crate::domain::ExternalRow>,
    pub has_workflow: bool,
    pub active: bool,
    /// 装载失败原因（空 = 正常）
    pub error: String,
}

impl DomainCardRow {
    /// `domain::DomainRow` → 页面行：字段一一对应，`error` 折成一句话。
    ///
    /// 抽出来是为了让「磁盘上的 domain.toml → 页面行」这条链能在集成测试里
    /// 复现；贴在 desktop 里手写时，测试只能手工搓二十个字段，等于把同一份
    /// 映射写第二遍（改一处漏一处）。
    pub fn from_row(r: crate::domain::DomainRow) -> Self {
        Self {
            active: r.active,
            id: r.id,
            name: r.name,
            kind: r.kind,
            summary: r.summary,
            components: r.component_ids,
            skills: r.skills,
            knowledge_entries: r.knowledge_entries,
            persona: r.persona,
            workflow_text: r.workflow_text,
            constraints_text: r.constraints_text,
            has_workflow: r.has_workflow,
            kb: r.kb,
            external: r.external,
            error: r.error.unwrap_or_default(),
            // 工具面计数由装配层另行填写（这里只搬数据）。
            tools: 0,
        }
    }
}

/// 按领域声明的组，从工具面里数出"该领域会装配出多少工具"。
///
/// 与 `build_session` 的组展开规则一致（组 → `catalog::TOOL_GROUP` 里的工具）。
/// 抽成自由函数是为了让领域页在**不重建会话**的前提下预览工具面。
pub fn tool_surface(tools: &[ToolRow], group_ids: &[String]) -> usize {
    tools
        .iter()
        .filter(|t| group_ids.iter().any(|g| g == &t.group))
        .count()
}

/// 单个已装载组件行（组件库页）。
///
/// 数据源是装配期的 `InstallReport.loaded`。`views` 是该组件声明的页面数——
/// 它同时也是"这个组件是否参与了界面"的直接证据。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ComponentRow {
    pub id: String,
    pub name: String,
    pub version: String,
    /// 契约版本（`wpa@1.4.0`）；读不到清单时为空。
    pub abi: String,
    /// base / standard / full。
    pub world: String,
    /// 注册进工具面的工具数。
    pub tools: usize,
    /// 声明的页面数。
    pub views: usize,
    /// 文件是否处于启用态（`.wasm` 而不是 `.wasm.disabled`）。
    pub enabled: bool,
    /// 启用态却读不出清单 / 装载失败的原因。停用组件不装载，也不算坏。
    pub broken: Option<String>,
    /// 组件实际拿到手的能力（来自宿主健康快照，空 = 没有外部能力）。
    pub caps: Vec<String>,
    /// 熔断状态：closed / open / half-open。停用组件为空。
    pub breaker: String,
}

/// 编辑型页面（领域 / 空间 / 模型）的选中态。
///
/// 为什么放在快照里而不是让前端记：页面内容是 Rust 侧按选中项现拼的
/// （表单要预填**那一条**的值），前端只拿到一页成品。选中态若留在前端，
/// 刷新后页面内容与"界面上高亮的那一行"就可能对不上。
#[derive(Debug, Clone, Default, Serialize)]
pub struct PageSel {
    /// 领域 id；`Some("")` = 正在新建
    pub domain: Option<String>,
    /// 空间名；`Some("")` = 正在新建
    pub space: Option<String>,
    /// 模型档案名；`Some("")` = 正在新建
    pub model: Option<String>,
}

/// 基座整体快照。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Snapshot {
    pub version: String,
    /// 当前生效模型（空 = 未配置）
    pub model: String,
    /// 活跃空间（空 = 全局）
    pub space: String,
    pub tool_count: usize,
    pub tools: Vec<ToolRow>,
    pub spaces: Vec<SpaceRow>,
    /// 已装入的技能（技能页明细）
    pub skills: Vec<SkillRow>,
    /// 当前授权范围（设置页可直接编辑；一行一条规则）
    pub scope_rules: Vec<String>,
    pub warnings: Vec<String>,
    pub data_root: String,
    /// 激活领域 id（空 = 纯基座模式）
    pub domain: String,
    /// 领域页：`domains/` 下全部领域（含未激活）
    pub domains: Vec<DomainCardRow>,
    /// 模型页：`[[llm.profiles]]` 全部档案（`active` = 当前生效）
    pub models: Vec<ModelRow>,
    /// 会话页（`base-store` 的 `sess` 库）
    pub sessions: Vec<SessionRow>,
    /// 组件库页：已装载组件（世界层级 / 工具数 / 声明页数）
    pub components: Vec<ComponentRow>,
    /// 15 页的声明结果（宿主 10 页 + 组件页），由 [`Snapshot::attach_pages`] 填充。
    ///
    /// 放在快照里而不是让前端各自拼：Slint 与 TUI 是**两个**前端，
    /// 各拼一遍的结果就是"两边顺序不一样、字段不一样"。
    pub pages: Vec<wpa_ui_model::PageSpec>,
    /// 编辑型页面的选中项（表单预填的依据）。
    pub sel: PageSel,
}

impl Snapshot {
    /// 状态栏一行摘要。
    pub fn status_line(&self) -> String {
        let model = if self.model.is_empty() { "未配置模型".to_string() } else { self.model.clone() };
        let space = if self.space.is_empty() { "全局".to_string() } else { self.space.clone() };
        format!("模型 {model} · 空间 {space} · 工具 {} 个", self.tool_count)
    }

    /// 装配页面清单（宿主 10 页 + 组件声明的页），并把 id 冲突写回 `warnings`。
    ///
    /// 必须在其余字段全部填好之后调用——页面内容是快照的投影，
    /// 早调一步就会得到"字段全是默认值"的页。
    pub fn attach_pages(&mut self, cfg: &crate::config::AppConfig, views: &[wasm_host::ComponentView]) {
        let (pages, rejects) = crate::pages::build(self, cfg, views);
        self.pages = pages;
        self.warnings.extend(rejects);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_handles_empty_state() {
        let snap = Snapshot::default();
        let line = snap.status_line();
        assert!(line.contains("未配置模型"));
        assert!(line.contains("全局"));
        assert!(line.contains("工具 0 个"));
    }

    #[test]
    fn workspace_files_dirs_first_and_limited() {
        let root = std::env::temp_dir().join(format!("wpa_snap_files_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("zeta")).unwrap();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("b.txt"), "hello").unwrap();
        std::fs::write(root.join("a.txt"), "hello world").unwrap();

        let (files, total) = list_workspace_files(&root, 3);
        assert_eq!(total, 4);
        assert_eq!(files.len(), 3);
        assert!(files[0].is_dir && files[0].name == "alpha", "目录在前且升序");
        assert!(files[1].is_dir && files[1].name == "zeta");
        assert_eq!(files[2].name, "a.txt");
        assert_eq!(files[2].size, "11B");
        let _ = std::fs::remove_dir_all(&root);
    }
}
