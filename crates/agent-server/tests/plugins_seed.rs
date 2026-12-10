//! 内置插件播种（`agent-server::plugins_seed`）。
//!
//! 背景：打包形态把内置插件放在 `<resources>/agent/glm/packages/<dir>/`，但
//! `overview()` 只从 `known_marketplaces.json`、`marketplaces/<id>/marketplace.json`
//! 与 `cache/mode-plugins-official/` 读数据，三者都不存在 → 插件市场页空白。
//! 这里验证播种把它们物化成官方市场，且幂等、失败不阻断。
//!
//! 使用隔离临时目录；不读真实用户目录、不访问网络。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agent_server::{seed_builtin_plugins, PluginService};
use serde_json::{json, Value};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mode-plugin-seed-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp root");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, text).expect("write file");
}

/// 造一个"随包发运"的插件目录：`<resources>/agent/glm/packages/<dir>/.mode-plugin/plugin.json`。
fn seed_bundled_plugin(resources: &Path, dir: &str, name: &str, version: &str, description: &str) {
    write(
        &resources
            .join("agent")
            .join("glm")
            .join("packages")
            .join(dir)
            .join(".mode-plugin")
            .join("plugin.json"),
        &serde_json::to_string_pretty(&json!({
            "name": name,
            "version": version,
            "description": description,
        }))
        .expect("json"),
    );
    // 至少一个组件文件，验证整棵目录树都被拷过去。
    write(
        &resources
            .join("agent")
            .join("glm")
            .join("packages")
            .join(dir)
            .join("skills")
            .join("demo")
            .join("SKILL.md"),
        "---\nname: demo\ndescription: demo skill\n---\n\nbody\n",
    );
}

/// 插件存储根：与 `PluginService::with_paths` 同一解析口径（`<dataRoot>/cli/plugins`
/// 或 home 下的默认位置）。这里直接构造 service 再读它的 overview，避免手算路径。
fn service(root: &TempRoot) -> PluginService {
    let home = root.path().join("home");
    let data_root = home.join(".mode");
    fs::create_dir_all(&data_root).expect("data root");
    PluginService::with_paths(home, data_root)
}

fn official_marketplace_plugins(root: &TempRoot) -> Vec<Value> {
    let path = root
        .path()
        .join("home")
        .join(".mode")
        .join("cli")
        .join("plugins")
        .join("marketplaces")
        .join("mode-plugins-official")
        .join("marketplace.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("官方市场清单缺失（{path:?}）：{error}");
    });
    let value: Value = serde_json::from_str(&text).expect("marketplace.json 是合法 JSON");
    value
        .get("plugins")
        .and_then(Value::as_array)
        .cloned()
        .expect("plugins 数组")
}

#[test]
fn seeds_bundled_plugins_into_official_marketplace() {
    let root = TempRoot::new("basic");
    let resources = root.path().join("resources");
    seed_bundled_plugin(&resources, "browser-use-plugin", "browser-use", "0.5.1", "浏览器");
    seed_bundled_plugin(&resources, "mode-cua-plugin", "computer-use", "0.6.3", "电脑控制");

    let report = seed_builtin_plugins(
        &root.path().join("home/.mode/cli/plugins"),
        Some(resources.as_path()),
    );
    assert_eq!(
        report.seeded,
        vec!["browser-use".to_string(), "computer-use".to_string()],
        "两个内置插件都应被播种"
    );
    assert!(report.ignored.is_empty(), "不该有被忽略的目录：{:?}", report.ignored);

    let plugins = official_marketplace_plugins(&root);
    assert_eq!(plugins.len(), 2, "官方市场应登记两个插件");
    // 目录排序后 browser-use 在前。
    assert_eq!(plugins[0]["name"], json!("browser-use"));
    assert_eq!(plugins[0]["version"], json!("0.5.1"));
    assert_eq!(plugins[0]["description"], json!("浏览器"));
    assert_eq!(plugins[1]["name"], json!("computer-use"));

    // 插件内容确实被拷进缓存（含组件文件）。
    let cached_skill = root
        .path()
        .join("home/.mode/cli/plugins/cache/mode-plugins-official/browser-use/0.5.1/skills/demo/SKILL.md");
    assert!(cached_skill.is_file(), "插件内容应被拷进缓存：{cached_skill:?}");
}

#[test]
fn seeding_is_idempotent() {
    let root = TempRoot::new("idempotent");
    let resources = root.path().join("resources");
    seed_bundled_plugin(&resources, "browser-use-plugin", "browser-use", "0.5.1", "浏览器");
    let storage = root.path().join("home/.mode/cli/plugins");

    let first = seed_builtin_plugins(&storage, Some(resources.as_path()));
    assert_eq!(first.seeded.len(), 1);
    let second = seed_builtin_plugins(&storage, Some(resources.as_path()));
    assert_eq!(second.seeded.len(), 0, "第二次不应重复拷贝");
    assert_eq!(second.skipped, vec!["browser-use".to_string()], "已存在的应跳过");

    // known_marketplaces 里的官方条目不能重复累积。
    let known: Value = serde_json::from_str(
        &fs::read_to_string(storage.join("known_marketplaces.json")).expect("known 文件"),
    )
    .expect("合法 JSON");
    let official_count = known["marketplaces"]
        .as_array()
        .expect("marketplaces 数组")
        .iter()
        .filter(|entry| entry["id"] == json!("mode-plugins-official"))
        .count();
    assert_eq!(official_count, 1, "官方市场条目必须唯一，实际 {official_count}");
}

#[test]
fn missing_resources_dir_is_not_an_error() {
    let root = TempRoot::new("dev-shape");
    // 开发形态：没有 MODE_HOST_RESOURCES_DIR。
    let report = seed_builtin_plugins(&root.path().join("home/.mode/cli/plugins"), None);
    assert!(report.is_empty(), "未打包时不做任何事，也不报错");

    // 目录存在但没有 packages：同样安静返回。
    let resources = root.path().join("resources");
    fs::create_dir_all(&resources).expect("resources");
    let report = seed_builtin_plugins(
        &root.path().join("home/.mode/cli/plugins"),
        Some(resources.as_path()),
    );
    assert!(report.is_empty(), "空资源目录不产生报告");
}

#[test]
fn package_without_manifest_is_reported_not_fatal() {
    let root = TempRoot::new("bad-package");
    let resources = root.path().join("resources");
    seed_bundled_plugin(&resources, "good", "good-plugin", "1.0.0", "ok");
    // 一个没有 plugin.json 的目录（例如只有资源文件）。
    write(
        &resources
            .join("agent/glm/packages/broken")
            .join("README.md"),
        "no manifest here\n",
    );

    let report = seed_builtin_plugins(
        &root.path().join("home/.mode/cli/plugins"),
        Some(resources.as_path()),
    );
    assert_eq!(report.seeded, vec!["good-plugin".to_string()], "好插件照常播种");
    assert_eq!(report.ignored.len(), 1, "缺清单的目录要进 ignored");
    assert!(
        report.ignored[0].contains("broken"),
        "ignored 要指出是哪个目录：{:?}",
        report.ignored
    );
}

/// 端到端：**只调 `overview_with_resources`**，不手动播种。
///
/// 这样锁住的是 `overview` 内部的接线本身——把播种调用删掉，本用例立刻变红
/// （手动播种 + 手动查询的写法做不到这一点）。
#[test]
fn overview_lists_bundled_plugins_after_seeding() {
    let root = TempRoot::new("overview");
    let resources = root.path().join("resources");
    seed_bundled_plugin(&resources, "browser-use-plugin", "browser-use", "0.5.1", "浏览器");

    let overview = service(&root).overview_with_resources(Some(resources.as_path()));
    assert!(
        overview.capability.supported,
        "overview 必须报告 supported"
    );
    assert_eq!(overview.marketplaces.len(), 1, "应有一个官方市场");
    assert_eq!(overview.marketplaces[0].id, "mode-plugins-official");
    assert_eq!(overview.marketplaces[0].plugin_count, 1);
    assert_eq!(overview.available_plugins.len(), 1, "应能列出内置插件");
    assert_eq!(overview.available_plugins[0].name, "browser-use");
    assert_eq!(
        overview.available_plugins[0].marketplace,
        "mode-plugins-official"
    );
    assert!(!overview.available_plugins[0].installed, "未安装");
}
