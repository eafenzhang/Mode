//! Git CLI 基础层：命令执行、环境探测与输出解析。
//!
//! 真源：`packages/services/src/git/config.ts`、`providers/*`、`repo/gitCliHelpers.ts`、
//! `repo/gitCliTypes.ts`。`git` 与 `git-checkpoint` 两个频道共用本 crate；
//! 行为契约与已知差异见 `docs/specs/git-cli.md`。

mod command;
mod config;
mod environment;
mod helpers;
mod types;

/// 桌面壳拉起 `git.exe` 时不能弹控制台窗口。
///
/// `git.exe` 是**控制台子系统程序**，而壳是 GUI 进程：直接 spawn 会让 Windows
/// 为它新建一个控制台——表现就是启动/切换工作区时「命令行窗口一闪而过」。
/// 与 `sidecar-host`、`agent-process`、`agent-tools` 的既有做法同口径。
///
/// 注意只设 `Stdio::null()/piped()` 不够：那只重定向流，仍会分配控制台。
pub(crate) fn without_console_window(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

pub use command::{GitCommandExecutionOptions, GitCommandExecutionResult, GitCommandProvider};
pub use config::{
    git_binary_candidates, git_command_env, git_null_device_path, is_path_in_workspace_scope,
    normalize_git_path, normalize_workspace_in_repo_path, to_workspace_relative_git_path,
    DEFAULT_GIT_COMMAND_TIMEOUT_MS, DEFAULT_GIT_DIFF_BYTES, DEFAULT_GIT_DIFF_TIMEOUT_MS,
    DEFAULT_GIT_DISCOVERY_TIMEOUT_MS, DEFAULT_GIT_OUTPUT_BYTES, DEFAULT_GIT_PUSH_OUTPUT_BYTES,
    DEFAULT_GIT_PUSH_TIMEOUT_MS, GIT_UNTRACKED_STAT_CHUNK_BYTES, GIT_UNTRACKED_STAT_CONCURRENCY,
    GIT_UNTRACKED_STAT_MAX_BYTES,
};
pub use environment::GitEnvironmentProvider;
pub use helpers::{
    build_untracked_stats, build_untracked_text_diff_result, ensure_git_command_succeeded,
    ensure_repository_available, file_exists, infer_kind_from_numstat,
    is_missing_working_directory_result, is_not_repository_result, normalize_input_path,
    parse_git_branch_mutation_issues, parse_git_config_value, parse_numstat,
    parse_status_porcelain, to_diff_result, to_invalid_branch_name_issue, to_result_message,
    GitConfigValue, ParsedStatus,
};
pub use types::{
    create_empty_summary, GitBranchMutationIssue, GitChangeKind, GitDiffAvailability,
    GitDiffResult, GitHeadRefType, GitLineStat, GitRepositoryAutoRefreshWatchPath,
    GitRepositorySummary, GitResolvedRepository, GitStatusEntry, GitStatusSnapshot,
};
