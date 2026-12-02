//! 一轮完整的 `Agent::turn`：**提示词注入 → 模型选工具 → 组件真执行 → 结果回灌**。
//!
//! 为什么要在测试进程里起 mock，而不是连外部服务：
//! 外部脚本（尤其 Python）在 CI 上是又一个"环境依赖"，且端口冲突/进程残留会让
//! 测试变成"有时绿有时红"。这里用 `TcpListener::bind(127.0.0.1:0)` 拿内核分配的
//! 随机端口，随测试进程一起结束，不留垃圾。
//!
//! mock 只做三件"模型"该做的事：读请求、按脚本回 SSE、把收到的请求记下来给断言用。
//! 它**不**替 Agent 做任何判断——工具真的执行了，才有工具结果可回灌。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wpa_engine::config::AppConfig;
use wpa_engine::{minimal_agent, MinimalOpts};

// ---------------------------------------------------------------------------
// mock LLM：OpenAI 兼容 SSE，脚本化两轮
// ---------------------------------------------------------------------------

struct MockLlm {
    base_url: String,
    /// 收到过的请求体，按到达顺序。断言在主线程做——mock 线程里 panic 传不出来。
    seen: Arc<Mutex<Vec<Value>>>,
}

impl MockLlm {
    fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

fn sse(delta: Value, finish: Option<&str>) -> String {
    let chunk = json!({
        "id": "mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
    });
    format!("data: {chunk}\n\n")
}

/// 单条 SSE 的 content 不能带裸换行（会把一个 data 行劈成两行）。
fn flatten(s: &str, limit: usize) -> String {
    s.chars()
        .take(limit)
        .collect::<String>()
        .replace(['\r', '\n'], " | ")
}

fn serve(mut stream: TcpStream, seen: &Mutex<Vec<Value>>) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    // 只取 content-length：reqwest 发 JSON body 一定带它。
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let t = line.trim_end();
        if t.is_empty() {
            break;
        }
        if let Some(v) = t.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; len];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    seen.lock().unwrap().push(req.clone());

    let msgs = req["messages"].as_array().cloned().unwrap_or_default();
    // 判断"第几轮"的唯一可靠信号：history 里有没有 tool 消息回灌过来。
    let tool_reply = msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or("").to_string());

    let mut out = String::new();
    match tool_reply {
        None => {
            // 第一轮：调组件工具。名字必须是**净化后**的（`kb.search` → `kb_search`），
            // 否则 OpenAI 兼容层还原不回注册表名，工具会"不存在"。
            out += &sse(
                json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "kb_search", "arguments": "{\"query\":\"smb\"}" },
                    }],
                }),
                None,
            );
            out += &sse(json!({}), Some("tool_calls"));
        }
        Some(got) => {
            // 第二轮：把工具真实返回的内容原样带回，断言才能证明"执行过"。
            out += &sse(json!({ "role": "assistant", "content": "TOOL_SNAPSHOT<" }), None);
            out += &sse(json!({ "content": flatten(&got, 400) }), None);
            out += &sse(json!({ "content": ">END" }), None);
            out += &sse(json!({}), Some("stop"));
        }
    }
    out += "data: [DONE]\n\n";

    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        out.len(),
        out
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn start_mock() -> MockLlm {
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地端口");
    let port = listener.local_addr().expect("取端口").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(c) => serve(c, &sink),
                Err(_) => break,
            }
        }
    });
    MockLlm {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        seen,
    }
}

// ---------------------------------------------------------------------------
// 装配
// ---------------------------------------------------------------------------

fn repo_components() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../components")
        .canonicalize()
        .expect("仓库 components/ 目录应存在")
}

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("ask-e2e-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir.canonicalize().expect("规范化临时目录")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn app_with_components(tag: &str, base_url: &str) -> (AppConfig, PathBuf) {
    let root = scratch(tag);
    let comps = root.join("components");
    std::fs::create_dir_all(&comps).unwrap();
    for name in ["core.knowledge.wasm", "core.skill.wasm"] {
        let from = repo_components().join(name);
        std::fs::copy(&from, comps.join(name)).unwrap_or_else(|e| {
            panic!("拷贝 {} 失败：{e}（先跑 windpencilagent-tui pack）", from.display())
        });
    }

    let data = root.join("data");
    write(
        &data.join("knowledge/demo/knowledge.md"),
        "# 攻击面速查\n\n## SMB 空会话枚举\n空会话可列出共享与用户。\n",
    );
    write(
        &data.join("skills/pdf/SKILL.md"),
        "---\nname: pdf\ntrigger: 需要读写 PDF 时\n---\n用 pdftotext 抽文本。\n",
    );

    let mut cfg = AppConfig::default();
    cfg.components.enabled = true;
    cfg.components.dir = Some(comps.display().to_string());
    cfg.run.data_dir = Some(data.display().to_string());
    cfg.components.fs_roots = vec![
        data.join("knowledge").display().to_string(),
        data.join("skills").display().to_string(),
    ];
    cfg.llm.base_url = base_url.to_string();
    cfg.llm.model = "mock".into();
    cfg.llm.api_key = Some("test".into());
    (cfg, root)
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[tokio::test]
async fn turn_calls_component_tool_and_feeds_result_back() {
    let mock = start_mock();
    let (cfg, root) = app_with_components("full", &mock.base_url);

    let opts = MinimalOpts {
        workspace_root: Some(root.clone()),
        ..Default::default()
    };
    let (mut agent, warnings) = minimal_agent(&cfg, opts).expect("装配 agent");
    // 组件装载告警不该出现（这里只关心"装成功"）。
    assert!(
        warnings.iter().any(|w| w.contains("已装载 2 个组件")),
        "两个组件都要装起来：{warnings:?}"
    );

    let out = agent.turn("查一下 smb 空会话").await.expect("一轮对话");
    assert_eq!(out.tool_calls, 1, "应恰好调一次工具");

    // 核心断言：工具真的执行了 —— 模型看到的正文里带着磁盘上那份 md 的内容。
    assert!(
        out.text.contains("SMB 空会话枚举"),
        "工具结果没回灌到模型：{}",
        out.text
    );
    assert!(
        out.text.contains("TOOL_SNAPSHOT<") && out.text.contains(">END"),
        "第二轮响应没走完：{}",
        out.text
    );

    // 请求侧证据：工具面与提示词段都到位了。
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "应恰好两轮请求（含工具回灌）");

    let first = &reqs[0];
    let tools: Vec<String> = first["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(tools.contains(&"kb_search".to_string()), "工具面：{tools:?}");
    assert!(tools.contains(&"skill_load".to_string()), "工具面：{tools:?}");
    // 注册表里是 `kb.search`，发出去必须是净化名，否则服务端拒收。
    assert!(
        !tools.iter().any(|n| n.contains('.')),
        "发出去的名字不该带点：{tools:?}"
    );

    let system: String = first["messages"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|m| m["role"] == "system")
                .filter_map(|m| m["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    assert!(system.contains("可用技能"), "system 缺技能段");
    assert!(system.contains("知识库"), "system 缺知识库段");
    assert!(system.contains("pdf"), "技能段应列出 pdf");

    // 第二轮：assistant 的 tool_calls 要按 OpenAI 嵌套格式回填，否则服务端解析失败。
    let second = &reqs[1];
    let assistant_tc = second["messages"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        })
        .expect("第二轮应回填 assistant.tool_calls");
    assert_eq!(assistant_tc["tool_calls"][0]["type"], "function");
    assert!(assistant_tc["tool_calls"][0]["function"]["name"].is_string());
}

#[tokio::test]
async fn turn_without_components_still_completes() {
    // 组件关掉时必须给出合法的一轮对话：不能因为"没有组件"就报错。
    // 这条用例同时兜住"提示词段注入把空数组当异常"这类回归。
    let mock = start_mock();
    let root = scratch("plain");
    let mut cfg = AppConfig::default();
    cfg.components.enabled = false;
    cfg.llm.base_url = mock.base_url.clone();
    cfg.llm.model = "mock".into();
    cfg.llm.api_key = Some("test".into());

    let opts = MinimalOpts {
        workspace_root: Some(root),
        ..Default::default()
    };
    let (mut agent, _w) = minimal_agent(&cfg, opts).expect("装配 agent");
    let out = agent.turn("随便聊聊").await.expect("一轮对话");
    // mock 第一轮就要求调 kb_search，但组件没装 —— 工具调用会失败，
    // 关键是不能 panic，且最终能给出可读文本。
    assert!(!out.text.is_empty(), "应有可见回复");
}
