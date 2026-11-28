//! 技能包安装：Claude 式 `SKILL.md` zip → `plugins/skills/<name>/` + 自动生成的 `PnC.toml`。
//!
//! 为什么要自动生成清单：用户下回来的是**标准技能包**（只有 `SKILL.md` 与资源），
//! 让他手写 `PnC.toml` 等于把"零手写"的承诺推翻。清单按 `SKILL.md` 的 front matter
//! 倒推，与裸 dll 收编是同一套思路。
//!
//! 安全边界（与 `external` 路径拒绝 `..` 一致）：
//! - 条目路径必须能被 `enclosed_name()` 接受（拒绝对路径与 `..`），符号链接一律拒绝；
//! - 条目数 ≤ [`MAX_ENTRIES`]，解压后总字节 ≤ [`MAX_TOTAL_BYTES`]，单文件 ≤ [`MAX_FILE_BYTES`]；
//! - 先解到同目录临时文件夹，校验通过后整体 `rename` 进目标，失败不留半成品。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use zip::ZipArchive;

/// 解压条目上限（防解压炸弹）。
pub const MAX_ENTRIES: usize = 2_000;
/// 解压后总字节上限。
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// 单个文件字节上限。
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// 技能名最大长度（同时是目录名长度）。
pub const MAX_NAME_LEN: usize = 64;
/// 触发场景回落到 description 时的截断长度（字符）。
const TRIGGER_FALLBACK_CHARS: usize = 120;

/// 一次导入的结果（直接用于 UI 报告）。
#[derive(Debug, Clone, Default)]
pub struct InstallReport {
    /// 技能名（= 目录名 = PnC id 的第二段）
    pub name: String,
    pub dir: PathBuf,
    pub files: usize,
    pub bytes: u64,
    /// 被跳过的条目（目录、隐藏文件、超出上限等）+ 原因
    pub skipped: Vec<String>,
    /// 非致命问题（缺 version、description 过长等）
    pub warnings: Vec<String>,
}

impl InstallReport {
    pub fn describe(&self) -> String {
        let mut s = format!(
            "技能 `{}` 已装入 {} 个文件 / {} KB：{}",
            self.name,
            self.files,
            self.bytes / 1024,
            self.dir.display()
        );
        if !self.warnings.is_empty() {
            s.push_str(&format!("；提示：{}", self.warnings.join("；")));
        }
        if !self.skipped.is_empty() {
            s.push_str(&format!("；跳过 {} 项", self.skipped.len()));
        }
        s
    }
}

/// 安装一个技能 zip。
///
/// `skills_root` 是 `plugins/skills/`（不存在会自动创建）。
pub fn install_zip(zip_path: &Path, skills_root: &Path) -> Result<InstallReport, String> {
    let file = std::fs::File::open(zip_path)
        .map_err(|e| format!("打开技能包失败 {}：{e}", zip_path.display()))?;
    let mut zip = ZipArchive::new(file).map_err(|e| format!("不是合法的 zip：{e}"))?;

    // ---- 第一遍：全量安全检查 + 找出 SKILL.md 与包裹前缀 ----
    let mut total: u64 = 0;
    let mut count = 0usize;
    let mut skill_md: Option<String> = None;
    for i in 0..zip.len() {
        let f = zip.by_index_raw(i).map_err(|e| format!("读取 zip 目录项失败：{e}"))?;
        let raw = f.name().to_string();
        let Some(rel) = f.enclosed_name() else {
            return Err(format!(
                "包内条目 `{raw}` 是绝对路径或包含 ..（拒绝解压，可能是恶意包）"
            ));
        };
        if is_symlink(&f) {
            return Err(format!("包内条目 `{raw}` 是符号链接（拒绝解压）"));
        }
        if f.is_dir() {
            continue;
        }
        count += 1;
        if count > MAX_ENTRIES {
            return Err(format!("包内文件超过 {MAX_ENTRIES} 个（疑似解压炸弹）"));
        }
        let size = f.size();
        if size > MAX_FILE_BYTES {
            return Err(format!("`{raw}` 单文件 {} MB，超过上限", size / 1024 / 1024));
        }
        total = total.saturating_add(size);
        if total > MAX_TOTAL_BYTES {
            return Err(format!(
                "解压后总大小超过 {} MB（疑似解压炸弹）",
                MAX_TOTAL_BYTES / 1024 / 1024
            ));
        }
        if rel.file_name().and_then(|s| s.to_str()) == Some("SKILL.md") {
            let p = path_key(&rel);
            // 取路径最短的那个（根或单层包裹目录里的 SKILL.md）
            let better = match &skill_md {
                None => true,
                Some(prev) => p.matches('/').count() < prev.matches('/').count(),
            };
            if better {
                skill_md = Some(p);
            }
        }
    }
    drop(zip);

    let Some(skill_md_key) = skill_md else {
        return Err("技能包里没有 SKILL.md（Claude 技能包必须有它）".into());
    };
    let prefix = match skill_md_key.rsplit_once('/') {
        Some((p, _)) => p.to_string(),
        None => String::new(),
    };
    let md_rel = if prefix.is_empty() {
        "SKILL.md".to_string()
    } else {
        format!("{prefix}/SKILL.md")
    };

    // ---- 读 SKILL.md 并解析 front matter ----
    let mut zip = ZipArchive::new(
        std::fs::File::open(zip_path).map_err(|e| format!("重新打开技能包失败：{e}"))?,
    )
    .map_err(|e| format!("不是合法的 zip：{e}"))?;
    let mut md = String::new();
    {
        let mut f = zip
            .by_name(&md_rel)
            .map_err(|e| format!("读取 {md_rel} 失败：{e}"))?;
        f.read_to_string(&mut md)
            .map_err(|e| format!("{md_rel} 不是 UTF-8 文本：{e}"))?;
    }
    let (meta, body) = parse_front_matter(&md);
    if body.trim().is_empty() {
        return Err(format!("{md_rel} 没有正文（只有 front matter）"));
    }

    // ---- 名称与描述 ----
    let dir_from_pkg = prefix.rsplit('/').next().unwrap_or("").to_string();
    let raw_name = meta
        .get("name")
        .map(String::as_str)
        .unwrap_or(dir_from_pkg.as_str());
    let name = normalize_name(raw_name)?;
    let description = meta
        .get("description")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "SKILL.md 的 front matter 缺少 description（它决定「何时用」，必须写）".to_string())?;

    let mut warnings: Vec<String> = Vec::new();
    let version = meta
        .get("version")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            warnings.push("front matter 没写 version，按 1.0.0 登记".into());
            "1.0.0".into()
        });
    let trigger = meta
        .get("when_to_use")
        .or_else(|| meta.get("trigger"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| clip_chars(&description, TRIGGER_FALLBACK_CHARS));
    let keywords = meta
        .get("keywords")
        .map(|s| parse_list(s))
        .unwrap_or_else(|| default_keywords(&name));

    // ---- 目标目录 ----
    std::fs::create_dir_all(skills_root).map_err(|e| format!("创建技能目录失败：{e}"))?;
    let dest = skills_root.join(&name);
    if dest.exists() {
        return Err(format!(
            "技能 `{name}` 已存在（{}）。请先在能力 → 技能里删除，或改名后重试",
            dest.display()
        ));
    }

    // ---- 第二遍：解到临时目录 ----
    let tmp = skills_root.join(format!(".tmp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{e}"))?;

    let mut report = InstallReport {
        name: name.clone(),
        dir: dest.clone(),
        warnings,
        ..Default::default()
    };
    let unpack = (|| -> Result<(), String> {
        let mut zip = ZipArchive::new(
            std::fs::File::open(zip_path).map_err(|e| format!("重新打开技能包失败：{e}"))?,
        )
        .map_err(|e| format!("不是合法的 zip：{e}"))?;
        for i in 0..zip.len() {
            let mut f = zip
                .by_index(i)
                .map_err(|e| format!("读取条目失败：{e}"))?;
            let Some(rel) = f.enclosed_name() else {
                return Err(format!("包内条目 `{}` 路径不合法", f.name()));
            };
            let key = path_key(&rel);
            // 只解 SKILL.md 所在目录下的内容；外层包裹目录不进目标
            let inner = if prefix.is_empty() {
                key.clone()
            } else if key == prefix {
                continue;
            } else if let Some(rest) = key.strip_prefix(&format!("{prefix}/")) {
                rest.to_string()
            } else {
                report.skipped.push(format!("{key}（不在技能目录内）"));
                continue;
            };
            if inner.is_empty() {
                continue;
            }
            let out = tmp.join(&inner);
            if !safe_join(&tmp, &inner) {
                return Err(format!("条目 `{key}` 越出目标目录"));
            }
            if f.is_dir() {
                std::fs::create_dir_all(&out).map_err(|e| format!("建目录失败 {inner}：{e}"))?;
                continue;
            }
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
            }
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)
                .map_err(|e| format!("解压 {inner} 失败：{e}"))?;
            std::fs::write(&out, &buf).map_err(|e| format!("写 {inner} 失败：{e}"))?;
            report.files += 1;
            report.bytes += buf.len() as u64;
        }
        // 自动生成清单（覆盖包内自带的同名文件：以 front matter 为准）
        let pnc = render_pnc(&name, &version, &description, &trigger, &keywords);
        std::fs::write(tmp.join("PnC.toml"), pnc).map_err(|e| format!("写 PnC.toml 失败：{e}"))?;
        Ok(())
    })();

    if let Err(e) = unpack {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }

    // ---- 原子落位 ----
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("移动到 {} 失败：{e}（目标是否被占用？）", dest.display()));
    }
    Ok(report)
}

/// 删除技能目录（先移进 `.trash/`，保留最近一次以便误删找回）。
pub fn remove_skill(skills_root: &Path, name: &str) -> Result<PathBuf, String> {
    let name = normalize_name(name)?;
    let dir = skills_root.join(&name);
    if !dir.is_dir() {
        return Err(format!("技能 `{name}` 不存在"));
    }
    let trash = skills_root.join(".trash");
    std::fs::create_dir_all(&trash).map_err(|e| format!("创建回收目录失败：{e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = trash.join(format!("{name}-{stamp}"));
    std::fs::rename(&dir, &dst).map_err(|e| format!("移入回收目录失败：{e}"))?;
    Ok(dst)
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 技能名规整：小写、只留 `[a-z0-9._-]`，防路径穿越与非法目录名。
pub fn normalize_name(raw: &str) -> Result<String, String> {
    let t = raw.trim().to_lowercase();
    if t.is_empty() {
        return Err("技能名为空（SKILL.md 的 name 或外层目录名）".into());
    }
    let mut out = String::new();
    for ch in t.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
        // 其余字符（含路径分隔符、中文）一律丢弃
    }
    let out = out.trim_matches(['.', '-']).to_string();
    if out.is_empty() {
        return Err(format!("技能名 `{raw}` 规整后为空（只允许字母数字与 - _ .）"));
    }
    if out.len() > MAX_NAME_LEN {
        return Err(format!("技能名超过 {MAX_NAME_LEN} 字符"));
    }
    if out == "." || out == ".." {
        return Err("技能名不能是 . 或 ..".into());
    }
    Ok(out)
}

fn is_symlink<R: std::io::Read>(f: &zip::read::ZipFile<'_, R>) -> bool {
    // Unix mode 的高 4 位是文件类型；0o12 开头 = 符号链接
    f.unix_mode().map(|m| m & 0o170000 == 0o120000).unwrap_or(false)
}

fn path_key(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// 目标路径必须仍在 root 下（二次校验，`enclosed_name` 已挡一层）。
fn safe_join(root: &Path, rel: &str) -> bool {
    let mut depth = 0i32;
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    !root.as_os_str().is_empty() && depth >= 0
}

/// 极简 front matter：只支持 `key: value` 与 `key: [a, b]`（与领域 workflow 同一口径）。
///
/// 刻意不引 YAML：技能包用到的字段就五六个，多一门解析器只会多一类"缩进写错"的失败模式。
fn parse_front_matter(raw: &str) -> (BTreeMap<String, String>, String) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.lines();
    let first = lines.next().map(str::trim).unwrap_or("");
    if first != "---" {
        return (BTreeMap::new(), text.to_string());
    }
    let mut meta: BTreeMap<String, String> = BTreeMap::new();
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
                let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if !k.trim().is_empty() {
                    meta.insert(k.trim().to_lowercase(), v);
                }
            }
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    if !closed {
        // 没闭合就把整份当正文：宁可正文多一行 `---`，也不要把内容吞掉
        return (BTreeMap::new(), text.to_string());
    }
    (meta, body)
}

fn parse_list(v: &str) -> Vec<String> {
    let t = v.trim().trim_start_matches('[').trim_end_matches(']');
    t.split(',')
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 没写 keywords 时，用技能名分段兜底（`pdf-extract` → pdf / extract）。
fn default_keywords(name: &str) -> Vec<String> {
    name.split(['-', '_', '.'])
        .filter(|s| s.len() >= 2)
        .map(|s| s.to_string())
        .collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    let t: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        format!("{t}…")
    } else {
        t
    }
}

/// 生成条目清单。**这是唯一真相**：`SKILL.md` 的 front matter 只做输入，
/// 装载方读的是这份 PnC.toml，所以字段必须与 `pnc::SkillDecl` 对齐。
fn render_pnc(name: &str, version: &str, description: &str, trigger: &str, keywords: &[String]) -> String {
    let kw = keywords
        .iter()
        .map(|k| format!("\"{}\"", esc(k)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# 由「导入技能包」自动生成，请勿手改（重复导入会重新生成）。\n\
# id 必须与目录名一致：装载失败时以 id 为准，改 here 会让技能从目录里消失。\n\
id = \"skills.{id}\"\n\
kind = \"skills\"\n\
name = \"{name}\"\n\
version = \"{ver}\"\n\
description = \"{desc}\"\n\n\
[[skill]]\n\
name = \"{name}\"\n\
trigger = \"{trigger}\"\n\
body_file = \"SKILL.md\"\n\
keywords = [{kw}]\n",
        id = esc(name),
        name = esc(name),
        ver = esc(version),
        desc = esc(description),
        trigger = esc(trigger),
        kw = kw
    )
}

/// TOML 基本字符串转义（只处理会出现的那几个字符）。
fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
        .replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_with(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        // 文件名必须带用例 tag：同进程内并行跑，只用 pid+文件数会撞名，
        // 一个用例会读到另一个用例的包内容（表现为随机的解析失败）
        let p = std::env::temp_dir().join(format!(
            "wpa_skill_{tag}_{}_{}.zip",
            std::process::id(),
            files.len()
        ));
        let _ = std::fs::remove_file(&p);
        let f = std::fs::File::create(&p).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts: zip::write::FileOptions<'_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in files {
            z.start_file(*name, opts).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        p
    }

    fn root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wpa_skills_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn installs_flat_package_and_generates_manifest() {
        let zip = zip_with("flat", &[(
            "SKILL.md",
            "---\nname: PDF Extract\ndescription: 从 PDF 里抽表格\nversion: 1.2.0\nkeywords: [pdf, table]\n---\n# 步骤\n1. 拆页\n",
        ), ("assets/tpl.txt", "模板")]);
        let root = root("flat");
        let rep = install_zip(&zip, &root).unwrap();
        assert_eq!(rep.name, "pdf-extract");
        assert!(rep.files >= 2);
        let dir = root.join("pdf-extract");
        assert!(dir.join("SKILL.md").is_file());
        assert!(dir.join("assets/tpl.txt").is_file());
        let pnc = std::fs::read_to_string(dir.join("PnC.toml")).unwrap();
        assert!(pnc.contains("id = \"skills.pdf-extract\""));
        assert!(pnc.contains("kind = \"skills\""));
        assert!(pnc.contains("body_file = \"SKILL.md\""));
        // 清单必须能被树解析器读成技能包
        let m = tree_core::pnc::PnCManifest::from_toml(&pnc).unwrap();
        assert_eq!(m.skill.len(), 1);
        assert_eq!(m.skill[0].body_file.as_deref(), Some("SKILL.md"));
        assert_eq!(m.group_kind().unwrap(), wpa_api::GroupKind::Skills);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn unwraps_single_layer_directory() {
        let zip = zip_with("wrap", &[(
            "my-skill/SKILL.md",
            "---\nname: my-skill\ndescription: 单层包裹\n---\n正文\n",
        )]);
        let root = root("wrap");
        let rep = install_zip(&zip, &root).unwrap();
        assert_eq!(rep.name, "my-skill");
        assert!(root.join("my-skill/SKILL.md").is_file());
        assert!(root.join("my-skill/PnC.toml").is_file());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn rejects_package_without_skill_md() {
        let zip = zip_with("nocard", &[("readme.md", "没有清单")]);
        let root = root("nocard");
        let err = install_zip(&zip, &root).unwrap_err();
        assert!(err.contains("SKILL.md"), "{err}");
        assert!(!root.join("readme.md").exists(), "失败不能留文件");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn rejects_missing_description() {
        let zip = zip_with("nodesc", &[("SKILL.md", "---\nname: x\n---\n正文\n")]);
        let root = root("nodesc");
        let err = install_zip(&zip, &root).unwrap_err();
        assert!(err.contains("description"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn refuses_existing_name() {
        let zip = zip_with("dup", &[(
            "SKILL.md",
            "---\nname: dup\ndescription: 重复\n---\n正文\n",
        )]);
        let root = root("dup");
        install_zip(&zip, &root).unwrap();
        let err = install_zip(&zip, &root).unwrap_err();
        assert!(err.contains("已存在"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn name_normalization_blocks_traversal() {
        assert_eq!(normalize_name("PDF Extract").unwrap(), "pdf-extract");
        // 分隔符被丢掉，剩下的点号不成路径：`a/../../b` → `a....b`（只是名字，不穿越）
        assert_eq!(normalize_name("a/../../b").unwrap(), "a....b");
        assert!(!normalize_name("a/../../b").unwrap().contains('/'));
        assert!(normalize_name("..").is_err());
        assert!(normalize_name("   ").is_err());
        assert!(normalize_name("保险技能").is_err(), "全中文名会规整成空");
    }

    #[test]
    fn remove_moves_to_trash() {
        let zip = zip_with("trash", &[(
            "SKILL.md",
            "---\nname: gone\ndescription: 待删\n---\n正文\n",
        )]);
        let root = root("trash");
        install_zip(&zip, &root).unwrap();
        let dst = remove_skill(&root, "gone").unwrap();
        assert!(!root.join("gone").exists());
        assert!(dst.is_dir());
        assert!(remove_skill(&root, "gone").is_err());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&zip);
    }

    #[test]
    fn front_matter_is_minimal_yaml() {
        let (m, body) = parse_front_matter("---\nname: a\ndescription: \"带 \\\"引号\\\" 的描述\"\n---\n正文");
        assert_eq!(m.get("name").unwrap(), "a");
        assert!(m.get("description").unwrap().contains("引号"));
        assert!(body.contains("正文"));

        // 未闭合 → 整份当正文，不吞内容
        let (m, body) = parse_front_matter("---\nname: a\n正文");
        assert!(m.is_empty());
        assert!(body.contains("正文"));
    }

    #[test]
    fn safe_join_rejects_escape() {
        let r = Path::new("/tmp/x");
        assert!(safe_join(r, "a/b"));
        assert!(!safe_join(r, "../b"));
        assert!(!safe_join(r, "a/../../b"));
    }
}
