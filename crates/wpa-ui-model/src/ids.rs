//! 宿主页的稳定 id。
//!
//! 为什么写常量而不是字符串：页 id 同时出现在**导航排序、路由、快照、
//! 组件冲突校验**四处，任何一处写错都只是"点进去空白"，不报错。
//! 常量让打错字变成编译错误。
//!
//! 组件页的 id 不在这里：它们由组件自己声明（`core.todo.tasks` 等），
//! 宿主只负责校验"别占用下面这 9 个"。

/// 对话（流式收发 + 工具回显 + 审批）。
pub const CHAT: &str = "chat";
/// 会话列表（历史会话切换/删除）。
pub const SESSIONS: &str = "sessions";
/// 领域（说明书 + 组件引用）。
pub const DOMAIN: &str = "domain";
/// 空间（工作区切换 + 文件列表）。
pub const SPACE: &str = "space";
/// 组件与能力（已装载组件 + 注册的工具面）。
pub const COMPONENTS: &str = "components";
/// 配置 · 模型。
pub const CFG_MODEL: &str = "config.model";
/// 配置 · 内置能力。
pub const CFG_CAPABILITY: &str = "config.capability";
/// 配置 · 插件与安全。
pub const CFG_SECURITY: &str = "config.security";
/// 配置 · 数据与路径。
pub const CFG_DATA: &str = "config.data";

/// 宿主页全表（顺序即默认导航顺序的兜底）。
pub const HOST_PAGES: [&str; 9] = [
    CHAT,
    SESSIONS,
    DOMAIN,
    SPACE,
    COMPONENTS,
    CFG_MODEL,
    CFG_CAPABILITY,
    CFG_SECURITY,
    CFG_DATA,
];

/// 页面 id 是否属于宿主。
///
/// 组件不许占用这些 id：宿主页是产品骨架，被组件顶替会让"配置在哪"
/// 随装载顺序漂移。
pub fn is_host_page(id: &str) -> bool {
    HOST_PAGES.contains(&id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_page_ids_are_unique() {
        let mut sorted = HOST_PAGES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), HOST_PAGES.len(), "宿主页 id 必须互不相同");
        for id in HOST_PAGES {
            assert!(is_host_page(id), "{id} 应被认成宿主页");
        }
    }

    #[test]
    fn component_page_ids_do_not_collide() {
        assert!(!is_host_page("core.todo.tasks"));
        assert!(!is_host_page("core.memory.board"));
        assert!(!is_host_page(""));
    }
}
