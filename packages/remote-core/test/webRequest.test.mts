/**
 * 浏览器侧账号 REST 的超时与重试（remote-control-v3 §5.4）。
 *
 * 为什么需要这一组：`web/account.ts` 与 `web/githubLogin.ts` 此前是裸 `fetch`，
 * 账号服务不可达时 `/v3` 登录与设备目录会**无限挂起**（桌面侧早有 apiFetch 落地，
 * 浏览器侧没有）。这里的断言直接对应两条硬约束：
 * 1. 每次调用都带超时 signal；
 * 2. 只有幂等 GET 重试，签发凭证的 POST 绝不重试（refresh token 单次消费）。
 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  WEB_GET_TIMEOUT_MS,
  WEB_MUTATION_TIMEOUT_MS,
  webGet,
  webMutate,
  webRequestFetch,
} from "../src/web/webRequest.js";

/** 记录每次调用收到的 init，便于断言 signal 与重试次数。 */
function recordingFetch(
  behavior: (attempt: number) => "ok" | "timeout" | "network" | "http500",
): { fetchImpl: typeof fetch; calls: Array<{ url: string; init: RequestInit; attempt: number }> } {
  const calls: Array<{ url: string; init: RequestInit; attempt: number }> = [];
  const fetchImpl = (async (url: string | URL | Request, init?: RequestInit) => {
    const attempt = calls.length;
    calls.push({ url: String(url), init: init ?? {}, attempt });
    const mode = behavior(attempt);
    if (mode === "ok") return new Response(JSON.stringify({ ok: true }), { status: 200 });
    if (mode === "http500") return new Response("boom", { status: 500 });
    if (mode === "network") throw new TypeError("fetch failed");
    // 模拟 AbortSignal.timeout 触发的 TimeoutError。
    const error = new Error("The operation timed out.");
    error.name = "TimeoutError";
    throw error;
  }) as typeof fetch;
  return { fetchImpl, calls };
}

test("每次调用都挂超时 signal", async () => {
  const { fetchImpl, calls } = recordingFetch(() => "ok");
  await webGet(fetchImpl, "https://example.test/api/v1/devices");
  assert.equal(calls.length, 1);
  assert.ok(calls[0]!.init.signal instanceof AbortSignal, "必须带 AbortSignal");
});

test("TimeError / 网络错误在 GET 上重试一次后成功", async () => {
  const { fetchImpl, calls } = recordingFetch((attempt) => (attempt === 0 ? "timeout" : "ok"));
  const response = await webGet(fetchImpl, "https://example.test/api/v1/devices");
  assert.equal(response.status, 200);
  assert.equal(calls.length, 2, "超时后应重试一次");
});

test("网络错误（fetch failed）同样可重试", async () => {
  const { fetchImpl, calls } = recordingFetch((attempt) => (attempt === 0 ? "network" : "ok"));
  const response = await webGet(fetchImpl, "https://example.test/api/v1/devices");
  assert.equal(response.status, 200);
  assert.equal(calls.length, 2);
});

test("HTTP 500 不重试（交给调用方按状态码处理）", async () => {
  const { fetchImpl, calls } = recordingFetch(() => "http500");
  const response = await webGet(fetchImpl, "https://example.test/api/v1/devices");
  assert.equal(response.status, 500);
  assert.equal(calls.length, 1, "4xx/5xx 不是网络层失败，不重试");
});

test("重试两次仍失败则抛出原始错误", async () => {
  const { fetchImpl, calls } = recordingFetch(() => "timeout");
  await assert.rejects(
    () => webGet(fetchImpl, "https://example.test/api/v1/devices"),
    (error: unknown) => error instanceof Error && error.name === "TimeoutError",
  );
  assert.equal(calls.length, 2, "只重试一次");
});

test("webMutate 绝不重试（refresh token 单次消费）", async () => {
  const { fetchImpl, calls } = recordingFetch(() => "timeout");
  await assert.rejects(() =>
    webMutate(fetchImpl, "https://example.test/api/v1/devices/refresh", { method: "POST" }),
  );
  assert.equal(calls.length, 1, "签发凭证的 POST 超时后重发会被判重放");
});

test("显式 retries:0 时 GET 也不重试", async () => {
  const { fetchImpl, calls } = recordingFetch(() => "timeout");
  await assert.rejects(() =>
    webRequestFetch(fetchImpl, "https://example.test/x", { method: "GET" }, { retries: 0 }),
  );
  assert.equal(calls.length, 1);
});

test("超时预算取自 policy（默认 GET 8s / POST 15s）", () => {
  // 常量本身就是契约：spec §5.4 的「幂等 GET 8s、签发 POST 15s」。
  assert.equal(WEB_GET_TIMEOUT_MS, 8_000);
  assert.equal(WEB_MUTATION_TIMEOUT_MS, 15_000);
});
