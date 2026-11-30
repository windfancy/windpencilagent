//! 组件清单：发现阶段**纯静态**读取 wasm custom section，绝不实例化组件。
//!
//! 这是去掉 `pnc-probe.exe` 外部探测进程的前提：组件没有 `DllMain`，清单又是
//! 编译期写进二进制的一段 JSON，读它不需要跑任何初始化代码。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 清单所在的 custom section 名（SDK 构建时写入）。
pub const MANIFEST_SECTION: &str = "wpa.manifest";

/// 稳定层 ABI 前缀：只有 `wpa@1.x` 能被本宿主接受。
pub const SUPPORTED_ABI_PREFIX: &str = "wpa@1.";

/// 组件清单。字段逐项对齐 `wpa_api::GroupManifest`，少一个就会丢一类装配能力：
/// `capabilities` 供能力解析、`depends_on` 供拓扑启停、`phases` 供阶段收敛、
/// `min_host_version` 作版本闸、`hook_priority` 决定钩子在审批链中的位置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct PluginManifest {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub abi: String,
    #[serde(default)]
    pub sandbox: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub phases: Vec<String>,
    #[serde(default)]
    pub min_host_version: Option<String>,
    #[serde(default)]
    pub hook_priority: i32,
    /// 所属能力组。`None` = 未归组（UI 放进「未分配」，与旧 dll 插件树一致）。
    #[serde(default)]
    pub group: Option<GroupSpec>,
}

/// 组声明（等价于旧 dll 插件树里 `PnC.toml` 的 `[group]` 段）。
///
/// **只存在于 custom section 清单里，不进 WIT 契约**，理由有两条：
/// 1. `plugin-manifest` 是稳定层 record，给它加字段会让所有既有组件在实例化时
///    失配（少字段的 record 无法构造）；而组只是**装配期**的分组视图，
///    组件运行期根本不需要知道自己在哪个组里。
/// 2. 组是"谁和谁一起出现"的关系，天然属于打包/装配，不属于组件自身逻辑。
///
/// 组没有中心清单文件：一个组由所有声明同一 `id` 的组件**聚合**而成。
/// 这样就不存在"组目录说有 3 个成员、组件清单说是另 3 个"的两套账。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct GroupSpec {
    /// 组 id（如 `file`）。空 = 无效，扫描期报错。
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// 小者先跑（UI 排序与提示词注入顺序）。
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub description: String,
    /// 组内成员的缺省风险档（成员自己声明了就以成员的为准）。
    #[serde(default)]
    pub default_risk: String,
    /// 缺省是否启用。`None` 视为启用 —— 与旧 `PnC.toml` 的缺省行为一致：
    /// 装进来就应该能用，要停必须显式写 `default-enabled = false`。
    #[serde(default)]
    pub default_enabled: Option<bool>,
    /// 依赖的其它组 id（启用本组会连带启用它们）。
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl GroupSpec {
    /// 缺省启用语义：只有显式写了 `false` 才算默认关闭。
    pub fn enabled_by_default(&self) -> bool {
        self.default_enabled.unwrap_or(true)
    }
}

/// 组件所处的沙箱层。决定 import 面与默认权限集。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum World {
    /// 零 import：纯计算 / 纯工具。
    Base,
    /// 可读写回合上下文、订阅事件。
    Standard,
    /// 额外可联网 / 读写文件 / 起进程 / 回调核心工具。
    Full,
}

impl World {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "base" => Some(Self::Base),
            "standard" => Some(Self::Standard),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }

    /// 降级：清单声明不可识别时按最严处理，绝不"猜一个宽松的"。
    pub fn most_restrictive() -> Self {
        Self::Base
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ManifestError {
    #[error("缺少 {MANIFEST_SECTION} custom section（不是 wpa 组件或 SDK 未写入清单）")]
    Missing,
    #[error("清单 JSON 解析失败：{0}")]
    Decode(String),
    #[error("清单字段非法：{0}")]
    Invalid(String),
}

/// 把清单写进二进制**顶层** custom section（追加到末尾）。
///
/// 用途不是"绕过校验"，而是给两条真实链路兜底：
/// 1. 测试夹具（直接 `cargo build --target wasm32-wasip2` 的产物没有清单）；
/// 2. 打包工具——组件是外部产物、不便重编时，由打包步骤补上清单。
///
/// 已有顶层清单时**拒绝覆盖**：两处清单不一致时，谁也说不清以哪个为准。
pub fn attach_manifest(bytes: &[u8], manifest: &PluginManifest) -> Result<Vec<u8>, ManifestError> {
    if find_manifest(wasmparser::Parser::new(0), bytes)?.is_some() {
        return Err(ManifestError::Invalid(
            "二进制里已有清单，拒绝重复写入".into(),
        ));
    }
    let json = serde_json::to_vec(manifest).map_err(|e| ManifestError::Decode(e.to_string()))?;
    let mut payload = Vec::with_capacity(json.len() + MANIFEST_SECTION.len() + 4);
    let mut len = MANIFEST_SECTION.len();
    loop {
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            b |= 0x80;
        }
        payload.push(b);
        if len == 0 {
            break;
        }
    }
    payload.extend_from_slice(MANIFEST_SECTION.as_bytes());
    payload.extend_from_slice(&json);

    let mut out = bytes.to_vec();
    out.push(0x00); // custom section
    let mut len = payload.len();
    loop {
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            b |= 0x80;
        }
        out.push(b);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(&payload);
    Ok(out)
}

/// 从 wasm 字节里读清单。只解析 section 头，不校验也不实例化组件。
///
/// **必须递归进内嵌 module**：`wasm-tools component new` 产出的组件二进制里，
/// 原始 core module（清单 custom section 就写在那里）被包在 `module` section 中，
/// 顶层只剩 component 自身的 section。只扫顶层时，所有真实组件都会报
/// "缺少 wpa.manifest" —— 而那不是组件没写清单，是宿主没往里看。
pub fn read_manifest(bytes: &[u8]) -> Result<PluginManifest, ManifestError> {
    find_manifest(wasmparser::Parser::new(0), bytes)?.ok_or(ManifestError::Missing)
}

fn find_manifest(
    parser: wasmparser::Parser,
    bytes: &[u8],
) -> Result<Option<PluginManifest>, ManifestError> {
    use wasmparser::Payload;

    for payload in parser.parse_all(bytes) {
        let payload = match payload {
            Ok(p) => p,
            // 二进制损坏不是"没有清单"，但发现阶段不该因一个坏文件中断整轮扫描：
            // 交给上层的 ScanItem 记成错误态展示。
            Err(e) => return Err(ManifestError::Decode(format!("wasm 解析失败：{e}"))),
        };
        match payload {
            Payload::CustomSection(c) if c.name() == MANIFEST_SECTION => {
                return serde_json::from_slice::<PluginManifest>(c.data())
                    .map(Some)
                    .map_err(|e| ManifestError::Decode(e.to_string()));
            }
            // 内嵌 core module / 内嵌 component：清单可能就住在这里面。
            // 注意不能复用 payload 里的 parser：它的偏移语义是"整份 bytes 的
            // 绝对位置"，而 `parse_all` 期望传入的切片自身就是合法模块头。
            // 取该 section 的字节切片、用新 parser 重扫，才能正确解析。
            Payload::ModuleSection {
                unchecked_range, ..
            }
            | Payload::ComponentSection {
                unchecked_range, ..
            } => {
                let body = bytes
                    .get(unchecked_range.start as usize..unchecked_range.end as usize)
                    .ok_or_else(|| ManifestError::Decode("内嵌 section 越界".into()))?;
                if let Some(m) = find_manifest(wasmparser::Parser::new(0), body)? {
                    return Ok(Some(m));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// 校验清单并给出该组件的沙箱层。非法即拒绝，不做"尽力而为"的宽容解析。
pub fn validate(m: &PluginManifest) -> Result<World, ManifestError> {
    if m.id.trim().is_empty() {
        return Err(ManifestError::Invalid("id 为空".into()));
    }
    if !m.id.contains('.') {
        return Err(ManifestError::Invalid(format!(
            "id `{}` 必须带命名空间（形如 file.path_info）",
            m.id
        )));
    }
    if m.version.trim().is_empty() {
        return Err(ManifestError::Invalid("version 为空".into()));
    }
    if !m.abi.starts_with(SUPPORTED_ABI_PREFIX) {
        return Err(ManifestError::Invalid(format!(
            "abi `{}` 不受支持（本宿主只接受 {SUPPORTED_ABI_PREFIX}x）",
            m.abi
        )));
    }
    let world = World::parse(&m.sandbox).ok_or_else(|| {
        ManifestError::Invalid(format!(
            "world `{}` 不可识别（只能是 base / standard / full）",
            m.sandbox
        ))
    })?;
    if !(-1000..=1000).contains(&m.hook_priority) {
        return Err(ManifestError::Invalid(format!(
            "hook-priority {} 越界（-1000..=1000）",
            m.hook_priority
        )));
    }
    if let Some(g) = &m.group {
        let gid = g.id.trim();
        if gid.is_empty() {
            return Err(ManifestError::Invalid(
                "group.id 为空（不归组请省略 group 段，不要写空段）".into(),
            ));
        }
        if !(-1000..=1000).contains(&g.priority) {
            return Err(ManifestError::Invalid(format!(
                "group.priority {} 越界（-1000..=1000）",
                g.priority
            )));
        }
        // 自依赖会让"启用本组要连带启用本组"变成永真，拓扑排序里直接成环。
        if g.requires.iter().any(|r| r.trim() == gid) {
            return Err(ManifestError::Invalid(format!(
                "group `{gid}` 依赖自身"
            )));
        }
    }
    Ok(world)
}

/// 扫描结果：单个组件可能是好的，也可能是坏的——坏的要能展示出来，不能静默丢。
#[derive(Debug, Clone)]
pub struct ScanItem {
    pub path: PathBuf,
    pub outcome: Result<PluginManifest, ManifestError>,
}

/// 递归扫描目录下的 `*.wasm`（不跟随符号链接，避免扫描被引到盘符根）。
pub fn scan_dir(dir: &Path) -> std::io::Result<Vec<ScanItem>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let rd = match std::fs::read_dir(&cur) {
            Ok(rd) => rd,
            Err(e) if cur != dir => {
                // 子目录无权限：跳过并继续，不让一个坏目录废掉整轮扫描。
                let _ = e;
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("wasm") {
                let outcome = std::fs::read(&path)
                    .map_err(|e| ManifestError::Decode(e.to_string()))
                    .and_then(|bytes| read_manifest(&bytes));
                out.push(ScanItem { path, outcome });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// 文件指纹：与清单一起入账，用于热重载时判断"是否换过二进制"。
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    // sha2 0.11 的 digest 输出不再实现 LowerHex，手动转十六进制。
    let raw: &[u8] = digest.as_ref();
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个只含 custom section 的合法 core module，用于测试静态读取。
    fn fake_wasm(section: &str, data: &[u8]) -> Vec<u8> {
        let mut name = section.as_bytes().to_vec();
        let mut payload = Vec::new();
        // LEB128：section 名长度（测试里都 < 128 字节）
        assert!(name.len() < 128, "测试用 section 名过长");
        payload.push(name.len() as u8);
        payload.append(&mut name);
        payload.extend_from_slice(data);

        let mut out = b"\0asm\x01\x00\x00\x00".to_vec();
        out.push(0x00); // custom section id
        // LEB128 长度
        let mut len = payload.len();
        loop {
            let mut byte = (len & 0x7f) as u8;
            len >>= 7;
            if len != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if len == 0 {
                break;
            }
        }
        out.extend_from_slice(&payload);
        out
    }

    fn manifest_json(id: &str) -> Vec<u8> {
        format!(
            r#"{{"id":"{id}","name":"演示","version":"0.1.0","abi":"wpa@1.0.0",
               "sandbox":"standard","description":"测试","capabilities":["file_read"],
               "depends-on":[],"phases":[],"hook-priority":10}}"#
        )
        .into_bytes()
    }

    #[test]
    fn reads_manifest_from_custom_section() {
        let wasm = fake_wasm(MANIFEST_SECTION, &manifest_json("file.path_info"));
        let m = read_manifest(&wasm).expect("应能读到清单");
        assert_eq!(m.id, "file.path_info");
        assert_eq!(m.hook_priority, 10);
        assert_eq!(m.capabilities, vec!["file_read".to_string()]);
        assert_eq!(validate(&m).unwrap(), World::Standard);
    }

    #[test]
    fn missing_section_is_error_not_panic() {
        let wasm = b"\0asm\x01\x00\x00\x00".to_vec();
        assert!(matches!(
            read_manifest(&wasm),
            Err(ManifestError::Missing)
        ));
    }

    /// 真实组件的形状：`wasm-tools component new` 把 core module（清单所在）
    /// 包进 `module` section，顶层只剩 component 自己的 section。
    ///
    /// 这条断言守着一个曾经真实存在的坑：只扫顶层时，所有按标准流程构建的
    /// 组件都会被判成"没写清单"，而组件本身完全正常。
    #[test]
    fn finds_manifest_inside_a_wrapped_module() {
        let core = fake_wasm(MANIFEST_SECTION, &manifest_json("core.plan"));
        let component = wrap_module_as_component(&core);

        // 清单只存在于内嵌 core module 里；能读出来说明扫描下钻进到了 module 层。
        let m = read_manifest(&component).expect("清单应能从内嵌 module 里读出来");
        assert_eq!(m.id, "core.plan");
        assert_eq!(validate(&m).unwrap(), World::Standard);
    }

    /// 把 core module 包成 component：`\0asm` + 版本 0x000d + 层 0x0001，
    /// 后接一个 id=1（core module）的 section。
    fn wrap_module_as_component(core: &[u8]) -> Vec<u8> {
        let mut out = b"\0asm\x0d\x00\x01\x00".to_vec();
        out.push(0x01);
        let mut len = core.len();
        loop {
            let mut b = (len & 0x7f) as u8;
            len >>= 7;
            if len != 0 {
                b |= 0x80;
            }
            out.push(b);
            if len == 0 {
                break;
            }
        }
        out.extend_from_slice(core);
        out
    }

    #[test]
    fn attach_manifest_makes_a_bare_module_loadable_and_refuses_double_write() {
        let core = b"\0asm\x01\x00\x00\x00".to_vec();
        assert!(matches!(read_manifest(&core), Err(ManifestError::Missing)));

        let m = PluginManifest {
            id: "demo.skill".into(),
            version: "0.1.0".into(),
            abi: "wpa@1.0.0".into(),
            sandbox: "base".into(),
            ..Default::default()
        };
        let with = attach_manifest(&core, &m).expect("应能写入");
        assert_eq!(read_manifest(&with).unwrap().id, "demo.skill");
        assert!(
            attach_manifest(&with, &m).is_err(),
            "已有清单时必须拒绝重复写入"
        );
    }

    #[test]
    fn validate_rejects_bad_id_abi_and_world() {
        let mut m = PluginManifest {
            id: "noslash".into(),
            version: "0.1.0".into(),
            abi: "wpa@1.0.0".into(),
            sandbox: "base".into(),
            ..Default::default()
        };
        assert!(validate(&m).is_err(), "id 缺命名空间必须拒绝");

        m.id = "file.demo".into();
        m.abi = "wpa@2.0.0".into();
        assert!(validate(&m).is_err(), "abi 主版本不符必须拒绝");

        m.abi = "wpa@1.0.0".into();
        m.sandbox = "god".into();
        assert!(validate(&m).is_err(), "未知 world 必须拒绝（不得猜测）");
    }

    /// 测试用临时目录：落在 target/ 下（系统 temp 在受限环境可能不可写）。
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let base = std::env::var("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
            });
        base.join("test-tmp").join(tag)
    }

    #[test]
    fn scan_ignores_non_wasm_and_reports_broken() {
        let dir = tmp_dir("scan-basic");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("good.wasm"), fake_wasm(MANIFEST_SECTION, &manifest_json("a.b")))
            .unwrap();
        std::fs::write(dir.join("bad.wasm"), b"not wasm").unwrap();
        std::fs::write(dir.join("readme.txt"), b"x").unwrap();

        let items = scan_dir(&dir).unwrap();
        assert_eq!(items.len(), 2, "只扫 .wasm，txt 不算组件");
        let good = items.iter().find(|i| i.path.ends_with("good.wasm")).unwrap();
        assert!(good.outcome.is_ok());
        let bad = items.iter().find(|i| i.path.ends_with("bad.wasm")).unwrap();
        assert!(bad.outcome.is_err(), "坏组件要保留错误态供 UI 展示");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_is_stable() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// 组信息只住在清单里，不进 WIT：老组件（清单里没有 `group`）必须照常解析。
    #[test]
    fn group_section_is_optional_and_parsed_from_manifest() {
        let plain = fake_wasm(MANIFEST_SECTION, &manifest_json("file.path_info"));
        assert_eq!(read_manifest(&plain).unwrap().group, None, "老组件不该被组字段卡住");

        let with_group = fake_wasm(
            MANIFEST_SECTION,
            r#"{"id":"file.path_info","version":"0.1.0","abi":"wpa@1.0.0",
               "sandbox":"base","group":{"id":"file","name":"文件","priority":10,
               "default-risk":"low","requires":["core"]}}"#
                .as_bytes(),
        );
        let m = read_manifest(&with_group).unwrap();
        let g = m.group.clone().expect("应解析出 group");
        assert_eq!(g.id, "file");
        assert_eq!(g.priority, 10);
        assert_eq!(g.default_risk, "low");
        assert_eq!(g.requires, vec!["core".to_string()]);
        // 没写 default-enabled ⇒ 缺省启用（与旧 PnC.toml 一致）
        assert!(g.enabled_by_default());
        assert!(validate(&m).is_ok());
    }

    #[test]
    fn validate_rejects_empty_or_self_dependent_group() {
        let base = |group: GroupSpec| PluginManifest {
            id: "file.demo".into(),
            version: "0.1.0".into(),
            abi: "wpa@1.0.0".into(),
            sandbox: "base".into(),
            group: Some(group),
            ..Default::default()
        };

        let empty = base(GroupSpec {
            id: "   ".into(),
            ..Default::default()
        });
        assert!(validate(&empty).is_err(), "空组 id 必须拒绝");

        let selfish = base(GroupSpec {
            id: "file".into(),
            requires: vec!["file".into()],
            ..Default::default()
        });
        let err = validate(&selfish).unwrap_err().to_string();
        assert!(err.contains("依赖自身"), "{err}");

        // 显式 false 才算默认关闭
        let off = base(GroupSpec {
            id: "file".into(),
            default_enabled: Some(false),
            ..Default::default()
        });
        assert!(!off.group.unwrap().enabled_by_default());
    }
}
