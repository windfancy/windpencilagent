//! `host.call` 的宿主实现：组件触达外部世界的**唯一**出口。
//!
//! ## 为什么参数是 JSON 字符串
//!
//! wt 契约把 kv / 文件 / 网络 / 进程全收进一张方法表，代价是参数没有编译期
//! 类型。补偿手段有两条：本模块对每个方法做**严格**校验（缺键就说缺哪个键），
//! 以及 `docs/wt-host-call.md` 把请求/响应形状写死。
//!
//! ## 三层闸门，缺一不可
//!
//! 1. **声明**：组件清单里的 `capabilities` 必须包含该方法所需能力，否则拒绝。
//!    这条在方法表里静态定义，组件无法自称"我有 fs"就绕过。
//! 2. **策略**：文件走 `FsPolicy`（授权根 + 规范化 + 前缀校验 + 只读），
//!    出站走 `HttpPolicy`（主机白名单 + 方法白名单 + 超时/大小上限）。
//! 3. **审计**：每次调用一行 JSONL，落 `components/<id>/audit.jsonl`。
//!
//! ## 为什么 http 另起线程
//!
//! `HostCall` 是同步接口，而它会被**引擎线程**调用——那里可能正处在
//! `block_on(turn)` 里。此时在当前线程再建 tokio runtime 会 panic
//! （"Cannot start a runtime from within a runtime"）。所以出站请求在独立
//! 线程里跑一个自己的 runtime，结果用 channel 取回；线程开销换来的是"任何
//! 调用点都不会炸"。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use wasm_host::services::FsPolicy;
use wasm_host::wt::HostCall;
use wasm_host::{AuditEvent, AuditKind, AuditSink};

use crate::wasm_services::HttpPolicy;
use wasm_host::HttpRequest;
use wasm_host::ServiceError;

/// 方法 → 所需能力。**表就是权限面**：不在表里的方法一律拒绝。
const METHODS: &[(&str, &str)] = &[
    // P0 本地
    ("kv_get", "kv"),
    ("kv_put", "kv"),
    ("kv_list", "kv"),
    ("kv_delete", "kv"),
    ("fs_read", "fs"),
    ("fs_write", "fs"),
    ("fs_list", "fs"),
    ("audit", "audit"),
    ("sysinfo", "sysinfo"),
    ("http", "http"),
    ("http_batch", "http"),
    ("raw_store", "store"),
    ("raw_store_bytes", "store"),
    ("raw_write", "store"),
    ("raw_stat", "store"),
    ("kb_search", "kb"),
    // P1 网络原语
    ("tcp", "tcp"),
    ("tcp_batch", "tcp"),
    ("udp", "udp"),
    ("dns", "dns"),
    ("dns_query", "dns"),
    ("tls_cert", "tls"),
    // P2 有状态
    ("session_open", "session"),
    ("session_request", "session"),
    ("session_form", "session"),
    ("session_cookies", "session"),
    ("session_close", "session"),
    ("tcp_open", "tcp_stream"),
    ("tcp_step", "tcp_stream"),
    ("tcp_close", "tcp_stream"),
    ("job_start", "job"),
    ("job_poll", "job"),
    ("job_cancel", "job"),
    ("job_resume", "job"),
    ("wordlist_open", "wordlist"),
    ("wordlist_next", "wordlist"),
    ("wordlist_seek", "wordlist"),
    ("wordlist_close", "wordlist"),
    ("listener_open", "listen"),
    ("listener_poll", "listen"),
    ("listener_close", "listen"),
    ("tls_identity_set", "tls_identity"),
    ("tls_identity_close", "tls_identity"),
];

fn capability_of(method: &str) -> Option<&'static str> {
    METHODS
        .iter()
        .find(|(m, _)| *m == method)
        .map(|(_, c)| *c)
}

/// 一个组件允许调用的能力集合。
#[derive(Debug, Default)]
struct Granted {
    /// 组件 id → 已声明能力
    caps: HashMap<String, Vec<String>>,
}

pub struct HostCallImpl {
    /// 组件数据根：`<data>/components`
    root: PathBuf,
    /// 数据根：`raw_store` / `kb_search` / `jobs` 用
    data_root: PathBuf,
    fs: FsPolicy,
    http: HttpPolicy,
    /// 网络原语的策略（主机 + 端口 + 解析器 + 监听地址）。
    net: crate::host_net::NetPolicy,
    read_only: bool,
    audit: Arc<dyn AuditSink>,
    granted: Mutex<Granted>,
    /// 有状态句柄（tcp / listener / wordlist / session / tls 身份）。
    state: Arc<crate::host_state::StateStore>,
    /// 长任务。
    jobs: Arc<crate::host_job::JobStore>,
    /// 预置键值（`app.data` / `app.root` / `app.today`）。
    ///
    /// 组件读不到进程 cwd、读不到环境变量、也读不到系统时间，但"我在哪""今天
    /// 几号"是记忆/技能类组件的必需品。预置值优先于落盘值：应用整体搬家后，
    /// 组件不会继续用旧路径。
    presets: Mutex<BTreeMap<String, String>>,
}

impl HostCallImpl {
    pub fn new(
        data_root: &Path,
        fs: FsPolicy,
        http: HttpPolicy,
        net: crate::host_net::NetPolicy,
        read_only: bool,
        audit: Arc<dyn AuditSink>,
    ) -> Self {
        Self {
            root: data_root.join("components"),
            data_root: data_root.to_path_buf(),
            fs,
            http,
            net,
            read_only,
            audit,
            granted: Mutex::new(Granted::default()),
            presets: Mutex::new(BTreeMap::new()),
            state: Arc::new(crate::host_state::StateStore::default()),
            jobs: Arc::new(crate::host_job::JobStore::new(data_root)),
        }
    }

    /// 卸载组件时关掉它开的全部句柄（连接、监听、字典、会话）。
    pub fn close_component(&self, component: &str) {
        self.state.close_component(component);
    }

    /// 预置一个 kv 键（覆盖同名落盘值）。
    pub fn preset(&self, key: impl Into<String>, value: impl Into<String>) {
        if let Ok(mut p) = self.presets.lock() {
            p.insert(key.into(), value.into());
        }
    }

    fn preset_of(&self, key: &str) -> Option<String> {
        self.presets.lock().ok().and_then(|p| p.get(key).cloned())
    }

    /// 装载组件时登记它声明的能力。没登记的组件调用任何方法都会被拒。
    fn grant(&self, component: &str, caps: &[String]) {
        if let Ok(mut g) = self.granted.lock() {
            g.caps.insert(component.to_string(), caps.to_vec());
        }
    }

    fn check(&self, component: &str, method: &str) -> Result<(), String> {
        let Some(cap) = capability_of(method) else {
            return Err(format!("未知方法：{method}"));
        };
        let g = self.granted.lock().map_err(|_| "能力表锁坏了".to_string())?;
        let has = g
            .caps
            .get(component)
            .map(|c| c.iter().any(|x| x == cap))
            .unwrap_or(false);
        if !has {
            return Err(format!(
                "越权：组件 {component} 未声明能力 `{cap}`，拒绝 {method}"
            ));
        }
        Ok(())
    }

    fn dir_of(&self, component: &str) -> PathBuf {
        self.root.join(component)
    }

    fn kv_path(&self, component: &str) -> PathBuf {
        self.dir_of(component).join("kv.json")
    }

    fn load_kv(&self, component: &str) -> BTreeMap<String, String> {
        std::fs::read(self.kv_path(component))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn store_kv(&self, component: &str, kv: &BTreeMap<String, String>) -> Result<(), String> {
        let dir = self.dir_of(component);
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建组件数据目录失败：{e}"))?;
        let body = serde_json::to_vec(kv).map_err(|e| format!("序列化 kv 失败：{e}"))?;
        std::fs::write(self.kv_path(component), body).map_err(|e| format!("写 kv 失败：{e}"))
    }

    fn audit_line(&self, component: &str, method: &str, ok: bool, note: &str) {
        self.audit.record(&AuditEvent {
            component: component.to_string(),
            kind: if ok { AuditKind::Invoke } else { AuditKind::Denied },
            detail: format!("host.call {method}：{note}"),
        });
        // 审计另落一份 JSONL：宿主侧的事件总线只在进程内，用户要复盘"这个组件
        // 到底碰了什么"时得有个文件。
        let dir = self.dir_of(component);
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let line = serde_json::json!({
            "ts_ms": crate::actions::now_ms(),
            "method": method,
            "ok": ok,
            "note": note,
        });
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("audit.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// 策略错误 → 人话（`ServiceError` 没实现 Display，只能逐档翻）。
pub fn svc_err_public(e: ServiceError) -> String {
    svc_err(e)
}

fn svc_err(e: ServiceError) -> String {
    match e {
        ServiceError::Denied(m) => format!("越权：{m}"),
        ServiceError::InvalidArgs(m) => format!("参数不合法：{m}"),
        ServiceError::Failed(m) => format!("外部失败：{m}"),
    }
}

fn parse(payload: &str) -> Result<serde_json::Value, String> {
    let v: serde_json::Value =
        serde_json::from_str(payload).map_err(|e| format!("payload 不是合法 JSON：{e}"))?;
    if !v.is_object() {
        return Err("payload 必须是 JSON 对象".into());
    }
    Ok(v)
}

fn req_str(v: &serde_json::Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(str::to_string)
        .ok_or_else(|| format!("缺少字符串参数 `{key}`"))
}

impl HostCall for HostCallImpl {
    fn grant(&self, component: &str, caps: &[String]) {
        HostCallImpl::grant(self, component, caps);
    }

    fn call(&self, component: &str, method: &str, payload: &str) -> Result<String, String> {
        let out = self.dispatch(component, method, payload);
        match &out {
            Ok(_) => self.audit_line(component, method, true, "ok"),
            Err(e) => self.audit_line(component, method, false, e),
        }
        out
    }
}

impl HostCallImpl {
    fn dispatch(&self, component: &str, method: &str, payload: &str) -> Result<String, String> {
        self.check(component, method)?;
        match method {
            "kv_get" => {
                let v = parse(payload)?;
                let key = req_str(&v, "key")?;
                let kv = self.load_kv(component);
                let value = match self.preset_of(&key).or_else(|| kv.get(&key).cloned()) {
                    // 值可能是 JSON（对象/数组）也可能是纯文本：能解析就原样嵌回，
                    // 解析不了就当一个字符串——组件写进来的东西组件自己认得。
                    Some(raw) => serde_json::from_str(&raw)
                        .unwrap_or(serde_json::Value::String(raw)),
                    None => serde_json::Value::Null,
                };
                Ok(serde_json::json!({ "value": value }).to_string())
            }
            "kv_put" => {
                let v = parse(payload)?;
                let key = req_str(&v, "key")?;
                let value = v.get("value").cloned().unwrap_or(serde_json::Value::Null);
                let mut kv = self.load_kv(component);
                kv.insert(key, value.to_string());
                self.store_kv(component, &kv)?;
                Ok("{}".into())
            }
            "kv_list" => {
                let kv = self.load_kv(component);
                let mut keys: Vec<String> = kv.keys().cloned().collect();
                if let Ok(p) = self.presets.lock() {
                    for k in p.keys() {
                        if !keys.contains(k) {
                            keys.push(k.clone());
                        }
                    }
                }
                Ok(serde_json::json!({ "keys": keys }).to_string())
            }
            "kv_delete" => {
                let v = parse(payload)?;
                let key = req_str(&v, "key")?;
                let mut kv = self.load_kv(component);
                kv.remove(&key);
                self.store_kv(component, &kv)?;
                Ok("{}".into())
            }
            "fs_read" => {
                let v = parse(payload)?;
                let path = req_str(&v, "path")?;
                if v.get("binary").and_then(|b| b.as_bool()).unwrap_or(false) {
                    return Err("fs_read 暂不支持 binary（P0 只保证文本）".into());
                }
                let real = self.fs.resolve_read(&path)?;
                let bytes = std::fs::read(&real).map_err(|e| format!("读文件失败：{e}"))?;
                let max = v
                    .get("max_bytes")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(4 * 1024 * 1024) as usize;
                let truncated = bytes.len() > max;
                let slice = &bytes[..bytes.len().min(max)];
                // 截断可能切在 UTF-8 中间：丢尾字节而不是报错，组件拿到的仍是合法文本。
                let text = match std::str::from_utf8(slice) {
                    Ok(s) => s.to_string(),
                    Err(e) => String::from_utf8_lossy(&slice[..e.valid_up_to()]).into_owned(),
                };
                Ok(serde_json::json!({
                    "path": real.display().to_string(),
                    "bytes": bytes.len(),
                    "truncated": truncated,
                    "content": text,
                })
                .to_string())
            }
            "fs_write" => {
                if self.read_only {
                    return Err("只读会话：拒绝写文件".into());
                }
                let v = parse(payload)?;
                let path = req_str(&v, "path")?;
                let text = req_str(&v, "text")?;
                let real = self.fs.resolve_write(&path)?;
                if let Some(parent) = real.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("创建目录失败：{e}"))?;
                }
                std::fs::write(&real, text.as_bytes())
                    .map_err(|e| format!("写文件失败：{e}"))?;
                Ok(serde_json::json!({ "bytes": text.len() }).to_string())
            }
            "fs_list" => {
                let v = parse(payload)?;
                let root = req_str(&v, "root")?;
                let recursive = v.get("recursive").and_then(|x| x.as_bool()).unwrap_or(false);
                let limit = v.get("limit").and_then(|x| x.as_u64()).unwrap_or(200) as usize;
                let exts: Vec<String> = v
                    .get("extensions")
                    .and_then(|x| x.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
                            .collect()
                    })
                    .unwrap_or_default();
                let real = self.fs.resolve_read(&root)?;
                let mut entries: Vec<serde_json::Value> = Vec::new();
                walk(&real, recursive, &exts, limit, &mut entries);
                Ok(serde_json::json!({ "entries": entries }).to_string())
            }
            "audit" => {
                let v = parse(payload)?;
                let event = v
                    .get("event")
                    .and_then(|x| x.as_str())
                    .unwrap_or("note")
                    .to_string();
                self.audit_line(component, "audit", true, &event);
                Ok("{}".into())
            }
            "sysinfo" => Ok(serde_json::json!({
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "family": std::env::consts::FAMILY,
                // 故意不给用户名/环境变量：组件拿不到就无从泄漏。
            })
            .to_string()),
            "http" => self.http_call(component, payload),
            "http_batch" => self.http_batch(component, payload),
            "raw_store" => self.raw_store(component, payload, false),
            "raw_store_bytes" => self.raw_store(component, payload, true),
            "raw_write" => self.raw_write(component, payload),
            "raw_stat" => self.raw_stat(component, payload),
            "kb_search" => self.kb_search(component, payload),
            // ---- P1：网络原语（策略在 NetPolicy，主机 + 端口 + 解析器三道）----
            "tcp" => {
                let v = parse(payload)?;
                let spec = crate::host_net::TcpSpec::from_json(&v)?;
                crate::host_net::tcp_probe(&self.net, &spec).map(|v| v.to_string())
            }
            "tcp_batch" => self.tcp_batch(component, payload),
            "udp" => {
                let v = parse(payload)?;
                crate::host_net::udp_probe(&self.net, &v).map(|x| x.to_string())
            }
            "dns" => self.dns(payload, false),
            "dns_query" => self.dns(payload, true),
            "tls_cert" => {
                let v = parse(payload)?;
                crate::host_net::tls_cert(&self.net, &v).map(|x| x.to_string())
            }
            // ---- P2：有状态（句柄归属 + TTL 由 StateStore 管）----
            "session_open" => self.state.session_open(component, &parse(payload)?),
            "session_request" => {
                let v = parse(payload)?;
                self.state
                    .session_request(component, &self.net, &self.http, &v)
            }
            "session_form" => {
                let v = parse(payload)?;
                self.state
                    .session_form(component, &self.net, &self.http, &v)
            }
            "session_cookies" => self.state.session_cookies(component, &parse(payload)?),
            "session_close" => self.state.session_close(component, &parse(payload)?),
            "tcp_open" => {
                let v = parse(payload)?;
                self.state.tcp_open(component, &self.net, &v)
            }
            "tcp_step" => {
                let v = parse(payload)?;
                self.state.tcp_step(component, &self.net, &v)
            }
            "tcp_close" => self.state.tcp_close(component, &parse(payload)?),
            "job_start" => self.jobs.start(self.job_runner(), &parse(payload)?),
            "job_poll" => self.jobs.poll(&parse(payload)?),
            "job_cancel" => self.jobs.cancel(&parse(payload)?),
            "job_resume" => self.jobs.resume(self.job_runner(), &parse(payload)?),
            "wordlist_open" => {
                let v = self.resolve_wordlist(parse(payload)?)?;
                self.state.wordlist_open(component, &self.net, &v)
            }
            "wordlist_next" => self.state.wordlist_next(component, &parse(payload)?),
            "wordlist_seek" => self.state.wordlist_seek(component, &parse(payload)?),
            "wordlist_close" => self.state.wordlist_close(component, &parse(payload)?),
            "listener_open" => {
                let v = parse(payload)?;
                self.state.listener_open(component, &self.net, &v)
            }
            "listener_poll" => {
                let v = parse(payload)?;
                self.state.listener_poll(component, &self.net, &v)
            }
            "listener_close" => self.state.listener_close(component, &parse(payload)?),
            "tls_identity_set" => self.state.tls_identity_set(component, &parse(payload)?),
            "tls_identity_close" => self.state.tls_identity_close(component, &parse(payload)?),
            other => Err(format!("未知方法：{other}")),
        }
    }

    fn job_runner(&self) -> crate::host_job::JobRunner {
        crate::host_job::JobRunner {
            http: self.http.clone(),
            net: self.net.clone(),
            read_only: self.read_only,
        }
    }

    fn http_call(&self, _component: &str, payload: &str) -> Result<String, String> {
        let v = parse(payload)?;
        let req = HttpRequest {
            method: v
                .get("method")
                .and_then(|x| x.as_str())
                .unwrap_or("GET")
                .to_ascii_uppercase(),
            url: req_str(&v, "url")?,
            headers: v
                .get("headers")
                .and_then(|x| x.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            body: v.get("body").and_then(|x| x.as_str()).map(str::to_string),
            timeout_ms: v.get("timeout_ms").and_then(|x| x.as_u64()).unwrap_or(10_000),
        };
        // 策略校验在宿主侧做（白名单 + 方法 + scheme + 超时上限），组件只能"申请"。
        let checked = self.http.check(&req).map_err(svc_err)?;
        let (status, headers, body, truncated) = send_http(
            checked,
            req.headers.clone(),
            req.body.clone(),
            self.http.max_body_bytes,
        )?;
        Ok(json!({
            "status": status,
            "headers": headers,
            "body": body,
            "truncated": truncated,
        })
        .to_string())
    }

    /// 批量 HTTP：逐条发、逐条报错。**不因一条失败整批失败**——扫描场景里
    /// 一半目标超时是常态，整批报错等于让组件没法汇总。
    fn http_batch(&self, component: &str, payload: &str) -> Result<String, String> {
        let _ = component;
        let v = parse(payload)?;
        let items = v
            .get("requests")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "缺少数组参数 `requests`".to_string())?;
        if items.is_empty() {
            return Err("requests 是空的".into());
        }
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            let req = HttpRequest {
                method: item
                    .get("method")
                    .and_then(|x| x.as_str())
                    .unwrap_or("GET")
                    .to_ascii_uppercase(),
                url: item
                    .get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                headers: item
                    .get("headers")
                    .and_then(|x| x.as_object())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, val)| {
                                val.as_str().map(|s| (k.clone(), s.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                body: item.get("body").and_then(|x| x.as_str()).map(str::to_string),
                timeout_ms: item
                    .get("timeout_ms")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(10_000),
            };
            let out = match self.http.check(&req) {
                Ok(checked) => send_http(
                    checked,
                    req.headers.clone(),
                    req.body.clone(),
                    self.http.max_body_bytes,
                )
                .map(|(status, headers, body, truncated)| {
                    json!({
                        "ok": true,
                        "status": status,
                        "headers": headers,
                        "body": body,
                        "truncated": truncated,
                    })
                }),
                Err(e) => Err(svc_err(e)),
            };
            results.push(match out {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e }),
            });
        }
        Ok(json!({ "results": results }).to_string())
    }

    /// 批量 TCP：只判连通（可带 payload 抓 banner）。
    fn tcp_batch(&self, component: &str, payload: &str) -> Result<String, String> {
        let _ = component;
        let v = parse(payload)?;
        let items = v
            .get("targets")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "缺少数组参数 `targets`".to_string())?;
        if items.is_empty() {
            return Err("targets 是空的".into());
        }
        if items.len() > 1_024 {
            return Err(format!("一次最多 1024 个目标（收到 {}）", items.len()));
        }
        // 先整体校验：白名单外的目标不该跑到一半才报错。
        let mut specs = Vec::with_capacity(items.len());
        for item in items {
            let spec = crate::host_net::TcpSpec::from_json(item)?;
            self.net.check(&spec.host, spec.port)?;
            specs.push(spec);
        }
        let concurrency = v
            .get("concurrency")
            .and_then(|x| x.as_u64())
            .unwrap_or(8)
            .clamp(1, 32) as usize;
        let net = &self.net;
        // 队列与结果放在 scope 之外：`scope.spawn` 借的是引用，被借的变量必须
        // 活得比 scope 长，否则编译期就过不去（这是 scope 的语义，不是笔误）。
        let queue = Mutex::new(specs.into_iter().enumerate().collect::<Vec<_>>());
        let out = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..concurrency {
                let queue = &queue;
                let out = &out;
                handles.push(scope.spawn(move || {
                    while let Some((i, spec)) = queue.lock().ok().and_then(|mut q| q.pop()) {
                    let mut r = crate::host_net::tcp_probe(net, &spec).unwrap_or_else(|e| {
                        json!({ "open": false, "banner_b64": "", "elapsed_ms": 0, "error": e })
                    });
                    r["index"] = json!(i);
                    r["host"] = json!(spec.host);
                    r["port"] = json!(spec.port);
                        if let Ok(mut o) = out.lock() {
                            o.push(r);
                        }
                    }
                }));
            }
            for h in handles {
                let _ = h.join();
            }
        });
        let mut results = out.into_inner().unwrap_or_default();
        results.sort_by_key(|r| r.get("index").and_then(|x| x.as_u64()).unwrap_or(0));
        Ok(json!({ "results": results }).to_string())
    }

    /// DNS 查询。`detailed=false` 给 `dns` 的字符串列表，`true` 给 `dns_query`
    /// 的 `{type, ttl, value}`。
    fn dns(&self, payload: &str, detailed: bool) -> Result<String, String> {
        let v = parse(payload)?;
        let name = req_str(&v, "name")?;
        // 两种形状：`dns` 用 rtype，`dns_query` 用 qtype。都认。
        let qtype = v
            .get("qtype")
            .or_else(|| v.get("rtype"))
            .and_then(|x| x.as_str())
            .unwrap_or("A")
            .to_ascii_uppercase();
        self.net.check_host(&name)?;
        let resolver = self.net.resolver(v.get("resolver").and_then(|x| x.as_str()))?;
        let records = match resolver {
            Some(addr) => crate::host_dns::query(
                &name,
                &qtype,
                addr,
                std::time::Duration::from_millis(self.net.max_timeout_ms),
            )?,
            None => {
                if qtype != "A" && qtype != "AAAA" {
                    return Err(format!(
                        "{qtype} 记录需要显式 resolver（系统解析只给 A/AAAA；在 dns_resolvers 里加一个）"
                    ));
                }
                crate::host_dns::system_resolve(&name)?
            }
        };
        if detailed {
            Ok(json!({
                "records": records
                    .iter()
                    .map(|r| json!({ "type": r.rtype, "ttl": r.ttl, "value": r.value }))
                    .collect::<Vec<_>>(),
            })
            .to_string())
        } else {
            Ok(json!({
                "records": records.iter().map(|r| r.value.clone()).collect::<Vec<_>>(),
            })
            .to_string())
        }
    }

    // ------------------------------------------------------------------
    // 原始结果落盘
    // ------------------------------------------------------------------

    fn raw_dir(&self, component: &str) -> PathBuf {
        self.dir_of(component).join("raw")
    }

    /// 文件名清洗：只留字母数字与 `. _ -`，且不以点开头。
    ///
    /// `raw_store` 的 `name` 来自组件，直接拼路径就能 `../../` 越界；清洗比
    /// "先拼再校验"更难写错。
    fn safe_name(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = cleaned.trim_start_matches('.').trim();
        if trimmed.is_empty() {
            "unnamed".to_string()
        } else {
            trimmed.chars().take(96).collect()
        }
    }

    fn raw_store(&self, component: &str, payload: &str, binary: bool) -> Result<String, String> {
        if self.read_only {
            return Err("只读会话：拒绝落盘".into());
        }
        let v = parse(payload)?;
        let name = req_str(&v, "name")?;
        let mime = v
            .get("mime")
            .and_then(|x| x.as_str())
            .unwrap_or("text/plain")
            .to_string();
        let bytes = if binary {
            let b64 = req_str(&v, "content_b64")?;
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.as_bytes())
                .map_err(|e| format!("content_b64 不是合法 base64：{e}"))?
        } else {
            req_str(&v, "content")?.into_bytes()
        };
        let dir = self.raw_dir(component);
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建 raw 目录失败：{e}"))?;
        let path = dir.join(Self::safe_name(&name));
        std::fs::write(&path, &bytes).map_err(|e| format!("写 raw 文件失败：{e}"))?;
        Ok(json!({
            "path": path.display().to_string(),
            "bytes": bytes.len(),
            "mime": mime,
        })
        .to_string())
    }

    /// 定位写：`offset` 给定时从该位置写（断点续传的分片）。
    fn raw_write(&self, component: &str, payload: &str) -> Result<String, String> {
        if self.read_only {
            return Err("只读会话：拒绝落盘".into());
        }
        use std::io::{Seek, SeekFrom, Write};
        let v = parse(payload)?;
        let file = req_str(&v, "file")?;
        let bytes = {
            let b64 = req_str(&v, "content_b64")?;
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.as_bytes())
                .map_err(|e| format!("content_b64 不是合法 base64：{e}"))?
        };
        let offset = v.get("offset").and_then(|x| x.as_u64());
        let dir = self.raw_dir(component);
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建 raw 目录失败：{e}"))?;
        let path = dir.join(Self::safe_name(&file));
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(offset.is_none())
            .open(&path)
            .map_err(|e| format!("打开 raw 文件失败：{e}"))?;
        if let Some(off) = offset {
            f.seek(SeekFrom::Start(off))
                .map_err(|e| format!("定位写失败：{e}"))?;
        }
        f.write_all(&bytes)
            .map_err(|e| format!("写 raw 文件失败：{e}"))?;
        let total = f.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(json!({
            "path": path.display().to_string(),
            "written": bytes.len(),
            "bytes": total,
        })
        .to_string())
    }

    fn raw_stat(&self, component: &str, payload: &str) -> Result<String, String> {
        let v = parse(payload)?;
        let file = req_str(&v, "file")?;
        let path = self.raw_dir(component).join(Self::safe_name(&file));
        let meta = std::fs::metadata(&path).ok();
        Ok(json!({
            "path": path.display().to_string(),
            "exists": meta.is_some(),
            "bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "mtime_ms": meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
        .to_string())
    }

    // ------------------------------------------------------------------
    // 知识库检索
    // ------------------------------------------------------------------

    /// 朴素全文检索：遍历 `<data>/knowledge` 下的 md/txt，按词频打分。
    ///
    /// 不做向量检索的理由：这一步是给组件"快速找一段相关材料"用的，
    /// 词频 + 标题加权在知识库规模（几百篇）下已经够准；引入嵌入模型会让
    /// 宿主多背一个模型加载器，代价远大于收益。
    fn kb_search(&self, component: &str, payload: &str) -> Result<String, String> {
        let _ = component;
        let v = parse(payload)?;
        let query = req_str(&v, "query")?;
        let top = v.get("top").or_else(|| v.get("limit")).and_then(|x| x.as_u64()).unwrap_or(5) as usize;
        let terms = query_terms(&query);
        if terms.is_empty() {
            return Err("query 是空的".into());
        }
        let root = self.data_root.join("knowledge");
        let mut files = Vec::new();
        collect_docs(&root, &mut files, 500);
        let mut hits: Vec<(u64, String, String)> = Vec::new();
        for path in files {
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            if text.len() > 512 * 1024 {
                continue;
            }
            let lower = text.to_lowercase();
            let title = text
                .lines()
                .find_map(|l| l.strip_prefix("# "))
                .map(str::to_string)
                .unwrap_or_else(|| {
                    path.file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            let title_lower = title.to_lowercase();
            let mut score = 0u64;
            for t in &terms {
                score += lower.matches(t.as_str()).count() as u64;
                // 标题命中权重 ×3：标题相关的文档通常整体更相关。
                score += (title_lower.matches(t.as_str()).count() as u64) * 3;
            }
            if score == 0 {
                continue;
            }
            // 正文只给命中附近的片段，避免把整篇文档塞给模型。
            let body = excerpt(&text, &terms, 320);
            hits.push((score, title, body));
        }
        hits.sort_by_key(|h| std::cmp::Reverse(h.0));
        let out: Vec<Value> = hits
            .into_iter()
            .take(top.clamp(1, 50))
            .map(|(score, title, body)| json!({ "title": title, "body": body, "score": score }))
            .collect();
        Ok(json!({ "hits": out }).to_string())
    }

    /// `wordlist_open` 的 `path` 要过 FsPolicy：字典是文件，组件不能借它读任意路径。
    fn resolve_wordlist(&self, mut v: serde_json::Value) -> Result<serde_json::Value, String> {
        if let Some(path) = v.get("path").and_then(|x| x.as_str()).map(str::to_string) {
            let real = self.fs.resolve_read(&path)?;
            v["path"] = json!(real.display().to_string());
        }
        Ok(v)
    }
}

/// 一次出站请求的结果：状态码 / 头 / 正文 / 是否被截断。
pub type HttpResponseParts = (u16, Vec<(String, String)>, String, bool);

/// 发一次 HTTP。抽成自由函数是因为三处要用（`http` / `http_batch` / 任务线程），
/// 而 `JobRunner` 拿不到 `HostCallImpl` 的 `&self`。
pub fn send_http(
    checked: crate::wasm_services::CheckedRequest,
    headers: Vec<(String, String)>,
    body: Option<String>,
    max_body: usize,
) -> Result<HttpResponseParts, String> {
    // 独立线程跑 runtime：调用点可能已经在别的 tokio runtime 里（见文件头）。
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("wpa-hostcall-http".into())
        .spawn(move || {
            let out = (|| -> Result<HttpResponseParts, String> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("runtime 创建失败：{e}"))?;
                rt.block_on(async move {
                    let client = reqwest::Client::builder()
                        .timeout(checked.timeout)
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .map_err(|e| format!("HTTP 客户端创建失败：{e}"))?;
                    let mut rb = client.request(checked.method.clone(), checked.url.clone());
                    for (k, v) in &headers {
                        rb = rb.header(k, v);
                    }
                    if let Some(b) = body {
                        rb = rb.body(b);
                    }
                    let resp = rb.send().await.map_err(|e| format!("请求失败：{e}"))?;
                    let status = resp.status().as_u16();
                    let hdrs: Vec<(String, String)> = resp
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
                        .collect();
                    let bytes = resp.bytes().await.map_err(|e| format!("读响应失败：{e}"))?;
                    let truncated = bytes.len() > max_body;
                    let slice = &bytes[..bytes.len().min(max_body)];
                    Ok((
                        status,
                        hdrs,
                        String::from_utf8_lossy(slice).into_owned(),
                        truncated,
                    ))
                })
            })();
            let _ = tx.send(out);
        })
        .map_err(|e| format!("起线程失败：{e}"))?;
    rx.recv_timeout(Duration::from_secs(60))
        .map_err(|_| "出站请求超时".to_string())?
}

/// 收集知识库文档（只收 md/txt，深度与数量都有上限）。
fn collect_docs(dir: &Path, out: &mut Vec<PathBuf>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= limit {
            return;
        }
        let p = e.path();
        if p.is_dir() {
            collect_docs(&p, out, limit);
            continue;
        }
        let ext = p
            .extension()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "md" | "markdown" | "txt") {
            out.push(p);
        }
    }
}

/// 查询分词。
///
/// 中文没有空格：只按空白切会把"端口扫描"当成一个整串，只写了"端口"的文档
/// 就永远匹配不到。所以长词再切一遍 bigram（`端口` / `口扫` / `扫描`）——
/// 这是中文检索的常规做法，代价是噪声略增，收益是"该命中的不会漏"。
fn query_terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |t: String| {
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    };
    for word in query.split(|c: char| {
        c.is_whitespace() || "，。、；：！？,.;:!?()（）[]【】\"'".contains(c)
    }) {
        let w = word.trim().to_lowercase();
        if w.is_empty() {
            continue;
        }
        push(w.clone());
        let chars: Vec<char> = w.chars().collect();
        if chars.len() > 2 && chars.iter().any(|c| !c.is_ascii()) {
            for win in chars.windows(2) {
                push(win.iter().collect());
            }
        }
    }
    out
}

/// 取命中词附近的一段正文。
fn excerpt(text: &str, terms: &[String], max: usize) -> String {
    let lower = text.to_lowercase();
    let at = terms
        .iter()
        .filter_map(|t| lower.find(t.as_str()))
        .min()
        .unwrap_or(0);
    // 从命中点往前留 80 字节，尽量给出上下文而不是从词中间开始。
    let start = text
        .char_indices()
        .map(|(i, _)| i)
        .filter(|i| *i <= at.saturating_sub(80))
        .max()
        .unwrap_or(0);
    text[start..]
        .chars()
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// 递归列文件；`limit` 是硬上限（组件拿到的是列表，不是无底洞）。
fn walk(dir: &Path, recursive: bool, exts: &[String], limit: usize, out: &mut Vec<serde_json::Value>) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= limit {
            return;
        }
        let p = e.path();
        if p.is_dir() {
            // 目录也进结果：知识库/技能都是"一个子目录一个库"，
            // 只列文件的话组件永远看不到它们（这是踩过的坑）。
            out.push(serde_json::json!({
                "path": p.display().to_string(),
                "bytes": 0,
                "mtime_ms": 0,
                "dir": true,
            }));
            if recursive {
                walk(&p, recursive, exts, limit, out);
            }
            continue;
        }
        if !exts.is_empty() {
            let ext = p
                .extension()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if !exts.iter().any(|x| x == &ext) {
                continue;
            }
        }
        let bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
        let mtime_ms = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        out.push(serde_json::json!({
            "path": p.display().to_string(),
            "bytes": bytes,
            "mtime_ms": mtime_ms,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_host::NullAudit;

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("wpa-hostcall-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn host(root: &Path, writable: bool) -> HostCallImpl {
        let data = root.join("data");
        let fs_root = root.join("fs");
        std::fs::create_dir_all(&fs_root).unwrap();
        HostCallImpl::new(
            &data,
            FsPolicy::rooted(vec![fs_root], writable),
            HttpPolicy::default(),
            crate::host_net::NetPolicy::default(),
            !writable,
            Arc::new(NullAudit),
        )
    }

    #[test]
    fn kv_roundtrip_is_namespaced_per_component() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["kv".into()]);
        h.grant("core.b", &["kv".into()]);

        h.call("core.a", "kv_put", r#"{"key":"k","value":"v1"}"#).unwrap();
        let got = h.call("core.a", "kv_get", r#"{"key":"k"}"#).unwrap();
        assert_eq!(got, r#"{"value":"v1"}"#);
        // 另一个组件看不到
        let other = h.call("core.b", "kv_get", r#"{"key":"k"}"#).unwrap();
        assert_eq!(other, r#"{"value":null}"#);
    }

    #[test]
    fn undeclared_capability_is_denied() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["kv".into()]);
        let err = h.call("core.a", "fs_read", r#"{"path":"x"}"#).unwrap_err();
        assert!(err.contains("越权"), "{err}");
        // 完全没登记的组件连 kv 都不行
        let err = h.call("core.unknown", "kv_get", r#"{"key":"k"}"#).unwrap_err();
        assert!(err.contains("越权"), "{err}");
    }

    #[test]
    fn fs_write_is_refused_in_read_only_session() {
        let dir = tmp();
        let h = host(&dir, false);
        h.grant("core.a", &["fs".into()]);
        let target = dir.join("fs").join("a.md");
        let err = h
            .call(
                "core.a",
                "fs_write",
                &serde_json::json!({"path": target.display().to_string(), "text": "x"}).to_string(),
            )
            .unwrap_err();
        assert!(err.contains("只读"), "{err}");
    }

    #[test]
    fn fs_path_outside_roots_is_refused() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["fs".into()]);
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        let err = h
            .call(
                "core.a",
                "fs_read",
                &serde_json::json!({"path": outside.display().to_string()}).to_string(),
            )
            .unwrap_err();
        assert!(err.contains("越出授权根") || err.contains("未授权"), "{err}");
    }

    #[test]
    fn fs_read_write_and_list_inside_root() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["fs".into()]);
        let f = dir.join("fs").join("note.md");
        h.call(
            "core.a",
            "fs_write",
            &serde_json::json!({"path": f.display().to_string(), "text": "hello"}).to_string(),
        )
        .unwrap();
        let got = h
            .call(
                "core.a",
                "fs_read",
                &serde_json::json!({"path": f.display().to_string()}).to_string(),
            )
            .unwrap();
        assert!(got.contains("\"content\":\"hello\""), "{got}");

        let list = h
            .call(
                "core.a",
                "fs_list",
                &serde_json::json!({"root": dir.join("fs").display().to_string(), "extensions": ["md"]})
                    .to_string(),
            )
            .unwrap();
        assert!(list.contains("note.md"), "{list}");
    }

    #[test]
    fn audit_writes_a_jsonl_line_per_call() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["kv".into()]);
        h.call("core.a", "kv_get", r#"{"key":"missing"}"#).unwrap();
        let log = dir.join("data/components/core.a/audit.jsonl");
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("kv_get"), "{text}");
        assert!(text.contains("\"ok\":true"), "{text}");
    }

    #[test]
    fn unknown_method_and_bad_payload_are_reported() {
        let dir = tmp();
        let h = host(&dir, true);
        h.grant("core.a", &["kv".into()]);
        assert!(h.call("core.a", "nope", "{}").unwrap_err().contains("未知方法"));
        assert!(h
            .call("core.a", "kv_get", "not json")
            .unwrap_err()
            .contains("JSON"));
        assert!(h
            .call("core.a", "kv_get", "{}")
            .unwrap_err()
            .contains("缺少字符串参数"));
    }
}
