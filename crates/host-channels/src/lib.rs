//! 壳内频道适配器。
//!
//! 只做「RPC 方法名 + 位置参数」到服务调用的翻译与错误映射；服务本身在各自的 crate 里。
//! 参数形状与 `ProxyChannel` 一致：`arg` 是**位置参数数组**，对象参数以 `Value::Json` 承载。
//!
//! 已适配：`memory`（两个只读方法）、`prompt-attachment-transfer`（本地零拷贝 + 四个 no-op）、
//! `credential`（四个文件方法）、`commands`（6 个命令管理方法）、`skills`（6 个技能方法）、
//! `subagents`（8 个 subagent 管理方法）、`settings-sync`（6 个外部配置同步方法）、
//! `broadcast`（发送 + 5 个 claim 方法 + `onMessage`）、`skill-sync`（5 个归档同步方法）、
//! `git`（18 个仓库操作；提交信息生成依赖 W4）、`git-checkpoint`（4 个 workspace 快照方法）、
//! `plugin-sync`（7 个插件归档同步方法）、`terminal`（profile/会话 5 个方法与 2 个事件）。

mod base64;
mod params;

pub mod attachment_transfer;
pub mod automation_host;
pub mod broadcast;
pub mod client_metadata;
pub mod claude_import;
pub mod claude_import_persist;
pub mod commands;
pub mod conversation_mirror;
pub mod credential;
pub mod file;
pub mod file_watcher;
pub mod git;
pub mod git_checkpoint;
pub mod health;
pub mod hooks;
pub mod lan_access;
pub mod lan_peer_client;
pub mod mcp_sync;
pub mod media_preview;
pub mod assembly;
pub mod memory_channel;
pub mod mode_config_options;
pub mod mode_session;
pub mod mode_task;
pub mod onboarding;
pub mod orcarouter;
pub mod model_selection_port;
pub mod model_selection;
pub mod model_trajectory;
pub mod sessions_observer;
pub mod task_command_queue;
pub mod usage_stats;
pub mod window_controller;
pub mod mode_agent;
pub mod mode_agent_interactions;
pub mod plugin_management;
pub mod plugin_sync;
pub mod provider_settings;
pub mod remote;
pub mod remote_desktop;
pub mod remote_desktop_displays;
pub mod remote_desktop_session;
pub mod remote_lan;
pub mod remote_proxy;
pub mod remote_services;
pub mod remote_transport;
pub mod provider_settings_channel;
pub mod setting;
pub mod settings_sync;
pub mod skill_sync;
pub mod skills;
pub mod subagents;
pub mod system;
pub mod terminal;

pub use attachment_transfer::AttachmentTransferChannel;
pub use broadcast::BroadcastChannel;
pub use client_metadata::{ClientConfigChannel, ClientScenesChannel};
pub use commands::CommandsChannel;
pub use conversation_mirror::ConversationMirrorChannel;
pub use credential::CredentialChannel;
pub use file::FileChannel;
pub use file_watcher::FileWatcherChannel;
pub use git::GitChannel;
pub use git_checkpoint::GitCheckpointChannel;
pub use health::{AgentHealthChannel, DESCRIBE, LIST};
pub use hooks::{HooksChannel, GRANT_WORKSPACE_HOOK_TRUST, HOOKS_CHANNEL, LOAD_HOOKS, SAVE_HOOKS};
pub use lan_access::{LanAccessChannel, LAN_ACCESS_CHANNEL};
pub use mcp_sync::McpSyncChannel;
pub use media_preview::MediaPreviewChannel;
pub use assembly::{
    build_channel, register_service_channels, service_channel_names, ChannelAssemblyOptions,
};
pub use memory_channel::{MemoryChannel, LIST_MEMORIES, READ_MEMORY_FILE};
pub use mode_task::{ModeTaskChannel, MODE_TASK_CHANNEL};
// `mode_session::ModeSessionChannel` 不再导出：壳内实现只覆盖 `readSession`，
// 频道已交由 Node 完整实现（两份 owned 名单均不含它）。模块本身保留，供将来补齐
// 全部 ~20 个命令后再接线——但现在导出会让人误以为它可用。
pub use model_selection::{ModelSelectionChannel, MODEL_SELECTION_CHANNEL};
pub use plugin_management::{PluginManagementChannel, PLUGIN_MANAGEMENT_CHANNEL};
pub use onboarding::{OnboardingRecordChannel, ONBOARDING_RECORD_CHANNEL};
pub use orcarouter::{OrcaRouterChannel, ORCAROUTER_CHANNEL};
pub use window_controller::{WindowControllerChannel, WINDOW_CONTROLLER_CHANNEL};
pub use task_command_queue::{
    CancelResult, EnqueueResult, QueueCommandParams, RuntimeCommand, RuntimeCommandStatus,
    SendExecutor, TaskCommandQueue,
};
pub use usage_stats::{
    channel_with_layer, default_provider_balance, empty_args, GET_PROVIDER_BALANCE_SNAPSHOT,
    USAGE_STATS_CHANNEL, UsageStatsChannel,
};
pub use mode_agent::{
    dynamic_workflow_enabled, ModeAgentChannel, DYNAMIC_WORKFLOW_MODE_ENV,
    MCP_STATUS_MODE_UNSUPPORTED_CODE, MODE_AGENT_CHANNEL, UNSUPPORTED_METHOD_CODE,
};
pub use plugin_sync::PluginSyncChannel;
pub use provider_settings_channel::{ProviderSettingsChannel, PROVIDER_SETTINGS_CHANNEL};
pub use remote::{RemoteChannel, RemoteScopeFactory, RemoteTransportPort, REMOTE_CHANNEL};
pub use remote_lan::LanTransportPort;
pub use remote_proxy::RemoteProxyChannel;
pub use remote_services::RemoteServicesScopeFactory;
pub use remote_transport::RemoteTransportRouter;
pub use remote_desktop::{RemoteDesktopChannel, RemoteDesktopPort, REMOTE_DESKTOP_CHANNEL};
pub use remote_desktop_session::{ConsentResult, ControlledSession, ControlledSessionMachine};
pub use remote_desktop_displays::{
    encoder_capability_from_start_result, load_persisted_encoder_capability,
    persist_encoder_capability, sanitize_local_displays, LocalDisplay,
};
pub use setting::SettingChannel;
pub use settings_sync::SettingsSyncChannel;
pub use skill_sync::SkillSyncChannel;
pub use skills::SkillsChannel;
pub use subagents::SubagentsChannel;
pub use system::SystemChannel;
pub use terminal::TerminalChannel;

pub const MEMORY_CHANNEL: &str = "memory";
pub const BROADCAST_CHANNEL: &str = "broadcast";
pub const ATTACHMENT_TRANSFER_CHANNEL: &str = "prompt-attachment-transfer";
pub const CLIENT_CONFIG_CHANNEL: &str = "client-config";
pub const CLIENT_SCENES_CHANNEL: &str = "client-scenes";
pub const MEDIA_PREVIEW_CHANNEL: &str = "media-preview";
pub const CONVERSATION_MIRROR_CHANNEL: &str = "conversation-mirror";
pub const SETTING_CHANNEL: &str = "setting";
pub const CREDENTIAL_CHANNEL: &str = "credential";
pub const SYSTEM_CHANNEL: &str = "system";
pub const FILE_CHANNEL: &str = "file";
pub const FILE_WATCHER_CHANNEL: &str = "file-watcher";
pub const COMMANDS_CHANNEL: &str = "commands";
pub const SKILLS_CHANNEL: &str = "skills";
pub const SUBAGENTS_CHANNEL: &str = "subagents";
pub const SETTINGS_SYNC_CHANNEL: &str = "settings-sync";
pub const SKILL_SYNC_CHANNEL: &str = "skill-sync";
pub const GIT_CHANNEL: &str = "git";
pub const GIT_CHECKPOINT_CHANNEL: &str = "git-checkpoint";
pub const PLUGIN_SYNC_CHANNEL: &str = "plugin-sync";
pub const TERMINAL_CHANNEL: &str = "terminal";
pub const AGENT_HEALTH_CHANNEL: &str = "agent-health";
pub const MCP_SYNC_CHANNEL: &str = "mcp-sync";
