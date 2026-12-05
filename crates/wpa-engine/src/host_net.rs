//! P1 网络原语：`tcp` / `tcp_batch` / `udp` / `dns` / `dns_query` / `tls_cert`。
//!
//! 单独成模块的理由：网络原语有自己的策略面（主机 + 端口 + 解析器），与
//! `host_call` 里的本地能力（kv / 文件）不是一回事。混在一个文件里，
//! "谁能连哪里"这条边界会看不清。
//!
//! ## 端口白名单是必须的
//!
//! 只给主机白名单不够：`scanme.example.com:22` 与 `:443` 是完全不同的动作，
//! 而组件是"别人写的代码"。所以 `[components].net_ports` **空 = 全拒**，
//! 要扫端口就必须显式写区间（`"1-1024"`）。
//!
//! ## 私网地址
//!
//! 字面量私网/回环地址默认拒绝（`allow_private = false`）：白名单里写了
//! `10.0.0.5` 才算配置者的明确决定。域名解析到私网**不做二次校验**——CDN
//! 与内网域名都靠这个工作，禁掉等于把功能废掉；真正的护栏是端口白名单与
//! 主机白名单。

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::wasm_services::HostRule;

pub const B64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// 网络原语的策略。
#[derive(Debug, Clone)]
pub struct NetPolicy {
    /// 允许连接的主机（`api.example.com` / `*.example.com` / 字面量 IP）。空 = 全拒。
    pub hosts: Vec<HostRule>,
    /// 允许的端口区间（含两端）。空 = 全拒。
    pub ports: Vec<(u16, u16)>,
    /// 允许使用的自定义解析器。空 = 只能走系统解析。
    pub resolvers: Vec<String>,
    /// 是否允许连私网/回环地址（默认否）。
    pub allow_private: bool,
    /// 监听器可绑定的地址。默认只允许回环（`127.0.0.1` / `::1`）。
    pub listen_bind: Vec<String>,
    /// 单次操作的墙钟上限（请求方可以更短，不能更长）。
    pub max_timeout_ms: u64,
    /// 单次读取的字节上限。
    pub max_read_bytes: usize,
}

impl Default for NetPolicy {
    fn default() -> Self {
        Self {
            hosts: Vec::new(),
            ports: Vec::new(),
            resolvers: Vec::new(),
            allow_private: false,
            listen_bind: vec!["127.0.0.1".into(), "::1".into()],
            max_timeout_ms: 10_000,
            max_read_bytes: 64 * 1024,
        }
    }
}

impl NetPolicy {
    /// 从配置拼策略。端口写法：`"443"` / `"1-1024"` / `"8000-9000"`。
    pub fn from_config(
        hosts: &[String],
        ports: &[String],
        resolvers: &[String],
        listen_bind: &[String],
    ) -> Self {
        let mut parsed = Vec::new();
        for spec in ports {
            match parse_port_spec(spec) {
                Some(r) => parsed.push(r),
                None => tracing::warn!("[components].net_ports 里的 `{spec}` 不是端口或区间，已忽略"),
            }
        }
        Self {
            hosts: hosts.iter().map(HostRule::new).collect(),
            ports: parsed,
            resolvers: resolvers.iter().map(|s| s.trim().to_string()).collect(),
            // 空 = 用默认（只回环）：监听是"对外开洞"，不给空配置留全开的余地。
            listen_bind: if listen_bind.is_empty() {
                Self::default().listen_bind
            } else {
                listen_bind.iter().map(|s| s.trim().to_string()).collect()
            },
            ..Self::default()
        }
    }

    pub fn with_private(mut self, allow: bool) -> Self {
        self.allow_private = allow;
        self
    }

    fn host_allowed(&self, host: &str) -> bool {
        self.hosts.iter().any(|r| r.matches(host))
    }

    /// 校验"能不能连这个主机的这个端口"。所有拒绝都是 `denied`（再试也不会变）。
    pub fn check(&self, host: &str, port: u16) -> Result<(), String> {
        let host = normalize_host(host)?;
        if self.hosts.is_empty() {
            return Err("未授权任何出站主机（[components].net_hosts 为空）".into());
        }
        if !self.host_allowed(&host) {
            return Err(format!("主机 `{host}` 不在 net_hosts 白名单里"));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_private(&ip) && !self.allow_private {
                return Err(format!(
                    "`{host}` 是私网/回环地址；要连它需在 net_hosts 显式写该地址并开启 allow_private"
                ));
            }
        }
        self.check_port(port)
    }

    /// 只校验主机（`dns` 用：没有端口概念）。
    pub fn check_host(&self, host: &str) -> Result<String, String> {
        let host = normalize_host(host)?;
        if self.hosts.is_empty() {
            return Err("未授权任何出站主机（[components].net_hosts 为空）".into());
        }
        if !self.host_allowed(&host) {
            return Err(format!("主机 `{host}` 不在 net_hosts 白名单里"));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_private(&ip) && !self.allow_private {
                return Err(format!("`{host}` 是私网/回环地址，未开启 allow_private"));
            }
        }
        Ok(host)
    }

    pub fn check_port(&self, port: u16) -> Result<(), String> {
        if self.ports.is_empty() {
            return Err("未授权任何端口（[components].net_ports 为空）".into());
        }
        if self.ports.iter().any(|(lo, hi)| port >= *lo && port <= *hi) {
            return Ok(());
        }
        Err(format!(
            "端口 {port} 不在 net_ports 白名单里（允许：{}）",
            self.ports
                .iter()
                .map(|(lo, hi)| if lo == hi {
                    lo.to_string()
                } else {
                    format!("{lo}-{hi}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    /// 解析解析器地址。`asked` 为空时返回 `None`（调用方走系统解析）。
    pub fn resolver(&self, asked: Option<&str>) -> Result<Option<SocketAddr>, String> {
        let Some(raw) = asked.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if !self.resolvers.iter().any(|r| r == raw) {
            return Err(format!(
                "解析器 `{raw}` 不在 dns_resolvers 白名单里（允许：{}）",
                if self.resolvers.is_empty() {
                    "无，只能走系统解析".to_string()
                } else {
                    self.resolvers.join(", ")
                }
            ));
        }
        // 允许 `ip` 与 `ip:port` 两种写法：内网 DNS 常在非标端口，
        // 只认 53 会让"白名单里明明写了却用不了"。
        if let Ok(sa) = raw.parse::<SocketAddr>() {
            return Ok(Some(sa));
        }
        resolve_addr(raw, 53)
            .into_iter()
            .next()
            .map(Some)
            .ok_or_else(|| format!("解析器地址 `{raw}` 解析不出 IP"))
    }

    fn read_timeout(&self, asked_ms: u64) -> Duration {
        Duration::from_millis(asked_ms.clamp(1, self.max_timeout_ms))
    }
}

pub fn parse_port_spec(spec: &str) -> Option<(u16, u16)> {
    let spec = spec.trim();
    if let Some((a, b)) = spec.split_once('-') {
        let lo: u16 = a.trim().parse().ok()?;
        let hi: u16 = b.trim().parse().ok()?;
        if lo == 0 || hi == 0 || lo > hi {
            return None;
        }
        Some((lo, hi))
    } else {
        let p: u16 = spec.parse().ok()?;
        (p != 0).then_some((p, p))
    }
}

fn normalize_host(host: &str) -> Result<String, String> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return Err("缺少 host".into());
    }
    if h.contains('/') || h.contains(' ') || h.contains(':') && h.parse::<IpAddr>().is_err() {
        // 允许 IPv6 字面量（带冒号），其余带冒号/斜杠的一律当非法主机名，
        // 免得组件把 `host:port` 或 URL 塞进来绕过端口校验。
        return Err(format!("host 不合法：{host}"));
    }
    Ok(h)
}

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                // ULA fc00::/7 与 link-local fe80::/10
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 域名/IP → 地址表（域名走系统解析；解析失败就是外部失败，不是越权）。
pub fn resolve_addr(host: &str, port: u16) -> Vec<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, port)];
    }
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .unwrap_or_default()
}

/// 一次 TCP 探测的参数。
pub struct TcpSpec {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub payload: Vec<u8>,
    pub read_ms: u64,
    pub expect_bytes: usize,
    /// TLS 的 SNI；空 = 用 host。
    pub server_name: Option<String>,
}

impl TcpSpec {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let host = v
            .get("host")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .ok_or_else(|| "缺少字符串参数 `host`".to_string())?;
        let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
        if port == 0 {
            return Err("port 必须在 1..=65535".into());
        }
        Ok(Self {
            host,
            port,
            tls: v.get("tls").and_then(|x| x.as_bool()).unwrap_or(false),
            payload: v
                .get("payload_b64")
                .and_then(|x| x.as_str())
                .map(|s| B64.decode(s).unwrap_or_default())
                .unwrap_or_default(),
            read_ms: v.get("read_ms").and_then(|x| x.as_u64()).unwrap_or(800),
            expect_bytes: v.get("expect_bytes").and_then(|x| x.as_u64()).unwrap_or(4096) as usize,
            server_name: v
                .get("server_name")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }
}

/// 探测一个 TCP 端口。**不返回 Err 表示"探到了"**：连不上是正常结果
/// （`open=false` + `error`），只有越权/参数错才是 Err。
pub fn tcp_probe(policy: &NetPolicy, spec: &TcpSpec) -> Result<Value, String> {
    policy.check(&spec.host, spec.port)?;
    let addrs = resolve_addr(&spec.host, spec.port);
    if addrs.is_empty() {
        return Ok(json!({
            "open": false,
            "banner_b64": "",
            "elapsed_ms": 0,
            "error": format!("解析不出地址：{}", spec.host),
        }));
    }
    let timeout = policy.read_timeout(spec.read_ms);
    let started = Instant::now();
    let mut last_err = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let elapsed = started.elapsed().as_millis() as u64;
                let banner = exchange(policy, stream, spec, timeout).unwrap_or_default();
                return Ok(json!({
                    "open": true,
                    "banner_b64": B64.encode(&banner),
                    "elapsed_ms": elapsed,
                    "error": Value::Null,
                }));
            }
            Err(e) => last_err = format!("{addr}：{e}"),
        }
    }
    Ok(json!({
        "open": false,
        "banner_b64": "",
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "error": last_err,
    }))
}

/// 写 payload 并读一段响应。返回读到的字节（空 = 对端没回话）。
fn exchange(
    policy: &NetPolicy,
    stream: TcpStream,
    spec: &TcpSpec,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let limit = spec.expect_bytes.min(policy.max_read_bytes).max(1);
    if spec.tls {
        let sniffer = tls_connector()?;
        let sni = spec.server_name.clone().unwrap_or_else(|| spec.host.clone());
        let mut tls = sniffer
            .connect(&sni, stream)
            .map_err(|e| format!("TLS 握手失败：{e}"))?;
        let _ = tls.get_ref().set_read_timeout(Some(timeout));
        if !spec.payload.is_empty() {
            tls.write_all(&spec.payload)
                .map_err(|e| format!("写 payload 失败：{e}"))?;
        }
        Ok(read_bounded(&mut tls, limit, timeout))
    } else {
        let mut s = stream;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        if !spec.payload.is_empty() {
            s.write_all(&spec.payload)
                .map_err(|e| format!("写 payload 失败：{e}"))?;
        }
        Ok(read_bounded(&mut s, limit, timeout))
    }
}

/// 读到上限 / EOF / 超时为止。超时算"读完了"（banner 抓取就是这样）。
fn read_bounded<R: Read>(r: &mut R, limit: usize, timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while out.len() < limit && Instant::now() < deadline {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(limit - out.len());
                out.extend_from_slice(&buf[..take]);
                if take < n {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    out
}

/// 只用于**探测**的 TLS 连接器：不验证书、不验证主机名。
///
/// 这是刻意的：`tcp(tls=true)` 与 `tls_cert` 的用途是"看对端给了什么"，
/// 不是"安全地跟它通信"。验证证书会让过期/自签名资产直接探不出来，
/// 而那恰恰是资产盘点要找的东西。
fn tls_connector() -> Result<native_tls::TlsConnector, String> {
    native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()
        .map_err(|e| format!("TLS 连接器创建失败：{e}"))
}

/// 一次性 UDP 探测。`responded=false` 不等于端口关闭（无连接协议本就不保证回包）。
pub fn udp_probe(policy: &NetPolicy, v: &Value) -> Result<Value, String> {
    let host = v
        .get("host")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "缺少字符串参数 `host`".to_string())?;
    let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
    if port == 0 {
        return Err("port 必须在 1..=65535".into());
    }
    policy.check(host, port)?;
    let payload = v
        .get("payload_b64")
        .and_then(|x| x.as_str())
        .map(|s| B64.decode(s).unwrap_or_default())
        .unwrap_or_default();
    let read_ms = v.get("read_ms").and_then(|x| x.as_u64()).unwrap_or(800);
    let expect = v.get("expect_bytes").and_then(|x| x.as_u64()).unwrap_or(4096) as usize;
    let timeout = policy.read_timeout(read_ms);

    let addrs = resolve_addr(host, port);
    let Some(addr) = addrs.first() else {
        return Ok(json!({
            "responded": false, "data_b64": "", "elapsed_ms": 0,
            "remote": "", "error": format!("解析不出地址：{host}"),
        }));
    };
    let started = Instant::now();
    let sock = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(s) => s,
        Err(e) => return Err(format!("UDP 套接字创建失败：{e}")),
    };
    if let Err(e) = sock.connect(addr) {
        return Ok(json!({
            "responded": false, "data_b64": "", "elapsed_ms": 0,
            "remote": addr.to_string(), "error": format!("连接失败：{e}"),
        }));
    }
    let _ = sock.set_read_timeout(Some(timeout));
    if let Err(e) = sock.send(&payload) {
        return Ok(json!({
            "responded": false, "data_b64": "", "elapsed_ms": 0,
            "remote": addr.to_string(), "error": format!("发送失败：{e}"),
        }));
    }
    let limit = expect.min(policy.max_read_bytes).max(1);
    let mut buf = vec![0u8; limit];
    match sock.recv(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            Ok(json!({
                "responded": true,
                "data_b64": B64.encode(&buf),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "remote": addr.to_string(),
                "error": Value::Null,
            }))
        }
        Err(e) => Ok(json!({
            "responded": false,
            "data_b64": "",
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "remote": addr.to_string(),
            "error": e.to_string(),
        })),
    }
}

/// 取对端证书并解析。宿主**不做信任判断**，只如实报告"它给了什么"。
pub fn tls_cert(policy: &NetPolicy, v: &Value) -> Result<Value, String> {
    use x509_parser::prelude::*;

    let host = v
        .get("host")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "缺少字符串参数 `host`".to_string())?;
    let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(443) as u16;
    let server_name = v
        .get("server_name")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(host)
        .to_string();
    policy.check(host, port)?;

    let addrs = resolve_addr(host, port);
    let Some(addr) = addrs.first() else {
        return Err(format!("解析不出地址：{host}"));
    };
    let timeout = policy.read_timeout(5_000);
    let stream = TcpStream::connect_timeout(addr, timeout)
        .map_err(|e| format!("连接 {addr} 失败：{e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let tls = tls_connector()?
        .connect(&server_name, stream)
        .map_err(|e| format!("TLS 握手失败：{e}"))?;
    let cert = tls
        .peer_certificate()
        .map_err(|e| format!("读对端证书失败：{e}"))?
        .ok_or_else(|| "对端没有出示证书".to_string())?;
    let der = cert
        .to_der()
        .map_err(|e| format!("证书转 DER 失败：{e}"))?;
    let (_, parsed) =
        X509Certificate::from_der(&der).map_err(|e| format!("证书解析失败：{e}"))?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let not_before = parsed.validity().not_before.timestamp();
    let not_after = parsed.validity().not_after.timestamp();

    let alt_names: Vec<String> = parsed
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|ext| {
            ext.value
                .general_names
                .iter()
                .filter_map(|n| match n {
                    GeneralName::DNSName(d) => Some(format!("DNS:{d}")),
                    GeneralName::IPAddress(b) => {
                        let text = match b.len() {
                            4 => std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string(),
                            16 => {
                                let mut o = [0u8; 16];
                                o.copy_from_slice(b);
                                std::net::Ipv6Addr::from(o).to_string()
                            }
                            _ => return None,
                        };
                        Some(format!("IP:{text}"))
                    }
                    GeneralName::URI(u) => Some(format!("URI:{u}")),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let common_name = parsed
        .subject()
        .iter_common_name()
        .next()
        .and_then(|a| a.as_str().ok())
        .map(str::to_string);
    let sig_alg = parsed.signature_algorithm.algorithm.to_string();
    let sig_lower = sig_alg.to_ascii_lowercase();
    let weak = sig_lower.contains("md5") || sig_lower.contains("sha1");

    Ok(json!({
        "subject": parsed.subject().to_string(),
        "issuer": parsed.issuer().to_string(),
        "common_name": common_name,
        "serial": parsed.raw_serial_as_string(),
        "alt_names": alt_names,
        "not_before": parsed.validity().not_before.to_rfc2822().unwrap_or_default(),
        "not_after": parsed.validity().not_after.to_rfc2822().unwrap_or_default(),
        "days_left": (not_after - now) / 86_400,
        "expired": now > not_after,
        "not_yet_valid": now < not_before,
        "sig_alg": sig_alg,
        "weak_signature": weak,
        "is_ca": parsed.is_ca(),
        "self_signed": parsed.subject() == parsed.issuer(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> NetPolicy {
        NetPolicy::from_config(
            &["example.com".into(), "*.example.com".into(), "127.0.0.1".into()],
            &["80".into(), "443".into(), "8000-8100".into()],
            &["8.8.8.8".into()],
            &[],
        )
    }

    #[test]
    fn port_specs_parse_and_reject_junk() {
        assert_eq!(parse_port_spec("443"), Some((443, 443)));
        assert_eq!(parse_port_spec("8000-8100"), Some((8000, 8100)));
        assert_eq!(parse_port_spec("0"), None);
        assert_eq!(parse_port_spec("8100-8000"), None);
        assert_eq!(parse_port_spec("abc"), None);
    }

    #[test]
    fn empty_policy_denies_everything() {
        let p = NetPolicy::default();
        let err = p.check("example.com", 443).unwrap_err();
        assert!(err.contains("net_hosts"), "{err}");
        let err = p.check_port(443).unwrap_err();
        assert!(err.contains("net_ports"), "{err}");
    }

    #[test]
    fn wildcard_covers_subdomains_only() {
        let p = policy();
        assert!(p.check("api.example.com", 443).is_ok());
        assert!(p.check("example.com", 443).is_ok(), "显式根域也在白名单");
        assert!(p.check("evil.com", 443).is_err());
        assert!(p.check("example.com.evil.com", 443).is_err());
    }

    #[test]
    fn port_outside_whitelist_is_denied() {
        let p = policy();
        assert!(p.check("example.com", 22).is_err());
        assert!(p.check("example.com", 8080).is_ok());
        assert!(p.check("example.com", 8101).is_err());
    }

    #[test]
    fn private_literal_needs_explicit_opt_in() {
        let p = policy();
        // 127.0.0.1 在白名单里，但 allow_private 默认关。
        let err = p.check("127.0.0.1", 80).unwrap_err();
        assert!(err.contains("私网"), "{err}");
        assert!(p.clone().with_private(true).check("127.0.0.1", 80).is_ok());
    }

    #[test]
    fn host_with_port_or_url_is_rejected() {
        let p = policy();
        assert!(p.check("example.com:443", 443).is_err());
        assert!(p.check("http://example.com", 443).is_err());
    }

    #[test]
    fn resolver_must_be_allowlisted() {
        let p = policy();
        assert!(p.resolver(None).unwrap().is_none());
        assert!(p.resolver(Some("8.8.8.8")).unwrap().is_some());
        let err = p.resolver(Some("1.1.1.1")).unwrap_err();
        assert!(err.contains("dns_resolvers"), "{err}");
    }

    #[test]
    fn read_timeout_is_capped_by_policy() {
        let p = policy();
        assert_eq!(p.read_timeout(500).as_millis(), 500);
        assert_eq!(p.read_timeout(999_999).as_millis(), 10_000);
        assert_eq!(p.read_timeout(0).as_millis(), 1);
    }
}
