# D4：dll 插件树 → wasm 组件组

> 决策：**不保留 dll 与 wasm 并存**，插件的全部能力改由 wasm 组件承载。
> 日期：2026-11-30 · 状态：已实现（R14）

---

## 1. 一句话

旧的 `plugins/<组>/PnC.toml` + `.dll` 结构，换成 `components/*.wasm` + 清单里的 `group` 段。
**组、成员、启停三件事都保留**，只是换了一个不会执行第三方代码就能读懂的地方。

## 2. 为什么不做兼容层

三条都指向同一个结论——兼容层的成本花在"旧的东西"上，而旧的东西恰恰是要淘汰的：

1. **加载机制完全不同**。dll 靠 `dlopen` + `wbp_init`，副作用在加载时就发生；
   wasm 组件靠实例化，清单（custom section）在**不实例化**的前提下就能读完。
   两套并存的本质是保留两条"如何获得工具"的路径，等于两套权限面、两套熔断、两套超时。
2. **旧插件的权限模型更宽**。dll 能做的事由宿主进程决定（同一地址空间），
   wasm 组件由 world 静态决定（base 零 import）。并存意味着"装一个 dll 就能绕过
   wasm 的能力闸门"——这不是兼容，是留了个后门。
3. **用户规模**。仓库里只有 3 个示例插件（`file.demo` / `file.path_info` / `text_upper`），
   都是验证用的，没有真实第三方插件依赖。现在转净的成本最低。

影响说清：**旧 `plugins/` 目录不会再被新内核扫描**。目录本身不自动删除（那是用户数据），
但 `minimal_agent` 不引用 `plugin-host`。

## 3. 结构对照

| 旧（dll 插件树） | 新（wasm 组件组） |
|---|---|
| `plugins/<组>/PnC.toml` 的 `[group]` | 每个成员清单里的 `group` 段（**无中心组清单**） |
| `plugins/<组>/<插件>/PnC.toml` + `*.dll` | `components/<组件>.wasm` |
| `[group] id / name / version / priority` | `group.id / name / priority`（`version` 用成员的） |
| `[group] default_enabled` | `group.default-enabled`（缺省 true） |
| `[group] default_risk` | `group.default-risk` |
| `[group] requires_groups` | `group.requires` |
| 注册表里的组开关（`plugins.toml`） | `[components].disabled_groups`（覆盖式） |
| `plugin-host::PluginHost::build_tools` | `wpa_engine::load_components` |
| `plugin-host::status` 的 `GroupStatus` | `wpa_engine::GroupIndex::views()` |

**关键取舍：组由成员聚合，不设中心组清单。**

旧结构里"组"和"成员"两处都能写关系，于是"组说有 3 个成员、目录里躺着 4 个"是常态，
还催生了 `adopt` / `relocate` / `probe` 三个模块来处理对账。新结构里
`谁声明了 group.id = file，谁就是 file 组的成员`，没有第二份账。

## 4. 清单格式

```json
{
  "id": "file.tools",
  "name": "文件基础工具",
  "version": "0.1.0",
  "abi": "wpa@1.0.0",
  "sandbox": "base",
  "group": {
    "id": "file",
    "name": "文件",
    "priority": 10,
    "default-risk": "low",
    "requires": []
  }
}
```

写在 wasm 的 `wpa.manifest` custom section 里，**不进 WIT 契约**：

- `plugin-manifest` 是稳定层 record，加字段会让所有既有组件实例化失败；
- 组只属于装配期，组件运行期不需要知道自己在哪个组。

不写 `group` 的组件进 `unassigned` 组（与旧目录同名，UI 文案不用改）。

## 5. 启停语义（fail-closed）

```
最终启用 = 清单 default-enabled（缺省 true）
         ∧ 不在 [components].disabled_groups
         ∧ requires 闭包内每个组都存在且启用
```

- 依赖**未安装**的组 ⇒ 本组关闭（不把"缺失"当"满足"）；
- 依赖闭包**成环** ⇒ 环上及依赖环的组全部关闭（Kahn 拓扑排序查环，不靠固定点迭代——
  互相依赖的组每轮检查都通过，固定点永远收敛不了）；
- 全组被关时给一条明确 warning，不让用户对着空工具面猜。

## 6. 打包链路

```bash
# 1. 编组件（独立 workspace，产出裸组件）
cd components-src/file-tools
cargo build --target wasm32-wasip2 --release

# 2. 烧清单（裸组件 → 可装载）
windpencilagent-cli pack \
  target/wasm32-wasip2/release/file_tools.wasm \
  --id file.tools --group file --group-name 文件 \
  --name "文件基础工具" --priority 10 --risk low \
  --out components/file.tools.wasm

# 3. 自检（真装载，不跑模型）
windpencilagent-cli components
```

为什么清单必须打包期写：发现阶段**不实例化**组件，正是为了在不执行第三方代码的
前提下回答"装了什么"。让组件在 `describe()` 里自报组信息，就等于要求先跑一遍它的代码。

`pack` 拒绝对已带清单的文件重复写入——两处清单不一致时说不清以哪个为准。

## 7. 示例：三个 dll 插件 → 一个 wasm 组件

`components-src/file-tools` 提供 `file.path_info` / `file.text_upper` / `file.demo`，
工具名与旧 dll 版**完全一致**（换载体不该让提示词与历史记录失配）。

合成一个组件而不是三个，理由：

- 三个工具都是纯计算、零 import，权限面完全相同；
- 一个 base world 组件 = 一次实例化 + 一份 512KiB 线性内存；
- 拆开只是让装载期多两次实例化，组视图反而更碎。

`file.text_upper` 旧版是"声明式插件"（`exec = powershell`）。wasm 版直接在组件里
做 `to_uppercase()`，比起一个 powershell 进程快两个数量级，也不再需要 `exec` 白名单。

## 8. 已知缺口

- **旧目录不自动迁移**：已装的 `plugins/` 内容不会搬到 `components/`。示例插件已重写，
  第三方 dll 需要按新规范重编——这是"不保留兼容"的直接代价，已与用户确认。
- **热重载**：当前只在装配期扫描一次；`host.rescan` 之类还没接到 UI。
- **`wpa-desktop` 插件页**：`GroupIndex::views()` 已备好，页面接线随 `engine_thread`
  切换一起做。
