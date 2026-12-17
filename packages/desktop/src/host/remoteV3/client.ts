/* eslint-disable max-lines -- Client runtime 聚合注册、刷新、连接与 RPC 超时回退；一条请求的失败/回退路径跨文件会让「何时禁用 P2P」难以审计。 */
import { randomUUID } from "node:crypto";

import {
  ControlLink,
  RemoteError,
  StreamMux,
  type BusinessFrame,
  type DirectAssignment,
  type RemoteConnection,
  type RemoteSocket,
  type RemoteStream,
} from "@mode/remote-core";
import type { ICredentialService } from "@mode/services";
import type {
  RemoteV3DeleteDeviceParams,
  RemoteV3DeviceSummary,
  RemoteV3HttpRequestParams,
  RemoteV3HttpResponse,
  RemoteV3RenameDeviceParams,
  RemoteV3RequestParams,
  RemoteV3RequestResult,
} from "@mode/shared";

import {
  RemoteV3ApiError,
  fetchRemoteV3Peer,
  listRemoteV3Devices,
  refreshRemoteV3Tokens,
  registerRemoteV3OwnedRole,
} from "./api.js";
// 设备改名/撤销单独成文件（api.ts 已到 max-lines 上限，且这两个操作只依赖原生 fetch）。
import { deleteRemoteV3Device, renameRemoteV3Device } from "./deviceAdmin.js";
import {
  clearRemoteV3ClientTokens,
  loadOrCreateRemoteV3ClientProfile,
  rotateRemoteV3ClientIdentity,
  saveRemoteV3ClientTokens,
  verifyOrPinPeer,
  type RemoteV3ClientProfile,
} from "./identity.js";
import { describeFailure, isClientCredentialFailure } from "./clientErrors.js";
import { ConnectionKeepalive } from "./keepalive.js";
import { createWeriftP2PAdapter } from "./p2pWerift.js";
import { connectDirectWebSocket } from "./wsSocket.js";

const CONNECTION_KEEPALIVE_INTERVAL_MS = 20_000;
const CONNECTION_KEEPALIVE_TIMEOUT_MS = 10_000;

export interface RemoteV3ClientRuntimeDeps {
  credentials: ICredentialService;
  fetchImpl?: typeof fetch;
  connectSocket: (url: string) => Promise<RemoteSocket>;
  /** 测试注入点：LAN 直连适配器；缺省使用真实 ws。 */
  connectDirectSocket?: (
    assignment: DirectAssignment,
    connectionId: string,
    address: string,
    timeoutMs?: number,
  ) => Promise<RemoteSocket>;
  getServerUrl: () => string | null;
  getHostAccessToken: () => string | null;
  refreshHostTokens: () => Promise<{ accessToken: string; refreshToken: string }>;
  /** WebRTC P2P 适配器（werift）；提供后连接先协商 p2p，失败回落 Relay。 */
  p2pAdapter?: import("@mode/remote-core").P2PAdapter;
  onTransport?: (transport: import("@mode/remote-core").TransportKind) => void;
  log: (line: string) => void;
}

interface ClientConnection {
  link: ControlLink;
  connection: RemoteConnection;
  mux: StreamMux;
  keepalive: ConnectionKeepalive;
  /** 本次连接实际选中的数据面；RPC 超时时据此判断是否值得禁用 P2P 重试。 */
  readonly transport: string | null;
}

interface PendingRequest {
  hostDeviceId: string;
  resolve: (result: unknown) => void;
  reject: (error: Error) => void;
  timer: NodeJS.Timeout;
}

function isRpcTimeout(error: unknown): boolean {
  return error instanceof Error && error.message === "远程 RPC 超时";
}

/** 本机作为 Client 角色：注册相反角色、缓存 E2EE 连接、执行一次 allowlist RPC。 */
export class RemoteV3ClientRuntime {
  private readonly deps: RemoteV3ClientRuntimeDeps;
  private readonly defaultP2pAdapter = createWeriftP2PAdapter();
  private profile: RemoteV3ClientProfile | null = null;
  private readonly connections = new Map<string, ClientConnection>();
  /**
   * 该 Host 的 P2P 数据面被判定不可用后的**冷却截止时间**（毫秒时间戳）。
   *
   * 为什么不是永久禁用：P2P 判死通常来自一次网络抖动（切换网卡、对端重启），
   * 永久禁用会让该 Host 在进程存续期内一直退化成 LAN/Relay，网络恢复也回不去。
   * 为什么不是「成功一次就清」：真正不通时每次重连都要先等满 8s 协商超时，
   * 相当于把故障放大成每次调用的额外延迟。冷却窗内直接跳过，过期后重新尝试。
   */
  private readonly p2pCooldownUntil = new Map<string, number>();
  private static readonly P2P_COOLDOWN_MS = 60_000;
  private readonly connecting = new Map<string, Promise<ClientConnection>>();
  private readonly pending = new Map<string, PendingRequest>();
  private clientRefreshInFlight: Promise<RemoteV3ClientProfile> | null = null;
  private generation = 0;

  constructor(deps: RemoteV3ClientRuntimeDeps) {
    this.deps = deps;
  }

  async request(params: RemoteV3RequestParams): Promise<RemoteV3RequestResult> {
    try {
      return await this.requestOnce(params);
    } catch (error) {
      if (!isRpcTimeout(error)) throw error;
      const connection = this.connections.get(params.hostDeviceId);
      this.deps.log(
        `remote_v3_rpc_timeout host=${params.hostDeviceId.slice(0, 8)} method=${params.method}` +
          ` path=${typeof params.params?.path === "string" ? params.params.path : "-"}` +
          ` transport=${connection?.transport ?? "none"}`,
      );
      // 缓存的连接可能已经「死而不僵」：对端重启控制链路/更换会话后，旧连接上的帧
      // 发得出去、回不来，表现为所有 RPC 都超时（同一 Peer 用新连接则正常）。
      // 连接缺席时同样重试一次：对端断开通常先触发 onClose 清掉缓存，等我们捕获超时
      // 时已经查不到它——这恰恰是最典型的需要新建连接的情形。
      // 若旧连接走的是 P2P，还顺带在本进程内禁用 P2P，避免又回到同一条不回帧的 DataChannel。
      // 只在「数据面已不可信」时自动重试：连接已被移除（对端断开后的缓存残留）或走 P2P。
      // 连接仍在且是 LAN/Relay 时，超时更可能是对端不响应；自动重试会让非幂等 RPC 重复执行。
      const stale = !connection || connection.transport === "p2p";
      // 但**无论如何先丢弃缓存连接**：否则一次瞬态超时会把后续所有重试永久粘在同一条
      // 死连接上（实测：首条 `/api/server-info` 超时后，再点连接仍复用该 relay 连接
      // 连续超时，重启应用/新建连接才恢复）。丢弃只影响下一次调用，不重放当前 RPC。
      this.resetConnection(params.hostDeviceId, {
        disableP2p: connection?.transport === "p2p",
      });
      if (!stale) throw error;
      this.deps.log(
        `remote_v3_rpc_retry host=${params.hostDeviceId.slice(0, 8)} reason=stale_connection transport=${connection?.transport ?? "none"}`,
      );
      return await this.requestOnce(params);
    }
  }

  private async requestOnce(params: RemoteV3RequestParams): Promise<RemoteV3RequestResult> {
    const { connection } = await this.getConnection(params.hostDeviceId);
    const id = randomUUID();
    const timeoutMs = params.timeoutMs ?? 15_000;
    const result = await new Promise<unknown>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("远程 RPC 超时"));
      }, timeoutMs);
      this.pending.set(id, { hostDeviceId: params.hostDeviceId, resolve, reject, timer });
      connection.send({
        v: 1,
        type: "rpc.request",
        id,
        method: params.method,
        params: params.params ?? {},
      });
    });
    return { result };
  }

  async listHosts(): Promise<RemoteV3DeviceSummary[]> {
    const serverUrl = this.deps.getServerUrl();
    if (!serverUrl) throw new Error("远程控制服务地址未配置");
    let profile = await this.ensureProfile(serverUrl);
    if (!profile.accessToken) throw new Error("Client access token 缺失");
    try {
      const devices = await listRemoteV3Devices({
        serverUrl,
        accessToken: profile.accessToken,
        fetchImpl: this.deps.fetchImpl,
      });
      return devices.filter((device) => device.role === "host");
    } catch (error) {
      if (isClientCredentialFailure(error)) {
        // 凭证被撤销/设备被服务端撤销时，refresh 也必然失败；直接清空 client 令牌重新注册，
        // 服务端允许账号本人用同一身份恢复（无需用户手动退出登录）。
        profile = await this.reRegisterClient(serverUrl, describeFailure(error));
      } else {
        profile = await this.refreshClient(serverUrl, profile);
      }
      if (!profile.accessToken) throw new Error("Client access token 缺失");
      const devices = await listRemoteV3Devices({
        serverUrl,
        accessToken: profile.accessToken,
        fetchImpl: this.deps.fetchImpl,
      });
      return devices.filter((device) => device.role === "host");
    }
  }

  /**
   * 账号级设备操作的公共外壳：取 serverUrl + accessToken → 执行 → 凭证失效时
   * 刷新/重注册后重试一次（与 `listHosts` 同一套恢复语义）。
   */
  private async withClientProfile<T>(
    run: (serverUrl: string, accessToken: string) => Promise<T>,
  ): Promise<T> {
    const serverUrl = this.deps.getServerUrl();
    if (!serverUrl) throw new Error("远程控制服务地址未配置");
    const profile = await this.ensureProfile(serverUrl);
    const accessToken = profile.accessToken;
    if (!accessToken) throw new Error("Client access token 缺失");
    try {
      return await run(serverUrl, accessToken);
    } catch (error) {
      if (isClientCredentialFailure(error)) {
        const next = await this.reRegisterClient(serverUrl, describeFailure(error));
        if (!next.accessToken) throw new Error("Client access token 缺失");
        return await run(serverUrl, next.accessToken);
      }
      const next = await this.refreshClient(serverUrl, profile);
      if (!next.accessToken) throw new Error("Client access token 缺失");
      return await run(serverUrl, next.accessToken);
    }
  }

  async renameDevice(params: RemoteV3RenameDeviceParams): Promise<void> {
    const name = params.name.trim();
    // 与服务端同一约束（1-64 字符），先在本地挡掉一次往返。
    if (name.length === 0 || name.length > 64) {
      throw new Error("设备名称需要 1-64 个字符");
    }
    await this.withClientProfile((serverUrl, accessToken) =>
      renameRemoteV3Device({
        serverUrl,
        accessToken,
        deviceId: params.deviceId,
        name,
        fetchImpl: this.deps.fetchImpl,
      }),
    );
  }

  async deleteDevice(params: RemoteV3DeleteDeviceParams): Promise<void> {
    await this.withClientProfile((serverUrl, accessToken) =>
      deleteRemoteV3Device({
        serverUrl,
        accessToken,
        deviceId: params.deviceId,
        fetchImpl: this.deps.fetchImpl,
      }),
    );
  }

  async httpRequest(params: RemoteV3HttpRequestParams): Promise<RemoteV3HttpResponse> {
    const result = await this.request({
      hostDeviceId: params.hostDeviceId,
      method: "remote.http.request",
      params: {
        method: params.method,
        path: params.path,
        headers: params.headers ?? {},
        ...(params.bodyBase64 ? { bodyBase64: params.bodyBase64 } : {}),
      },
      ...(params.timeoutMs ? { timeoutMs: params.timeoutMs } : {}),
    });
    return result.result as RemoteV3HttpResponse;
  }

  async openStream(
    hostDeviceId: string,
    service: string,
    metadata: Record<string, unknown>,
  ): Promise<RemoteStream> {
    const { mux } = await this.getConnection(hostDeviceId);
    return mux.open(service, metadata);
  }

  /**
   * 当前（或刚建立的）连接实际选中的链路；无连接返回 null。
   *
   * p2p 档位按路径定性细分：选中候选对含 relay 候选时返回 `turn`
   * （remote-control-v3 §5.2.1），探测未完成时仍报 `p2p`。
   */
  getTransport(hostDeviceId: string): "lan" | "p2p" | "turn" | "relay" | null {
    const entry = this.connections.get(hostDeviceId);
    if (!entry) return null;
    if (entry.transport === "p2p") {
      // 只信路径探测结果：TURN 通道的 `transport.selected` 仍是 p2p。
      return entry.connection.pathMode === "turn" ? "turn" : "p2p";
    }
    const transport = entry.transport;
    if (transport === "lan" || transport === "relay" || transport === "turn") {
      return transport;
    }
    return null;
  }

  dispose(): void {
    for (const entry of this.connections.values()) {
      entry.keepalive.stop();
      entry.mux.dispose();
      entry.link.close();
    }
    this.connections.clear();
    this.connecting.clear();
    for (const request of this.pending.values()) {
      clearTimeout(request.timer);
      request.reject(new Error("Client runtime disposed"));
    }
    this.pending.clear();
  }

  /** 账号切换：丢弃内存中的身份与连接，下次请求从凭据服务重新加载。 */
  reset(): void {
    this.dispose();
    this.profile = null;
    this.generation += 1;
  }

  async clearCredentials(): Promise<void> {
    this.dispose();
    this.profile = null;
    this.generation += 1;
    await clearRemoteV3ClientTokens(this.deps.credentials);
  }

  /**
   * 丢弃缓存的连接（可选同时禁用 P2P）；下次 getConnection 会重新建链。
   *
   * P2P 冷却按 `P2P_COOLDOWN_MS` 时间窗过期：降级 Relay 建链成功不会提前清除冷却，
   * 否则连续重连仍会每次多等 8s 协商，旧 Host 还会再次触发残留选路定时器。
   */
  private resetConnection(hostDeviceId: string, options: { disableP2p: boolean }): void {
    if (options.disableP2p) {
      // 冷却而非永久禁用：到点后重新尝试 P2P，网络恢复能自愈（见 p2pCooldownUntil）。
      this.p2pCooldownUntil.set(
        hostDeviceId,
        Date.now() + RemoteV3ClientRuntime.P2P_COOLDOWN_MS,
      );
    }
    const existing = this.connections.get(hostDeviceId);
    if (!existing) return;
    this.connections.delete(hostDeviceId);
    existing.keepalive.stop();
    existing.mux.dispose();
    existing.link.close();
  }

  /** P2P 是否处于冷却期；过期项顺手清理，避免 Map 无界增长。 */
  private isP2pCoolingDown(hostDeviceId: string): boolean {
    const until = this.p2pCooldownUntil.get(hostDeviceId);
    if (until === undefined) return false;
    if (Date.now() >= until) {
      this.p2pCooldownUntil.delete(hostDeviceId);
      return false;
    }
    return true;
  }

  private getConnection(hostDeviceId: string): Promise<ClientConnection> {
    const existing = this.connections.get(hostDeviceId);
    if (existing) return Promise.resolve(existing);
    const inFlight = this.connecting.get(hostDeviceId);
    if (inFlight) return inFlight;
    const promise = this.createConnection(hostDeviceId).finally(() => {
      this.connecting.delete(hostDeviceId);
    });
    this.connecting.set(hostDeviceId, promise);
    return promise;
  }

  private async createConnection(hostDeviceId: string): Promise<ClientConnection> {
    const serverUrl = this.deps.getServerUrl();
    if (!serverUrl) throw new Error("远程控制服务地址未配置");
    const profile = await this.ensureProfile(serverUrl);
    try {
      return await this.startClient(serverUrl, profile, hostDeviceId);
    } catch (error) {
      // 确定性错误（host_offline / device_revoked / identity_mismatch 等）不要刷新
      // 凭据再重试：刷新 token 是单次消费的，重试会白白再等一轮超时并掩盖原始错误码。
      if (error instanceof RemoteError && !error.retryable) throw error;
      const refreshed = await this.refreshClient(serverUrl, profile);
      return await this.startClient(serverUrl, refreshed, hostDeviceId);
    }
  }

  private async ensureProfile(serverUrl: string): Promise<RemoteV3ClientProfile> {
    if (!this.profile) {
      this.profile = await loadOrCreateRemoteV3ClientProfile(this.deps.credentials);
    }
    if (this.profile.accessToken) return this.profile;
    const hostAccessToken = this.deps.getHostAccessToken();
    if (!hostAccessToken) throw new Error("Host 尚未登录，无法注册 Client 角色");
    const base = this.profile;
    const identity = base.identity;
    const generation = this.generation;
    const describe = () => ({
      deviceId: base.deviceId,
      name: "Mode Client",
      role: "client" as const,
      platform: "desktop",
      identityKey: identity.identityKey,
    });
    let registration;
    try {
      registration = await registerRemoteV3OwnedRole({
        serverUrl,
        accessToken: hostAccessToken,
        descriptor: describe(),
        fetchImpl: this.deps.fetchImpl,
      });
    } catch (error) {
      if (error instanceof RemoteV3ApiError && error.status === 409) {
        // deviceId 已不可用（被账号主撤销到无法恢复，或属于其他账号）：换一套 client 身份重试。
        registration = await this.registerWithFreshClientIdentity(serverUrl);
      } else {
        const refreshedHost = await this.deps.refreshHostTokens();
        registration = await registerRemoteV3OwnedRole({
          serverUrl,
          accessToken: refreshedHost.accessToken,
          descriptor: describe(),
          fetchImpl: this.deps.fetchImpl,
        });
      }
    }
    if (generation !== this.generation) {
      throw new Error("Client 身份已切换，请重试");
    }
    await saveRemoteV3ClientTokens(this.deps.credentials, registration);
    this.profile = {
      ...base,
      accessToken: registration.accessToken,
      refreshToken: registration.refreshToken,
    };
    return this.profile;
  }

  /** 清空 client 令牌后重新注册（服务端会把被撤销的同身份设备恢复）。 */
  private async reRegisterClient(
    serverUrl: string,
    reason: string,
  ): Promise<RemoteV3ClientProfile> {
    this.deps.log(`remote_v3_client_reregister reason=${reason}`);
    await clearRemoteV3ClientTokens(this.deps.credentials);
    this.profile = null;
    this.generation += 1;
    const profile = await this.ensureProfile(serverUrl);
    if (!profile.accessToken) throw new Error("Client 重新注册未返回 access token");
    this.profile = profile;
    return profile;
  }

  /** 409（deviceId 被占用/不可恢复）时换 client 身份后只重试一次。 */
  private async registerWithFreshClientIdentity(serverUrl: string) {
    this.deps.log("remote_v3_client_identity_rotated reason=device_conflict");
    await rotateRemoteV3ClientIdentity(this.deps.credentials);
    this.profile = null;
    this.generation += 1;
    const fresh = await loadOrCreateRemoteV3ClientProfile(this.deps.credentials);
    const hostAccessToken = this.deps.getHostAccessToken();
    if (!hostAccessToken) throw new Error("Host 尚未登录，无法注册 Client 角色");
    return registerRemoteV3OwnedRole({
      serverUrl,
      accessToken: hostAccessToken,
      descriptor: {
        deviceId: fresh.deviceId,
        name: "Mode Client",
        role: "client",
        platform: "desktop",
        identityKey: fresh.identity.identityKey,
      },
      fetchImpl: this.deps.fetchImpl,
    });
  }

  /** refresh token 单次使用；并发刷新会被服务端判定为重放并撤销 token family。 */
  private refreshClient(
    serverUrl: string,
    profile: RemoteV3ClientProfile,
  ): Promise<RemoteV3ClientProfile> {
    if (this.clientRefreshInFlight) return this.clientRefreshInFlight;
    const inFlight = this.doRefreshClient(serverUrl, profile);
    this.clientRefreshInFlight = inFlight;
    inFlight.then(
      () => {
        if (this.clientRefreshInFlight === inFlight) this.clientRefreshInFlight = null;
      },
      () => {
        if (this.clientRefreshInFlight === inFlight) this.clientRefreshInFlight = null;
      },
    );
    return inFlight;
  }

  private async doRefreshClient(
    serverUrl: string,
    profile: RemoteV3ClientProfile,
  ): Promise<RemoteV3ClientProfile> {
    if (!profile.refreshToken) throw new Error("Client refresh token 缺失");
    const generation = this.generation;
    const tokens = await refreshRemoteV3Tokens({
      serverUrl,
      deviceId: profile.deviceId,
      refreshToken: profile.refreshToken,
      fetchImpl: this.deps.fetchImpl,
    });
    if (generation !== this.generation) {
      throw new Error("Client 身份已切换，忽略过期刷新结果");
    }
    await saveRemoteV3ClientTokens(this.deps.credentials, tokens);
    const next = { ...profile, accessToken: tokens.accessToken, refreshToken: tokens.refreshToken };
    this.profile = next;
    return next;
  }

  private async startClient(
    serverUrl: string,
    profile: RemoteV3ClientProfile,
    hostDeviceId: string,
  ): Promise<ClientConnection> {
    if (!profile.accessToken) throw new Error("Client access token 缺失");
    const accessToken = profile.accessToken;
    let selectedTransport: string | null = null;
    const p2pOffered = !this.isP2pCoolingDown(hostDeviceId);
    const linkOptions: ConstructorParameters<typeof ControlLink>[0] = {
      role: "client",
      serverUrl,
      deviceId: profile.deviceId,
      accessToken,
      identity: profile.identity,
      connectSocket: this.deps.connectSocket,
      // 冷却期内不传 p2p 即等价于禁用，只走 LAN/Relay；冷却过期后自动恢复尝试。
      ...(p2pOffered
        ? { p2p: { adapter: this.deps.p2pAdapter ?? this.defaultP2pAdapter, timeoutMs: 8000 } }
        : {}),
      onTransport: (transport) => {
        selectedTransport = transport;
        this.deps.onTransport?.(transport);
      },
      onPathDiagnostics: (_connectionId, diagnostics) => {
        // 路径定性晚于选路到达：只更新展示与日志，不改已绑定的数据面。
        // `turn` 只能从这里产生（p2p 档位的子形态，见 remote-control-v3 §5.2.1）。
        this.deps.log(
          `remote_v3_path host=${hostDeviceId.slice(0, 8)} mode=${diagnostics.mode}` +
            ` local=${diagnostics.localCandidateType}/${diagnostics.localAddressScope}` +
            ` remote=${diagnostics.remoteCandidateType}/${diagnostics.remoteAddressScope}` +
            ` rtt_ms=${diagnostics.currentRoundTripTimeMs ?? "-"}`,
        );
      },
      onError: (error) =>
        this.deps.log(`remote_v3_client_error code=${error.code} message=${error.message}`),
      fetchPeer: (deviceId) =>
        fetchRemoteV3Peer({
          serverUrl,
          accessToken: this.profile?.accessToken ?? accessToken,
          deviceId,
          fetchImpl: this.deps.fetchImpl,
        }),
      verifyPeer: (peer) => verifyOrPinPeer(this.deps.credentials, peer),
      openDirectSocket: async (direct, connectionId) => {
        const connectDirect = this.deps.connectDirectSocket ?? connectDirectWebSocket;
        let lastError: unknown = null;
        // 直连只是快路径：给整组地址一个短预算，失败立即回落 Relay，
        // 不能让不可达的 LAN 地址把首连拖到 RPC 超时。
        const deadline = Date.now() + 2_000;
        for (const address of direct.addresses.slice(0, 4)) {
          const remaining = deadline - Date.now();
          if (remaining <= 0) break;
          try {
            return await connectDirect(direct, connectionId, address, Math.min(remaining, 1_500));
          } catch (error) {
            lastError = error;
          }
        }
        throw lastError instanceof Error ? lastError : new Error("没有可用的 LAN 直连地址");
      },
    };
    const link = new ControlLink(linkOptions);
    try {
      await link.start();
      const connection = await link.connect(hostDeviceId);
      // 本次尝试过 P2P 却仍回落到 Relay：进入冷却窗，后续重连直接跳过 8s 协商，
      // 既避免重复等待，也绕开旧版 Host 的 10.5s 选路定时器窗口（LAN 2s + P2P 8s
      // 之后才到 Relay attach 会触发残留定时器把 session 提前 fail）。
      // 冷却按时间窗自然过期；只有真正选中 P2P 才清除（降级 Relay 成功不清理）。
      if (p2pOffered && selectedTransport === "relay") {
        this.p2pCooldownUntil.set(
          hostDeviceId,
          Date.now() + RemoteV3ClientRuntime.P2P_COOLDOWN_MS,
        );
      } else if (selectedTransport === "p2p") {
        this.p2pCooldownUntil.delete(hostDeviceId);
      }
      const mux = new StreamMux({
        send: (frame) => connection.send(frame),
        onStream: () => undefined,
        // 媒体隧道按数据面真实水位丢旧帧（spec: remote-desktop-latency §2.3）。
        getBufferedAmount: () => connection.bufferedAmount,
      });
      const keepalive = new ConnectionKeepalive({
        intervalMs: CONNECTION_KEEPALIVE_INTERVAL_MS,
        timeoutMs: CONNECTION_KEEPALIVE_TIMEOUT_MS,
        sendPing: () => connection.send({ v: 1, type: "ping" }),
        onTimeout: () => {
          if (this.connections.get(hostDeviceId)?.connection !== connection) return;
          this.deps.log(
            `remote_v3_keepalive_timeout host=${hostDeviceId.slice(0, 8)} transport=${selectedTransport ?? "-"}`,
          );
          this.resetConnection(hostDeviceId, { disableP2p: false });
        },
      });
      const entry: ClientConnection = {
        link,
        connection,
        mux,
        keepalive,
        get transport() {
          return selectedTransport;
        },
      };
      this.connections.set(hostDeviceId, entry);
      connection.onFrame((frame) => {
        if (frame.type === "pong") {
          keepalive.notifyPong();
          return;
        }
        if (!mux.handle(frame)) this.dispatch(frame);
      });
      connection.onClose(() => {
        keepalive.stop();
        mux.dispose();
        if (this.connections.get(hostDeviceId) === entry) this.connections.delete(hostDeviceId);
        // 断链后不要等 15s RPC 超时：同设备的在途请求立刻失败，调用方可以马上重试。
        this.rejectPendingForHost(hostDeviceId, new Error("远程连接已断开，请重试"));
      });
      keepalive.start();
      return entry;
    } catch (error) {
      // 已选出 Relay 但 attach/握手阶段失败（旧 Host 定时器或链路抖动）：同样冷却 P2P，
      // 让上层重试直接走 LAN/Relay 快速建链。
      if (p2pOffered && selectedTransport === "relay") {
        this.p2pCooldownUntil.set(
          hostDeviceId,
          Date.now() + RemoteV3ClientRuntime.P2P_COOLDOWN_MS,
        );
      }
      // Control 已握手但 connect 失败时不能把 link 留下：每次重试都会多一条常驻 WS。
      link.close();
      throw error;
    }
  }

  private rejectPendingForHost(hostDeviceId: string, error: Error): void {
    for (const [id, request] of this.pending) {
      if (request.hostDeviceId !== hostDeviceId) continue;
      clearTimeout(request.timer);
      this.pending.delete(id);
      request.reject(error);
    }
  }

  private dispatch(frame: BusinessFrame): void {
    if (frame.type !== "rpc.response" && frame.type !== "rpc.error") return;
    const request = this.pending.get(frame.id);
    if (!request) return;
    clearTimeout(request.timer);
    this.pending.delete(frame.id);
    if (frame.type === "rpc.response") {
      request.resolve(frame.result);
    } else {
      request.reject(new Error(`${frame.code}: ${frame.message}`));
    }
  }
}
