//! 页面与内容块：前端唯一需要认识的形状。

use serde::Serialize;

/// 页面归属：宿主页是产品骨架，组件页是外挂能力。
///
/// 前端对两者的差别只有一个：「组件页」在组件被卸载后整页消失，
/// 而宿主页永远存在（哪怕内容是空的）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PageOwner {
    #[default]
    Host,
    Component,
}

/// 语义色调。**只表达含义，不表达颜色**：
/// 深色/浅色主题、终端 16 色/真彩色，都由前端各自查表。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    #[default]
    Ok,
    /// 需要留意（未安装、已停用、有告警）。
    Warn,
    /// 出错（装载失败、写入失败）。
    Error,
    /// 次要信息（时间戳、路径）。
    Muted,
}

impl Tone {
    /// 从组件声明的字符串解析。未知值按 `Ok`——颜色猜错比内容丢失危害小。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "warn" | "warning" => Tone::Warn,
            "error" | "err" | "danger" => Tone::Error,
            "muted" | "dim" => Tone::Muted,
            _ => Tone::Ok,
        }
    }

    /// 稳定名（序列化 / TUI 调试用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Tone::Ok => "ok",
            Tone::Warn => "warn",
            Tone::Error => "error",
            Tone::Muted => "muted",
        }
    }
}

/// 一个数值块（"未完成 3 / 已完成 7"）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Stat {
    pub label: String,
    pub value: String,
    /// 副文案；空 = 不显示。
    pub hint: String,
}

/// 表格列。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Column {
    pub key: String,
    pub label: String,
    /// 相对宽度权重；0 = 前端按内容自适应。
    pub weight: u32,
}

/// 一行数据。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Row {
    /// 行实体 id（任务 id、技能名…）。**不显示**：只用于把行内动作精确路由到实体。
    pub key: String,
    /// 每格文本，顺序对齐 [`Column`]；缺列按空串处理。
    pub cells: Vec<String>,
    pub tone: Tone,
    /// 行级动作名（可多个，按顺序画按钮）。空 = 不可点。
    ///
    /// 注意：这只是**名字**，能不能执行由宿主的动作表决定——
    /// 组件没法凭一个字符串让宿主干任意事。
    pub actions: Vec<String>,
}

/// 表单项（`form` 块）。
///
/// 与配置卡片的 `Field` 语义相同，但**值已填好**：页面上直接显示当前值，
/// 而不是让前端再回查一遍配置。只读页也用它（`readonly = true`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FormField {
    pub key: String,
    pub label: String,
    /// 当前值（已按显示格式转成字符串；密钥类为空串）。
    pub value: String,
    pub help: String,
    /// 控件类型：`text` / `secret` / `boolean` / `items` / `path` / `dir` /
    /// `int` / `float` / `slider` / `choice`。
    ///
    /// `path` 与 `dir` 都是"输入框 + 「…」"，区别只在弹文件还是目录对话框：
    /// 同一个按钮服务两种选择会让其中一边永远选不对（选 exe 与选工作目录）。
    pub kind: String,
    /// `choice` 的候选项。
    pub options: Vec<String>,
    /// 改完是否需要重启。
    pub restart: bool,
    /// 本页只展示不可改（TUI 只读模式用）。
    pub readonly: bool,
    /// 多行行数：0 = 单行；>0 = 画这么多行的文本框。
    ///
    /// 说明书、系统提示这类字段塞进单行输入框等于让人用放大镜编辑。
    /// 由声明方给出（它才知道这段文字该有多长），前端不再猜。
    pub lines: u8,
}

impl FormField {
    /// 单行字段（绝大多数配置项）。
    pub fn new(key: &str, label: &str, value: String, kind: &str) -> Self {
        Self {
            key: key.to_string(),
            label: label.to_string(),
            value,
            kind: kind.to_string(),
            lines: 0,
            ..Default::default()
        }
    }

    /// 多行字段（说明书 / 提示词 / 备注）。
    pub fn multiline(mut self, lines: u8) -> Self {
        self.lines = lines;
        self
    }
}

/// 看板的一列。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Lane {
    /// 列 id（拖拽/移动时定位用）。
    pub id: String,
    pub title: String,
    pub rows: Vec<Row>,
}

/// 页内一块内容。自上而下渲染。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Block {
    Stats(Vec<Stat>),
    /// 单列条目：只取 `cells[0]`。
    Entries(Vec<Row>),
    Table { columns: Vec<Column>, rows: Vec<Row> },
    /// 表单块。`submit` 非空时前端在块尾画一个提交按钮，点击后把
    /// `(页 id, submit, 各字段当前值)` 交给宿主——**表单值不上报给组件**，
    /// 组件拿不到用户输入，这是刻意的：写入必须走受审批的工具。
    Form {
        fields: Vec<FormField>,
        /// 提交动作名（必须在宿主动作表里）；`None` = 只读展示。
        submit: Option<String>,
    },
    /// 分列看板：列 + 列内卡片（任务板）。
    Board(Vec<Lane>),
    /// 纯文本块（说明书原文、关于信息、诊断输出）。
    ///
    /// 有它才能把"领域说明书三段"这类内容装进同一条渲染路径，
    /// 而不必为每个文本块新加一种页面。
    Text { title: String, body: String },
    /// 键值对块（状态栏式信息：模型、空间、数据目录）。
    Facts(Vec<(String, String)>),
}

impl Block {
    /// 只读表单（展示当前值，无提交按钮）。
    pub fn form(fields: Vec<FormField>) -> Self {
        Block::Form { fields, submit: None }
    }

    /// 可提交表单：`submit` 是宿主动作名（如 `config.save`）。
    pub fn form_submit(fields: Vec<FormField>, submit: &str) -> Self {
        Block::Form { fields, submit: Some(submit.to_string()) }
    }

    /// 该块是否没有任何内容（前端据此跳过，避免渲染空卡片）。
    pub fn is_empty(&self) -> bool {
        match self {
            Block::Stats(v) => v.is_empty(),
            Block::Entries(v) => v.is_empty(),
            Block::Table { rows, .. } => rows.is_empty(),
            Block::Form { fields, .. } => fields.is_empty(),
            Block::Board(v) => v.iter().all(|l| l.rows.is_empty()),
            Block::Text { body, .. } => body.trim().is_empty(),
            Block::Facts(v) => v.is_empty(),
        }
    }

    /// 块类型名（调试 / CLI dump 用）。
    pub fn kind(&self) -> &'static str {
        match self {
            Block::Stats(_) => "stats",
            Block::Entries(_) => "entries",
            Block::Table { .. } => "table",
            Block::Form { .. } => "form",
            Block::Board(_) => "board",
            Block::Text { .. } => "text",
            Block::Facts(_) => "facts",
        }
    }

    /// 该块的行数（调试 / 摘要用；Text/Facts 按 1 计）。
    pub fn len(&self) -> usize {
        match self {
            Block::Stats(v) => v.len(),
            Block::Entries(v) => v.len(),
            Block::Table { rows, .. } => rows.len(),
            Block::Form { fields, .. } => fields.len(),
            Block::Board(v) => v.iter().map(|l| l.rows.len()).sum(),
            Block::Text { .. } | Block::Facts(_) => 1,
        }
    }
}

/// 一页。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PageSpec {
    /// 稳定 id（见 [`crate::ids`]；组件页是 `<命名空间>.<页名>`）。
    pub id: String,
    pub title: String,
    /// 一句话副标题（页头用）。空 = 不显示。
    pub desc: String,
    /// 图标名；前端不认识就用 title 首字。
    pub icon: String,
    /// 导航排序，小者在前。宿主页 0..=99，组件页 >= 100。
    pub order: u32,
    pub owner: PageOwner,
    /// 声明来源：宿主页为空，组件页为组件 id。
    pub source: String,
    pub blocks: Vec<Block>,
    /// 无内容时的一句话（"还没有任务" / "组件未装载"）。
    ///
    /// 空状态文案必须由声明方给：前端猜不出"0 条"是因为没数据还是没装组件。
    pub empty: String,
    /// 页级动作名（页头按钮，如"新建会话""重新扫描"）。
    ///
    /// 与行内动作同一张白名单：**动作名属于宿主**。组件若写了未登记的名字，
    /// 装配层直接丢弃并记拒因——组件不能凭一个字符串凭空造出按钮。
    pub actions: Vec<String>,
}

impl PageSpec {
    /// 构造一个宿主页。
    pub fn host(id: &str, title: &str, desc: &str, icon: &str, order: u32) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            desc: desc.to_string(),
            icon: icon.to_string(),
            order,
            owner: PageOwner::Host,
            source: String::new(),
            blocks: Vec::new(),
            empty: String::new(),
            actions: Vec::new(),
        }
    }

    /// 追加一块内容。
    pub fn with(mut self, block: Block) -> Self {
        self.blocks.push(block);
        self
    }

    /// 追加一个页级动作。
    pub fn action(mut self, name: &str) -> Self {
        self.actions.push(name.to_string());
        self
    }

    /// 设置空状态文案。
    pub fn when_empty(mut self, text: &str) -> Self {
        self.empty = text.to_string();
        self
    }

    /// 去掉空块后的块数（0 = 该页应显示空状态）。
    pub fn live_blocks(&self) -> usize {
        self.blocks.iter().filter(|b| !b.is_empty()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_parses_component_strings() {
        assert_eq!(Tone::parse("warn"), Tone::Warn);
        assert_eq!(Tone::parse(" ERROR "), Tone::Error);
        assert_eq!(Tone::parse("muted"), Tone::Muted);
        // 未知值不能变成 Error：一个手写的 "bad" 不该让整行标红。
        assert_eq!(Tone::parse("bad"), Tone::Ok);
        assert_eq!(Tone::parse(""), Tone::Ok);
    }

    #[test]
    fn empty_blocks_are_skipped() {
        let page = PageSpec::host("x", "X", "", "i", 1)
            .with(Block::Stats(vec![]))
            .with(Block::Text { title: "t".into(), body: "  ".into() })
            .with(Block::Entries(vec![Row {
                key: String::new(),
                cells: vec!["a".into()],
                tone: Tone::Ok,
                actions: Vec::new(),
            }]));
        assert_eq!(page.live_blocks(), 1, "只有非空块算数");
    }

    #[test]
    fn block_kind_names_are_stable() {
        assert_eq!(Block::Stats(vec![]).kind(), "stats");
        assert_eq!(Block::Entries(vec![]).kind(), "entries");
        assert_eq!(Block::Table { columns: vec![], rows: vec![] }.kind(), "table");
        assert_eq!(Block::form(vec![]).kind(), "form");
        assert_eq!(Block::Board(vec![]).kind(), "board");
        assert_eq!(Block::Text { title: String::new(), body: String::new() }.kind(), "text");
        assert_eq!(Block::Facts(vec![]).kind(), "facts");
    }

    #[test]
    fn form_submit_is_optional() {
        let fs = vec![FormField::new("a", "A", "1".into(), "text")];
        assert!(matches!(Block::form(fs.clone()), Block::Form { submit: None, .. }));
        match Block::form_submit(fs, "config.save") {
            Block::Form { submit, .. } => assert_eq!(submit.as_deref(), Some("config.save")),
            _ => panic!("应为 form 块"),
        }
    }

    #[test]
    fn page_actions_are_ordered_and_deduped_by_construction() {
        let p = PageSpec::host("x", "X", "", "i", 1)
            .action("session.new")
            .action("session.new");
        // 契约层不去重：去重属于装配层（它才知道哪些动作真的可用）。
        // 这里只保证顺序即声明顺序，前端照序画按钮。
        assert_eq!(p.actions, vec!["session.new", "session.new"]);
    }

    #[test]
    fn multiline_field_keeps_line_count() {
        let f = FormField::new("k", "K", String::new(), "text").multiline(6);
        assert_eq!(f.lines, 6);
        assert_eq!(FormField::new("k", "K", String::new(), "text").lines, 0);
    }
}
