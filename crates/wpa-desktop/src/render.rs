//! `PageSpec` → Slint `RenderPage` 的唯一转换点。
//!
//! **职责**：把 `wpa_ui_model` 的页面声明翻译成 Slint 能吃的结构体。这里只做
//! 结构搬运 + 动作名查中文标签，**不做任何业务判断**：
//!
//! - 不筛动作：白名单的校验发生在装配层（`pages::build`），到这里还留在页面上的
//!   名字就一定合法；再筛一次会让"按钮消失"变成两处可能的原因。
//! - 不排序/不去重：顺序即声明顺序，谁声明的谁负责。
//! - 不猜空状态：`empty` 原样带走，前端只在 `blocks` 为空时才用。
//!
//! 为什么不用 serde 直接转：Slint 生成的结构体不是 `Deserialize`，而且动作名
//! 要换成中文按钮名（`session.open` → `打开`），这一步必须走 `action_label`。

use slint::{ModelRc, SharedString, VecModel};
use wpa_engine::pages;
use wpa_ui_model::{Block, FormField, PageSpec, Row, Tone};

use crate::{
    RenderBlock, RenderColumn, RenderFact, RenderField, RenderLane, RenderPage, RenderRow,
    RenderStat,
};

fn ss(s: &str) -> SharedString {
    SharedString::from(s.to_string())
}

fn strs(v: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        v.iter().map(|s| ss(s)).collect::<Vec<_>>(),
    ))
}

/// 动作名 → 中文按钮名。表里没有的（组件写了自己也没登记的名字）用原样：
/// 这类名字在装配层已经被拒，留原样只是为了"出问题能看见"。
fn label_of(action: &str) -> SharedString {
    ss(pages::action_label(action).unwrap_or(action))
}

fn labels_of(actions: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        actions.iter().map(|a| label_of(a)).collect::<Vec<_>>(),
    ))
}

fn row(r: &Row) -> RenderRow {
    RenderRow {
        key: ss(&r.key),
        cells: strs(&r.cells),
        tone: ss(tone_str(r.tone)),
        actions: strs(&r.actions),
        labels: labels_of(&r.actions),
    }
}

fn tone_str(t: Tone) -> &'static str {
    t.as_str()
}

fn field(f: &FormField) -> RenderField {
    RenderField {
        key: ss(&f.key),
        label: ss(&f.label),
        value: ss(&f.value),
        help: ss(&f.help),
        kind: ss(&f.kind),
        options: strs(&f.options),
        lines: f.lines as i32,
        restart: f.restart,
        readonly: f.readonly,
    }
}

/// 空块全部转成 `kind = ""`：渲染器只认已知 kind，空 kind 不画。
///
/// 为什么不在转换层直接丢掉空块：块数组的下标是前端唯一能用来定位的东西，
/// 这里丢一块会让"第 3 块"在两处含义不同。过滤放在装配层（`PageSpec::live_blocks`）
/// 或渲染层（空数组不占高度），转换层只搬运。
fn block(b: &Block) -> RenderBlock {
    let mut out = RenderBlock {
        kind: ss(b.kind()),
        ..Default::default()
    };
    match b {
        Block::Stats(v) => {
            out.stats = ModelRc::new(VecModel::from(
                v.iter()
                    .map(|s| RenderStat {
                        label: ss(&s.label),
                        value: ss(&s.value),
                        hint: ss(&s.hint),
                    })
                    .collect::<Vec<_>>(),
            ));
        }
        Block::Entries(v) => {
            out.rows = ModelRc::new(VecModel::from(v.iter().map(row).collect::<Vec<_>>()));
        }
        Block::Table { columns, rows } => {
            out.columns = ModelRc::new(VecModel::from(
                columns
                    .iter()
                    .map(|c| RenderColumn {
                        label: ss(&c.label),
                        weight: c.weight as i32,
                    })
                    .collect::<Vec<_>>(),
            ));
            out.rows = ModelRc::new(VecModel::from(rows.iter().map(row).collect::<Vec<_>>()));
        }
        Block::Form { fields, submit } => {
            out.fields = ModelRc::new(VecModel::from(fields.iter().map(field).collect::<Vec<_>>()));
            if let Some(s) = submit {
                out.submit = ss(s);
                out.submit_label = label_of(s);
            }
        }
        Block::Board(lanes) => {
            out.lanes = ModelRc::new(VecModel::from(
                lanes
                    .iter()
                    .map(|l| RenderLane {
                        id: ss(&l.id),
                        title: ss(&l.title),
                        rows: ModelRc::new(VecModel::from(
                            l.rows.iter().map(row).collect::<Vec<_>>(),
                        )),
                    })
                    .collect::<Vec<_>>(),
            ));
        }
        Block::Text { title, body } => {
            out.title = ss(title);
            out.body = ss(body);
        }
        Block::Facts(v) => {
            out.facts = ModelRc::new(VecModel::from(
                v.iter()
                    .map(|(k, val)| RenderFact {
                        label: ss(k),
                        value: ss(val),
                    })
                    .collect::<Vec<_>>(),
            ));
        }
    }
    out
}

/// 一页 → 渲染器结构体。
pub fn page(p: &PageSpec) -> RenderPage {
    RenderPage {
        id: ss(&p.id),
        title: ss(&p.title),
        desc: ss(&p.desc),
        actions: strs(&p.actions),
        action_labels: labels_of(&p.actions),
        blocks: ModelRc::new(VecModel::from(p.blocks.iter().map(block).collect::<Vec<_>>())),
        empty: ss(&p.empty),
    }
}

/// 在页面清单里按 id 取一页（找不到返回默认页：id 空 = 渲染器画空状态）。
///
/// 找不到是正常情况：组件被卸载后它的页面就没了，而导航还停在那一页。
/// 这时给一个空页（标题空）比 panic 或显示上一页的残留内容都更诚实。
pub fn page_by_id(pages: &[PageSpec], id: &str) -> RenderPage {
    pages
        .iter()
        .find(|p| p.id == id)
        .map(page)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model as _;
    use wpa_ui_model::{Column, Stat};

    #[test]
    fn row_actions_carry_chinese_labels() {
        let r = row(&Row {
            key: "s1".into(),
            cells: vec!["标题".into()],
            tone: Tone::Warn,
            actions: vec!["session.open".into(), "custom.unknown".into()],
        });
        assert_eq!(r.key.as_str(), "s1");
        assert_eq!(r.tone.as_str(), "warn");
        let labels: Vec<String> = r.labels.iter().map(|s| s.to_string()).collect();
        assert_eq!(labels[0], "打开", "白名单动作要显示中文名");
        assert_eq!(labels[1], "custom.unknown", "未登记的名字原样显示，便于排查");
    }

    #[test]
    fn table_block_maps_columns_and_rows() {
        let b = block(&Block::Table {
            columns: vec![Column { key: "a".into(), label: "甲".into(), weight: 3 }],
            rows: vec![Row { key: "k".into(), cells: vec!["x".into()], ..Default::default() }],
        });
        assert_eq!(b.kind.as_str(), "table");
        assert_eq!(b.columns.row_count(), 1);
        assert_eq!(b.columns.row_data(0).unwrap().weight, 3);
        assert_eq!(b.rows.row_count(), 1);
    }

    #[test]
    fn form_without_submit_has_empty_submit() {
        let b = block(&Block::form(vec![FormField::new("k", "K", "v".into(), "text")]));
        assert_eq!(b.kind.as_str(), "form");
        assert!(b.submit.is_empty(), "只读表单不该有提交动作");
        assert_eq!(b.fields.row_count(), 1);
    }

    #[test]
    fn form_submit_is_labelled() {
        let b = block(&Block::form_submit(
            vec![FormField::new("k", "K", "v".into(), "text")],
            "config.save",
        ));
        let expected = pages::action_label("config.save").unwrap_or("config.save");
        assert_eq!(b.submit_label.as_str(), expected);
    }

    #[test]
    fn stats_and_facts_keep_order() {
        let b = block(&Block::Facts(vec![
            ("甲".into(), "1".into()),
            ("乙".into(), "2".into()),
        ]));
        assert_eq!(b.facts.row_count(), 2);
        assert_eq!(b.facts.row_data(0).unwrap().label.as_str(), "甲");

        let s = block(&Block::Stats(vec![Stat { label: "L".into(), value: "9".into(), hint: "h".into() }]));
        assert_eq!(s.stats.row_data(0).unwrap().value.as_str(), "9");
    }

    #[test]
    fn missing_page_returns_empty_render_page() {
        let p = page_by_id(&[], "nope");
        assert!(p.id.is_empty());
        assert_eq!(p.blocks.row_count(), 0);
    }

    /// 端到端（不含窗口）：快照 → 页面清单 → 渲染结构体。
    ///
    /// 这条链是三段拼起来的（引擎装配 / 契约层 / 转换层），任何一段改字段名
    /// 都会在这里断掉，而不是等到界面上"某一列空了"。
    #[test]
    fn sessions_page_survives_the_whole_chain() {
        let mut snap = wpa_engine::Snapshot {
            model: "m".into(),
            space: "全局".into(),
            ..Default::default()
        };
        snap.sessions = vec![wpa_engine::SessionRow {
            id: "s1".into(),
            title: "第一轮".into(),
            turns: 4,
            workspace: "默认".into(),
            profile: "local".into(),
            updated_ms: 1_700_000_000_000,
        }];
        snap.attach_pages(&wpa_engine::AppConfig::default(), &[]);

        let rp = page_by_id(&snap.pages, "sessions");
        assert_eq!(rp.id.as_str(), "sessions");
        assert_eq!(rp.blocks.row_count(), 1, "会话页只有一个表格块");
        let b = rp.blocks.row_data(0).unwrap();
        assert_eq!(b.kind.as_str(), "table");
        assert_eq!(b.rows.row_count(), 1);
        let r = b.rows.row_data(0).unwrap();
        assert_eq!(r.key.as_str(), "s1", "行实体 key 必须原样带到前端");
        assert_eq!(r.cells.row_count(), 5, "标题/轮次/空间/模型/时间");
        // 行内三个动作（打开 / 导出 / 删除）+ 页头一个：这是"按钮从哪来"的唯一来源。
        assert_eq!(r.actions.row_count(), 3);
        assert_eq!(rp.actions.row_count(), 1);
        assert_eq!(rp.action_labels.row_data(0).unwrap().as_str(), "新会话");
    }
}
