import assert from "node:assert/strict";
import test from "node:test";

import type { ConversationTopicFrame } from "@mode/shared/mode-protocol-v4";

import {
  isLegacyWatermarkDeltaFrame,
  legacyDeltaFrameIsTerminal,
} from "../src/v4/legacyConversationFrames.js";

function deltaFrame(
  fromSeq: number,
  toSeq: number,
  deltas: unknown[],
): ConversationTopicFrame {
  return {
    topic: "conversation/sess_1",
    subscriptionId: "sub-1",
    fromSeq,
    toSeq,
    sentAt: 1,
    payload: { kind: "deltas", deltas },
  } as unknown as ConversationTopicFrame;
}

const terminalPatch = {
  op: "state.updated",
  patch: {
    control: {
      phase: "draft",
      sessionEnded: false,
      canStop: false,
      stopState: "idle",
      stopTargetKind: "unknown",
      activeWorks: [],
      lastError: null,
      apiRetry: null,
    },
  },
};

const runningPatch = {
  op: "state.updated",
  patch: {
    control: {
      phase: "running",
      sessionEnded: false,
      canStop: true,
      stopState: "stoppable",
      stopTargetKind: "assistant",
      activeWorks: [],
      lastError: null,
      apiRetry: null,
    },
  },
};

test("旧 Host fromSeq===toSeq 的 delta 帧被识别为 legacy 水位帧", () => {
  assert.equal(isLegacyWatermarkDeltaFrame(deltaFrame(5, 5, [runningPatch])), true);
  assert.equal(isLegacyWatermarkDeltaFrame(deltaFrame(5, 6, [runningPatch])), false);
  assert.equal(isLegacyWatermarkDeltaFrame(deltaFrame(0, 0, [runningPatch])), true);
});

test("旧 Host 终态帧（canStop=false）与流式帧区分，终态交给 recovery 快照", () => {
  assert.equal(legacyDeltaFrameIsTerminal(deltaFrame(9, 9, [terminalPatch])), true);
  assert.equal(legacyDeltaFrameIsTerminal(deltaFrame(8, 8, [runningPatch])), false);
  assert.equal(
    legacyDeltaFrameIsTerminal(deltaFrame(9, 9, [{ op: "row.delta", rowId: 1, path: "text", append: "x" }])),
    false,
  );
});
