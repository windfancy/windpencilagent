# `host.call` 方法表

组件触达外部世界的**唯一**出口。请求与响应都是 JSON 字符串；方法集演进不改 WIT。

三层闸门，缺一不可：

1. **声明**：清单 `capabilities` 必须含该方法所需能力（表见下），否则拒绝；
2. **策略**：文件走 `FsPolicy`（授权根 + 规范化 + 前缀校验 + 只读），
   出站走 `HttpPolicy`（scheme / 主机 / 方法白名单 + 超时与体积上限 + 不跟重定向）；
3. **审计**：每次调用写一行 `<data>/components/<id>/audit.jsonl`，同时进事件总线。

失败一律返回 `host-error.denied(人话)`：越权、参数错、外部失败在文案里区分，
但类型上不细分——组件为"猜是哪一类失败"写五段分支没有收益。

## 状态

| 批 | 含义 |
|---|---|
| ✅ | 已实现并有单测 |
| ⏳ | 已规划，未实现（调用会返回「尚未实现（P1/P2）」） |

## P0（本地能力，无网络原语）

| 方法 | 能力 | 请求 | 响应 | 状态 |
|---|---|---|---|---|
| `kv_get` | `kv` | `{ns?, key}` | `{value: <json|null>}` | ✅ |
| `kv_put` | `kv` | `{ns?, key, value}` | `{}` | ✅ |
| `kv_list` | `kv` | `{}` | `{keys: [string]}` | ✅ |
| `kv_delete` | `kv` | `{key}` | `{}` | ✅ |
| `fs_read` | `fs` | `{path, max_bytes?, binary?}` | `{path, bytes, truncated, content}` | ✅（文本；`binary=true` 暂拒） |
| `fs_write` | `fs` | `{path, text}` | `{bytes}` | ✅（只读会话拒绝） |
| `fs_list` | `fs` | `{root, recursive?, extensions?, limit?}` | `{entries: [{path, bytes, mtime_ms}]}` | ✅ |
| `audit` | `audit` | `{event, detail?}` | `{}` | ✅ |
| `sysinfo` | `sysinfo` | `{}` | `{os, arch, family}` | ✅（故意不含用户名/环境变量） |
| `http` | `http` | `{method, url, headers?, body?, timeout_ms?}` | `{status, headers, body, truncated}` | ✅ |
| `http_batch` | `http` | `{requests: [...]}` | `{responses: [...]}` | ⏳ |
| `raw_store` / `raw_store_bytes` / `raw_stat` | `store` | 见下 | 见下 | ⏳ |
| `kb_search` | `kb` | `{query, limit?}` | `{hits: [{title, body, score}]}` | ⏳ |

**kv 的命名空间**：宿主按组件 id 隔离，落 `<data>/components/<id>/kv.json`；
请求里的 `ns` 只作兼容保留，**不参与路径**——组件不能借 `ns` 读写别的组件的数据。

## P1（网络原语，需单独 scope）

| 方法 | 能力 | 状态 |
|---|---|---|
| `tcp` / `tcp_batch` | `tcp` | ⏳ |
| `udp` | `udp` | ⏳ |
| `dns` / `dns_query` | `dns` | ⏳ |
| `tls_cert` | `tls` | ⏳ |

## P2（有状态：长连接 / 作业 / 字典 / 监听）

| 方法 | 能力 | 状态 |
|---|---|---|
| `session_open` / `session_request` / `session_form` / `session_cookies` / `session_close` | `session` | ⏳ |
| `tcp_open` / `tcp_step` / `tcp_close` | `tcp_stream` | ⏳ |
| `job_start` / `job_poll` / `job_cancel` / `job_resume` | `job` | ⏳ |
| `wordlist_open` / `wordlist_next` / `wordlist_seek` / `wordlist_close` | `wordlist` | ⏳ |
| `listener_open` / `listener_poll` / `listener_close` | `listen` | ⏳ |
| `tls_identity_set` / `tls_identity_close` | `tls_identity` | ⏳ |

## 与 windtoolkit SDK 的关系

`windtoolkit-wit` 的 `wt-wasm-sdk` 已经按同一套形状封装（`kv_get` 返回
`{value}`、`fs_read` 返回 `{path, bytes, truncated, content}` 等），所以
P0 的方法名与字段是**照它的调用约定**对齐的，不是我们另起一套。

差异只有两处，均为增量：

- `fs_write`、`kv_list`、`kv_delete`：SDK 没有（它的组件不需要写文件），
  我们的内置组件需要（记忆、技能）；
- `http` 的 `headers` 用对象而不是 `[[k,v]]` 数组，组件侧更好写。

## 为什么没有 `process` / `exec`

P0~P2 都不提供"组件直接起进程"。需要跑外部程序时，走领域登记的
`[[external]]` + 内核的 `use` 工具（参数是独立 argv、不经 shell、审批看到的是
结构化目标）。组件能起进程，等于把"进程白名单"这道闸门挪进沙箱里，不划算。
