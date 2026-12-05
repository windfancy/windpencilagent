# `host.call` 方法表

组件触达外部世界的**唯一**出口。请求与响应都是 JSON 字符串；方法集演进不改 WIT。

三层闸门，缺一不可：

1. **声明**：清单 `capabilities` 必须含该方法所需能力（表见下），否则拒绝；
2. **策略**：文件走 `FsPolicy`（授权根 + 规范化 + 前缀校验 + 只读），HTTP 走
   `HttpPolicy`（scheme / 主机 / 方法白名单），网络原语走 `NetPolicy`
   （主机 + 端口 + 解析器 + 监听地址），有状态句柄还要过**归属校验**；
3. **审计**：每次调用写一行 `<data>/components/<id>/audit.jsonl`，同时进事件总线。

失败一律返回 `host-error.denied(人话)`：越权、参数错、外部失败在文案里区分，
但类型上不细分——组件为"猜是哪一类失败"写五段分支没有收益。

## 能力从哪来：声明 + 档位下限

`check()` 判的是"该组件当前是否持有某能力"，能力来自两处：

1. **清单声明**（`describe().capabilities`）——组件自己说"我要碰什么"；
2. **sandbox 档位下限**——`network` / `stateful` 表达"这个组件要出站"，
   于是网络类能力默认可用：

| sandbox | 默认能力 |
|---|---|
| `compute` | `audit`、`sysinfo` |
| `network` | 上面 + `http`、`tcp`、`udp`、`dns`、`tls` |
| `stateful` | 上面 + `tcp_stream`、`session`、`job`、`wordlist`、`listen`、`tls_identity` |
| `full` | `audit`、`sysinfo`（本仓的 `full` 只表示"带 ui/hooks 的内置组件"） |

**为什么要有下限**：windtoolkit 的组件按"主功能"声明能力，共享库
（`wt-core::net` / `auth` / `oob`）里的调用不会出现在 `capabilities` 里。实测
14 个组件里有 3 个声明缺项（`wt.auth` 缺 `tcp`、`wt.oob` 缺 `http`、
`wt.pwd` 缺 `http`）。只认声明的话，这些组件会"装上了、工具在、一调就报越权"。

**为什么不降低安全性**：网络能力的真正护栏是 `http_hosts` / `net_hosts` /
`net_ports`，**空 = 全拒**。档位只决定"能不能调用"，不决定"能连哪里"。

`kv` / `fs` / `store` / `kb` 不设下限：它们碰的是用户数据，必须显式声明。

## 状态

全部方法已实现并有测试。表中「测试」列指明验证方式：

- **单测**：参数校验 / 策略拒绝 / 句柄归属（不碰网络）
- **e2e**：起真的本地服务端，走真的 `host.call`（`crates/wpa-engine/tests/host_call_net.rs`）

## P0 本地能力

| 方法 | 能力 | 请求 | 响应 | 测试 |
|---|---|---|---|---|
| `kv_get` | `kv` | `{ns?, key}` | `{value: <json\|null>}` | 单测 |
| `kv_put` | `kv` | `{ns?, key, value}` | `{}` | 单测 |
| `kv_list` | `kv` | `{}` | `{keys: [string]}` | 单测 |
| `kv_delete` | `kv` | `{key}` | `{}` | 单测 |
| `fs_read` | `fs` | `{path, max_bytes?}` | `{path, bytes, truncated, content}` | 单测 |
| `fs_write` | `fs` | `{path, text}` | `{bytes}` | 单测 |
| `fs_list` | `fs` | `{root, recursive?, extensions?, limit?}` | `{entries: [{path, bytes, mtime_ms, dir?}]}` | 单测 |
| `audit` | `audit` | `{event, detail?}` | `{}` | 单测 |
| `sysinfo` | `sysinfo` | `{}` | `{os, arch, family}` | 单测 |
| `http` | `http` | `{method, url, headers?, body?, timeout_ms?}` | `{status, headers, body, truncated}` | 单测 |
| `http_batch` | `http` | `{requests: [...]}` | `{results: [{ok, status?, ...}\|{ok:false, error}]}` | e2e |
| `raw_store` | `store` | `{name, content, mime}` | `{path, bytes, mime}` | e2e |
| `raw_store_bytes` | `store` | `{name, content_b64, mime}` | `{path, bytes, mime}` | 单测 |
| `raw_write` | `store` | `{file, content_b64, ext?, offset?, digest?}` | `{path, written, bytes}` | 单测 |
| `raw_stat` | `store` | `{file}` | `{path, exists, bytes, mtime_ms}` | e2e |
| `kb_search` | `kb` | `{query, top?}` | `{hits: [{title, body, score}]}` | e2e |

**kv 的命名空间**：宿主按组件 id 隔离，落 `<data>/components/<id>/kv.json`；
请求里的 `ns` 只作兼容保留、**不参与路径**——组件不能借 `ns` 读写别的组件的数据。

**`raw_*` 的文件名会被清洗**：只留字母数字与 `. _ -`，且不以点开头。`../x` 会
变成 `_x`，落点永远在 `<data>/components/<id>/raw/` 下。

**`kb_search` 的分词**：中文按 bigram 切（"端口扫描" → 整串 + 端口/口扫/扫描），
标题命中权重 ×3。返回的 `body` 是命中点附近的片段，不是整篇。

## P1 网络原语

| 方法 | 能力 | 请求 | 响应 |
|---|---|---|---|
| `tcp` | `tcp` | `{host, port, tls?, payload_b64?, read_ms?, expect_bytes?, server_name?}` | `{open, banner_b64, elapsed_ms, error}` |
| `tcp_batch` | `tcp` | `{targets: [{host, port, read_ms?}], concurrency?}` | `{results: [{index, host, port, open, banner_b64, elapsed_ms, error}]}` |
| `udp` | `udp` | `{host, port, payload_b64?, read_ms?, expect_bytes?}` | `{responded, data_b64, elapsed_ms, remote, error}` |
| `dns` | `dns` | `{name, rtype, resolver?}` | `{records: [string]}` |
| `dns_query` | `dns` | `{name, qtype, resolver?}` | `{records: [{type, ttl, value}]}` |
| `tls_cert` | `tls` | `{host, port?, server_name?}` | 证书字段，见下 |

**`open=false` 不是错误**：连不上是探测的正常结果，只有越权/参数错才返回 Err。
`udp` 用 `responded` 而不是 `open`——无连接协议"没回包"不等于端口关闭。

**`tls=true` 与 `tls_cert` 都不验证书**：用途是"看对端给了什么"，不是"安全地
跟它通信"。验证会让过期/自签名资产探不出来，而那正是资产盘点要找的东西。

**`tls_cert` 返回**：`subject` / `issuer` / `common_name` / `serial` /
`alt_names` / `not_before` / `not_after` / `days_left` / `expired` /
`not_yet_valid` / `sig_alg` / `weak_signature` / `is_ca` / `self_signed`。

**DNS 解析器**：`resolver` 必须是 `[components].dns_resolvers` 里的地址
（`8.8.8.8` 或 `10.0.0.1:5353`）。不写 resolver 时，`A`/`AAAA` 走系统解析；
其它类型（MX/TXT/SRV…）必须显式给解析器——系统接口表达不了这些类型，
硬凑只会给出错误答案。

**DNS 实现**：自己发报文（UDP，TC 置位时 TCP 重查），支持压缩指针与
A/AAAA/CNAME/NS/MX/TXT/PTR/SRV/SOA/CAA。不做 DNSSEC / EDNS0 / 缓存。

## P2 有状态

句柄都是字符串，**只对开它的组件有效**（别的组件拿到会报「属于另一个组件」）。
空闲 10 分钟或超过 64 个会被自动淘汰。

| 方法 | 能力 | 请求 | 响应 |
|---|---|---|---|
| `tcp_open` | `tcp_stream` | `{host, port, tls?, server_name?, connect_ms?}` | `{handle, remote, tls}` |
| `tcp_step` | `tcp_stream` | `{handle, payload_b64?, read_ms?, expect_bytes?, no_read?}` | `{written, data_b64, closed}` |
| `tcp_close` | `tcp_stream` | `{handle}` | `{}` |
| `session_open` | `session` | `{name?, base_url?, ua?}` | `{session}` |
| `session_request` | `session` | `{session, url?, method?, headers?, body?, timeout_ms?}` | `{status, headers, body, truncated}` |
| `session_form` | `session` | `{session, url, fields, method?}` | 同上 |
| `session_cookies` | `session` | `{session}` | `{cookies: [{name, value}]}` |
| `session_close` | `session` | `{session}` | `{}` |
| `job_start` | `job` | `{kind, requests?\|targets?, concurrency?, rate_per_sec?, retries?, retry_delay_ms?, resume_id?}` | `{job_id, kind, total}` |
| `job_poll` | `job` | `{job_id, wait_ms?}` | 见下 |
| `job_cancel` | `job` | `{job_id}` | `{job_id, status: "cancelling"}` |
| `job_resume` | `job` | `{job_id}` | 同 `job_start`，或终态快照 |
| `wordlist_open` | `wordlist` | `{path\|words\|pairs}` | `{handle, kind, total}` |
| `wordlist_next` | `wordlist` | `{handle, n?}` | `{items: [string], done}` |
| `wordlist_seek` | `wordlist` | `{handle, position}` | `{}` |
| `wordlist_close` | `wordlist` | `{handle}` | `{}` |
| `listener_open` | `listen` | `{bind?, port?, id?, tls_identity?}` | `{id, bind, port}` |
| `listener_poll` | `listen` | `{id, wait_ms?}` | `{events: [{remote, bind, port, data_b64, closed}\|{remote, error}]}` |
| `listener_close` | `listen` | `{id}` | `{}` |
| `tls_identity_set` | `tls_identity` | `{name, cert_b64, key_b64}` | `{name}` |
| `tls_identity_close` | `tls_identity` | `{name}` | `{}` |

**`job_poll` 返回**：

```json
{
  "job_id": "j1", "kind": "tcp_batch", "status": "running|done|cancelled|error",
  "done": 12, "total": 100, "done_indexes": [0,1,2],
  "findings": [{"index": 0, "ok": true, "result": {"open": true, "...": "..."}}],
  "dropped": 0, "error": null,
  "started_ms": 0, "finished_ms": 0, "updated_ms": 0
}
```

`findings` 上限 2000 条，超出只累加 `dropped`（组件要全量结果就自己落盘）。
任务类型只有 `http_batch` 与 `tcp_batch`——组件要做的批量工作剥到最里层就是
这两种 IO，"扫什么、怎么判"留在组件里。

**断点续跑**：每完成一项写 `<data>/jobs/<id>.json`（含 spec 与已完成下标）。
`job_resume` 读回 checkpoint，只跑剩下的项。

**`session_*` 的 cookie**：宿主自管（name → value），`Set-Cookie` 自动收、
`Cookie` 自动带。不做域/路径匹配——一个会话对一个站点，域隔离靠出站白名单。

**`wordlist_open` 的 `path`** 要过 `FsPolicy`（字典是文件，不能借它读任意路径）；
`words` / `pairs` 直接给数组。

**`listener_open` 的 `tls_identity`**：先用 `tls_identity_set` 注册 PEM
（证书 + PKCS#8 私钥），监听器就变成 TLS 服务端。绑定地址受 `listen_bind` 限制。

## 为什么没有 `process` / `exec`

P0~P2 都不提供"组件直接起进程"。需要跑外部程序时，走领域登记的
`[[external]]` + 内核的 `use` 工具（参数是独立 argv、不经 shell、审批看到的是
结构化目标）。组件能起进程，等于把"进程白名单"这道闸门挪进沙箱里，不划算。

## 配置

网络能力默认**全关**，要开就显式写白名单（`config.toml` 的 `[components]`）：

```toml
[components]
# HTTP 出站（接口调用）
http_hosts = ["api.example.com"]
http_methods = ["GET", "HEAD"]

# 网络原语（tcp / udp / dns）—— 与 http 是两个授权面
net_hosts = ["scanme.example.com"]
net_ports = ["80", "443", "8000-8100"]
net_allow_private = false      # 字面量私网/回环地址需要它 + 白名单
dns_resolvers = ["8.8.8.8"]    # 空 = 只用系统解析（只给 A/AAAA）
listen_bind = ["127.0.0.1"]    # 空 = 只回环；不要随手写 0.0.0.0
```

## 与 windtoolkit SDK 的关系

`windtoolkit-wit` 的 `wt-wasm-sdk` 按同一套形状封装（`kv_get` 回 `{value}`、
`fs_read` 回 `{path, bytes, truncated, content}`、`tcp` 的 `banner_b64`、
`job_poll` 的 `findings[].result` 等），所以方法名与字段是**照它的调用约定**
对齐的，不是我们另起一套。

差异只有三处，均为增量：

- `fs_write`、`kv_list`、`kv_delete`：SDK 没有（它的组件不需要写文件），
  我们的内置组件需要；
- `http` 的 `headers` 用对象而不是 `[[k, v]]` 数组，组件侧更好写；
- `session_form` 的 `fields` 用对象，URL 编码由宿主做。
