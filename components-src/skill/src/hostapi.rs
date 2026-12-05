//! 宿主能力出口：wt 契约只给一张 `host.call(method, payload)`，这里把它包成
//! 本组件真正需要的几个类型化函数。
//!
//! ## 为什么手写 JSON 而不是引 serde
//!
//! 组件是 `no_std` + `alloc`，只为几个"取一个字段"的场景拖进 serde 会把
//! 组件体积翻几倍。这里的解析器只认本文件用到的形状（对象 + 字符串 + 数组），
//! 不做通用 JSON——不认识的输入一律当"没有"，绝不 panic。
//!
//! ## 协议
//!
//! 形状见 `docs/wt-host-call.md`；方法名与字段对齐 `windtoolkit-wt` 的 SDK。

#![allow(dead_code)] // 四个组件共用这一份，各自只用其中几个

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::windtoolkit::wt::host;
use crate::windtoolkit::wt::types::HostError;

fn err(e: HostError) -> String {
    match e {
        HostError::Denied(m) => m,
        HostError::Invalid(m) => m,
        HostError::Network(m) => m,
        HostError::Timeout => "宿主超时".to_string(),
        HostError::Runtime(m) => m,
    }
}

fn call(method: &str, payload: &str) -> Result<String, String> {
    host::call(method, payload).map_err(err)
}

/// JSON 字符串转义（只处理必须转义的字符）。
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// 解析一个 JSON 字符串字面量（`s` 以 `"` 开头）。
fn parse_str(s: &str) -> Option<String> {
    let mut it = s.char_indices();
    if it.next()?.1 != '"' {
        return None;
    }
    let mut out = String::new();
    let mut esc = false;
    for (_, c) in it {
        if esc {
            match c {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                // \uXXXX：组件不产出非 BMP 文本，这里退化成占位符而不是猜编码。
                'u' => out.push('?'),
                other => out.push(other),
            }
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// 取 `"key":` 之后的值（原样切片，调用方决定怎么解释）。
fn value_of<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{}\":", key);
    let i = json.find(&pat)? + pat.len();
    Some(json[i..].trim_start())
}

// ---------------------------------------------------------------------------
// kv
// ---------------------------------------------------------------------------

pub fn kv_get(key: &str) -> Option<String> {
    let out = call("kv_get", &format!("{{\"key\":\"{}\"}}", esc(key))).ok()?;
    let v = value_of(&out, "value")?;
    if v.starts_with("null") {
        return None;
    }
    parse_str(v)
}

pub fn kv_set(key: &str, value: &str) -> Result<(), String> {
    let payload = format!(
        "{{\"key\":\"{}\",\"value\":\"{}\"}}",
        esc(key),
        esc(value)
    );
    call("kv_put", &payload).map(|_| ())
}

// ---------------------------------------------------------------------------
// 文件
// ---------------------------------------------------------------------------

pub fn fs_read(path: &str) -> Option<String> {
    let out = call("fs_read", &format!("{{\"path\":\"{}\"}}", esc(path))).ok()?;
    let v = value_of(&out, "content")?;
    parse_str(v)
}

pub fn fs_write(path: &str, text: &str) -> Result<(), String> {
    let payload = format!(
        "{{\"path\":\"{}\",\"text\":\"{}\"}}",
        esc(path),
        esc(text)
    );
    call("fs_write", &payload).map(|_| ())
}

/// 列目录下的文件名（不递归）。
pub fn fs_list(root: &str) -> Vec<String> {
    let Ok(out) = call(
        "fs_list",
        &format!("{{\"root\":\"{}\",\"limit\":500}}", esc(root)),
    ) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut rest = out.as_str();
    // 响应里只有 entries 的每一项带 `"path"`，扫出来即可。
    while let Some(i) = rest.find("\"path\":") {
        let after = &rest[i + 7..];
        let Some(v) = after.trim_start().strip_prefix('"') else {
            rest = after;
            continue;
        };
        let Some(name) = parse_str(&format!("\"{v}")) else {
            rest = after;
            continue;
        };
        // 只留文件名：调用方按名字判断，不关心宿主的绝对路径。
        let short = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_string();
        if !short.is_empty() {
            names.push(short);
        }
        rest = after;
    }
    names
}
