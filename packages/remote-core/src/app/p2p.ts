import type { IceServerPayload } from "../domain/controlMessages.js";
import type { PathDiagnostics, StatsReportLike } from "../domain/pathDiagnostics.js";
import type { RemoteSocket } from "./controlTypes.js";

/**
 * P2P 数据面通道：承载与 LAN direct 完全相同的 `relay` 信封帧（JSON 文本），
 * 因此 runtime 侧复用同一套 attach/解密逻辑。
 */
export interface P2PChannel {
  send(text: string): void;
  onData(callback: (text: string) => void): () => void;
  onClose(callback: (reason: string) => void): () => void;
  close(reason?: string): void;
  /** DataChannel 发送队列水位（字节）；适配器不提供时上层按 0 处理。 */
  readonly bufferedAmount?: number;
}

/**
 * DataChannel 单条消息上限：werift/浏览器协商的 SCTP max-message-size 常见为 64KB。
 * 片段还要再套一层 JSON 字符串（引号/反斜杠转义最坏放大 2 倍），因此按 24KB 原文切分。
 */
const CHUNK_BYTES = 24 * 1024;
const CHUNK_PREFIX = '{"__p2pChunk":1,';

/** 分片重组的有界约束（remote-control-v3 §5.2.2）：超限一律 fail closed。 */
export const P2P_CHUNK_MAX_MESSAGE_BYTES = 4 * 1024 * 1024;
export const P2P_CHUNK_MAX_TOTAL = 0xffff;
export const P2P_CHUNK_MAX_ASSEMBLIES = 8;
export const P2P_CHUNK_ASSEMBLY_TTL_MS = 30_000;

/** 发送看门狗缺省窗口：队列水位在该窗口内未下降即判定对端不 ACK。 */
export const DEFAULT_P2P_SEND_TIMEOUT_MS = 8_000;

/**
 * 看门狗判死时上报的关闭码（应用自定义区间 4000-4999）。
 *
 * 为什么要单独的码：回落 LAN/Relay 时日志只记 `onClose(1000, "p2p send stalled")`
 * 无法区分「对端不 ACK」与「正常关闭」——1000 是正常关闭的通用码，
 * 而这里是个**异常**（半开 DataChannel）。spec §5.2.2 要求该故障可归因。
 */
export const RTC_SEND_TIMEOUT_CLOSE_CODE = 4010;

export interface P2PChannelSocketOptions {
  /** 发送看门狗窗口（毫秒）；缺省 `DEFAULT_P2P_SEND_TIMEOUT_MS`，`0` 表示关闭。 */
  sendTimeoutMs?: number;
  /** 协议违规与通道判定失败的上报口；关闭通道前调用。 */
  onError?: (error: Error) => void;
  /** 时钟注入点，仅测试使用。 */
  now?: () => number;
}

function utf8Bytes(text: string): number {
  let bytes = 0;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (code < 0x80) bytes += 1;
    else if (code < 0x800) bytes += 2;
    else if (code >= 0xd800 && code <= 0xdbff) {
      // 代理对：两个 code unit 合成 4 字节，跳过低位。
      bytes += 4;
      index += 1;
    } else bytes += 3;
  }
  return bytes;
}

/**
 * 业务帧超过单条 DataChannel 上限时按 UTF-8 字节切分，接收端按顺序拼回原文。
 * 同时返回总字节数，供有界检查复用（避免二次遍历）。
 */
function chunkText(text: string): { parts: string[]; bytes: number } {
  const parts: string[] = [];
  let totalBytes = 0;
  let start = 0;
  while (start < text.length) {
    let bytes = 0;
    let end = start;
    while (end < text.length) {
      const code = text.codePointAt(end)!;
      const width = code > 0xffff ? 2 : 1;
      const cost = code <= 0x7f ? 1 : code <= 0x7ff ? 2 : code <= 0xffff ? 3 : 4;
      if (bytes + cost > CHUNK_BYTES) break;
      bytes += cost;
      end += width;
    }
    // 单个码点就超限（不会发生）：至少前进一次，避免死循环。
    if (end === start) end = Math.min(start + 2, text.length);
    parts.push(text.slice(start, end));
    totalBytes += bytes;
    start = end;
  }
  return { parts, bytes: totalBytes };
}

interface PendingAssembly {
  total: number;
  parts: string[];
  next: number;
  /** 累计 UTF-8 字节数：分片到齐前就要有界，不能等 join 后才知道。 */
  bytes: number;
  updatedAt: number;
}

/**
 * DataChannel ↔ `RemoteSocket` 适配：分片/重组 + 发送看门狗。
 *
 * 分片头 `{"__p2pChunk":1,"k":<消息序号>,"i":<index>,"n":<total>,"d":<原文>}`
 * ——`k` 是本端递增的消息序号，旧对端不发送该字段（视为空串）。
 * 重组约束（§5.2.2）：单条 ≤4MiB、分片数 ≤65535、并行 ≤8、30s 淘汰；
 * 分片缺失/乱序时丢弃半条消息，不关闭通道；越界或元数据非法则 fail closed。
 */
export function p2pChannelAsSocket(
  channel: P2PChannel,
  options: P2PChannelSocketOptions = {},
): RemoteSocket {
  const listeners = new Set<(text: string) => void>();
  const now = options.now ?? Date.now;
  const assemblies = new Map<string, PendingAssembly>();
  let sendSequence = 0;
  let closed = false;
  /**
   * 本就绪关闭的关闭码。默认 1000（正常），看门狗/协议违规时改成 1011/4010，
   * 让 `onClose` 的消费方能按码分流，而不是只能读 reason 字符串。
   */
  let closeCode = 1000;

  // 协议违规 fail closed：关闭通道并上报，不把可疑字节投递给业务层。
  const fail = (message: string): void => {
    closeCode = 1011; // 1011 = server error：对端发来了我们不接受的内容
    options.onError?.(new Error(message));
    channel.close(message);
  };

  const prune = (): void => {
    const deadline = now() - P2P_CHUNK_ASSEMBLY_TTL_MS;
    for (const [key, assembly] of assemblies) {
      if (assembly.updatedAt < deadline) assemblies.delete(key);
    }
  };

  const dropAssembly = (key: string): void => {
    assemblies.delete(key);
  };

  const assemble = (text: string): string | undefined => {
    if (!text.startsWith(CHUNK_PREFIX)) return text;
    let frame: { i?: unknown; n?: unknown; d?: unknown; k?: unknown };
    try {
      frame = JSON.parse(text) as { i?: unknown; n?: unknown; d?: unknown; k?: unknown };
    } catch {
      // 前缀巧合但不是合法分片信封：按普通文本投递（兼容测试桩/旧对端）。
      return text;
    }
    if (
      typeof frame.i !== "number" ||
      typeof frame.n !== "number" ||
      typeof frame.d !== "string" ||
      !Number.isInteger(frame.i) ||
      !Number.isInteger(frame.n)
    ) {
      fail("P2P 分片头非法");
      return undefined;
    }
    const key = typeof frame.k === "string" ? frame.k : "";
    if (frame.n < 1 || frame.n > P2P_CHUNK_MAX_TOTAL || frame.i < 0 || frame.i >= frame.n) {
      fail("P2P 分片序号越界");
      return undefined;
    }
    prune();
    let pending = assemblies.get(key);
    if (pending === undefined) {
      if (frame.i !== 0) return undefined; // 首片缺失：等整条重传或下一条消息。
      if (assemblies.size >= P2P_CHUNK_MAX_ASSEMBLIES) {
        fail("P2P 并行重组超过上限");
        return undefined;
      }
      pending = { total: frame.n, parts: [], next: 0, bytes: 0, updatedAt: now() };
      assemblies.set(key, pending);
    }
    if (pending.total !== frame.n || frame.i !== pending.next) {
      // 分片缺失或乱序：丢弃半条消息，不影响后续帧。
      dropAssembly(key);
      if (frame.i !== 0) return undefined;
      pending = { total: frame.n, parts: [], next: 0, bytes: 0, updatedAt: now() };
      assemblies.set(key, pending);
    }
    pending.bytes += utf8Bytes(frame.d);
    if (pending.bytes > P2P_CHUNK_MAX_MESSAGE_BYTES) {
      dropAssembly(key);
      fail("P2P 分片消息超过 4 MiB");
      return undefined;
    }
    pending.parts.push(frame.d);
    pending.next += 1;
    pending.updatedAt = now();
    if (pending.next < pending.total) return undefined;
    const full = pending.parts.join("");
    dropAssembly(key);
    return full;
  };

  channel.onData((text) => {
    const payload = assemble(text);
    if (payload === undefined) return;
    for (const listener of listeners) listener(payload);
  });

  const watchdog = createSendWatchdog(
    channel,
    options.sendTimeoutMs ?? DEFAULT_P2P_SEND_TIMEOUT_MS,
    (code) => {
      closeCode = code;
    },
  );

  return {
    get bufferedAmount() {
      return channel.bufferedAmount ?? 0;
    },
    send: (text) => {
      if (closed) return;
      const { parts, bytes } = chunkText(text);
      if (bytes > P2P_CHUNK_MAX_MESSAGE_BYTES) {
        fail("P2P 待发送消息超过 4 MiB");
        return;
      }
      if (parts.length > P2P_CHUNK_MAX_TOTAL) {
        fail("P2P 待发送分片数超过上限");
        return;
      }
      if (parts.length === 1) {
        channel.send(text);
      } else {
        const key = `${++sendSequence}`;
        parts.forEach((data, index) => {
          channel.send(
            JSON.stringify({ __p2pChunk: 1, k: key, i: index, n: parts.length, d: data }),
          );
        });
      }
      watchdog.arm();
    },
    close: (code, reason) => {
      closed = true;
      channel.close(reason ?? `closed ${code ?? 1000}`);
    },
    onMessage: (callback) => {
      listeners.add(callback);
    },
    onClose: (callback) =>
      channel.onClose((reason) => callback(closeCode, reason ?? "p2p closed")),
  };
}

/**
 * 发送看门狗（remote-control-v3 §5.2.2）：一次发送后队列水位不为 0 即开窗，
 * 窗内**始终没有下降**说明对端不 ACK（半开 DataChannel），关闭通道让上层回落。
 * 不靠 RPC 超时兜底——那会先付出一次完整调用延迟。
 *
 * 三个设计点：
 * - 窗口内重复 send 不重置窗口（媒体帧连续发送会永远推迟判定）；
 * - 只要观察到一次下降就续命，避免持续高水位但仍在排空的误判；
 * - 不注入错误回调，由 `RemoteSocket.onClose` 走既有回落路径。
 */
function createSendWatchdog(
  channel: P2PChannel,
  timeoutMs: number,
  onStall?: (code: number) => void,
): { arm: () => void } {
  if (timeoutMs <= 0) return { arm: () => undefined };
  // 采样间隔必须显著小于窗口：否则窗口结束时一次采样都没有，任何水位变化都观测不到，
  // 正常排空的通道会被误判为停滞（曾用 100ms 下界，60ms 窗口下 100% 误杀）。
  const sampleMs = Math.max(10, Math.min(1_000, Math.floor(timeoutMs / 4)));
  let deadline: ReturnType<typeof setTimeout> | undefined;
  let sampler: ReturnType<typeof setInterval> | undefined;
  let lastBuffered = 0;
  let moved = false;
  const stop = (): void => {
    if (deadline !== undefined) clearTimeout(deadline);
    if (sampler !== undefined) clearInterval(sampler);
    deadline = undefined;
    sampler = undefined;
  };
  const finish = (): void => {
    stop();
    const current = channel.bufferedAmount ?? 0;
    if (current <= 0 || moved) {
      // 已排空，或窗内观察到过下降：传输在动，开下一个窗口。
      if (current > 0) start(current);
      return;
    }
    // 上报专用关闭码：消费方据此区分「对端不 ACK」与「正常关闭」（1000）。
    onStall?.(RTC_SEND_TIMEOUT_CLOSE_CODE);
    channel.close("p2p send stalled");
  };
  const start = (baseline: number): void => {
    lastBuffered = baseline;
    moved = false;
    sampler = setInterval(() => {
      const current = channel.bufferedAmount ?? 0;
      if (current < lastBuffered) moved = true;
      lastBuffered = current;
    }, sampleMs);
    sampler.unref?.();
    deadline = setTimeout(finish, timeoutMs);
    deadline.unref?.();
  };
  return {
    arm: () => {
      if (deadline !== undefined) return; // 窗口已开：不因连续发送而重置
      const buffered = channel.bufferedAmount ?? 0;
      if (buffered <= 0) return;
      start(buffered);
    },
  };
}

/**
 * 建链期与存续期的诊断能力：适配器按自身能力实现，缺省即不支持
 * （`undefined` 表示该后端不提供 stats，调用方按协议档位兜底）。
 */
export interface P2PPeerDiagnostics {
  getStats?(): Promise<StatsReportLike | undefined>;
  /** 连接进入 failed/closed 时回调；协商期用于快速失败。返回取消订阅函数。 */
  onTransportFailure?(handler: (reason: string) => void): () => void;
}

/** 发起方（Client）：先 createOffer，等对端 answer，等 DataChannel 打开。 */
export interface P2PInitiator extends P2PPeerDiagnostics {
  createOffer(): Promise<string>;
  acceptAnswer(sdp: string): Promise<void>;
  onLocalCandidate(callback: (candidate: string, sdpMid?: string) => void): void;
  addRemoteCandidate(candidate: string, sdpMid?: string): void;
  onChannel(callback: (channel: P2PChannel) => void): void;
  close(): void;
}

/** 应答方（Host）：applyOffer → createAnswer，等 DataChannel 打开。 */
export interface P2PResponder extends P2PPeerDiagnostics {
  applyOffer(sdp: string): Promise<void>;
  createAnswer(): Promise<string>;
  onLocalCandidate(callback: (candidate: string, sdpMid?: string) => void): void;
  addRemoteCandidate(candidate: string, sdpMid?: string): void;
  onChannel(callback: (channel: P2PChannel) => void): void;
  close(): void;
}

/** WebRTC 栈适配器：由宿主（Node werift / 浏览器原生）提供，remote-core 不依赖具体实现。 */
export interface P2PAdapter {
  createInitiator(iceServers: IceServerPayload[]): P2PInitiator;
  createResponder(iceServers: IceServerPayload[]): P2PResponder;
}

/** 带 5s 超时等待一个 DataChannel 打开；未打开返回 undefined（调用方回落 Relay）。 */
export function waitForChannel(
  channelPromise: Promise<P2PChannel>,
  timeoutMs: number,
): Promise<P2PChannel | undefined> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(undefined), timeoutMs);
    timer.unref?.();
    channelPromise.then(
      (channel) => {
        clearTimeout(timer);
        resolve(channel);
      },
      () => {
        clearTimeout(timer);
        resolve(undefined);
      },
    );
  });
}

export type { PathDiagnostics };
