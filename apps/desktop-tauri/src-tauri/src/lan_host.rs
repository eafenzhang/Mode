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
    ///
    /// 返回 `None` 时不装配 supervisor——频道会退回「显式报错」，这是 fail-closed：
    /// 宁可让开关报错，也不要起一个状态不可用的半成品监听。
    pub fn from_data_root(data_root: &Path) -> Option<Self> {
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
            // agent 控制面：LAN 客户端要能调 mode-agent/mode-task，与 Node 同口径。
            // 壳内目前没有把 AgentControlClient 传到这里，先留 None——
            // 缺它时 LAN 客户端的 agent 频道会「留痕跳过」，管理面不受影响。
            agent_control: None,
            data_root: data_root.to_path_buf(),
            lan_pairing: Some(Arc::clone(&pairing)),
        };

        let supervisor = LanHostSupervisor::new(
            handle,
            pairing,
            ServerInfoConfig::from_env(),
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
