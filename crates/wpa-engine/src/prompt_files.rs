//! AGENTS.md → 提示词段（P4-2b #18）。
//!
//! 两级读取，后到者叠加：`<exe 同级>/AGENTS.md`（全局）→ `<工作区根>/AGENTS.md`（工作区）。
//! **每回合重读**：文件只有几 KB，改完下一轮就生效，不需要重启应用。
//!
//! 为什么放在装配层而不是内核：内核不认识"AGENTS.md"这个约定，它只认识
//! "提示词段"。读文件、决定优先级、拼标题都是装配层的活——组件化之后，
//! 这些约定更应该由组件提供，这里只是切换期的过渡实现。

use std::path::Path;

use wpa_core::Agent;

/// 读取两级 AGENTS.md，返回 (提示词段, 告警)。
///
/// 读失败只进告警、不阻断回合：文件可能正被别的程序占用，或权限不足——
/// 这不该让用户连一句话都发不出去。
pub fn agents_md_sections(workspace_root: Option<&Path>) -> (Vec<String>, Vec<String>) {
    let mut sections = Vec::new();
    let mut warnings = Vec::new();

    let global = crate::config::app_root().join("AGENTS.md");
    push_file(&global, "【全局指令（AGENTS.md）】", &mut sections, &mut warnings);

    if let Some(root) = workspace_root {
        let local = root.join("AGENTS.md");
        // 工作区根恰好等于 exe 目录时不要读两遍同一份文件。
        if local != global {
            push_file(&local, "【工作区指令（AGENTS.md）】", &mut sections, &mut warnings);
        }
    }

    (sections, warnings)
}

/// 刷新 `agent` 的提示词段：AGENTS.md 覆盖（替换而不是追加）。
///
/// 一定要**替换**：追加会在每回合末尾不断堆同样的内容，几十轮后提示词
/// 被同一段工作区约定占满，表现为"模型突然开始胡言乱语且越来越贵"。
pub fn refresh_prompt_files(agent: &mut Agent, workspace_root: Option<&Path>) -> Vec<String> {
    let (sections, warnings) = agents_md_sections(workspace_root);
    agent.set_prompt_sections(sections);
    warnings
}

fn push_file(path: &Path, label: &str, sections: &mut Vec<String>, warnings: &mut Vec<String>) {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let t = s.trim();
            if !t.is_empty() {
                sections.push(format!("{label}\n{t}"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warnings.push(format!("读取 {} 失败：{e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        // 单元测试里 Cargo 不给 CARGO_TARGET_TMPDIR（只有集成测试给），
        // 回落到项目 target/ 下，避开本机不可写的系统临时目录。
        let base = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp"));
        let p = base.join(format!(
            "wpa_agents_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn workspace_file_becomes_one_section() {
        let dir = tmp("ws");
        std::fs::write(
            dir.join("AGENTS.md"),
            "  # 约定\n先跑测试再提交。  \n",
        )
        .unwrap();
        let (sections, warnings) = agents_md_sections(Some(&dir));
        assert_eq!(sections.len(), 1, "全局那份不存在，只有工作区这份");
        assert!(sections[0].starts_with("【工作区指令（AGENTS.md）】"));
        assert!(sections[0].contains("先跑测试再提交。"));
        assert!(!sections[0].contains("  # 约定"), "首尾空白必须被 trim");
        assert!(warnings.is_empty());
    }

    #[test]
    fn missing_files_produce_nothing_and_no_warning() {
        let dir = tmp("empty");
        let (sections, warnings) = agents_md_sections(Some(&dir));
        assert!(sections.is_empty());
        assert!(warnings.is_empty(), "文件不存在是常态，不该报警");
    }

    #[test]
    fn blank_file_is_ignored() {
        let dir = tmp("blank");
        std::fs::write(dir.join("AGENTS.md"), "   \n\t\n").unwrap();
        let (sections, _) = agents_md_sections(Some(&dir));
        assert!(sections.is_empty(), "空白文件不该塞一段只有标题的空段");
    }
}
