//! 真实的出站能力：`http` 与 `process` 两道闸门。
//!
//! ## 为什么在 `wpa-engine` 而不是 `wpa-core`
//!
//! `wpa-core` 的依赖纪律是"能被任何前端嵌进去"：不拖 `reqwest`、不拖网络栈。
//! 出站能力天然带业务判断（哪些域名算白名单、哪些可执行文件算安全），属于
//! **装配层的策略**，所以实现放在这里，通过 `ComponentServices` 注入宿主。
//!
//! ## 默认姿态：全拒
//!
//! 两个策略的默认值都是空清单。`EgressServices::default()` 不会让任何组件
//! 多出一个字节的出站能力——"接上真实服务"不等于"默认放开"。
//!
//! ## 已知限制（写在文档里，而不是假装没有）
//!
//! - **不做 DNS 重绑定防护**：`localhost` / 私有网段 / IP 字面量按**字符串**判定，
//!   域名解析出的地址不复查。要根治得换自定义 resolver（把解析结果钉死到 IP
//!   再发请求），代价是 TLS SNI 要自己处理，本轮不做。
//! - **端口不单独授权**：白名单按主机名匹配，同一主机的任意端口都放行。
//!   想收紧就把端口写进主机名（`api.example.com:8443`），匹配时按整串比较。
//! - **沙箱不是内核隔离**：进程执行只是"白名单 + 无 shell + 超时"，被允许的
//!   程序本身能做什么，取决于操作系统权限。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use wasm_host::{
    ComponentServices, ExecRequest, ExecResult, HttpRequest, HttpResponse, ServiceError,
};

// ---------------------------------------------------------------------------
// HTTP 策略
// ---------------------------------------------------------------------------

/// 主机规则：`api.example.com`（精确）或 `*.example.com`（含任意子域）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRule(String);

impl HostRule {
    pub fn new(rule: impl Into<String>) -> Self {
        Self(rule.into().trim().to_ascii_lowercase())
    }

    fn matches(&self, host: &str) -> bool {
        match self.0.strip_prefix("*.") {
            // 通配符只覆盖**子域**：`*.example.com` 不含 `example.com` 本身，
            // 否则一条通配会顺带把根域也放开，超乎配置者的本意。
            Some(suffix) => host.len() > suffix.len() && host.ends_with(suffix) && {
                let idx = host.len() - suffix.len();
                host.as_bytes()[idx - 1] == b'.'
            },
            None => self.0 == host,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpPolicy {
    /// 允许的 URL scheme。默认只有 `https`。
    pub schemes: BTreeSet<String>,
    /// 允许的主机。**空 = 全拒**。
    pub hosts: Vec<HostRule>,
    /// 允许的方法。默认只读（`GET` / `HEAD`）。
    pub methods: BTreeSet<String>,
    /// 单次请求的墙钟上限（请求方可以更短，但不能更长）。
    pub max_timeout_ms: u64,
    /// 响应体上限；超出截断并置 `truncated`。
    pub max_body_bytes: usize,
    /// 是否跟随重定向。默认**不跟**：重定向是绕过主机白名单的经典手法
    /// （白名单域名 302 到内网地址），要跟就必须逐跳重新校验，本轮直接不跟。
    pub follow_redirects: bool,
    /// 是否允许回环/私有地址。默认否——除非白名单里显式写了该字面量。
    pub allow_private: bool,
}

impl Default for HttpPolicy {
    fn default() -> Self {
        Self {
            schemes: BTreeSet::from(["https".to_string()]),
            hosts: Vec::new(),
            methods: BTreeSet::from(["GET".to_string(), "HEAD".to_string()]),
            max_timeout_ms: 15_000,
            max_body_bytes: 1024 * 1024,
            follow_redirects: false,
            allow_private: false,
        }
    }
}

/// 一次通过校验的请求。
pub struct CheckedRequest {
    pub method: reqwest::Method,
    pub url: reqwest::Url,
    pub timeout: Duration,
}

impl HttpPolicy {
    pub fn allow_host(mut self, rule: impl Into<String>) -> Self {
        self.hosts.push(HostRule::new(rule));
        self
    }

    pub fn allow_method(mut self, m: impl Into<String>) -> Self {
        self.methods.insert(m.into().to_ascii_uppercase());
        self
    }

    /// 校验并规范化一次请求。所有拒绝都返回 [`ServiceError::Denied`]
    /// ——再试一百次也不会变的那种。
    pub fn check(&self, req: &HttpRequest) -> Result<CheckedRequest, ServiceError> {
        let method_s = req.method.trim().to_ascii_uppercase();
        if !self.methods.contains(&method_s) {
            return Err(ServiceError::denied(format!(
                "方法 `{method_s}` 未授予（允许：{}）",
                join(&self.methods)
            )));
        }
        let method = reqwest::Method::from_bytes(method_s.as_bytes())
            .map_err(|_| ServiceError::invalid(format!("非法 HTTP 方法：{method_s}")))?;

        let url = reqwest::Url::parse(req.url.trim())
            .map_err(|e| ServiceError::invalid(format!("URL 不合法：{e}")))?;

        let scheme = url.scheme().to_ascii_lowercase();
        if !self.schemes.contains(&scheme) {
            return Err(ServiceError::denied(format!(
                "scheme `{scheme}` 未授予（允许：{}）",
                join(&self.schemes)
            )));
        }
        // 带账号密码的 URL 会被 reqwest 直接用于 Basic 认证：拒绝，
        // 免得组件把凭据塞进 URL 里绕过"谁来管密钥"的约定。
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ServiceError::denied("URL 不得内嵌用户名/口令"));
        }

        let host = url
            .host_str()
            .ok_or_else(|| ServiceError::invalid("URL 没有主机名"))?
            .trim_end_matches('.')
            .to_ascii_lowercase();

        let literal = host.parse::<std::net::IpAddr>().is_ok()
            || host == "localhost"
            || host.ends_with(".localhost");
        if literal && !self.allow_private {
            // 字面量地址要么在白名单里显式出现（那是配置者的决定），要么拒绝。
            if !self.hosts.iter().any(|r| r.matches(&host)) {
                return Err(ServiceError::denied(format!(
                    "`{host}` 是回环/字面量地址，未显式列入白名单"
                )));
            }
        } else if !self.hosts.iter().any(|r| r.matches(&host)) {
            return Err(ServiceError::denied(format!(
                "主机 `{host}` 不在白名单内（{} 条规则）",
                self.hosts.len()
            )));
        }

        if req.headers.len() > 64 {
            return Err(ServiceError::invalid("请求头过多（上限 64）"));
        }
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
                return Err(ServiceError::invalid(format!(
                    "不得自行设置 `{k}` 头（由客户端决定）"
                )));
            }
            if v.len() > 8 * 1024 {
                return Err(ServiceError::invalid(format!(
                    "请求头 `{k}` 过长（上限 8KiB）"
                )));
            }
        }
        if req.body.as_ref().map(|b| b.len()).unwrap_or(0) > self.max_body_bytes {
            return Err(ServiceError::invalid(format!(
                "请求体超过上限（{} 字节）",
                self.max_body_bytes
            )));
        }

        // 请求方要更长的时间可以更短不行：上限是策略给的，不是调用方给的。
        let timeout = Duration::from_millis(req.timeout_ms.clamp(1, self.max_timeout_ms));
        Ok(CheckedRequest {
            method,
            url,
            timeout,
        })
    }
}

// ---------------------------------------------------------------------------
// 进程策略
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ExecPolicy {
    /// 允许执行的程序（**绝对路径**，构造时按原样保存，比较时两侧都规范化）。
    /// 空 = 全拒。
    pub programs: Vec<PathBuf>,
    /// 允许作为 `current_dir` 的根。空 = 只接受"不指定"。
    pub cwd_roots: Vec<PathBuf>,
    /// 单次执行墙钟上限。
    pub max_timeout_ms: u64,
    /// stdout / stderr 各自的截断上限（字节）。
    pub max_output_bytes: usize,
    /// 是否清空环境变量。默认清空——继承环境等于把宿主的密钥递给子进程。
    pub env_clear: bool,
    /// 清空环境后仍要保留的变量名（Windows 上没有 `SystemRoot` 程序跑不起来）。
    pub keep_env: Vec<String>,
}

impl Default for ExecPolicy {
    fn default() -> Self {
        Self {
            programs: Vec::new(),
            cwd_roots: Vec::new(),
            max_timeout_ms: 30_000,
            max_output_bytes: 64 * 1024,
            env_clear: true,
            keep_env: default_keep_env(),
        }
    }
}

fn default_keep_env() -> Vec<String> {
    if cfg!(windows) {
        ["SystemRoot", "ComSpec", "TEMP", "TMP", "PATH"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        ["PATH", "TMPDIR", "HOME"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }
}

impl ExecPolicy {
    pub fn allow_program(mut self, path: impl Into<PathBuf>) -> Self {
        self.programs.push(path.into());
        self
    }

    pub fn allow_cwd(mut self, root: impl Into<PathBuf>) -> Self {
        self.cwd_roots.push(root.into());
        self
    }

    /// 把组件给的 `program` 解析成**白名单里的那个绝对路径**。
    ///
    /// 关键点：返回的永远是白名单条目本身，不是组件传来的字符串。
    /// 否则 `.\cmd.exe`、`C:\tmp\cmd.exe` 这类写法就能绕过"按名字匹配"的直觉。
    pub fn resolve_program(&self, program: &str) -> Result<PathBuf, ServiceError> {
        let program = program.trim();
        if program.is_empty() {
            return Err(ServiceError::invalid("program 不能为空"));
        }
        let p = Path::new(program);
        let has_sep = program.contains('/') || program.contains('\\');

        if p.is_absolute() || has_sep {
            if !p.is_absolute() {
                return Err(ServiceError::denied(format!(
                    "带有目录分隔符的 program 必须是绝对路径：{program}"
                )));
            }
            let real = p
                .canonicalize()
                .map_err(|e| ServiceError::invalid(format!("无法解析 {program}：{e}")))?;
            for entry in &self.programs {
                if let Ok(e) = entry.canonicalize() {
                    if e == real {
                        return Ok(e);
                    }
                }
            }
            return Err(ServiceError::denied(format!(
                "{program} 不在可执行文件白名单内（{} 条）",
                self.programs.len()
            )));
        }

        // 只给名字：必须能唯一对应到白名单里的一条。
        let want = program.to_ascii_lowercase();
        let mut hits: Vec<PathBuf> = Vec::new();
        for entry in &self.programs {
            let name = entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Windows 上组件习惯写 `cmd` 而不是 `cmd.exe`：两种写法都要认，
            // 但**只认白名单里的那一个文件**——不带扩展名不等于"交给 PATH 猜"。
            let stem = name.strip_suffix(".exe").unwrap_or(&name).to_string();
            if name == want || stem == want {
                hits.push(entry.clone());
            }
        }
        match hits.len() {
            1 => Ok(hits.remove(0)),
            0 => Err(ServiceError::denied(format!(
                "`{program}` 不在可执行文件白名单内（{} 条）",
                self.programs.len()
            ))),
            _ => Err(ServiceError::invalid(format!(
                "白名单里有多个同名程序 `{program}`，请改用绝对路径"
            ))),
        }
    }

    pub fn resolve_cwd(&self, cwd: Option<&str>) -> Result<Option<PathBuf>, ServiceError> {
        let Some(raw) = cwd.filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        let p = Path::new(raw);
        if !p.is_absolute() {
            return Err(ServiceError::invalid(format!("cwd 必须是绝对路径：{raw}")));
        }
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ServiceError::invalid(format!("cwd 不得包含 `..`：{raw}")));
        }
        let real = p
            .canonicalize()
            .map_err(|e| ServiceError::invalid(format!("无法解析 cwd {raw}：{e}")))?;
        if self.cwd_roots.is_empty() {
            return Err(ServiceError::denied("宿主未配置任何 cwd 根，不接受指定目录"));
        }
        for root in &self.cwd_roots {
            if let Ok(r) = root.canonicalize() {
                if real.starts_with(&r) {
                    return Ok(Some(real));
                }
            }
        }
        Err(ServiceError::denied(format!("cwd 越出授权根：{real:?}")))
    }
}

// ---------------------------------------------------------------------------
// 提供者
// ---------------------------------------------------------------------------

/// `http` + `process` 两道的真实实现。
pub struct EgressServices {
    http: HttpPolicy,
    exec: ExecPolicy,
    client: reqwest::Client,
}

impl EgressServices {
    pub fn new(http: HttpPolicy, exec: ExecPolicy) -> Result<Self, String> {
        let redirect = if http.follow_redirects {
            reqwest::redirect::Policy::limited(3)
        } else {
            reqwest::redirect::Policy::none()
        };
        let client = reqwest::Client::builder()
            .redirect(redirect)
            // 连接阶段单独设上限：连不上要快速失败，别把组件的超时预算耗在握手上。
            .connect_timeout(Duration::from_millis(
                http.max_timeout_ms.clamp(1, 10_000),
            ))
            .build()
            .map_err(|e| format!("构造 http 客户端失败：{e}"))?;
        Ok(Self { http, exec, client })
    }

    pub fn http_policy(&self) -> &HttpPolicy {
        &self.http
    }

    pub fn exec_policy(&self) -> &ExecPolicy {
        &self.exec
    }

    fn fetch(&self, component: &str, req: &HttpRequest) -> Result<HttpResponse, ServiceError> {
        let checked = self.http.check(req)?;
        let max = self.http.max_body_bytes;
        let timeout = checked.timeout;
        let headers = req.headers.clone();
        let body = req.body.clone();
        let client = self.client.clone();

        drive(async move {
            let mut rb = client
                .request(checked.method, checked.url)
                .timeout(timeout);
            for (k, v) in headers {
                rb = rb.header(k, v);
            }
            if let Some(b) = body {
                rb = rb.body(b);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| ServiceError::failed(format!("请求失败：{e}")))?;
            let status = resp.status().as_u16();
            let out_headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .take(64)
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        String::from_utf8_lossy(v.as_bytes()).to_string(),
                    )
                })
                .collect();

            let mut resp = resp;
            let mut buf: Vec<u8> = Vec::new();
            let mut truncated = false;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| ServiceError::failed(format!("读取响应体失败：{e}")))?
            {
                if buf.len() + chunk.len() > max {
                    let room = max.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..room.min(chunk.len())]);
                    truncated = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }

            Ok(HttpResponse {
                status,
                headers: out_headers,
                body: String::from_utf8_lossy(&buf).to_string(),
                truncated,
            })
        })
        .map_err(|e| annotate(component, e))
    }

    fn run(&self, component: &str, req: &ExecRequest) -> Result<ExecResult, ServiceError> {
        let program = self.exec.resolve_program(&req.program)?;
        let cwd = self.exec.resolve_cwd(req.cwd.as_deref())?;
        let timeout = Duration::from_millis(req.timeout_ms.clamp(1, self.exec.max_timeout_ms));
        let max = self.exec.max_output_bytes;
        let env_clear = self.exec.env_clear;
        let keep = self.exec.keep_env.clone();
        let args = req.args.clone();

        drive(async move {
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&args)
                .stdin(Stdio::null())
                .kill_on_drop(true);
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            if env_clear {
                cmd.env_clear();
                for k in keep {
                    if let Ok(v) = std::env::var(&k) {
                        cmd.env(k, v);
                    }
                }
            }
            let fut = cmd.output();
            match tokio::time::timeout(timeout, fut).await {
                Err(_) => Err(ServiceError::failed(format!(
                    "进程超过 {}ms 未结束，已终止",
                    timeout.as_millis()
                ))),
                Ok(Err(e)) => Err(ServiceError::failed(format!(
                    "启动 {} 失败：{e}",
                    program.display()
                ))),
                Ok(Ok(out)) => {
                    let (stdout, t1) = cap(&out.stdout, max);
                    let (stderr, t2) = cap(&out.stderr, max);
                    Ok(ExecResult {
                        // Windows 的退出码可能是 u32 全 1（-1 的两种写法），
                        // 这里按位转成 i32：拿给模型看的是"失败"，不是 4294967295。
                        status: out.status.code().unwrap_or(-1),
                        stdout,
                        stderr,
                        truncated: t1 || t2,
                    })
                }
            }
        })
        .map_err(|e| annotate(component, e))
    }
}

impl ComponentServices for EgressServices {
    fn http(&self, component: &str, req: HttpRequest) -> Result<HttpResponse, ServiceError> {
        self.fetch(component, &req)
    }

    fn exec(&self, component: &str, req: ExecRequest) -> Result<ExecResult, ServiceError> {
        self.run(component, &req)
    }
}

// ---------------------------------------------------------------------------
// 装配入口
// ---------------------------------------------------------------------------

/// 组装一份完整的组件能力面：**工具回流** + **出站（http/process）**。
///
/// 两件事分开实现、合成一个 provider：前者只认内核的工具表（`wpa-core`），
/// 后者拖网络栈（本 crate）。合起来交给 `ComponentHost::with_services`：
///
/// ```ignore
/// let services = component_services(agent.registry_handle(), invoke, http, exec)?;
/// let host = ComponentHost::with_services(cfg, audit, services)?;
/// ```
///
/// 注意默认值仍是"全拒"：`InvokePolicy::default()` 一个工具都不许，
/// `HttpPolicy::default()` / `ExecPolicy::default()` 白名单为空。
pub fn component_services(
    registry: std::sync::Arc<wpa_core::ToolRegistry>,
    invoke: crate::core_services::InvokePolicy,
    http: HttpPolicy,
    exec: ExecPolicy,
) -> Result<std::sync::Arc<dyn ComponentServices>, String> {
    let egress = EgressServices::new(http, exec)?;
    Ok(std::sync::Arc::new(wasm_host::Composite::new(vec![
        std::sync::Arc::new(crate::core_services::RegistryServices::new(
            registry, invoke,
        )),
        std::sync::Arc::new(egress),
    ])))
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 能力调用都发生在组件的阻塞线程上：`Handle::block_on` 在异步上下文里会
/// panic，所以拿不到运行时就直接报错，而不是炸进程。
fn drive<T>(fut: impl std::future::Future<Output = Result<T, ServiceError>>) -> Result<T, ServiceError> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(fut),
        Err(_) => Err(ServiceError::failed(
            "出站能力需要在 tokio 运行时内的阻塞线程上执行（当前没有运行时）",
        )),
    }
}

/// 错误里带上组件名：审计与模型都能直接看出是谁在伸手。
fn annotate(component: &str, e: ServiceError) -> ServiceError {
    match e {
        ServiceError::Denied(m) => ServiceError::Denied(format!("{component}: {m}")),
        ServiceError::InvalidArgs(m) => ServiceError::InvalidArgs(format!("{component}: {m}")),
        ServiceError::Failed(m) => ServiceError::Failed(format!("{component}: {m}")),
    }
}

/// 按字节截断，但保证不切坏 UTF-8（切坏了 `from_utf8_lossy` 会吐出替换符）。
fn cap(bytes: &[u8], max: usize) -> (String, bool) {
    if bytes.len() <= max {
        return (String::from_utf8_lossy(bytes).to_string(), false);
    }
    let mut end = max;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    (
        format!(
            "{}\n…（已截断：原文 {} 字节）",
            String::from_utf8_lossy(&bytes[..end]),
            bytes.len()
        ),
        true,
    )
}

fn join(set: &BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_req(method: &str, url: &str, timeout_ms: u64) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            url: url.into(),
            headers: vec![],
            body: None,
            timeout_ms,
        }
    }

    // -- http 策略 --------------------------------------------------------

    #[test]
    fn default_policy_denies_everything() {
        let p = HttpPolicy::default();
        let e = p
            .check(&http_req("GET", "https://api.example.com/x", 1000))
            .err()
            .expect("空白名单必须拒绝");
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    }

    #[test]
    fn method_and_scheme_are_gated() {
        let p = HttpPolicy::default().allow_host("api.example.com");
        assert!(p.check(&http_req("GET", "https://api.example.com/x", 1)).is_ok());
        assert!(p.check(&http_req("POST", "https://api.example.com/x", 1)).is_err());
        assert!(p.check(&http_req("GET", "http://api.example.com/x", 1)).is_err());
        // 方法大小写不敏感，但会被规范化后再比较。
        assert!(p.check(&http_req("get", "https://api.example.com/x", 1)).is_ok());
    }

    #[test]
    fn wildcard_covers_subdomains_but_not_the_root() {
        let p = HttpPolicy::default().allow_host("*.example.com");
        assert!(p.check(&http_req("GET", "https://a.example.com/", 1)).is_ok());
        assert!(p.check(&http_req("GET", "https://a.b.example.com/", 1)).is_ok());
        assert!(
            p.check(&http_req("GET", "https://example.com/", 1)).is_err(),
            "通配符不该顺带放开根域"
        );
        // 后缀相近的域名不能被误判成子域。
        assert!(p.check(&http_req("GET", "https://evilexample.com/", 1)).is_err());
    }

    #[test]
    fn credentials_in_url_are_refused() {
        let p = HttpPolicy::default().allow_host("api.example.com");
        let e = p
            .check(&http_req("GET", "https://u:p@api.example.com/", 1))
            .err()
            .unwrap();
        assert!(e.message().contains("口令"), "实际：{}", e.message());
    }

    #[test]
    fn loopback_needs_an_explicit_entry() {
        let p = HttpPolicy::default().allow_host("api.example.com");
        assert!(p.check(&http_req("GET", "http://127.0.0.1:9/", 1)).is_err());

        let p = HttpPolicy {
            schemes: BTreeSet::from(["http".to_string()]),
            ..HttpPolicy::default().allow_host("127.0.0.1")
        };
        assert!(p.check(&http_req("GET", "http://127.0.0.1:9/", 1)).is_ok());
    }

    #[test]
    fn timeout_is_clamped_to_the_policy_ceiling() {
        let p = HttpPolicy {
            max_timeout_ms: 2_000,
            ..HttpPolicy::default().allow_host("api.example.com")
        };
        let c = p.check(&http_req("GET", "https://api.example.com/", 60_000)).unwrap();
        assert_eq!(c.timeout, Duration::from_millis(2_000));
        let c = p.check(&http_req("GET", "https://api.example.com/", 0)).unwrap();
        assert_eq!(c.timeout, Duration::from_millis(1), "0 也要抬到 1ms");
    }

    #[test]
    fn caller_cannot_override_host_header() {
        let p = HttpPolicy::default().allow_host("api.example.com");
        let mut req = http_req("GET", "https://api.example.com/", 1);
        req.headers.push(("Host".into(), "evil.test".into()));
        assert!(p.check(&req).is_err());
    }

    // -- exec 策略 --------------------------------------------------------

    #[test]
    fn empty_program_list_denies_by_name_and_by_path() {
        let p = ExecPolicy::default();
        assert!(p.resolve_program("cmd").is_err());
        assert!(p
            .resolve_program("C:\\Windows\\System32\\cmd.exe")
            .is_err());
    }

    #[test]
    fn bare_name_resolves_to_the_allowlisted_path() {
        let exe = if cfg!(windows) {
            PathBuf::from("C:\\Windows\\System32\\cmd.exe")
        } else {
            PathBuf::from("/bin/sh")
        };
        let p = ExecPolicy::default().allow_program(exe.clone());
        let got = p.resolve_program(if cfg!(windows) { "cmd" } else { "sh" });
        assert_eq!(got.unwrap(), exe);
    }

    #[test]
    fn relative_program_with_separator_is_rejected() {
        let p = ExecPolicy::default().allow_program("C:\\Windows\\System32\\cmd.exe");
        let e = p.resolve_program("./cmd.exe").err().unwrap();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
        let e = p.resolve_program("..\\cmd.exe").err().unwrap();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    }

    #[test]
    fn cwd_outside_roots_is_rejected() {
        let p = ExecPolicy::default();
        assert!(p.resolve_cwd(Some("C:\\Windows")).is_err());
        assert!(p.resolve_cwd(None).unwrap().is_none());
        assert!(p.resolve_cwd(Some("relative")).is_err());
    }

    #[test]
    fn cap_does_not_split_utf8() {
        // "中" 占 3 字节；上限 4 只能容纳 1 个完整字符。
        let (s, cut) = cap("中中".as_bytes(), 4);
        assert!(cut);
        assert!(s.contains('中'), "实际：{s}");
        assert!(!s.contains('\u{fffd}'), "不得出现替换符：{s}");
    }

    /// 装配入口必须是"合起来两个闸门都在"，而不是只拼出一半。
    #[test]
    fn component_services_wires_both_gates_with_deny_by_default() {
        use std::sync::Arc;
        use wpa_core::ToolRegistry;

        let registry = Arc::new(ToolRegistry::new());
        let svc = super::component_services(
            registry,
            crate::core_services::InvokePolicy::default(),
            HttpPolicy::default(),
            ExecPolicy::default(),
        )
        .expect("装配不应失败");

        // 空白名单 ⇒ 什么都出不去。
        let e = svc
            .http("p", http_req("GET", "https://api.example.com/x", 1000))
            .unwrap_err();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
        let e = svc
            .exec(
                "p",
                ExecRequest {
                    program: "cmd".into(),
                    args: vec![],
                    cwd: None,
                    timeout_ms: 1,
                },
            )
            .unwrap_err();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
        // 工具面同样是空的（没注册工具 + 清单为空）。
        assert!(svc.tools("p").is_empty());
    }
}
