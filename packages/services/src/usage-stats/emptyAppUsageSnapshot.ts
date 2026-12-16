/**
 * 「还没有数据」的用量快照（空快照）。
 *
 * 使用者：`modeAgentService.getAppUsageStats`——没有活跃 workspace client 时，
 * 用量**查不到**，但那不等于**查询失败**。返回结构完整的空快照，让 UI 走
 * `settings.usage.emptyTitle` 空态，而不是把 `no_active_workspace` 渲染成
 * 「检查网络和供应商配置」的误导性错误（2026-12-16 实测缺陷）。
 *
 * 形状必须满足 `appUsageSnapshotSchema`（`packages/shared/src/usage-stats.ts`）：
 * 数组为空、计数为 0、可空统计为 `null` —— 与服务端「无记录」时的输出一致。
 * 形状由 `packages/services/test/usage-empty-snapshot.test.ts` 直接用 schema 校验。
 */
import type { AppUsageRange, AppUsageSnapshot } from "@mode/shared";

export function emptyAppUsageSnapshot(range: AppUsageRange, timeZone: string): AppUsageSnapshot {
  return {
    range,
    generatedAt: Date.now(),
    timeZone,
    source: "agent-db",
    summary: {
      totalTokens: 0,
      inputTokens: 0,
      outputTokens: 0,
      reasoningTokens: 0,
      cacheCreationTokens: 0,
      cacheReadTokens: 0,
      cacheHitRate: 0,
      totalSessions: 0,
      totalTurns: 0,
      toolCallCount: 0,
      toolErrorRate: 0,
      modelErrorRate: 0,
      avgTimeToFirstTokenMs: null,
      avgTurnDurationMs: null,
      activeDays: 0,
      currentStreakDays: 0,
      longestSessionMs: 0,
      longestStreakDays: 0,
      peakDayTokens: 0,
      favoriteModel: null,
    },
    heatmap: { startDate: null, endDate: null, maxTokens: 0, weeks: [] },
    dailyModelUsage: [],
    models: [],
    tools: [],
  };
}
