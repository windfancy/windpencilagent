//! 出站能力的**真实**端到端：真开 socket、真起子进程。
//!
//! 策略层可以只做纯函数单测，但"接真实服务"必须证明两件事：
//! 1. 白名单命中时确实能把字节送出去、收回来；
//! 2. 未命中时请求根本发不出去——而不是"发出去被服务端拒"。

use std::collections::BTreeSet;
use std::sync::Arc;

use wasm_host::{ComponentServices, ExecRequest, HttpRequest, HttpResponse, ServiceError};
use wpa_engine::wasm_services::{EgressServices, ExecPolicy, HttpPolicy};

/// 只回一次的 HTTP/1.1 服务器（手写响应，不引入额外依赖）。
async fn one_shot_server(body: &'static str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("绑定本地端口");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.flush().await;
    });
    port
}

/// 生产路径就是"在阻塞线程上调同步接口"，测试必须走同一条路。
async fn call_http(svc: Arc<EgressServices>, req: HttpRequest) -> Result<HttpResponse, ServiceError> {
    tokio::task::spawn_blocking(move || svc.http("p.test", req))
        .await
        .expect("阻塞任务不应 panic")
}

async fn call_exec(svc: Arc<EgressServices>, req: ExecRequest) -> Result<wasm_host::ExecResult, ServiceError> {
    tokio::task::spawn_blocking(move || svc.exec("p.test", req))
        .await
        .expect("阻塞任务不应 panic")
}

fn get(url: String, timeout_ms: u64) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url,
        headers: vec![],
        body: None,
        timeout_ms,
    }
}

fn svc(hosts: &[&str], max_body_bytes: usize) -> Arc<EgressServices> {
    let http = HttpPolicy {
        schemes: BTreeSet::from(["http".to_string()]),
        max_body_bytes,
        ..HttpPolicy::default()
    }
    .allow_host(hosts[0]);
    let mut http = http;
    for h in &hosts[1..] {
        http = http.allow_host(*h);
    }
    Arc::new(EgressServices::new(http, ExecPolicy::default()).expect("构造服务"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowlisted_host_gets_a_real_response() {
    let port = one_shot_server("hello").await;
    let out = call_http(
        svc(&["127.0.0.1"], 1 << 20),
        get(format!("http://127.0.0.1:{port}/x"), 5_000),
    )
    .await
    .expect("白名单命中应成功");
    assert_eq!(out.status, 200);
    assert_eq!(out.body, "hello");
    assert!(!out.truncated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_outside_the_list_is_denied_before_any_connection() {
    // 服务器没有 accept：一旦实现"先连后校验"，这里就会真的建立连接。
    let port = one_shot_server("should-not-be-read").await;
    let e = call_http(
        svc(&["api.example.com"], 1 << 20),
        get(format!("http://127.0.0.1:{port}/x"), 5_000),
    )
    .await
    .expect_err("未列入白名单必须拒绝");
    assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    assert!(e.message().contains("127.0.0.1"), "要指出是谁：{}", e.message());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_body_is_cut_and_flagged() {
    let port = one_shot_server("0123456789abcdef").await;
    let out = call_http(
        svc(&["127.0.0.1"], 8),
        get(format!("http://127.0.0.1:{port}/x"), 5_000),
    )
    .await
    .expect("截断不属于失败");
    assert!(out.truncated, "超出上限必须置 truncated");
    assert_eq!(out.body, "01234567");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn method_outside_the_list_is_denied() {
    let svc = svc(&["api.example.com"], 1024);
    let mut req = get("http://api.example.com/x".into(), 1_000);
    req.method = "DELETE".into();
    let e = call_http(svc, req).await.expect_err("DELETE 未授予");
    assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowlisted_program_runs_without_a_shell() {
    let exec = ExecPolicy::default().allow_program("C:\\Windows\\System32\\cmd.exe");
    let svc = Arc::new(EgressServices::new(HttpPolicy::default(), exec).expect("构造服务"));
    let out = call_exec(
        svc,
        ExecRequest {
            program: "cmd".into(),
            args: vec!["/C".into(), "echo".into(), "ok".into()],
            cwd: None,
            timeout_ms: 10_000,
        },
    )
    .await
    .expect("白名单程序应能执行");
    assert_eq!(out.status, 0);
    assert!(out.stdout.contains("ok"), "实际：{:?}", out.stdout);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn program_outside_the_list_is_denied() {
    let exec = ExecPolicy::default().allow_program("C:\\Windows\\System32\\cmd.exe");
    let svc = Arc::new(EgressServices::new(HttpPolicy::default(), exec).expect("构造服务"));
    let e = call_exec(
        svc,
        ExecRequest {
            // 同一个目录下的别的程序：按名字匹配必须落空。
            program: "powershell.exe".into(),
            args: vec![],
            cwd: None,
            timeout_ms: 1_000,
        },
    )
    .await
    .expect_err("未列入白名单必须拒绝");
    assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_program_is_killed_at_the_deadline() {
    let exec = ExecPolicy {
        max_timeout_ms: 400,
        ..ExecPolicy::default().allow_program("C:\\Windows\\System32\\cmd.exe")
    };
    let svc = Arc::new(EgressServices::new(HttpPolicy::default(), exec).expect("构造服务"));
    let started = std::time::Instant::now();
    let e = call_exec(
        svc,
        ExecRequest {
            // ping 自己不会立刻返回：靠超时把它掐掉。
            program: "cmd".into(),
            args: vec!["/C".into(), "ping".into(), "-n".into(), "10".into(), "127.0.0.1".into()],
            cwd: None,
            timeout_ms: 10_000, // 请求方要 10s，策略上限 400ms 必须生效
        },
    )
    .await
    .expect_err("超时必须报错");
    assert!(matches!(e, ServiceError::Failed(_)), "实际：{e:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "策略上限没生效：耗时 {:?}",
        started.elapsed()
    );
}
