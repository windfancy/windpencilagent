//! #19 看板读回：只读组件 kv 通道。
//!
//! 关键性质是**不经过组件实例**——看板要回答"这个组件记录了什么"，
//! 而组件可能没装载、装载失败，或被卸载了。读落盘文件是唯一能保证
//! "装没装都看得到"的路径。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wasm_host::{ComponentHost, HostConfig, NullAudit};

fn tmp(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "wpa_kv_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn host(kv_dir: &Path) -> ComponentHost {
    ComponentHost::new(
        HostConfig {
            kv_dir: Some(kv_dir.to_path_buf()),
            ..Default::default()
        },
        Arc::new(NullAudit),
    )
    .expect("宿主应能启动")
}

fn write_kv(dir: &Path, id: &str, pairs: &[(&str, &str)]) {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_vec(&map).unwrap(),
    )
    .unwrap();
}

#[test]
fn missing_file_reads_as_empty_not_error() {
    let dir = tmp("missing");
    let h = host(&dir);
    let kv = h.kv_read("file.tools").expect("没写过不算错误");
    assert!(kv.is_empty());
}

#[test]
fn reads_component_state_without_loading_it() {
    let dir = tmp("read");
    write_kv(&dir, "file.tools", &[("last_path", "D:/a.txt"), ("count", "3")]);
    let h = host(&dir);

    let kv = h.kv_read("file.tools").unwrap();
    assert_eq!(kv.get("last_path").map(String::as_str), Some("D:/a.txt"));
    assert_eq!(kv.get("count").map(String::as_str), Some("3"));
}

#[test]
fn lists_all_components_sorted_by_id() {
    let dir = tmp("all");
    write_kv(&dir, "todo.board", &[("open", "2")]);
    write_kv(&dir, "file.tools", &[("count", "1")]);
    // 非 json 文件必须被忽略（目录里可能还有 .tmp 残留）
    std::fs::write(dir.join("stray.txt"), b"x").unwrap();

    let h = host(&dir);
    let all = h.kv_all();
    let ids: Vec<&str> = all.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["file.tools", "todo.board"], "按 id 升序");
}

#[test]
fn path_traversal_ids_are_rejected() {
    let dir = tmp("escape");
    let h = host(&dir);
    for bad in ["../evil", "a/b", "a\\b", "", ".."] {
        assert!(
            h.kv_read(bad).is_err(),
            "`{bad}` 不该被当成合法组件 id（会写到 kv 目录之外）"
        );
    }
}

#[test]
fn corrupt_file_is_skipped_by_listing_but_reported_by_read() {
    let dir = tmp("corrupt");
    write_kv(&dir, "good.one", &[("k", "v")]);
    std::fs::write(dir.join("bad.one.json"), b"{ not json").unwrap();

    let h = host(&dir);
    let all = h.kv_all();
    assert_eq!(all.len(), 1, "坏文件跳过，不让整块看板空白");
    assert_eq!(all[0].0, "good.one");

    let err = h.kv_read("bad.one").unwrap_err();
    assert!(err.contains("解析"), "{err}");
}

#[test]
fn no_kv_dir_is_an_explicit_error() {
    let h = ComponentHost::new(HostConfig::default(), Arc::new(NullAudit)).unwrap();
    let err = h.kv_read("file.tools").unwrap_err();
    assert!(err.contains("kv"), "{err}");
    assert!(h.kv_all().is_empty());
}
