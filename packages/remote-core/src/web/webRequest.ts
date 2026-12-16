/**
 * 浏览器侧账号服务 REST 的统一出口：单次超时 + 幂等 GET 重试。
 *
 * 为什么需要：`docs/specs/remote-control-v3.md` §5.4 要求「所有账号服务 REST 调用必须有
 * 单次超时」且「只对幂等 GET 自动重试一次」。桌面侧早有 `apiFetch.ts` 落地，但浏览器侧
 * (`web/account.ts`、`web/githubLogin.ts`) 一直是裸 `fetch` —— 账号服务不可达时 `/v3`
 * 登录、设备目录、token 刷新会**无限挂起**，界面停在「正在连接」不再推进。
 *
 * 与桌面版的差异（有意为之）：
 * - 不依赖 `node:` 任何模块，只用 `AbortSignal.timeout`（Tauri/Chromium/WebKit 均支持）；
 * - 不引入 `RemoteV3ApiError`（那是 Node 侧类型），错误归一由调用方决定。
 *
 * 只重试 GET 的理由与桌面一致：refresh token 单次消费，POST 超时后重发同一 token 会被
 * 服务端判定为重放并撤销整个 token family；设备注册同理会重复签发凭证。
 */

/** 设备目录 / `auth/me` 这类读接口的单次超时。 */
export const WEB_GET_TIMEOUT_MS = 8_000;
/** 对端 descriptor 交叉校验发生在建连关键路径上，用更短预算。 */
export const WEB_PEER_GET_TIMEOUT_MS = 5_000;
/** 注册/刷新等签发凭证的 POST。 */
export const WEB_MUTATION_TIMEOUT_MS = 15_000;
/** GitHub OAuth / Device Flow 的启动与轮询。 */
export const WEB_POLL_TIMEOUT_MS = 10_000;
const GET_RETRY_DELAY_MS = 250;

interface WebFetchPolicy {
  timeoutMs?: number;
  /** 只有幂等 GET 才传 1；POST 一律 0。 */
  retries?: number;
}

/**
 * 网络层失败才可重试；HTTP 4xx/5xx 不在此重试（由调用方按状态码处理）。
 *
 * `AbortSignal.timeout` 在浏览器抛 `TimeoutError`；主动取消是 `AbortError`，不重试。
 * `fetch failed` 是 Chromium 对网络不可达的通用消息（与 Node 同形，便于两端共用判定）。
 */
function isRetryableFetchError(error: unknown): boolean {
  if (!(error instanceof Error)) return false;
  if (error.name === "TimeoutError") return true;
  if (error.name === "AbortError") return false;
  return error.message === "fetch failed" || error.message === "Load failed";
}

/**
 * 账号服务请求：每次调用都挂超时 signal；`retries > 0` 时对网络/超时错误退避重试。
 *
 * 返回值与原生 `fetch` 一致，调用方照旧读 `response.ok` / `response.json()`。
 */
export async function webRequestFetch(
  fetchImpl: typeof fetch,
  url: string,
  init: RequestInit,
  policy: WebFetchPolicy = {},
): Promise<Response> {
  const timeoutMs = policy.timeoutMs ?? WEB_GET_TIMEOUT_MS;
  const attempts = 1 + (policy.retries ?? 0);
  let lastError: unknown;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      return await fetchImpl(url, { ...init, signal: AbortSignal.timeout(timeoutMs) });
    } catch (error) {
      lastError = error;
      if (attempt + 1 >= attempts || !isRetryableFetchError(error)) throw error;
      await new Promise((resolve) => {
        setTimeout(resolve, GET_RETRY_DELAY_MS * (attempt + 1));
      });
    }
  }
  throw lastError;
}

/** 幂等 GET 便利封装：默认 8s 超时 + 重试一次。 */
export function webGet(
  fetchImpl: typeof fetch,
  url: string,
  init: RequestInit = {},
  policy: WebFetchPolicy = {},
): Promise<Response> {
  return webRequestFetch(fetchImpl, url, { ...init, method: "GET" }, {
    timeoutMs: policy.timeoutMs ?? WEB_GET_TIMEOUT_MS,
    retries: policy.retries ?? 1,
  });
}

/** 会签发/消费凭证的请求：默认 15s 超时，**不重试**。 */
export function webMutate(
  fetchImpl: typeof fetch,
  url: string,
  init: RequestInit,
  policy: WebFetchPolicy = {},
): Promise<Response> {
  return webRequestFetch(fetchImpl, url, init, {
    timeoutMs: policy.timeoutMs ?? WEB_MUTATION_TIMEOUT_MS,
    retries: 0,
  });
}
