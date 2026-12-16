//! Agent 子进程生命周期（W4 最终态第一层）。
//!
//! 负责：拉起 `app-server --stdio` 形态的子进程、把 stdio 接到
//! [`mode_protocol_client::ProtocolClient`]、广播 stderr、优雅关闭（stdin EOF → 等待）
//! 与整树强杀。
//!
//! **不负责**：workspace → 进程注册表、空闲回收、provider 配置同步、`mode-agent`
//! 频道；这些在后续切片里做。当前也不实现 TS 的 stderr drain 窗口与进程树快照清理，
//! 先以「taskkill /T」或 Unix 进程组信号覆盖孤儿风险。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mode_protocol_client::{ClientOptions, ProtocolClient};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;

mod control;
mod cua_operation_tracker;
mod initialize;
mod mcp;
mod plugins;
mod provider_connectivity;
mod official_mcp_auth_headers;
mod provider_runtime_headers;
mod provider_sync;
mod registry;
mod resolve;
mod runtime_preferences;
mod session_events;
mod session_read;
mod session_write;
mod skills;
mod storage;
mod v4;
mod v4_transport;
mod workflows;
mod workspace;
mod workspace_policy;

pub use cua_operation_tracker::CuaOperationTurnTracker;
pub use control::{
    build_grant_params, build_workspace_ref, AgentControlClient, AgentWorkspaceTarget,
    ControlError, GrantTrustReasonCode, GrantTrustResult, LocalRuntimeChildProcesses,
    RuntimePolicy, MODE_AGENT_RUNTIME_UNAVAILABLE_CODE, WORKSPACE_HOOK_TRUST_GRANT_METHOD,
};
pub use initialize::{AgentInitializeResult, MODE_PROTOCOL_NAME, MODE_PROTOCOL_VERSION};
pub use mcp::ListMcpServersOptions;
pub use mode_protocol_client::{ReplyHandle, RequestHandler, RequestReply};
pub use official_mcp_auth_headers::{
    official_mcp_auth_headers_handler, OfficialMcpAuthHeadersFuture,
    OfficialMcpAuthHeadersResolver,
};
pub use agent_protocol::official_mcp_auth::OfficialMcpAuthPortFailureReason;
pub use provider_runtime_headers::{
    provider_runtime_headers_handler, ProviderRuntimeHeadersFuture,
    ProviderRuntimeHeadersResolver,
};
pub use provider_sync::{
    empty_account_provider_config_snapshot, AccountProviderConfigSnapshot,
    MutableAccountProviderConfigSource, ProviderConfigSync, ProviderReadFuture, ProviderSource,
    ProviderSyncOutcome, ProviderSyncStatus, PROVIDER_UPDATE_ACCOUNT_CONFIG_METHOD,
};
pub use registry::{
    AgentRuntimeRegistry, ProcessNotification, RuntimeHealth, RuntimeHealthState, RuntimeIdentity,
    RuntimeRestartListener, RuntimeRestartedEvent, SpecFactory, StorageStartupSnapshot,
    Unsubscribe as RegistryUnsubscribe, WorkspaceTarget,
};
pub use resolve::{
    resolve_agent_command, AgentCommandSource, AgentResolveContext, AgentResolveError,
    ResolvedAgentCommand, RuntimeKind,
};
pub use runtime_preferences::{
    default_runtime_preferences, default_runtime_preferences_handler,
    external_runtime_preferences_handler, respond_session_runtime_preferences,
    runtime_preferences_handler, runtime_preferences_reply, PendingSessionRuntimePreferences,
    RuntimePreferencesResolution,
    SESSION_REQUEST_RUNTIME_PREFERENCES_METHOD,
};
pub use session_events::{SessionSubscription, SESSION_EVENT_NOTIFICATION};
pub use session_read::ListSessionsOptions;
pub use session_write::CreateSessionOptions;
pub use storage::{
    StorageDatabaseKind, StorageStartupGate, StorageStartupPhase, StorageStartupState,
    DEFAULT_FIRST_STATUS_TIMEOUT, STORAGE_STATE_NOTIFICATION,
};
pub use v4::{build_host_hello, validate_client_hello};
pub use v4_transport::{
    ConversationFrameSubscription, SessionsIndexFrameSubscription, V4_LOCAL_CONNECTION_ID,
};
pub use workspace_policy::AppRuntimePreferences;

const STDERR_CHANNEL_CAPACITY: usize = 256;
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// 退出监视轮询间隔。取 250ms：足够让"agent 消失"在日志里落在秒级时间线上，
/// 又不至于因高频系统调用浪费 CPU（`try_wait` 在 Windows 上是 `WaitForSingleObject(0)`）。
const EXIT_WATCH_INTERVAL: Duration = Duration::from_millis(250);

/// Agent 后台 task（stderr 转发、storage 通知、退出监视）的**进程级 runtime**。
///
/// 为什么必须独立于调用方的 runtime：`ModeAgentChannel::call` 为每个请求
/// `std::thread::spawn` + `Builder::new_current_thread()` 建一个**临时** runtime
/// （见 `crates/host-channels/src/mode_agent.rs` 的 "订阅与帧泵自带 current-thread
/// runtime"），请求结束即 drop。若把 `stderr_task`/`storage_task`/`exit_watch_task`
/// 挂在这个临时 runtime 上：
///
/// 1. runtime drop 时这些 task **被静默取消** —— 于是 stderr 转发、退出监视全部失效，
///    agent 消失时 Host 侧一条日志都没有（实测排查多轮的直接原因）；
/// 2. `tokio::process::Child` 的 reaper 依赖 runtime 存活，runtime 销毁后子进程的
///    回收语义一并崩坏，进程可能在无人持有句柄的情况下被系统清理。
///
/// 用一个常驻的 multi-thread runtime 承载，与调用方 runtime 的生死彻底解耦。
fn agent_background_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            // 1 个 worker 足够：只跑 stderr 读、watch channel 和 250ms 轮询。
            .worker_threads(1)
            .thread_name("mode-agent-bg")
            .enable_all()
            .build()
            .expect("agent background runtime")
    })
}

#[derive(Debug, Clone)]
pub struct AgentProcessSpec {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub request_timeout: Duration,
    /// 该入口是否上报 `startup/storageState`；为 true 时 `prepare_storage` 会等待 ready。
    pub supports_storage_startup: bool,
    /// 命令归属的运行时（健康面只读；`resolve_agent_command` 按选中来源填充）。
    /// 直接构造 spec 时是手工指定的命令——按原生二进制口径默认 `Rust`。
    pub runtime: RuntimeKind,
}

impl AgentProcessSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            request_timeout: mode_protocol_client::DEFAULT_REQUEST_TIMEOUT,
            supports_storage_startup: false,
            runtime: RuntimeKind::Rust,
        }
    }
}

#[derive(Debug)]
pub enum AgentProcessError {
    Spawn { command: String, message: String },
}

impl std::fmt::Display for AgentProcessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { command, message } => {
                write!(
                    formatter,
                    "failed to spawn agent process `{command}`: {message}"
                )
            }
        }
    }
}

impl std::error::Error for AgentProcessError {}

impl Drop for AgentProcess {
    /// 归因日志：`AgentProcess` 被 drop 时 `tokio::process::Child` 的 `kill_on_drop`
    /// 会**静默强杀**子进程——agent 侧收不到 EOF，也就不会打印任何退出日志，外部
    /// 只能看到"进程莫名消失 + 调用方报 ClientError::Closed"。这条日志把"引用被谁
    /// 放开"变成可观测事实，否则这类问题只能靠猜。
    fn drop(&mut self) {
        eprintln!(
            "agent-process: dropping process pid={}; child will be killed on drop",
            self.pid
        );
    }
}

pub struct AgentProcess {
    client: ProtocolClient,
    child: Arc<Mutex<Option<Child>>>,
    pid: u32,
    stderr_task: JoinHandle<()>,
    storage_task: JoinHandle<()>,
    storage_gate: Arc<StorageStartupGate>,
    /// 退出监视 task；`shutdown`/`kill` 时会 abort（那些路径自己有归因日志）。
    exit_watch_task: JoinHandle<()>,
}

impl AgentProcess {
    pub fn client(&self) -> &ProtocolClient {
        &self.client
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn storage_gate(&self) -> &Arc<StorageStartupGate> {
        &self.storage_gate
    }

    /// 优雅关闭：关闭写端（对端收到 stdin EOF），最多等 `grace`；超时则整树强杀。
    pub async fn shutdown(&self, grace: Duration) {
        // 归因日志：shutdown 是"优雅关 stdin → 宽限 → 强杀"的唯一入口。此前它完全静默，
        // agent 消失时分不清是这条路径还是别的（实测排查耗费多轮）。
        eprintln!(
            "agent-process: shutdown pid={} grace_ms={}",
            self.pid,
            grace.as_millis()
        );
        self.client.close_write();
        let exited = {
            let mut guard = self.child.lock().await;
            match guard.as_mut() {
                Some(child) => tokio::time::timeout(grace, child.wait()).await.is_ok(),
                None => true,
            }
        };
        if !exited {
            self.kill_tree().await;
        }
        self.stderr_task.abort();
        self.storage_task.abort();
        // 主动关闭路径不产生"unexpectedly exited"噪音：这里已有关闭归因日志。
        self.exit_watch_task.abort();
    }

    /// 立即整树强杀并回收根进程。
    pub async fn kill(&self) {
        self.kill_tree().await;
        self.stderr_task.abort();
        self.storage_task.abort();
    }

    async fn kill_tree(&self) {
        let mut guard = self.child.lock().await;
        let Some(child) = guard.as_mut() else {
            return;
        };
        eprintln!("agent-process: kill_tree pid={} (terminating tree)", self.pid);
        terminate_tree(child, self.pid).await;
        let _ = tokio::time::timeout(KILL_REAP_TIMEOUT, child.wait()).await;
        *guard = None;
    }
}

pub struct SpawnedAgent {
    pub process: AgentProcess,
    pub stderr: broadcast::Receiver<String>,
}

/// spawn 观测日志行（`agent-process: spawn runtime=rust pid=… command=…`）。
/// 纯函数便于锁定 `runtime=` 字段形状（Task 9 健康观测面）。
fn spawn_log_line(runtime: RuntimeKind, pid: u32, command: &str) -> String {
    format!(
        "agent-process: spawn runtime={} pid={pid} command={command}",
        runtime.as_str()
    )
}

/// 拉起 agent 进程并建立协议连接。
///
/// **必须跑在常驻 runtime 上**（`agent_background_runtime`），不能直接 await 在调用方
/// 的 runtime 里：`ModeAgentChannel::call` 等频道入口用
/// `std::thread::spawn` + `Builder::new_current_thread()` 建**请求级临时 runtime**
/// （`crates/host-channels/src/mode_agent.rs`），请求结束即 drop。而
/// `ProtocolClient::connect_with_receiver` 内部用 `tokio::spawn` 起 reader/writer
/// 两个长活 task——它们会绑到那个临时 runtime 上，runtime 销毁时**被静默取消**：
///
/// - writer task 消失 → stdin 写端 drop → agent 收到 EOF → 自行退出（实测 6–9 秒）；
/// - reader task 消失 → 后续响应无人读取，调用方只能拿到 `ClientError::Closed`；
/// - stderr/storage/退出监视 task 一并消失 → 退出原因全都看不到。
///
/// 这解释了一整类现象：agent 启动正常、随后无任何日志地消失、UI 报
/// "Mode Protocol client is closed"。把整段创建过程切到常驻 runtime 后，
/// 这些 task 与调用方请求的生死彻底解耦。
pub async fn spawn(spec: AgentProcessSpec) -> Result<SpawnedAgent, AgentProcessError> {
    let handle = agent_background_runtime().spawn(async move { spawn_inner(spec).await });
    match handle.await {
        Ok(result) => result,
        Err(error) => Err(AgentProcessError::Spawn {
            command: String::new(),
            message: format!("spawn task failed: {error}"),
        }),
    }
}

async fn spawn_inner(spec: AgentProcessSpec) -> Result<SpawnedAgent, AgentProcessError> {
    let mut command = Command::new(&spec.command);
    command
        .args(&spec.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // 子进程意外被丢弃时至少回收根进程；整树清理由 shutdown/kill 负责。
        .kill_on_drop(true);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    configure_platform(&mut command);

    let mut child = command.spawn().map_err(|error| AgentProcessError::Spawn {
        command: spec.command.clone(),
        message: error.to_string(),
    })?;
    let pid = child.id().unwrap_or_default();
    // 观测面（agent-core-parity.md §7）：每次 spawn 记录解析出的 runtime 归属，
    // 与 agent-server 启动日志（`agent runtime=rust`）构成同一条观测链。
    eprintln!("{}", spawn_log_line(spec.runtime, pid, &spec.command));
    // 谁拉起了 agent：启动阶段就 spawn、之后无人使用、进程随后消失——这类问题
    // 只看"spawn 了"无法归因到具体频道/入口。附带一次 backtrace 关键帧，
    // 让日志直接指出调用方（`agent-process` → `host-channels::...` → 频道）。
    if std::env::var_os("MODE_AGENT_SPAWN_BACKTRACE").is_some() {
        eprintln!("agent-process: spawn backtrace:\n{}", std::backtrace::Backtrace::force_capture());
    }
    let stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let (client, mut notifications) = ProtocolClient::connect_with_receiver(
        stdout,
        stdin,
        ClientOptions {
            request_timeout: spec.request_timeout,
        },
    );
    let storage_gate = Arc::new(StorageStartupGate::new(
        spec.supports_storage_startup,
        DEFAULT_FIRST_STATUS_TIMEOUT,
    ));
    let storage_task = {
        let gate = Arc::clone(&storage_gate);
        // 挂常驻 runtime：调用方（频道）的临时 runtime 请求结束即 drop，不能承载长活 task。
        agent_background_runtime().spawn(async move {
            loop {
                match notifications.recv().await {
                    Ok(message) => {
                        if message.get("method").and_then(|value| value.as_str())
                            == Some(STORAGE_STATE_NOTIFICATION)
                        {
                            if let Some(params) = message.get("params") {
                                gate.accept(params);
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    };

    let (stderr_tx, stderr_rx) = broadcast::channel(STDERR_CHANNEL_CAPACITY);
    // 同上：stderr 读取必须活过单个请求的 runtime。
    let stderr_task = agent_background_runtime().spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = stderr_tx.send(line);
        }
    });

    // 退出监视：**这是 Host 唯一可靠得知子进程已死的机制**。
    //
    // 为什么必须有：`AgentProcess` 从不 wait 子进程，stderr 的 EOF 也不可靠——实测
    // agent 进程已死（按 pid 查询 DEAD），但 `stderr_task` 仍阻塞在 `next_line()`，
    // 于是 `stderr_tx` 不 drop、`broadcast` 不关闭，Host 侧**完全感知不到** agent 消失。
    // 外部只看到后续请求报 `ClientError::Closed`（stdout EOF），而退出原因一片空白，
    // 排查时无法区分"对端主动退出"与"被系统杀掉"。
    //
    // 用 `try_wait()` 轮询而不是 `wait()`：`child` 被 `Mutex<Option<Child>>` 持有，
    // 长期占用 `&mut` 会与 `shutdown`/`kill_tree` 冲突；`try_wait` 只需短暂借用。
    let exit_watch_child = Arc::new(Mutex::new(Some(child)));
    let exit_watch = Arc::clone(&exit_watch_child);
    let exit_watch_pid = pid;
    let exit_watch_task = agent_background_runtime().spawn(async move {
        loop {
            tokio::time::sleep(EXIT_WATCH_INTERVAL).await;
            let status = {
                let mut guard = exit_watch.lock().await;
                match guard.as_mut() {
                    Some(child) => child.try_wait().ok().flatten(),
                    // 已被 shutdown/kill_tree 取走：那条路径自己有日志，这里不再重复。
                    None => return,
                }
            };
            if let Some(status) = status {
                eprintln!(
                    "agent-process: pid={exit_watch_pid} exited unexpectedly \
                     (code={:?}, success={}); client will report closed",
                    status.code(),
                    status.success()
                );
                return;
            }
        }
    });

    Ok(SpawnedAgent {
        process: AgentProcess {
            client,
            child: exit_watch_child,
            pid,
            stderr_task,
            storage_task,
            storage_gate,
            exit_watch_task,
        },
        stderr: stderr_rx,
    })
}

/// GUI 壳拉起控制台子程序时不能弹窗；Unix 上让子进程成为进程组组长，便于整组终止。
fn configure_platform(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = command;
    }
}

async fn terminate_tree(child: &mut Child, pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new("taskkill");
        command
            .args([
                "/PID".to_string(),
                pid.to_string(),
                "/T".to_string(),
                "/F".to_string(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .as_std_mut()
            .creation_flags(CREATE_NO_WINDOW);
        let _ = command.status().await;
    }
    #[cfg(unix)]
    {
        // 子进程在 spawn 时是进程组组长（pgid == pid），负 pid 终止整组。
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

/// 测试/诊断用：进程组或任务是否仍在（不暴露给业务）。
#[doc(hidden)]
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("tasklist");
        command
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW);
        match command.output() {
            Ok(output) => String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\"")),
            Err(_) => true,
        }
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_log_line_contains_runtime_kind_pid_and_command() {
        let line = spawn_log_line(RuntimeKind::Rust, 42, "C:/bin/agent-server.exe");
        assert!(line.contains("runtime=rust"), "实际：{line}");
        assert!(line.contains("pid=42"), "实际：{line}");
        assert!(line.contains("agent-server.exe"), "实际：{line}");
        assert!(line.starts_with("agent-process: "), "实际：{line}");

        let node = spawn_log_line(RuntimeKind::Node, 7, "node");
        assert!(node.contains("runtime=node"), "实际：{node}");
    }
}
