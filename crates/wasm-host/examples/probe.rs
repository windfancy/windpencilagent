use std::sync::Arc;
use wasm_host::wt::{HostCall, Limits, WtComponent};

struct Deny;
impl HostCall for Deny {
    fn call(&self, _c: &str, m: &str, _p: &str) -> Result<String, String> {
        Err(format!("deny {m}"))
    }
}

fn main() {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wt.crypto.wasm");
    match WtComponent::load(&p, Arc::new(Deny), Limits::default()) {
        Ok(c) => {
            println!("ok: {} tools={} logs={:?}", c.manifest.id, c.tools.len(), c.logs);
        }
        Err(e) => println!("ERR: {e}"),
    }
}
