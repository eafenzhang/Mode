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
