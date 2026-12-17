import type { ControlFrame } from "../domain/controlFrames.js";
import type { IceServerPayload } from "../domain/controlMessages.js";
import { RemoteError } from "../domain/errors.js";
import type { PathDiagnostics } from "../domain/pathDiagnostics.js";
import type { RemoteSocket } from "./controlTypes.js";
import { probePathDiagnostics } from "./pathProbe.js";
import {
  p2pChannelAsSocket,
  waitForChannel,
  type P2PAdapter,
  type P2PChannel,
  type P2PInitiator,
  type P2PResponder,
} from "./p2p.js";

const DEFAULT_P2P_TIMEOUT_MS = 8000;

/** 单条连接可接收的远端 ICE 候选上限（remote-control-v3 §5.2.2）。 */
export const MAX_REMOTE_ICE_CANDIDATES = 128;

interface P2PNegotiationOptions {
  adapter: P2PAdapter;
  timeoutMs?: number;
  send(frame: { type: ControlFrame["type"]; payload: unknown }): void;
  waitForFrame(
    predicate: (frame: ControlFrame) => boolean,
    timeoutMs: number,
  ): Promise<ControlFrame>;
  onError(error: RemoteError): void;
  /** Host 侧通道就绪通知：由 ControlLink 决定是否挂到会话。 */
  onChannelReady?(connectionId: string): void;
  /** 数据面路径定性结果（建链后异步到达，可能晚于通道挂载）。 */
  onPathDiagnostics?(connectionId: string, diagnostics: PathDiagnostics): void;
  /** 发送看门狗窗口；透传给通道适配器。 */
  sendTimeoutMs?: number;
}

interface PeerEntry {
  channelPromise: Promise<P2PChannel>;
  /** 包装完成的 socket；`channelPromise` 一 resolve 它就绪，供挂载方 await。 */
  socketPromise: Promise<RemoteSocket>;
  peer: P2PResponder;
  socket?: RemoteSocket;
}

/**
 * WebRTC P2P 协商状态机（由 ControlLink 持有）。
 *
 * 与链路拆开的原因：协商涉及 initiator/responder 生命周期、候选缓存与通道挂载，
 * 与 Control 帧路由、Noise 运行时无直接关系；独立后各自可单测。
 */
export class P2PNegotiation {
  private readonly options: P2PNegotiationOptions;
  private initiator: P2PInitiator | null = null;
  private initiatorConnectionId: string | null = null;
  private cancelInitiatorNegotiation: (() => void) | null = null;
  private readonly responders = new Map<string, PeerEntry>();
  private readonly iceServers = new Map<string, IceServerPayload[]>();
  /** 每连接已接收的远端候选数：超出上限按协议错误处理，防止候选洪水。 */
  private readonly candidateCounts = new Map<string, number>();
  /** 已建立/协商中的 P2P 对端，按连接登记，链路关闭时统一释放 ICE。 */
  private readonly peers = new Map<string, { close(): void }>();
  private readonly pathDiagnostics = new Map<string, PathDiagnostics>();

  constructor(options: P2PNegotiationOptions) {
    this.options = options;
  }

  private get timeoutMs(): number {
    return this.options.timeoutMs ?? DEFAULT_P2P_TIMEOUT_MS;
  }

  setIceServers(connectionId: string, servers: IceServerPayload[]): void {
    this.iceServers.set(connectionId, servers);
  }

  /** Host 收到 `p2p.candidate`：优先交给该连接的 responder，否则交给当前 initiator。 */
  handleCandidate(connectionId: string, candidate: string, sdpMid?: string): void {
    const count = (this.candidateCounts.get(connectionId) ?? 0) + 1;
    if (count > MAX_REMOTE_ICE_CANDIDATES) {
      this.options.onError(
        new RemoteError("p2p_candidate_overflow", "P2P 远端候选数量超过上限", {
          retryable: false,
        }),
      );
      this.closePeer(connectionId);
      return;
    }
    this.candidateCounts.set(connectionId, count);
    const entry = this.responders.get(connectionId);
    if (entry) {
      entry.peer.addRemoteCandidate(candidate, sdpMid);
      return;
    }
    if (this.initiatorConnectionId === connectionId) {
      this.initiator?.addRemoteCandidate(candidate, sdpMid);
    }
  }

  /** 取消进行中的 initiator 协商（LAN 直连先成功时）：释放 ICE 并通知对端放弃 p2p。 */
  cancelInitiator(connectionId: string): void {
    if (this.initiatorConnectionId !== connectionId) return;
    this.cancelInitiatorNegotiation?.();
  }

  /** Client 侧：offer → answer → DataChannel；失败/超时返回 undefined 回落 Relay。 */
  negotiateAsInitiator(
    connectionId: string,
    iceServers: IceServerPayload[],
  ): Promise<RemoteSocket | undefined> {
    const initiator = this.options.adapter.createInitiator(iceServers);
    this.initiator = initiator;
    this.initiatorConnectionId = connectionId;
    return new Promise((resolve) => {
      let settled = false;
      let reported = false;
      let timer: NodeJS.Timeout | undefined;
      // 错误上报与「是否已收敛」解耦：协商超时与失败事件可能同一 tick 触发，
      // 但日志必须留下原因（否则只剩一个没有 code 的静默回落）。
      const report = (error: RemoteError): void => {
        if (reported) return;
        reported = true;
        this.options.onError(error);
      };
      // `done` 在 onTransportFailure 之后定义，用提升的占位避免回调同步触发时的 TDZ。
      let done: (socket?: RemoteSocket, reason?: string) => void = () => undefined;
      done = (socket?: RemoteSocket, reason?: string) => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        this.initiator = null;
        this.initiatorConnectionId = null;
        this.cancelInitiatorNegotiation = null;
        unsubscribeFailure?.();
        if (!socket) {
          initiator.close();
          // 显式告诉对端本端放弃了这条连接：否则 Host 要等 `markDirectPending` 的
          // 完整预算（p2p 超时 + connect 超时）才判定失败，期间一直挂着 pending
          // 通道与 ICE 资源。协议早已定义 `p2p.close`，只是此前没有生产方。
          this.sendClose(connectionId, reason ?? "negotiation failed");
        } else {
          this.trackPeer(connectionId, initiator, socket);
          this.probePath(connectionId, initiator);
        }
        resolve(socket);
      };
      this.cancelInitiatorNegotiation = () => done(undefined, "cancelled");
      const unsubscribeFailure = initiator.onTransportFailure?.(() => {
        // 连接状态直接 failed：不必等满 8s 协商超时。
        report(new RemoteError("p2p_failed", "P2P 连接建立失败", { retryable: true }));
        done(undefined, "transport failed");
      });
      timer = setTimeout(() => done(undefined, "negotiation timeout"), this.timeoutMs);
      timer.unref?.();
      initiator.onLocalCandidate((candidate, sdpMid) => {
        this.options.send({
          type: "p2p.candidate",
          payload: {
            connectionId,
            candidate,
            ...(sdpMid !== undefined ? { sdpMid } : {}),
          },
        });
      });
      initiator.onChannel((channel) => {
        clearTimeout(timer);
        done(this.toSocket(connectionId, channel));
      });
      initiator
        .createOffer()
        .then((sdp) => {
          this.options.send({ type: "p2p.offer", payload: { connectionId, sdp } });
          return this.options.waitForFrame(
            (frame) => frame.type === "p2p.answer" && frame.payload.connectionId === connectionId,
            this.timeoutMs,
          );
        })
        .then((answerFrame) => {
          if (settled) return undefined;
          if (answerFrame.type !== "p2p.answer") return undefined;
          return initiator.acceptAnswer(answerFrame.payload.sdp);
        })
        .catch((error: unknown) => {
          report(
            error instanceof RemoteError
              ? error
              : new RemoteError("p2p_failed", "P2P 协商失败", { cause: error }),
          );
          done(undefined, "negotiation error");
        });
    });
  }

  /** Host 侧：接受对端 offer，回 answer，等 DataChannel 打开后挂到会话。 */
  async acceptOffer(connectionId: string, sdp: string): Promise<void> {
    const responder = this.options.adapter.createResponder(this.iceServers.get(connectionId) ?? []);
    const channelPromise = new Promise<P2PChannel>((resolve) => {
      responder.onChannel(resolve);
    });
    // 挂载方等的是「已包装好的 socket」，不是原始通道：若只等 channelPromise，
    // `.then` 可能在下面的 `entry.socket = ...` 之前跑（同一 tick 的微任务顺序），
    // 挂载看到一个空的 socket 就静默放弃，连接永远停在未挂载状态。
    let resolveSocket: (socket: RemoteSocket) => void = () => undefined;
    const socketPromise = new Promise<RemoteSocket>((resolve) => {
      resolveSocket = resolve;
    });
    const entry: PeerEntry = { channelPromise, socketPromise, peer: responder };
    this.responders.set(connectionId, entry);
    const unsubscribeFailure = responder.onTransportFailure?.(() => {
      // 应答期连接就 failed：立即释放，别让 Host 等到协商超时才回落。
      this.responders.delete(connectionId);
      responder.close();
      this.options.onError(
        new RemoteError("p2p_failed", "P2P 应答连接失败", { retryable: true }),
      );
    });
    responder.onLocalCandidate((candidate, sdpMid) => {
      this.options.send({
        type: "p2p.candidate",
        payload: {
          connectionId,
          candidate,
          ...(sdpMid !== undefined ? { sdpMid } : {}),
        },
      });
    });
    try {
      await responder.applyOffer(sdp);
      const answer = await responder.createAnswer();
      this.options.send({ type: "p2p.answer", payload: { connectionId, sdp: answer } });
      const channel = await waitForChannel(channelPromise, this.timeoutMs);
      if (channel) {
        // 通道只包装一次：`attachWhenReady`/`attachTransport` 复用这里的 socket，
        // 否则同一个 DataChannel 会挂两个 onData 订阅（重组跑两遍、看门狗也两份）。
        const socket = this.toSocket(connectionId, channel);
        entry.socket = socket;
        resolveSocket(socket);
        this.options.onChannelReady?.(connectionId);
        this.probePath(connectionId, responder);
      } else {
        // 未在时限内打开通道：释放对端并让本连接回落 Relay。
        this.responders.delete(connectionId);
        responder.close();
      }
    } catch (error) {
      this.responders.delete(connectionId);
      responder.close();
      this.options.onError(
        error instanceof RemoteError
          ? error
          : new RemoteError("p2p_failed", "P2P 应答失败", { cause: error }),
      );
    } finally {
      unsubscribeFailure?.();
    }
  }

  /** 通道打开后挂载数据面；`canAttach` 用于跳过已选路或会话已销毁的情况。 */
  attachWhenReady(
    connectionId: string,
    canAttach: () => boolean,
    attach: (socket: RemoteSocket) => void,
  ): void {
    const entry = this.responders.get(connectionId);
    if (!entry || !canAttach()) return;
    void entry.socketPromise
      .then((socket) => {
        if (!canAttach()) return;
        this.trackPeer(connectionId, entry.peer, socket);
        attach(socket);
      })
      .catch(() => undefined);
  }

  /** 已确定走 p2p 时等待通道并挂载；没有 responder 视为数据面不可用。 */
  async attachTransport(
    connectionId: string,
    canAttach: () => boolean,
    attach: (socket: RemoteSocket) => void,
  ): Promise<void> {
    const entry = this.responders.get(connectionId);
    if (!entry) throw new RemoteError("p2p_required", "连接没有 p2p 通道");
    const socket = await entry.socketPromise;
    if (!canAttach()) return;
    this.trackPeer(connectionId, entry.peer, socket);
    attach(socket);
  }

  close(): void {
    this.cancelInitiatorNegotiation?.();
    this.initiator?.close();
    this.initiator = null;
    this.initiatorConnectionId = null;
    for (const peer of this.peers.values()) peer.close();
    this.peers.clear();
    for (const entry of this.responders.values()) entry.peer.close();
    this.responders.clear();
    this.iceServers.clear();
    this.candidateCounts.clear();
    this.pathDiagnostics.clear();
  }

  /**
   * 通知对端本端放弃该连接（`p2p.close`）。
   *
   * 为什么需要：Host 的 `markDirectPending` 要等「p2p 超时 + connect 超时」的完整预算
   * 才判定失败；没有显式关闭帧，它会在整个预算期内挂着 pending 通道与 ICE 资源。
   * 协议早已定义该帧（`controlPayloads.ts` 的 `parseP2PClose`），此前没有生产方。
   *
   * 失败不抛：关闭通知是尽力而为，链路本身已经在降级路径上。
   */
  private sendClose(connectionId: string, reason: string): void {
    try {
      this.options.send({
        type: "p2p.close",
        payload: { connectionId, reason: reason.slice(0, 256) },
      });
    } catch {
      /* 控制链路已断：对端会走自己的超时，不影响本端继续降级。 */
    }
  }

  /** 通道 → RemoteSocket：分片/重组与发送看门狗都在适配器内统一挂载。 */
  private toSocket(connectionId: string, channel: P2PChannel): RemoteSocket {
    return p2pChannelAsSocket(channel, {
      ...(this.options.sendTimeoutMs !== undefined
        ? { sendTimeoutMs: this.options.sendTimeoutMs }
        : {}),
      onError: (error) =>
        this.options.onError(
          new RemoteError("p2p_channel_invalid", error.message, { retryable: false }),
        ),
    });
  }

  /**
   * 探测路径定性并上报。异步且不阻塞建链：状态条先按协议档位显示，
   * 定性结果到达后再更新（`onPathDiagnostics`）。
   */
  private probePath(connectionId: string, peer: P2PInitiator | P2PResponder): void {
    const readStats = peer.getStats?.bind(peer);
    if (readStats === undefined || this.options.onPathDiagnostics === undefined) return;
    void probePathDiagnostics(async () => await readStats())
      .then((diagnostics) => {
        if (diagnostics === undefined) return;
        this.pathDiagnostics.set(connectionId, diagnostics);
        this.options.onPathDiagnostics?.(connectionId, diagnostics);
      })
      .catch(() => undefined);
  }

  /**
   * 收到对端的 `p2p.close`：释放该连接的 pending 通道与 ICE。
   *
   * 语义是「对端已在选路中放弃 p2p」——本端不该继续等，也不该把它当成错误：
   * 通常紧接着就会收到 `transport.selected: relay`（或本端的失败分支自行降级）。
   */
  handleRemoteClose(connectionId: string): void {
    this.closePeer(connectionId);
    this.iceServers.delete(connectionId);
    this.candidateCounts.delete(connectionId);
  }

  private closePeer(connectionId: string): void {
    const responder = this.responders.get(connectionId);
    if (responder) {
      this.responders.delete(connectionId);
      responder.peer.close();
    }
    const peer = this.peers.get(connectionId);
    if (peer) {
      this.peers.delete(connectionId);
      peer.close();
    }
  }

  /** 登记 P2P 对端并绑定通道生命周期，避免关闭后残留 ICE 套接字。 */
  private trackPeer(connectionId: string, peer: { close(): void }, socket: RemoteSocket): void {
    this.peers.set(connectionId, peer);
    socket.onClose(() => {
      try {
        peer.close();
      } catch {
        // 已关闭的对端重复 close 允许失败。
      }
      if (this.peers.get(connectionId) === peer) this.peers.delete(connectionId);
    });
  }
}
