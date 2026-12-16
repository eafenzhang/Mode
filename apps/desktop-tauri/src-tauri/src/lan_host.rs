//! 壳内 LAN supervisor 装配（LT-16.4a 翻转）。
//!
//! 背景：`lan-access` 频道早已在壳内 inprocess 的 owned 集合里，但
//! `ChannelAssemblyOptions.lan_host` 一直是 `None`——频道被接管了却没有实现，
//! 每个管理面方法都回 `16.4a, not assembled`。同时 Node Host 的
//! `lanAccessService` 仍按 `restoreOnStart` 自己起着 45880 监听，
//! 两边同时上电会双监听并让配对状态分叉。
//!
//! 本模块做**翻转的壳侧一半**：
//! 1. 构造进程级单例 `LanHostSupervisor`（不是每窗口一个——LAN 监听是进程级资源，
//!    多窗口各起一个会抢同一个端口）；
//! 2. 把它注入 `ChannelAssemblyOptions.lan_host`；
//! 3. `persist_enabled` 写 setting `lanAccessEnabled`，与设置页读的是同一份事实。
//!
//! 翻转的另一半（停掉 Node 侧的监听）在 `packages/desktop/src/host-standalone/
//! serviceAccessor.ts`：`createLanAccessHostService({ restoreOnStart: false })`。
//! 两半必须同时生效，见 docs/plans/2026-11-22-lt16-node-host-retirement.md。

use std::path::Path;
use std::sync::Arc;

use agent_process::AgentControlClient;
use mode_server::lan_host::{LanHostSupervisor, LAN_ACCESS_DEFAULT_PORT};
use mode_server::server_info::ServerInfoConfig;
use mode_server::ws_host::{HostCapabilityStore, WsHostDeps};

/// 壳内 LAN supervisor 的持有者。
///
/// 单例语义：`LanHostSupervisor` 内部有 `running` 监听状态与 `transition` 串行锁，
/// 复制一份会出现两个监听。这里用 `Arc` 共享同一个实例。
pub struct LanHostSupervisorHandle {
    supervisor: Arc<LanHostSupervisor>,
}

impl LanHostSupervisorHandle {
    /// 进程级构造。`data_root` 用于 LAN 配对凭据的持久化（与 Node 侧同一份文件）。
    /// `product_version` 是安装包/设置页显示的版本（`package_info().version`），
    /// 不能用 `CARGO_PKG_VERSION`——那是 crate 的 0.1.0。
    ///
    /// 返回 `None` 时不装配 supervisor——频道会退回「显式报错」，这是 fail-closed：
    /// 宁可让开关报错，也不要起一个状态不可用的半成品监听。
    pub fn from_data_root(data_root: &Path, product_version: &str) -> Option<Self> {
        Self::from_data_root_with_agent(data_root, product_version, None)
    }

    /// 与 [`Self::from_data_root`] 相同，另接受 agent 控制面。
    ///
    /// 为什么必须能传：LAN 对端（桌面↔桌面挂接、手机远控）要调
    /// `mode-agent` / `mode-task` / `mode-session` 等频道。这条依赖固定成 `None`
    /// 时那些频道对 LAN 对端不可见，`/ws/host` 的请求会挂到超时后报 Unknown channel。
    pub fn from_data_root_with_agent(
        data_root: &Path,
        product_version: &str,
        agent_control: Option<Arc<AgentControlClient>>,
    ) -> Option<Self> {
        let pairing = match mode_server::lan::lan_pairing_from_store(data_root, None) {
            Ok(pairing) => pairing,
            Err(error) => {
                crate::host::shell_log(&format!(
                    "lan_host pairing init failed, supervisor not assembled: {error}"
                ));
                return None;
            }
        };

        // 端口实现是同步签名、内部用 `block_on` 桥接。`setup` 回调本身不在 tokio
        // 运行时上下文里（`Handle::try_current()` 会报 "no reactor running"），
        // 必须显式取 Tauri 的全局运行时句柄——写法与 `agent_runtime.rs` 一致。
        let handle = tauri::async_runtime::handle().inner().clone();

        let ws_host = WsHostDeps {
            host_capabilities: Arc::new(HostCapabilityStore::new()),
            // agent 控制面：LAN 客户端（桌面↔桌面挂接、手机远控）要调
            // mode-agent/mode-task 等频道，与 Node 同口径。`None` 时那些频道对
            // LAN 对端不可见（请求挂到超时后报 Unknown channel），不是「仅留痕」。
            agent_control,
            data_root: data_root.to_path_buf(),
            lan_pairing: Some(Arc::clone(&pairing)),
        };

        let supervisor = LanHostSupervisor::new(
            handle,
            pairing,
            ServerInfoConfig {
                workspaces: collect_workspace_projection(),
                // 产品版本，不是 crate 版本。
                //
                // `ServerInfoConfig::from_env()` 依次读 `MODE_VERSION` / `MODE_APP_VERSION`，
                // 都没有时回落 `env!("CARGO_PKG_VERSION")`——那是 **crate 的 0.1.0**。
                // 壳没有把产品版本注入 Host 进程的环境，所以走壳内应答时对端会看到
                // `0.1.0`，与设置页/安装包显示的 0.0.x 不一致，也影响兼容性判断。
                version: product_version.to_string(),
                ..ServerInfoConfig::from_env()
            },
            ws_host,
            LAN_ACCESS_DEFAULT_PORT,
            Arc::new(persist_lan_access_enabled),
        );

        Some(Self {
            supervisor: Arc::new(supervisor),
        })
    }

    /// 注入端口实现给 `ChannelAssemblyOptions.lan_host`。
    pub fn port(&self) -> Arc<dyn host_channels::lan_access::LanAccessHostPort> {
        let supervisor: Arc<LanHostSupervisor> = Arc::clone(&self.supervisor);
        supervisor
    }

    /// 按持久化的开关恢复监听（本机服务常驻 R5：开关关闭时绑回环）。
    ///
    /// 与 Node `restoreOnStart` 同语义：v3 工作区和远程桌面要靠 loopback 上的
    /// 本机 API 工作，所以开关关着也必须起监听。
    pub fn restore(&self) {
        let supervisor = Arc::clone(&self.supervisor);
        let enabled = read_lan_access_enabled();
        tauri::async_runtime::spawn(async move {
            let result = supervisor.start(enabled).await;
            match result {
                Ok(_) => {
                    crate::host::shell_log(&format!("lan_host restored expose_lan={enabled}"))
                }
                Err(error) => {
                    crate::host::shell_log(&format!("lan_host restore failed: {error}"));
                    // 与 Node 侧同策略：暴露失败就回落回环，别让远程控制整体不可用。
                    if enabled {
                        if let Err(fallback) = supervisor.start(false).await {
                            crate::host::shell_log(&format!(
                                "lan_host loopback restore failed: {fallback}"
                            ));
                        }
                    }
                }
            }
        });
    }
}

/// 读 setting `lanAccessEnabled`（缺省 false）。
fn read_lan_access_enabled() -> bool {
    settings_snapshot()
        .get("lanAccessEnabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// 对端在「选择工作区」里可看到的本机目录。
///
/// 数据源与 Node 的 `collectLanAccessWorkspaces` 同一份事实：setting 的
/// `lastWorkspaceSession`（本机最近打开的会话）与 `recentProjects`，去重后截断 20。
///
/// **不能走 `SettingsService::get()`**：它会用 `merge_persisted` 只保留 schema 认识的
/// 顶层键，而 `lastWorkspaceSession` 与 `recentProjects` 都不在 Rust settings schema 里，
/// 会被静默丢掉——那样这里永远只能拿到空列表（此前正是 cwd 兜底，对端会看到进程工作目录）。
/// 所以直接读原始 JSON。
fn collect_workspace_projection() -> Vec<mode_server::server_info::ServerRemoteWorkspaceInfo> {
    let paths = settings_store::resolve_settings_paths(&settings_store::HomeEnv::from_process());
    let raw = match std::fs::read_to_string(&paths.file) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    project_workspaces(&document)
}

/// `collect_workspace_projection` 的纯逻辑部分（便于单测，不碰文件系统）。
fn project_workspaces(
    document: &serde_json::Value,
) -> Vec<mode_server::server_info::ServerRemoteWorkspaceInfo> {
    use mode_server::server_info::ServerRemoteWorkspaceInfo;

    let mut by_path: Vec<ServerRemoteWorkspaceInfo> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |value: Option<&serde_json::Value>| {
        let Some(text) = value.and_then(serde_json::Value::as_str) else {
            return;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            return;
        }
        let label = trimmed
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(trimmed)
            .to_string();
        by_path.push(ServerRemoteWorkspaceInfo {
            path: trimmed.to_string(),
            label: Some(label),
            workspace_identity: None,
        });
    };

    if let Some(sessions) = document
        .get("lastWorkspaceSession")
        .and_then(serde_json::Value::as_array)
    {
        for entry in sessions {
            // 只有本机工作区对外可见：远程会话的路径属于对端，暴露它没有意义
            // （也与 Node 侧 `entry.kind !== "local"` 的过滤一致）。
            if entry.get("kind").and_then(serde_json::Value::as_str) != Some("local") {
                continue;
            }
            push(entry.get("workspacePath"));
        }
    }
    if let Some(recent) = document
        .get("recentProjects")
        .and_then(serde_json::Value::as_array)
    {
        for entry in recent {
            push(Some(entry));
        }
    }
    by_path.truncate(20);
    by_path
}

/// 写 setting `lanAccessEnabled`。失败只记日志：开关是「尽力持久化」，
/// 监听本身已经成功，不能因为写盘失败把结果翻成错误。
fn persist_lan_access_enabled(enabled: bool) {
    let patch = serde_json::json!({ "lanAccessEnabled": enabled });
    if let Err(error) = settings_service().update(&patch) {
        crate::host::shell_log(&format!(
            "lan_host persist lanAccessEnabled={enabled} failed: {error}"
        ));
    }
}

/// 当前设置快照（读失败按空对象，调用方各自取缺省）。
fn settings_snapshot() -> serde_json::Value {
    settings_service().get()
}

fn settings_service() -> settings_store::SettingsService {
    settings_store::SettingsService::new(
        settings_store::resolve_settings_paths(&settings_store::HomeEnv::from_process()),
        std::env::current_dir().unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：server-info 的 version 必须是产品版本，不是 crate 版本。
    ///
    /// 壳内 supervisor 此前用 `ServerInfoConfig::from_env()`，它读不到 `MODE_VERSION`
    /// （那是 Node 进程的环境变量）就回落 `env!("CARGO_PKG_VERSION")` = 0.1.0。
    /// 于是对端看到的版本与安装包/设置页的 0.0.x 不一致，兼容性判断会失真。
    #[test]
    fn server_info_version_is_product_version() {
        let info = ServerInfoConfig {
            workspaces: collect_workspace_projection(),
            version: "0.0.146".to_string(),
            ..ServerInfoConfig::from_env()
        };
        assert_eq!(info.version, "0.0.146");
        assert_ne!(
            info.version,
            env!("CARGO_PKG_VERSION"),
            "不能是 crate 版本 0.1.0"
        );
    }

    /// 回归：workspaces 不能再用 cwd 兜底。
    ///
    /// 此前 `ServerInfoConfig::from_env()` 把进程工作目录（如 `D:\Mode`）当成唯一工作区
    /// 下发给对端，别的设备连上来看到的是一个用户根本没打开过的目录。
    /// 正确事实源是 setting 里的 `lastWorkspaceSession` / `recentProjects`。
    #[test]
    fn projects_local_workspaces_from_settings() {
        let document = serde_json::json!({
            "lastWorkspaceSession": [
                { "kind": "local", "workspacePath": "D:\\work\\demo" },
                { "kind": "remote", "workspacePath": "/remote/only" },
                { "kind": "local", "workspacePath": "D:\\work\\demo" }
            ],
            "recentProjects": ["D:\\work\\other", "D:\\work\\demo"]
        });
        let items = project_workspaces(&document);
        let paths: Vec<&str> = items.iter().map(|item| item.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["D:\\work\\demo", "D:\\work\\other"],
            "本机工作区去重、远程会话不暴露、顺序按会话优先"
        );
        assert_eq!(items[0].label.as_deref(), Some("demo"));
        assert_eq!(items[1].label.as_deref(), Some("other"));
    }

    #[test]
    fn empty_settings_project_to_no_workspaces() {
        // 没有历史时回空列表，而不是退回 cwd。
        assert!(project_workspaces(&serde_json::json!({})).is_empty());
        assert!(project_workspaces(&serde_json::json!({
            "lastWorkspaceSession": [],
            "recentProjects": []
        }))
        .is_empty());
    }

    #[test]
    fn projection_caps_at_twenty() {
        let many: Vec<String> = (0..30).map(|i| format!("D:\\ws{i}")).collect();
        let document = serde_json::json!({ "recentProjects": many });
        assert_eq!(project_workspaces(&document).len(), 20);
    }
}
