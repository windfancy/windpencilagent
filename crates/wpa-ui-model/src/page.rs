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
    /// 控件类型：`text` / `secret` / `boolean` / `items` / `path` /
    /// `int` / `float` / `slider` / `choice`。
    pub kind: String,
    /// `choice` 的候选项。
    pub options: Vec<String>,
    /// 改完是否需要重启。
    pub restart: bool,
    /// 本页只展示不可改（TUI 只读模式用）。
    pub readonly: bool,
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
    Form(Vec<FormField>),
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
    /// 该块是否没有任何内容（前端据此跳过，避免渲染空卡片）。
    pub fn is_empty(&self) -> bool {
        match self {
            Block::Stats(v) => v.is_empty(),
            Block::Entries(v) => v.is_empty(),
            Block::Table { rows, .. } => rows.is_empty(),
            Block::Form(v) => v.is_empty(),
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
            Block::Form(_) => "form",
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
            Block::Form(v) => v.len(),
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
        }
    }

    /// 追加一块内容。
    pub fn with(mut self, block: Block) -> Self {
        self.blocks.push(block);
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
        assert_eq!(Block::Form(vec![]).kind(), "form");
        assert_eq!(Block::Board(vec![]).kind(), "board");
        assert_eq!(Block::Text { title: String::new(), body: String::new() }.kind(), "text");
        assert_eq!(Block::Facts(vec![]).kind(), "facts");
    }
}
