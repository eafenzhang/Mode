/**
 * 真 `IServiceAccessor` 的装配（M3 Task 2 · Step 2）：把 `packages/services` 的**公共入口**
 * （`@mode/services/node` 的 `createLocalServices`）在无 Electron 的 sidecar 进程里跑起来，
 * 并把服务**逐频道**交给 `ChannelServer` —— 每个频道都先过一次派发守卫（`channelGuard.ts`）。
 *
 * ## 为什么走 `createLocalServices` 而不是逐个 `createXxxService`
 *
 * 45 个服务各有自己的构造参数与相互依赖（设置权威、凭据、网络 transport、任务索引 repo …），
 * 手写装配等于把 `packages/services` 的装配知识抄一份到本包——**那份抄写就是漂移源**，
 * 而且违反「不 deep import」的约束（逐个 import 必然牵到 `#src/...` 内部路径）。
 * 用公共入口一次装配，服务之间的依赖关系由它自己的作者维护。
 *
 * ## 为什么用「守卫版 `IChannelServer`」而不是直接暴露
 *
 * `ServiceCollection.exposeOnChannelServer(server, overrides)` 是**唯一**的服务面出口，
 * 它内部对每个服务调 `ProxyChannel.fromService(...)` 再 `registerChannel`。真服务面里
 * `ProxyChannel.listen` 对未知事件名会抛（见 `channelGuard.ts`），而
 * `ChannelServer.onEventListen` 没有 try/catch —— 所以守卫必须装在
 * **`registerChannel` 这个唯一入口**上：传一个包装过的 `IChannelServer` 进去，
 * 每个频道在进真服务器之前被包一层，一次覆盖全部服务（不是逐个打补丁）。
 *
 * ## 与 Electron Host 的装配差异（登记，不藏）
 *
 * Electron Host 在 app 层还传了 `overrides`（窗口级包装）以及 `parentPort`、`settingService`、
 * `hostApiNetworkTransport` 等注入点。本任务只做**服务面本身**：窗口模型、跨窗口广播、
 * 手机远控是 Task 3/4 的范围。缺省注入下这些能力各自表现为「不可用/空操作」，
 * 而不是静默走另一条路径（例如 `parentPort` 传 null 时广播为空操作）。
 */
import { dirname, join, resolve } from "node:path";
import { randomUUID } from "node:crypto";
import { fileURLToPath } from "node:url";
import { existsSync } from "node:fs";

import type { IChannelServer, IServerChannel } from "@mode/rpc";
import { isRemoteWorkspaceIdentity } from "@mode/shared";
import type {
  AutomationRuntime,
  BotRemoteWorkspaceTransport,
  BotRemoteWorkspaceTransportTarget,
} from "@mode/services/node";

import { DispatchGuards } from "./channelGuard.js";
import { createRendererConnectionScope } from "./rendererConnectionScope.js";
import { resolveRemoteAssetDirs } from "./remoteAssets.js";
import { applyHostResourcesPath } from "./runtimeResources.js";
import { resolveWebStaticRoot } from "./webAssets.js";
import { createWindowHostControllerRuntime } from "./windowController/windowHostControllerService.js";
import { collectLanAccessWorkspaces } from "../host/lanWorkspaceList.js";
import type { ScopedAttachmentRegistry } from "./scopedAttachments.js";

const here = dirname(fileURLToPath(import.meta.url));

/**
 * 仓库根（源码形态）。打包形态下这个相对路径**不存在**——那时靠
 * `MODE_BUILTIN_PROVIDER_CONFIG_FILE` 或 `MODE_HOST_RESOURCES_DIR` 指定（见 `resolveBuiltinProviderConfig`）。
 */
const repoRoot = resolve(here, "../../../..");

/** 已登记的仓库既有覆写名（`.env.example` 与 `docs/specs/tauri-agent-runtime.md` 都写着它）。 */
export const BUILTIN_PROVIDER_CONFIG_FILE_ENV = "MODE_BUILTIN_PROVIDER_CONFIG_FILE";

/** 打包形态的资源目录（壳负责设置；Task 5 定落点）。 */
export const HOST_RESOURCES_DIR_ENV = "MODE_HOST_RESOURCES_DIR";

export interface BuiltinProviderConfigResolution {
  path: string;
  /** 命中来源：显式覆写 / 资源目录 / 仓库相对。 */
  source: "env" | "resources" | "repo";
  exists: boolean;
}

/**
 * 解析 Mode Built-in Provider Config 的物理路径。
 *
 * 顺序与仓库既有实现的**语义**一致（显式覆写优先 → 打包资源目录 → 开发态仓库相对），
 * 但**不 import** `packages/desktop/src/main/desktopProviderConfig.ts`：那份实现 import 了
 * `electron`，在 sidecar 里不可用（本包存在的理由之一就是「无 Electron」）。
 * 命中来源要一起报出来——三个候选都可能给出一个「看起来对」的路径，只有来源能定位配置错误。
 */
export function resolveBuiltinProviderConfig(
  env: NodeJS.ProcessEnv = process.env,
): BuiltinProviderConfigResolution {
  const relative = join("config", "provider", "mode-builtin.json");
  const explicit = env[BUILTIN_PROVIDER_CONFIG_FILE_ENV]?.trim();
  if (explicit) return { path: explicit, source: "env", exists: existsSync(explicit) };
  const resources = env[HOST_RESOURCES_DIR_ENV]?.trim();
  if (resources) {
    const path = join(resources, relative);
    return { path, source: "resources", exists: existsSync(path) };
  }
  const path = join(repoRoot, relative);
  return { path, source: "repo", exists: existsSync(path) };
}

export interface RegisteredServiceChannel {
  channelName: string;
  channel: IServerChannel<string>;
}

export interface HostServiceSurface {
  /** 全部服务频道（已套 `listen` 守卫），交给入口逐个注册到真 `ChannelServer`。 */
  channels: RegisteredServiceChannel[];
  channelNames: string[];
  builtinProviderConfig: BuiltinProviderConfigResolution;
  /** 释放真实服务持有的资源（后台任务、子进程、文件句柄）。 */
  dispose(): Promise<void>;
}

export interface CreateHostServiceAccessorOptions {
  guards: DispatchGuards;
  log: (line: string) => void;
  env?: NodeJS.ProcessEnv;
  /** Host 入口持有的 scoped attachment 登记表（LR-4）。 */
  scopedAttachments: ScopedAttachmentRegistry;
}

/**
 * 装配真服务面。**任何抛出都向上传播**：启动失败必须让入口能报出来（要么退出让壳推
 * `failed`，要么在诊断里带出原因），不能在这里吞掉变成「半可用的服务面」。
 */
export async function createHostServiceSurface(
  options: CreateHostServiceAccessorOptions,
): Promise<HostServiceSurface> {
  const env = options.env ?? process.env;
  // 纯 Node sidecar 没有 Electron 注入的 `process.resourcesPath`；先桥接再装配服务，
  // 让 CUA runtime / 随包工具的打包态解析能与 Electron 宿主得到同一个基准目录。
  const resourcesPath = applyHostResourcesPath(env);
  if (resourcesPath) {
    options.log(`host_resources_path=${resourcesPath}`);
  }
  const builtinProviderConfig = resolveBuiltinProviderConfig(env);

  // 动态 import：必须在 stdout 守卫装好**之后**才装载 services（服务在模块初始化/构造期会
  // `console.log`，静态 import 会跑在守卫安装之前——实测 `cua-pip-session` 就是这种写入）。
  const {
    createLocalServices,
    disposeServiceResourcesAndWait,
    conversationShareConnectionScopeFactory,
    createAutomationRuntime,
  } = await import("@mode/services/node");
  // LAN/远程桌面/远程工作区管理面（LR-1/LR-2/LR-4）：descriptor 在浏览器安全的根入口，
  // 实现是 Node-only 的本包模块。全部动态装载，避免绕过 stdout 守卫。
  const [
    {
      ServiceCollection,
      ILanAccessService,
      IRemoteDesktopService,
      IRemoteService,
      IModeAgentService,
      IModeTaskService,
      IWindowControllerService,
      IConversationShareService,
      IRemoteV3Service,
      ICredentialService,
      createModeAgentConnectionScope,
    },
    { createLanAccessHostService },
    { createRemoteDesktopHostService },
    { createRemoteWorkspaceHostService },
    { createRemoteV3HostService },
    { loadCloudDeploymentConfig },
  ] = await Promise.all([
    import("@mode/services"),
    import("./lanAccessService.js"),
    import("./remoteDesktopService.js"),
    import("./remoteWorkspaceService.js"),
    import("../host/remoteV3/service.js"),
    import("../host/cloudDeploymentConfig.js"),
  ]);

  // 远程桌面被控开关是 CUA Helper 的创建准入之一（插件关闭但被控打开时仍需 raw_input 通道）。
  // server 在 services 之后才建，所以用闭包现取；与 Electron Host 的装配口径一致。
  let remoteDesktopCapability: { isServerEnabled(): boolean } | null = null;
  /**
   * Bot 远端桥的进程内直连传输（LR-4 剩余项）：
   * registry（`remote`）与 BotsService 同在 Host 进程，不再经 parentPort 转发给 main。
   * `remote` 在 `createLocalServices` 之后才创建，所以这里用可变引用延迟绑定；
   * 绑定前查询返回 null（回退到 Bot 桥的本地 Set），重连/建端口返回显式错误。
   */
  let botRemoteHost: {
    queryBotConnectionStatus(target: BotRemoteWorkspaceTransportTarget): Promise<boolean>;
    reconnectBotWorkspace(target: BotRemoteWorkspaceTransportTarget): Promise<
      | { ok: true; sessionId: string }
      | {
          ok: false;
          error: string;
        }
    >;
    createBotRuntimePort(target: BotRemoteWorkspaceTransportTarget): Promise<
      | { ok: true; port: unknown; dispose: () => void }
      | {
          ok: false;
          error: string;
        }
    >;
  } | null = null;
  /** Automation 运行时（docs/specs/automation-runtime.md）：manual dispatcher 延迟绑定的目标。 */
  let automationRuntime: AutomationRuntime | null = null;
  /**
   * window-controller 聚合运行时（docs/specs/window-host-controller-service.md）。
   * 远程 lifecycle 钩子在 `remote` 创建时就要引用它，而它又依赖 `remote` 的 source 解析——
   * 与 botRemoteHost/automationRuntime 同款可变引用延迟绑定。
   */
  let windowControllerRuntime: ReturnType<typeof createWindowHostControllerRuntime> | null = null;
  const botRemoteWorkspaceTransport: BotRemoteWorkspaceTransport = {
    queryConnectionStatus: async (target) =>
      botRemoteHost ? await botRemoteHost.queryBotConnectionStatus(target) : null,
    reconnect: async (target) =>
      botRemoteHost
        ? await botRemoteHost.reconnectBotWorkspace(target)
        : { ok: false, error: "远程工作区服务尚未就绪。" },
    createRuntimePort: async (target) =>
      botRemoteHost
        ? await botRemoteHost.createBotRuntimePort(target)
        : { ok: false, error: "远程工作区服务尚未就绪。" },
  };
  // G2.5：automation 宿主所有权开关。Tauri 壳在同一开关下启动 Rust `AutomationRuntime`
  // （apps/desktop-tauri/src-tauri/src/automation.rs）；两个调度器共用 tasks-index.sqlite 会
  // 重复派发，所以 Node 侧必须整个不创建（不是只不 start）。默认关闭，行为与现状一致。
  const rustOwnsAutomation = process.env.MODE_RUST_AUTOMATION?.trim() === "1";
  const services = createLocalServices({
    // **Tauri Host 就是桌面本地权威**：CUA Helper 的准入（远程桌面的 raw_input 与 rd_media
    // 媒体面都经它）要求 `serviceAuthorityMode === "desktop-local"`（见
    // `shouldCreateDefaultCuaProductHelper`）。旧 Electron main 装配过这个值，Tauri Host 移植时
    // 漏传 → Helper 永不创建 → 被控端 `rd_media_start failed: Computer Use Helper is not
    // reachable for rd_media`（2026-10-26 实机日志）。别删这一行。
    serviceAuthorityMode: "desktop-local",
    modeBuiltinProviderConfigFilePath: builtinProviderConfig.path,
    isRemoteDesktopServerEnabled: () => remoteDesktopCapability?.isServerEnabled() ?? false,
    botRemoteWorkspaceTransport,
    // Automation manual 直派入口（docs/specs/automation-runtime.md）：runtime 在 remote 之后
    // 创建（resolveTargetServices 依赖 registry），dispatcher 经可变引用延迟绑定；UI 只会在
    // Host ready 之后触发 run-now，此时 runtime 必已赋值。
    onAutomationManualRunRequested: async (params) => {
      if (rustOwnsAutomation) {
        // Rust 接管时 Node 侧没有 dispatcher：留痕后显式失败，不静默丢弃请求。
        options.log("automation manual run requested while rust owns automation");
        throw new Error("Automation 由 Rust 宿主接管，manual run 暂不可用。");
      }
      if (!automationRuntime) {
        throw new Error("Automation runtime is not ready.");
      }
      await automationRuntime.dispatchManualRun(params);
    },
  });

  // 部署配置：安装时写入一次，之后每台机器不再逐机设置环境变量。
  // 显式 env 仍优先，便于测试/临时覆盖。
  const deployment = loadCloudDeploymentConfig(env);
  const relayToken = env.MODE_RELAY_TOKEN?.trim() || deployment.relayToken;
  const relayBaseUrl = env.MODE_PUBLIC_RELAY_BASE_URL?.trim() || deployment.cloudBaseUrl;
  const relayOptions =
    relayToken || relayBaseUrl
      ? {
          relay: {
            ...(relayBaseUrl ? { baseUrl: relayBaseUrl } : {}),
            ...(relayToken ? { token: relayToken } : {}),
          },
        }
      : {};

  // **local-only 集合**：管理面只进窗口 renderer 的 ChannelServer，绝不进
  // `startLanAccessServer` 拿到的普通服务集合——那份集合会被 `createHttpServer` 暴露给每个
  // LAN 对端（docs/specs/tauri-renderer-host.md §21.2）。
  const localOnly = new ServiceCollection();
  let lanAccess: Awaited<ReturnType<typeof createLanAccessHostService>> | null = null;
  // 远程桌面 server 先建：LAN 握手需要它的能力位与 hooks；它读 client 记录时再经闭包取 LAN。
  let openV3RemoteDesktopSession:
    | ((
        serverId: string,
        quality?: import("@mode/shared/remote-desktop").RemoteDesktopQuality,
        codec?: import("@mode/shared/remote-desktop").RemoteDesktopCodec,
      ) => Promise<
        | {
            ok: true;
            wsUrl: string;
            mediaUrl: string;
            transport?: import("@mode/shared/remote-desktop").RemoteDesktopTransport;
          }
        | {
            ok: false;
            errorCode?: import("@mode/shared/remote-desktop").RemoteDesktopErrorCode;
            error: string;
          }
        | null
      >)
    | null = null;
  // v3 Host 服务在 LAN 服务之后创建；LAN 直连入口与 remote registry 都用闭包现取。
  let remoteV3: Awaited<ReturnType<typeof createRemoteV3HostService>> | null = null;
  const remoteDesktop = await createRemoteDesktopHostService({
    services,
    log: options.log,
    getActiveLanAccessServer: () => lanAccess?.getActiveServer() ?? null,
    openV3Session: (serverId, quality, codec) =>
      openV3RemoteDesktopSession
        ? openV3RemoteDesktopSession(serverId, quality, codec)
        : Promise.resolve(null),
  });
  remoteDesktopCapability = remoteDesktop;
  lanAccess = await createLanAccessHostService({
    services,
    log: options.log,
    getRemoteDesktop: () => remoteDesktop,
    webRoot: resolveWebStaticRoot(),
    ...(env.MODE_LAN_ACCESS_PORT?.trim()
      ? { port: Number.parseInt(env.MODE_LAN_ACCESS_PORT, 10) }
      : {}),
    ...relayOptions,
    v3Direct: {
      attach: (input, socket) =>
        remoteV3?.acceptDirectSocket(input.connectionId, input.ticket, socket) ?? false,
    },
  });
  const remote = await createRemoteWorkspaceHostService({
    services,
    log: options.log,
    scopedAttachments: options.scopedAttachments,
    remoteAssets: resolveRemoteAssetDirs(),
    getRemoteV3: () => remoteV3,
    guardChannel: (channelName, channel) =>
      options.guards.guardChannel(channelName, channel, options.log),
    onControllerSourceDisconnected: (scope) => {
      // 远程连接断开：冻结该 source 的最后可信投影为 offline，行不消失。
      windowControllerRuntime?.disconnectSource({ kind: "remote", ...scope });
    },
    onControllerSourceDisposed: (scope) => {
      // session 释放 / bindContext 换绑：连同冻结投影一起摘除。
      windowControllerRuntime?.removeSource({ kind: "remote", ...scope });
    },
  });
  // Bot 桥在 `createLocalServices` 里已建好，这里补上它真正依赖的 registry 实现。
  botRemoteHost = remote;
  // Automation 运行时：调度循环与 manual 直派在单进程 sidecar 内完成；远端 workspace 经
  // registry 的 scoped services 派发，identity 是远端但无在线会话时抛错不回退本地。
  if (rustOwnsAutomation) {
    options.log("automation runtime owned by rust host; node scheduler skipped");
  } else {
    automationRuntime = createAutomationRuntime({
      resolveTargetServices: (request) => {
        const remoteTarget = remote.resolveAutomationTargetServices(request);
        if (remoteTarget) return remoteTarget.services;
        if (request.workspaceIdentity && isRemoteWorkspaceIdentity(request.workspaceIdentity)) {
          throw new Error("Automation 目标 Remote Host 当前不可用");
        }
        return services;
      },
      log: (level, message) => options.log(`${level === "info" ? "" : `${level} `}${message}`),
    });
    automationRuntime.start();
  }
  // window-controller 聚合运行时：renderer 与手机 Web 远控的侧栏任务视图
  // （任务分区/置顶/时间线/grouped enrich）唯一数据源。source 路由必须先问远程 registry，
  // 远程身份绝不回落本地 tasks-index（同路径不同 authority 会串读）。
  windowControllerRuntime = createWindowHostControllerRuntime({
    createId: randomUUID,
    onSourceError: (scope, operation, error) => {
      const workspaceKey = scope.workspaceIdentity?.trim() || scope.workspacePath;
      const message = error instanceof Error ? error.message : String(error);
      options.log(
        `window_controller_source_${operation}_failed scope=${scope.kind} workspaceKey=${workspaceKey} error=${message}`,
      );
    },
    resolveSource: (scope) => {
      const remoteSession = remote.resolveControllerRemoteSource(scope);
      if (remoteSession) {
        const controllerScope = {
          kind: "remote" as const,
          remoteSessionId: remoteSession.remoteSessionId,
          workspacePath: scope.workspacePath,
          workspaceIdentity: scope.workspaceIdentity ?? "",
        };
        if (remoteSession.sourceAvailability !== "online") {
          return { scope: controllerScope, sourceAvailability: "offline" as const };
        }
        return {
          scope: controllerScope,
          taskService: remoteSession.services.get(IModeTaskService),
          agentService: remoteSession.services.getOptional(IModeAgentService),
          sourceAvailability: "online" as const,
        };
      }
      if (scope.workspaceIdentity && isRemoteWorkspaceIdentity(scope.workspaceIdentity)) {
        return null;
      }
      const taskService = services.getOptional(IModeTaskService);
      if (!taskService) {
        return null;
      }
      return {
        scope: {
          kind: "local" as const,
          workspacePath: scope.workspacePath,
          ...(scope.workspaceIdentity ? { workspaceIdentity: scope.workspaceIdentity } : {}),
        },
        taskService,
        agentService: services.getOptional(IModeAgentService),
        sourceAvailability: "online" as const,
      };
    },
  });
  try {
    remoteV3 = await createRemoteV3HostService({
      credentials: services.get(ICredentialService),
      env,
      log: options.log,
      version: env.MODE_VERSION?.trim() || undefined,
      listWorkspaces: () => collectLanAccessWorkspaces(services),
      listLanAddresses: async () => {
        const server = lanAccess?.getActiveServer();
        if (!server) return [];
        const state = server.getState();
        if (!state.enabled) return [];
        // TLS 监听时地址带 wss:// 前缀，v3 直连客户端据此选择 TLS（证书需受信任）。
        const scheme = state.scheme === "https" ? "wss://" : "";
        return state.addresses.map((address) => `${scheme}${address}`);
      },
      getLocalApi: async () => {
        // 本机服务常驻（R5）：与「允许局域网直连」解耦。开关关闭时 handle 处于 loopback
        // 模式，地址必须取 getLocalApiBaseUrl()（getState().port 在关闭态是 null）。
        // 未启动时现起一份 loopback，避免 v3 隧道在启动竞态里拿到 local api unavailable。
        if (!lanAccess) return null;
        // 壳内持监听时 Node 不再另起一份（双监听会让频道面与配对状态分叉）；
        // 这里返回 null，让 v3 隧道回落 relay/直连，而不是把整条 v3 初始化打挂。
        const server = await lanAccess.ensureLocalApi().catch((error: unknown) => {
          options.log(
            `local_api_unavailable error=${error instanceof Error ? error.message : String(error)}`,
          );
          return null;
        });
        if (!server) return null;
        return {
          baseUrl: server.getLocalApiBaseUrl(),
          token: await server.ensureCloudPeerToken(),
        };
      },
    });
  } catch (error) {
    // v3 是新增的 local-only 管理面；初始化失败不能拖垮整个 Host。
    options.log(
      `remote_v3_init_failed error=${error instanceof Error ? error.message : String(error)}`,
    );
  }
  openV3RemoteDesktopSession = async (serverId, quality, codec) => {
    if (!remoteV3) return null;
    // 目录不可用（未登录 v3 / 账号服务不可达）不代表该设备是 v3 Host：回落 LAN 路径，
    // 让 LAN 的稳定错误码（未配对 = unauthorized）照常收口。
    let hosts: Awaited<ReturnType<typeof remoteV3.listHosts>>;
    try {
      hosts = await remoteV3.listHosts();
    } catch {
      return null;
    }
    if (!hosts.some((host) => host.deviceId === serverId)) return null;
    try {
      const session = await remoteV3.startRemoteDesktop({
        hostDeviceId: serverId,
        ...(quality ? { quality } : {}),
        ...(codec ? { codec } : {}),
      });
      return {
        ok: true,
        wsUrl: session.signalUrl,
        mediaUrl: session.mediaUrl,
        ...(session.transport ? { transport: session.transport } : {}),
      };
    } catch (error) {
      return {
        ok: false,
        errorCode: "internal",
        error: error instanceof Error ? error.message : String(error),
      };
    }
  };
  localOnly.register(ILanAccessService, lanAccess);
  if (remoteV3) localOnly.register(IRemoteV3Service, remoteV3);
  localOnly.register(IRemoteDesktopService, remoteDesktop);
  localOnly.register(IRemoteService, remote);

  const channels: RegisteredServiceChannel[] = [];
  const guardedServer: IChannelServer<string> = {
    registerChannel(channelName, channel) {
      channels.push({
        channelName,
        channel: options.guards.guardChannel(channelName, channel, options.log),
      });
    },
  };
  // 窗口端口必须有可信连接作用域（docs/specs/tauri-renderer-host.md §11.1）：
  // 缺了它，渲染层发起的附件事务会以 fault.attachment.connectionUntrusted 失败。
  const rendererScope = createRendererConnectionScope({
    agentService: services.getOptional(IModeAgentService),
    conversationShareService: services.getOptional(IConversationShareService),
    agentChannelName: IModeAgentService.channelName,
    conversationShareChannelName: IConversationShareService.channelName,
    createConnectionScope: createModeAgentConnectionScope,
    conversationShareScopeFactory: conversationShareConnectionScopeFactory,
  });
  // window-controller 进 `services` 集合：窗口 renderer（MessagePort 服务面）与手机 Web
  // 远控（/ws/host，`packages/server` setupChannelServer）共用同一投影；本地管理面
  // （localOnly）不含它，LAN HTTP API 也不经集合暴露频道。
  services.register(IWindowControllerService, windowControllerRuntime.service);
  services.exposeOnChannelServer(guardedServer, rendererScope.overrides);
  localOnly.exposeOnChannelServer(guardedServer);

  return {
    channels,
    channelNames: channels.map((entry) => entry.channelName),
    builtinProviderConfig,
    async dispose() {
      // 先停 automation 轮询并释放其在途认领，再停局域网监听、收被控会话与远程工作区，
      // 最后释放普通服务资源：否则服务销毁后 automation 仍可能向已释放的 services 派发。
      await automationRuntime?.stop();
      await lanAccess.dispose();
      await remoteDesktop.dispose();
      await remote.disposeHost();
      // Controller 订阅了远程/本地 source 的事件与 V4 topics；必须在 services 释放前摘除。
      windowControllerRuntime?.dispose();
      // scope.dispose 会向 CLI 发送 closed 流转；必须排在 services 释放之前。
      await rendererScope.dispose();
      await disposeServiceResourcesAndWait(services);
    },
  };
}
