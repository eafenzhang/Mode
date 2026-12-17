import type { ConversationTopicFrame } from "@mode/shared/mode-protocol-v4";

/**
 * 旧 Host（2026-12-17 区间记账修复之前）的 conversation delta 帧把 fromSeq/toSeq
 * 都写成 event.seq（fromSeq === toSeq），Renderer 不能把它当普通断档丢弃，否则每个
 * 流式 chunk 都触发 recovery，页面只能等最终快照一次性出现。
 */
export function isLegacyWatermarkDeltaFrame(frame: ConversationTopicFrame): boolean {
  return frame.payload.kind === "deltas" && frame.fromSeq === frame.toSeq;
}

/**
 * 旧 Host 的终态帧（turn 完成/失败）会带空字段整行 upsert（空文本/空工具入参）并沿用
 * 旧水位记账；这类帧不直接应用，交给调用方请求 recovery 快照拿持久化完整行。
 */
export function legacyDeltaFrameIsTerminal(frame: ConversationTopicFrame): boolean {
  if (frame.payload.kind !== "deltas") return false;
  return frame.payload.deltas.some(
    (delta) => delta.op === "state.updated" && delta.patch.control?.canStop === false,
  );
}
