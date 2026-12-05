use std::path::Path;
use std::sync::Arc;
use wasm_host::wt::{HostCall, Limits, WtComponent};

struct Echo;
impl HostCall for Echo {
    fn call(&self, _c: &str, m: &str, p: &str) -> Result<String, String> {
        let _ = p;
        match m {
            "kv_get" => Ok(r#"{"value":null}"#.into()),
            _ => Ok("{}".into()),
        }
    }
}

fn main() {
    let p = std::env::args().nth(1).expect("用法: probe <wasm>");
    let p = Path::new(&p);
    match WtComponent::load(p, Arc::new(Echo), Limits::default()) {
        Ok(c) => {
            println!("id={} abi={} full={} sandbox={}", c.manifest.id, c.manifest.abi, c.full, c.manifest.sandbox);
            println!("capabilities={:?}", c.manifest.capabilities);
            println!("tools={:?}", c.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>());
            println!("views={:?}", c.views().iter().map(|v| (&v.id, v.blocks.len())).collect::<Vec<_>>());
            println!("prompts={}", c.prompt_sections().len());
            let r = c.call("todo.list", "{}");
            println!("call todo.list -> {:?}", r.map(|r| (r.ok, r.summary)));
        }
        Err(e) => println!("ERR: {e}"),
    }
}
