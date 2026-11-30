# windPencilBot 工具面 ↔ windbot 工具面 对应清单

> 数据来源：`windPencilBot/target/release/windpencilbot.exe gen-tool-doc` 从运行时 registry 导出，
> **权威 92 个**（不是我手工数的，是程序自己报的）。
> windbot 侧：装树后 44 个（29 基座 + 15 业务），计划补齐到 72 个。

---

## 一、先说结论（这一版计划有硬伤）

| 发现 | 数量 | 说明 |
|---|---|---|
| windPencilBot 已有、windbot 已等价具备 | 25 | 基座通用层，迁移已完成 |
| **我计划里的"新工具"其实是重复发明** | **15** | 已有更强的实现，我不该重写 |
| windPencilBot 已有、**windbot 计划完全漏掉** | **47**（渗透 30 + 基座 17） | 真缺口，比我自己想的"新增 28 个"更重要 |
| 我计划里、windPencilBot 确实没有 | 13 | 这才是真增量（主要在 XSS/LFI/SSRF/CORS/IDOR/JWT/报告） |
| 两边都明确不做 | 5 | 破坏性利用类 |

**一句话**：我按"从零设计"写的 28 个新工具里，15 个是重复发明（`osint.whois`/`crt`/`subdomain` = `recon.whois`/`detection.ct`/`detection.dns` 等），而 windPencilBot 真正有而 windbot 没有的 30 个渗透能力，我一个都没提。

---

## 二、表 A：windPencilBot 92 个 → windbot 落位

图例：`✅已具备` = windbot 现有等价工具；`⚠️重复发明` = 我计划里重写了一遍；`❌计划缺失` = 两边都要补；`⛔不做` = 有意识的边界。

### A1. 基座通用层（37 个）

| # | windPencilBot | windbot | 状态 |
|---|---|---|---|
| 1 | `util.echo` | `util.echo` | ✅ |
| 2 | `net.http` | `net.http` | ✅ |
| 3 | `net.dns` | `net.dns` | ✅ |
| 4 | `file.read` | `file.read` | ✅ |
| 5 | `file.write` | `file.write` | ✅ |
| 6 | `os.exec` | `os.exec` | ✅ |
| 7 | `sandbox.python` | `sandbox.python` | ✅ |
| 8 | `sandbox.pip` | `sandbox.pip` | ✅ |
| 9 | `shell.run` | `shell.run` | ✅ |
| 10 | `shell.jobs` | `shell.jobs` | ✅ |
| 11 | `shell.sessions` | `shell.sessions` | ✅ |
| 12-19 | `ws.create/list/switch/remove/info/record/memory.append/memory.read` | 同名 8 个 | ✅ |
| 20 | `kb.search` | `kb.search` | ✅ |
| 21 | `enc.transform` | `text.codec` | ✅（windbot 更强：多 5 种编码） |
| 22 | `kb.get` | — | ❌ |
| 23 | `kb.add` | — | ❌ |
| 24 | `kb.delete` | — | ❌ |
| 25 | `kb.import` | — | ❌ |
| 26 | `llm.profiles` | — | ❌（windbot 只能手改 config.toml） |
| 27 | `llm.test` | — | ❌ |
| 28 | `task.create` | — | ❌ |
| 29 | `task.update` | — | ❌ |
| 30 | `task.get` | — | ❌ |
| 31 | `task.list` | — | ❌ |
| 32 | `task.todo` | — | ❌ |
| 33 | `goal.state` | — | ❌ |
| 34 | `session.search` | — | ❌（windbot 无跨会话检索） |
| 35 | `skill.load` | — | ❌（windbot 有技能目录但没有按需加载工具） |
| 36 | `plan.exit` | — | ❌（windbot 有 plan.phase，但不是"计划评审门"） |
| 37 | `subagent.spawn` | — | ❌（windbot 无子代理） |

**基座层：已具备 21，缺 16。** 注意这 16 个里 `task.*`（5）、`goal.state`、`subagent.spawn`、`plan.exit` 是**能力级缺失**，不是工具数问题——windbot 基座确实没有任务看板、目标状态机、子代理、计划评审门。

### A2. 侦察 / 发现（14 个）

| # | windPencilBot | windbot 现状 | windbot 计划 | 状态 |
|---|---|---|---|---|
| 38 | `scan.port` | `recon.sweep` | — | ✅ |
| 39 | `net.ping-sweep` | `recon.alive`（TCP 版） | — | ✅（实现不同，能力等价） |
| 40 | `scan.finger` | `recon.finger` | — | ✅ |
| 41 | `recon.whois` | — | `osint.whois` | ⚠️ **重复发明** |
| 42 | `detection.ct` | — | `osint.crt` | ⚠️ **重复发明** |
| 43 | `detection.dns` | — | `osint.subdomain` | ⚠️ **重复发明** |
| 44 | `detection.dir` | — | `probe.brute` | ⚠️ **重复发明**（原版更强：扩展名变体/状态码白名单/长度排除） |
| 45 | `detection.permute` | — | — | ❌ 缺（子域置换，`amass alterations` 移植） |
| 46 | `detection.vhost` | — | — | ❌ 缺（虚拟主机爆破，双基线差分） |
| 47 | `recon.crawl` | — | — | ❌ 缺（同域爬虫：链接/表单/邮箱/注释/JS 清单） |
| 48 | `recon.js-endpoints` | — | — | ❌ 缺（JS 提 API/Key/Token/私钥） |
| 49 | `recon.ip-info` | — | — | ❌ 缺（IP 归属/ASN） |
| 50 | `recon.localnet` | — | — | ❌ 缺（本机网卡/ARP/路由） |
| 51 | `web.search` | — | `osint.dork`（只生成语法不搜） | ❌ 缺（真搜索：DuckDuckGo Lite） |

### A3. Web 配置类扫描（8 个，nikto 提炼）

| # | windPencilBot | windbot 计划 | 状态 |
|---|---|---|---|
| 52 | `scan.web-banner` | —（`recon.finger` 只取摘要，不做默认页判定） | ❌ 缺 |
| 53 | `scan.web-outdated` | — | ❌ 缺（**版本→CVE/EOL 比对**，很有价值） |
| 54 | `scan.web-files` | `probe.soft404` | ⚠️ **重复发明** |
| 55 | `scan.web-methods` | `webvuln.methods` | ⚠️ **重复发明** |
| 56 | `scan.web-robots` | — | ❌ 缺 |
| 57 | `scan.web-listing` | — | ❌ 缺（目录列表泄露） |
| 58 | `scan.web-auth` | `authz.basic`（部分） | 📋 部分覆盖 |
| 59 | `scan.web-headers` | `webvuln.headers` | ⚠️ **重复发明** |

### A4. 会话式浏览（5 个，这块我判断错了）

| # | windPencilBot | 说明 | 状态 |
|---|---|---|---|
| 60 | `web.open` | 命名会话 + 内存 Cookie 池 | ⚠️ 我计划 `probe.session` 是**重复发明** |
| 61 | `web.get` | 带 `session` 参数复用 Cookie | ⚠️ 同上 |
| 62 | `web.form` | 会话内提交表单（解析缓存页表单） | ⚠️ 同上 |
| 63 | `web.cookies` | 查看/清除会话 Cookie | ⚠️ 同上 |
| 64 | `web.close` | 释放会话 | ⚠️ 同上 |

**这组是我最该认的错**：我在清单里写"基座完全没有会话维持，这是最硬的缺口"——对 windbot 基座成立，但 windPencilBot 早用"内存 SessionPool + 6 个 `web.*` 工具"解决了，而且比我的方案（`.session/*.json` 文件 + 脚本读写）干净得多。**应该直接迁移这 5 个工具，而不是新写 `probe.session`。**

### A5. 漏洞验证 / 利用（8 个）

| # | windPencilBot | windbot 计划 | 状态 |
|---|---|---|---|
| 65 | `scan.poc` | `exploit.http_poc` | ✅ |
| 66 | `scan.poc-batch` | — | ❌ 缺（多目标 × 多 POC 并发） |
| 67 | `scan.poc-exploit` | — | ⛔ 不做（按正则提取响应敏感数据回传） |
| 68 | `scan.template` | — | ❌ 缺 |
| 69 | `scan.host-vuln` | — | ❌ 缺（端口→服务版本→风险知识库比对） |
| 70 | `scan.sqlmap` | `webvuln.sqli` | 📋 **计划更弱**：它六类技术（error/boolean/time/UNION/stacked/inline）+ 5 种通道（query/form/JSON/Cookie/header），我只计划 3 种 |
| 71 | `scan.sqlmap-inject` | `webvuln.sqli` | 📋 等价 |
| 72 | `scan.sqlmap-exploit` | — | ⛔ 不做（dump/文件/OS 命令/注册表） |

### A6. 模板引擎（4 个）

| # | windPencilBot | 说明 | 状态 |
|---|---|---|---|
| 73 | `tmpl.parse` | YAML 子集解析校验（零依赖自研） | ❌ 缺 |
| 74 | `tmpl.scan` | matchers(status/word/regex/binary/dsl) + extractors + payloads | ❌ 缺 |
| 75 | `tmpl.workflow` | 工作流编排 + 子模板变量注入 | ❌ 缺 |
| 76 | `tmpl.kb` | 知识库关联模板扫描 | ❌ 缺 |

这 4 个 + `scan.template` = **一整套 nuclei 语义引擎**，我计划里完全没有。它是"用模板描述漏洞"的扩展机制，比硬编码 10 个 `webvuln.*` 更能长期演进。

### A7. 口令 / 凭据（10 个）

| # | windPencilBot | windbot 计划 | 状态 |
|---|---|---|---|
| 77 | `pwd.http-form` | `authz.formlogin` | ⚠️ **重复发明**（原版支持 `^USER^/^PASS^` 模板 + `S=/F=` 条件） |
| 78 | `pwd.http-basic` | `authz.basic` | ⚠️ **重复发明** |
| 79 | `pwd.ftp` | — | ❌ 缺（FTP 协议自研） |
| 80 | `pwd.redis` | — | ❌ 缺 |
| 81 | `pwd.mysql` | — | ❌ 缺（线协议 + native_password） |
| 82 | `pwd.mssql` | — | ❌ 缺（TDS login7 自研） |
| 83 | `pwd.postgres` | — | ❌ 缺（cleartext + md5） |
| 84 | `pwd.winrm` | — | ❌ 缺（SOAP + NTLMv2，还支持 pass-the-hash + 执行） |
| 85 | `hash.identify` | — | ❌ 缺 |
| 86 | `hash.crack` | — | ⛔ 计划明确不做 |

**多协议爆破这 6 个是硬缺口**，而且都是自研协议（无外部程序），完全符合你的铁律。

### A8. 载荷 / 字典 / 传输（7 个）

| # | windPencilBot | 说明 | 状态 |
|---|---|---|---|
| 87 | `payload.reverse-shell` | 6 种语言模板生成（纯文本不执行） | ⛔/📋 计划未提 |
| 88 | `wordlist.mutate` | 字典变形（大小写/年份/后缀/拼接） | ❌ 缺 |
| 89 | `web.harvest-words` | CEWL 型：页面正文提密码词 | ❌ 缺 |
| 90 | `transfer.download` | HTTP 下载落盘（限 data/ 白名单） | ❌ 缺 |
| 91 | `transfer.upload` | multipart 上传（限 data/ 源） | ⛔ 不做 |
| 92 | `socks.http` | SOCKS5 代理请求（RFC 1928 自研） | ❌ 缺 |

---

## 三、表 B：我计划的 43 个 → windPencilBot 有没有

| 我计划的新工具 | windPencilBot 对应 | 判定 |
|---|---|---|
| `osint.whois` | `recon.whois` | ❌ 重复 |
| `osint.crt` | `detection.ct` | ❌ 重复 |
| `osint.subdomain` | `detection.dns` | ❌ 重复 |
| `osint.dork` | —（`web.search` 是真搜索，不是语法生成） | ✅ 真增量 |
| `probe.soft404` | `scan.web-files`（内含软 404 基线） | ❌ 重复 |
| `probe.brute` | `detection.dir` | ❌ 重复 |
| `probe.session` | `web.open/get/form/cookies/close` | ❌ 重复 |
| `probe.diff` | 内部实现于 `scan.sqlmap`，未暴露为通用工具 | ✅ 真增量（通用化有价值） |
| `probe.reflect` | — | ✅ 真增量 |
| `probe.timeblind` | `scan.sqlmap` 的 time 技术（非通用工具） | ✅ 真增量 |
| `webvuln.methods` | `scan.web-methods` | ❌ 重复 |
| `webvuln.headers` | `scan.web-headers` | ❌ 重复 |
| `webvuln.cookie` | —（`web.cookies` 只是查看会话 Cookie，不是属性审计） | ✅ 真增量 |
| `webvuln.sqli` | `scan.sqlmap` + `-inject` | ❌ 重复且**更弱** |
| `webvuln.xss` | — | ✅ **真增量** |
| `webvuln.lfi` | — | ✅ **真增量** |
| `webvuln.cmdinj` | — | ✅ **真增量** |
| `webvuln.ssrf` | — | ✅ **真增量** |
| `webvuln.redirect` | — | ✅ 真增量 |
| `webvuln.cors` | — | ✅ 真增量 |
| `authz.formlogin` | `pwd.http-form` | ❌ 重复 |
| `authz.basic` | `pwd.http-basic` | ❌ 重复 |
| `authz.jwt` | — | ✅ 真增量 |
| `authz.idor` | — | ✅ 真增量 |
| `authz.default` | `scan.web-auth`（只 Basic 默认域） | ⚠️ 部分重复 |
| `report.findings` | — | ✅ 真增量 |
| `report.render` | — | ✅ 真增量 |
| `report.evidence` | — | ✅ 真增量 |

**统计：重复 15，真增量 13。**

真增量全部集中在三块：
1. **Web 漏洞面**：XSS / LFI / 命令注入 / SSRF / 开放重定向 / CORS / Cookie 审计（windPencilBot 只有 SQLi 和配置类）
2. **认证侧**：JWT / IDOR
3. **报告产出**：3 个工具（windPencilBot 完全没有）

---

## 四、修正后的方案

### 4.1 三步走（不是"新增 28 个"）

| 步 | 内容 | 数量 | 性质 |
|---|---|---|---|
| **第 1 步：迁已有** | 把 windPencilBot 自研的 30 个渗透工具搬成树包声明（大部分是 Rust 代码 → 需要打包成 python 脚本或 primitive 包装，见 4.2） | 30 | 补漏 |
| **第 2 步：补真增量** | XSS/LFI/cmdinj/SSRF/redirect/CORS/cookie + JWT/IDOR + report×3 + probe.diff/reflect/timeblind/dork | 13 | 真新增 |
| **第 3 步：删重复** | 砍掉 15 个重复发明，直接复用迁移来的实现 | −15 | 减负 |

### 4.2 迁移的技术障碍（必须提前说清）

windPencilBot 的渗透工具是 **Rust 原生实现**（`ext-nikto`/`ext-sqlmap`/`feat-redteam`/`feat-nuclei`），而 windbot 的设计是"**装树不编译**"，业务能力全部由 `PnC.toml` + 脚本描述。

两者冲突，只有三条路：

| 路线 | 做法 | 代价 | 评价 |
|---|---|---|---|
| **A. 重写成 Python 脚本** | 把 Rust 逻辑用 python 重写，随树包分发 | 30 个工具 × 平均 300-800 行；协议实现（TDS/NTLMv2/MySQL 线协议/SOCKS5）重写风险高 | 工作量大，但符合"装树不编译" |
| **B. 改 windbot 的插口** | 允许树包携带 **WASM 组件**（非 Python），或允许 `primitive` 注册 Rust 动态库 | 要动基座 ABI，破坏"数据包"模型 | 架构改动，但性能与复用最好 |
| **C. 双轨** | 高复杂度协议类（pwd.mysql/mssql/postgres/winrm/socks/tmpl 引擎）走 B，简单 HTTP 类走 A | 两套机制并存 | 现实，但要承担复杂度 |

**我的建议是 C**，但要先确认一件事：**你希望 windbot 的树包最终是"纯数据+脚本"，还是允许携带编译产物（.dll/.wasm）？** 这决定了路线。

### 4.3 补完后工具数

| 项 | 数 |
|---|---|
| windbot 基座工具 | 29 |
| 从 windPencilBot 迁入（渗透） | 30 |
| 真增量（渗透） | 13 |
| windbot 基座缺的能力（task/kb 写/子代理/skill.load 等） | 17 |
| **合计** | **89** |

这个数字接近 windPencilBot 的 92（差 3 个是明确不做的：`scan.poc-exploit`、`scan.sqlmap-exploit`、`hash.crack`）。

---

## 五、需要你定的两件事

1. **迁移路线**：A（全 Python 重写）/ B（允许 WASM 或动态库插件）/ C（双轨，我的建议）。
2. **基座缺口 17 个**（task.* 5、goal.state、subagent.spawn、plan.exit、kb.get/add/delete/import、llm.profiles/test、session.search、skill.load）要不要一并补？
   这些不是渗透树能力，是基座能力——但 windPencilBot 有，windbot 没有，用户从 windPencilBot 迁过来会感觉"变弱了"。

---

## 附：本次核对的原始数据

- windPencilBot 权威工具数：**92**（`gen-tool-doc` 从 registry 导出，落 `target/gen/docs/工具目录.md`）
- windbot 装树后：**44**（29 基座 + 15 业务）
- 我上一版计划的"新增 28 个"，实际重复 15 个、真增量 13 个
- 三个扩展包的实现方式：`ext-nikto` / `ext-sqlmap` / `feat-nuclei` **均为 Rust 原生，不调外部程序**（已核对源码，无 `Command::new`）
