/**
 * 路径定性（remote-control-v3 §5.2.1）：同一份 stats 快照必须判出
 * lan / p2p / turn，并正确区分「物理局域网」与 Tailscale/CGNAT 这类 overlay。
 *
 * 这里的报告形状照 werift 的 `getStats()` 构造（`type` + `id` + 引用 id），
 * 浏览器原生 `RTCStatsReport` 同为 Map 形态，因此同一套判定两端通用。
 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  detectPathMode,
  summarizeAddress,
  summarizeIceCandidate,
  type StatsReportLike,
} from "../src/domain/pathDiagnostics.js";

interface CandidateSpec {
  id: string;
  type: "local-candidate" | "remote-candidate";
  candidateType: string;
  address: string;
  port?: number;
}

interface PairSpec {
  id?: string;
  localCandidateId: string;
  remoteCandidateId: string;
  /** "selected" | "nominated" | "none" */
  mark?: "selected" | "nominated" | "none";
  state?: string;
  rttSeconds?: number;
}

function report(input: {
  candidates: CandidateSpec[];
  pairs: PairSpec[];
  selectedPairId?: string;
}): StatsReportLike {
  const entries: Array<[string, Record<string, unknown>]> = [];
  for (const candidate of input.candidates) {
    entries.push([
      `stats-${candidate.id}`,
      {
        type: candidate.type,
        id: candidate.id,
        candidateType: candidate.candidateType,
        address: candidate.address,
        ...(candidate.port === undefined ? {} : { port: candidate.port }),
      },
    ]);
  }
  for (const [index, pair] of input.pairs.entries()) {
    const id = pair.id ?? `pair-${index}`;
    entries.push([
      `stats-${id}`,
      {
        type: "candidate-pair",
        id,
        localCandidateId: pair.localCandidateId,
        remoteCandidateId: pair.remoteCandidateId,
        state: pair.state ?? "succeeded",
        ...(pair.mark === "selected" ? { selected: true } : {}),
        ...(pair.mark === "nominated" ? { nominated: true } : {}),
        ...(pair.rttSeconds === undefined ? {} : { currentRoundTripTime: pair.rttSeconds }),
      },
    ]);
  }
  if (input.selectedPairId !== undefined) {
    entries.push([
      "stats-transport",
      { type: "transport", id: "transport", selectedCandidatePairId: input.selectedPairId },
    ]);
  }
  return entries;
}

test("同网段 host↔host 判为 lan", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "host", address: "192.168.1.10" },
        { id: "r1", type: "remote-candidate", candidateType: "host", address: "192.168.1.20" },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected" }],
    }),
  );
  assert.equal(diagnostics?.mode, "lan");
  assert.equal(diagnostics?.localAddressScope, "private");
});

test("公网 srflx 打洞判为 p2p，不算 lan", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "srflx", address: "203.0.113.7" },
        { id: "r1", type: "remote-candidate", candidateType: "host", address: "198.51.100.9" },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected" }],
    }),
  );
  assert.equal(diagnostics?.mode, "p2p");
});

test("任一侧 relay 判为 turn", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "relay", address: "192.0.2.5" },
        { id: "r1", type: "remote-candidate", candidateType: "srflx", address: "198.51.100.9" },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected" }],
    }),
  );
  assert.equal(diagnostics?.mode, "turn");
});

test("Tailscale 地址判为 p2p 而不是 lan", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "host", address: "100.101.102.103" },
        { id: "r1", type: "remote-candidate", candidateType: "host", address: "100.104.105.106" },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected" }],
    }),
  );
  assert.equal(diagnostics?.mode, "p2p");
  assert.equal(diagnostics?.localAddressScope, "cgnat");

  const ipv6 = detectPathMode(
    report({
      candidates: [
        {
          id: "l1",
          type: "local-candidate",
          candidateType: "host",
          address: "fd7a:115c:a1e0:ab12:4843:cd96:6260:1234",
        },
        {
          id: "r1",
          type: "remote-candidate",
          candidateType: "host",
          address: "fd7a:115c:a1e0:ab12:4843:cd96:6260:5678",
        },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected" }],
    }),
  );
  assert.equal(ipv6?.mode, "p2p");
});

test("优先采用 transport.selectedCandidatePairId 指定的对", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l-host", type: "local-candidate", candidateType: "host", address: "10.0.0.2" },
        { id: "r-host", type: "remote-candidate", candidateType: "host", address: "10.0.0.3" },
        { id: "l-relay", type: "local-candidate", candidateType: "relay", address: "203.0.113.5" },
        { id: "r-relay", type: "remote-candidate", candidateType: "srflx", address: "198.51.100.1" },
      ],
      pairs: [
        { id: "lan-pair", localCandidateId: "l-host", remoteCandidateId: "r-host" },
        {
          id: "turn-pair",
          localCandidateId: "l-relay",
          remoteCandidateId: "r-relay",
          mark: "nominated",
        },
      ],
      selectedPairId: "turn-pair",
    }),
  );
  assert.equal(diagnostics?.mode, "turn");
});

test("选中对缺失时返回 undefined，不猜 p2p", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "host", address: "10.0.0.2" },
        { id: "r1", type: "remote-candidate", candidateType: "host", address: "10.0.0.3" },
      ],
      pairs: [{ localCandidateId: "l1", remoteCandidateId: "r1", state: "in-progress" }],
    }),
  );
  assert.equal(diagnostics, undefined);
});

test("选中对只有一侧候选记录时不下结论（lan/p2p 需要两侧）", () => {
  // werift 实测会在 nominated 之后仍短暂缺一条候选记录：此时判 p2p 会把 LAN 误报。
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "r1", type: "remote-candidate", candidateType: "prflx", address: "120.239.196.3" },
      ],
      pairs: [{ localCandidateId: "missing-local", remoteCandidateId: "r1", mark: "nominated" }],
    }),
  );
  assert.equal(diagnostics, undefined);
});

test("只有一侧时仍能凭 relay 定性为 turn", () => {
  // relay 单侧即可定性，不要求另一侧候选已出现在 stats 里。
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "r1", type: "remote-candidate", candidateType: "relay", address: "203.0.113.9" },
      ],
      pairs: [{ localCandidateId: "missing-local", remoteCandidateId: "r1", mark: "nominated" }],
    }),
  );
  assert.equal(diagnostics?.mode, "turn");
  assert.equal(diagnostics?.localCandidateType, "unknown");
});

test("RTT 从秒换算为毫秒整数", () => {
  const diagnostics = detectPathMode(
    report({
      candidates: [
        { id: "l1", type: "local-candidate", candidateType: "host", address: "10.0.0.2" },
        { id: "r1", type: "remote-candidate", candidateType: "host", address: "10.0.0.3" },
      ],
      pairs: [
        { localCandidateId: "l1", remoteCandidateId: "r1", mark: "selected", rttSeconds: 0.0274 },
      ],
    }),
  );
  assert.equal(diagnostics?.currentRoundTripTimeMs, 27);
});

test("地址作用域分类覆盖 loopback/link-local/cgnat/reserved/unknown", () => {
  assert.equal(summarizeAddress("127.0.0.1").addressScope, "loopback");
  assert.equal(summarizeAddress("169.254.1.2").addressScope, "link-local");
  assert.equal(summarizeAddress("100.64.0.1").addressScope, "cgnat");
  assert.equal(summarizeAddress("240.0.0.1").addressScope, "reserved");
  assert.equal(summarizeAddress("172.16.5.5").addressScope, "private");
  assert.equal(summarizeAddress("172.32.5.5").addressScope, "public");
  assert.equal(summarizeAddress("fe80::1").addressScope, "link-local");
  assert.equal(summarizeAddress("::1").addressScope, "loopback");
  assert.equal(summarizeAddress("example.local").addressScope, "unknown");
  assert.equal(summarizeAddress(undefined).addressScope, "unknown");
});

test("candidate 字符串解析出类型与地址作用域", () => {
  const parsed = summarizeIceCandidate(
    "candidate:1 1 udp 2122260223 192.168.0.9 54321 typ host generation 0",
  );
  assert.equal(parsed.candidateType, "host");
  assert.equal(parsed.addressScope, "private");
  assert.equal(parsed.addressFamily, "ipv4");

  const relay = summarizeIceCandidate("candidate:2 1 udp 1 203.0.113.9 3478 typ relay");
  assert.equal(relay.candidateType, "relay");
  assert.equal(relay.addressScope, "public");
});
