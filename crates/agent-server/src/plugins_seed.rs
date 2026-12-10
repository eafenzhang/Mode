//! 内置插件的**启动时播种**（spec `plugin-management-channel.md`、`CONTEXT.md`「Builtin Plugin」）。
//!
//! ## 为什么要这个模块
//!
//! 打包形态把三个内置插件（`browser-use` / `computer-use` / `node-repl-host`）随包发运到
//! `<resources>/agent/glm/packages/<dir>/`，但 `overview()` 只从两处读数据：
//!
//! 1. `<storage>/known_marketplaces.json` 登记的来源；
//! 2. `<storage>/marketplaces/<id>/marketplace.json` 的目录清单；
//! 3. `<storage>/cache/mode-plugins-official/<name>/<version>/` 的官方缓存。
//!
//! 打包形态下三者都不存在（仓库里也没有任何脚本生产它们），于是 `overview()` 返回
//! `marketplaces: []` + `availablePlugins: []` —— 插件市场页一片空白，且任何安装/更新
//! 动作都会因为"找不到市场"失败。`plugins.rs` 的原注释把这件事写成「由宿主物化」，
//! 但那个"宿主"从未实现。
//!
//! ## 口径
//!
//! - **幂等**：只在缓存目录缺失时拷一次；已存在不覆盖（用户可能已在商店里启用/更新过）。
//! - **失败不阻断启动**：任何 IO 错误只记录并跳过该插件。插件商店不可用不该让整个应用起不来。
//! - **不猜内容**：市场清单的 `plugins[].name` / `version` / `description` 全部取自插件
//!   自己的 `.mode-plugin/plugin.json`，不在这里硬编码名字，避免与包内容漂移。
//! - **只播种随包发运的那批**：源目录固定为 `<resources>/agent/glm/packages`，不扫用户目录。

use std::path::{Path, PathBuf};

use plugin_discovery::MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID;
use serde_json::{json, Map, Value};

const KNOWN_MARKETPLACES_FILE: &str = "known_marketplaces.json";
const MARKETPLACE_FILE: &str = "marketplace.json";
const OFFICIAL_MARKETPLACE_NAME: &str = "Mode Official";

/// 随包插件的清单文件名（与 `plugin_discovery` 的候选顺序一致，取首个命中的）。
const PLUGIN_MANIFEST_RELATIVE: &[&str] = &[
    ".mode-plugin/plugin.json",
    ".zcode-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
];

/// 播种结果，供调用方记录/测试断言。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BuiltinSeedReport {
    /// 本次真正拷进缓存的插件名（已存在的不计）。
    pub seeded: Vec<String>,
    /// 已在缓存里、本次跳过的插件名。
    pub skipped: Vec<String>,
    /// 因为清单缺失/读取失败而跳过的目录名（附原因，便于排查包内容问题）。
    pub ignored: Vec<String>,
}

impl BuiltinSeedReport {
    pub fn is_empty(&self) -> bool {
        self.seeded.is_empty() && self.skipped.is_empty() && self.ignored.is_empty()
    }
}

/// 读 `MODE_HOST_RESOURCES_DIR`（打包形态由壳经 Host 传给本进程）。
///
/// 未设置或为空 → `None`（开发形态：插件来自 monorepo 源码，无需播种）。
pub fn resources_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MODE_HOST_RESOURCES_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 从资源目录播种内置插件到 `plugin_storage_root`。
///
/// `resources_root` 是 `MODE_HOST_RESOURCES_DIR`（打包形态的资源根），随包插件在其
/// `agent/glm/packages` 下。目录不存在（开发形态 / 未打包）直接返回空报告——这不是错误，
/// 开发态由 monorepo 源码提供插件，不需要播种。
pub fn seed_builtin_plugins(
    plugin_storage_root: &Path,
    resources_root: Option<&Path>,
) -> BuiltinSeedReport {
    let mut report = BuiltinSeedReport::default();
    let Some(packages_dir) = resources_root.map(|root| root.join("agent").join("glm").join("packages"))
    else {
        return report;
    };
    let Ok(entries) = std::fs::read_dir(&packages_dir) else {
        return report;
    };

    let mut marketplace_plugins: Vec<Value> = Vec::new();
    // 排序保证产出的清单与目录遍历顺序无关（幂等 + 可 diff）。
    let mut package_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.path())
        .collect();
    package_dirs.sort();

    for package_dir in package_dirs {
        let directory_name = package_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(manifest) = read_plugin_manifest(&package_dir) else {
            report
                .ignored
                .push(format!("{directory_name}: 无 .mode-plugin/plugin.json"));
            continue;
        };
        let Some(name) = manifest.get("name").and_then(Value::as_str).map(str::trim) else {
            report
                .ignored
                .push(format!("{directory_name}: plugin.json 缺 name"));
            continue;
        };
        if name.is_empty() {
            report
                .ignored
                .push(format!("{directory_name}: plugin.json 的 name 为空"));
            continue;
        }
        let version = manifest
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("0.0.0");

        // 缓存布局：cache/<official>/<plugin-name>/<version>/ ← 插件根内容。
        let cache_dir = plugin_storage_root
            .join("cache")
            .join(MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID)
            .join(name)
            .join(version);
        if cache_dir.is_dir() {
            report.skipped.push(name.to_string());
        } else if let Err(error) = copy_plugin_tree(&package_dir, &cache_dir) {
            report
                .ignored
                .push(format!("{directory_name}: 拷贝缓存失败（{error}）"));
            continue;
        } else {
            report.seeded.push(name.to_string());
        }

        // 市场清单条目：只放用于展示与定位的字段，功能定义仍在插件自己的 plugin.json。
        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("version".into(), json!(version));
        entry.insert(
            "source".into(),
            json!(format!("filesystem:{}", cache_dir.display())),
        );
        if let Some(description) = manifest.get("description").and_then(Value::as_str) {
            if !description.trim().is_empty() {
                entry.insert("description".into(), json!(description.trim()));
            }
        }
        marketplace_plugins.push(Value::Object(entry));
    }

    write_marketplace_manifests(plugin_storage_root, &marketplace_plugins, &mut report);
    report
}

/// 写 `marketplaces/mode-plugins-official/marketplace.json` 与 `known_marketplaces.json`。
///
/// 两个文件都**只在有内容时**写：`packages` 为空说明这次没找到任何内置插件（开发形态），
/// 此时不该凭空造一个空市场出来——那会让 UI 显示一个点进去什么都没有的来源。
fn write_marketplace_manifests(
    plugin_storage_root: &Path,
    plugins: &[Value],
    report: &mut BuiltinSeedReport,
) {
    if plugins.is_empty() {
        return;
    }
    let marketplace_dir = plugin_storage_root
        .join("marketplaces")
        .join(MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID);
    let manifest = json!({
        "name": MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID,
        "owner": { "name": "Mode" },
        "plugins": plugins,
    });
    if let Err(error) = write_json(&marketplace_dir.join(MARKETPLACE_FILE), &manifest) {
        report.ignored.push(format!("写市场清单失败（{error}）"));
        return;
    }

    let known_path = plugin_storage_root.join(KNOWN_MARKETPLACES_FILE);
    let mut known = std::fs::read_to_string(&known_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({ "marketplaces": [] }));
    // 幂等：同 id 的旧条目先移除再追加，避免重启后重复累积。
    let marketplaces = match known.get_mut("marketplaces").and_then(Value::as_array_mut) {
        Some(list) => {
            list.retain(|entry| {
                entry.get("id").and_then(Value::as_str) != Some(MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID)
            });
            Some(list)
        }
        None => None,
    };
    let entry = json!({
        "id": MODE_OFFICIAL_PLUGIN_MARKETPLACE_ID,
        "name": OFFICIAL_MARKETPLACE_NAME,
        "description": "Plugins bundled with this build.",
        "source": { "source": "bundled", "path": marketplace_dir.display().to_string() },
        "pluginCount": plugins.len(),
    });
    match marketplaces {
        Some(list) => list.push(entry),
        None => {
            // 文件存在但结构不对：整体重建成我们认识的形状，而不是叠加一个坏对象。
            known = json!({ "marketplaces": [entry] });
        }
    }
    if let Err(error) = write_json(&known_path, &known) {
        report.ignored.push(format!("写 known_marketplaces.json 失败（{error}）"));
    }
}

fn read_plugin_manifest(package_dir: &Path) -> Option<Value> {
    PLUGIN_MANIFEST_RELATIVE.iter().find_map(|relative| {
        let text = std::fs::read_to_string(package_dir.join(relative)).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        value.is_object().then_some(value)
    })
}

/// 递归复制插件树。符号链接按"不跟随"处理（与 `plugin_discovery` 的 sizeBytes 口径一致）。
fn copy_plugin_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_plugin_tree(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &destination)?;
        }
        // 符号链接与其它特殊类型跳过：内容不应跨出插件根。
    }
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    std::fs::write(path, format!("{text}\n"))
}
