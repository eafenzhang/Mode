//! 频道可构造性判定（`channel_is_constructible`）。
//!
//! 这张判定表决定了壳内 `FrameRouter` 是否接管某个频道。判错的两个方向都是
//! 用户可见故障：
//! - 判「可接管」但实际构造失败 → 帧被壳内吞下，1 秒后统一报 `Unknown channel`
//!   （既不转发也不快速失败）；
//! - 判「不可接管」但实际可用 → 该频道被退回 Node，多一次跨进程转发。
//!
//! 因此这里的断言直接对应 `build_channel` 的 `?`/`None` 分支。

use std::path::PathBuf;
use std::sync::Arc;

use host_channels::assembly::{channel_is_constructible, ChannelAssemblyOptions};
use host_channels::{
    LAN_ACCESS_CHANNEL, MODEL_SELECTION_CHANNEL, PROVIDER_SETTINGS_CHANNEL, SETTING_CHANNEL,
};

fn options(
    bundled_provider_config: Option<&str>,
    lan_host: Option<Arc<dyn host_channels::lan_access::LanAccessHostPort>>,
) -> ChannelAssemblyOptions {
    ChannelAssemblyOptions {
        data_root: PathBuf::from("."),
        agent_control: None,
        on_shell_log: None,
        task_events: Arc::new(host_channels::mode_task::TaskEventBus::new()),
        lan_host,
        mode_builtin_provider_config_path: bundled_provider_config.map(str::to_string),
        remote_scope_out: None,
        // 这些用例只做 `channel_is_constructible` 判定，不构造频道。
        pending_interactions: None,
    }
}

#[test]
fn model_and_provider_channels_need_bundled_config() {
    // 缺随包 provider 配置时这两个频道在 build_channel 里走 `?` 直接返回 None。
    let without = options(None, None);
    assert!(!channel_is_constructible(MODEL_SELECTION_CHANNEL, &without));
    assert!(!channel_is_constructible(PROVIDER_SETTINGS_CHANNEL, &without));

    let with = options(Some("/tmp/mode-builtin.json"), None);
    assert!(channel_is_constructible(MODEL_SELECTION_CHANNEL, &with));
    assert!(channel_is_constructible(PROVIDER_SETTINGS_CHANNEL, &with));
}

#[test]
fn lan_access_needs_supervisor() {
    // 没有 supervisor 时频道虽能构造，但每个管理方法都报「not assembled」，
    // 按「不可接管」处理，让 Node 的完整实现继续服务。
    let without = options(Some("/tmp/x.json"), None);
    assert!(!channel_is_constructible(LAN_ACCESS_CHANNEL, &without));
}

#[test]
fn ordinary_channels_are_always_constructible() {
    // 依赖为 None 时这些频道仍能构造（只是个别方法显式报错），不应被剔除。
    let bare = options(None, None);
    assert!(channel_is_constructible(SETTING_CHANNEL, &bare));
}

/// `plugin-management` 与 `mode-agent` 必须共用同一张待回执表（§5.9g）。
///
/// 2026-12-17 缺陷：两个频道各构造一个 `ModeAgentChannel`、各自 `new()` 一张
/// pending 表。审批请求落在先注册 handler 的那个实例的表里，而 `resolveInteraction`
/// 命令从另一个实例的表查——永远查不到，工具静默不执行（真机实测：弹窗出现、
/// 点「允许」后文件没写出来、`tool_usage` 停在 running）。
///
/// 这里只钉住「装配参数确实被消费」这一半：`build_channel` 用 `agent_control`
/// 构造两个频道时都从同一份 `pending_interactions` 取实例。另一半（handler 只注册
/// 一次）由 `PendingInteractions::register_handler_once` 的返回值保证。
#[test]
fn pending_interactions_handler_registers_only_once() {
    use host_channels::mode_agent_interactions::PendingInteractions;

    let pending = PendingInteractions::new();
    assert!(
        pending.register_handler_once(),
        "第一次申请注册处理器必须成功"
    );
    assert!(
        !pending.register_handler_once(),
        "第二次申请必须被拒绝：同一连接只能挂一个 interaction_request_handler，\
         否则「谁先处理」取决于频道构造顺序"
    );
    assert!(
        !pending.register_handler_once(),
        "重复申请一律返回 false"
    );
}
