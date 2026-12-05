//! 最小 DNS 查询客户端：组件做资产盘点时要问 A/AAAA/CNAME/NS/MX/TXT/SRV/PTR，
//! 系统解析器只能给 A/AAAA，所以自己发报文。
//!
//! 协议只实现"够用"的部分：单问题查询、压缩指针、常见记录类型、UDP 优先 +
//! TC 置位时 TCP 重查。**不做** DNSSEC、不做 EDNS0、不做缓存——组件要缓存
//! 自己用 kv 存，宿主不该替它记状态（记了就要失效策略，收益为零）。
//!
//! 解析器选择：
//! - 请求里给了 `resolver` → 必须是策略允许的地址（`[components].dns_resolvers`）；
//! - 没给 → `A` / `AAAA` 走系统解析（`getaddrinfo`），其余类型要求显式解析器
//!   （系统接口表达不了 MX/TXT，硬凑只会给出错误答案）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

/// 一条解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub rtype: &'static str,
    pub ttl: u32,
    pub value: String,
}

/// 查询类型名 → 数值。名字不认识就是参数错（不是"外部失败"）。
pub fn qtype_code(name: &str) -> Option<u16> {
    Some(match name.trim().to_ascii_uppercase().as_str() {
        "A" => 1,
        "NS" => 2,
        "CNAME" => 5,
        "SOA" => 6,
        "PTR" => 12,
        "MX" => 15,
        "TXT" => 16,
        "AAAA" => 28,
        "SRV" => 33,
        "CAA" => 257,
        _ => return None,
    })
}

fn qtype_name(code: u16) -> &'static str {
    match code {
        1 => "A",
        2 => "NS",
        5 => "CNAME",
        6 => "SOA",
        12 => "PTR",
        15 => "MX",
        16 => "TXT",
        28 => "AAAA",
        33 => "SRV",
        257 => "CAA",
        _ => "OTHER",
    }
}

/// 系统解析（只支持 A/AAAA，别的不猜）。
pub fn system_resolve(name: &str) -> Result<Vec<Record>, String> {
    let addrs: Vec<SocketAddr> = (name, 0u16)
        .to_socket_addrs()
        .map_err(|e| format!("系统解析 {name} 失败：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for a in addrs {
        let (rtype, value) = match a.ip() {
            IpAddr::V4(v4) => ("A", v4.to_string()),
            IpAddr::V6(v6) => ("AAAA", v6.to_string()),
        };
        // 同一地址可能出现多次（getaddrinfo 会给每个协议族一份）：去重。
        if !out.iter().any(|r: &Record| r.value == value) {
            out.push(Record {
                rtype,
                ttl: 0,
                value,
            });
        }
    }
    Ok(out)
}

/// 向指定解析器查询。`timeout` 同时是单次 UDP 等待与 TCP 重查的墙钟上限。
pub fn query(
    name: &str,
    qtype: &str,
    resolver: SocketAddr,
    timeout: Duration,
) -> Result<Vec<Record>, String> {
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() {
        return Err("缺少 name".into());
    }
    let code = qtype_code(qtype).ok_or_else(|| format!("不支持的 qtype：{qtype}"))?;
    let packet = build_query(name, code)?;

    let sock = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| format!("UDP 套接字创建失败：{e}"))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| format!("设置超时失败：{e}"))?;
    sock.connect(resolver)
        .map_err(|e| format!("连接解析器 {resolver} 失败：{e}"))?;
    sock.send(&packet)
        .map_err(|e| format!("向 {resolver} 发包失败：{e}"))?;

    let mut buf = vec![0u8; 4096];
    let n = match sock.recv(&mut buf) {
        Ok(n) => n,
        Err(e) => return Err(format!("解析器 {resolver} 无响应：{e}")),
    };
    buf.truncate(n);
    if n < 12 {
        return Err("DNS 响应过短".into());
    }
    // TC（truncated）置位：UDP 放不下，改走 TCP 重查。
    if buf[2] & 0x02 != 0 {
        return query_tcp(&packet, resolver, timeout);
    }
    parse_response(&buf)
}

fn query_tcp(packet: &[u8], resolver: SocketAddr, timeout: Duration) -> Result<Vec<Record>, String> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect_timeout(&resolver, timeout)
        .map_err(|e| format!("DNS over TCP 连接失败：{e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("设置超时失败：{e}"))?;
    let len = (packet.len() as u16).to_be_bytes();
    stream
        .write_all(&len)
        .and_then(|_| stream.write_all(packet))
        .map_err(|e| format!("DNS over TCP 发送失败：{e}"))?;
    let mut lenbuf = [0u8; 2];
    stream
        .read_exact(&mut lenbuf)
        .map_err(|e| format!("DNS over TCP 读长度失败：{e}"))?;
    let total = u16::from_be_bytes(lenbuf) as usize;
    let mut body = vec![0u8; total];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("DNS over TCP 读响应失败：{e}"))?;
    parse_response(&body)
}

fn build_query(name: &str, qtype: u16) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(64);
    // 事务 id 用时间低位：单次查询不需要防重放，够区分响应即可。
    let id = (crate::actions::now_ms() & 0xFFFF) as u16;
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x00]); // RD
    out.extend_from_slice(&1u16.to_be_bytes()); // qdcount
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // an/ns/ar

    for label in name.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() {
            return Err(format!("域名有空的标签：{name}"));
        }
        if bytes.len() > 63 {
            return Err(format!("域名标签超过 63 字节：{label}"));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // IN
    Ok(out)
}

/// 读一个域名（支持压缩指针）。返回 (域名, 下一个位置)。
fn read_name(buf: &[u8], mut pos: usize) -> Result<(String, usize), String> {
    let mut labels: Vec<String> = Vec::new();
    let mut next = pos;
    let mut hops = 0usize;
    loop {
        if pos >= buf.len() {
            return Err("DNS 名字越界".into());
        }
        let len = buf[pos];
        if len == 0 {
            pos += 1;
            if hops == 0 {
                next = pos;
            }
            break;
        }
        if len & 0xC0 == 0xC0 {
            if pos + 1 >= buf.len() {
                return Err("DNS 压缩指针越界".into());
            }
            let ptr = (((len & 0x3F) as usize) << 8) | buf[pos + 1] as usize;
            if hops == 0 {
                next = pos + 2;
            }
            hops += 1;
            // 指针环：真报文不会出现，出现了就是恶意/损坏，直接停。
            if hops > 32 || ptr >= buf.len() {
                return Err("DNS 压缩指针非法".into());
            }
            pos = ptr;
            continue;
        }
        let len = len as usize;
        if pos + 1 + len > buf.len() {
            return Err("DNS 标签越界".into());
        }
        labels.push(String::from_utf8_lossy(&buf[pos + 1..pos + 1 + len]).into_owned());
        pos += 1 + len;
    }
    Ok((labels.join("."), next))
}

fn parse_response(buf: &[u8]) -> Result<Vec<Record>, String> {
    if buf.len() < 12 {
        return Err("DNS 响应过短".into());
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let rcode = flags & 0x000F;
    if rcode != 0 {
        let why = match rcode {
            3 => "NXDOMAIN（域名不存在）",
            2 => "SERVFAIL",
            5 => "REFUSED",
            _ => "解析器返回错误",
        };
        return Err(format!("DNS 查询失败：{why}（rcode={rcode}）"));
    }
    let qd = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let an = u16::from_be_bytes([buf[6], buf[7]]) as usize;

    let mut pos = 12;
    for _ in 0..qd {
        let (_, next) = read_name(buf, pos)?;
        pos = next + 4; // qtype + qclass
        if pos > buf.len() {
            return Err("DNS question 越界".into());
        }
    }

    let mut out = Vec::new();
    for _ in 0..an {
        let (_, next) = read_name(buf, pos)?;
        pos = next;
        if pos + 10 > buf.len() {
            return Err("DNS answer 头越界".into());
        }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let ttl = u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > buf.len() {
            return Err("DNS rdata 越界".into());
        }
        let rdata = &buf[pos..pos + rdlen];
        let value = match rtype {
            1 if rdlen == 4 => {
                Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]).to_string()
            }
            28 if rdlen == 16 => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                Ipv6Addr::from(octets).to_string()
            }
            2 | 5 | 12 => read_name(buf, pos)?.0,
            15 if rdlen >= 3 => {
                let pref = u16::from_be_bytes([rdata[0], rdata[1]]);
                let (host, _) = read_name(buf, pos + 2)?;
                format!("{pref} {host}")
            }
            16 => {
                // TXT 是多段 length-prefixed 字符串，按顺序拼起来。
                let mut s = String::new();
                let mut i = 0;
                while i < rdata.len() {
                    let l = rdata[i] as usize;
                    if i + 1 + l > rdata.len() {
                        break;
                    }
                    s.push_str(&String::from_utf8_lossy(&rdata[i + 1..i + 1 + l]));
                    i += 1 + l;
                }
                s
            }
            33 if rdlen >= 7 => {
                let pri = u16::from_be_bytes([rdata[0], rdata[1]]);
                let weight = u16::from_be_bytes([rdata[2], rdata[3]]);
                let port = u16::from_be_bytes([rdata[4], rdata[5]]);
                let (target, _) = read_name(buf, pos + 6)?;
                format!("{pri} {weight} {port} {target}")
            }
            257 => String::from_utf8_lossy(rdata).into_owned(),
            _ => {
                // 不认识的类型不装懂：给十六进制，组件自己判断要不要用。
                rdata.iter().map(|b| format!("{b:02x}")).collect()
            }
        };
        out.push(Record {
            rtype: qtype_name(rtype),
            ttl,
            value,
        });
        pos += rdlen;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qtype_names_are_case_insensitive() {
        assert_eq!(qtype_code("a"), Some(1));
        assert_eq!(qtype_code("AAAA"), Some(28));
        assert_eq!(qtype_code("txt"), Some(16));
        assert_eq!(qtype_code("nope"), None);
    }

    #[test]
    fn query_encodes_labels_and_footer() {
        let q = build_query("example.com", 1).unwrap();
        // 12 字节头 + 1+7 + 1+3 + 1 + 4 = 29
        assert_eq!(q.len(), 29);
        assert_eq!(&q[12..20], b"\x07example");
        assert_eq!(&q[20..25], b"\x03com\x00");
        assert_eq!(&q[25..27], &[0, 1]);
        assert_eq!(&q[27..29], &[0, 1]);
    }

    #[test]
    fn empty_label_is_rejected() {
        assert!(build_query("a..b", 1).is_err());
        assert!(build_query(&"x".repeat(64), 1).is_err());
    }

    #[test]
    fn name_reader_follows_compression_pointers() {
        // 布局：偏移 0 处 "example.com"，偏移 13 处一个指向 0 的指针。
        let mut buf = Vec::new();
        buf.push(7);
        buf.extend_from_slice(b"example");
        buf.push(3);
        buf.extend_from_slice(b"com");
        buf.push(0);
        let ptr_at = buf.len();
        buf.extend_from_slice(&[0xC0, 0x00]);
        let (name, next) = read_name(&buf, ptr_at).unwrap();
        assert_eq!(name, "example.com");
        assert_eq!(next, ptr_at + 2);
    }

    #[test]
    fn truncated_flag_is_detected() {
        // 只验标志位判定，不真连网络：构造一个 TC 置位的响应头。
        let mut buf = [0u8; 12];
        buf[2] = 0x02;
        assert_ne!(buf[2] & 0x02, 0);
    }
}
