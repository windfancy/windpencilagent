# 组件开发指南（`wt@1.0.0`）

> 契约在 [`crates/wasm-host/wit-wt/`](../crates/wasm-host/wit-wt)；
> 能力方法表在 [`wt-host-call.md`](wt-host-call.md)。
> 想把本机现成的命令行程序接进来，看本文 §八，不用写 wasm。

## 一、先选 world

| world | 导出 | 适用 |
|---|---|---|
| `compute-plugin` | `core` | 纯计算：哈希、编解码、规则审计。**不 import host** |
| `plugin` | `core` + `import host` | 工具组件（第三方组件基本都是这一类） |
| `plugin-full` | `core` + `ui` + `hooks` | 有独立页面、或要在流程前后改道 |

装的时候宿主先试 `plugin-full`、失败再退 `plugin`，所以"导出多的"不会被误判成纯工具。

## 二、最小骨架

```toml
# Cargo.toml
[lib]
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = { version = "0.57.1", default-features = false,
                features = ["macros", "realloc", "bitflags", "macro-string"] }
```

```rust
// src/lib.rs
wit_bindgen::generate!({
    path: "../../crates/wasm-host/wit-wt",
    world: "plugin",
});

use exports::windtoolkit::wt::core::{
    Guest, PluginManifest, PromptSection, ToolError, ToolReply, ToolRequest, ToolSpec,
};
use windtoolkit::wt::types::{DetailBody, RiskTier};

struct MyPlugin;

impl Guest for MyPlugin {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "vendor.thing".into(),        // 必须带命名空间
            name: "我的组件".into(),
            version: "0.1.0".into(),
            abi: "wt@1.0.0".into(),
            sandbox: "compute".into(),        // compute / network / stateful / full
            description: "一句话说明".into(),
            capabilities: vec![],             // 要 kv 就写 "kv"，要文件写 "fs"
            min_host_version: None,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "thing.do".into(),
            brief: "一行摘要（只给 UI）".into(),
            description: "给模型的完整语义：何时用、何时不用".into(),
            input_schema: r#"{"type":"object","required":["text"],
                "properties":{"text":{"type":"string"}}}"#.into(),
            capabilities: vec![],
            risk: RiskTier::Low,
            concurrency_safe: true,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier { RiskTier::Low }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            "thing.do" => Ok(ToolReply {
                ok: true,
                summary: "做完了".into(),
                detail: Some(DetailBody::Text(req.args)),
                duration_ms: 0,
            }),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    fn prompt_sections() -> Vec<PromptSection> { vec![] }
    fn settings() -> String { "{}".into() }   // 配置卡片：JSON，见 §五
    fn shutdown() {}
}

export!(MyPlugin);
```

## 三、要能力就"声明 + 调用"

清单的 `capabilities` 是**声明**，`host.call` 是**调用**；两处都得有，缺一不可。

```rust
// capabilities: vec!["kv".into()]
fn remember(key: &str, value: &str) -> Result<(), String> {
    windtoolkit::wt::host::call(
        "kv_put",
        &format!(r#"{{"key":"{}","value":"{}"}}"#, esc(key), esc(value)),
    )
    .map(|_| ())
    .map_err(|e| format!("{e:?}"))
}
```

方法名与请求/响应形状见 [`wt-host-call.md`](wt-host-call.md)。
参数没有编译期类型，宿主会严格校验并在错误里指明缺哪个键——**别自己猜形状**。

网络能力的声明名与本地不同：`tcp` / `udp` / `dns` / `tls` 是 P1 一次性探测，
`tcp_stream` / `session` / `job` / `wordlist` / `listen` / `tls_identity` 是 P2
有状态句柄。要哪一类就在 `capabilities` 里写哪一个。

## 四、要页面就导出 `ui`

```rust
impl exports::windtoolkit::wt::ui::Guest for MyPlugin {
    fn views() -> Vec<exports::windtoolkit::wt::ui::View> {
        use exports::windtoolkit::wt::ui::{Block, Row, Stat, View};
        vec![View {
            id: "vendor.thing.list".into(),   // 必须以组件 id 开头
            title: "我的页".into(),
            desc: "一句话副标题".into(),
            icon: "plug".into(),
            order: 200,                        // 组件页从 100 起
            actions: vec!["components.rescan".into()],  // 宿主动作白名单里的名字
            blocks: vec![
                Block::Stats(vec![Stat { label: "条数".into(), value: "3".into(), hint: "".into() }]),
                Block::Entries(vec![Row {
                    key: "r1".into(),
                    cells: vec!["一行".into()],
                    tone: "ok".into(),
                    actions: vec![],
                }]),
            ],
        }]
    }
}
```

三条硬约束：页 id 必须以组件 id 为前缀；动作名必须在宿主动作表里（否则该行降级为
不可点）；`views()` 必须**纯读、幂等、快**——宿主每次刷新页面都会调它。

## 五、配置卡片

`settings()` 返回 JSON 字符串（不是 typed schema，这样第三方组件不必跟着宿主升级）：

```json
{"cards":[{"id":"basic","title":"基本","desc":"","page":"config.capability",
  "fields":[{"key":"limit","label":"上限","help":"改了立刻生效",
             "kind":{"slider":[1,100]},"section":"basic","restart":false}]}]}
```

`kind` 的取值：`"text"` / `"secret"` / `"boolean"` / `"items"` /
`{"path":true}`（选目录）/ `{"path":false}` / `{"int":[min,max]}` /
`{"float":[min,max]}` / `{"slider":[min,max]}` / `{"choice":["a","b"]}`。

## 六、编译、打包、验收

```bash
rustup target add wasm32-wasip2
cd components-src/mycomp && cargo build --target wasm32-wasip2 --release

# 可选：把清单烧进 custom section（发现阶段不实例化也能列出名字）
windpencilagent-tui.exe pack target/wasm32-wasip2/release/mycomp.wasm \
  --id vendor.thing --name "我的组件" --sandbox compute \
  --out ../../components/vendor.thing.wasm

windpencilagent-tui.exe components   # 装了几个、几个工具、出站策略
windpencilagent-tui.exe ui-views     # 12 页 + 被拒的页面声明
```

## 七、故障对照

| 现象 | 原因 | 处理 |
|---|---|---|
| 装载失败 `describe() 失败` | 组件 trap（多因 panic） | 看 `components` 自检输出；组件内别 panic |
| 装载失败 `实例化失败` | 导出面与 world 不符 | `plugin-full` 要同时有 `ui` 与 `hooks`，否则用 `plugin` |
| 工具调用返回「越权」 | 清单没声明该能力 | 在 `describe().capabilities` 里加 `kv` / `fs` / `http` |
| 工具调用返回「参数不合法」 | `host.call` 的 payload 形状不对 | 对照 `wt-host-call.md` |
| 页面不出现 | 页 id 没带组件前缀，或动作名未登记 | 看 `ui-views` 的被拒声明 |
| 页面不刷新 | `views()` 读了缓存/静态数据 | 每次调用都要重新读自己的存储 |
| 文件写入失败 | `[components].fs_roots` 没包含该目录 | 加到配置里（空 = 全拒） |
| 网络调用返回「主机不在 net_hosts」 | 网络主机白名单没写这个主机 | 写进 `[components].net_hosts`（与 `http_hosts` 是两张表） |
| 网络调用返回「端口不在 net_ports」 | 端口没授权 | 写 `"443"` 或区间 `"8000-8100"` |
| 连 127.0.0.1 被拒 | 私网地址默认禁止 | 白名单里写字面量 + `net_allow_private = true` |
| DNS 返回「需要显式 resolver」 | MX/TXT 等类型系统解析给不了 | 在 `dns_resolvers` 里加解析器，请求里带 `resolver` |
| 「句柄不存在或已关闭」 | 空闲超 10 分钟被 TTL 淘汰，或组件重启了 | 重新 `*_open`；别把句柄当永久凭证 |
| 「句柄属于另一个组件」 | 句柄跨组件复用 | 句柄只对开它的组件有效，这是刻意的 |

## 八、不写 wasm：把现成程序接进来

领域可以在 `domain.toml` 里登记本机程序，模型通过 `use` 转调：

```toml
[[external]]
kind = "exe"
namespace = "ext"
path = "C:/Tools/cleaner.exe"
name = "清理器"
usage = "清理临时目录"
risk = "high"
args = ["--dir", "{dir}", "--level", "{level}"]
[external.params.dir]
desc = "目标目录"
required = true
```

参数是独立 argv、不经 shell；审批卡片上看到的是"目标工具 + 结构化参数"，
而不是一条不明所以的命令串。
