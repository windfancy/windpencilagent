//! 组件组：把一组 wasm 组件按清单里的 `group` 段聚合成"插件树"的等价视图。
//!
//! ## 为什么组在装配层，不在内核
//!
//! 内核（`wpa-core`）不认识"组""启用状态"这类概念：它只知道注册表里有哪些工具。
//! 组是**装配期**的分组与开关，属于本层；一旦下沉到内核，"改不动的胖核心"就又长回来了。
//!
//! ## 为什么没有中心组清单
//!
//! 旧 dll 插件树用 `plugins/<组>/PnC.toml` 声明组、成员目录各自声明自己。
//! 两处都能写成员关系，于是"组说有 3 个、目录里躺着 4 个"这种账对不上是常态。
//! 这里反过来：**组由成员聚合而出**，谁声明了 `group = { id = "file" }` 谁就是 file 组的成员。
//! 没有第二份账，也就不存在对账。
//!
//! ## 启停语义（fail-closed）
//!
//! - 只有配置里显式列进 `disabled_groups` 的组才关闭；其余按清单 `default-enabled`（缺省 true）；
//! - `requires` 指向的组未装或未启用 ⇒ 本组也不启用（不会"半边装着"）；
//! - 依赖闭包成环 ⇒ 环上所有组关闭，并留一条 warning。宁可少给能力，不能给半套。

use std::collections::{BTreeMap, BTreeSet};

use wasm_host::GroupSpec;

/// 未归组组件的落点（与旧插件树的 `unassigned` 同名，UI 不用改文案）。
pub const UNASSIGNED_GROUP: &str = "unassigned";

/// 组聚合的输入行：`(组件 id, 名称, 版本, 风险, 工具名, 组声明)`。
///
/// 用别名而不是内联元组：六个字段的元组写在签名里几乎不可读，加字段时
/// 也容易错位——而错位不会编译失败（相邻字段都是 `&str`）。
pub type GroupMemberRow<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    &'a [String],
    Option<&'a GroupSpec>,
);

/// 组内一个成员。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMember {
    pub id: String,
    pub name: String,
    pub version: String,
    /// 成员自身声明的风险档（空 = 跟随组的 `default-risk`）。
    pub risk: String,
    /// 该成员注册的工具名。
    pub tools: Vec<String>,
}

/// 一个组（UI 插件页直接渲染这个）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    /// 小者先跑。
    pub priority: i32,
    pub description: String,
    /// 最终是否启用（已算入 `requires` 传递与禁用清单）。
    pub enabled: bool,
    /// 依赖的其它组。
    pub requires: Vec<String>,
    /// 组内成员，按组件 id 排序。
    pub members: Vec<GroupMember>,
}

impl GroupView {
    pub fn tool_count(&self) -> usize {
        self.members.iter().map(|m| m.tools.len()).sum()
    }
}

/// 组索引：装配期算一次，UI 与装载共用同一份判定。
#[derive(Debug, Clone, Default)]
pub struct GroupIndex {
    groups: BTreeMap<String, GroupView>,
    /// 聚合过程中发现的配置问题（悬空依赖、环）。调用方应展示，不要静默吞掉。
    pub problems: Vec<String>,
}

impl GroupIndex {
    /// 从"已扫描到的组件清单 + 各自工具名"聚合出组。
    ///
    /// `disabled` 是配置里的禁用组清单（覆盖式：只有列出来的才禁）。
    pub fn build<'a, I>(members: I, disabled: &BTreeSet<String>) -> Self
    where
        I: IntoIterator<Item = GroupMemberRow<'a>>,
    {
        // 组件 id → (名称/版本/风险/工具)；组 id → 成员 id 列表 + 组声明
        let mut specs: BTreeMap<String, GroupSpec> = BTreeMap::new();
        let mut bodies: BTreeMap<String, Vec<GroupMember>> = BTreeMap::new();

        for (id, name, version, risk, tools, spec) in members {
            let gid = spec
                .map(|g| g.id.trim().to_string())
                .filter(|g| !g.is_empty())
                .unwrap_or_else(|| UNASSIGNED_GROUP.to_string());
            if let Some(s) = spec {
                // 同一个组被多个成员声明时，取**第一个**声明作为组的元信息。
                // 不合并、不取"最宽松"：两份不一致的组声明说明打包错了，
                // 静默挑一个只会让错误更晚暴露。
                specs.entry(gid.clone()).or_insert_with(|| s.clone());
            }
            bodies.entry(gid).or_default().push(GroupMember {
                id: id.to_string(),
                name: name.to_string(),
                version: version.to_string(),
                risk: risk.to_string(),
                tools: tools.to_vec(),
            });
        }

        let mut problems = Vec::new();
        let mut index = Self::default();

        for (gid, mut list) in bodies {
            list.sort_by(|a, b| a.id.cmp(&b.id));
            let spec = specs.get(&gid).cloned().unwrap_or_else(|| GroupSpec {
                id: gid.clone(),
                name: if gid == UNASSIGNED_GROUP {
                    "未分配".into()
                } else {
                    gid.clone()
                },
                priority: 50,
                ..Default::default()
            });
            let requires: Vec<String> = spec
                .requires
                .iter()
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty() && r != &gid)
                .collect();
            index.groups.insert(
                gid,
                GroupView {
                    id: spec.id.trim().to_string(),
                    name: if spec.name.trim().is_empty() {
                        spec.id.clone()
                    } else {
                        spec.name.clone()
                    },
                    priority: spec.priority,
                    description: spec.description.clone(),
                    // 先按"不在禁用清单"给初值；requires 传递在下面统一解析。
                    enabled: spec.enabled_by_default() && !disabled.contains(spec.id.trim()),
                    requires,
                    members: list,
                },
            );
        }

        // 先查环：Kahn 拓扑排序。固定点迭代只能传播"依赖被关"，
        // 查不出"A 依赖 B、B 依赖 A、两边都开着"这种互相满足的环——
        // 那种情况下每轮检查都通过，`changed` 永远为 false，环就漏过去了。
        //
        // 出不了队的组 = 在环上、或依赖了环上的组。两者都必须关闭：
        // 留一半启用等于给出一套语义未定义的依赖关系。
        {
            let ids: Vec<String> = index.groups.keys().cloned().collect();
            // 只统计"存在于图中"的依赖：指向未安装组的依赖由下面的固定点处理，
            // 这里若也算进去，会把一个单纯缺依赖的组报成"环"，归因就错了。
            let mut pending: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for id in &ids {
                let deps: Vec<String> = index.groups[id]
                    .requires
                    .iter()
                    .filter(|r| index.groups.contains_key(*r))
                    .cloned()
                    .collect();
                pending.insert(id.clone(), deps);
            }
            let mut resolved: BTreeSet<String> = BTreeSet::new();
            loop {
                let ready: Vec<String> = pending
                    .iter()
                    .filter(|(id, deps)| {
                        !resolved.contains(*id) && deps.iter().all(|d| resolved.contains(d))
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                if ready.is_empty() {
                    break;
                }
                for id in ready {
                    resolved.insert(id);
                }
            }
            for id in &ids {
                if !resolved.contains(id) {
                    let g = index.groups.get_mut(id).expect("刚收集过 key");
                    if g.enabled {
                        g.enabled = false;
                        problems.push(format!(
                            "组 `{id}` 处在依赖环上（或依赖了环上的组），已关闭"
                        ));
                    }
                }
            }
        }

        // 再解析 requires：只启用"闭包内全部存在且已启用"的组。
        //
        // 用固定点迭代而非递归：环已在上面消掉，这里最多传播 N 轮，
        // 逻辑只有一条（不像递归要额外维护 visited），也就不容易漏路径。
        //
        // 注意"存在性"：依赖一个根本没装的组，不能当"它反正没禁用所以算启用"——
        // 那是把缺失当满足。一律按不满足处理。
        let mut changed = true;
        while changed {
            changed = false;
            let ids: Vec<String> = index.groups.keys().cloned().collect();
            for gid in ids {
                let (requires, enabled) = {
                    let g = &index.groups[&gid];
                    (g.requires.clone(), g.enabled)
                };
                if !enabled {
                    continue;
                }
                for r in requires {
                    match index.groups.get(&r) {
                        Some(dep) if dep.enabled => {}
                        Some(_) => {
                            index.groups.get_mut(&gid).unwrap().enabled = false;
                            problems.push(format!("组 `{gid}` 依赖的 `{r}` 未启用，本组已关闭"));
                            changed = true;
                            break;
                        }
                        None => {
                            index.groups.get_mut(&gid).unwrap().enabled = false;
                            problems.push(format!(
                                "组 `{gid}` 依赖的 `{r}` 未安装，本组已关闭"
                            ));
                            changed = true;
                            break;
                        }
                    }
                }
            }
        }

        index.problems = problems;
        index
    }

    /// 按优先级、再按 id 排序的组视图（UI 顺序稳定）。
    pub fn views(&self) -> Vec<&GroupView> {
        let mut v: Vec<&GroupView> = self.groups.values().collect();
        v.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        v
    }

    pub fn get(&self, id: &str) -> Option<&GroupView> {
        self.groups.get(id)
    }

    /// 装载后回填各成员注册的工具名。
    ///
    /// 为什么分两步：组聚合只依赖清单，**不依赖**组件是否装载成功；而工具名
    /// 必须实例化之后才读得到。先聚合（用于决定装载谁）、再回填（用于 UI 展示），
    /// 比"装载完再聚合"少一次全量重算，也避免把装载失败写进组视图。
    pub fn fill_tools(&mut self, tools: &BTreeMap<String, Vec<String>>) {
        for g in self.groups.values_mut() {
            for m in &mut g.members {
                if let Some(t) = tools.get(&m.id) {
                    m.tools = t.clone();
                }
            }
        }
    }

    /// 启用组里的组件 id 集合（`load_components` 用它决定装载谁）。
    pub fn enabled_component_ids(&self) -> BTreeSet<String> {
        self.groups
            .values()
            .filter(|g| g.enabled)
            .flat_map(|g| g.members.iter().map(|m| m.id.clone()))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn len(&self) -> usize {
        self.groups.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, priority: i32, requires: &[&str], default_enabled: Option<bool>) -> GroupSpec {
        GroupSpec {
            id: id.into(),
            name: id.to_uppercase(),
            priority,
            requires: requires.iter().map(|s| s.to_string()).collect(),
            default_enabled,
            ..Default::default()
        }
    }

    fn tools() -> Vec<String> {
        vec!["t".into()]
    }

    fn build(
        members: &[(&str, Option<GroupSpec>)],
        disabled: &[&str],
    ) -> GroupIndex {
        let t = tools();
        let owned: Vec<GroupMemberRow<'_>> = members
            .iter()
            .map(|(id, g)| (*id, "n", "0.1.0", "low", t.as_slice(), g.as_ref()))
            .collect();
        let d: BTreeSet<String> = disabled.iter().map(|s| s.to_string()).collect();
        GroupIndex::build(owned, &d)
    }

    #[test]
    fn members_without_group_land_in_unassigned() {
        let idx = build(&[("a.one", None), ("a.two", None)], &[]);
        let g = idx.get(UNASSIGNED_GROUP).expect("应有未分配组");
        assert_eq!(g.members.len(), 2);
        assert!(g.enabled, "未分配组缺省启用");
        assert_eq!(g.name, "未分配");
    }

    #[test]
    fn groups_aggregate_by_declared_id_and_sort_by_priority() {
        let idx = build(
            &[
                ("b.tool", Some(spec("beta", 20, &[], None))),
                ("a.tool", Some(spec("alpha", 10, &[], None))),
            ],
            &[],
        );
        let ids: Vec<&str> = idx.views().iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "beta"], "按 priority 排序");
        assert_eq!(idx.get("alpha").unwrap().tool_count(), 1);
    }

    #[test]
    fn disabled_group_closes_its_dependents() {
        let idx = build(
            &[
                ("core.x", Some(spec("core", 10, &[], None))),
                ("file.x", Some(spec("file", 20, &["core"], None))),
            ],
            &["core"],
        );
        assert!(!idx.get("core").unwrap().enabled);
        assert!(!idx.get("file").unwrap().enabled, "依赖未启用 ⇒ 连带关闭");
        assert!(idx.enabled_component_ids().is_empty());
        assert!(idx.problems.iter().any(|p| p.contains("core")), "{:?}", idx.problems);
    }

    #[test]
    fn missing_dependency_does_not_count_as_satisfied() {
        let idx = build(&[("file.x", Some(spec("file", 20, &["ghost"], None)))], &[]);
        assert!(!idx.get("file").unwrap().enabled, "依赖未安装必须 fail-closed");
        assert!(idx.problems.iter().any(|p| p.contains("未安装")));
    }

    #[test]
    fn dependency_cycle_closes_all_participants_without_hanging() {
        let idx = build(
            &[
                ("a.x", Some(spec("a", 10, &["b"], None))),
                ("b.x", Some(spec("b", 20, &["a"], None))),
                ("c.x", Some(spec("c", 30, &[], None))),
            ],
            &[],
        );
        assert!(!idx.get("a").unwrap().enabled);
        assert!(!idx.get("b").unwrap().enabled);
        assert!(idx.get("c").unwrap().enabled, "无关组不受影响");
        assert_eq!(
            idx.enabled_component_ids(),
            ["c.x".to_string()].into_iter().collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn default_disabled_group_stays_off_until_listed_nowhere() {
        let idx = build(&[("x.y", Some(spec("x", 10, &[], Some(false))))], &[]);
        assert!(!idx.get("x").unwrap().enabled, "default-enabled=false 缺省关闭");
    }
}
