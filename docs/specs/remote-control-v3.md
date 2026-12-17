# 远程控制 v3：设备身份、端到端加密与账号设备目录（破坏性重做）

状态：2026-11-12 主体实现完成（协议、账号服务、Host、桌面与 Web 客户端、
远程桌面、远程工作区、隧道重连、凭据静态加密、WebRTC/P2P（Node 与浏览器））；
真机验收待执行。
**本 spec 取代 v2 的远程控制与 Mode Cloud 账号方案**：
v2 的「同账号即信任 + 目录下发被控端访问令牌 + 可信自建明文中继」整体退役，
不做旧端点、旧令牌、旧凭据格式兼容。参考 `ds-harness-remote` 的公开协议与产品设计
（Noise IK、Control/Relay 双平面、LAN/P2P/TURN/Relay 选路、设备身份固定、
同账号 membership），实现按本仓库 clean-room 纪律重写。

关联：[clean-room-policy.md](./clean-room-policy.md)、
[cloud-personal-accounts.md](./cloud-personal-accounts.md)（v2，退役）、
[wss-relay-mvp.md](./wss-relay-mvp.md)（v2，退役）、
[remote-control-device-model.md](./remote-control-device-model.md)（UI 设备模型继续复用）。

## 1. 决策与范围

### 1.1 一句话

远程控制不再把「被控端本机 API 令牌」当网络凭证，也不再把中继当可信明文终点。
Host 与 Client 各自持有独立 X25519 设备身份；账号服务只做账号、设备目录、在线状态、
membership、连接授权、信令与密文中继；业务数据只在两端之间以 Noise IK 端到端加密。

### 1.2 破坏性变更

- **删除**目录下发 `accessToken`：账号服务不再保存或返回任何被控端本机令牌。
- **删除**以 `Authorization: Bearer <设备本机令牌>` / `?token=` / `mode_lite_token`
  Cookie 作为公网远程访问凭证的语义；这些只允许在 Host 本机回环内使用。
- **删除** `/d/<tunnelId>` 明文透明中继作为远程控制数据面；中继只转发密文。
- **删除** v2 的设备 `deviceToken` 与 `relayToken` 混合模型；改为短 access +
  可轮换 refresh 的设备凭证，以及每连接签名票据。
- **删除**「同账号设备零确认直连」的隐式信任；改为账号 membership + 本地 identity
  pinning 双层校验。
- 旧客户端不兼容：升级后必须重新登录并注册设备身份；不迁移旧凭据。

### 1.3 非目标（v3 首期）

- 组织/团队/RBAC/SSO/计费。
- 远程桌面像素编码算法本身（继续复用现有媒体管线，只替换其承载与信任边界）。
- TURN 公网部署与真机弱网验证（信令、ICE、Node/浏览器 DataChannel 已落地）。
- 移动端原生 App（移动浏览器复用同一 Web 客户端，未做专项验收）。
- Web 页面 CSP（`connect-src` 需跟随用户自填的服务地址，单独设计）。
- 跨账号配对（2026-11-12 已下线，统一使用个人账号体系；见 §10）。

## 2. 威胁模型与信任边界

| 角色 | 可以知道 | 不能知道 |
| --- | --- | --- |
| 账号服务 | 账号、设备 ID/角色/平台/公钥、在线状态、连接与流量规模、信令 | Prompt、会话、工具输出、工作区路径、文件内容、终端输入输出、Noise 明文与密钥 |
| 中继节点 | 连接 ID、设备对、密文长度/方向/时序 | 同上；密文不得落盘或写日志 |
| TURN | 五元组与包大小 | Noise 明文；WebRTC 之上仍有 Noise |
| 被授权 Client | 授权范围内的 Host 能力 | 未授权路径、其他账号设备、Host 私钥 |

信任假设：账号服务是首次身份分发的信任源。服务端被攻破可能首次注入伪造设备公钥；
本地 pinning 只能阻止已知设备换钥，不能阻止首次替换。此限制必须在 UI/文档中如实表达。

## 3. 身份模型

### 3.1 设备身份

每个 Host 与 Client **角色**各自拥有：

```text
deviceId       UUIDv7/ULID；账号服务与本地 trust store 的稳定标识
role           host | client
platform       desktop | cli | web | android | ios | ...
identityKey    X25519 公钥，32 字节规范无 padding base64url（43 字符）
```

- 私钥只在本机生成与保存，永不上传。
- 同一安装的 Host 与 Client 角色不得复用 `deviceId`、私钥或设备凭证。
- 设备描述（descriptor）只含上述字段 + `name` + `clientVersion?` + `hostVersion?`。
- 账号服务拒绝同一 `deviceId` 对应不同 `identityKey`、`role` 或 owner。
- 本地 trust store 键：`serverOrigin + role + peerDeviceId → identityKey`。
  已知 `deviceId` 换钥默认拒绝；换钥必须由用户显式移除旧 pin 后重新授权。

### 3.2 两层授权

一条连接必须同时通过：

1. **账号 membership**：账号服务只允许同账号、双方未撤销、角色互补的 Host/Client。
2. **本地 identity pinning**：双方用对方 descriptor 的 `identityKey` 完成 Noise IK，
   并与本地 pin 比较；不一致 fail closed。

Host 收到 `connect.incoming` 后，必须用自己的设备凭证调用账号服务重新读取 Client
descriptor，交叉校验账号、角色、公钥和 membership。仅信令事件本身不构成授权。

## 4. 账号与凭证模型

### 4.1 账号

- 身份来源：GitHub OAuth App 回调登录（主路径），Device Flow 作为未配置 OAuth 时的回退。
  - 客户端调 `/api/v1/auth/github/oauth/start` 拿授权地址、`state` 与 `pollToken`；
    浏览器完成授权后，GitHub 回调服务端 `/api/v1/auth/github/oauth/callback`，服务端用
    `client_secret` 换 access token 并写入一次性会话；客户端用 `state + pollToken`
    轮询 `/api/v1/auth/github/oauth/poll` 取 Web 会话。全程不需要用户抄写验证码。
  - `client_secret` 只保存在服务端（`MODE_GITHUB_CLIENT_SECRET`），回调地址由
    `MODE_GITHUB_OAUTH_CALLBACK_URL` 配置（缺省按 `MODE_REMOTE_PUBLIC_URL` 派生），
    并需在 GitHub OAuth App 设置中登记同一地址；建议为远程控制单独创建 OAuth App，
    避免覆盖既有 Web 登录的回调地址。
  - `state` / `pollToken` 均为 32 字节随机值，服务端只存 SHA-256；10 分钟过期、
    回调仅接受一次；`returnUrl` 只允许 `allowedOrigins` 或 `publicUrl` 的来源。
  - 未配置 client secret 时 `oauth/start` 返回 503，客户端回落 Device Flow：
    桌面与浏览器都通过 `/api/v1/auth/github/device/*` 代理，client id 只配置在服务端
    （`MODE_GITHUB_CLIENT_ID`），客户端不持有、也不直连 github.com。
  - 自建环境无法直连 `github.com`（但 `api.github.com` 可用）时，可用
    `MODE_GITHUB_DEVICE_BASE_URL`（或 `MODE_GITHUB_OAUTH_TOKEN_BASE_URL`）指向
    `github.com` 登录端点的反向代理；代理只需转发 `/login/device/code` 与
    `/login/oauth/access_token`。授权页仍由用户浏览器直连 `github.com`。
- 账号锚点：`HMAC-SHA256(pepper, "github:" + githubUserId)`；JIT 建号。
- Web 会话：32 字节随机 token，服务端只存 SHA-256，默认 30 天，轮换与撤销。

### 4.2 设备凭证

设备注册成功后签发：

```text
accessToken   短 TTL（默认 1 小时）的不透明 token；服务端只存 SHA-256
refreshToken  长 TTL（默认 30 天）的可轮换 token；服务端只存 SHA-256
```

- refresh 轮换：旧 refresh 立即失效；同一 refresh 重复使用视为重放，撤销整条
  token family。
- 设备 access token 只用于账号服务 REST/Control WS 鉴权，**不能**访问其他设备、
  不能兑换 Web 权限、不能作为 Host 本机 API 凭证。
- 设备撤销同时撤销 token family、membership 与活动连接。

### 4.3 Membership

- 设备注册时，账号服务为该设备与同账号所有未撤销的**异角色**设备建立 membership。
- `host ↔ client` 是唯一有效组合；同角色不建立。
- 撤销单条 membership 只断开该设备对，不影响设备与其他设备的关系。
- 设备重新注册可恢复被撤销的派生 membership；显式撤销的 pair 需要重新授权
  （v3 首期：同账号重新注册即恢复）。

### 4.4 状态所有者

| 状态 | 唯一所有者 |
| --- | --- |
| 账号、Web 会话 | 账号服务 SQLite |
| 设备 descriptor、公钥、角色、撤销 | 账号服务 SQLite |
| 设备 access/refresh token 哈希 | 账号服务 SQLite |
| membership | 账号服务 SQLite |
| 连接记录与关闭原因 | 账号服务 SQLite / 进程内 registry |
| 设备私钥、本地 pin | 设备本地凭据存储 |
| Noise 会话、流状态 | Host/Client 进程内，按 connectionId 隔离 |
| 账号 UI selected host / 草稿 | Renderer/UI 本地状态，不是服务端事实 |

## 5. 网络平面

### 5.1 三个平面

```text
REST      HTTPS：登录、设备注册/刷新/撤销、设备目录、membership、连接创建
Control   双方各自出站 WSS：hello、connect.*、secure.handshake、relay、ping/pong
Data      LAN 直连 WSS 或 Relay WSS / WebRTC DataChannel：只承载 Noise 密文
```

Control frame 是服务端可读 JSON，**不得含业务明文**。业务明文只存在于 Noise 通道内。

### 5.2 选路

目标顺序（按运行时分档，见下方「为何桌面与浏览器顺序不同」）：

```text
桌面 Client   LAN direct (WS/WSS + Noise) -> WebRTC DataChannel (Noise) -> Relay
浏览器 Client WebRTC DataChannel (Noise) -> LAN direct (WS/WSS + Noise) -> Relay
```

- 两个运行时都按各自优先级选路：桌面 LAN 优先于 P2P，浏览器 P2P 优先于 LAN；
  前两档都失败才回落 Relay；Host 按 `transport.selected` 应用结果，不猜数据面。
- 桌面 Client：LAN 探测与 P2P 协商**并发启动**（不再串行等 LAN 2s 结束后才开始
  P2P）。有 direct 候选时整组地址给 2s 总预算（每地址 ≤1.5s，最多 4 个）——直连是
  纯 WS，`bufferedAmount` 可靠、没有 DTLS/SCTP 拥塞窗口，媒体隧道走它更稳；LAN 成功
  即选中 `lan` 并取消进行中的 P2P（发送 `p2p.close`、释放 ICE）；LAN 失败则复用已
  并发进行的 P2P 结果，仍失败才回落 Relay。这样回落 Relay 的总等待是 P2P 8s 预算
  而不是 LAN 2s + P2P 8s，避免拖慢首连并撞上旧版 Host 的 10.5s 残留选路定时器。
- 浏览器 Client 仍串行先试 WebRTC：原生 `RTCPeerConnection` 打洞成功时省掉 Host
  上报地址与混合内容判断；失败或 8s 超时再试 LAN，最后 Relay（`web/dataPlane.ts`）。
- 「为何桌面与浏览器顺序不同」：顺序差异是产品语义而非缺陷——桌面优先用确定性更强的
  直连（`bufferedAmount` 真实反映 SCTP/内核缓冲），浏览器优先用无需 Host 地址的 P2P。
  因此**同一网络下桌面报 `lan`、浏览器报 `p2p` 是允许的**，状态条按实际选路展示；
  跨端横向比较必须看 `pathMode`（见 5.2.1），不能只看传输名。
- 8s 是 p2p 协商总预算（含 offer/answer/ICE）；协商失败或超时只降级，不发错误帧。
- DataChannel 承载与 LAN direct 完全相同的 `relay` 信封帧（Noise 密文），因此
  runtime 无需区分 P2P 与直连；信令走服务端 Control 转发，服务端不见明文。
- Noise 单条消息上限 64KB：浏览器与 Node 一样在明文层按 48KB 分片（浏览器实现为
  `web/fragments.ts`，DSHF 头）。缺了这层时，Host → 浏览器超过 48KB 的业务响应会被
  当成普通帧丢弃；浏览器 → Host 超过 64KB 的消息则会被 Noise transport 拒绝。
- 单条 DataChannel 消息另有 ~64KB 上限：发送端按 24KB UTF-8 字节再分片
  （`__p2pChunk` 文本头），接收端按序拼回；缺片时丢弃半条消息，不影响后续帧。
- Node 侧（桌面 Host/客户端）用 werift 适配器，浏览器侧在支持
  `RTCPeerConnection` 时默认启用；不支持或显式 `p2p: false` 时只走 Relay，
  loopback E2E 与浏览器 P2P 单元测试已覆盖。
- LAN 服务默认明文 WS；提供受信任 key/cert 时升级 `https/wss`（地址带 `wss://` 前缀，
  自签名不支持）。直连内容仍由 Noise 加密。
- Host 在设备目录上报 LAN 地址（`addresses`，最多 8 个 `host:port`），直连选路使用。
  是否上报只由「允许局域网直连」设置决定；关闭时 Host 仍以 `127.0.0.1` 常驻本机
  HTTP/WS 服务，供 v3 工作区/远程桌面的 E2EE 隧道调用，因此关闭该开关不影响远程控制
  的功能可用性，只是不再尝试 LAN 直连与不启动 LAN 发现/内置 Relay 隧道。
- Relay 分配独立 data WebSocket；双方用服务端签名 ticket `relay.attach` 后转发密文。
- 收到 `relay.ready` 时必须**同步**（在读该帧的 `onMessage` 回调内）把安全会话的数据
  面回调挂到该 Relay socket，再继续处理同一 tick / 同一批到达的 `relay` 密文帧；不得
  等 `await` 微任务后再 `attachData`。否则对端首条请求与 `relay.ready` 紧邻到达时，
  Host 的 `SecureSession.handleData` 会因数据面尚未挂载触发 `data_before_ready` 并关闭
  会话，客户端表现为 `CONNECTION_FAILED relay detached` 或首条 RPC 静默超时。
- `transport.selected` 在 Noise 握手前由 Client 发送并经 Control 转发；Host 必须按
  消息顺序应用，不能在握手后切换已绑定数据面。
- `connect.accepted.iceServers` 由服务端组装：STUN 静态配置 + 可选 TURN 凭证。
  TURN 有两种来源——
  - coturn REST（`MODE_REMOTE_TURN_URLS` + `MODE_REMOTE_TURN_SECRET`）：username =
    `<过期时间戳>:<deviceId>`，credential = HMAC-SHA1，需自建 coturn 并暴露公网端口；
  - Cloudflare TURN（`MODE_REMOTE_TURN_KEY_ID` + `MODE_REMOTE_TURN_KEY_SECRET`）：
    服务端用 key id + TURN key secret 向 `rtc.live.cloudflare.com` 换短期凭证（响应是
    单个 `iceServers` 对象），进程内缓存并在过期前 60s 续期（`IceServerProvider`）。
    适合 NAS 这类没有公网 IP、无法自建 coturn 的部署。
  两条路径失败都只记日志，连接照常回落 LAN/Relay，不阻塞建立。
- WebRTC/P2P 由 `transport.p2p` capability 宣告：只有 Host 在 hello 里声明该
  capability 时，服务端才在 `connect.accepted` 里确认 `p2pPreferred`；Client 仅在
  确认后发起协商。对端不支持时直接走 LAN/Relay，不产生 8s 协商等待。
  P2P、LAN 均失败时回落 Relay。

### 5.2.1 路径判定（`pathMode`）与 `turn` 语义

`TransportKind` 里的 `turn` 不是独立选路档位，而是 **p2p 档位的路径定性**：走 Relay
分配的数据 WS 是 `relay`，走 WebRTC DataChannel 时再看 ICE 选中的候选对。

- **判定所有者**：`domain/pathDiagnostics.ts`（纯函数，输入 `getStats()` 报告，输出
  `PathMode`）。任何适配器（werift / 浏览器原生）都只提供 stats，不自行定性。
- **判定规则**（按优先级，命中即停）：
  1. 选中候选对任一侧 `candidateType === "relay"` → `turn`；
  2. 两侧都是 `host` 且地址作用域都不是 `public`/`cgnat`/`reserved` → `lan`；
  3. 一侧 `host`（private/link-local/loopback）+ 另一侧 `prflx`（作用域未知）→ `lan`
     （libwebrtc 用 mDNS 隐去局域网地址时的常见形状）；
  4. 其余 → `p2p`。
- **地址作用域归 cgnat**：`100.64.0.0/10` 与 Tailscale 的 `fd7a:115c:a1e0::/48`
  归 `cgnat`（overlay 网，不算物理局域网），因此经 Tailscale 打通的通道报 `p2p`，
  不报 `lan`——否则状态条会让人误以为同网段。
- **选中对要重试读取**：原生 libwebrtc/werift 可能在选中候选对出现在 `getStats()`
  之前就打开 DataChannel。读取失败或只拿到 `P2P` 时，按 50ms 间隔最多重试 5 次
  （总 ≤250ms），避免把 LAN/TURN 通道永久误标成 `p2p`，也避免拖慢建链。
  `getStats()` 本身必须带超时（≤250ms）且失败不阻塞建链。
- **状态条与日志**：`RemoteDesktopTransport` 仍取 `lan/p2p/turn/relay`，其中
  `turn` 只能由 `pathMode` 产出；日志只记 `pathMode`、候选类型与地址作用域、
  RTT，不落 IP/端口（AGENTS.md 日志纪律），也不落与凭据相关的 TURN 用户名。

### 5.2.2 数据面边界（P2P 通道）

- **分片上限**：`__p2pChunk` 的重组必须有界——单条消息 ≤4 MiB、分片数 ≤65535、
  并行重组 ≤8 条、30s 未完成即淘汰；任一条超限 **fail closed**（关闭通道），
  与 DSHF 分片的约束一致。缺片仍按「丢弃半条消息」处理，不关闭通道。
- **候选上限**：单条连接接收的远端 ICE 候选 ≤128 条，超出视为协议错误。
- **发送看门狗**：适配器提供 `sendTimeoutMs` 时，发送后若 `bufferedAmount`
  在超时窗内**未下降**，判定对端不 ACK，按 `RTC_SEND_TIMEOUT` 关闭通道，让
  上层回落 LAN/Relay；不得靠 RPC 超时兜底（那会先付出一次 15s 调用延迟）。
- **建链快速失败**：适配器必须把 `connectionState`/`iceConnectionState` 变成
  `failed`/`closed` 的事件转成协商期的立即 reject；协商成功后才失效的转成通道关闭。
  不能只依赖 8s 协商超时。

### 5.3 降级与恢复

- 连接建立期：LAN 失败 → Relay；Relay 失败 → 关闭连接并报错，不静默重放业务请求。
- 已建立连接：DataChannel/Relay 断开 → 关闭该逻辑连接，清理 Noise、RPC、流与审批；
  Client 重新执行授权、选路和 Noise 握手。v3 首期不做跨 Control 中断的 lease 恢复。
- 断线重连使用 full jitter：`[0, cap]`，`cap` 默认 30s；显式撤销/替换/身份变化不重试。

### 5.4 账号 REST 超时与重试（客户端传输韧性）

- 所有账号服务 REST 调用必须有单次超时：幂等 GET 使用较短预算（设备目录/账号信息
  8s，对端 descriptor 5s），注册/刷新等 POST 使用 15s；Control WS 建链另有 10s 超时。
- **只对幂等 GET 自动重试一次**（250ms 退避）：设备目录、对端 descriptor、`auth/me`。
  Host 在 `ensurePeer` 交叉校验对端 descriptor 时同样受益，避免一次网络抖动直接拒绝
  整条连接。
- 注册、refresh、配对/登录轮询等 POST **不得自动重试**：refresh token 单次使用，
  超时后重发同一 token 会被服务端判定为重放并撤销整个 token family。超时结果按失败
  返回，由上层重新读取凭据或等待用户重试。
- 重试只覆盖网络/超时错误，不覆盖 HTTP 4xx/5xx；401/403 仍走既有凭证恢复流程。
- 不改变服务端协议、限流或错误 envelope。

## 6. 线协议

### 6.1 编码

- JSON UTF-8；时间 Unix 毫秒；二进制无 padding base64url。
- Control frame 上限 64 KiB；Relay frame 上限 1 MiB；业务分片完整上限 4 MiB。
- 严格 schema：未知字段、重复属性、非法长度、非规范 base64url 一律拒绝。

### 6.2 Control frame

```json
{ "v": 1, "id": "ULID", "type": "hello", "timestamp": 0, "payload": {} }
```

类型：

```text
hello / hello.ack
connect.request / connect.incoming / connect.accepted
transport.selected
secure.handshake
relay / relay.attach / relay.ready / relay.detach
ping / pong
error
```

关闭码：

```text
4001 服务端关闭/心跳超时（可重试）
4002 设备凭证失效（刷新后重试）
4003 连接被替换（不重试）
4004 授权撤销（不重试）
4008 非法帧/协议错误（不重试）
4009 服务端停机（可重试）
4011 协议版本不兼容（不重试）
4012 恢复票据被拒（不重试）
```

### 6.3 Hello

```json
{
  "v": 1, "type": "hello",
  "payload": {
    "role": "host",
    "deviceId": "...",
    "accessToken": "...",
    "protocols": [1],
    "clientVersion": "0.0.1",
    "capabilities": ["transport.lan", "transport.relay", "secure.noise-ik.v1"]
  }
}
```

`hello.ack` 返回协议版本、`connectionSessionId`、心跳间隔、frame 上限、双方能力交集。
Server 不得返回 Client 未声明的 capability。

### 6.4 连接建立

```text
Client  connect.request {hostDeviceId, preferredTransports}
Server  校验 membership/账号一致/角色/在线 → 创建 connectionId
Host    connect.incoming {connectionId, clientDescriptor, authorization:"account",
                          relay:{endpoint,ticket,nodeId,epoch}?, directTicket?}
Client  connect.accepted {connectionId, hostDescriptor,
                          relay:{...}, directTicket?}
Host    用设备凭证 GET /api/v1/devices/{clientDeviceId} 交叉校验 + 本地 pin
Client  connect.accepted {..., iceServers?} 后先协商 WebRTC（p2p.offer/answer/candidate）
Client  发送 transport.selected {transport:"p2p"|"lan"|"relay"}
双方    经 Control 交换 Noise IK step 1/2（opaque）
双方    DataChannel / LAN data socket / Relay attach ready
        ===== Noise transport ciphertext =====
```

- 同一 Host 允许多个不同 `clientDeviceId` 的独立连接；同一 Client 新连接替换旧连接。
- Server 转发同一 connection 的 `transport.selected` 与 `secure.handshake` 必须保序。
- Host 在 transport 尚未确定时暂存 handshake，不得猜测数据面。

### 6.5 Secure channel

```text
Noise_IK_25519_ChaChaPoly_SHA256
Initiator = Client, Responder = Host
Prologue  = "MODE-REMOTE-V3" || u16(version) || len-prefixed(connectionId)
            || len-prefixed(hostDeviceId) || len-prefixed(clientDeviceId)
```

- 双方 static key 来自受 membership 保护的 descriptor，并与本地 pin 比较。
- handshake step 只允许 1/2，`data` 为规范 base64url。
- 每方向独立 64-bit nonce；认证失败、重复、旧消息、乱序、连接不匹配 fail closed。
- Noise 单消息上限 65,535 字节。编码后业务消息 > 48 KiB 时先切 DSHF 分片：
  `DSHF` magic、u8 version、u32 messageId、u16 index、u16 total、u32 totalBytes、
  payload ≤48 KiB；完整消息 ≤4 MiB，并行重组 ≤8。
- v3 首期不做 rekey；达到实现阈值或长连接需要时重建连接。

### 6.6 Relay

独立 Relay data WS：`wss://<server>/ws/v1/relay`。首帧：

```json
{ "v":1, "type":"relay.attach",
  "payload": { "connectionId":"...", "deviceId":"...", "peerDeviceId":"...",
               "ticket":"<base64url>" } }
```

ticket = HMAC-SHA256(serverSecret, canonical payload)，payload 绑定
`connectionId + 设备对 + nodeId + epoch + aud + exp`。成功后 `relay.ready`；
之后只接受目标匹配的 `relay` frame。任一端断开 → 对端 `relay.detach`。
Relay 节点不解密、不解析、不持久化、不记录 `ciphertext`。

## 7. 业务多路复用

Noise 通道内使用统一 envelope：

```text
rpc.request  {id, method, params}
rpc.response {id, result}
rpc.error    {id, code, message, retryable}
event        {topic, data}
ping / pong
stream.open  {streamId, service, metadata}
stream.data  {streamId, data(base64url)}
stream.close {streamId, code, reason}
stream.error {streamId, code, message}
```

- `streamId` 由发起方分配，按连接隔离；同一连接内唯一。
- Host 只接受 allowlist 内的方法/服务；未知 method、越权会话、错误 target fail closed。
- 首期业务适配器：
  - `remote.echo` / `remote.ping` / `remote.host.info`；
  - `remote.http.request`：经 E2EE 调用 Host 本机 `/api/*`，Host 注入本地令牌；
    `/api/lan/*` 与 `/api/remote-agent/*` 拒绝；
  - `remote.ws` stream：桥接 Host 本机 `/ws*`，可选握手头（如
    `x-mode-rpc-host-capability`），禁止覆盖 Cookie/Authorization。
- 后续把 Harness RPC、文件、终端、远程桌面信令/媒体接入同一通道。适配器不得绕过
  Host 本地权限。
- 连接保活：Client 对已建立的 v3 连接每 20s 发送一次业务层 `ping` 帧（Host 回
  `pong`），10s 内未收到 pong 即判定数据面半开，立即丢弃缓存连接并拒绝同 host 在途
  RPC（下一次操作会重新建链）。保活同时维持 Relay/DataChannel 的 NAT/LB 活跃度，
  避免空闲数分钟后首条 RPC 要等满 15s 超时才触发重连。

## 8. 账号服务 API

所有路径在新服务命名空间下，无 v2 兼容：

```text
POST   /api/v1/auth/github                  {accessToken} -> web session
POST   /api/v1/auth/refresh                 web session 轮换
POST   /api/v1/auth/logout
GET    /api/v1/auth/me

POST   /api/v1/devices                      {device descriptor} -> access+refresh
POST   /api/v1/devices/register-owned-role  {device descriptor} -> 用设备凭证注册相反角色
POST   /api/v1/devices/refresh              {deviceId, refreshToken} -> 轮换
GET    /api/v1/devices                      同账号异角色设备目录（无密钥/无私密）
GET    /api/v1/devices/{id}                 membership 保护的 descriptor
DELETE /api/v1/devices/{id}                 撤销设备（owner 或自身）

GET    /api/v1/memberships                  当前设备的有效关系
DELETE /api/v1/memberships/{peerDeviceId}   撤销该 pair

POST   /api/v1/connections                  创建连接授权，返回 connectionId
GET    /api/v1/connections/{id}             连接元数据（双方设备）
DELETE /api/v1/connections/{id}             主动关闭
GET    /api/v1/ice                          （预留 WebRTC）
```

- `GET /api/v1/devices` 只返回 descriptor + 在线状态 + 地址，绝不返回任何 token。
- `POST /api/v1/connections` 只能由 Client 调用，返回 Host descriptor、
  `connectionId`、Relay 分配与 `directTicket`；Host 通过 Control 收到同一 connection。
- 所有设备查询从 token subject 的 membership 反查，防 IDOR。
- 错误 envelope：`{ "error": { "code", "message", "requestId", "retryable" } }`。

## 9. 限额与安全不变量

- REST body ≤ 64 KiB；登录/刷新/注册独立限速；Control hello 5 秒超时。
- Control frame ≤ 64 KiB；Relay frame ≤ 1 MiB；每连接有界队列，慢消费者断开。
- 同一设备新 Control socket 替换旧 socket（`4003`）；撤销立即关闭相关连接。
- Server 不记录 token、私钥、Noise 明文、ciphertext、业务方法名/参数。
- Host 本地 API 只监听回环；LAN/公网不再直接暴露携带本机令牌的 HTTP 服务。
- 设备名称、在线状态、UI 选中状态都不是身份凭据；身份只来自固定公钥。

## 10. 跨账号配对（已下线）

2026-11-12 起取消跨账号配对：设备只通过**个人账号**归属，同账号下的 Host 自动出现在
设备目录并可直连，不再需要短票/验证码/二次换凭证。历史配对数据与服务接口已移除。

### 4.2.1 设备撤销与恢复

- 撤销设备（`DELETE /api/v1/devices/:id` 或 refresh token 重放触发的 family 撤销）会吊销
  该设备全部凭据、membership 与在途连接；旧 access/refresh token 立即失效。
- 撤销不是永封：账号本人（web 会话或同账号 Host token）用**相同 deviceId + 角色 +
  身份公钥**重新注册时，服务端清除 `revoked_at` 并重新签发一套凭据（`upsertDevice`）。
  身份公钥变更仍按 `device_conflict` 拒绝，因此恢复不会把设备交给别的身份。
- 桌面客户端在目录/连接遇到 401/403/409 或 Control 4002 时，清空 client 令牌后自动
  重新注册一次（`remote_v3_client_reregister`），不需要用户手动退出登录；`409` 表示
  deviceId 已不可恢复时换一套 client 身份重试（`remote_v3_client_identity_rotated`）。

2026-11-13 起：桌面端「远程控制」设备页只消费本账号目录
（`remoteV3Service.listHosts()`），页面不再展示 LAN 配对码、扫描发现、Mode Agent 与
LAN 已配对设备；「远程控制」设置页只保留「允许局域网直连」「允许被远程控制」两个开关
（见 [remote-control-unified-pairing.md](./remote-control-unified-pairing.md) R1/R2）。

## 11. 旧模块处置

| 旧路径 | 处置 |
| --- | --- |
| `packages/cloud-relay` 的目录令牌/`/d/<tunnelId>` 数据面 | v3 客户端不再使用；新服务上线后删除 |
| `packages/desktop` LAN 配对码 + 长期 Bearer | v3 远程控制不再使用；保留为纯 LAN 诊断/过渡，随后删除 |
| 远程桌面信令/媒体票据 `?token=` | 迁移到 Noise 通道后再删除 |
| `docs/specs/cloud-personal-accounts.md` v2 | 已标记退役；v2 `ICloudAccountService` 与账号 UI 已删除 |
| 旧 `MODE_CLOUD_*` 目录令牌配置 | 新服务不读取 |

现状（2026-11-12）：`packages/cloud-relay` 的目录令牌与 LAN Bearer/远控票据仍被 LAN
路径使用，不能先删；待 LAN 数据面完全切到 v3 后按上表执行。

**不做**双写、token 翻译、旧设备自动迁移；旧客户端升级后重新登录注册。

## 12. 状态与事件顺序（关键流）

```text
注册：
设备 -- POST /api/v1/devices (Web session, descriptor) --> 服务端
     服务端原子：upsert device + 建立/恢复 membership + 签发 token pair

连接：
Client -- connect.request --> Server
Server -- 校验 membership/在线 --> Host: connect.incoming
Host   -- GET /devices/{clientId} 交叉校验 + pin --> Server
Host   -- connect.accepted?（由 Server 下发客户端侧）--> Client
Client -- transport.selected --> Server --> Host
Client -- secure.handshake step1 --> Server --> Host
Host   -- secure.handshake step2 --> Server --> Client
双方   -- relay.attach(ticket) --> Relay --> relay.ready
       ===== Noise ciphertext =====

撤销：
Owner -- DELETE /devices/{id} --> 服务端撤 token/membership/连接
      --> Control 4004 / Relay close / 本地 pin 保留但不可再连
```

## 13. 验收

1. Noise IK：双方完成握手并双向收发；篡改、重放、乱序、错误 prologue、错误 static key
   全部失败；跨实现 golden vector 固定。
2. 分片：>48 KiB 消息往返正确；重复/乱序/超限/长度不一致失败。
3. 账号：同一 GitHub 账号重复登录复用账号；跨账号设备不可见；目录不返回任何 token；
   refresh 轮换与重放撤销；设备撤销后 REST/Control/Relay 全部拒绝。
4. 连接：非 membership、错误角色、Host 离线、跨账号连接均拒绝；Host 交叉校验失败拒绝；
   多 Client 可同时连接同一 Host；同 Client 新连接替换旧连接。
5. E2EE：中继捕获的字节中不出现业务明文、方法名或参数；Relay 不持久化密文。
6. 选路：LAN 可达时走 LAN；LAN 失败回落 Relay；握手完成后不切数据面。
7. 工程门禁：`pnpm typecheck`、`pnpm lint`、`pnpm architecture:check --changed`、
   新增包测试全绿。

## 14. 实现状态（2026-11-11）

已落地：

- `packages/remote-core`：X25519 设备身份、Noise IK、Noise transport、DSHF 分片、
  Control/Secure/Business 帧严格编解码、`SecureSession`、`StreamMux`、`ControlLink`
  Host/Client 运行时（`packages/remote-core/src/app/controlLink.ts`）。
- `packages/remote-server`：SQLite 账号/设备/token/membership/connection schema、
  REST（GitHub 登录、设备注册/刷新/目录/撤销、membership、连接）、Control WS
  （hello/connect/handshake/relay/ping）、独立 Relay WS、签名 ticket、撤销断连。
- 测试：32 项（Noise 握手/篡改/重放/身份替换、分片、帧解析、账号隔离、目录不泄密、
  refresh 轮换与重放撤销、Control+Relay E2E、LAN direct 选路与回落、ControlLink 运行时、
  Desktop Host/工作区/隧道、v3 direct WS 入口与账号展示）。
- 门禁：`pnpm typecheck`、`pnpm lint`（0 error）、`pnpm architecture:check --changed`
  全绿。

P3 已接线的部分：

- `packages/desktop/src/host/remoteV3/`：Host 设备身份持久化、GitHub OAuth 回调/Device Flow 回退（服务端代理）、
  设备注册、Control 常驻、peer pinning、RPC allowlist（`remote.ping` / `remote.echo` /
  `remote.host.info` / `remote.workspace.list`）。
- 同一安装可用 Host 设备凭证通过 `register-owned-role` 注册独立 Client 角色，
  `IRemoteV3Service.request` 直接走 E2EE 通道执行一次 RPC。
- 服务以 local-only 频道 `remote-v3` 注册进 Host；初始化失败只记录日志，不阻断 Host 启动。
- 账号登录 UI 已重做：`ModeAccountDialog` 改为 `RemoteV3AccountSection`（服务地址输入、
  GitHub OAuth 授权链接（Device Flow 回退显示验证码）、在线状态、设备指纹、活动连接、只读设备目录、
  退出远程控制）；v2 的 `RemoteControlCloudSection` 已删除。
- 通用 E2EE WebSocket 隧道：Host 侧把 `remote.ws` stream 桥接到本机 loopback 的 `/ws*`
  （token 只进本机 Cookie，帧首字节区分 text/binary，可选握手头）；Client 侧通过
  `openTunnel`/`sendTunnel`/`closeTunnel` 与 `onTunnelEvent` 复用。2026-11-19 起
  loopback 服务常驻，「允许局域网直连」关闭时隧道仍可用；只有本机服务未初始化时才
  返回 `local api unavailable`。
- 隧道事件在无订阅者时先缓存（上限 256），首个 `onTunnelEvent` 订阅者会收到补齐的
  `open`/首帧；避免渲染进程「先 openTunnel、再订阅」之间丢掉 `Initialize`。
- Host 注册时上报本机 LAN 地址（最多 8 个 `host:port`，不含令牌），设备目录按设备返回；
  远程控制页优先展示该地址。LAN 直连数据面已启用（`/ws/v1/direct`，失败回落 Relay），
  同一批地址也作为 P2P 主机候选前的 LAN 尝试输入。
- `remote.workspace.list` 已接线到 `collectLanAccessWorkspaces`（工作区列表来自设置），
  不再返回 `METHOD_NOT_FOUND`。
- 工作区隧道级重连：`attachV3RemoteWorkspace` 用稳定 ISocket 包住可重开的 `/ws/host`
  隧道；断开时重置 `SocketProtocol` 半包、拒绝在途 RPC，重连后新 ChannelServer 的
  Initialize 触发 `ChannelClient` 重放事件订阅，services 引用保持不变。重连失败 10 次
  才把 workspace 标记为断开。
- Host HTTP 桥：`remote.http.request` 经 E2EE 调用本机 `/api/*`；Host 注入本地令牌，
  只放行 `content-type`/`accept`/`x-mode-rpc-host-capability`，拒绝 `/api/lan/*` 与
  `/api/remote-agent/*`；请求/响应体各限 2 MiB。Client 侧为 `httpRequest`。
- 远程桌面 v3 主控：`listHosts` 读取同账号 Host；`startRemoteDesktop` 经 HTTP 桥创建
  双票据会话，再把信令/媒体 `remote.ws` 隧道桥接到本机 `127.0.0.1` 回环代理
  （`RemoteDesktopTunnelProxy`），现有 controller 与 renderer 媒体客户端无需改协议。
  媒体隧道断开时 signal 会话与回环 URL 保留；renderer 带 `mediaTicket` 重连后，
  代理按新票据重开 `remote.ws` 媒体流，实现媒体隧道级重连。
- 远程控制页把 v3 Host 投影为 `origin:"v3"` 设备行，`rdStartSession(hostDeviceId)` 由
  Host 的 `openV3Session` 路由到上述桥；非 v3 设备继续走原有 LAN 链路。
- 远程工作区 v3：`RemoteTarget` 新增 `{ kind: "v3", deviceId }`，identity 固定为
  `remote:v3:<deviceId>:<path>`、environment key 为 `v3:<deviceId>`；Host 侧
  `attachV3RemoteWorkspace` 先经 HTTP 桥读取 `/api/server-info` 与
  `/api/rpc-host-capability`，再打开带 capability 头的 `/ws/host` E2EE 隧道，包装成
  RPC `ISocket` 后复用 LAN 的 `SocketProtocol → ChannelClient`。连接向导新增 v3 设备页
  （只列在线 Host），历史记录快照只持久化 deviceId/展示名。
- 测试：v3 工作区挂接夹具走真实 HTTP/WS 服务端，覆盖 capability 票据、隧道帧格式、
  `Initialize` 时序与首条 RPC。
- Control 链路自愈：Host 观察到非主动关闭后按 full-jitter 指数退避（500ms 起、
  30s 封顶）自动重连；401/403 凭证失效不重试并保留错误态。Client 侧断链会立即失败
  同设备在途 RPC，避免等 15s 超时。心跳增加 pong 看门狗：连续一个周期没有 pong
  即主动关闭，触发上述重连。
- 账号展示：`/api/v1/auth/me` 的 `account.displayName` 落库并进入 Host 状态；左下角
  账号区与账号弹窗优先使用 v3 展示名，`reconnecting` 仍算已登录；旧云账号名只作兜底。
  侧边栏退出菜单在 v3 已登录时调用 `disconnectAccount`。
- 账号切换：配置时对比 `/api/v1/auth/me` 与本地记录的 accountId；账号变化或注册
  返回 409（`device_conflict` / `device_revoked`）时轮换 Host/Client 设备身份并清除旧 token 与 peer pin，
  避免“deviceId 已属于其他账号”。同账号重启不会轮换，peer pin 保持有效。
- LAN direct：`connect.incoming` / `connect.accepted` 携带同一 `direct {ticket,addresses}`；
  Client 先连 `ws://<address>/ws/v1/direct`，首帧 `direct.attach` 由 Host 的 pending
  ticket 校验，成功后 `relay.ready`，失败回落 Relay。Token 数据面帧仍是 Noise 密文。
  测试覆盖直连成功、HTTP 入口 ticket 拒绝与 Relay 既有路径。
- 刷新单飞：refresh token 单次使用，Host/Client 的刷新请求共享同一个在途 Promise，
  并用 generation 丢弃账号切换后才完成的旧刷新结果，避免并发刷新被判定为重放而
  撤销整个 token family。可恢复断链对外状态为 `reconnecting`，凭证失效才进入 `error`。
- 2026-11-19 传输韧性：账号 REST 调用统一加单次超时；幂等 GET（设备目录、对端
  descriptor、`auth/me`）网络失败自动重试一次，注册/refresh 等 POST 不重试以保护
  refresh token 单次消费语义；Control WS 建链加 10s 超时，避免控制面不可达时
  工作区向导无限挂起。
- 2026-11-19 本机服务常驻：`LanAccessServerHandle` 默认以 `127.0.0.1` 启动；
  「允许局域网直连」只切换为 `0.0.0.0` 并启用发现/内置 Relay/地址上报。关闭开关时
  v3 工作区与远程桌面仍经 Relay + loopback 工作；切换由 `lanAccessService` 串行
  停旧起新，`getLocalApi()` 会等待启动完成，不再因开关关闭返回
  `HOST_LOCAL_API_UNAVAILABLE`。
- 2026-12-17 RPC 超时不得保留死连接（真机：「远程连接失败：远程 RPC 超时」后同一
  应用内重试连续超时，重启/新建连接即恢复）：`RemoteV3ClientRuntime.request` 捕获
  「远程 RPC 超时」后，无论 transport 是 p2p / LAN / Relay 都必须先
  `resetConnection` 丢弃该 host 的缓存连接（p2p 同时进入冷却）；自动重试一次仍只对
  「连接缺失或 p2p」生效，LAN/Relay 超时不自动重放（避免非幂等 RPC 重复执行），但
  下一次用户重试必须重新建链。
- 2026-12-17 连接建立期的确定错误不得拖到超时（真机：Host 离线时客户端 `connect()`
  仍等满 15s `connect.accepted`，随后无差别刷新 Client 凭据再重连一次，总耗时 >30s
  被外层挂接超时覆盖）：Client `ControlLink` 收到无 `connectionId` 的链路级 `error`
  帧时立即以该 `RemoteError(code, message, retryable)` 拒绝等待中的 `connect.accepted`；
  `RemoteV3ClientRuntime.createConnection` 仅在非 `RemoteError` 或 `retryable=true` 时
  刷新 Client 凭据并重试一次，`host_offline` 等确定性错误直接上抛。
- 2026-12-17 Host 选路定时器泄漏（真机：「远程连接失败：远程 RPC 超时」/「远程
  设备未在 30/60 秒内完成工作区挂接」；关闭 P2P 后 9s 内即成功）：带 direct 候选的
  `p2pPreferred` 连接在 `acceptIncoming` 中先后调用两次 `markDirectPending`
  （先 direct 的 10s 预算，再 p2p+connect 的 18s 预算），第二次没有清理第一次的
  `setTimeout`；客户端 LAN direct（2s）+ P2P（8s）回落 Relay 时，残留的 10.5s 定时器
  在 `transport.selected` attach 完成前触发 `transport_timeout` 把 session fail 掉，
  Host 后续数据帧落入已关闭 session 被静默丢弃，客户端首条 RPC 超时。修复：
  `ActiveSession.directPendingTimer` 记录当前定时器，`markDirectPending` 先 clear 旧的，
  `applyTransportSelection` 成功后清理定时器。客户端兼容旧 Host：本次尝试过 P2P 但最终
  选中 Relay（或 Relay attach/握手失败）时写入 `p2pCooldownUntil`（60s），下一次重连
  直接跳过 P2P 协商（约 4-5s 内到 Relay），命中 P2P/LAN 成功则清冷却自愈。
- 2026-12-17 v3 工作区挂接总预算为 60s（原 30s 与「LAN 1.5s/2s + P2P 8s + Relay
  挂接 + 首条 RPC 15s」串行预算重叠，正常慢网会在首条 RPC 尚未返回时被外层计时器
  截断误报「未在 30 秒内完成工作区挂接」）。
- 2026-12-17 真机：远端 Host 控制链路抖动/首连竞态会让挂接的首条 `/api/server-info`
  超时（连接已由 `resetConnection` 丢弃）、`relay detached` 或会话断链；原实现直接
  失败，用户需手动重试。`attachV3RemoteWorkspace` 的初次 `server-info` 与隧道建立
  （capability + `/ws/host`）遇到「远程 RPC 超时 / 远程连接已断开，请重试 /
  relay socket closed」时在旧连接已丢弃/关闭后自动重试一次（间隔 200ms），确定性
  错误不重试。
- 2026-12-17 真机「发消息很慢很卡」：远程工作区空闲约 4 分钟后首条消息触发
  `/api/rpc-host-capability` 时，缓存的 Relay 数据面已被 NAT/LB 静默断开，RPC 等满
  15s 超时才丢弃连接重连；重连又可能再等 8s P2P 协商（且旧 Host 定时器会再次杀连接），
  造成数十秒卡顿。修复：业务 `ping/pong` 20s 保活 + 10s 看门狗主动发现半开连接；
  工作区挂接的 `server-info` / `capability` RPC 超时由 15s 缩到 8s；P2P 冷却窗改为
  完整 60s 时间窗（降级 Relay 成功后不清除，仅 P2P 成功建链清除），避免连续重连反复
  支付 8s 协商与旧 Host 定时器风险。桌面选路把 LAN 探测与 P2P 协商改为并发启动
  （仍 LAN 优先，LAN 命中即取消 P2P），回落 Relay 的等待从 10s+ 降到 8s 以内，
  也避免首连撞上旧 Host 的 10.5s 残留选路定时器。

仍在进行：

- 媒体与工作区隧道均已支持重开；Control 中断后不保留服务端 lease，由客户端重开
  隧道/重新发起会话恢复（工作区重放 Initialize，远程桌面按票据重连）。
- Web 客户端：`@mode/remote-core/web` 已提供 Noise/X25519、`WebControlLink`
  （Control + Relay + 业务帧 + 自动重连）和 `WebAccountClient`
  （身份/注册/刷新/目录/GitHub Device Flow 代理）；`/v3` 页面已提供登录、设备目录、
  加密 RPC 与工作区隧道连通测试。远程桌面主控原语 `createWebRemoteDesktopSession`
  已落地（HTTP 桥 + 双 `remote.ws` 隧道 + `nativeMediaSession.openSocket` 注入，
  信令状态机与桌面 Host 共用），`/v3` 已挂载远程桌面页并复用现有会话面。
  工作区的**接入逻辑**已落地（`openWebWorkspace` 走 `/ws/host` 隧道），独立工作区
  页面见 [remote-control-v3-web.md](./remote-control-v3-web.md)（该文已标记实现；
  本文件此前写「仍待实现」属过期表述）。
- WebRTC/P2P：Node（werift）与浏览器（RTCPeerConnection）均已落地，含回落。
  LAN direct 已落地；LAN 监听可选 TLS（提供受信任 key/cert 时
  `https/wss`，地址以 `wss://` 进入目录，自签名不支持），未配置时仍为明文 WS。Control 中断
  后的会话恢复走客户端路径：工作区重开 `/ws/host` 隧道并按新 Initialize 重放订阅，
  远程桌面按票据重连媒体/重新发起会话；服务端不保留业务 lease。
- 跨账号配对已下线（2026-11-12）：统一个人账号体系。历史规格
  [remote-control-v3-pairing.md](./remote-control-v3-pairing.md) 仅作归档。
- v2 旧模块删除：v2 `ICloudAccountService` 与账号 UI 已删除；`packages/cloud-relay`
  目录令牌/`/d` 数据面、LAN Bearer、远控票据仍需 LAN 路径替代后删除。
- 生产 TLS 已支持进程内终止（`tls.key/cert` 或 `MODE_REMOTE_TLS_*_FILE`，URL/Relay 自动
  切到 https/wss）；反向代理仍可用于统一入口。`/metrics` 已暴露 Control 连接数、逻辑
  连接数、Relay 帧/字节与 API 请求计数（需 `MODE_REMOTE_METRICS_TOKEN`），`/ready`
  提供 DB 探针；SQLite schema 使用 `PRAGMA user_version` 做幂等迁移。全局限流目前仍只有
  固定窗口，未接 tracing。
- v3 远程桌面与远程工作区依赖被控 Host 的**本机 loopback HTTP/WS 服务**；该服务
  默认常驻，与「允许局域网直连」解耦（2026-11-19）。只有服务尚未完成初始化时 HTTP 桥
  才返回 `HOST_LOCAL_API_UNAVAILABLE`。
