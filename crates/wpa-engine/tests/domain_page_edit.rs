//! 领域页 KB / 扩展工具的**可编辑链路**：磁盘上的 `domain.toml` → 快照行 → 页面块。
//!
//! 为什么要有这一层：`add_kb` 的写回有单测、页面块的结构也有单测，但两者之间
//! 断一段只会表现为"界面上少了一个按钮/少了一行"——各自的单测都是绿的。
//! 这里从**真实文件**一路走到 `PageSpec`，并验证删掉一条后下标重排
//! （行内动作按下标定位，重排错了会删错条目）。

use std::path::{Path, PathBuf};

use wpa_engine::domain::{self, KbDecl};
use wpa_engine::snapshot::{DomainCardRow, PageSel, Snapshot};
use wpa_engine::AppConfig;
use wpa_ui_model::{Block, PageSpec, Row};

fn temp_root(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("wpa_dompage_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 造一份"磁盘上是真领域"的快照：领域行由 `domain::list` 读出来，选中项指向它。
fn snapshot_for(root: &Path, id: &str) -> Snapshot {
    let mut cfg = AppConfig::default();
    cfg.domain.dir = Some(root.display().to_string());
    cfg.domain.active = id.to_string();

    let mut snap = Snapshot {
        model: "test".into(),
        ..Default::default()
    };
    snap.domains = domain::list(root, id)
        .into_iter()
        .map(DomainCardRow::from_row)
        .collect();
    snap.sel = PageSel { domain: Some(id.to_string()), ..Default::default() };
    snap.attach_pages(&cfg, &[]);
    snap
}

fn page_of<'a>(snap: &'a Snapshot, id: &str) -> &'a PageSpec {
    snap.pages.iter().find(|p| p.id == id).unwrap_or_else(|| panic!("页面 {id} 不存在"))
}

fn has_submit(page: &PageSpec, action: &str) -> bool {
    page.blocks
        .iter()
        .any(|b| matches!(b, Block::Form { submit: Some(s), .. } if s == action))
}

/// 找出"任意一格含 `needle`"的表格行（跨表搜索，免得按块下标定位）。
fn rows_with<'a>(page: &'a PageSpec, needle: &str) -> Vec<&'a Row> {
    let mut out = Vec::new();
    for b in &page.blocks {
        if let Block::Table { rows, .. } = b {
            for r in rows {
                if r.cells.iter().any(|c| c.contains(needle)) {
                    out.push(r);
                }
            }
        }
    }
    out
}

#[test]
fn kb_added_on_disk_shows_up_with_remove_action_and_add_form() {
    let root = temp_root("kb");
    domain::create_domain(&root, "sec", "安全").unwrap();
    let toml_path = root.join("sec").join("domain.toml");

    domain::add_kb(
        &toml_path,
        KbDecl {
            purpose: "漏洞库".into(),
            location: "db/cve.db".into(),
            kind: "sqlite".into(),
            ..Default::default()
        },
    )
    .unwrap();
    domain::add_kb(
        &toml_path,
        KbDecl {
            purpose: "词表".into(),
            location: "kb/dict.csv".into(),
            kind: "csv".into(),
            ..Default::default()
        },
    )
    .unwrap();

    let snap = snapshot_for(&root, "sec");
    let page = page_of(&snap, "domain");

    let cve = rows_with(page, "db/cve.db");
    assert_eq!(cve.len(), 1, "磁盘上的 [[kb]] 必须出现在领域页表格里");
    assert_eq!(cve[0].key, "0", "行实体是声明下标");
    assert_eq!(cve[0].actions, vec!["domain.kb-remove"], "行内要能移除");
    assert!(cve[0].cells.iter().any(|c| c == "漏洞库"), "用途列要原样显示：{:?}", cve[0].cells);

    // 两张「新增」表单都必须在：否则只能回去改 domain.toml
    assert!(has_submit(page, "domain.kb-add"), "缺知识库新增表单");
    assert!(has_submit(page, "domain.ext-add"), "缺扩展工具新增表单");

    let _ = std::fs::remove_dir_all(&root);
}

/// 删掉第 0 条之后，第 2 条的下标必须变成 0——行内动作按下标定位，
/// 下标不重排就会"点 A 删 B"。
#[test]
fn removing_first_kb_renumbers_the_remaining_row() {
    let root = temp_root("kbrenum");
    domain::create_domain(&root, "sec", "安全").unwrap();
    let toml_path = root.join("sec").join("domain.toml");
    for (purpose, location) in [("甲", "a.csv"), ("乙", "b.csv")] {
        domain::add_kb(
            &toml_path,
            KbDecl {
                purpose: purpose.into(),
                location: location.into(),
                kind: "csv".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    domain::remove_kb(&toml_path, 0).unwrap();

    let snap = snapshot_for(&root, "sec");
    let page = page_of(&snap, "domain");
    assert!(rows_with(page, "a.csv").is_empty(), "删掉的那条不该还在");
    let left = rows_with(page, "b.csv");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].key, "0", "剩下那条的下标要重排成 0");

    let _ = std::fs::remove_dir_all(&root);
}

/// 扩展工具同理：加一条 exe 声明 → 页面出现「就绪/不可用」的行 + 移除按钮。
///
/// 路径故意指向不存在的文件：状态必须是"不可用"而不是静默当成就绪——
/// 那正是用户最需要看见的一行。
#[test]
fn external_tool_added_on_disk_shows_state_and_remove_action() {
    let root = temp_root("ext");
    domain::create_domain(&root, "sec", "安全").unwrap();
    let toml_path = root.join("sec").join("domain.toml");
    domain::add_external(
        &toml_path,
        domain::ExternalDecl {
            kind: "exe".into(),
            path: "tools/cleaner.exe".into(),
            name: "清理器".into(),
            usage: "清理临时文件".into(),
            ..Default::default()
        },
    )
    .unwrap();

    let snap = snapshot_for(&root, "sec");
    let page = page_of(&snap, "domain");
    let row = rows_with(page, "tools/cleaner.exe");
    assert_eq!(row.len(), 1, "扩展声明要出现在表格里");
    assert_eq!(row[0].key, "0");
    assert_eq!(row[0].actions, vec!["domain.ext-remove"]);
    assert!(
        row[0].cells.iter().any(|c| c == "不可用" || c.contains("找不到")),
        "程序不存在时要标出来：{:?}",
        row[0].cells
    );

    let _ = std::fs::remove_dir_all(&root);
}
