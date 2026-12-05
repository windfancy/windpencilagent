//! P2 有状态能力：TCP 多轮会话 / 监听器 / 字典句柄 / HTTP 会话 / TLS 身份。
//!
//! ## 为什么句柄由宿主持有
//!
//! 组件是 wasm，没有文件描述符、也没有跨调用的堆。要"连上之后来回发几轮"，
//! 连接就必须活在宿主里，组件只拿一个字符串句柄。这带来两条纪律：
//!
//! 1. **句柄归属**：每个句柄记着是哪个组件开的，别的组件拿不到（否则一个组件
//!    能劫持另一个组件的连接）；
//! 2. **必须有 TTL**：组件崩了/忘了 close，句柄不能永远占着端口。每次操作前
//!    sweep 一遍（空闲 10 分钟或超过 64 个就淘汰最旧的）。
//!
//! ## 阻塞语义
//!
//! 这些都是同步 IO（`std::net`）。`tcp_step` 的 `read_ms` 就是"最多等多久"，
//! 上限由 `NetPolicy.max_timeout_ms` 压住。用同步而不是 async，是因为
//! `HostCall` 本身就是同步接口：在引擎线程里再套一层 runtime 只会制造
//! "runtime 里起 runtime" 的 panic（http 那条路已经踩过）。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::host_net::{NetPolicy, B64};

const IDLE_TTL: Duration = Duration::from_secs(600);
const MAX_HANDLES: usize = 64;
const MAX_WORDLIST: usize = 2_000_000;

/// 一条 TCP 连接（可能是明文或 TLS）。
enum Stream {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Stream {
    fn set_timeout(&self, d: Duration) {
        match self {
            Stream::Plain(s) => {
                let _ = s.set_read_timeout(Some(d));
                let _ = s.set_write_timeout(Some(d));
            }
            Stream::Tls(s) => {
                let _ = s.get_ref().set_read_timeout(Some(d));
                let _ = s.get_ref().set_write_timeout(Some(d));
            }
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.write_all(buf),
            Stream::Tls(s) => s.write_all(buf),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

struct TcpEntry {
    component: String,
    stream: Stream,
    last_used: Instant,
    created: Instant,
}

struct ListenerEntry {
    component: String,
    listener: TcpListener,
    acceptor: Option<native_tls::TlsAcceptor>,
    /// 绑定的地址：`listener_poll` 的事件里带回去，便于组件区分多个监听器。
    bind: String,
    port: u16,
    last_used: Instant,
    created: Instant,
}

struct WordlistEntry {
    component: String,
    items: Vec<String>,
    pos: usize,
    last_used: Instant,
    created: Instant,
}

struct SessionEntry {
    component: String,
    /// 简化的 cookie 罐：name → value。不做域/路径匹配——组件是"一个会话对着
    /// 一个站点"，域隔离靠 `session_open` 的 base_url 与出站白名单。
    cookies: HashMap<String, String>,
    base_url: String,
    ua: String,
    last_used: Instant,
    created: Instant,
}

struct IdentityEntry {
    component: String,
    identity: native_tls::Identity,
    last_used: Instant,
}

/// 所有有状态句柄。`HostCallImpl` 持有一个。
#[derive(Default)]
pub struct StateStore {
    tcp: Mutex<HashMap<String, TcpEntry>>,
    listeners: Mutex<HashMap<String, ListenerEntry>>,
    wordlists: Mutex<HashMap<String, WordlistEntry>>,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    identities: Mutex<HashMap<String, IdentityEntry>>,
    seq: AtomicU64,
}

impl StateStore {
    fn next_handle(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.seq.fetch_add(1, Ordering::Relaxed))
    }

    /// 淘汰空闲/超量的句柄。返回淘汰数量（审计里能看到"为什么我的句柄没了"）。
    pub fn sweep(&self) -> usize {
        let now = Instant::now();
        let mut dropped = 0usize;
        if let Ok(mut m) = self.tcp.lock() {
            m.retain(|_, e| {
                let keep = now.duration_since(e.last_used) <= IDLE_TTL;
                if !keep {
                    dropped += 1;
                }
                keep
            });
            trim(&mut m, &mut dropped, |e| e.created);
        }
        if let Ok(mut m) = self.listeners.lock() {
            m.retain(|_, e| {
                let keep = now.duration_since(e.last_used) <= IDLE_TTL;
                if !keep {
                    dropped += 1;
                }
                keep
            });
            trim(&mut m, &mut dropped, |e| e.created);
        }
        if let Ok(mut m) = self.wordlists.lock() {
            m.retain(|_, e| {
                let keep = now.duration_since(e.last_used) <= IDLE_TTL;
                if !keep {
                    dropped += 1;
                }
                keep
            });
            trim(&mut m, &mut dropped, |e| e.created);
        }
        if let Ok(mut m) = self.sessions.lock() {
            m.retain(|_, e| {
                let keep = now.duration_since(e.last_used) <= IDLE_TTL;
                if !keep {
                    dropped += 1;
                }
                keep
            });
            trim(&mut m, &mut dropped, |e| e.created);
        }
        if let Ok(mut m) = self.identities.lock() {
            m.retain(|_, e| now.duration_since(e.last_used) <= IDLE_TTL);
        }
        dropped
    }

    /// 关掉某个组件的全部句柄（组件被卸载时调）。
    pub fn close_component(&self, component: &str) {
        if let Ok(mut m) = self.tcp.lock() {
            m.retain(|_, e| e.component != component);
        }
        if let Ok(mut m) = self.listeners.lock() {
            m.retain(|_, e| e.component != component);
        }
        if let Ok(mut m) = self.wordlists.lock() {
            m.retain(|_, e| e.component != component);
        }
        if let Ok(mut m) = self.sessions.lock() {
            m.retain(|_, e| e.component != component);
        }
        if let Ok(mut m) = self.identities.lock() {
            m.retain(|_, e| e.component != component);
        }
    }

    // ------------------------------------------------------------------
    // TCP 多轮
    // ------------------------------------------------------------------

    pub fn tcp_open(&self, component: &str, policy: &NetPolicy, v: &Value) -> Result<String, String> {
        let host = req_str(v, "host")?;
        let port = req_port(v)?;
        policy.check(&host, port)?;
        let tls = v.get("tls").and_then(|x| x.as_bool()).unwrap_or(false);
        let sni = v
            .get("server_name")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&host)
            .to_string();
        let connect_ms = v.get("connect_ms").and_then(|x| x.as_u64()).unwrap_or(3_000);
        let timeout = Duration::from_millis(connect_ms.clamp(1, policy.max_timeout_ms));

        let addr = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| format!("解析 {host}:{port} 失败：{e}"))?
            .next()
            .ok_or_else(|| format!("{host}:{port} 没有可用地址"))?;
        let raw = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("连接 {addr} 失败：{e}"))?;
        let _ = raw.set_nodelay(true);
        let stream = if tls {
            let connector = native_tls::TlsConnector::builder()
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true)
                .build()
                .map_err(|e| format!("TLS 连接器创建失败：{e}"))?;
            Stream::Tls(Box::new(
                connector
                    .connect(&sni, raw)
                    .map_err(|e| format!("TLS 握手失败：{e}"))?,
            ))
        } else {
            Stream::Plain(raw)
        };
        let handle = self.next_handle("t");
        let now = Instant::now();
        self.tcp
            .lock()
            .map_err(|_| "tcp 句柄表锁坏了".to_string())?
            .insert(
                handle.clone(),
                TcpEntry {
                    component: component.to_string(),
                    stream,
                    last_used: now,
                    created: now,
                },
            );
        Ok(json!({ "handle": handle, "remote": addr.to_string(), "tls": tls }).to_string())
    }

    pub fn tcp_step(&self, component: &str, policy: &NetPolicy, v: &Value) -> Result<String, String> {
        let handle = req_str(v, "handle")?;
        let payload = v
            .get("payload_b64")
            .and_then(|x| x.as_str())
            .map(|s| B64.decode(s).unwrap_or_default())
            .unwrap_or_default();
        let read_ms = v.get("read_ms").and_then(|x| x.as_u64()).unwrap_or(1_000);
        let expect = v.get("expect_bytes").and_then(|x| x.as_u64()).unwrap_or(8192) as usize;
        let no_read = v.get("no_read").and_then(|x| x.as_bool()).unwrap_or(false);
        let timeout = Duration::from_millis(read_ms.clamp(1, policy.max_timeout_ms));

        let mut map = self.tcp.lock().map_err(|_| "tcp 句柄表锁坏了".to_string())?;
        let entry = map
            .get_mut(&handle)
            .ok_or_else(|| format!("tcp 句柄不存在或已关闭：{handle}"))?;
        if entry.component != component {
            return Err("tcp 句柄属于另一个组件".into());
        }
        entry.last_used = Instant::now();
        entry.stream.set_timeout(timeout);
        let mut written = 0usize;
        if !payload.is_empty() {
            entry
                .stream
                .write_all(&payload)
                .map_err(|e| format!("发送失败：{e}"))?;
            written = payload.len();
        }
        if no_read {
            return Ok(json!({ "written": written, "data_b64": "", "closed": false }).to_string());
        }
        let limit = expect.min(policy.max_read_bytes).max(1);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + timeout;
        let mut closed = false;
        while out.len() < limit && Instant::now() < deadline {
            match entry.stream.read(&mut buf) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => {
                    let take = n.min(limit - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => return Err(format!("读取失败：{e}")),
            }
        }
        Ok(json!({
            "written": written,
            "data_b64": B64.encode(&out),
            "closed": closed,
        })
        .to_string())
    }

    pub fn tcp_close(&self, component: &str, v: &Value) -> Result<String, String> {
        let handle = req_str(v, "handle")?;
        let mut map = self.tcp.lock().map_err(|_| "tcp 句柄表锁坏了".to_string())?;
        match map.get(&handle) {
            Some(e) if e.component != component => Err("tcp 句柄属于另一个组件".into()),
            Some(_) => {
                map.remove(&handle);
                Ok("{}".into())
            }
            None => Ok("{}".into()), // 关一个已关闭的句柄不算错
        }
    }

    // ------------------------------------------------------------------
    // 监听器
    // ------------------------------------------------------------------

    pub fn listener_open(
        &self,
        component: &str,
        policy: &NetPolicy,
        v: &Value,
    ) -> Result<String, String> {
        let bind = v
            .get("bind")
            .and_then(|x| x.as_str())
            .unwrap_or("127.0.0.1")
            .to_string();
        if !policy.listen_bind.iter().any(|b| b == &bind) {
            return Err(format!(
                "绑定地址 `{bind}` 不在 listen_bind 白名单里（允许：{}）",
                if policy.listen_bind.is_empty() {
                    "无，监听功能未开启".to_string()
                } else {
                    policy.listen_bind.join(", ")
                }
            ));
        }
        let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
        let listener = TcpListener::bind((bind.as_str(), port))
            .map_err(|e| format!("监听 {bind}:{port} 失败：{e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置非阻塞失败：{e}"))?;
        let actual = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(port);

        // 给了 tls_identity 就做 TLS 服务端；没给就是明文。
        let acceptor = match v
            .get("tls_identity")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            Some(name) => {
                let ids = self.identities.lock().map_err(|_| "身份表锁坏了".to_string())?;
                let entry = ids
                    .get(name)
                    .ok_or_else(|| format!("TLS 身份 `{name}` 不存在"))?;
                if entry.component != component {
                    return Err("TLS 身份属于另一个组件".into());
                }
                Some(
                    native_tls::TlsAcceptor::new(entry.identity.clone())
                        .map_err(|e| format!("TLS 监听器创建失败：{e}"))?,
                )
            }
            None => None,
        };

        let id = v
            .get("id")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.next_handle("l"));
        let now = Instant::now();
        self.listeners
            .lock()
            .map_err(|_| "监听器表锁坏了".to_string())?
            .insert(
                id.clone(),
                ListenerEntry {
                    component: component.to_string(),
                    listener,
                    acceptor,
                    bind: bind.clone(),
                    port: actual,
                    last_used: now,
                    created: now,
                },
            );
        Ok(json!({ "id": id, "bind": bind, "port": actual }).to_string())
    }

    /// 轮询新连接。每轮最多收 8 条，避免一次调用把整批连接都读进来。
    pub fn listener_poll(
        &self,
        component: &str,
        policy: &NetPolicy,
        v: &Value,
    ) -> Result<String, String> {
        let id = req_str(v, "id")?;
        let wait_ms = v.get("wait_ms").and_then(|x| x.as_u64()).unwrap_or(0);
        let deadline = Instant::now() + Duration::from_millis(wait_ms.min(25_000));
        let mut events = Vec::new();

        loop {
            let accepted = {
                let mut map = self
                    .listeners
                    .lock()
                    .map_err(|_| "监听器表锁坏了".to_string())?;
                let entry = map
                    .get_mut(&id)
                    .ok_or_else(|| format!("监听器不存在或已关闭：{id}"))?;
                if entry.component != component {
                    return Err("监听器属于另一个组件".into());
                }
                entry.last_used = Instant::now();
                match entry.listener.accept() {
                    Ok((sock, remote)) => Ok(Some((
                        sock,
                        remote,
                        entry.acceptor.clone(),
                        entry.port,
                        entry.bind.clone(),
                    ))),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                    Err(e) => Err(format!("accept 失败：{e}")),
                }
            };
            match accepted? {
                Some((sock, remote, acceptor, port, bind_for_event)) => {
                    let timeout = Duration::from_millis(policy.max_timeout_ms.min(2_000));
                    let _ = sock.set_read_timeout(Some(timeout));
                    let _ = sock.set_write_timeout(Some(timeout));
                    let mut data = Vec::new();
                    let mut closed = false;
                    match acceptor {
                        Some(acc) => match acc.accept(sock) {
                            Ok(mut tls) => {
                                let mut buf = [0u8; 4096];
                                match tls.read(&mut buf) {
                                    Ok(0) => closed = true,
                                    Ok(n) => data.extend_from_slice(&buf[..n]),
                                    Err(_) => {}
                                }
                            }
                            Err(e) => events.push(json!({
                                "remote": remote.to_string(),
                                "port": port,
                                "error": format!("TLS 握手失败：{e}"),
                            })),
                        },
                        None => {
                            let mut s = sock;
                            let mut buf = [0u8; 4096];
                            match s.read(&mut buf) {
                                Ok(0) => closed = true,
                                Ok(n) => data.extend_from_slice(&buf[..n]),
                                Err(_) => {}
                            }
                        }
                    }
                    events.push(json!({
                        "remote": remote.to_string(),
                        "bind": bind_for_event,
                        "port": port,
                        "data_b64": B64.encode(&data),
                        "closed": closed,
                    }));
                    if events.len() >= 8 {
                        break;
                    }
                }
                None => {
                    if Instant::now() >= deadline || wait_ms == 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
        Ok(json!({ "events": events }).to_string())
    }

    pub fn listener_close(&self, component: &str, v: &Value) -> Result<String, String> {
        let id = req_str(v, "id")?;
        let mut map = self
            .listeners
            .lock()
            .map_err(|_| "监听器表锁坏了".to_string())?;
        match map.get(&id) {
            Some(e) if e.component != component => Err("监听器属于另一个组件".into()),
            Some(_) => {
                map.remove(&id);
                Ok("{}".into())
            }
            None => Ok("{}".into()),
        }
    }

    // ------------------------------------------------------------------
    // 字典句柄
    // ------------------------------------------------------------------

    pub fn wordlist_open(
        &self,
        component: &str,
        policy: &NetPolicy,
        v: &Value,
    ) -> Result<String, String> {
        let _ = policy;
        let (items, kind) = if let Some(path) = v.get("path").and_then(|x| x.as_str()) {
            // 字典是文件：路径必须过 FsPolicy（由调用方先 resolve，这里收的是绝对路径）。
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("读字典 {path} 失败：{e}"))?;
            (
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                "path".to_string(),
            )
        } else if let Some(words) = v.get("words").and_then(|x| x.as_array()) {
            (
                words
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                "words".to_string(),
            )
        } else if let Some(pairs) = v.get("pairs").and_then(|x| x.as_array()) {
            (
                pairs
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                "pairs".to_string(),
            )
        } else {
            return Err("wordlist_open 需要 path / words / pairs 之一".into());
        };
        if items.is_empty() {
            return Err("字典是空的".into());
        }
        if items.len() > MAX_WORDLIST {
            return Err(format!("字典过大（{} 条，上限 {MAX_WORDLIST}）", items.len()));
        }
        let handle = self.next_handle("w");
        let total = items.len();
        let now = Instant::now();
        self.wordlists
            .lock()
            .map_err(|_| "字典表锁坏了".to_string())?
            .insert(
                handle.clone(),
                WordlistEntry {
                    component: component.to_string(),
                    items,
                    pos: 0,
                    last_used: now,
                    created: now,
                },
            );
        Ok(json!({ "handle": handle, "kind": kind, "total": total }).to_string())
    }

    pub fn wordlist_next(&self, component: &str, v: &Value) -> Result<String, String> {
        let handle = req_str(v, "handle")?;
        let n = v.get("n").and_then(|x| x.as_u64()).unwrap_or(100).clamp(1, 10_000) as usize;
        let mut map = self
            .wordlists
            .lock()
            .map_err(|_| "字典表锁坏了".to_string())?;
        let entry = map
            .get_mut(&handle)
            .ok_or_else(|| format!("字典句柄不存在或已关闭：{handle}"))?;
        if entry.component != component {
            return Err("字典句柄属于另一个组件".into());
        }
        entry.last_used = Instant::now();
        let end = (entry.pos + n).min(entry.items.len());
        let items: Vec<String> = entry.items[entry.pos..end].to_vec();
        entry.pos = end;
        Ok(json!({ "items": items, "done": entry.pos >= entry.items.len() }).to_string())
    }

    pub fn wordlist_seek(&self, component: &str, v: &Value) -> Result<String, String> {
        let handle = req_str(v, "handle")?;
        let position = v.get("position").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
        let mut map = self
            .wordlists
            .lock()
            .map_err(|_| "字典表锁坏了".to_string())?;
        let entry = map
            .get_mut(&handle)
            .ok_or_else(|| format!("字典句柄不存在或已关闭：{handle}"))?;
        if entry.component != component {
            return Err("字典句柄属于另一个组件".into());
        }
        if position > entry.items.len() {
            return Err(format!("position 越界（总数 {}）", entry.items.len()));
        }
        entry.pos = position;
        entry.last_used = Instant::now();
        Ok("{}".into())
    }

    pub fn wordlist_close(&self, component: &str, v: &Value) -> Result<String, String> {
        let handle = req_str(v, "handle")?;
        let mut map = self
            .wordlists
            .lock()
            .map_err(|_| "字典表锁坏了".to_string())?;
        match map.get(&handle) {
            Some(e) if e.component != component => Err("字典句柄属于另一个组件".into()),
            Some(_) => {
                map.remove(&handle);
                Ok("{}".into())
            }
            None => Ok("{}".into()),
        }
    }

    // ------------------------------------------------------------------
    // HTTP 会话（自管 cookie）
    // ------------------------------------------------------------------

    pub fn session_open(&self, component: &str, v: &Value) -> Result<String, String> {
        let name = v
            .get("name")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.next_handle("s"));
        let base_url = v
            .get("base_url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let ua = v
            .get("ua")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("windpencilagent/0.2")
            .to_string();
        let now = Instant::now();
        self.sessions
            .lock()
            .map_err(|_| "会话表锁坏了".to_string())?
            .insert(
                name.clone(),
                SessionEntry {
                    component: component.to_string(),
                    cookies: HashMap::new(),
                    base_url,
                    ua,
                    last_used: now,
                    created: now,
                },
            );
        Ok(json!({ "session": name }).to_string())
    }

    pub fn session_cookies(&self, component: &str, v: &Value) -> Result<String, String> {
        let name = req_str(v, "session")?;
        let mut map = self.sessions.lock().map_err(|_| "会话表锁坏了".to_string())?;
        let entry = map
            .get_mut(&name)
            .ok_or_else(|| format!("会话不存在：{name}"))?;
        if entry.component != component {
            return Err("会话属于另一个组件".into());
        }
        entry.last_used = Instant::now();
        let list: Vec<Value> = entry
            .cookies
            .iter()
            .map(|(k, v)| json!({ "name": k, "value": v }))
            .collect();
        Ok(json!({ "cookies": list }).to_string())
    }

    pub fn session_close(&self, component: &str, v: &Value) -> Result<String, String> {
        let name = req_str(v, "session")?;
        let mut map = self.sessions.lock().map_err(|_| "会话表锁坏了".to_string())?;
        match map.get(&name) {
            Some(e) if e.component != component => Err("会话属于另一个组件".into()),
            Some(_) => {
                map.remove(&name);
                Ok("{}".into())
            }
            None => Ok("{}".into()),
        }
    }

    /// 会话内请求：自动带 cookie、自动收 Set-Cookie。
    pub fn session_request(
        &self,
        component: &str,
        policy: &NetPolicy,
        http: &crate::wasm_services::HttpPolicy,
        v: &Value,
    ) -> Result<String, String> {
        let name = req_str(v, "session")?;
        let (cookies, ua, base) = {
            let mut map = self.sessions.lock().map_err(|_| "会话表锁坏了".to_string())?;
            let entry = map
                .get_mut(&name)
                .ok_or_else(|| format!("会话不存在：{name}"))?;
            if entry.component != component {
                return Err("会话属于另一个组件".into());
            }
            entry.last_used = Instant::now();
            (entry.cookies.clone(), entry.ua.clone(), entry.base_url.clone())
        };
        let _ = policy;

        let url = match v.get("url").and_then(|x| x.as_str()) {
            Some(u) if !u.trim().is_empty() => u.trim().to_string(),
            _ if !base.is_empty() => base.clone(),
            _ => return Err("缺少 url（会话没有 base_url 时必填）".into()),
        };
        let method = v
            .get("method")
            .and_then(|x| x.as_str())
            .unwrap_or("GET")
            .to_ascii_uppercase();
        let body = v.get("body").and_then(|x| x.as_str()).map(str::to_string);
        let mut headers: Vec<(String, String)> = v
            .get("headers")
            .and_then(|x| x.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        headers.push(("User-Agent".into(), ua));
        if !cookies.is_empty() {
            let jar = cookies
                .iter()
                .map(|(k, val)| format!("{k}={val}"))
                .collect::<Vec<_>>()
                .join("; ");
            headers.push(("Cookie".into(), jar));
        }

        let req = crate::wasm_services::HttpRequest {
            method,
            url,
            headers,
            body,
            timeout_ms: v.get("timeout_ms").and_then(|x| x.as_u64()).unwrap_or(10_000),
        };
        let checked = http.check(&req).map_err(crate::host_call::svc_err_public)?;
        let (status, resp_headers, text, truncated) =
            crate::host_call::send_http(checked, req.headers.clone(), req.body.clone(), http.max_body_bytes)?;

        // 收 cookie：只取 name=value，属性（Path/Domain/Expires）忽略。
        let mut new_cookies: Vec<(String, String)> = Vec::new();
        for (k, val) in &resp_headers {
            if k.eq_ignore_ascii_case("set-cookie") {
                if let Some(pair) = val.split(';').next() {
                    if let Some((n, value)) = pair.split_once('=') {
                        new_cookies.push((n.trim().to_string(), value.trim().to_string()));
                    }
                }
            }
        }
        if !new_cookies.is_empty() {
            if let Ok(mut map) = self.sessions.lock() {
                if let Some(entry) = map.get_mut(&name) {
                    for (k, val) in new_cookies {
                        entry.cookies.insert(k, val);
                    }
                }
            }
        }
        Ok(json!({
            "status": status,
            "headers": resp_headers,
            "body": text,
            "truncated": truncated,
        })
        .to_string())
    }

    /// 表单提交：`fields` 由宿主做 URL 编码（组件不该自己拼 query）。
    pub fn session_form(
        &self,
        component: &str,
        policy: &NetPolicy,
        http: &crate::wasm_services::HttpPolicy,
        v: &Value,
    ) -> Result<String, String> {
        let fields = v
            .get("fields")
            .and_then(|x| x.as_object())
            .ok_or_else(|| "缺少对象参数 `fields`".to_string())?;
        let body = fields
            .iter()
            .filter_map(|(k, val)| val.as_str().map(|s| (k.as_str(), s)))
            .map(|(k, val)| format!("{}={}", url_encode(k), url_encode(val)))
            .collect::<Vec<_>>()
            .join("&");
        let method = v
            .get("method")
            .and_then(|x| x.as_str())
            .unwrap_or("POST")
            .to_ascii_uppercase();
        let mut req = serde_json::Map::new();
        req.insert("session".into(), v.get("session").cloned().unwrap_or(Value::Null));
        req.insert("url".into(), v.get("url").cloned().unwrap_or(Value::Null));
        req.insert("method".into(), json!(method));
        req.insert("body".into(), json!(body));
        req.insert(
            "headers".into(),
            json!({ "Content-Type": "application/x-www-form-urlencoded" }),
        );
        self.session_request(component, policy, http, &Value::Object(req))
    }

    // ------------------------------------------------------------------
    // TLS 身份
    // ------------------------------------------------------------------

    pub fn tls_identity_set(&self, component: &str, v: &Value) -> Result<String, String> {
        let name = req_str(v, "name")?;
        let cert = v
            .get("cert_b64")
            .and_then(|x| x.as_str())
            .map(|s| B64.decode(s).unwrap_or_default())
            .ok_or_else(|| "缺少 cert_b64".to_string())?;
        let key = v
            .get("key_b64")
            .and_then(|x| x.as_str())
            .map(|s| B64.decode(s).unwrap_or_default())
            .ok_or_else(|| "缺少 key_b64".to_string())?;
        let identity = native_tls::Identity::from_pkcs8(&cert, &key)
            .map_err(|e| format!("PEM 身份解析失败（需 PKCS#8 私钥）：{e}"))?;
        self.identities
            .lock()
            .map_err(|_| "身份表锁坏了".to_string())?
            .insert(
                name.clone(),
                IdentityEntry {
                    component: component.to_string(),
                    identity,
                    last_used: Instant::now(),
                },
            );
        Ok(json!({ "name": name }).to_string())
    }

    pub fn tls_identity_close(&self, component: &str, v: &Value) -> Result<String, String> {
        let name = req_str(v, "name")?;
        let mut map = self.identities.lock().map_err(|_| "身份表锁坏了".to_string())?;
        match map.get(&name) {
            Some(e) if e.component != component => Err("TLS 身份属于另一个组件".into()),
            Some(_) => {
                map.remove(&name);
                Ok("{}".into())
            }
            None => Ok("{}".into()),
        }
    }
}

fn trim<K, E>(map: &mut HashMap<K, E>, dropped: &mut usize, created: impl Fn(&E) -> Instant)
where
    K: std::hash::Hash + Eq + Clone,
{
    while map.len() > MAX_HANDLES {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, e)| created(e))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest);
        *dropped += 1;
    }
}

fn req_str(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("缺少字符串参数 `{key}`"))
}

fn req_port(v: &Value) -> Result<u16, String> {
    let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0);
    if !(1..=65535).contains(&port) {
        return Err("port 必须在 1..=65535".into());
    }
    Ok(port as u16)
}

/// 表单字段的百分号编码（`application/x-www-form-urlencoded`）。
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> NetPolicy {
        NetPolicy {
            listen_bind: vec!["127.0.0.1".into()],
            ..Default::default()
        }
    }

    /// 句柄方法返回的是 JSON 字符串（`host.call` 的协议），测试里解回 Value 好断言。
    fn v(s: String) -> Value {
        serde_json::from_str(&s).unwrap()
    }

    #[test]
    fn url_encode_handles_space_and_utf8() {
        assert_eq!(url_encode("a b"), "a+b");
        assert_eq!(url_encode("中"), "%E4%B8%AD");
        assert_eq!(url_encode("a=1&b"), "a%3D1%26b");
    }

    #[test]
    fn wordlist_walks_and_reports_done() {
        let store = StateStore::default();
        let out = v(store
            .wordlist_open("core.x", &policy(), &json!({ "words": ["a", "b", "c"] }))
            .unwrap());
        let handle = out["handle"].as_str().unwrap().to_string();
        let req = |h: &str, n: u64| json!({ "handle": h, "n": n });

        let first = v(store.wordlist_next("core.x", &req(&handle, 2)).unwrap());
        assert_eq!(first["items"].as_array().unwrap().len(), 2);
        assert_eq!(first["done"], false);

        let second = v(store.wordlist_next("core.x", &req(&handle, 2)).unwrap());
        assert_eq!(second["items"].as_array().unwrap().len(), 1);
        assert_eq!(second["done"], true);
    }

    #[test]
    fn wordlist_rejects_other_component() {
        let store = StateStore::default();
        let out = v(store
            .wordlist_open("core.a", &policy(), &json!({ "words": ["x"] }))
            .unwrap());
        let handle = out["handle"].as_str().unwrap().to_string();
        let err = store
            .wordlist_next("core.b", &json!({ "handle": handle }))
            .unwrap_err();
        assert!(err.contains("另一个组件"), "{err}");
    }

    #[test]
    fn listener_bind_must_be_allowlisted() {
        let store = StateStore::default();
        // 显式清空白名单：默认值只允许回环，这里要测的是"不在名单里就拒"。
        let p = NetPolicy {
            listen_bind: Vec::new(),
            ..Default::default()
        };
        let err = store
            .listener_open("core.a", &p, &json!({ "port": 0 }))
            .unwrap_err();
        assert!(err.contains("listen_bind"), "{err}");
    }

    #[test]
    fn listener_accepts_a_real_connection() {
        let store = StateStore::default();
        let p = policy();
        let open = v(store
            .listener_open("core.a", &p, &json!({ "bind": "127.0.0.1", "port": 0 }))
            .unwrap());
        let id = open["id"].as_str().unwrap().to_string();
        let port = open["port"].as_u64().unwrap() as u16;

        let client = std::thread::spawn(move || {
            use std::io::Write;
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(b"hello").unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        std::thread::sleep(Duration::from_millis(100));
        let polled = v(store
            .listener_poll("core.a", &p, &json!({ "id": id, "wait_ms": 1000 }))
            .unwrap());
        let events = polled["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "{polled}");
        assert_eq!(events[0]["data_b64"], B64.encode(b"hello"));
        let _ = client.join();
        store.listener_close("core.a", &json!({ "id": id })).unwrap();
    }

    #[test]
    fn sweep_drops_idle_handles() {
        let store = StateStore::default();
        let out = v(store
            .wordlist_open("core.a", &policy(), &json!({ "words": ["x"] }))
            .unwrap());
        let handle = out["handle"].as_str().unwrap().to_string();
        // 手动把 last_used 拨回过去，模拟空闲超时。
        {
            let mut map = store.wordlists.lock().unwrap();
            if let Some(e) = map.get_mut(&handle) {
                e.last_used = Instant::now() - Duration::from_secs(3600);
            }
        }
        assert_eq!(store.sweep(), 1);
        let err = store
            .wordlist_next("core.a", &json!({ "handle": handle }))
            .unwrap_err();
        assert!(err.contains("不存在"), "{err}");
    }
}
