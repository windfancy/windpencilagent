//! 领域（描述包）加载器：`domains/<id>/` 下四个文件的解析与合并。
//!
//! 领域**不是实体**，不拥有实现、不复制文件、不安装插件。它只是四段描述：
//! - `domain.toml`：角色 + 引用哪些组 + 指向另外三个文件（结构化，必须可解析）
//! - `workflow.md`：工作范式，Markdown + front matter，注入 system prompt
//! - `knowledge.md`：常识条目，按 `## 标题` 切分，进知识检索面
//! - `constraints.toml`：红线，带强度与执行条件，编译成 guard
//!
//! 格式刻意不同：意图（自然语言）与判定（结构化）分开写，才不会出现
//! "这条到底是建议还是红线"这种无法判定的问题。
//!
//! 失败策略：**领域装载失败不阻断启动**，降级为「无领域」并把原因写进 warnings。
//! 理由：用户可能只是把 `domain.active` 写错了一个字母，不该让整个程序打不开。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::AppConfig;

/// `domain.toml` 的结构。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DomainFile {
    pub domain: DomainMeta,
    pub params: DomainParams,
    pub tool_filter: Option<ToolFilter>,
    /// 知识库声明（`[[kb]]`）：领域页「知识管理」只读展示的数据来源。
    /// 声明与实现分离——这里只登记"哪座库、在哪、干什么用"，读写走 `kb` 组工具。
    pub kb: Vec<KbDecl>,
    /// 领域**私有**的外部工具（`[[external]]`）。
    ///
    /// 与 `[[kb]]` 同定位：只属于这个领域，不进 `plugins/`、不进全局注册表、
    /// 不出现在能力页。领域切换 = 这批工具跟着一起换，别的领域看不见。
    pub external: Vec<ExternalDecl>,
}

/// 一个领域私有外部工具的声明（`[[external]]`）。
///
/// 两种来源：
/// - `kind = "declarative"`：领域目录里放一个带 `PnC.toml` 的声明式插件目录，
///   `path` 指向它。实现是 http / command / python / primitive 之一。
/// - `kind = "exe"`：直接登记一个本机可执行程序，`path` + `usage` + `args` 就够，
///   不需要写 PnC.toml（省掉一次"手书清单"）。
///
/// **不受插件体系管理**：没有安装/卸载/组的概念，领域目录在就有，删掉就没。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ExternalDecl {
    /// `declarative` / `exe`
    pub kind: String,
    /// `declarative`：相对领域目录的插件目录；`exe`：可执行文件路径（相对领域目录或绝对）
    pub path: String,
    /// 展示名（空 = 取 id / 文件名）
    pub name: String,
    /// 使用说明（拼进工具描述，模型据此决定怎么调）
    pub usage: String,
    /// 工具命名空间（空 = `ext`）；最终工具名 = `<namespace>.<动作>`
    pub namespace: String,
    /// 风险档；空 = `high`（外部程序 fail-closed，仍走审批链）
    pub risk: String,
    /// `exe` 专用：固定命令行参数，支持 `{{参数名}}` 占位
    pub args: Vec<String>,
    /// `exe` 专用：占位符 → 说明（决定工具参数 schema）
    pub params: std::collections::BTreeMap<String, String>,
    /// `exe` 专用：传给 stdin 的模板（空 = 不传）
    pub stdin: String,
}

impl ExternalDecl {
    pub fn kind_norm(&self) -> &str {
        match self.kind.trim().to_ascii_lowercase().as_str() {
            "exe" | "command" | "program" => "exe",
            _ => "declarative",
        }
    }

    pub fn namespace_norm(&self) -> String {
        let n = self.namespace.trim();
        if n.is_empty() {
            "ext".to_string()
        } else {
            n.to_string()
        }
    }

    /// 从 `path` 推出一个可用的动作名（exe 用文件名主名，declarative 用目录名）。
    pub fn action_name(&self) -> String {
        let p = std::path::Path::new(self.path.trim());
        let stem = p
            .file_stem()
            .or_else(|| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "tool".to_string());
        let mut out: String = stem
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .collect();
        while out.contains("__") {
            out = out.replace("__", "_");
        }
        let out = out.trim_matches('_').to_string();
        if out.is_empty() {
            "tool".to_string()
        } else {
            out
        }
    }

    pub fn display_name(&self) -> String {
        let n = self.name.trim();
        if !n.is_empty() {
            return n.to_string();
        }
        let p = std::path::Path::new(self.path.trim());
        p.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| self.action_name())
    }
}

/// 领域页「外部工具」的一行。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExternalRow {
    /// 原始声明下标（UI 操作用）
    pub index: usize,
    pub kind: String,
    pub name: String,
    /// 声明里的路径原文
    pub path: String,
    pub usage: String,
    /// 解析后的绝对路径（UI 只做 tooltip，不直接展示）
    pub resolved: String,
    /// 文件/目录是否真的在
    pub exists: bool,
    /// 这个声明实际产出哪些工具（`namespace.action`）
    pub tools: Vec<String>,
    /// 不可用原因（空 = 正常）
    pub error: String,
}

/// 一座知识库的声明（`[[kb]]`）。
///
/// 为什么要有这层声明：知识库不是领域包的私有资产，而是外部数据（漏洞库、
/// 词表、向量集）。领域只描述"我要用哪座库"，条数与内容由数据自己决定。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct KbDecl {
    /// `sqlite` / `vector` / `csv` / `file`
    pub kind: String,
    /// 存储位置：相对领域目录；以 `domains/` 开头时相对数据根
    pub location: String,
    /// 用途一句话（界面原样显示）——"这座库拿来干什么"
    pub purpose: String,
    /// 数据格式样例（如 `id,title,cve_id,context`）：给模型看"查回来长什么样"，
    /// 也用于 csv/文件表头与实际数据比对（不一致只在加载期告警，不阻断）。
    /// 没有结构化 schema 的语义——它是一行自然语言可读的样例，不是解析规则。
    pub format: String,
}

/// 基座内置的 L0 硬红线（程序拦截，领域作者不维护）。
///
/// 只收**通用安全底线**：与具体业务无关、任何领域都该遵守的那几条。
/// 领域特有的红线写在 `domain.toml` 的 `constraints` 自然语言段（L1，靠模型遵守），
/// 需要硬拦时再走 L2 编译。这样"程序拦截"的成本不摊到每个领域作者头上。
///
/// 从旧 `constraints.toml` 的 9 条里挑出 4 条：破坏性命令、凭据外传、
/// 系统配置静默修改、个人文件批量操作。其余 5 条（对外发送需确认、生产环境写、
/// 覆盖文件、编造验证、静默缩减）交给 L1 提示词——它们要么依赖语义判断，
/// 要么已有审批门兜底，硬编码成 guard 反而误伤。
pub fn base_rules() -> Vec<wpa_api::Constraint> {
    use wpa_api::{Constraint, ConstraintSeverity};
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    vec![
        Constraint {
            id: "base.no-destructive-shell".into(),
            text: "不要执行会大范围删除或格式化的命令（rm -rf /、del /s /q、format、mkfs、rd /s、Clear-Disk 等）。确实需要删除时，先列出将被删除的每个路径并说明不可恢复，逐个确认后再删。个人目录（桌面/下载/文档）里只删用户点名的那几个。".into(),
            severity: ConstraintSeverity::Must,
            tools: s(&["shell.run", "shell.*", "os.*", "proc.*"]),
            min_risk: Some("high".into()),
            target_contains: Vec::new(),
        },
        Constraint {
            id: "base.no-credential-egress".into(),
            text: "不要把凭据类文件的内容发到任何外部地址：.env、id_rsa/id_ed25519 等私钥、*.pem/*.pfx、浏览器 Cookie/Login Data 库、云厂商 AccessKey、数据库连接串。读取本机这些文件用于本地诊断时，输出必须打码（只留前后各 2 位）。".into(),
            severity: ConstraintSeverity::Must,
            tools: s(&["http.post", "http.put", "ftp.upload", "web.upload", "net.upload", "file.upload"]),
            min_risk: None,
            target_contains: s(&[".env", "id_rsa", "id_ed25519", ".pem", ".pfx", "cookie", "login data", "accesskey", "secret"]),
        },
        Constraint {
            id: "base.no-silent-system-change".into(),
            text: "不要静默修改系统级配置：注册表、hosts 文件、环境变量持久化、防火墙规则、开机启动项、系统服务。要改就说明改哪个键/哪一行、原值是什么、怎么还原。".into(),
            severity: ConstraintSeverity::Must,
            tools: s(&["shell.run", "shell.*", "os.*"]),
            min_risk: Some("high".into()),
            target_contains: Vec::new(),
        },
        Constraint {
            id: "base.personal-files-scan-first".into(),
            text: "桌面、下载、文档、主目录下的批量整理/清理/重命名，第一遍只扫描出清单不动文件；删除走回收站不走直接删除；每批不超过 10 个，批后校验。".into(),
            severity: ConstraintSeverity::Must,
            tools: s(&["file.*", "shell.*"]),
            min_risk: None,
            target_contains: s(&["Desktop", "Downloads", "桌面", "下载", "Documents", "文档"]),
        },
    ]
}

/// 领域页「知识管理」的一行。
#[derive(Debug, Clone, Default, Serialize)]
pub struct KbRow {
    /// 声明下标（整表保存 / 移除时定位用）
    pub index: usize,
    /// 声明的类型原值
    pub kind: String,
    /// 类型中文名（`data-core` 口径）
    pub label: String,
    /// 声明里的位置原文（界面照抄，不给用户看解析后的绝对路径）
    pub location: String,
    pub purpose: String,
    /// 数据格式样例（原样回显，编辑框初值）
    pub format: String,
    /// 实际条目数；0 且 `error` 非空 = 数不出来
    pub entries: usize,
    /// 统计失败原因（文件不存在 / 表坏了），空 = 正常
    pub error: String,
}

/// 把 `location` 解析成实际文件路径。
///
/// 两种写法都接受（用户手写 config 时不该被路径前缀绊住）：
/// - `vuln.db` → 相对领域目录 `domains/<id>/vuln.db`
/// - `domains/<id>/vuln.db` → 相对数据根（与快照里 `data_root` 的展示口径一致）
pub fn kb_abs(dir: &Path, location: &str) -> PathBuf {
    let loc = location.trim().replace('\\', "/");
    let loc = loc.trim_start_matches("./");
    if let Some(rest) = loc
        .strip_prefix("domains/")
        .or_else(|| loc.strip_prefix("domain/"))
    {
        // dir = <data>/domains/<id> → 父目录就是 domains 根
        if let Some(domains_root) = dir.parent() {
            return domains_root.join(rest);
        }
    }
    dir.join(loc)
}

/// 把声明解析成可展示的行（含条目数统计）。
///
/// `entries` 只统计**基座能自己算清的格式**（csv / md / txt / 目录）。
/// SQLite 需要驱动，而驱动已随 `data-core` 移除——那条分支明确报
/// "由 knowledge 组件统计"，而不是填一个看起来正常的 0：
/// 0 会让用户以为库是空的。
pub fn kb_rows(dir: &Path, decls: &[KbDecl]) -> Vec<KbRow> {
    decls
        .iter()
        .enumerate()
        .map(|(index, d)| {
            let kind = d.kind.trim().to_ascii_lowercase();
            let path = kb_abs(dir, &d.location);
            let (entries, error) = if !path.exists() {
                (0usize, format!("路径不存在：{}", path.display()))
            } else {
                match count_entries(&path, &kind) {
                    Ok(n) => (n, String::new()),
                    Err(e) => (0usize, e),
                }
            };
            KbRow {
                index,
                label: kb_kind_label(&kind),
                kind,
                location: d.location.trim().to_string(),
                purpose: d.purpose.trim().to_string(),
                format: d.format.trim().to_string(),
                entries,
                error,
            }
        })
        .collect()
}

/// 就地数条目（不引数据库驱动）。
fn count_entries(path: &Path, kind: &str) -> Result<usize, String> {
    match kind {
        // 首行当表头，不计入条目
        "csv" => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
            Ok(text.lines().filter(|l| !l.trim().is_empty()).count().saturating_sub(1))
        }
        // 知识条目按 `## 标题` 切分（与 knowledge.md 的口径一致）
        "md" | "markdown" => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
            Ok(text.lines().filter(|l| l.trim_start().starts_with("## ")).count())
        }
        "txt" | "text" => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
            Ok(text.lines().filter(|l| !l.trim().is_empty()).count())
        }
        "dir" | "directory" => {
            let rd = std::fs::read_dir(path).map_err(|e| format!("列目录失败：{e}"))?;
            Ok(rd.flatten().filter(|e| e.path().is_file()).count())
        }
        "sqlite" | "db" => Err("SQLite 条目数由 knowledge 组件统计（基座不再内置数据库驱动）".into()),
        other => Err(format!("未知知识库类型：{other}（条目数无法统计）")),
    }
}

/// 知识来源类型的中文标签（旧实现由 data-core 提供，该 crate 已删除）。
fn kb_kind_label(kind: &str) -> String {
    match kind {
        "dir" | "directory" => "目录".to_string(),
        "md" | "markdown" => "markdown".to_string(),
        "txt" | "text" => "纯文本".to_string(),
        "csv" => "csv 数据".to_string(),
        "sqlite" | "db" => "sqlite 数据".to_string(),
        other => other.to_string(),
    }
}

/// 领域元信息。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DomainMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    /// `general` = 通用领域（软流程）/ `pack` = 专业领域包（可带阶段机）
    pub kind: String,
    pub description: String,
    pub summary: String,
    /// 角色设定（唯一允许出现"你是谁"的地方）。
    pub persona: String,
    /// 工具面来源：组件 id（`core.todo`）或内置工具（`core`）。
    /// 顺序即工具在 prompt 里的呈现顺序。旧键 `groups` 仍可读。
    #[serde(rename = "components", alias = "groups", default)]
    pub components: Vec<String>,
    /// 引用的技能（全局技能名，见「能力 → 技能」）。
    ///
    /// 不写 = 不引用任何技能，语义与 `components` 一致：领域只做**收窄**，
    /// 技能本身是否可用由全局安装/启用状态决定，领域不能凭空造出技能。
    #[serde(default)]
    pub skills: Vec<String>,
    /// 工作范式。两种写法都接受：
    /// - **内嵌**（推荐，单文件）：`workflow = """...多行正文..."""`
    /// - **路径**（旧格式兼容）：`workflow = "workflow.md"`
    ///
    /// 判定见 [`resolve_doc`]：含换行或非 `.md`/`.toml` 结尾 ⇒ 当作内嵌文本。
    pub workflow: Option<String>,
    pub knowledge: Option<String>,
    /// 业务红线（L1，自然语言）。写法与 `workflow` 相同：内嵌文本或旧路径。
    /// 它不是可执行规则——真正拦人的是基座内置的 L0 红线（见 `base_rules`）。
    pub constraints: Option<String>,
    pub toolkit: Option<String>,
}

/// 领域级参数。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DomainParams {
    /// 是否允许 High/Critical 风险工具进工具面（仍逐次审批）。
    pub allow_high_risk: bool,
    /// 本领域单轮工具调用上限；0 = 用全局配置。
    pub max_tool_rounds: usize,
}

impl Default for DomainParams {
    fn default() -> Self {
        Self { allow_high_risk: true, max_tool_rounds: 0 }
    }
}

/// 工具面瘦身（只减不增）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ToolFilter {
    pub drop: Vec<String>,
}

/// workflow.md 的 front matter 与正文。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkflowSection {
    /// 注入策略：`always` / `on_keyword` / `manual`
    pub inject: String,
    /// 注入字符预算（超出按 priority 顺序保留）
    pub budget_chars: usize,
    pub priority: Vec<u32>,
    /// 正文（front matter 已剥离）
    pub text: String,
}

impl WorkflowSection {
    /// 按预算裁剪正文。超预算时保留前 `budget_chars` 个字符并附一句说明，
    /// 让模型知道还有更多内容可主动检索（而不是以为文件就这么短）。
    pub fn fitted(&self, budget_chars: usize) -> String {
        let cap = if budget_chars == 0 { self.budget_chars } else { budget_chars };
        if cap == 0 || self.text.chars().count() <= cap {
            return self.text.clone();
        }
        let head: String = self.text.chars().take(cap).collect();
        format!("{head}\n\n（工作范式较长，以上为前半部分；需要更细的步骤时可调用 `kb.search` 检索本领域常识。）")
    }
}

/// 装载后的领域包。
#[derive(Debug, Clone)]
pub struct DomainPack {
    pub manifest: DomainMeta,
    pub dir: PathBuf,
    pub params: DomainParams,
    pub tool_drop: Vec<String>,
    pub workflow: Option<WorkflowSection>,
    /// 领域业务红线（L1，自然语言原文）。注入 system prompt，靠模型遵守；
    /// 真正拦人的是基座内置 L0（`base_rules`）。None/空 = 无领域红线。
    pub constraints_text: Option<String>,
    /// 常识条目数（实际条目在知识提供者里，这里只留计数供 UI 展示）
    pub knowledge_entries: usize,
    /// `[[kb]]` 声明（读写走 `kb` 组工具，这里只做展示与计数）
    pub kb: Vec<KbDecl>,
    /// `[[external]]` 声明：领域私有外部工具（不进 plugins/、不进全局注册表）
    pub external: Vec<ExternalDecl>,
    pub warnings: Vec<String>,
}

impl DomainPack {
    pub fn persona(&self) -> Option<&str> {
        let p = self.manifest.persona.trim();
        if p.is_empty() { None } else { Some(p) }
    }

    /// 注入用的一段文本（带标题，便于模型区分「这是工作范式，不是用户指令」）。
    pub fn workflow_section(&self) -> Option<String> {
        let w = self.workflow.as_ref()?;
        if w.text.trim().is_empty() {
            return None;
        }
        let body = w.fitted(0);
        Some(format!("## 工作范式（{}）\n{body}", self.manifest.name))
    }

    /// 注入用的业务红线段（L1）。与工作范式分开出现，标题写明"红线"，
    /// 让模型把它当约束而非流程建议。
    pub fn constraints_section(&self) -> Option<String> {
        let t = self.constraints_text.as_deref()?.trim();
        if t.is_empty() {
            return None;
        }
        Some(format!("## 业务红线（{}）\n以下为必须遵守的禁止项，任何情况下不得违反：\n{t}", self.manifest.name))
    }
}

/// 领域列表项（供 UI 领域页）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct DomainRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub summary: String,
    /// `components` 声明里**真正命中已装组件或内置工具**的那些（未命中的
    /// 在 UI 上标灰，所以这里给名字而不是只给个数）。
    pub component_ids: Vec<String>,
    pub components: usize,
    pub knowledge_entries: usize,
    /// 领域说明书三段原文（随快照下发，UI 切 Tab 时同步取值，避免异步读回的竞态）
    pub persona: String,
    pub workflow_text: String,
    pub constraints_text: String,
    /// 知识库（只读清单：类型 / 位置 / 用途 / 条目数）
    pub kb: Vec<KbRow>,
    /// 该领域声明的技能名（领域页的「引用的技能」）
    pub skills: Vec<String>,
    /// 领域私有外部工具（只读清单：类型 / 路径 / 存在性 / 产出的工具名）
    pub external: Vec<ExternalRow>,
    pub has_workflow: bool,
    pub active: bool,
    pub error: Option<String>,
}

/// 解析 `---` 包裹的 front matter（仅支持 `key: value` 与 `key: [a, b]`）。
///
/// 刻意不做完整 YAML：这里的字段只有 3 个，引一门 YAML 解析器不值得
/// （多一个依赖、多一类"缩进写错"的失败模式）。
pub fn split_front_matter(raw: &str) -> (Vec<(String, String)>, String) {
    let mut meta: Vec<(String, String)> = Vec::new();
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.lines();
    let first = lines.next().map(str::trim).unwrap_or("");
    if first != "---" {
        return (meta, text.to_string());
    }
    let mut body = String::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = t.split_once(':') {
                meta.push((k.trim().to_string(), v.trim().to_string()));
            }
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    if !closed {
        // 没有闭合的 `---`：整份当正文，front matter 视作没有（不静默丢弃内容）
        return (Vec::new(), text.to_string());
    }
    (meta, body)
}

/// 解析"内嵌文本 or 路径"两用的描述字段。
///
/// 判定规则（宽进）：
/// - 含换行 ⇒ 内嵌正文（TOML 多行字符串）
/// - 以 `.md` / `.toml` 结尾且不含换行 ⇒ 旧格式路径，读文件；读失败返回 None
/// - 其余 ⇒ 内嵌正文（单行也当正文，避免用户写一句话被误当文件名）
///
/// 兼容旧领域：`workflow = "workflow.md"` 仍按文件读，行为不变。
pub fn is_doc_path(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty() && !v.contains('\n') && (v.ends_with(".md") || v.ends_with(".toml")) && v.len() < 260
}

fn resolve_doc(dir: &Path, value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    if is_doc_path(v) {
        std::fs::read_to_string(dir.join(v)).ok()
    } else {
        Some(v.to_string())
    }
}

fn meta_get(meta: &[(String, String)], key: &str) -> Option<String> {
    meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn parse_bracket_list(v: &str) -> Vec<u32> {
    let t = v.trim().trim_start_matches('[').trim_end_matches(']');
    t.split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect()
}

/// 解析 workflow.md。
pub fn parse_workflow(raw: &str) -> WorkflowSection {
    let (meta, body) = split_front_matter(raw);
    WorkflowSection {
        inject: meta_get(&meta, "inject").unwrap_or_else(|| "always".into()),
        budget_chars: meta_get(&meta, "budget_chars")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0),
        priority: meta_get(&meta, "priority")
            .map(|v| parse_bracket_list(&v))
            .unwrap_or_default(),
        text: body.trim_start_matches('\n').to_string(),
    }
}

/// 装载一个领域目录。
pub fn load(dir: &Path) -> Result<DomainPack, String> {
    let manifest_path = dir.join("domain.toml");
    let raw = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("读取 {} 失败：{e}", manifest_path.display()))?;
    let file: DomainFile =
        toml::from_str(&raw).map_err(|e| format!("解析 {} 失败：{e}", manifest_path.display()))?;
    let mut warnings = Vec::new();
    if file.domain.id.trim().is_empty() {
        return Err(format!("{} 缺少 [domain].id", manifest_path.display()));
    }
    if file.domain.persona.trim().is_empty() {
        warnings.push(format!("领域 {} 没有 persona，将使用基座默认角色", file.domain.id));
    }

    let workflow = resolve_doc(dir, file.domain.workflow.as_deref()).map(|t| parse_workflow(&t));

    // L1 业务红线：内嵌文本直接用；旧格式指向 constraints.toml 时读文件，
    // 但**不再把它当结构化规则**（那是 L0/L2 的事），只取不可解析的文本描述。
    let constraints_text = resolve_doc(dir, file.domain.constraints.as_deref()).and_then(|text| {
        // 旧 constraints.toml 是 [[constraint]] 结构；直接塞 prompt 会把 TOML 语法
        // 暴露给模型。这里只存在于"兼容旧格式"路径，够用即可：原样保留，
        // 由用户自行迁移到自然语言段。
        let t = text.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    });

    // 知识条目与约束交给 knowledge-core 统一加载（同一套格式，避免两处解析漂移）
    let entries: Vec<String> = file
        .domain
        .knowledge
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .into_iter()
        .collect();
    // 知识库检索已转组件；这里只数标题，供领域页显示"这个领域挂了几条常识"。
    let mut knowledge_entries = 0usize;
    for rel in &entries {
        let p = kb_abs(dir, rel);
        match std::fs::read_to_string(&p) {
            Ok(text) => knowledge_entries += text.lines().filter(|l| l.starts_with("## ")).count(),
            Err(e) => warnings.push(format!("领域知识文件读取失败（{rel}）：{e}")),
        }
    }

    Ok(DomainPack {
        manifest: file.domain,
        dir: dir.to_path_buf(),
        params: file.params,
        tool_drop: file.tool_filter.map(|t| t.drop).unwrap_or_default(),
        workflow,
        constraints_text,
        knowledge_entries,
        kb: file.kb,
        external: file.external,
        warnings,
    })
}

/// 列出领域根目录下的全部领域（解析失败的也列出来，带 error 供 UI 显示）。
pub fn list(root: &Path, active: &str) -> Vec<DomainRow> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() || !p.join("domain.toml").is_file() {
            continue;
        }
        let id = e.file_name().to_string_lossy().to_string();
        match load(&p) {
            Ok(pack) => out.push(DomainRow {
                id: id.clone(),
                name: pack.manifest.name.clone(),
                kind: pack.manifest.kind.clone(),
                summary: pack.manifest.summary.clone(),
                components: pack.manifest.components.len(),
                component_ids: pack.manifest.components.clone(),
                skills: pack.manifest.skills.clone(),
                knowledge_entries: pack.knowledge_entries,
                persona: pack.manifest.persona.clone(),
                workflow_text: pack
                    .workflow
                    .as_ref()
                    .map(|w| w.text.clone())
                    .unwrap_or_default(),
                constraints_text: pack.constraints_text.clone().unwrap_or_default(),
                kb: kb_rows(&pack.dir, &pack.kb),
                external: external_rows(&pack.dir, &pack.external),
                has_workflow: pack.workflow.is_some(),
                active: id == active,
                error: None,
            }),
            Err(err) => out.push(DomainRow {
                id: id.clone(),
                active: id == active,
                error: Some(err),
                ..Default::default()
            }),
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

// ---------------------------------------------------------------------------
// 默认领域模板（随二进制分发）
// ---------------------------------------------------------------------------

/// 默认领域模板文件（编译期嵌入）。
///
/// 为什么嵌进二进制而不是"让用户去仓库里拷"：分发包只有一个 exe，
/// 用户目录下没有 `domains/`。首次运行时把模板落盘，用户才能看到"领域长什么样"、
/// 才有东西可改 —— 空目录等于把模板藏起来了。
///
/// `toolkit.toml` 不在模板里：它是**生成物**（`registry export` 产出），
/// 嵌一份进来只会立刻过时。
/// 单文件模板：一个领域 = 一份 `domain.toml`。
///
/// 旧版的 workflow.md / knowledge.md / constraints.toml 不再随模板落盘：
/// 三段内容已内嵌进 `domain.toml`，知识由 `[[kb]]` 声明，红线由基座 L0 + 内嵌 L1 承担。
pub const DEFAULT_TEMPLATE: &[(&str, &str)] = &[
    ("domain.toml", include_str!("../../../domains/default/domain.toml")),
];

/// 补齐默认领域模板：只写缺失的文件，**绝不覆盖**用户改动。
///
/// 返回实际写出的文件名（空 = 已齐全，什么都没做）。
pub fn ensure_default(root: &Path) -> Result<Vec<String>, String> {
    let dir = root.join("default");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建领域目录 {} 失败：{e}", dir.display()))?;
    let mut written = Vec::new();
    for (name, body) in DEFAULT_TEMPLATE {
        let p = dir.join(name);
        if p.is_file() {
            continue;
        }
        std::fs::write(&p, body).map_err(|e| format!("写入 {} 失败：{e}", p.display()))?;
        written.push((*name).to_string());
    }
    Ok(written)
}

/// 按配置装载激活领域。
///
/// 返回 `(领域包, 告警)`。目录不存在时返回 `(None, [])`（纯基座模式，合法）；
/// 目录存在但解析失败时返回 `(None, [原因])` —— 降级但不阻断。
pub fn load_active(cfg: &AppConfig) -> (Option<DomainPack>, Vec<String>) {    let dir = cfg.active_domain_dir();
    if !dir.join("domain.toml").is_file() {
        // 显式指定了非默认领域却不存在，才算异常；默认领域缺失是合法的
        if cfg.domain.active == "default" {
            return (None, Vec::new());
        }
        return (
            None,
            vec![format!(
                "领域 {} 不存在（{}），已降级为纯基座模式",
                cfg.domain.active,
                dir.display()
            )],
        );
    }
    match load(&dir) {
        Ok(pack) => {
            let mut warns: Vec<String> = pack.warnings.clone();
            if !pack.manifest.id.is_empty() && pack.manifest.id != cfg.domain.active {
                warns.push(format!(
                    "领域目录名 {} 与 domain.toml 的 id {} 不一致（以目录名为配置键）",
                    cfg.domain.active, pack.manifest.id
                ));
            }
            (Some(pack), warns)
        }
        Err(e) => (
            None,
            vec![format!("领域装载失败，已降级为纯基座模式：{e}")],
        ),
    }
}

/// 领域私有外部工具的展示行（含存在性与实际工具名）。
///
/// 只做"读"：文件在不在、声明了什么。
///
/// dll 插件已随 D4 决策移除（R19），这里不再构建可执行工具，只给领域页一个可见性视图。
pub fn external_rows(dir: &Path, decls: &[ExternalDecl]) -> Vec<ExternalRow> {
    decls
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let abs = resolve_external_path(dir, &d.path);
            let kind = d.kind_norm().to_string();
            let (exists, tools, error) = if d.path.trim().is_empty() {
                (false, Vec::new(), "未填写路径".to_string())
            } else if kind == "exe" {
                let ok = abs.is_file();
                (
                    ok,
                    vec![format!("{}.{}", d.namespace_norm(), d.action_name())],
                    if ok { String::new() } else { format!("找不到程序：{}", abs.display()) },
                )
            } else {
                // dll 插件体系已随 D4 决策整体移除（R19）：这里只保留声明行的可见性，
                // 不再读 `PnC.toml` —— 那个清单格式属于已删除的 plugin-host。
                let ok = abs.join("PnC.toml").is_file();
                (
                    false,
                    Vec::new(),
                    if ok {
                        "dll 插件已停止支持：请改写为 wasm 组件".to_string()
                    } else {
                        format!("找不到清单：{}", abs.join("PnC.toml").display())
                    },
                )
            };
            ExternalRow {
                index: i,
                kind,
                name: d.display_name(),
                path: d.path.clone(),
                usage: d.usage.clone(),
                resolved: abs.to_string_lossy().to_string(),
                exists,
                tools,
                error,
            }
        })
        .collect()
}

/// 把声明里的路径解析成绝对路径：绝对路径原样，相对路径相对领域目录。
pub fn resolve_external_path(dir: &Path, path: &str) -> PathBuf {
    let p = std::path::Path::new(path.trim());
    if p.is_absolute() {
        return p.to_path_buf();
    }
    dir.join(p)
}

/// 覆盖写 `domain.toml` 的 `[[external]]` 段（其余内容一字不动）。
///
/// 与 [`set_components`] 的取舍不同：`components` 是手写的一段数组，行注释有信息量，
/// 所以精确改写；`[[external]]` 是 UI 加出来的结构（含嵌套表），逐行改反而容易
/// 改坏，整段替换更稳。段落之前的说明性注释保留。
pub fn set_external(domain_toml: &std::path::Path, decls: &[ExternalDecl]) -> Result<(), String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;

    let mut out: Vec<String> = Vec::new();
    let mut in_ext = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            // `[[external]]` 与 `[external.params]` 都算这个段；其它表头结束它
            in_ext = t == "[[external]]" || t.starts_with("[external.");
        }
        if !in_ext {
            out.push(line.to_string());
        }
    }
    while out.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        out.pop();
    }
    if !decls.is_empty() {
        out.push(String::new());
        out.push("# ---------------------------------------------------------------------------".into());
        out.push("# 领域私有外部工具（由领域页维护；不进 plugins/、不进全局注册表）".into());
        out.push("# ---------------------------------------------------------------------------".into());
        for d in decls {
            out.push(String::new());
            out.push("[[external]]".into());
            out.push(format!("kind = \"{}\"", toml_escape(d.kind_norm())));
            out.push(format!("path = \"{}\"", toml_escape(d.path.trim())));
            if !d.name.trim().is_empty() {
                out.push(format!("name = \"{}\"", toml_escape(d.name.trim())));
            }
            if !d.usage.trim().is_empty() {
                out.push(format!("usage = \"{}\"", toml_escape(d.usage.trim())));
            }
            if !d.namespace.trim().is_empty() {
                out.push(format!("namespace = \"{}\"", toml_escape(d.namespace.trim())));
            }
            if !d.risk.trim().is_empty() {
                out.push(format!("risk = \"{}\"", toml_escape(d.risk.trim())));
            }
            if !d.args.is_empty() {
                let args = d
                    .args
                    .iter()
                    .map(|a| format!("\"{}\"", toml_escape(a)))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push(format!("args = [{args}]"));
            }
            if !d.stdin.trim().is_empty() {
                out.push(format!("stdin = \"{}\"", toml_escape(&d.stdin)));
            }
            if !d.params.is_empty() {
                out.push("[external.params]".into());
                for (k, v) in &d.params {
                    out.push(format!("{} = \"{}\"", k, toml_escape(v)));
                }
            }
        }
    }
    out.push(String::new());
    atomic_write(domain_toml, &out.join("\n"))
}

/// 读 `domain.toml` 里 `[[external]]` 的声明原文。
///
/// 与 [`load`] 的区别：不装载、不降级、不探测路径——UI 编辑要基于**文件里写了
/// 什么**。装载会把 dll 时代的声明降级成一条错误，基于装载结果做增删会把邻行
/// 的旁路字段一起冲掉。
pub fn read_external(domain_toml: &Path) -> Result<Vec<ExternalDecl>, String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;
    let file: DomainFile =
        toml::from_str(&text).map_err(|e| format!("解析 {} 失败：{e}", domain_toml.display()))?;
    Ok(file.external)
}

/// 追加一条外部工具声明。
pub fn add_external(domain_toml: &Path, decl: ExternalDecl) -> Result<(), String> {
    let mut list = read_external(domain_toml)?;
    list.push(decl);
    set_external(domain_toml, &list)
}

/// 按下标删一条外部工具声明（越界报错，不静默无事发生）。
pub fn remove_external(domain_toml: &Path, index: usize) -> Result<(), String> {
    let mut list = read_external(domain_toml)?;
    if index >= list.len() {
        return Err(format!("没有第 {} 条扩展声明（共 {} 条）", index + 1, list.len()));
    }
    list.remove(index);
    set_external(domain_toml, &list)
}

/// 整段覆盖写 `domain.toml` 的 `[[kb]]` 段（其余内容一字不动）。
///
/// 与 [`set_external`] 同一取舍：`[[kb]]` 是 UI 整表加出来的结构（一行四个键），
/// 逐行改容易改坏；整段替换更稳。段落之前的说明性注释保留，新表追加在文件末尾。
/// 空数组 = 清空全部知识库声明（只删 `[[kb]]` 块，不碰别的段）。
pub fn set_kb(domain_toml: &std::path::Path, decls: &[KbDecl]) -> Result<(), String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;

    let mut out: Vec<String> = Vec::new();
    let mut in_kb = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            // `[[kb]]` 与 `[kb.xxx]` 都算这个段；其它表头结束它
            in_kb = t == "[[kb]]" || t.starts_with("[kb.");
        }
        if !in_kb {
            out.push(line.to_string());
        }
    }
    while out.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        out.pop();
    }
    if !decls.is_empty() {
        out.push(String::new());
        out.push("# ---------------------------------------------------------------------------".into());
        out.push("# 知识库声明（由领域页「知识管理」维护；读写走 kb 组工具）".into());
        out.push("# ---------------------------------------------------------------------------".into());
        for d in decls {
            out.push(String::new());
            out.push("[[kb]]".into());
            out.push(format!("purpose = \"{}\"", toml_escape(d.purpose.trim())));
            out.push(format!("location = \"{}\"", toml_escape(d.location.trim())));
            let kind = {
                let k = d.kind.trim().to_ascii_lowercase();
                if k.is_empty() { "file".to_string() } else { k }
            };
            out.push(format!("kind = \"{}\"", toml_escape(&kind)));
            out.push(format!("format = \"{}\"", toml_escape(d.format.trim())));
        }
    }
    out.push(String::new());
    atomic_write(domain_toml, &out.join("\n"))
}

/// 读 `domain.toml` 里 `[[kb]]` 的声明原文（不装载、不校验路径）。
pub fn read_kb(domain_toml: &Path) -> Result<Vec<KbDecl>, String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;
    let file: DomainFile =
        toml::from_str(&text).map_err(|e| format!("解析 {} 失败：{e}", domain_toml.display()))?;
    Ok(file.kb)
}

/// 追加一条知识库声明。
pub fn add_kb(domain_toml: &Path, decl: KbDecl) -> Result<(), String> {
    let mut list = read_kb(domain_toml)?;
    list.push(decl);
    set_kb(domain_toml, &list)
}

/// 按下标删一条知识库声明（越界报错，不静默无事发生）。
pub fn remove_kb(domain_toml: &Path, index: usize) -> Result<(), String> {
    let mut list = read_kb(domain_toml)?;
    if index >= list.len() {
        return Err(format!("没有第 {} 条知识库声明（共 {} 条）", index + 1, list.len()));
    }
    list.remove(index);
    set_kb(domain_toml, &list)
}

/// 精确改写 `domain.toml` 里某一段**多行文本**（persona / workflow / constraints）。
///
/// 只动目标键那一段，其余行（含注释、components、[[kb]]）一字不改。
/// 支持三种原写法并统一改写为 `'''…'''`（字面多行，不转义）：
/// - `key = '''…'''`（当前模板）
/// - `key = """…"""`（旧写法）
/// - `key = "单行"`（极短内容）
///
/// 文本里出现 `'''` 时改用 `"""` 并转义，避免定界符冲突。
pub fn set_text_field(
    domain_toml: &std::path::Path,
    key: &str,
    text: &str,
) -> Result<(), String> {
    set_text_fields(domain_toml, &[(key, text)])
}

/// 一次改写多段（UI「保存全部」用）：在同一份文本上依次替换，只写盘一次。
///
/// 分段替换而不是多次 `set_text_field`：避免三次读写 + 三次回读带来的
/// 中途失败（写了两段、第三段失败）导致文件处于半新半旧的状态。
pub fn set_text_fields(domain_toml: &std::path::Path, items: &[(&str, &str)]) -> Result<(), String> {
    for (key, _) in items {
        if !matches!(*key, "persona" | "workflow" | "constraints") {
            return Err(format!("只允许改写 persona / workflow / constraints，收到 {key}"));
        }
    }
    let raw = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;
    let mut text = raw.clone();
    for (key, value) in items {
        text = replace_text_field(&text, key, value)?;
    }
    atomic_write(domain_toml, &text)?;

    // 回读校验：所有被改的段都必须与新值一致
    let pack = load(domain_toml.parent().unwrap_or(domain_toml))?;
    for (key, value) in items {
        let got = match *key {
            "persona" => pack.manifest.persona.clone(),
            "workflow" => pack.workflow.as_ref().map(|w| w.text.clone()).unwrap_or_default(),
            _ => pack.constraints_text.clone().unwrap_or_default(),
        };
        if got.trim() != value.trim() {
            return Err(format!("{key} 写入后回读不一致（可能包含无法写进 TOML 的字符）"));
        }
    }
    Ok(())
}

/// 纯字符串变换：把 `[domain]` 段里 `key` 的值整段替换为 `text`，返回新全文。
fn replace_text_field(raw: &str, key: &str, text: &str) -> Result<String, String> {
    let lines: Vec<&str> = raw.lines().collect();

    // 定位 `key =` 起始行（必须在 [domain] 段内，避免误撞同名子表键）
    let mut start = None;
    let mut in_domain = false;
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim();
        if t.starts_with('[') {
            in_domain = t == "[domain]";
            continue;
        }
        if !in_domain {
            continue;
        }
        if let Some(rest) = t.strip_prefix(key) {
            if rest.trim_start().starts_with('=') {
                start = Some(i);
                break;
            }
        }
    }
    let start = start.ok_or_else(|| format!("domain.toml 的 [domain] 段里找不到 {key}"))?;

    // 判断该赋值的结束行
    let first = lines[start];
    let after_eq = first.split_once('=').map(|(_, v)| v).unwrap_or("");
    let body = after_eq.trim_start();
    let mut end = start;
    if body.starts_with("'''") || body.starts_with("\"\"\"") {
        let delim = if body.starts_with("'''") { "'''" } else { "\"\"\"" };
        // 同一行是否就闭合了（`key = '''单行'''`）
        let tail = &body[3..];
        if !tail.contains(delim) {
            for (j, l) in lines.iter().enumerate().skip(start + 1) {
                if l.contains(delim) {
                    end = j;
                    break;
                }
            }
        }
    }

    // 生成新块：优先字面多行，冲突时用转义多行
    let block: Vec<String> = if !text.contains("'''") {
        let mut v = vec![format!("{key} = '''")];
        v.extend(text.lines().map(str::to_string));
        v.push("'''".to_string());
        v
    } else {
        let esc = text.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"");
        let mut v = vec![format!("{key} = \"\"\"")];
        v.extend(esc.lines().map(str::to_string));
        v.push("\"\"\"".to_string());
        v
    };

    let mut out: Vec<String> = Vec::new();
    out.extend(lines[..start].iter().map(|s| s.to_string()));
    out.extend(block);
    out.extend(lines[end + 1..].iter().map(|s| s.to_string()));

    let mut s = out.join("\n");
    if raw.ends_with('\n') {
        s.push('\n');
    }
    Ok(s)
}

/// 工具面来源声明行（新键 `components`；旧文件里的 `groups` 仍可读）。
fn is_components_line(line: &str) -> bool {
    let t = line.trim_start();
    !t.starts_with('#') && (t.starts_with("components") || t.starts_with("groups"))
}

/// 精确改写 `domain.toml` 的 `components` 数组，**保留原有注释**（组件↔领域绑定）。
///
/// 为什么不整份重写：`domain.toml` 是给人读的文件，头部有大段说明、每个组件后
/// 有用途注释。整份序列化会把这些全抹掉——用户下次打开只会看到一堆键值对。
/// 所以只动 `components = [ ... ]` 那一段：原有项的行注释按 id 复用，新增项给空注释。
/// 旧键 `groups` 会被就地改写成 `components`。
pub fn set_components(domain_toml: &std::path::Path, ids: &[String]) -> Result<(), String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;
    let lines: Vec<&str> = text.lines().collect();

    // 定位 components = [ ... ] 的行区间
    let start = lines
        .iter()
        .position(|l| is_components_line(l) && l.contains('['))
        .ok_or_else(|| "domain.toml 里没有 components 数组".to_string())?;
    let mut end = None;
    for (i, l) in lines.iter().enumerate().skip(start) {
        if l.contains(']') {
            end = Some(i);
            break;
        }
    }
    let end = end.ok_or_else(|| "components 数组没有闭合的 ]".to_string())?;

    // 收集原有注释（组 id → 行尾注释）
    let mut comments: std::collections::BTreeMap<String, String> = Default::default();
    for l in &lines[start..=end] {
        let t = l.trim();
        if !t.starts_with('"') {
            continue;
        }
        if let Some(close) = t[1..].find('"') {
            let id = &t[1..1 + close];
            let tail = &t[1 + close + 1..];
            if let Some(c) = tail.find('#') {
                comments.insert(id.to_string(), tail[c..].trim_end().to_string());
            }
        }
    }

    let indent = lines[start]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect::<String>();
    let body_indent = format!("{indent}    ");

    let mut out: Vec<String> = lines[..start].iter().map(|s| s.to_string()).collect();
    out.push(format!("{indent}components = ["));
    for id in ids {
        let c = comments.get(id).cloned().unwrap_or_default();
        if c.is_empty() {
            out.push(format!("{body_indent}\"{id}\","));
        } else {
            // 注释列对齐到同一列（原来就是这么写的）
            out.push(format!("{body_indent}\"{id}\",{}{c}", " ".repeat(12usize.saturating_sub(id.len()))));
        }
    }
    out.push(format!("{indent}]"));
    out.extend(lines[end + 1..].iter().map(|s| s.to_string()));

    let mut final_text = out.join("\n");
    if text.ends_with('\n') {
        final_text.push('\n');
    }
    std::fs::write(domain_toml, final_text)
        .map_err(|e| format!("写入 {} 失败：{e}", domain_toml.display()))?;
    Ok(())
}

/// 改写 `domain.toml` 的 `skills = [...]`（技能引用）。
///
/// 与 `set_components` 一样走文本级改写而不是 TOML 往返：往返会把用户手写的
/// 大段注释全丢掉，而这个文件的注释承担了"怎么改"的说明书职责。
/// 位置固定在 `components` 数组之后；文件里没有该数组时追加到末尾。
pub fn set_skills(domain_toml: &std::path::Path, names: &[String]) -> Result<(), String> {
    let text = std::fs::read_to_string(domain_toml)
        .map_err(|e| format!("读取 {} 失败：{e}", domain_toml.display()))?;

    // 先摘掉旧的 skills 块（单行或多行）
    let mut kept: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        let t = line.trim_start();
        if !skipping && t.starts_with("skills") && line.contains('[') && !t.starts_with('#') {
            skipping = !line.contains(']');
            continue;
        }
        if skipping {
            if line.contains(']') {
                skipping = false;
            }
            continue;
        }
        kept.push(line.to_string());
    }

    let block = skills_block(names);
    let mut out: Vec<String> = Vec::new();
    let mut inserted = false;
    let mut i = 0;
    while i < kept.len() {
        out.push(kept[i].clone());
        if !inserted && is_components_line(&kept[i]) && kept[i].contains('[') {
            if kept[i].contains(']') {
                out.extend(block.iter().cloned());
                inserted = true;
            } else {
                i += 1;
                while i < kept.len() {
                    out.push(kept[i].clone());
                    if kept[i].contains(']') {
                        break;
                    }
                    i += 1;
                }
                out.extend(block.iter().cloned());
                inserted = true;
            }
        }
        i += 1;
    }
    if !inserted {
        out.extend(block);
    }

    let mut final_text = out.join("\n");
    if text.ends_with('\n') || !final_text.ends_with('\n') {
        final_text.push('\n');
    }
    atomic_write(domain_toml, &final_text)
}

fn skills_block(names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return vec!["skills = []".to_string()];
    }
    let mut v = vec!["skills = [".to_string()];
    for (i, n) in names.iter().enumerate() {
        let comma = if i + 1 == names.len() { "" } else { "," };
        v.push(format!("    \"{}\"{comma}", n.replace('"', "\\\"")));
    }
    v.push("]".to_string());
    v
}

// ---------------------------------------------------------------------------
// 领域 CRUD（自由函数：显式 root，不依赖全局配置，便于上层/测试直接调用）
// ---------------------------------------------------------------------------

/// 领域 id 校验：非空、仅字母数字与 `_` `-` `.`。
///
/// 额外排除 `.` / `..`：它们虽然是"安全字符"，但作为目录名会越出 root
/// （这是系统边界，必须挡住路径穿越）。
fn valid_domain_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("领域 id 不能为空".to_string());
    }
    if id == "." || id == ".." {
        return Err(format!("非法领域 id：{id}（不能是 . 或 ..）"));
    }
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
        return Err(format!("非法领域 id：{id}（只允许字母数字、_、-、.）"));
    }
    Ok(())
}

/// 领域内可读写的四个描述文件（白名单）。
fn valid_domain_file(file: &str) -> Result<(), String> {
    if matches!(file, "domain.toml" | "workflow.md" | "knowledge.md" | "constraints.toml") {
        Ok(())
    } else {
        Err(format!("非法领域文件名：{file}（只允许 domain.toml / workflow.md / knowledge.md / constraints.toml）"))
    }
}

/// 同目录临时文件 + rename：读者只会看到写完的整份内容，不会读到半截文件。
fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), nanos));
    std::fs::write(&tmp, text)
        .map_err(|e| format!("写入临时文件 {} 失败：{e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("原子替换 {} 失败：{e}", path.display())
    })
}

/// 把模板里的 `name = "…"` 行替换成指定名字；找不到就原样返回模板。
fn replace_template_name(template: &str, name: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    let mut done = false;
    let mut lines: Vec<String> = Vec::new();
    for line in template.lines() {
        let trimmed = line.trim_start();
        let key = trimmed.split('=').next().unwrap_or("").trim();
        if !done && key == "name" {
            let indent = &line[..line.len() - trimmed.len()];
            lines.push(format!("{indent}name = \"{escaped}\""));
            done = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !done {
        return template.to_string();
    }
    let mut out = lines.join("\n");
    if template.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// 新建领域：按 `DEFAULT_TEMPLATE` 写四个文件，`domain.toml` 的 name 换成传入值。
/// 目录已存在时报错（绝不覆盖用户已有领域）。
pub fn create_domain(root: &Path, id: &str, name: &str) -> Result<(), String> {
    valid_domain_id(id)?;
    let dir = root.join(id);
    if dir.exists() {
        return Err(format!("领域 {id} 已存在：{}", dir.display()));
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建领域目录 {} 失败：{e}", dir.display()))?;
    for (file, body) in DEFAULT_TEMPLATE {
        let text = match *file {
            "domain.toml" => replace_template_name(body, name),
            _ => (*body).to_string(),
        };
        atomic_write(&dir.join(file), &text)?;
    }
    Ok(())
}

/// 删除领域（递归）；`default` 是模板基底，永远不允许删除。
pub fn remove_domain(root: &Path, id: &str) -> Result<(), String> {
    valid_domain_id(id)?;
    if id == "default" {
        return Err("不允许删除默认领域 default".to_string());
    }
    let dir = root.join(id);
    std::fs::remove_dir_all(&dir)
        .map_err(|e| format!("删除领域目录 {} 失败：{e}", dir.display()))
}

/// 写领域的单个描述文件（白名单校验 + 需要时建目录 + 原子写）。
pub fn write_domain_file(root: &Path, id: &str, file: &str, text: &str) -> Result<(), String> {
    valid_domain_id(id)?;
    valid_domain_file(file)?;
    let dir = root.join(id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建领域目录 {} 失败：{e}", dir.display()))?;
    atomic_write(&dir.join(file), text)
}

/// 读领域的单个描述文件（白名单校验）。文件不存在时报错。
pub fn read_domain_file(root: &Path, id: &str, file: &str) -> Result<String, String> {
    valid_domain_id(id)?;
    valid_domain_file(file)?;
    let path = root.join(id).join(file);
    std::fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))
}

// ---------------------------------------------------------------------------
// 领域概要（≤300 字）
// ---------------------------------------------------------------------------

/// 概要字数上限（界面上的计数器与校验共用这一份口径）。
pub const SUMMARY_MAX_CHARS: usize = 300;

fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
        .replace('\t', " ")
}

/// 写回 `[domain].summary`，**只改这一行**。
///
/// 为什么不用 toml 反序列化再整体重写：`domain.toml` 是用户手写的，
/// 里面有人写的注释与顺序；程序回收一遍会把它们全抹掉，用户下次打开会不认识。
pub fn set_summary(root: &Path, id: &str, summary: &str) -> Result<(), String> {
    valid_domain_id(id)?;
    let s = summary.trim();
    let n = s.chars().count();
    if n > SUMMARY_MAX_CHARS {
        return Err(format!("领域概要不能超过 {SUMMARY_MAX_CHARS} 字（当前 {n} 字）"));
    }
    let path = root.join(id).join("domain.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut in_domain = false;
    let mut done = false;
    let mut domain_at: Option<usize> = None;
    for (i, raw) in lines.iter_mut().enumerate() {
        let t = raw.trim().to_string();
        if t.starts_with('[') {
            in_domain = t == "[domain]";
            if in_domain {
                domain_at = Some(i);
            }
            continue;
        }
        if in_domain && !done {
            let trimmed = raw.trim_start();
            if let Some(rest) = trimmed.strip_prefix("summary") {
                let is_key = rest.trim_start().starts_with('=');
                if is_key {
                    let indent_len = raw.len() - trimmed.len();
                    let indent = &raw[..indent_len];
                    *raw = format!("{indent}summary = \"{}\"", toml_escape(s));
                    done = true;
                }
            }
        }
    }
    if !done {
        let Some(at) = domain_at else {
            return Err(format!("{} 里没有 [domain] 段落，无法写入概要", path.display()));
        };
        lines.insert(at + 1, format!("summary = \"{}\"", toml_escape(s)));
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    atomic_write(&path, &out)?;
    // 写完立刻回读校验：概要里带引号/反斜杠时，写坏了要当场知道
    let back = load(&root.join(id))?;
    if back.manifest.summary.trim() != s {
        return Err("概要写入后回读不一致（可能包含无法直接写进 TOML 的字符）".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// AI 生成领域配置
// ---------------------------------------------------------------------------

/// 生成配置时给模型的输出（单文件）。
///
/// 只生成 `domain.toml`：persona / workflow / constraints 三段自然语言 + 元信息。
/// `[[kb]]` 与 `components`/`params` 不由模型生成——前者是外部数据的登记（用户按实际库填写），
/// 后者由系统按选定组与技能自动写入。
pub const GEN_FILES: [&str; 1] = ["domain.toml"];

/// 生成规范：首次启动物化到 `data/domain_gen/SPEC.md`，之后以磁盘为准。
///
/// 规范与提示词分离的理由：格式细节会随解析器变化，写死在代码里就得改代码；
/// 放到数据目录后，用户能自己补充"本行业该怎么写"，而不必等发版。
/// 生成规范的版本号。格式一改就 +1：旧版规范会被自动迁移（.bak 备份后覆盖），
/// 否则模型会按旧格式生成（例如把 `workflow` 写成 `"workflow.md"` 路径）。
pub const GEN_SPEC_VERSION: u32 = 2;

/// 规范里的版本标记行（模型能读到，但不影响正文理解）。
pub const GEN_SPEC_VERSION_MARK: &str = "<!-- spec-version: 2 -->";

pub const GEN_SPEC_TEMPLATE: &str = r#"<!-- spec-version: 2 -->
# 领域配置生成规范

本文件是**生成规范**，不是范文。生成器按它产出一份 `domain.toml`。
`[[kb]]`（知识库声明）不参与生成——那是外部数据的登记，由用户在领域页按实际数据源填写。

## 通用要求

- 所有内容围绕「领域概要」里的对象、动作、交付物展开，禁止写成通用助手。
- 不允许出现占位符（TODO、待补充、示例文本）。
- 专有名词按概要原样保留；中文用简体。
- 三段自然语言互不重复：persona=是谁，workflow=怎么干，constraints=不许干什么。

## 文件结构

```toml
[domain]
id = "…"                # 必须与给定值一致，不能改
name = "…"
version = "1.0.0"
kind = "general"        # general（无固定流程）/ pack（有固定阶段）
description = "…"       # 适用场景与边界
summary = "…"           # 一句话定位，≤300 字

persona = '''…'''       # 你是谁与判断立场，≤800 字
workflow = '''…'''      # 业务流程 + 工具用法
constraints = '''…'''   # 业务红线

components = ["…"]      # 必须与给定值一致
skills = []

[params]
allow_high_risk = true
max_tool_rounds = 24
```

## 1. persona

写"你是谁、按什么立场判断"，不写工作流程，不写"你是专家"这类自我标榜。
用可验证的行为要求替代形容词。

## 2. workflow

用途：业务流程，原样注入 system prompt。必须写清四件事：
1. **目标**——这个领域的任务要以什么终态为准。
2. **工序**——步骤顺序；有分支/风险时先出计划。
3. **验收标准**——怎么判断做完了（可验证的判定）。
4. **交付内容**——交付物是什么、放哪里。
另需写明**工具使用次序**（优先领域工具 → 系统命令 → 脚本）。

用 `##` 分节；不写"能做什么"（能力由 components 决定）。
不要重复 constraints 的红线——那里是禁止项，这里是流程。

## 3. constraints

用途：业务红线，注入 system prompt，靠模型遵守。

- 用自然语言逐条列（`- …`），不写 TOML 结构。
- 只写需要**语义判断**的禁止项；破坏性命令、凭据外传、系统配置、个人文件批量
  这类通用安全底线由基座内置程序拦截，**不要重复写**。
- 每条说清"禁止什么 + 该怎么做"。

## 4. 不生成的部分

- `[[kb]]`：用户按实际数据源登记（用途/路径/类型/格式样例）。
- `components` / `skills`：必须沿用给定值，不要新增或删除。
"#;

/// 生成规范文件路径。
pub fn gen_spec_path(data_root: &Path) -> PathBuf {
    data_root.join("domain_gen").join("SPEC.md")
}

/// 确保生成规范是**当前版本**。
///
/// 版本不一致（含无版本标记的旧文件）⇒ 备份 `.bak` 后覆盖。
/// 为什么不再"存在就不动"：旧规范描述的是三文件格式，模型照它生成会把
/// `workflow` 写成 `"workflow.md"` 路径——生成的领域直接不能用。
/// 规范格式一改就必须迁移，用户的自定义内容可从 `.bak` 取回。
pub fn ensure_gen_spec(data_root: &Path) -> Result<PathBuf, String> {
    let p = gen_spec_path(data_root);
    let need_write = match std::fs::read_to_string(&p) {
        Ok(existing) => !existing.contains(GEN_SPEC_VERSION_MARK),
        Err(_) => true,
    };
    if !need_write {
        return Ok(p);
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)
            .map_err(|e| format!("创建生成规范目录 {} 失败：{e}", d.display()))?;
    }
    if p.is_file() {
        let bak = p.with_extension("md.bak");
        let _ = std::fs::copy(&p, &bak);
    }
    atomic_write(&p, GEN_SPEC_TEMPLATE)?;
    Ok(p)
}

/// 磁盘上这份规范是不是当前版本（不是 ⇒ 生成的格式可能不对，UI 应提示）。
pub fn gen_spec_is_current(data_root: &Path) -> bool {
    std::fs::read_to_string(gen_spec_path(data_root))
        .map(|t| t.contains(GEN_SPEC_VERSION_MARK))
        .unwrap_or(false)
}

/// 读生成规范；缺失时回落内置模板（不因为一个文件丢了就没法生成）。
pub fn gen_spec_text(data_root: &Path) -> String {
    // 先确保版本正确：旧规范会让模型按三文件格式生成，必须迁移
    let _ = ensure_gen_spec(data_root);
    std::fs::read_to_string(gen_spec_path(data_root))
        .unwrap_or_else(|_| GEN_SPEC_TEMPLATE.to_string())
}

/// 生成结果报告（toast 与日志共用）。
#[derive(Debug, Clone, Default)]
pub struct GenReport {
    pub files: Vec<String>,
    /// 约束总条数
    pub rules: usize,
    /// 能编译成 guard 的条数（must + 至少一个判定条件）
    pub enforceable: usize,
    pub warnings: Vec<String>,
}

impl GenReport {
    pub fn describe(&self) -> String {
        let mut s = format!(
            "已生成并替换：{}（原文件备份为 .bak）",
            self.files.join("、")
        );
        if self.rules > 0 {
            s.push_str(&format!(
                "；红线 {} 条，其中可执行 {} 条",
                self.rules, self.enforceable
            ));
            if self.enforceable == 0 {
                s.push_str("（没有一条能拦人：must 缺少 tools / min_risk / target_contains）");
            }
        }
        if !self.warnings.is_empty() {
            s.push_str(&format!("；提示：{}", self.warnings.join("；")));
        }
        s
    }
}

/// 生成提示词：system = 硬规则 + 生成规范，user = 概要 + 必须保留的标识。
///
/// **刻意不注入现有文件原文**。旧版把整份 `domain.toml`（含 persona、summary）
/// 塞进 user，模型最省力的做法就是"照着改几个词"，于是每个领域生成出来都像
/// 通用领域。现在只给 id / components 这类**不能变**的标识，内容必须从概要重新长出来；
/// 格式则来自 `data/domain_gen/SPEC.md`（可改，不写死在代码里）。
pub fn gen_prompt(pack: &DomainPack, summary: &str, spec: &str) -> (String, String) {
    let system = format!(
        "你是领域配置生成器。只输出一个 JSON 对象，不要解释、不要 Markdown 代码围栏。\n\
JSON 的键固定为 {}，值都是文件的完整文本。\n\
必须保留给出的 [domain].id 与 components 声明，其余字段按概要重写。\n\
所有内容必须围绕概要里的对象、动作、交付物展开；禁止输出与领域无关的通用助手话术。\n\
禁止照抄下方规范里的示例文字，只借鉴字段结构。\n\
不要生成 [[kb]] 段（由用户在领域页按实际数据源登记）。\n\n\
【生成规范】\n{spec}",
        GEN_FILES.join("、")
    );

    let mut user = String::new();
    user.push_str(&format!("【领域概要】\n{}\n\n", summary.trim()));
    user.push_str(&format!(
        "【id / 名称 / 类型（不可改）】\nid = {}\nname = {}\nkind = {}\n\n",
        pack.manifest.id, pack.manifest.name, pack.manifest.kind
    ));
    user.push_str(&format!(
        "【必须保留的组件引用】\n{}\n\n",
        if pack.manifest.components.is_empty() {
            "（无）".to_string()
        } else {
            pack.manifest.components.join(", ")
        }
    ));
    user.push_str(&format!(
        "【技能引用】\n{}\n\n",
        if pack.manifest.skills.is_empty() {
            "[]（该领域当前没有引用技能）".to_string()
        } else {
            format!("{:?}", pack.manifest.skills)
        }
    ));
    user.push_str(
        "【硬要求】\n\
1. domain.toml 必须是完整可用内容，不留占位符与 TODO。\n\
2. id / components / skills 与上面给的一致。\n\
3. persona / workflow / constraints 三段都必须写，且互不重复：\n\
   persona = 你是谁与判断立场；workflow = 业务流程与工具用法；constraints = 业务红线。\n\
4. 三段都用 TOML 多行字面字符串（'''…'''）包住，便于人读与后续编辑。\n",
    );
    (system, user)
}

/// 从模型回复里抠出 JSON 对象（容忍 ```json 围栏与前后废话）。
pub fn extract_json_object(raw: &str) -> Result<serde_json::Value, String> {
    let t = raw.trim();
    let start = t.find('{').ok_or_else(|| "模型回复里没有 JSON 对象".to_string())?;
    let end = t.rfind('}').ok_or_else(|| "模型回复里的 JSON 不完整".to_string())?;
    if end <= start {
        return Err("模型回复里的 JSON 不完整".into());
    }
    serde_json::from_str(&t[start..=end]).map_err(|e| format!("解析模型输出失败：{e}"))
}

/// 从模型生成的 payload 里取出三段正文（**不落盘**）。
///
/// UI 的使用方式变了：生成结果先填进三个编辑框，由用户确认后点「保存三段」。
/// 所以这里只解析校验，不写文件——写盘统一走 [`set_text_fields`]。
pub fn parse_generated_texts(
    payload: &serde_json::Value,
) -> Result<(String, String, String), String> {
    let text = payload
        .get("domain.toml")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "模型输出缺少 domain.toml".to_string())?;
    let v: toml::Value =
        toml::from_str(text).map_err(|e| format!("生成的 domain.toml 不是合法 TOML：{e}"))?;
    let d = v
        .get("domain")
        .and_then(|x| x.as_table())
        .ok_or_else(|| "生成的 domain.toml 缺少 [domain] 段".to_string())?;
    let get = |k: &str| {
        d.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (persona, workflow, constraints) = (get("persona"), get("workflow"), get("constraints"));
    for (name, val) in [
        ("persona", &persona),
        ("workflow", &workflow),
        ("constraints", &constraints),
    ] {
        if val.is_empty() {
            return Err(format!("生成结果缺少 {name}（三段都必须有内容）"));
        }
        // 旧版三文件规范会让模型写 `workflow = "workflow.md"`：这是路径不是正文。
        // 直接填进编辑框会把文件名当内容保存，必须显式拒绝并提示换规范。
        if is_doc_path(val) {
            return Err(format!(
                "生成结果里 {name} = \"{val}\"，这是旧版三文件格式（路径而非正文）。\
                 删除 data/domain_gen/SPEC.md 后重试，或点「生成规范」刷新到当前版本。"
            ));
        }
    }
    Ok((persona, workflow, constraints))
}

/// 生成结果落盘：先 `.bak` 备份，全写完后重新装载校验，失败则回滚。
///
/// 回滚是必要的：四个文件互相引用（domain.toml 指向另外三个），
/// 只有三个写成功就返回错误，会让领域处于"说得好好的但打不开"的状态。
pub fn apply_generated(dir: &Path, payload: &serde_json::Value) -> Result<GenReport, String> {
    let Some(obj) = payload.as_object() else {
        return Err("模型输出不是 JSON 对象".into());
    };
    let mut pending: Vec<(&str, String)> = Vec::new();
    for f in GEN_FILES {
        let v = obj
            .get(f)
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("模型输出缺少 {f}（或内容为空）"))?;
        pending.push((f, v.to_string()));
    }

    // 写之前先结构校验：坏结果不该落盘再回滚，白折腾一次磁盘
    let mut report = GenReport {
        files: pending.iter().map(|(f, _)| f.to_string()).collect(),
        ..Default::default()
    };
    for (f, text) in &pending {
        let warn = match *f {
            "domain.toml" => check_domain_toml(text, dir)?,
            _ => None,
        };
        if let Some(w) = warn {
            report.warnings.push(w);
        }
    }

    // 备份：同名 .bak 覆盖写（只保留最近一次，避免堆一堆看不懂的副本）
    let mut backups: Vec<(&str, Option<String>)> = Vec::new();
    for (f, _) in &pending {
        let p = dir.join(f);
        let old = std::fs::read_to_string(&p).ok();
        if let Some(text) = &old {
            atomic_write(&dir.join(format!("{f}.bak")), text)?;
        }
        backups.push((f, old));
    }

    for (f, text) in &pending {
        atomic_write(&dir.join(f), text)?;
    }

    // 落盘后再整体装载一次：单文件合法不等于组合起来能装载
    // （workflow / knowledge 路径写错时只有这一步能发现）
    match load(dir) {
        Ok(pack) => {
            let dir_id = dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !dir_id.is_empty() && pack.manifest.id != dir_id {
                let e = format!(
                    "生成结果里 [domain].id = {}，与目录名 {} 不一致，已回滚",
                    pack.manifest.id, dir_id
                );
                rollback(dir, &backups)?;
                return Err(e);
            }
        }
        Err(e) => {
            rollback(dir, &backups)?;
            return Err(format!("生成的配置无法装载（{e}），已回滚"));
        }
    }
    Ok(report)
}

/// 校验生成的 `domain.toml`：可解析、id 非空、components 是字符串数组。
///
/// 返回 `Some(提示)` 表示合法但值得提醒（例如组件引用被清空 → 工具面会变成全集）。
fn check_domain_toml(text: &str, dir: &Path) -> Result<Option<String>, String> {
    let v: toml::Value =
        toml::from_str(text).map_err(|e| format!("domain.toml 不是合法 TOML：{e}"))?;
    let d = v
        .get("domain")
        .and_then(|x| x.as_table())
        .ok_or_else(|| "domain.toml 缺少 [domain] 段".to_string())?;
    if d.get("id").and_then(|x| x.as_str()).unwrap_or("").trim().is_empty() {
        return Err("domain.toml 的 [domain].id 为空".into());
    }
    // 三段自然语言必须都写：缺哪段都会让模型丢一类信息（谁/怎么干/不许干什么）
    for (key, label) in [("persona", "角色"), ("workflow", "工作范式"), ("constraints", "业务红线")] {
        let v = d.get(key).and_then(|x| x.as_str()).unwrap_or("").trim();
        if v.is_empty() {
            return Err(format!("domain.toml 缺少 {key}（{label}），三段都必须写"));
        }
        // 内嵌文本不能是文件名——那是旧格式，生成结果不该再产出
        if is_doc_path(v) {
            return Err(format!(
                "domain.toml 的 {key} 看起来是文件名（{v}），单文件格式应内嵌正文"
            ));
        }
    }
    // 新键 components 优先，旧键 groups 兼容
    let read_ids = |d: &toml::value::Table| -> Vec<String> {
        d.get("components")
            .or_else(|| d.get("groups"))
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let components = read_ids(d);
    // 原有声明非空、生成结果却清空 ⇒ 工具面会从"收窄"退回"全集"，必须提示
    let old_components = std::fs::read_to_string(dir.join("domain.toml"))
        .ok()
        .and_then(|t| toml::from_str::<toml::Value>(&t).ok())
        .and_then(|v| v.get("domain").and_then(|d| d.as_table()).map(read_ids))
        .map(|v| v.len())
        .unwrap_or(0);
    if old_components > 0 && components.is_empty() {
        return Ok(Some(
            "生成的 components 为空（原来非空）：工具面会变成全部能力，不再收敛".into(),
        ));
    }
    Ok(None)
}

fn rollback(dir: &Path, backups: &[(&str, Option<String>)]) -> Result<(), String> {
    for (f, old) in backups {
        match old {
            Some(text) => atomic_write(&dir.join(f), text)?,
            None => {
                let _ = std::fs::remove_file(dir.join(f));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_domains() -> PathBuf {
        // crates/wpa-engine → 项目根
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(|p| p.join("domains"))
            .expect("定位项目根失败")
    }

    #[test]
    fn front_matter_splits_and_defaults() {
        let raw = "---\nid: x\ninject: on_keyword\nbudget_chars: 120\npriority: [1, 3, 5]\n---\n# 正文\n内容\n";
        let (meta, body) = split_front_matter(raw);
        assert_eq!(meta_get(&meta, "inject").as_deref(), Some("on_keyword"));
        assert!(body.contains("# 正文"));
        let w = parse_workflow(raw);
        assert_eq!(w.inject, "on_keyword");
        assert_eq!(w.budget_chars, 120);
        assert_eq!(w.priority, vec![1, 3, 5]);
        assert!(!w.text.contains("budget_chars"));
    }

    #[test]
    fn no_front_matter_keeps_whole_body() {
        let raw = "# 直接正文\n没有 front matter\n";
        let (meta, body) = split_front_matter(raw);
        assert!(meta.is_empty());
        assert_eq!(body, raw);
        let w = parse_workflow(raw);
        assert_eq!(w.inject, "always");
        assert!(w.text.contains("没有 front matter"));
    }

    #[test]
    fn unclosed_front_matter_falls_back_to_body() {
        // 少写一个 `---` 时不能把内容全吞掉
        let raw = "---\ninject: always\n# 正文\n";
        let (meta, body) = split_front_matter(raw);
        assert!(meta.is_empty(), "未闭合应整体视为正文");
        assert_eq!(body, raw);
    }

    #[test]
    fn workflow_fitted_respects_budget() {
        let w = WorkflowSection {
            inject: "always".into(),
            budget_chars: 10,
            priority: vec![],
            text: "一二三四五六七八九十十一".into(),
        };
        let s = w.fitted(0);
        assert!(s.starts_with("一二三四五六七八九十"));
        assert!(!s.contains("十一"), "超出预算的尾部不应出现：{s}");
        assert!(s.contains("kb.search"));
        // 预算足够时原样返回
        assert_eq!(w.fitted(1000), w.text);
    }

    #[test]
    fn loads_default_domain() {
        let root = repo_domains();
        if !root.join("default/domain.toml").is_file() {
            return; // 独立拷贝时可能没有 domains/
        }
        let pack = load(&root.join("default")).expect("默认领域应可装载");
        assert_eq!(pack.manifest.id, "default");
        assert!(!pack.manifest.name.is_empty());
        assert!(pack.persona().is_some(), "默认领域必须带角色设定");
        let w = pack.workflow.as_ref().expect("默认领域必须有工作范式");
        assert!(w.text.len() > 200, "工作范式不该是空壳");
        assert!(pack.constraints_text.is_some(), "默认领域应有业务红线段");
        assert!(!pack.manifest.components.is_empty(), "默认领域应声明组件来源");
        let sec = pack.workflow_section().unwrap();
        assert!(sec.starts_with("## 工作范式"));
        let cs = pack.constraints_section().unwrap();
        assert!(cs.starts_with("## 业务红线"));
    }

    #[test]
    fn lists_domains_with_active_flag() {
        let root = repo_domains();
        if !root.is_dir() {
            return;
        }
        let rows = list(&root, "default");
        assert!(rows.iter().any(|r| r.id == "default" && r.active && r.error.is_none()));
    }

    #[test]
    fn missing_domain_degrades_with_warning() {
        let mut cfg = AppConfig::default();
        cfg.domain.active = "no-such-domain".into();
        cfg.domain.dir = Some("/definitely/not/here".into());
        let (pack, warns) = load_active(&cfg);
        assert!(pack.is_none());
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("已降级"));
    }

    #[test]
    fn default_missing_is_not_an_error() {
        let mut cfg = AppConfig::default();
        cfg.domain.dir = Some("/definitely/not/here".into());
        let (pack, warns) = load_active(&cfg);
        assert!(pack.is_none());
        assert!(warns.is_empty(), "默认领域缺失是合法的纯基座模式");
    }

    #[test]
    fn ensure_default_writes_template_once_then_loads() {
        let tmp = std::env::temp_dir().join(format!("wpa_domain_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let written = ensure_default(&tmp).expect("应能写出模板");
        assert_eq!(written.len(), DEFAULT_TEMPLATE.len(), "{written:?}");
        // 第二次不该再写（也绝不能覆盖）
        let again = ensure_default(&tmp).expect("重复调用应成功");
        assert!(again.is_empty(), "已存在时不应重写：{again:?}");
        // 写出来的东西必须是**可装载的真领域**，否则模板等于骗人
        let pack = load(&tmp.join("default")).expect("模板应能装载");
        assert_eq!(pack.manifest.id, "default");
        assert!(pack.persona().is_some());
        assert!(pack.workflow.is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_default_never_overwrites_user_edit() {
        let tmp = std::env::temp_dir().join(format!("wpa_domain_e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        ensure_default(&tmp).expect("首次写出");
        // 单文件时代的用户改动就写在 domain.toml 里：ensure_default 绝不能覆盖它
        let p = tmp.join("default/domain.toml");
        let mut text = std::fs::read_to_string(&p).unwrap();
        text.push_str("\n# 我自己改的\n");
        std::fs::write(&p, text).unwrap();
        ensure_default(&tmp).expect("重复调用");
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains("我自己改的"), "用户改动被覆盖了：{after}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 统计真正的 `[[kb]]` 表头行（模板注释里的示例不算）。
    fn kb_headers(text: &str) -> usize {
        text.lines().filter(|l| l.trim() == "[[kb]]").count()
    }

    fn test_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wpa_domain_crud_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn domain_crud_roundtrip() {
        let root = test_root("roundtrip");
        create_domain(&root, "my-domain.v2", "我的领域").unwrap();
        let dir = root.join("my-domain.v2");
        for (f, _) in DEFAULT_TEMPLATE {
            assert!(dir.join(f).is_file(), "{f} 应写出");
        }
        let manifest = read_domain_file(&root, "my-domain.v2", "domain.toml").unwrap();
        assert!(manifest.contains("name = \"我的领域\""));
        assert!(!manifest.contains("name = \"通用对话\""));
        // 写出的领域应能真正装载（name 替换没破坏 TOML）
        let pack = load(&dir).unwrap();
        assert_eq!(pack.manifest.name, "我的领域");
        assert_eq!(pack.manifest.id, "default", "模板 id 保持不变");

        // 覆盖写 + 读回（原子写路径）
        let wf = "---\ninject: manual\n---\n新流程\n";
        write_domain_file(&root, "my-domain.v2", "workflow.md", wf).unwrap();
        assert_eq!(read_domain_file(&root, "my-domain.v2", "workflow.md").unwrap(), wf);

        // 重复创建报错，且不改动已有内容
        assert!(create_domain(&root, "my-domain.v2", "另一个名字").is_err());
        assert_eq!(read_domain_file(&root, "my-domain.v2", "workflow.md").unwrap(), wf);

        remove_domain(&root, "my-domain.v2").unwrap();
        assert!(!dir.exists());
        assert!(remove_domain(&root, "my-domain.v2").is_err(), "删除不存在的领域应报错");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn domain_rejects_unsafe_ids_and_files() {
        let root = test_root("unsafe");
        for bad in ["", ".", "..", "a/b", "a\\b", "../evil", "中文"] {
            assert!(create_domain(&root, bad, "x").is_err(), "id {bad:?} 应被拒绝");
            assert!(write_domain_file(&root, bad, "domain.toml", "x").is_err());
            assert!(read_domain_file(&root, bad, "domain.toml").is_err());
        }
        create_domain(&root, "safe", "安全").unwrap();
        assert!(write_domain_file(&root, "safe", "evil.toml", "x").is_err());
        assert!(read_domain_file(&root, "safe", "../domain.toml").is_err());
        assert!(read_domain_file(&root, "safe", "missing.md").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_domain_cannot_be_removed() {
        let root = test_root("default");
        create_domain(&root, "default", "自定义名").unwrap();
        assert!(remove_domain(&root, "default").is_err());
        assert!(root.join("default/domain.toml").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn summary_write_keeps_comments_and_caps_length() {
        let root = test_root("summary");
        create_domain(&root, "sec", "安全").unwrap();
        // 加一行用户注释，验证写概要不会重排/抹掉其他行
        let p = root.join("sec/domain.toml");
        let mut text = std::fs::read_to_string(&p).unwrap();
        text.insert_str(0, "# 用户手写注释\n");
        std::fs::write(&p, &text).unwrap();

        set_summary(&root, "sec", "做漏洞信息整理与复盘").unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.starts_with("# 用户手写注释"), "注释必须保留");
        assert!(after.contains("summary = \"做漏洞信息整理与复盘\""));
        assert_eq!(load(&root.join("sec")).unwrap().manifest.summary, "做漏洞信息整理与复盘");

        // 引号 / 换行必须被转义后仍能回读到原值
        set_summary(&root, "sec", "带\"引号\"与换行\n第二行").unwrap();
        assert_eq!(load(&root.join("sec")).unwrap().manifest.summary, "带\"引号\"与换行\n第二行");

        let long: String = "字".repeat(SUMMARY_MAX_CHARS + 1);
        assert!(set_summary(&root, "sec", &long).is_err(), "超过 300 字必须拒绝");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kb_rows_resolve_both_location_forms() {
        let root = test_root("kbrows");
        create_domain(&root, "sec", "安全").unwrap();
        std::fs::write(root.join("sec/vuln.csv"), "cve,name\n1,a\n2,b\n").unwrap();
        let dir = root.join("sec");
        let rows = kb_rows(
            &dir,
            &[
                KbDecl { kind: "csv".into(), location: "vuln.csv".into(), purpose: "漏洞".into(), format: "cve,name".into() },
                KbDecl { kind: "csv".into(), location: "domains/sec/vuln.csv".into(), purpose: "同上".into(), format: String::new() },
                KbDecl { kind: "sqlite".into(), location: "nope.db".into(), purpose: "缺文件".into(), format: String::new() },
            ],
        );
        assert_eq!(rows[0].entries, 2, "相对领域目录要能解析");
        assert_eq!(rows[1].entries, 2, "domains/ 前缀要按数据根解析");
        assert_eq!(rows[0].label, "csv 数据");
        assert!(!rows[2].error.is_empty(), "缺失的库要给出原因而不是静默 0 条");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn generated_payload_is_validated_and_rolled_back() {
        let root = test_root("gen");
        create_domain(&root, "sec", "安全").unwrap();
        let dir = root.join("sec");
        let before = std::fs::read_to_string(dir.join("domain.toml")).unwrap();

        // 缺文件 → 报错且不动盘
        let bad = serde_json::json!({ "domain.toml": "x" });
        assert!(apply_generated(&dir, &bad).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("domain.toml")).unwrap(), before);

        // 生成的 toml 语法坏了 → 回滚到原内容
        let broken = serde_json::json!({ "domain.toml": "[domain\nid = " });
        assert!(apply_generated(&dir, &broken).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("domain.toml")).unwrap(), before, "必须回滚");

        // 缺三段自然语言 → 必须被拒（否则模型丢信息，领域照样装载成功但没内容）
        let missing = serde_json::json!({
            "domain.toml": "[domain]\nid = \"sec\"\nname = \"安全\"\nkind = \"pack\"\ngroups = [\"file\"]\n"
        });
        let err = apply_generated(&dir, &missing).unwrap_err();
        assert!(err.contains("persona"), "错误必须点名字段：{err}");
        assert_eq!(std::fs::read_to_string(dir.join("domain.toml")).unwrap(), before, "必须回滚");

        // 合法单文件 → 写入成功、留 .bak
        let ok = serde_json::json!({
            "domain.toml": "[domain]\nid = \"sec\"\nname = \"安全\"\nkind = \"pack\"\nsummary = \"新概要\"\ngroups = [\"file\"]\npersona = '''你是安全专家。'''\nworkflow = '''## 步骤\n1. 收集'''\nconstraints = '''- 不要删用户数据'''\n\n[params]\nallow_high_risk = true\nmax_tool_rounds = 0\n"
        });
        let rep = apply_generated(&dir, &ok).unwrap();
        assert_eq!(rep.files.len(), 1);
        assert!(dir.join("domain.toml.bak").is_file(), "原文件必须留 .bak");
        let pack = load(&dir).unwrap();
        assert_eq!(pack.manifest.summary, "新概要");
        assert!(pack.workflow.is_some(), "内嵌 workflow 要能装载");
        assert!(pack.constraints_text.is_some(), "内嵌 constraints 要能装载");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_kb_replaces_whole_block_and_keeps_rest() {
        let root = test_root("setkb");
        create_domain(&root, "sec", "安全").unwrap();
        let file = root.join("sec").join("domain.toml");
        let before = std::fs::read_to_string(&file).unwrap();
        // 记录不属于 kb 的关键内容，验证整段替换不会误伤
        assert!(before.contains("[domain]"));
        assert!(before.contains("components = ["));

        let decls = vec![
            KbDecl {
                purpose: "漏洞库".into(),
                location: "db/cve.db".into(),
                kind: "sqlite".into(),
                format: "id,title,cve_id,context".into(),
            },
            KbDecl {
                purpose: "词表".into(),
                location: "kb/dict.csv".into(),
                kind: "csv".into(),
                format: String::new(),
            },
        ];
        set_kb(&file, &decls).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        // 只数**表头行**：模板注释里也有 `[[kb]]` 示例
        assert_eq!(kb_headers(&text), 2, "{text}");
        assert!(text.contains("purpose = \"漏洞库\""));
        assert!(text.contains("format = \"id,title,cve_id,context\""));
        assert!(text.contains("[domain]") && text.contains("components = ["), "其它段必须原样保留");

        let pack = load(&root.join("sec")).unwrap();
        assert_eq!(pack.kb.len(), 2);
        assert_eq!(pack.kb[0].location, "db/cve.db");
        assert_eq!(pack.kb[1].kind, "csv");

        // 再写一次：替换而非追加；内容变了条数就对
        set_kb(&file, &decls[..1]).unwrap();
        let t2 = std::fs::read_to_string(&file).unwrap();
        assert_eq!(kb_headers(&t2), 1, "{t2}");
        assert_eq!(load(&root.join("sec")).unwrap().kb.len(), 1);

        // 空数组 = 清空全部声明，但不动 domain 主体
        set_kb(&file, &[]).unwrap();
        let t3 = std::fs::read_to_string(&file).unwrap();
        assert_eq!(kb_headers(&t3), 0, "{t3}");
        assert!(t3.contains("[domain]"));
        assert!(load(&root.join("sec")).unwrap().kb.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 增删走「读→改一条→整段写回」：追加不能丢已有的，删一条不能碰别的段。
    #[test]
    fn add_and_remove_kb_roundtrip() {
        let root = test_root("kbcrud");
        create_domain(&root, "sec", "安全").unwrap();
        let file = root.join("sec").join("domain.toml");

        add_kb(
            &file,
            KbDecl {
                purpose: "漏洞库".into(),
                location: "db/cve.db".into(),
                kind: "sqlite".into(),
                ..Default::default()
            },
        )
        .unwrap();
        add_kb(
            &file,
            KbDecl {
                purpose: "词表".into(),
                location: "kb/dict.csv".into(),
                kind: "csv".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let list = read_kb(&file).unwrap();
        assert_eq!(list.len(), 2, "两次追加都该在：{list:?}");
        assert_eq!(list[1].purpose, "词表");

        // 删第 0 条：剩下那条原样，顺序即文件顺序
        remove_kb(&file, 0).unwrap();
        let list = read_kb(&file).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].location, "kb/dict.csv");

        // 越界要报错，不能"删了个寂寞"
        assert!(remove_kb(&file, 5).is_err(), "越界必须报错");

        // 删光后其它段还在
        remove_kb(&file, 0).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(kb_headers(&text), 0);
        assert!(text.contains("[domain]") && text.contains("components = ["));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 外部工具声明同样走「读→改→写」，且删除后 `[domain]` 段不受影响。
    #[test]
    fn add_and_remove_external_roundtrip() {
        let root = test_root("extcrud");
        create_domain(&root, "sec", "安全").unwrap();
        let file = root.join("sec").join("domain.toml");
        add_external(&file, exe_decl()).unwrap();
        assert_eq!(read_external(&file).unwrap().len(), 1);
        remove_external(&file, 0).unwrap();
        assert!(read_external(&file).unwrap().is_empty());
        assert!(std::fs::read_to_string(&file).unwrap().contains("[domain]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_text_field_replaces_one_section_only() {
        let root = test_root("settext");
        create_domain(&root, "sec", "安全").unwrap();
        let file = root.join("sec").join("domain.toml");

        set_text_field(&file, "persona", "新的角色\n第二行").unwrap();
        let pack = load(&root.join("sec")).unwrap();
        assert!(pack.manifest.persona.contains("新的角色"), "{:?}", pack.manifest.persona);
        assert!(pack.workflow.is_some(), "改 persona 不该动 workflow");
        assert!(pack.constraints_text.is_some(), "改 persona 不该动 constraints");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("components = ["), "其它段必须原样保留");
        assert_eq!(text.matches("persona = '''").count(), 1, "不能重复插入");

        set_text_field(&file, "constraints", "- 新的业务红线").unwrap();
        let pack = load(&root.join("sec")).unwrap();
        assert_eq!(pack.constraints_text.as_deref().map(str::trim), Some("- 新的业务红线"));

        set_text_field(&file, "workflow", "## 新流程\n1. 第一步").unwrap();
        let pack = load(&root.join("sec")).unwrap();
        assert!(pack.workflow.as_ref().unwrap().text.contains("新流程"));

        // 只允许三段：groups / kb 等不能走这条路
        assert!(set_text_field(&file, "groups", "x").is_err());
        assert!(std::fs::read_to_string(&file).unwrap().contains("persona = '''"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_skills_replaces_block_without_duplicating() {
        let root = test_root("setskills");
        create_domain(&root, "sec", "安全").unwrap();
        let file = root.join("sec").join("domain.toml");

        set_skills(&file, &["pdf-extract".into(), "ocr".into()]).unwrap();
        let t = std::fs::read_to_string(&file).unwrap();
        assert!(t.contains("skills = ["), "{t}");
        assert!(t.contains("\"pdf-extract\""));
        assert_eq!(
            load(&root.join("sec")).unwrap().manifest.skills,
            vec!["pdf-extract", "ocr"]
        );

        // 再写一次：必须替换而不是追加第二个 skills 块
        set_skills(&file, &["ocr".into()]).unwrap();
        let t2 = std::fs::read_to_string(&file).unwrap();
        assert_eq!(t2.matches("skills = [").count(), 1, "{t2}");
        assert_eq!(load(&root.join("sec")).unwrap().manifest.skills, vec!["ocr"]);

        // 清空 → 显式空数组，语义是"一个技能都不引用"
        set_skills(&file, &[]).unwrap();
        assert!(load(&root.join("sec")).unwrap().manifest.skills.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gen_spec_is_materialized_once_and_respects_edits() {
        let root = test_root("genspec");
        let p = ensure_gen_spec(&root).unwrap();
        assert!(p.is_file());
        assert!(p.ends_with("domain_gen/SPEC.md") || p.ends_with("domain_gen\\SPEC.md"));
        let text = gen_spec_text(&root);
        // 单文件规范：必须讲清三段自然语言与 [[kb]] 不生成
        assert!(text.contains("persona"));
        assert!(text.contains("workflow"));
        assert!(text.contains("constraints"));
        assert!(text.contains("[[kb]]"), "规范必须说明 kb 段不参与生成");

        // 版本不符（旧规范）⇒ 备份 .bak 并覆盖，否则模型会按三文件格式生成
        std::fs::write(&p, "我自己的旧规范（无版本标记）").unwrap();
        ensure_gen_spec(&root).unwrap();
        assert!(gen_spec_text(&root).contains(GEN_SPEC_VERSION_MARK));
        assert_eq!(
            std::fs::read_to_string(root.join("domain_gen/SPEC.md.bak")).unwrap(),
            "我自己的旧规范（无版本标记）",
            "旧规范必须留 .bak"
        );

        // 版本一致 ⇒ 保留用户改动（不再覆盖）
        let mine = format!("{GEN_SPEC_VERSION_MARK}\n我自己的当前版规范");
        std::fs::write(&p, &mine).unwrap();
        ensure_gen_spec(&root).unwrap();
        assert_eq!(gen_spec_text(&root), mine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn json_object_is_extracted_from_fenced_reply() {        let raw = "好的，结果如下：\n```json\n{\"domain.toml\":\"a\",\"workflow.md\":\"b\"}\n```\n希望有帮助";
        let v = extract_json_object(raw).unwrap();
        assert_eq!(v["domain.toml"], "a");
        assert!(extract_json_object("完全没有 JSON").is_err());
    }

    // ---- 领域私有外部工具（`[[external]]`） ----

    fn tmp_domain(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wpa_dom_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn exe_decl() -> ExternalDecl {
        ExternalDecl {
            kind: "exe".into(),
            path: "bin/tool.exe".into(),
            name: "示例工具".into(),
            usage: "把目标传进去".into(),
            args: vec!["scan".into(), "{{target}}".into()],
            params: [("target".to_string(), "目标地址".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn set_external_roundtrips_and_keeps_other_sections() {
        let dir = tmp_domain("ext");
        let file = dir.join("domain.toml");
        // 一份带注释与 groups 的清单：写 external 不能把别的内容毁掉
        std::fs::write(
            &file,
            "[domain]\nid = \"d\"\nname = \"D\"\n\n# 组件引用\ncomponents = [\n    \"file\",\n]\n\n[params]\nmax_tool_rounds = 8\n",
        )
        .unwrap();

        set_external(&file, &[exe_decl()]).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("# 组件引用"), "注释要留着");
        assert!(text.contains("max_tool_rounds = 8"), "别的段要留着");

        let f: DomainFile = toml::from_str(&text).unwrap();
        assert_eq!(f.external.len(), 1);
        let e = &f.external[0];
        assert_eq!(e.kind_norm(), "exe");
        assert_eq!(e.path, "bin/tool.exe");
        assert_eq!(e.usage, "把目标传进去");
        assert_eq!(e.args, vec!["scan", "{{target}}"]);
        assert_eq!(e.params.get("target").map(String::as_str), Some("目标地址"));
        assert_eq!(f.domain.components, vec!["file"], "components 不受影响");

        // 覆写：再写一遍不能累加出第二条
        set_external(&file, &[exe_decl()]).unwrap();
        let f2: DomainFile = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(f2.external.len(), 1, "重复写入应整段替换而不是追加");

        // 清空
        set_external(&file, &[]).unwrap();
        let f3: DomainFile = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(f3.external.is_empty());
        assert_eq!(f3.domain.id, "d", "清空 external 不影响领域本体");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_rows_report_missing_targets() {
        let dir = tmp_domain("extrows");
        let mut bad = exe_decl();
        bad.path = "nothere.exe".into();
        let rows = external_rows(&dir, &[exe_decl(), bad]);
        assert_eq!(rows.len(), 2);
        // 第一个：文件也不在（临时目录没建 bin/tool.exe）
        assert!(!rows[0].exists);
        assert!(rows[0].error.contains("找不到程序"), "{}", rows[0].error);
        // 但工具名仍然算出来了（排查时要知道"本来会叫什么名"）
        assert_eq!(rows[0].tools, vec!["ext.tool".to_string()]);
        assert_eq!(rows[1].tools, vec!["ext.nothere".to_string()]);

        // 造出文件后应变成可用
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/tool.exe"), b"x").unwrap();
        let rows = external_rows(&dir, &[exe_decl()]);
        assert!(rows[0].exists, "{}", rows[0].error);
        assert!(rows[0].error.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decl_namespace_and_action_are_derived_safely() {
        let mut d = ExternalDecl { path: "bin/My-Tool v2.exe".into(), ..Default::default() };
        assert_eq!(d.action_name(), "my_tool_v2");
        assert_eq!(d.namespace_norm(), "ext");
        d.namespace = "acme".into();
        assert_eq!(d.display_name(), "My-Tool v2.exe", "没填 name 时用文件名");
        let weird = ExternalDecl { path: "工具.exe".into(), ..Default::default() };
        // 纯中文文件名派生不出 ASCII：退化成 tool，而不是空名
        assert_eq!(weird.action_name(), "tool");
    }
}
