/**
 * Client 侧数据面选路（remote-control-v3 §5.2）。
 *
 * 桌面运行时的顺序是 `lan -> p2p -> relay`：直连是纯 WS，`bufferedAmount`
 * 真实反映内核缓冲、没有 DTLS/SCTP 拥塞窗口，媒体隧道走它更稳。浏览器侧顺序相反
 * （`web/dataPlane.ts`），差异是产品语义，见 spec §5.2。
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
  openDirectSocket?: (direct: NonNullable<ConnectAcceptedPayload["direct"]>, connectionId: string) => Promise<RemoteSocket>;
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
  const directSocket = await tryOpenDirectSocket({
    direct: accepted.direct,
    connectionId,
    ...(options.openDirectSocket ? { open: options.openDirectSocket } : {}),
    ...(options.onError ? { onError: options.onError } : {}),
  });
  if (directSocket) return { socket: directSocket, transport: "lan" };
  if (p2p && accepted.p2pPreferred) {
    const p2pSocket = await p2p.negotiateAsInitiator(connectionId, accepted.iceServers ?? []);
    if (p2pSocket) return { socket: p2pSocket, transport: "p2p" };
  }
  return { transport: "relay" };
}
