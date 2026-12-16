/**
 * P2P 数据面的路径定性（remote-control-v3 §5.2.1）。
 *
 * 输入是 WebRTC `getStats()` 的报告项（只读快照），输出是 `PathMode`：
 * DataChannel 打通后究竟走的是物理局域网、公网直连打洞，还是 TURN 中继。
 * 纯函数，不持有连接、不做 IO；适配器只负责取 stats，判定只在这里。
 *
 * 为何单独一层：`transport.selected` 只能表达 p2p/lan/relay 三档，而 `turn` 是
 * p2p 档位内部的路径定性。没有这层就只能靠抓包判断有没有走 TURN。
 */

/** 状态条与日志用的路径定性；`turn` 是 p2p 档位的子形态。 */
export type PathMode = "lan" | "p2p" | "turn";

export type AddressScope =
  | "loopback"
  | "link-local"
  | "private"
  | "cgnat"
  | "public"
  | "reserved"
  | "unknown";

export type AddressFamily = "ipv4" | "ipv6" | "unknown";

export type IceCandidateType = "host" | "srflx" | "prflx" | "relay" | "unknown";

export interface CandidateSummary {
  candidateType: IceCandidateType;
  addressFamily: AddressFamily;
  addressScope: AddressScope;
}

/** 路径诊断结果：只含可安全落日志的定性字段，不含 IP/端口/凭据。 */
export interface PathDiagnostics {
  mode: PathMode;
  localCandidateType: IceCandidateType;
  remoteCandidateType: IceCandidateType;
  localAddressScope: AddressScope;
  remoteAddressScope: AddressScope;
  /** 选中候选对的 RTT（毫秒，四舍五入）；stats 未提供时缺省。 */
  currentRoundTripTimeMs?: number;
}

/**
 * `getStats()` 的最小结构：浏览器与 werift 都是 `Map<id, record>` 形态，
 * 因此只依赖可迭代的 `[id, record]` 对，不绑定具体实现。
 */
export type StatsReportLike = Iterable<readonly [string, unknown]>;

const IPV4_RE = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/u;

/** 地址 → 作用域。无法解析、缺字段、mDNS `.local` 等一律 `unknown`。 */
export function summarizeAddress(address: string | undefined): {
  addressFamily: AddressFamily;
  addressScope: AddressScope;
} {
  if (address === undefined || address.length === 0) {
    return { addressFamily: "unknown", addressScope: "unknown" };
  }
  if (address.includes(":")) {
    return {
      addressFamily: "ipv6",
      addressScope: summarizeIpv6Scope(address.toLowerCase()),
    };
  }
  const match = IPV4_RE.exec(address);
  if (match === null) {
    // mDNS 隐去的主机名（`*.local`）解析不出作用域；由调用方按 prflx 形状处理。
    return { addressFamily: "unknown", addressScope: "unknown" };
  }
  const octets = match.slice(1, 5).map((part) => Number(part));
  if (octets.some((octet) => !Number.isInteger(octet) || octet < 0 || octet > 255)) {
    return { addressFamily: "unknown", addressScope: "unknown" };
  }
  return {
    addressFamily: "ipv4",
    addressScope: summarizeIpv4Scope(octets as [number, number, number, number]),
  };
}

function summarizeIpv4Scope(octets: [number, number, number, number]): AddressScope {
  const [a, b] = octets;
  if (a === 127) return "loopback";
  if (a === 169 && b === 254) return "link-local";
  // 100.64.0.0/10：CGNAT 与 Tailscale 的 IPv4 段，属 overlay 网而不是物理局域网。
  if (a === 100 && b >= 64 && b <= 127) return "cgnat";
  if (a === 10) return "private";
  if (a === 192 && b === 168) return "private";
  if (a === 172 && b >= 16 && b <= 31) return "private";
  if (a === 0 || a >= 224) return "reserved";
  return "public";
}

function summarizeIpv6Scope(address: string): AddressScope {
  if (address === "::1") return "loopback";
  if (address.startsWith("fe80:")) return "link-local";
  // Tailscale 的 IPv6 是 fd7a:115c:a1e0::/48：ULA 形状但属 overlay，按 cgnat 归类。
  if (address.startsWith("fd7a:115c:a1e0:")) return "cgnat";
  if (address.startsWith("fc") || address.startsWith("fd")) return "private";
  if (address.startsWith("ff")) return "reserved";
  return "public";
}

/** ICE candidate 字符串 → 候选类型与地址作用域（`candidate:… typ host raddr …`）。 */
export function summarizeIceCandidate(candidate: string | undefined): CandidateSummary {
  if (candidate === undefined) {
    return { candidateType: "unknown", addressFamily: "unknown", addressScope: "unknown" };
  }
  const parts = candidate.trim().replace(/^candidate:/u, "").split(/\s+/u);
  const typeIndex = parts.indexOf("typ");
  const rawType = typeIndex >= 0 ? parts[typeIndex + 1] : undefined;
  const candidateType: IceCandidateType =
    rawType === "host" || rawType === "srflx" || rawType === "prflx" || rawType === "relay"
      ? rawType
      : "unknown";
  // 第 5 个字段（index 4）是地址；mDNS 隐藏地址时是 `*.local`。
  return { candidateType, ...summarizeAddress(parts[4]) };
}

function recordOf(entry: unknown): Record<string, unknown> | null {
  return typeof entry === "object" && entry !== null ? (entry as Record<string, unknown>) : null;
}

function stringField(entry: Record<string, unknown>, key: string): string | undefined {
  const value = entry[key];
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

function numberField(entry: Record<string, unknown>, key: string): number | undefined {
  const value = entry[key];
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function candidateTypeOf(value: string | undefined): IceCandidateType {
  return value === "host" || value === "srflx" || value === "prflx" || value === "relay"
    ? value
    : "unknown";
}

function isLocalScope(scope: AddressScope): boolean {
  return scope === "private" || scope === "link-local" || scope === "loopback";
}

function isExplicitlyNonLanScope(scope: AddressScope): boolean {
  return scope === "public" || scope === "cgnat" || scope === "reserved";
}

/**
 * 选中候选对是否为物理局域网：host↔host 且都不是明确非局域网作用域，
 * 或 host(private) + prflx(unknown)（libwebrtc 的 mDNS 隐址形状）。
 */
function isLanPair(
  localType: IceCandidateType,
  remoteType: IceCandidateType,
  localScope: AddressScope,
  remoteScope: AddressScope,
): boolean {
  if (localType === "host" && remoteType === "host") {
    return !isExplicitlyNonLanScope(localScope) && !isExplicitlyNonLanScope(remoteScope);
  }
  return (
    (localType === "host" &&
      isLocalScope(localScope) &&
      remoteType === "prflx" &&
      remoteScope === "unknown") ||
    (remoteType === "host" &&
      isLocalScope(remoteScope) &&
      localType === "prflx" &&
      localScope === "unknown")
  );
}

interface CandidatePairEntry {
  id: string;
  localCandidateId?: string;
  remoteCandidateId?: string;
  selected: boolean;
  nominated: boolean;
  succeeded: boolean;
  currentRoundTripTime?: number;
}

function toCandidatePair(id: string, record: Record<string, unknown>): CandidatePairEntry {
  return {
    id,
    ...(stringField(record, "localCandidateId") === undefined
      ? {}
      : { localCandidateId: stringField(record, "localCandidateId") as string }),
    ...(stringField(record, "remoteCandidateId") === undefined
      ? {}
      : { remoteCandidateId: stringField(record, "remoteCandidateId") as string }),
    selected: record["selected"] === true,
    nominated: record["nominated"] === true,
    succeeded: record["state"] === "succeeded",
    ...(numberField(record, "currentRoundTripTime") === undefined
      ? {}
      : { currentRoundTripTime: numberField(record, "currentRoundTripTime") as number }),
  };
}

/**
 * 从 stats 里读出选中候选对并定性。
 *
 * 选中对的来源按可信度排序：`transport.selectedCandidatePairId` → 带
 * `selected: true` 的 pair → `nominated && state === "succeeded"` 的 pair。
 * 都拿不到时返回 `undefined`，由调用方决定是否重试或按 p2p 兜底。
 */
export function detectPathMode(stats: StatsReportLike): PathDiagnostics | undefined {
  const candidates = new Map<string, Record<string, unknown>>();
  const pairs: CandidatePairEntry[] = [];
  const selectedPairIds = new Set<string>();

  for (const [reportId, entry] of stats) {
    const record = recordOf(entry);
    if (record === null) continue;
    const type = record["type"];
    if (type === "local-candidate" || type === "remote-candidate") {
      const id = record["id"];
      if (typeof id === "string") candidates.set(id, record);
      continue;
    }
    if (type === "candidate-pair") {
      const id = typeof record["id"] === "string" ? record["id"] : reportId;
      pairs.push(toCandidatePair(id, record));
      continue;
    }
    if (type === "transport") {
      const selectedId = record["selectedCandidatePairId"];
      if (typeof selectedId === "string") selectedPairIds.add(selectedId);
    }
  }

  const ordered: CandidatePairEntry[] = [
    ...pairs.filter((pair) => selectedPairIds.has(pair.id)),
    ...pairs.filter((pair) => pair.selected),
    ...pairs.filter((pair) => pair.nominated && pair.succeeded && !pair.selected),
  ];

  for (const pair of ordered) {
    const local = pair.localCandidateId === undefined ? undefined : candidates.get(pair.localCandidateId);
    const remote =
      pair.remoteCandidateId === undefined ? undefined : candidates.get(pair.remoteCandidateId);
    if (local === undefined && remote === undefined) continue;

    const localType = candidateTypeOf(stringField(local ?? {}, "candidateType"));
    const remoteType = candidateTypeOf(stringField(remote ?? {}, "candidateType"));
    const localAddress = summarizeAddress(
      stringField(local ?? {}, "address") ?? stringField(local ?? {}, "ip"),
    );
    const remoteAddress = summarizeAddress(
      stringField(remote ?? {}, "address") ?? stringField(remote ?? {}, "ip"),
    );

    // relay 任一侧即可定性，不依赖另一侧候选记录是否已出现在 stats 里。
    if (localType === "relay" || remoteType === "relay") {
      return {
        mode: "turn",
        localCandidateType: localType,
        remoteCandidateType: remoteType,
        localAddressScope: localAddress.addressScope,
        remoteAddressScope: remoteAddress.addressScope,
        ...(pair.currentRoundTripTime === undefined
          ? {}
          : { currentRoundTripTimeMs: Math.round(pair.currentRoundTripTime * 1000) }),
      };
    }

    // 判断 lan 还是 p2p 需要两侧候选都存在：只有一侧时无法区分物理局域网与公网打洞。
    // 此时不下结论（返回 undefined 让调用方重试），避免把 LAN 通道误报成 p2p——
    // werift 会在选中对已 nominated 之后仍短暂缺一条候选记录，实测可复现。
    if (local === undefined || remote === undefined) continue;

    return {
      mode: isLanPair(localType, remoteType, localAddress.addressScope, remoteAddress.addressScope)
        ? "lan"
        : "p2p",
      localCandidateType: localType,
      remoteCandidateType: remoteType,
      localAddressScope: localAddress.addressScope,
      remoteAddressScope: remoteAddress.addressScope,
      ...(pair.currentRoundTripTime === undefined
        ? {}
        : { currentRoundTripTimeMs: Math.round(pair.currentRoundTripTime * 1000) }),
    };
  }
  return undefined;
}
