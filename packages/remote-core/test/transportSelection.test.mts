import assert from "node:assert/strict";
import test from "node:test";

import type { ActiveSession } from "../src/app/connectionRuntime.js";
import type { DirectAttachments } from "../src/app/directAttachments.js";
import { applyTransportSelection, markDirectPending } from "../src/app/transportSelection.js";
import type { RemoteError } from "../src/domain/errors.js";

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function fakeActive(failures: RemoteError[]): ActiveSession {
  return {
    connectionId: "conn-1",
    transportSelected: false,
    dataSocket: null,
    session: {
      fail: (error: RemoteError) => failures.push(error),
    },
  } as unknown as ActiveSession;
}

const fakeDirect = {
  remove: () => undefined,
  reject: () => undefined,
} as unknown as DirectAttachments;

test("markDirectPending 重复调用会替换旧定时器，短预算不得提前 fail 已切到 Relay 的会话", async () => {
  const failures: RemoteError[] = [];
  const active = fakeActive(failures);
  markDirectPending(active, 30); // 旧调用：direct 默认 10s 预算（此处缩短为 30ms + 500ms）
  markDirectPending(active, 200); // P2P 场景二次调用：更长预算（200ms + 500ms）

  await sleep(650);
  assert.equal(failures.length, 0, "旧定时器必须被清理，不能在更长预算到达前提前超时");

  await sleep(200);
  assert.equal(failures.length, 1);
  assert.equal(failures[0]?.code, "transport_timeout");
});

test("applyTransportSelection 成功后清理选路定时器且不再超时", async () => {
  const failures: RemoteError[] = [];
  const active = fakeActive(failures);
  markDirectPending(active, 30);
  applyTransportSelection({
    active,
    transport: "relay",
    direct: fakeDirect,
    attachDirect: () => undefined,
    attachRelay: async () => undefined,
    timeoutMs: 100,
  });
  await sleep(650);
  assert.equal(active.transportSelected, true);
  assert.equal(failures.length, 0);
  assert.equal(active.directPendingTimer, undefined);
});
