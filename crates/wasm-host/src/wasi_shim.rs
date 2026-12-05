//! 最小 WASI 宿主实现：只覆盖组件 std 真正会调用的时钟、轮询与随机种子。
//!
//! `cli` 与 `io/streams` 是资源桩：**装载可用，真正调用返回错误**。
//! 这些接口在组件里不会被正常路径调用（日志走 `host.log`，输出走工具结果）。
//!
//! 安全前提：本模块**不提供** `wasi:filesystem` 与 `wasi:sockets`——
//! 组件要读写文件或联网，只能走 `host.call`，由宿主逐次做路径规范化、
//! 域名白名单与审批。`environment` 返回空表，组件读不到宿主环境变量
//! （API key 无从泄漏），这条有测试守着。


/// WASI 桩需要从宿主状态里拿到的两样东西。
///
/// 抽成 trait 而不是直接实现给某个具体状态：这份 shim 是**契约级**的
/// （谁实现了 wt 的 world，谁就需要它），不该和"哪个结构体持有组件状态"绑死。
/// 现有实现有两处：`host::ComponentState`（正式路径）与 `wt::WtState`
/// （新契约路径，见 `wt.rs`）。
pub trait WasiCtx {
    fn table(&mut self) -> &mut wasmtime::component::ResourceTable;
    /// 单调时钟零点：组件里的 `now()` 相对它算。
    fn monotonic_start(&self) -> std::time::Instant;
}

pub(crate) fn table_err(e: wasmtime::component::ResourceTableError) -> wasmtime::Error {
    wasmtime::Error::msg(e.to_string())
}

// ---------------------------------------------------------------------------
// 资源桩
// ---------------------------------------------------------------------------

use std::time::Duration;

/// 轮询句柄：只记一个到期时刻。
pub struct Pollable {
    pub deadline: std::time::Instant,
}

impl Pollable {
    pub fn ready(&self) -> bool {
        std::time::Instant::now() >= self.deadline
    }

    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(std::time::Instant::now())
    }
}

pub struct WasiError;
pub struct InputStream;
pub struct OutputStream;
pub struct TerminalInput;
pub struct TerminalOutput;

pub(crate) fn no_stream() -> wasmtime::Error {
    wasmtime::Error::msg("组件使用了未启用的 wasi:io/streams")
}

// ---------------------------------------------------------------------------
// clocks
// ---------------------------------------------------------------------------

// 同一套桩要装到两个状态上（正式路径与 wt 新路径）。写成宏而不是泛型 impl：
// 泛型 impl 会和 bindgen 为 `&mut T` 生成的实现冲突（E0119），这类冲突在
// 编译期无法用 where 子句消解。
#[macro_export]
macro_rules! impl_wasi_hosts {
    ($ty:ty) => {
        use $crate::abi::wasi::wasi::{cli, clocks, io, random};
        use $crate::wasi_shim::{
            table_err, InputStream, OutputStream, Pollable, TerminalInput, TerminalOutput,
            WasiError,
        };

        impl clocks::monotonic_clock::Host for $ty {
            fn now(&mut self) -> Result<u64, wasmtime::Error> {
                Ok(self.monotonic_start().elapsed().as_nanos() as u64)
            }

            fn resolution(&mut self) -> Result<u64, wasmtime::Error> {
                Ok(1)
            }

            fn subscribe_instant(&mut self, when: u64) -> Result<wasmtime::component::Resource<Pollable>, wasmtime::Error> {
                let deadline = self.monotonic_start() + std::time::Duration::from_nanos(when);
                self.table()
                    .push(Pollable { deadline })
                    .map_err(table_err)
            }

            fn subscribe_duration(&mut self, when: u64) -> Result<wasmtime::component::Resource<Pollable>, wasmtime::Error> {
                let deadline = std::time::Instant::now() + std::time::Duration::from_nanos(when);
                self.table()
                    .push(Pollable { deadline })
                    .map_err(table_err)
            }
        }

        impl clocks::wall_clock::Host for $ty {
            fn now(&mut self) -> Result<clocks::wall_clock::Datetime, wasmtime::Error> {
                let d = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                Ok(clocks::wall_clock::Datetime {
                    seconds: d.as_secs(),
                    nanoseconds: d.subsec_nanos(),
                })
            }

            fn resolution(&mut self) -> Result<clocks::wall_clock::Datetime, wasmtime::Error> {
                Ok(clocks::wall_clock::Datetime {
                    seconds: 0,
                    nanoseconds: 1,
                })
            }
        }

        // ---------------------------------------------------------------------------
        // io/poll
        // ---------------------------------------------------------------------------

        impl io::poll::HostPollable for $ty {
            fn ready(&mut self, self_: wasmtime::component::Resource<Pollable>) -> Result<bool, wasmtime::Error> {
                Ok(self.table().get(&self_).map_err(table_err)?.ready())
            }

            fn block(&mut self, self_: wasmtime::component::Resource<Pollable>) -> Result<(), wasmtime::Error> {
                let remaining = self.table().get(&self_).map_err(table_err)?.remaining();
                if !remaining.is_zero() {
                    std::thread::sleep(remaining);
                }
                Ok(())
            }

            fn drop(&mut self, rep: wasmtime::component::Resource<Pollable>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

        impl io::poll::Host for $ty {
            fn poll(&mut self, in_: Vec<wasmtime::component::Resource<Pollable>>) -> Result<Vec<u32>, wasmtime::Error> {
                // WIT 规定空列表 trap；这里保守返回空表，组件不该依赖它做正常路径。
                if in_.is_empty() {
                    return Ok(Vec::new());
                }
                loop {
                    let mut ready = Vec::new();
                    let mut wait = std::time::Duration::MAX;
                    for (i, r) in in_.iter().enumerate() {
                        let p = self.table().get(r).map_err(table_err)?;
                        if p.ready() {
                            ready.push(i as u32);
                        } else {
                            wait = wait.min(p.remaining());
                        }
                    }
                    if !ready.is_empty() {
                        return Ok(ready);
                    }
                    if wait != std::time::Duration::MAX && !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
            }
        }

        // ---------------------------------------------------------------------------
        // random（只用于 HashMap 的 DoS 防护，不要求密码学安全）
        // ---------------------------------------------------------------------------

        impl random::insecure_seed::Host for $ty {
            fn insecure_seed(&mut self) -> Result<(u64, u64), wasmtime::Error> {
                let d = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let a = d.as_nanos() as u64 ^ (std::process::id() as u64).rotate_left(32);
                let b = d.as_secs().rotate_left(17) ^ (d.subsec_nanos() as u64);
                Ok((a, b))
            }
        }

        // ---------------------------------------------------------------------------
        // cli：环境 / 退出 / stdio / terminal
        // ---------------------------------------------------------------------------

        impl cli::environment::Host for $ty {
            /// **必须为空**：组件读不到宿主环境变量，API key 无从泄漏。
            fn get_environment(&mut self) -> Result<Vec<(String, String)>, wasmtime::Error> {
                Ok(Vec::new())
            }

            fn get_arguments(&mut self) -> Result<Vec<String>, wasmtime::Error> {
                Ok(Vec::new())
            }

            fn initial_cwd(&mut self) -> Result<Option<String>, wasmtime::Error> {
                Ok(None)
            }
        }

        impl cli::exit::Host for $ty {
            fn exit(&mut self, _status: Result<(), ()>) -> Result<(), wasmtime::Error> {
                Err(wasmtime::Error::msg("组件调用了 wasi:cli/exit"))
            }

            fn exit_with_code(&mut self, code: u8) -> Result<(), wasmtime::Error> {
                Err(wasmtime::Error::msg(format!(
                    "组件调用了 wasi:cli/exit-with-code({code})"
                )))
            }
        }

        impl cli::stdin::Host for $ty {
            fn get_stdin(&mut self) -> Result<wasmtime::component::Resource<InputStream>, wasmtime::Error> {
                self.table().push(InputStream).map_err(table_err)
            }
        }

        impl cli::stdout::Host for $ty {
            fn get_stdout(&mut self) -> Result<wasmtime::component::Resource<OutputStream>, wasmtime::Error> {
                self.table().push(OutputStream).map_err(table_err)
            }
        }

        impl cli::stderr::Host for $ty {
            fn get_stderr(&mut self) -> Result<wasmtime::component::Resource<OutputStream>, wasmtime::Error> {
                self.table().push(OutputStream).map_err(table_err)
            }
        }

        impl cli::terminal_input::Host for $ty {}
        impl cli::terminal_input::HostTerminalInput for $ty {
            fn drop(&mut self, rep: wasmtime::component::Resource<TerminalInput>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

        impl cli::terminal_output::Host for $ty {}
        impl cli::terminal_output::HostTerminalOutput for $ty {
            fn drop(&mut self, rep: wasmtime::component::Resource<TerminalOutput>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

        impl cli::terminal_stdin::Host for $ty {
            fn get_terminal_stdin(&mut self) -> Result<Option<wasmtime::component::Resource<TerminalInput>>, wasmtime::Error> {
                Ok(None)
            }
        }

        impl cli::terminal_stdout::Host for $ty {
            fn get_terminal_stdout(&mut self) -> Result<Option<wasmtime::component::Resource<TerminalOutput>>, wasmtime::Error> {
                Ok(None)
            }
        }

        impl cli::terminal_stderr::Host for $ty {
            fn get_terminal_stderr(&mut self) -> Result<Option<wasmtime::component::Resource<TerminalOutput>>, wasmtime::Error> {
                Ok(None)
            }
        }

        // ---------------------------------------------------------------------------
        // io/error 与 io/streams：资源桩
        // ---------------------------------------------------------------------------

        impl io::error::Host for $ty {}
        impl io::error::HostError for $ty {
            fn to_debug_string(&mut self, _self_: wasmtime::component::Resource<WasiError>) -> Result<String, wasmtime::Error> {
                Ok("wasi error".to_string())
            }

            fn drop(&mut self, rep: wasmtime::component::Resource<WasiError>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

        impl io::streams::Host for $ty {}

        impl io::streams::HostInputStream for $ty {
            fn read(
                &mut self,
                _self_: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<Vec<u8>, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_read(
                &mut self,
                _self_: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<Vec<u8>, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn skip(
                &mut self,
                _self_: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<u64, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_skip(
                &mut self,
                _self_: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<u64, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn subscribe(
                &mut self,
                _self_: wasmtime::component::Resource<InputStream>,
            ) -> Result<wasmtime::component::Resource<Pollable>, wasmtime::Error> {
                self.table()
                    .push(Pollable {
                        deadline: std::time::Instant::now(),
                    })
                    .map_err(table_err)
            }

            fn drop(&mut self, rep: wasmtime::component::Resource<InputStream>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

        impl io::streams::HostOutputStream for $ty {
            fn check_write(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
            ) -> Result<Result<u64, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn write(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _contents: Vec<u8>,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_write_and_flush(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _contents: Vec<u8>,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn flush(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_flush(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn subscribe(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
            ) -> Result<wasmtime::component::Resource<Pollable>, wasmtime::Error> {
                self.table()
                    .push(Pollable {
                        deadline: std::time::Instant::now(),
                    })
                    .map_err(table_err)
            }

            fn write_zeroes(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _len: u64,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn splice(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _src: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<u64, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_splice(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _src: wasmtime::component::Resource<InputStream>,
                _len: u64,
            ) -> Result<Result<u64, io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn blocking_write_zeroes_and_flush(
                &mut self,
                _self_: wasmtime::component::Resource<OutputStream>,
                _len: u64,
            ) -> Result<Result<(), io::streams::StreamError>, wasmtime::Error> {
                Err($crate::wasi_shim::no_stream())
            }

            fn drop(&mut self, rep: wasmtime::component::Resource<OutputStream>) -> Result<(), wasmtime::Error> {
                self.table().delete(rep).map_err(table_err)?;
                Ok(())
            }
        }

    };
}

impl WasiCtx for crate::host::ComponentState {
    fn table(&mut self) -> &mut wasmtime::component::ResourceTable {
        &mut self.table
    }

    fn monotonic_start(&self) -> std::time::Instant {
        self.monotonic_start
    }
}
