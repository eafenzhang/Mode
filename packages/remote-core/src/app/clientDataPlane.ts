/**
 * Client 侧数据面选路（remote-control-v3 §5.2）。
 *
 * 桌面运行时优先 `lan -> p2p -> relay`：直连是纯 WS，`bufferedAmount`
 * 真实反映内核缓冲、没有 DTLS/SCTP 拥塞窗口，媒体隧道走它更稳。浏览器侧顺序相反
 * （`web/dataPlane.ts`），差异是产品语义，见 spec §5.2。
 *
 * LAN 直接尝试与 P2P 协商**并发启动**（仍保持 LAN 优先）：LAN 成功即取消 P2P；
 * 串行等待会把回落 Relay 的耗时拉到 LAN 2s + P2P 8s，既拖慢首连，也会越过 Host
 * 的选路等待预算（旧版 Host 的 10s 残留定时器会直接把 session fail 掉）。
 *
 * 从 `controlLink.ts` 拆出的原因：链路文件已到架构行数上限，而这里是可以用测试
 * 桩替换的纯选路逻辑，与 Control 帧路由无关。
 */
import type { ConnectAcceptedPayload } from "../domain/controlFrames.js";
import type { RemoteError } from "../domain/errors.js";
import { tryOpenDirectSocket } from "./directAttachments.js";
import type { RemoteSocket } from "./controlTypes.js";
import type { P2PNegotiation } from "./p2pNegotiation.js";

type ClientTransport = "lan" | "p2p" | "relay";

interface ClientDataPlaneSelection {
  socket?: RemoteSocket;
  transport: ClientTransport;
}

interface ClientDataPlaneOptions {
  accepted: ConnectAcceptedPayload;
  p2p: P2PNegotiation | null;
  openDirectSocket?: (
    direct: NonNullable<ConnectAcceptedPayload["direct"]>,
    connectionId: string,
  ) => Promise<RemoteSocket>;
  onError?: (error: RemoteError) => void;
}

/**
 * 选路只决定「用哪条数据面」，不 attach、不发帧：attach 由调用方按会话状态执行，
 * 避免选路与运行时状态互相耦合。
 */
export async function selectClientDataPlane(
  options: ClientDataPlaneOptions,
): Promise<ClientDataPlaneSelection> {
  const { accepted, p2p } = options;
  const connectionId = accepted.connectionId;
  const directPromise = tryOpenDirectSocket({
    direct: accepted.direct,
    connectionId,
    ...(options.openDirectSocket ? { open: options.openDirectSocket } : {}),
    ...(options.onError ? { onError: options.onError } : {}),
  });
  const p2pPromise =
    p2p && accepted.p2pPreferred
      ? p2p.negotiateAsInitiator(connectionId, accepted.iceServers ?? [])
      : null;
  const directSocket = await directPromise;
  if (directSocket) {
    if (p2pPromise) {
      p2p?.cancelInitiator?.(connectionId);
      // P2P 若已先一步打开通道，也要关闭它，避免 LAN 选中后残留 ICE/通道资源。
      void p2pPromise
        .then((socket) => {
          socket?.close(1000, "lan selected");
        })
        .catch(() => undefined);
    }
    return { socket: directSocket, transport: "lan" };
  }
  if (p2pPromise) {
    const p2pSocket = await p2pPromise;
    if (p2pSocket) return { socket: p2pSocket, transport: "p2p" };
  }
  return { transport: "relay" };
}
