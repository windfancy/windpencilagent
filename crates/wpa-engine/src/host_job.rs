//! P2 长任务：`job_start` / `job_poll` / `job_cancel` / `job_resume`。
//!
//! 组件做批量探测时不能一个调用卡十分钟——模型在等、界面在转圈。所以契约是
//! "起任务拿 id，然后轮询"。宿主这边负责并发、限速、重试、取消与断点续跑，
//! 组件只负责解释结果。
//!
//! ## 只做两类任务
//!
//! `http_batch`（一堆 HTTP 请求）与 `tcp_batch`（一堆 host:port）。这不是偷懒：
//! 组件要做的批量工作，剥到最里层就是这两种 IO。把"扫什么、怎么判"留在组件里，
//! 宿主只执行"发出去、把回包给你"，协议状态机就不会跑到宿主来。
//!
//! ## 断点续跑
//!
//! 每完成一项就把 checkpoint 写 `<data>/jobs/<id>.json`（含 spec 与已完成下标）。
//! 进程崩了，`job_resume` 读回 checkpoint、只跑剩下的项。不写这份文件，
//! "长任务"在重启面前就等于从零开始。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::host_net::{tcp_probe, NetPolicy, TcpSpec};
use crate::wasm_services::{HttpPolicy, HttpRequest};

const MAX_FINDINGS: usize = 2_000;
const JOB_TTL: Duration = Duration::from_secs(1_800);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Done,
    Cancelled,
    Error,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

struct JobState {
    id: String,
    kind: String,
    status: JobStatus,
    total: usize,
    done: usize,
    done_indexes: Vec<usize>,
    findings: Vec<Value>,
    dropped: usize,
    error: Option<String>,
    started_ms: u64,
    finished_ms: u64,
    touched: Instant,
}

pub struct Job {
    state: Mutex<JobState>,
    cancel: AtomicBool,
    spec: Value,
}

impl Job {
    fn new(id: String, kind: String, total: usize, spec: Value) -> Self {
        Self {
            state: Mutex::new(JobState {
                id,
                kind,
                status: JobStatus::Running,
                total,
                done: 0,
                done_indexes: Vec::new(),
                findings: Vec::new(),
                dropped: 0,
                error: None,
                started_ms: crate::actions::now_ms(),
                finished_ms: 0,
                touched: Instant::now(),
            }),
            cancel: AtomicBool::new(false),
            spec,
        }
    }

    fn add(&self, finding: Value) {
        let Ok(mut s) = self.state.lock() else { return };
        s.done += 1;
        s.touched = Instant::now();
        if let Some(i) = finding.get("index").and_then(Value::as_u64) {
            s.done_indexes.push(i as usize);
        }
        if s.findings.len() < MAX_FINDINGS {
            s.findings.push(finding);
        } else {
            s.dropped += 1;
        }
    }

    fn finish(&self, status: JobStatus, error: Option<String>) {
        if let Ok(mut s) = self.state.lock() {
            s.status = status;
            s.error = error;
            s.finished_ms = crate::actions::now_ms();
            s.touched = Instant::now();
        }
    }

    pub fn snapshot(&self) -> Value {
        let Ok(s) = self.state.lock() else {
            return json!({ "status": "error", "error": "job 状态锁坏了" });
        };
        json!({
            "job_id": s.id,
            "kind": s.kind,
            "status": s.status.as_str(),
            "done": s.done,
            "done_indexes": s.done_indexes,
            "total": s.total,
            "findings": s.findings,
            "dropped": s.dropped,
            "error": s.error,
            "started_ms": s.started_ms,
            "finished_ms": s.finished_ms,
            "updated_ms": crate::actions::now_ms(),
        })
    }

    fn checkpoint(&self) -> Value {
        let mut v = self.snapshot();
        v["spec"] = self.spec.clone();
        v
    }
}

/// 任务执行器：把"发一次请求 / 探一个端口"的能力交给任务线程。
///
/// 用独立结构体而不是让任务线程持有 `HostCallImpl`：`HostCall` 是 `&self`
/// 同步接口，任务线程需要 `'static`；把三份策略（http / net / 只读）克隆一份
/// 出来最省事，也避免了生命周期上的将就。
#[derive(Clone)]
pub struct JobRunner {
    pub http: HttpPolicy,
    pub net: NetPolicy,
    pub read_only: bool,
}

impl JobRunner {
    /// 执行一项，返回**结构化结果**：finding 里的 `result` 必须是对象，
    /// 组件要读 `result.status` / `result.open` 这类字段（返回字符串会让它
    /// 只能再做一次解析）。
    fn run(&self, kind: &str, item: &Value) -> Result<Value, String> {
        match kind {
            "http_batch" => {
                let req = HttpRequest {
                    method: item
                        .get("method")
                        .and_then(|x| x.as_str())
                        .unwrap_or("GET")
                        .to_ascii_uppercase(),
                    url: item
                        .get("url")
                        .and_then(|x| x.as_str())
                        .ok_or_else(|| "请求缺少 url".to_string())?
                        .to_string(),
                    headers: item
                        .get("headers")
                        .and_then(|x| x.as_object())
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect()
                        })
                        .unwrap_or_default(),
                    body: item.get("body").and_then(|x| x.as_str()).map(str::to_string),
                    timeout_ms: item
                        .get("timeout_ms")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(10_000),
                };
                let checked = self.http.check(&req).map_err(|e| format!("{e:?}"))?;
                let (status, headers, body, truncated) = crate::host_call::send_http(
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
                }))
            }
            "tcp_batch" => {
                let spec = TcpSpec::from_json(item)?;
                tcp_probe(&self.net, &spec)
            }
            other => Err(format!("不支持的任务类型：{other}")),
        }
    }
}

pub struct JobStore {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    dir: PathBuf,
    seq: AtomicU64,
}

impl JobStore {
    pub fn new(data_root: &std::path::Path) -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            dir: data_root.join("jobs"),
            seq: AtomicU64::new(0),
        }
    }

    /// 起一个任务。返回 `{job_id, kind, total}`。
    pub fn start(&self, runner: JobRunner, v: &Value) -> Result<String, String> {
        let kind = v
            .get("kind")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "缺少 kind（http_batch / tcp_batch）".to_string())?
            .to_string();
        let (items, key) = match kind.as_str() {
            "http_batch" => (v.get("requests"), "requests"),
            "tcp_batch" => (v.get("targets"), "targets"),
            other => {
                return Err(format!(
                    "不支持的任务类型 `{other}`（只支持 http_batch / tcp_batch）"
                ))
            }
        };
        let items = items
            .and_then(|x| x.as_array())
            .cloned()
            .ok_or_else(|| format!("缺少数组参数 `{key}`"))?;
        if items.is_empty() {
            return Err("任务没有待办项".into());
        }
        // 一次性校验所有项：白名单外的目标不该等跑到一半才报错。
        for item in &items {
            match kind.as_str() {
                "http_batch" => {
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
                        headers: Vec::new(),
                        body: None,
                        timeout_ms: 1_000,
                    };
                    runner
                        .http
                        .check(&req)
                        .map_err(|e| format!("第 {} 项越权：{e:?}", items.len()))?;
                }
                _ => {
                    let spec = TcpSpec::from_json(item)?;
                    runner.net.check(&spec.host, spec.port)?;
                }
            }
        }

        let concurrency = v
            .get("concurrency")
            .and_then(|x| x.as_u64())
            .unwrap_or(4)
            .clamp(1, 32) as usize;
        let rate_per_sec = v
            .get("rate_per_sec")
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
            .min(1_000) as usize;
        let retries = v.get("retries").and_then(|x| x.as_u64()).unwrap_or(0).min(5) as usize;
        let retry_delay_ms = v
            .get("retry_delay_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(250)
            .min(10_000);

        let id = v
            .get("resume_id")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("j{}", self.seq.fetch_add(1, Ordering::Relaxed) + 1));
        let total = items.len();
        let job = Arc::new(Job::new(id.clone(), kind.clone(), total, v.clone()));
        {
            let mut jobs = self.jobs.lock().map_err(|_| "任务表锁坏了".to_string())?;
            self.sweep_locked(&mut jobs);
            jobs.insert(id.clone(), job.clone());
        }
        let path = self.dir.join(format!("{id}.json"));
        write_checkpoint(&path, &job.checkpoint());

        let queue = Arc::new(Mutex::new(items.into_iter().enumerate().collect::<VecDeque<_>>()));
        let gate = Arc::new(RateGate::new(rate_per_sec));
        let mut workers = Vec::new();
        for _ in 0..concurrency {
            let job = job.clone();
            let queue = queue.clone();
            let gate = gate.clone();
            let runner = runner.clone();
            let kind = kind.clone();
            let path = path.clone();
            workers.push(std::thread::spawn(move || loop {
                if job.cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Some((index, item)) = queue.lock().ok().and_then(|mut q| q.pop_front()) else {
                    break;
                };
                gate.wait();
                let mut attempt = 0usize;
                let result = loop {
                    let r = runner.run(&kind, &item);
                    if r.is_ok() || attempt >= retries {
                        break r;
                    }
                    attempt += 1;
                    if retry_delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(retry_delay_ms));
                    }
                };
                let finding = match result {
                    Ok(v) => json!({ "index": index, "ok": true, "result": v }),
                    Err(e) => json!({ "index": index, "ok": false, "error": e }),
                };
                job.add(finding);
                write_checkpoint(&path, &job.checkpoint());
            }));
        }
        // 收尾线程：等所有 worker 结束再定状态。用独立线程而不是 join，
        // 是为了让 `job_start` 立刻返回。
        std::thread::spawn(move || {
            for w in workers {
                let _ = w.join();
            }
            let status = if job.cancel.load(Ordering::Relaxed) {
                JobStatus::Cancelled
            } else {
                JobStatus::Done
            };
            job.finish(status, None);
            write_checkpoint(&path, &job.checkpoint());
        });
        Ok(json!({ "job_id": id, "kind": kind, "total": total }).to_string())
    }

    /// 轮询：`wait_ms` 内每 25ms 看一次，任务结束立刻返回。
    pub fn poll(&self, v: &Value) -> Result<String, String> {
        let id = v
            .get("job_id")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "缺少 job_id".to_string())?;
        let wait_ms = v.get("wait_ms").and_then(|x| x.as_u64()).unwrap_or(0).min(25_000);
        let job = {
            let mut jobs = self.jobs.lock().map_err(|_| "任务表锁坏了".to_string())?;
            self.sweep_locked(&mut jobs);
            jobs.get(id)
                .cloned()
                .ok_or_else(|| format!("任务不存在或已过期：{id}"))?
        };
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let snap = job.snapshot();
            let status = snap.get("status").and_then(|x| x.as_str()).unwrap_or("");
            if status != "running" || Instant::now() >= deadline {
                return Ok(snap.to_string());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn cancel(&self, v: &Value) -> Result<String, String> {
        let id = v
            .get("job_id")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "缺少 job_id".to_string())?;
        let jobs = self.jobs.lock().map_err(|_| "任务表锁坏了".to_string())?;
        let job = jobs
            .get(id)
            .ok_or_else(|| format!("任务不存在或已过期：{id}"))?;
        job.cancel.store(true, Ordering::Relaxed);
        Ok(json!({ "job_id": id, "status": "cancelling" }).to_string())
    }

    /// 断点续跑：读 checkpoint，把未完成的项重新起一个同名任务。
    pub fn resume(&self, runner: JobRunner, v: &Value) -> Result<String, String> {
        let id = v
            .get("job_id")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "缺少 job_id".to_string())?;
        let path = self.dir.join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("读 checkpoint 失败（{id}）：{e}"))?;
        let checkpoint: Value = serde_json::from_str(&text)
            .map_err(|e| format!("checkpoint 不是合法 JSON：{e}"))?;
        let status = checkpoint.get("status").and_then(|x| x.as_str()).unwrap_or("");
        if status == "done" || status == "cancelled" {
            return Ok(checkpoint.to_string());
        }
        let done: HashSet<usize> = checkpoint
            .get("done_indexes")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(Value::as_u64).map(|i| i as usize).collect())
            .unwrap_or_default();
        let mut spec = checkpoint
            .get("spec")
            .cloned()
            .ok_or_else(|| "checkpoint 里没有 spec".to_string())?;
        let kind = spec
            .get("kind")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "checkpoint 里没有 kind".to_string())?
            .to_string();
        let key = match kind.as_str() {
            "http_batch" => "requests",
            "tcp_batch" => "targets",
            other => return Err(format!("checkpoint 的 kind 不认识：{other}")),
        };
        let remaining: Vec<Value> = spec
            .get(key)
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .enumerate()
                    .filter(|(i, _)| !done.contains(i))
                    .map(|(_, v)| v.clone())
                    .collect()
            })
            .unwrap_or_default();
        if remaining.is_empty() {
            return Ok(checkpoint.to_string());
        }
        spec[key] = json!(remaining);
        spec["resume_id"] = json!(id);
        self.start(runner, &spec)
    }

    fn sweep_locked(&self, jobs: &mut HashMap<String, Arc<Job>>) {
        jobs.retain(|_, j| {
            let Ok(s) = j.state.lock() else { return false };
            s.status == JobStatus::Running || s.touched.elapsed() <= JOB_TTL
        });
    }
}

fn write_checkpoint(path: &std::path::Path, value: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // 写失败不致命：checkpoint 只影响"重启能不能续跑"，不影响当前任务。
    let _ = std::fs::write(path, value.to_string());
}

/// 令牌桶式限速：`rate_per_sec = 0` 表示不限。
struct RateGate {
    interval: Duration,
    next: Mutex<Instant>,
}

impl RateGate {
    fn new(rate_per_sec: usize) -> Self {
        let interval = if rate_per_sec == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis((1000 / rate_per_sec.max(1)) as u64)
        };
        Self {
            interval,
            next: Mutex::new(Instant::now()),
        }
    }

    fn wait(&self) {
        if self.interval.is_zero() {
            return;
        }
        let at = {
            let Ok(mut next) = self.next.lock() else { return };
            let now = Instant::now();
            if *next < now {
                *next = now;
            }
            let at = *next;
            *next += self.interval;
            at
        };
        let now = Instant::now();
        if at > now {
            std::thread::sleep(at - now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (JobStore, tempdir::TempDir) {
        let dir = tempdir::TempDir::new("wpa-jobs").unwrap();
        (JobStore::new(dir.path()), dir)
    }

    /// 只为测试造一个临时目录：仓库里不引 tempfile 依赖。
    mod tempdir {
        use std::path::{Path, PathBuf};

        pub struct TempDir(PathBuf);

        impl TempDir {
            pub fn new(prefix: &str) -> std::io::Result<Self> {
                static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let p = std::env::temp_dir().join(format!(
                    "{prefix}-{}-{n}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&p);
                std::fs::create_dir_all(&p)?;
                Ok(Self(p))
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let (s, _d) = store();
        let runner = JobRunner {
            http: HttpPolicy::default(),
            net: NetPolicy::default(),
            read_only: false,
        };
        let err = s
            .start(runner, &json!({ "kind": "nope", "requests": [] }))
            .unwrap_err();
        assert!(err.contains("不支持"), "{err}");
    }

    #[test]
    fn empty_work_is_rejected() {
        let (s, _d) = store();
        let runner = JobRunner {
            http: HttpPolicy::default(),
            net: NetPolicy::default(),
            read_only: false,
        };
        let err = s
            .start(runner, &json!({ "kind": "http_batch", "requests": [] }))
            .unwrap_err();
        assert!(err.contains("没有待办"), "{err}");
    }

    #[test]
    fn out_of_scope_target_is_rejected_before_start() {
        let (s, _d) = store();
        let runner = JobRunner {
            http: HttpPolicy::default(),
            net: NetPolicy::default(),
            read_only: false,
        };
        // http 白名单为空 → 第一项就过不了，任务不该起来。
        let err = s
            .start(
                runner,
                &json!({ "kind": "http_batch", "requests": [{ "url": "https://example.com" }] }),
            )
            .unwrap_err();
        assert!(err.contains("越权"), "{err}");
    }

    #[test]
    fn tcp_job_runs_and_polls_to_done() {
        // 起一个本地监听器当目标，验证任务真的跑完并留下 finding。
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..1 {
                let _ = listener.accept();
            }
        });
        let net = NetPolicy {
            hosts: vec![crate::wasm_services::HostRule::new("127.0.0.1")],
            ports: vec![(port, port)],
            allow_private: true,
            ..Default::default()
        };
        let (s, _d) = store();
        let started = s
            .start(
                JobRunner {
                    http: HttpPolicy::default(),
                    net,
                    read_only: false,
                },
                &json!({
                    "kind": "tcp_batch",
                    "targets": [{ "host": "127.0.0.1", "port": port, "read_ms": 100 }],
                    "concurrency": 1,
                }),
            )
            .unwrap();
        let started: Value = serde_json::from_str(&started).unwrap();
        let id = started["job_id"].as_str().unwrap().to_string();
        let polled: Value =
            serde_json::from_str(&s.poll(&json!({ "job_id": id, "wait_ms": 3000 })).unwrap())
                .unwrap();
        assert_eq!(polled["status"], "done", "{polled}");
        assert_eq!(polled["done"], 1);
        let findings = polled["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["ok"], true);
        assert_eq!(findings[0]["result"]["open"], true);
    }

    #[test]
    fn rate_gate_zero_does_not_block() {
        let g = RateGate::new(0);
        let t = Instant::now();
        for _ in 0..10 {
            g.wait();
        }
        assert!(t.elapsed() < Duration::from_millis(200));
    }
}
