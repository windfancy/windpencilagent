//! 最小可运行内核：**不建 wasm 引擎、不装任何组件**，只跑 ReAct 循环 + 4 个内置工具。
//!
//! 这是 R20"内核能独立跑"的证明：
//!
//! ```bash
//! cargo run -p wpa-core --example minimal
//! ```
//!
//! 预期输出两行：LLM 先要求 `read` 读一个文件，工具执行后把内容交回模型，
//! 模型给出答复。全程没有 `wasm-host`、没有配置文件、没有网络（provider 是假的）。
//!
//! 如果哪天这个 example 编不过，说明有人把组件、配置或 UI 语义又塞回内核了。

use std::sync::Arc;

use async_trait::async_trait;
use base_llm::{
    ChatMessage, Completion, CompletionUsage, LlmError, LlmProvider, ToolCall, ToolSchema,
};
use serde_json::json;
use wpa_core::{Agent, AllowAll};

/// 脚本化 provider：第一次要求读文件，第二次给出结论。
struct Script {
    step: std::sync::atomic::AtomicUsize,
    target: String,
}

#[async_trait]
impl LlmProvider for Script {
    fn provider_name(&self) -> &str {
        "minimal-example"
    }

    fn model(&self) -> &str {
        "scripted"
    }

    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        // 工具必须真的被交到模型面前，否则这个 example 证明不了什么。
        assert!(
            tools.iter().any(|t| t.name == "read"),
            "内置 read 工具必须出现在工具面里"
        );

        let n = self
            .step
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            return Ok(Completion {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": self.target }).to_string(),
                }],
                usage: CompletionUsage {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                },
                reasoning: None,
            });
        }

        // 第二次：工具结果已经作为 tool 消息回到 messages 里。
        let tool_msg = messages
            .iter()
            .find(|m| m.role == base_llm::ChatRole::Tool)
            .expect("第二轮必须能看到工具结果");
        Ok(Completion {
            content: Some(format!("读到的内容是：{}", tool_msg.content.trim())),
            tool_calls: Vec::new(),
            usage: CompletionUsage {
                prompt_tokens: 1,
                completion_tokens: 1,
            },
            reasoning: None,
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 造一个待读文件：内容带标记，方便看清"确实读到了"。
    let raw = std::env::temp_dir().join("wpa-minimal-example");
    std::fs::create_dir_all(&raw)?;
    std::fs::write(raw.join("hello.txt"), "hello from minimal kernel\n")?;

    // 必须与工作区根用**同一份**规范化路径：`with_root` 内部会 canonicalize，
    // 若这里留着未规范化的短路径，Windows 下会变成 `\\?\D:\...` 前缀不一致，
    // 文件工具会判成"越界"。
    let dir = std::fs::canonicalize(&raw)?;
    let file = dir.join("hello.txt");

    let provider = Arc::new(Script {
        step: std::sync::atomic::AtomicUsize::new(0),
        target: file.display().to_string(),
    });

    let mut agent = Agent::new(provider)
        .with_root(&dir)
        .with_builtin_tools()?
        // 示例里没有交互界面，直接放行；真实产品走 Approval 实现。
        .with_approval(Arc::new(AllowAll))
        // 显式不挂钩子：`None` 走 `Decision::default()`，等于"没人干涉"。
        ;

    let out = agent.turn("读一下 hello.txt").await?;

    println!("—— 内核独立运行结果 ——");
    println!("步数：{}　工具调用：{}", out.steps, out.tool_calls);
    println!("答复：{}", out.text);

    assert_eq!(out.tool_calls, 1, "应当有且只有一次工具调用");
    assert!(
        out.text.contains("hello from minimal kernel"),
        "答复里应包含文件内容"
    );
    println!("OK：内核不依赖 wasm 也能跑完一轮 ReAct。");
    Ok(())
}
