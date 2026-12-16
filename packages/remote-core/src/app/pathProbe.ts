/**
 * 路径探测编排（remote-control-v3 §5.2.1）：把「读 stats → 定性」的重试与超时
 * 收到一处。判定本身是 `domain/pathDiagnostics.ts` 的纯函数；这里只决定时序。
 *
 * 为什么要重试：原生 libwebrtc 与 werift 都可能在选中候选对进入 `getStats()`
 * 之前就打开 DataChannel。单次读取会把 LAN/TURN 通道永久标成 p2p，状态条与
 * 验收（§6.6 走 TURN）就无法用代码自证。
 */
import {
  detectPathMode,
  type PathDiagnostics,
  type StatsReportLike,
} from "../domain/pathDiagnostics.js";

/** 50ms × 5 = 250ms 上限：足够等选中对出现，又不拖慢建链。 */
export const PATH_PROBE_RETRY_COUNT = 5;
export const PATH_PROBE_RETRY_DELAY_MS = 50;
/** 单次 `getStats()` 读取超时。超时按「拿不到」处理，不阻塞建链。 */
export const PATH_PROBE_TIMEOUT_MS = 250;

export interface PathProbeOptions {
  retryCount?: number;
  retryDelayMs?: number;
  /** 单次读取超时；`0` 表示不加超时（测试用）。 */
  readTimeoutMs?: number;
}

/**
 * 带重试的路径探测。
 *
 * 读到 `lan`/`turn` 立即返回（已能定性）；读到 `p2p` 仍继续重试，因为此刻的
 * p2p 也可能只是「选中对尚未就绪」的暂时形状。重试用尽返回最后一次结果；
 * 一次都没读到返回 `undefined`，由调用方按协议档位兜底。
 */
export async function probePathDiagnostics(
  readStats: () => Promise<StatsReportLike | undefined>,
  options: PathProbeOptions = {},
): Promise<PathDiagnostics | undefined> {
  const retryCount = options.retryCount ?? PATH_PROBE_RETRY_COUNT;
  const retryDelayMs = options.retryDelayMs ?? PATH_PROBE_RETRY_DELAY_MS;
  const readTimeoutMs = options.readTimeoutMs ?? PATH_PROBE_TIMEOUT_MS;
  let last: PathDiagnostics | undefined;
  for (let attempt = 0; attempt <= retryCount; attempt += 1) {
    if (attempt > 0) await sleep(retryDelayMs);
    const stats = await readStatsWithTimeout(readStats, readTimeoutMs);
    if (stats === undefined) continue;
    const detected = detectPathMode(stats);
    if (detected === undefined) continue;
    last = detected;
    if (detected.mode !== "p2p") return detected;
  }
  return last;
}

/** 带超时读取 stats；超时与异常都按「拿不到」返回，不向上抛。 */
export async function readStatsWithTimeout(
  read: () => Promise<StatsReportLike | undefined>,
  timeoutMs: number,
): Promise<StatsReportLike | undefined> {
  if (timeoutMs <= 0) return await read().catch(() => undefined);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<undefined>((resolve) => {
    timer = setTimeout(() => resolve(undefined), timeoutMs);
  });
  try {
    return await Promise.race([read().catch(() => undefined), timeout]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
