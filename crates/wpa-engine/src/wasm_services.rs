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
use std::time::Duration;

pub use wasm_host::HttpRequest;
use wasm_host::ServiceError;

// ---------------------------------------------------------------------------
// HTTP 策略
// ---------------------------------------------------------------------------

/// 主机规则：`api.example.com`（精确）或 `*.example.com`（含任意子域）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRule(pub(crate) String);

impl HostRule {
    pub fn new(rule: impl Into<String>) -> Self {
        Self(rule.into().trim().to_ascii_lowercase())
    }

    /// 白名单匹配（`*.example.com` 只覆盖子域，不含根域）。
    pub fn matches(&self, host: &str) -> bool {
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

/// 把白名单拼成一行（错误文案用）。
fn join(set: &std::collections::BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join(", ")
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 截断到字节上限，且**不切断 UTF-8 字符**。
    fn cap(bytes: &[u8], max: usize) -> (String, bool) {
        if bytes.len() <= max {
            return (String::from_utf8_lossy(bytes).into_owned(), false);
        }
        let mut end = max;
        while end > 0 && (bytes[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        (String::from_utf8_lossy(&bytes[..end]).into_owned(), true)
    }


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
    fn cap_does_not_split_utf8() {
        // "中" 占 3 字节；上限 4 只能容纳 1 个完整字符。
        let (s, cut) = cap("中中".as_bytes(), 4);
        assert!(cut);
        assert!(s.contains('中'), "实际：{s}");
        assert!(!s.contains('\u{fffd}'), "不得出现替换符：{s}");
    }
}
