//! 组件目录的宿主侧管理：扫描 / 启停 / 安装 / 卸载。
//!
//! 一个 `.wasm` 就是一个组件，**存在即启用**，停用 = 改名成 `x.wasm.disabled`
//! （不删文件、不引入"组"这层中间概念）。本模块只做文件层面的事，
//! 不装载、不实例化组件——装载在 `minimal::load_components`，两边职责不重叠。

use std::path::{Path, PathBuf};

use crate::config::AppConfig;

/// 一个组件目录项（文件层面的结论，不代表"已装载"）。
#[derive(Debug, Clone)]
pub struct ComponentItem {
    /// 清单里的 id（读不到清单时退化为文件名）
    pub id: String,
    pub name: String,
    pub version: String,
    pub abi: String,
    /// base / standard / full；未知为空
    pub world: String,
    pub file: PathBuf,
    /// 是否处于启用态（`.wasm` 而不是 `.wasm.disabled`）
    pub enabled: bool,
    /// 读不出清单的原因（启用态才有意义：停用的组件不装载，也就不算坏）
    pub broken: Option<String>,
}

/// 组件目录。
pub fn dir(cfg: &AppConfig) -> PathBuf {
    cfg.components_root()
}

/// 扫组件目录：`*.wasm` 与 `*.wasm.disabled` 都收，递归（与装载器同一范围）。
///
/// 返回 `(条目, 警告)`：警告是"目录读不动""同名 id 冲突"这类不该静默吞掉的事。
pub fn scan(cfg: &AppConfig) -> (Vec<ComponentItem>, Vec<String>) {
    let root = dir(cfg);
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    walk(&root, &mut items);

    // 同一 id 出现两次（例如 core.todo.wasm 与 core.todo.wasm.disabled 并存）：
    // 这是用户改名的中间态，指明出来比让他猜"为什么停用没生效"要好。
    let mut seen: Vec<(String, bool)> = Vec::new();
    for it in &items {
        if let Some((_, enabled)) = seen.iter().find(|(id, _)| id == &it.id) {
            if *enabled && it.enabled {
                warnings.push(format!("组件 id 重复：{}（{}）", it.id, it.file.display()));
            }
        } else {
            seen.push((it.id.clone(), it.enabled));
        }
    }
    items.sort_by_key(|i| (!i.enabled, i.id.clone()));
    (items, warnings)
}

fn walk(dir: &Path, items: &mut Vec<ComponentItem>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            // 回收站不是组件来源。
            if e.file_name().to_string_lossy() == "_removed" {
                continue;
            }
            walk(&path, items);
            continue;
        }
        let raw = e.file_name().to_string_lossy().into_owned();
        let (enabled, _) = match raw.strip_suffix(".disabled") {
            Some(_) => (false, raw.clone()),
            None => (true, raw.clone()),
        };
        if !raw.to_ascii_lowercase().ends_with(".wasm")
            && !raw.to_ascii_lowercase().ends_with(".wasm.disabled")
        {
            continue;
        }
        let stem = raw
            .trim_end_matches(".disabled")
            .trim_end_matches(".wasm")
            .to_string();
        let mut item = ComponentItem {
            id: stem.clone(),
            name: stem.clone(),
            version: String::new(),
            abi: String::new(),
            world: String::new(),
            file: path.clone(),
            enabled,
            broken: None,
        };
        match std::fs::read(&path) {
            Ok(bytes) => match wasm_host::read_manifest(&bytes) {
                Ok(m) => {
                    item.id = m.id;
                    if !m.name.trim().is_empty() {
                        item.name = m.name;
                    }
                    item.version = m.version;
                    item.abi = m.abi;
                    item.world = m.sandbox;
                }
                Err(err) => {
                    if enabled {
                        item.broken = Some(err.to_string());
                    }
                }
            },
            Err(err) => {
                if enabled {
                    item.broken = Some(format!("读文件失败：{err}"));
                }
            }
        }
        items.push(item);
    }
}

/// 一行摘要（toast / 页面顶部统计共用）。
pub fn summary(items: &[ComponentItem]) -> String {
    let on = items.iter().filter(|i| i.enabled && i.broken.is_none()).count();
    let off = items.iter().filter(|i| !i.enabled).count();
    let bad = items.iter().filter(|i| i.enabled && i.broken.is_some()).count();
    let mut s = format!("启用 {on} · 停用 {off}");
    if bad > 0 {
        s.push_str(&format!(" · 损坏 {bad}"));
    }
    s
}

/// 把"文件层面的事实"（[`scan`]）与"装配层面的事实"（已装载工具 / 页面 / 能力 /
/// 熔断）合成组件页的行。
///
/// 三者必须合成一张表：只给文件层面的，用户看到"有 5 个 .wasm"却不知道哪个真在
/// 生效；只给装配层面的，停用与损坏的组件就凭空消失——那正是"停用了但界面没变化"
/// 的来源。
pub fn rows(
    cfg: &AppConfig,
    loaded: &[crate::minimal::LoadedComponent],
    views: &[wasm_host::ComponentView],
    health: &[wasm_host::Health],
) -> Vec<crate::snapshot::ComponentRow> {
    let (items, _) = scan(cfg);
    let mut out: Vec<crate::snapshot::ComponentRow> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    for it in &items {
        let l = loaded.iter().find(|l| l.id == it.id);
        let h = health.iter().find(|h| h.id == it.id);
        let prefix = format!("{}.", it.id);
        out.push(crate::snapshot::ComponentRow {
            id: it.id.clone(),
            name: it.name.clone(),
            version: it.version.clone(),
            abi: it.abi.clone(),
            world: it.world.clone(),
            tools: l.map(|l| l.tools.len()).unwrap_or(0),
            views: views.iter().filter(|v| v.id.starts_with(&prefix)).count(),
            enabled: it.enabled,
            broken: it.broken.clone(),
            caps: h.map(|h| h.caps.clone()).unwrap_or_default(),
            breaker: h.map(|h| h.breaker.to_string()).unwrap_or_default(),
        });
        seen.push(it.id.clone());
    }

    // 装载成功但文件不在扫描范围（例如 `[components].dir` 指向别处）：
    // 装配是既成事实，不能因为目录对不上就从页面上消失。
    for l in loaded {
        if seen.contains(&l.id) {
            continue;
        }
        let h = health.iter().find(|h| h.id == l.id);
        let prefix = format!("{}.", l.id);
        out.push(crate::snapshot::ComponentRow {
            id: l.id.clone(),
            name: l.name.clone(),
            version: l.version.clone(),
            abi: String::new(),
            world: h.map(|h| h.world.clone()).unwrap_or_default(),
            tools: l.tools.len(),
            views: views.iter().filter(|v| v.id.starts_with(&prefix)).count(),
            enabled: true,
            broken: None,
            caps: h.map(|h| h.caps.clone()).unwrap_or_default(),
            breaker: h.map(|h| h.breaker.to_string()).unwrap_or_default(),
        });
    }
    out
}

fn find(items: &[ComponentItem], id: &str, enabled: bool) -> Option<ComponentItem> {
    items.iter().find(|i| i.id == id && i.enabled == enabled).cloned()
}

/// 停用：`x.wasm` → `x.wasm.disabled`。
pub fn disable(cfg: &AppConfig, id: &str) -> Result<String, String> {
    let (items, _) = scan(cfg);
    let it = find(&items, id, true)
        .ok_or_else(|| format!("没有启用中的组件 {id}（可能已经停用或不存在）"))?;
    let to = with_suffix(&it.file, ".disabled");
    std::fs::rename(&it.file, &to).map_err(|e| format!("停用失败：{e}"))?;
    Ok(format!("组件 {id} 已停用（改回文件名即可启用）"))
}

/// 启用：`x.wasm.disabled` → `x.wasm`。
pub fn enable(cfg: &AppConfig, id: &str) -> Result<String, String> {
    let (items, _) = scan(cfg);
    let it = find(&items, id, false)
        .ok_or_else(|| format!("没有停用中的组件 {id}"))?;
    let to = PathBuf::from(it.file.to_string_lossy().trim_end_matches(".disabled"));
    if to.exists() {
        return Err(format!("同名组件已存在：{}", to.display()));
    }
    std::fs::rename(&it.file, &to).map_err(|e| format!("启用失败：{e}"))?;
    Ok(format!("组件 {id} 已启用"))
}

/// 卸载：移进 `<components>/_removed/`，不直接删文件。
pub fn uninstall(cfg: &AppConfig, id: &str) -> Result<String, String> {
    let (items, _) = scan(cfg);
    let it = items
        .iter()
        .find(|i| i.id == id)
        .cloned()
        .ok_or_else(|| format!("组件 {id} 不存在"))?;
    let trash = dir(cfg).join("_removed");
    std::fs::create_dir_all(&trash).map_err(|e| format!("创建回收目录失败：{e}"))?;
    let mut dest = trash.join(it.file.file_name().unwrap_or_default());
    if dest.exists() {
        let stem = it.file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        dest = trash.join(format!("{stem}.{}", crate::actions::now_ms()));
    }
    std::fs::rename(&it.file, &dest).map_err(|e| format!("卸载失败：{e}"))?;
    Ok(format!("组件 {id} 已移入 {}", dest.display()))
}

/// 安装：把选中的 `.wasm` 拷进组件目录。
///
/// 必须带清单：没有清单的裸组件在装载期会被拒，装进来只会变成"点了没反应"，
/// 不如在这里就说清楚（`pack` 子命令负责烧清单）。
pub fn install(cfg: &AppConfig, src: &Path) -> Result<String, String> {
    if !src.is_file() {
        return Err(format!("不是文件：{}", src.display()));
    }
    let bytes = std::fs::read(src).map_err(|e| format!("读文件失败：{e}"))?;
    let m = wasm_host::read_manifest(&bytes)
        .map_err(|e| format!("这个 .wasm 没有可用清单（先用 pack 烧入）：{e}"))?;
    let dir = dir(cfg);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建组件目录失败：{e}"))?;
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| m.id.clone());
    let dest = dir.join(format!("{stem}.wasm"));
    if dest.exists() {
        return Err(format!("同名组件已存在：{}", dest.display()));
    }
    std::fs::copy(src, &dest).map_err(|e| format!("复制失败：{e}"))?;
    Ok(format!("已安装 {}（{}）→ {}", m.id, m.name, dest.display()))
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// 每个用例一个独立目录：按毫秒取名会让并行跑的用例撞在一起。
    fn tmp_cfg() -> (AppConfig, PathBuf) {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("wpa-comp-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&base);
        let comps = base.join("components");
        std::fs::create_dir_all(&comps).unwrap();
        let mut cfg = AppConfig::default();
        cfg.components.dir = Some(comps.display().to_string());
        (cfg, comps)
    }

    #[test]
    fn scan_separates_enabled_disabled_and_broken() {
        let (cfg, dir) = tmp_cfg();
        std::fs::write(dir.join("a.wasm"), b"not a wasm").unwrap();
        std::fs::write(dir.join("b.wasm.disabled"), b"not a wasm").unwrap();
        let (items, _) = scan(&cfg);
        assert_eq!(items.len(), 2);
        let a = items.iter().find(|i| i.file.ends_with("a.wasm")).unwrap();
        assert!(a.enabled);
        assert!(a.broken.is_some(), "无清单的启用组件应被标成损坏");
        let b = items.iter().find(|i| i.file.ends_with("b.wasm.disabled")).unwrap();
        assert!(!b.enabled);
        assert!(b.broken.is_none(), "停用组件不装载，不该标损坏");
        assert_eq!(summary(&items), "启用 0 · 停用 1 · 损坏 1");
    }

    #[test]
    fn enable_and_disable_round_trip() {
        let (cfg, dir) = tmp_cfg();
        std::fs::write(dir.join("x.wasm.disabled"), b"x").unwrap();
        // 无清单时 id 退化为文件名
        enable(&cfg, "x").unwrap();
        assert!(dir.join("x.wasm").is_file());
        disable(&cfg, "x").unwrap();
        assert!(dir.join("x.wasm.disabled").is_file());
    }

    #[test]
    fn uninstall_moves_to_recycle_bin() {
        let (cfg, dir) = tmp_cfg();
        std::fs::write(dir.join("y.wasm.disabled"), b"y").unwrap();
        uninstall(&cfg, "y").unwrap();
        assert!(!dir.join("y.wasm.disabled").exists());
        assert!(dir.join("_removed").join("y.wasm.disabled").is_file());
        // 回收站里的不再被扫到
        let (items, _) = scan(&cfg);
        assert!(items.is_empty());
    }

    #[test]
    fn rows_merge_file_state_with_loaded_state() {
        let (cfg, dir) = tmp_cfg();
        std::fs::write(dir.join("core.x.wasm"), b"broken").unwrap();
        std::fs::write(dir.join("core.y.wasm.disabled"), b"off").unwrap();
        let loaded = vec![crate::minimal::LoadedComponent {
            id: "core.x".into(),
            name: "X".into(),
            version: "1.0".into(),
            tools: vec!["x.one".into(), "x.two".into()],
        }];
        let rows = rows(&cfg, &loaded, &[], &[]);
        assert_eq!(rows.len(), 2, "{rows:?}");

        let x = rows.iter().find(|r| r.id == "core.x").unwrap();
        assert!(x.enabled);
        assert_eq!(x.tools, 2, "工具数来自装配层");
        assert!(x.broken.is_some(), "文件层面读不出清单要如实标出来");

        let y = rows.iter().find(|r| r.id == "core.y").unwrap();
        assert!(!y.enabled);
        assert_eq!(y.tools, 0);
        assert!(y.broken.is_none(), "停用组件不装载，不算损坏");
    }

    #[test]
    fn rows_keep_loaded_components_outside_the_scanned_dir() {
        let (cfg, _dir) = tmp_cfg();
        let loaded = vec![crate::minimal::LoadedComponent {
            id: "core.z".into(),
            name: "Z".into(),
            version: "2.0".into(),
            tools: vec!["z.one".into()],
        }];
        let rows = rows(&cfg, &loaded, &[], &[]);
        assert_eq!(rows.len(), 1, "装配是既成事实，目录对不上也不能从页面消失");
        assert_eq!(rows[0].id, "core.z");
        assert!(rows[0].enabled);
    }

    #[test]
    fn install_rejects_component_without_manifest() {
        let (cfg, dir) = tmp_cfg();
        let src = dir.join("src.wasm");
        std::fs::write(&src, b"no manifest here").unwrap();
        let err = install(&cfg, &src).unwrap_err();
        assert!(err.contains("清单"), "{err}");
    }
}
