/**
 * 「没有数据」的用量快照形状守卫。
 *
 * 背景（2026-12-16 两次迭代，结论要按最终的来）：
 * 1. 原本 `getAppUsageStats` 没有活跃 workspace client 时抛 `no_active_workspace`，
 *    UI 渲染成「无法读取用量统计。请稍后重试，或检查网络和供应商配置」——误导性错误态。
 * 2. 第一版修法是直接返回空快照，但那会把「用户有历史数据、只是当前没开会话」显示成 0，
 *    等于藏起真实数据（真机实测：库里有 2385 tokens，界面显示 0）。
 * 3. 最终修法是让 `getAppUsageStats` 复用控制面 runtime 去查库
 *    （`resolveGlobalSavedWorkflowCarrier`），**不再**走空快照分支。
 *
 * 所以这个 helper 现在只有在「真的查不到任何数据」的场景才用得上；它仍然值得保留，
 * 因为空快照是手写字面量，schema 加字段时会静默漏填（zod 只在运行时消费处才报，
 * UI 会退化成整块不渲染）。这里直接校验**生产函数**的输出。
 */
import assert from "node:assert/strict";
import test from "node:test";
import { APP_USAGE_RANGES, appUsageSnapshotSchema } from "@mode/shared";

import { emptyAppUsageSnapshot } from "../src/usage-stats/emptyAppUsageSnapshot.js";

test("空用量快照通过 appUsageSnapshotSchema（三个 range 都成立）", () => {
  for (const range of APP_USAGE_RANGES) {
    const parsed = appUsageSnapshotSchema.safeParse(emptyAppUsageSnapshot(range, "Asia/Shanghai"));
    assert.ok(
      parsed.success,
      `range=${range} 的空快照不满足 schema：` +
        (parsed.success ? "" : JSON.stringify(parsed.error.issues)),
    );
  }
});

test("空快照的语义字段是「零」而不是缺省", () => {
  // 「查不到」必须表达成 0/空数组/null，不能是 undefined —— undefined 会被
  // schema 判为缺字段，UI 侧读 `summary.totalTokens` 会拿到 undefined 并渲染成 NaN。
  const parsed = appUsageSnapshotSchema.parse(emptyAppUsageSnapshot("7d", "UTC"));
  assert.equal(parsed.summary.totalTokens, 0);
  assert.equal(parsed.summary.totalSessions, 0);
  assert.equal(parsed.summary.favoriteModel, null);
  assert.deepEqual(parsed.models, []);
  assert.deepEqual(parsed.tools, []);
  assert.deepEqual(parsed.heatmap.weeks, []);
  assert.equal(parsed.heatmap.maxTokens, 0);
});

test("timeZone 缺省回填后仍然通过 schema", () => {
  const fallback = Intl.DateTimeFormat().resolvedOptions().timeZone;
  assert.equal(typeof fallback, "string");
  const parsed = appUsageSnapshotSchema.safeParse(emptyAppUsageSnapshot("all", fallback));
  assert.ok(parsed.success, "本机时区回填后应通过 schema");
});

test("空快照不是「假的成功」：source 标明数据来源，range 原样回填", () => {
  const snapshot = emptyAppUsageSnapshot("30d", "UTC");
  assert.equal(snapshot.source, "agent-db");
  assert.equal(snapshot.range, "30d");
  assert.equal(snapshot.timeZone, "UTC");
  assert.ok(snapshot.generatedAt > 0);
});
