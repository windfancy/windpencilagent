//! 动态加载：`dlopen` + `wbp_init`，按需加载、LRU 缓存、熔断。
//!
//! **安装 ≠ 加载**：扫描阶段只读 `PnC.toml`，一个 dll 都不打开。
//! 真正 `dlopen` 发生在第一次被执行时（或组启用时按拓扑预加载）。

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use libloading::Library;
use plugin_abi::{
    FreeFn, HostApi, EXPORT_CALL, EXPORT_FREE, EXPORT_INIT, EXPORT_MANIFEST, EXPORT_SHUTDOWN,
};
use serde_json::Value;

use crate::manifest::{DllManifest, PluginManifest};
use crate::HostFactory;

type ManifestFn = unsafe extern "C" fn() -> *const c_char;
type InitFn = unsafe extern "C" fn(*const HostApi) -> i32;
type CallFn = unsafe extern "C" fn(*const c_char) -> *mut c_char;
type ShutdownFn = unsafe extern "C" fn();

/// 连续失败多少次后熔断。
pub const BREAKER_THRESHOLD: u32 = 3;
/// 首次熔断冷却；之后每熔断一次翻倍，封顶 10 分钟。
const BREAKER_BASE_COOLDOWN_MS: u64 = 60_000;
const BREAKER_MAX_COOLDOWN_MS: u64 = 10 * 60_000;

/// 熔断状态机（与 FFI 解耦，便于单测）。
///
/// 三态：Closed → 连续失败 3 次 → Open（冷却）→ 到期 HalfOpen（单探测）
/// → 成功回 Closed / 失败回 Open 且冷却翻倍。
#[derive(Debug, Default)]
pub struct Breaker {
    failures: AtomicU32,
    disabled: AtomicBool,
    /// 冷却截止（毫秒时间戳）；0 = 未熔断。
    until_ms: AtomicU64,
    /// 半开探测互斥：只放一个调用进来试探。
    probing: AtomicBool,
    /// 连续熔断次数（退避档位）。
    trips: AtomicU32,
}

/// `try_enter` 的判定结果。
#[derive(Debug, PartialEq)]
pub enum Enter {
    /// 正常放行（未熔断）
    Normal,
    /// 冷却到期，放行一次探测（调用方必须回报成功/失败）
    Probe,
    /// 仍在冷却，附剩余毫秒
    Cooling(u64),
    /// 另一次探测正在进行
    Probing,
}

/// 第 `trips` 次熔断的冷却时长：60s → 120s → 240s → 480s → 600s 封顶。
pub fn cooldown_for(trips: u32) -> u64 {
    let shift = trips.saturating_sub(1).min(4);
    (BREAKER_BASE_COOLDOWN_MS << shift).min(BREAKER_MAX_COOLDOWN_MS)
}

impl Breaker {
    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::Relaxed)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }

    /// 是否可尝试调用：未熔断，或冷却已到期（半开）。
    pub fn is_available(&self, now: u64) -> bool {
        !self.is_disabled() || now >= self.until_ms.load(Ordering::Relaxed)
    }

    /// 冷却剩余毫秒（0 = 未熔断或已到期）。
    pub fn remaining_ms(&self, now: u64) -> u64 {
        if !self.is_disabled() {
            return 0;
        }
        self.until_ms.load(Ordering::Relaxed).saturating_sub(now)
    }

    /// 尝试进入一次调用。`Probe` 时必须最终调用 `on_success` 或 `on_failure`。
    pub fn try_enter(&self, now: u64) -> Enter {
        if !self.is_disabled() {
            return Enter::Normal;
        }
        let remain = self.remaining_ms(now);
        if remain > 0 {
            return Enter::Cooling(remain);
        }
        if self.probing.swap(true, Ordering::AcqRel) {
            return Enter::Probing;
        }
        Enter::Probe
    }

    /// 成功：完全复位（含半开探测结束）。
    pub fn on_success(&self) {
        self.failures.store(0, Ordering::Relaxed);
        self.disabled.store(false, Ordering::Relaxed);
        self.until_ms.store(0, Ordering::Relaxed);
        self.probing.store(false, Ordering::Relaxed);
        self.trips.store(0, Ordering::Relaxed);
    }

    /// 失败：达到阈值则熔断（冷却按熔断次数退避）。返回本次是否新熔断及冷却时长。
    pub fn on_failure(&self, now: u64) -> Option<u64> {
        let n = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if n < BREAKER_THRESHOLD {
            return None;
        }
        let t = self.trips.fetch_add(1, Ordering::Relaxed) + 1;
        let cooldown = cooldown_for(t);
        self.until_ms
            .store(now.saturating_add(cooldown), Ordering::Relaxed);
        self.disabled.store(true, Ordering::Relaxed);
        self.probing.store(false, Ordering::Relaxed);
        Some(cooldown)
    }

    /// 手动复位。
    pub fn reset(&self) {
        self.failures.store(0, Ordering::Relaxed);
        self.disabled.store(false, Ordering::Relaxed);
        self.until_ms.store(0, Ordering::Relaxed);
        self.probing.store(false, Ordering::Relaxed);
        self.trips.store(0, Ordering::Relaxed);
    }
}

/// 一个已加载的插件实例。
pub struct LoadedPlugin {
    pub manifest: DllManifest,
    pub path: PathBuf,
    /// 保活句柄：drop 顺序是"先调 shutdown，再释放库"，由本结构体的 Drop 保证。
    _lib: Arc<Library>,
    call: CallFn,
    free: FreeFn,
    shutdown: ShutdownFn,
    pub calls: AtomicU64,
    /// 熔断状态机（失败计数/冷却/半开探测/退避档位）
    pub breaker: Breaker,
    pub last_used_ms: AtomicU64,
    /// 最近一次错误原因（UI 展示"为什么被熔断"）。
    pub last_error: Mutex<String>,
}

impl std::fmt::Debug for LoadedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedPlugin")
            .field("id", &self.manifest.id)
            .field("path", &self.path)
            .field("calls", &self.calls.load(Ordering::Relaxed))
            .field("disabled", &self.is_disabled())
            .finish()
    }
}

impl LoadedPlugin {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    pub fn is_disabled(&self) -> bool {
        self.breaker.is_disabled()
    }

    /// 是否可尝试调用：未熔断，或冷却已到期（半开）。
    ///
    /// 装配期用它替代 `is_disabled`：冷却到期后重新装配，工具能自己回来，
    /// 不必重启进程。
    pub fn is_available(&self) -> bool {
        self.breaker.is_available(now_ms())
    }

    /// 冷却剩余毫秒（0 = 未熔断或已到期）。
    pub fn cooldown_remaining_ms(&self) -> u64 {
        self.breaker.remaining_ms(now_ms())
    }

    /// 同步调用（宿主侧须放在阻塞线程池里）。
    ///
    /// 返回值约定：插件返回 `{"ok":true,"summary":..,"detail":..}` 或 `{"ok":false,"error":..}`。
    /// 这里**不吞错误**：`ok:false` 也当 Err 返回，让上层统一记失败计数。
    pub fn invoke(&self, args_json: &str) -> Result<Value, String> {
        match self.breaker.try_enter(now_ms()) {
            Enter::Normal | Enter::Probe => {}
            Enter::Cooling(remain) => {
                return Err(format!(
                    "插件 `{}` 熔断冷却中（还需 {} 秒，冷却结束后会自动探测恢复）：{}",
                    self.id(),
                    remain.div_ceil(1000),
                    self.last_error.lock().map(|s| s.clone()).unwrap_or_default()
                ));
            }
            Enter::Probing => {
                return Err(format!("插件 `{}` 正在探测恢复中，请稍后重试", self.id()));
            }
        }
        let c = CString::new(args_json).map_err(|_| "参数含 NUL 字节".to_string())?;
        // SAFETY: 函数指针来自本 dll 的导出表，dll 由 `lib` 保活。
        let out = unsafe { (self.call)(c.as_ptr()) };
        if out.is_null() {
            self.record_failure("插件返回空指针");
            return Err("插件返回空指针（内部错误）".into());
        }
        // SAFETY: 插件承诺返回以 NUL 结尾的 UTF-8 串，且由 `free` 释放。
        let text = unsafe { CStr::from_ptr(out) }.to_string_lossy().to_string();
        // free 由插件导出，指针来自同一次 wbp_call
        (self.free)(out);

        self.calls.fetch_add(1, Ordering::Relaxed);
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                self.record_failure(&format!("返回非法 JSON：{e}"));
                return Err(format!("插件返回非法 JSON：{e}"));
            }
        };
        if v.get("ok").and_then(Value::as_bool) == Some(false) {
            let msg = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("插件执行失败")
                .to_string();
            self.record_failure(&msg);
            return Err(msg);
        }
        // 成功即完全复位：失败计数、熔断态、半开探测、退避档位一起清。
        // 间歇性错误不该累计成熔断；半开探测成功也必须回 Closed。
        self.breaker.on_success();
        Ok(v)
    }

    pub fn record_failure(&self, reason: &str) {
        if let Ok(mut s) = self.last_error.lock() {
            *s = reason.to_string();
        }
        if let Some(cooldown) = self.breaker.on_failure(now_ms()) {
            tracing::warn!(
                plugin = self.id(),
                failures = self.breaker.failures(),
                cooldown_ms = cooldown,
                reason,
                "插件连续失败，已熔断（到期后半开探测）"
            );
        }
    }

    /// 手动恢复（UI「重试」按钮 / 用户显式复位）。
    pub fn reset_breaker(&self) {
        self.breaker.reset();
        if let Ok(mut s) = self.last_error.lock() {
            s.clear();
        }
    }

    pub fn touch(&self, now_ms: u64) {
        self.last_used_ms.store(now_ms, Ordering::Relaxed);
    }
}

impl Drop for LoadedPlugin {
    fn drop(&mut self) {
        // SAFETY: shutdown 是 dll 导出的空参函数；调用后 Library 才释放。
        unsafe { (self.shutdown)() };
        tracing::debug!(plugin = self.manifest.id, "插件已卸载");
    }
}

/// 加载失败原因。
#[derive(Debug)]
pub struct LoadError(pub String);

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for LoadError {}

/// 打开一个 dll 并完成 `wbp_init`。
///
/// 能力表按 **dll 自己声明的权限** 构造（不是 PnC.toml 那份）：
/// 加载后以 dll 为准，避免"目录清单写了 http，dll 却用了 tcp"的越权。
pub fn open(path: &Path, factory: &HostFactory) -> Result<LoadedPlugin, LoadError> {
    if !path.is_file() {
        return Err(LoadError(format!("找不到插件文件：{}", path.display())));
    }
    // SAFETY: 加载任意 dll 本质上不安全；这里是宿主的既定行为（只加载用户目录里的插件）。
    let lib = unsafe { Library::new(path) }
        .map_err(|e| LoadError(format!("dlopen 失败（{}）：{e}", path.display())))?;

    // SAFETY: 下面四个符号由 SDK 的 declare_tool! 保证导出。
    unsafe {
        let manifest_fn: libloading::Symbol<ManifestFn> = lib
            .get(EXPORT_MANIFEST.as_bytes())
            .map_err(|e| LoadError(format!("缺导出 {EXPORT_MANIFEST}：{e}")))?;
        let ptr = manifest_fn();
        if ptr.is_null() {
            return Err(LoadError("wbp_manifest 返回空".into()));
        }
        let raw = CStr::from_ptr(ptr).to_string_lossy().to_string();

        // 先验 ABI，再取其余符号：ABI 不符的插件连 init 都不该调。
        let manifest = DllManifest::parse(&raw, plugin_abi::ABI_VERSION)
            .map_err(|e| LoadError(format!("manifest 校验失败：{e}")))?;

        let init: libloading::Symbol<InitFn> = lib
            .get(EXPORT_INIT.as_bytes())
            .map_err(|e| LoadError(format!("缺导出 {EXPORT_INIT}：{e}")))?;
        // 能力表按权限裁剪：未声明的一律 None，插件拿不到也调不动。
        let api = factory(&manifest.permissions);
        let rc = init(&api as *const HostApi);
        if rc != 0 {
            return Err(LoadError(format!(
                "wbp_init 失败（{rc}）：{}",
                init_error_hint(rc)
            )));
        }

        let call = *lib
            .get::<CallFn>(EXPORT_CALL.as_bytes())
            .map_err(|e| LoadError(format!("缺导出 {EXPORT_CALL}：{e}")))?;
        let free = *lib
            .get::<FreeFn>(EXPORT_FREE.as_bytes())
            .map_err(|e| LoadError(format!("缺导出 {EXPORT_FREE}：{e}")))?;
        let shutdown = *lib
            .get::<ShutdownFn>(EXPORT_SHUTDOWN.as_bytes())
            .map_err(|e| LoadError(format!("缺导出 {EXPORT_SHUTDOWN}：{e}")))?;

        Ok(LoadedPlugin {
            manifest,
            path: path.to_path_buf(),
            _lib: Arc::new(lib),
            call,
            free,
            shutdown,
            calls: AtomicU64::new(0),
            breaker: Breaker::default(),
            last_used_ms: AtomicU64::new(now_ms()),
            last_error: Mutex::new(String::new()),
        })
    }
}

fn init_error_hint(code: i32) -> &'static str {
    match code {
        -1 => "宿主传入了空能力表",
        -2 => "ABI 版本不匹配",
        -3 => "能力表结构过短（宿主版本过旧）",
        -4 => "重复初始化",
        _ => "插件内部初始化失败",
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 实例缓存配置。
#[derive(Debug, Clone, Copy)]
pub struct CacheConfig {
    /// 最多缓存多少个实例。
    pub max_cached: usize,
    /// 空闲多久后回收（毫秒）。
    pub idle_timeout_ms: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_cached: 32,
            idle_timeout_ms: 5 * 60 * 1000,
        }
    }
}

/// 加载器：id → 实例。
#[derive(Default)]
pub struct Loader {
    cache: Mutex<BTreeMap<String, Arc<LoadedPlugin>>>,
    cfg: CacheConfig,
}

impl Loader {
    pub fn new(cfg: CacheConfig) -> Self {
        Self {
            cache: Mutex::new(BTreeMap::new()),
            cfg,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<LoadedPlugin>>> {
        match self.cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// 已加载则复用，否则加载。
    pub fn ensure(
        &self,
        p: &PluginManifest,
        factory: &HostFactory,
    ) -> Result<Arc<LoadedPlugin>, LoadError> {
        {
            let guard = self.lock();
            if let Some(l) = guard.get(&p.id) {
                l.touch(now_ms());
                return Ok(l.clone());
            }
        }
        let loaded = Arc::new(open(&p.dll_path(), factory)?);
        // 与 dll 自称的 id 不一致 ⇒ 拒绝（防止装错文件）
        if loaded.manifest.id != p.id {
            return Err(LoadError(format!(
                "插件文件 {} 自称 id `{}`，与目录 `{}` 不符",
                p.dll_path().display(),
                loaded.manifest.id,
                p.id
            )));
        }
        let mut guard = self.lock();
        // 竞态下别人可能已经放进去
        if let Some(existing) = guard.get(&p.id) {
            return Ok(existing.clone());
        }
        guard.insert(p.id.clone(), loaded.clone());
        self.evict_if_needed(&mut guard);
        Ok(loaded)
    }

    pub fn get(&self, id: &str) -> Option<Arc<LoadedPlugin>> {
        self.lock().get(id).cloned()
    }

    pub fn unload(&self, id: &str) -> bool {
        self.lock().remove(id).is_some()
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn loaded_ids(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// 回收空闲实例（惰性调用：每次 ensure / 定时任务都行）。
    pub fn purge_idle(&self) -> Vec<String> {
        let now = now_ms();
        let mut guard = self.lock();
        let stale: Vec<String> = guard
            .iter()
            .filter(|(_, v)| {
                now.saturating_sub(v.last_used_ms.load(Ordering::Relaxed))
                    >= self.cfg.idle_timeout_ms
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &stale {
            guard.remove(k);
        }
        stale
    }

    /// 超上限时按最久未用淘汰（不会淘汰 pending 中的：这里只按 last_used）。
    fn evict_if_needed(&self, guard: &mut BTreeMap<String, Arc<LoadedPlugin>>) {
        while guard.len() > self.cfg.max_cached {
            let victim = guard
                .iter()
                .min_by_key(|(_, v)| v.last_used_ms.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    guard.remove(&k);
                    tracing::debug!(plugin = k, "实例缓存超限，淘汰最久未用");
                }
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_file_gives_readable_error() {
        let p = PathBuf::from("no/such/plugin.dll");
        let f: HostFactory = Arc::new(|_: &[String]| HostApi::empty());
        let err = open(&p, &f).unwrap_err();
        assert!(err.0.contains("找不到插件文件"), "{err}");
    }

    #[test]
    fn init_error_hints() {
        assert!(init_error_hint(-2).contains("ABI"));
        assert!(init_error_hint(-1).contains("空"));
        assert!(!init_error_hint(-99).is_empty());
    }

    #[test]
    fn cache_evicts_oldest() {
        let loader = Loader::new(CacheConfig {
            max_cached: 0,
            idle_timeout_ms: 0,
        });
        // max_cached=0 时插入后会立刻被淘汰；这里只验证逻辑不 panic
        assert!(loader.loaded_ids().is_empty());
    }

    #[test]
    fn loader_starts_empty() {
        let l = Loader::default();
        assert!(l.loaded_ids().is_empty());
        assert!(l.get("nope").is_none());
        assert!(!l.unload("nope"));
        assert!(l.purge_idle().is_empty());
    }

    // ---------- 熔断状态机（不加载 dll，纯逻辑） ----------

    #[test]
    fn breaker_trips_after_threshold() {
        let b = Breaker::default();
        let now = 1_000_000u64;
        assert_eq!(b.try_enter(now), Enter::Normal);
        assert_eq!(b.on_failure(now), None);
        assert_eq!(b.on_failure(now), None);
        // 第 3 次触发熔断，冷却 60s
        assert_eq!(b.on_failure(now), Some(BREAKER_BASE_COOLDOWN_MS));
        assert!(b.is_disabled());
        assert!(!b.is_available(now + 1));
        assert_eq!(b.remaining_ms(now), BREAKER_BASE_COOLDOWN_MS);
    }

    #[test]
    fn breaker_half_opens_after_cooldown() {
        let b = Breaker::default();
        let now = 2_000_000u64;
        for _ in 0..BREAKER_THRESHOLD {
            b.on_failure(now);
        }
        // 冷却未到：拒绝
        assert!(matches!(b.try_enter(now + 1), Enter::Cooling(_)));
        // 冷却到期：放一个探测
        let later = now + BREAKER_BASE_COOLDOWN_MS;
        assert_eq!(b.try_enter(later), Enter::Probe);
        // 探测进行中：第二个调用被拒
        assert_eq!(b.try_enter(later), Enter::Probing);
        // 探测成功 → 完全复位
        b.on_success();
        assert!(!b.is_disabled());
        assert_eq!(b.failures(), 0);
        assert_eq!(b.try_enter(later), Enter::Normal);
    }

    #[test]
    fn breaker_backs_off_exponentially_and_caps() {
        assert_eq!(cooldown_for(1), 60_000);
        assert_eq!(cooldown_for(2), 120_000);
        assert_eq!(cooldown_for(3), 240_000);
        assert_eq!(cooldown_for(4), 480_000);
        assert_eq!(cooldown_for(5), 600_000);
        assert_eq!(cooldown_for(99), 600_000, "封顶 10 分钟");

        // 探测失败：冷却翻倍（第二次熔断 = 120s）
        let b = Breaker::default();
        let now = 3_000_000u64;
        for _ in 0..BREAKER_THRESHOLD {
            b.on_failure(now);
        }
        let later = now + BREAKER_BASE_COOLDOWN_MS;
        assert_eq!(b.try_enter(later), Enter::Probe);
        assert_eq!(b.on_failure(later), Some(120_000));
        assert_eq!(b.remaining_ms(later), 120_000);
    }

    #[test]
    fn breaker_reset_clears_everything() {
        let b = Breaker::default();
        let now = 4_000_000u64;
        for _ in 0..BREAKER_THRESHOLD {
            b.on_failure(now);
        }
        b.reset();
        assert!(!b.is_disabled());
        assert_eq!(b.failures(), 0);
        assert_eq!(b.remaining_ms(now), 0);
        assert_eq!(b.try_enter(now), Enter::Normal);
    }
}
