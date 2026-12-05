//! 目录式技能包的宿主侧操作：扫描 / 导入 / 启停 / 移除。
//!
//! ## 为什么放在引擎而不是前端
//!
//! 技能是**文件布局约定**：`<data>/skills/<名>/SKILL.md`，停用 = 目录名加
//! `.disabled`。桌面端与终端端必须对同一份目录得出同一个结论，否则会出现
//! "桌面里能用的技能，终端里看不见"——这类分叉只能靠"只有一份实现"避免。
//!
//! ## 为什么停用是改名而不是清单字段
//!
//! 技能包是给人手写、给 git 管的 markdown，不引入额外清单文件，也就没有
//! `enabled` 字段可写。文件系统里的名字就是唯一状态。

use std::path::{Path, PathBuf};

use crate::snapshot::SkillRow;

/// 技能根目录：`<data>/skills`。
pub fn root(data_root: &Path) -> PathBuf {
    data_root.join("skills")
}

/// 技能名做最小校验：技能名会成为目录名，不允许分隔符与上跳。
fn sanitize(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("技能名不能为空".into());
    }
    if n.contains(['/', '\\']) || n == "." || n == ".." {
        return Err(format!("技能名不合法：{n}"));
    }
    Ok(n.to_string())
}

// ---------------------------------------------------------------------------
// 启停 / 移除
// ---------------------------------------------------------------------------

/// 启用 ⇄ 停用：`<名>/` 与 `<名>.disabled/` 之间改名。
pub fn toggle(root: &Path, name: &str) -> Result<String, String> {
    let name = sanitize(name)?;
    let on = root.join(&name);
    let off = root.join(format!("{name}.disabled"));
    if on.is_dir() || on.is_file() {
        std::fs::rename(&on, &off).map_err(|e| format!("停用失败：{e}"))?;
        Ok(format!("技能 {name} 已停用"))
    } else if off.is_dir() || off.is_file() {
        std::fs::rename(&off, &on).map_err(|e| format!("启用失败：{e}"))?;
        Ok(format!("技能 {name} 已启用"))
    } else {
        Err(format!("找不到技能 {name}（既没有 {name}/，也没有 {name}.disabled/）"))
    }
}

/// 移除技能：移进 `<skills>/_removed/`，不直接删。
///
/// 删除是不可逆的，而"卸载一个技能"往往只是想把界面清干净。留一份在 `_removed`
/// 里，用户反悔时把目录改回来就行；真要清理，自己删那个目录。
pub fn remove(root: &Path, name: &str) -> Result<String, String> {
    let name = sanitize(name)?;
    let target = if root.join(&name).exists() {
        root.join(&name)
    } else if root.join(format!("{name}.disabled")).exists() {
        root.join(format!("{name}.disabled"))
    } else {
        return Err(format!("找不到技能 {name}"));
    };
    let trash = root.join("_removed");
    std::fs::create_dir_all(&trash).map_err(|e| format!("创建回收目录失败：{e}"))?;
    let dest = unique_in(&trash, &name);
    std::fs::rename(&target, &dest)
        .map_err(|e| format!("移除失败：{e}"))?;
    Ok(format!("技能 {name} 已移入 {}", dest.display()))
}

/// 目标名已存在时加序号，避免第二次卸载同名技能把第一次的覆盖掉。
fn unique_in(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    for i in 2..1000 {
        let p = dir.join(format!("{name}-{i}"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{name}-{}", crate::actions::now_ms()))
}

// ---------------------------------------------------------------------------
// 导入
// ---------------------------------------------------------------------------

/// 导入技能包。支持三种来源：目录、zip、单个 `.md`。
///
/// 技能名取法：zip 里有 `.../SKILL.md` 就用它的父目录名，目录来源用目录名，
/// 单文件用文件名去扩展名——三者都落空才退回 `skill`。
pub fn import(root: &Path, src: &Path) -> Result<String, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("创建技能目录失败：{e}"))?;
    if src.is_dir() {
        let name = src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "skill".into());
        let dest = root.join(sanitize(&name)?);
        if dest.exists() {
            return Err(format!("技能 {} 已存在：先移除或改名再导入", dest.display()));
        }
        copy_dir(src, &dest)?;
        return Ok(format!("技能 {name} 已导入 → {}", dest.display()));
    }
    let ext = src
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "zip" => import_zip(root, src),
        "md" | "markdown" => {
            let stem = src
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "skill".into());
            let name = sanitize(&stem)?;
            let dest = root.join(&name);
            if dest.exists() {
                return Err(format!("技能 {name} 已存在：先移除或改名再导入"));
            }
            std::fs::create_dir_all(&dest).map_err(|e| format!("创建目录失败：{e}"))?;
            std::fs::copy(src, dest.join("SKILL.md")).map_err(|e| format!("复制失败：{e}"))?;
            Ok(format!("技能 {name} 已导入 → {}", dest.display()))
        }
        other => Err(format!(
            "不支持的来源（.{other}）：只收 zip / md / 目录"
        )),
    }
}

fn import_zip(root: &Path, src: &Path) -> Result<String, String> {
    let file = std::fs::File::open(src).map_err(|e| format!("打开 zip 失败：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("不是可用的 zip：{e}"))?;

    // 名字：优先 SKILL.md 的父目录名，退化为 zip 文件名。
    let mut name = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "skill".into());
    for i in 0..zip.len() {
        let Ok(f) = zip.by_index(i) else { continue };
        let n = f.name().replace('\\', "/");
        if n.ends_with("SKILL.md") {
            if let Some(parent) = Path::new(&n).parent() {
                if let Some(last) = parent.file_name().and_then(|s| s.to_str()) {
                    if !last.is_empty() {
                        name = last.to_string();
                    }
                }
            }
            break;
        }
    }
    let name = sanitize(&name)?;
    let dest = root.join(&name);
    if dest.exists() {
        return Err(format!("技能 {name} 已存在：先移除或改名再导入"));
    }

    let mut count = 0usize;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| format!("读取第 {i} 项失败：{e}"))?;
        // enclosed_name 拒绝 `../` 之类的路径：解压必须防目录穿越。
        let Some(rel) = f.enclosed_name() else { continue };
        // 去掉 zip 自带的顶层目录，让 SKILL.md 落在技能目录根上。
        let stripped: PathBuf = {
            let mut it = rel.components();
            let first = it.next();
            let rest: PathBuf = match first {
                Some(std::path::Component::Normal(seg)) if seg == name.as_str() => it.collect(),
                _ => rel.clone(),
            };
            if rest.as_os_str().is_empty() {
                rel.clone()
            } else {
                rest
            }
        };
        let target = dest.join(&stripped);
        if f.is_dir() {
            let _ = std::fs::create_dir_all(&target);
            continue;
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::File::create(&target)
            .and_then(|mut out| std::io::copy(&mut f, &mut out))
            .map_err(|e| format!("写入 {} 失败（已写 {count} 个）：{e}", target.display()))?;
        count += 1;
    }
    Ok(format!("技能 {name} 已导入（{count} 个文件）→ {}", dest.display()))
}

fn copy_dir(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("创建目录失败：{e}"))?;
    for e in std::fs::read_dir(src)
        .map_err(|e| format!("读目录失败：{e}"))?
        .flatten()
    {
        let from = e.path();
        let to = dest.join(e.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| format!("复制失败：{e}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 扫描
// ---------------------------------------------------------------------------

/// 扫 `<data>/skills/`：目录式（`<name>/SKILL.md`）与单文件式（`<name>.md`）都认。
pub fn scan(data_root: &Path) -> Vec<SkillRow> {
    let root = root(data_root);
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<SkillRow> = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let raw = e.file_name().to_string_lossy().into_owned();
        // `_removed` 是回收站，不是技能。
        if raw == "_removed" {
            continue;
        }
        let (base, enabled) = match raw.strip_suffix(".disabled") {
            Some(b) => (b.to_string(), false),
            None => (raw.clone(), true),
        };
        if path.is_dir() {
            let md = path.join("SKILL.md");
            match std::fs::read_to_string(&md) {
                Ok(text) => out.push(row(&base, &path, &text, enabled)),
                Err(_) => out.push(SkillRow {
                    id: format!("skills.{base}"),
                    name: base.clone(),
                    dir: path.display().to_string(),
                    installed: true,
                    enabled,
                    group_enabled: true,
                    broken: true,
                    status: "broken".into(),
                    note: "缺少 SKILL.md".into(),
                    version: "-".into(),
                    ..Default::default()
                }),
            }
            continue;
        }
        let lower = base.to_lowercase();
        if let Some(stem) = lower.strip_suffix(".md") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push(row(stem, &path, &text, enabled));
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn row(name: &str, path: &Path, text: &str, enabled: bool) -> SkillRow {
    let (mut title, mut trigger, body) = split(text);
    if title.trim().is_empty() {
        title = name.to_string();
    }
    let chars = body.chars().count();
    if trigger.trim().is_empty() {
        trigger = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
    }
    let broken = body.trim().is_empty();
    SkillRow {
        id: format!("skills.{name}"),
        name: name.to_string(),
        trigger,
        version: "1.0".into(),
        dir: path.display().to_string(),
        chars,
        has_assets: has_assets(path),
        installed: true,
        enabled,
        group_enabled: true,
        broken,
        status: if broken {
            "broken".into()
        } else if enabled {
            "ok".into()
        } else {
            "disabled".into()
        },
        note: format!("{title} · {chars} 字"),
        ..Default::default()
    }
}

/// 拆 `---` front matter：返回 (name, trigger, 正文)。
///
/// 复用 `domain::split_front_matter`：技能与领域说明书写的是同一种头，
/// 各写一份解析只会在"引号要不要去掉"这类细节上分叉。
fn split(text: &str) -> (String, String, String) {
    let (meta, body) = crate::domain::split_front_matter(text);
    let pick = |key: &str| -> String {
        meta.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    (pick("name"), pick("trigger"), body)
}

/// 目录里有 SKILL.md 之外的文件（说明带资源）。
fn has_assets(path: &Path) -> bool {
    if path.is_file() {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return false;
    };
    rd.flatten().any(|e| {
        let n = e.file_name().to_string_lossy().to_ascii_lowercase();
        n != "skill.md"
    })
}

/// 技能状态的中文标签（两个前端共用，避免一边"已停用"一边"disabled"）。
pub fn state_label(s: &SkillRow) -> String {
    if s.broken {
        "损坏".into()
    } else if !s.enabled {
        "已停用".into()
    } else {
        "已启用".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// 每个用例一个独立目录：按毫秒取名会让并行跑的用例撞在一起。
    fn tmp() -> PathBuf {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("wpa-skills-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_skill(root: &Path, name: &str, body: &str) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ntrigger: 测试\n---\n{body}"))
            .unwrap();
    }

    #[test]
    fn toggle_moves_between_enabled_and_disabled() {
        let root = tmp();
        write_skill(&root, "alpha", "正文");
        assert!(root.join("alpha").is_dir());
        toggle(&root, "alpha").unwrap();
        assert!(root.join("alpha.disabled").is_dir());
        toggle(&root, "alpha").unwrap();
        assert!(root.join("alpha").is_dir());
    }

    #[test]
    fn toggle_unknown_is_an_error() {
        let root = tmp();
        assert!(toggle(&root, "nope").is_err());
    }

    #[test]
    fn remove_moves_to_recycle_bin_and_keeps_content() {
        let root = tmp();
        write_skill(&root, "beta", "正文");
        remove(&root, "beta").unwrap();
        assert!(!root.join("beta").exists());
        assert!(root.join("_removed/beta/SKILL.md").is_file());
        // 第二次移除同名技能不覆盖第一次
        write_skill(&root, "beta", "第二份");
        remove(&root, "beta").unwrap();
        assert!(root.join("_removed/beta-2/SKILL.md").is_file());
    }

    #[test]
    fn scan_ignores_recycle_bin_and_reports_state() {
        // scan 收的是 data_root，技能根由它自己拼 `skills`。
        let data = tmp();
        let root = super::root(&data);
        std::fs::create_dir_all(&root).unwrap();
        write_skill(&root, "gamma", "正文");
        write_skill(&root, "delta", "正文");
        toggle(&root, "delta").unwrap();
        remove(&root, "gamma").unwrap();
        let rows = scan(&data);
        assert_eq!(rows.len(), 1, "回收站里的不应出现在技能列表：{rows:?}");
        assert_eq!(rows[0].name, "delta");
        assert!(!rows[0].enabled);
        assert_eq!(state_label(&rows[0]), "已停用");
    }

    #[test]
    fn import_md_creates_dir_with_skill_md() {
        let root = tmp();
        let src = root.join("incoming.md");
        std::fs::write(&src, "---\nname: eps\ntrigger: x\n---\n正文").unwrap();
        import(&root, &src).unwrap();
        assert!(root.join("incoming/SKILL.md").is_file());
    }

    #[test]
    fn import_refuses_path_separator_in_name() {
        let root = tmp();
        let src = root.join("x.md");
        std::fs::write(&src, "正文").unwrap();
        assert!(sanitize("../evil").is_err());
        assert!(import(&root, &src).is_ok());
    }
}
