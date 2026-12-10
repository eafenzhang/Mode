import assert from "node:assert/strict";
import test, { after } from "node:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

// 群授权服务端操作（A+ 群规则 4/5）：pending 由入站发现，approve 后变 approved；
// reject/remove 删除授权并清空该群历史。测试走真实 services 图与落盘文件，
// 覆盖 mutateConfig 的持久化结果，而不是只测内存返回值。

const dataDir = mkdtempSync(join(tmpdir(), "mode-bot-group-permission-"));
process.env.MODE_DATA_BASE_DIR = dataDir;
process.env.MODE_DESKTOP_HOME_DIR = dataDir;

const repoRoot = fileURLToPath(new URL("../../../", import.meta.url));
const shared = await import("@mode/shared");
const node = await import("@mode/services/node");
const services = await import("@mode/services");

const BOT_ID = "bot-1";

/**
 * 等待群历史落盘到满足断言。
 *
 * 落盘有 2s 去抖（`BOT_GROUP_HISTORY_FLUSH_DEBOUNCE_MS`），而"去抖到点 + 实际写盘完成"
 * 还要再花时间：固定 `sleep(2_100)` 只留 100ms 余量，并行跑测试套件（同文件多 test、
 * `bot-group-history-store.test.ts` 同时写盘）时会被调度延迟吃掉，表现为随机的
 * "历史文件里什么都没有"。这里改成轮询真值：条件满足立刻返回，超时才报错并带上最后一次
 * 读到的内容，失败信息也能直接指出是"没写"还是"写错了"。
 */
async function waitForGroupHistory(
  configDir: string,
  predicate: (history: { bots: Record<string, Record<string, unknown[]>> }) => boolean,
  what: string,
): Promise<{ bots: Record<string, Record<string, unknown[]>> }> {
  const deadline = Date.now() + 15_000;
  let lastError: unknown;
  while (Date.now() < deadline) {
    try {
      const history = JSON.parse(
        readFileSync(join(configDir, "bot-group-history.v1.json"), "utf8"),
      ) as { bots: Record<string, Record<string, unknown[]>> };
      if (predicate(history)) {
        return history;
      }
    } catch (error) {
      // 文件还没被创建/正在被原子替换：继续等，最后一次错误用于超时报错。
      lastError = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(
    `等待群历史超时（${what}）：${
      lastError instanceof Error ? lastError.message : "条件始终不满足"
    }`,
  );
}

function buildBotConfig() {
  return shared.botsConfigFileSchema.parse({
    version: 3,
    bots: [
      {
        id: BOT_ID,
        name: BOT_ID,
        // 关闭运行时连接：本用例只验证配置与群历史，不需要真实通道。
        enabled: false,
        provider: "wecom",
        allowedWorkspaces: ["*"],
        allowedCommands: {
          status: true,
          new: true,
          workspace: true,
          model: true,
          mode: true,
          thoughtLevel: true,
          reply: true,
        },
        currentOptions: {},
        replyMode: "streaming_card",
        groupChat: {
          activation: "mention",
          permissions: [
            {
              groupId: "group-A",
              groupName: "Group A",
              platform: "wecom",
              status: "pending",
              discoveredAt: 1,
            },
            {
              groupId: "group-B",
              groupName: "Group B",
              platform: "wecom",
              status: "pending",
              discoveredAt: 2,
            },
          ],
        },
      },
    ],
  });
}

let hostServices: Awaited<ReturnType<typeof node.createLocalServices>> | null = null;

after(async () => {
  if (hostServices) {
    await node.disposeServiceResourcesAndWait(hostServices).catch(() => undefined);
  }
  try {
    rmSync(dataDir, { recursive: true, force: true });
  } catch {
    // best-effort；Windows 句柄晚释放不应把测试判红。
  }
});

function readPersistedConfig() {
  const raw = JSON.parse(
    readFileSync(join(node.getAppConfigDir(), "bot-config.v3.json"), "utf8"),
  ) as { bots: Array<{ groupChat?: { permissions?: Array<{ groupId: string; status: string }> } }> };
  return raw.bots.find(() => true);
}

test("approve/reject/remove：配置持久化、缺失群报错、拒绝/移除清空群历史", async () => {
  const configDir = node.getAppConfigDir();
  mkdirSync(configDir, { recursive: true });
  writeFileSync(
    join(configDir, "bot-config.v3.json"),
    `${JSON.stringify(buildBotConfig(), null, 2)}\n`,
  );
  writeFileSync(
    join(configDir, "bot-group-history.v1.json"),
    `${JSON.stringify({
      version: 1,
      bots: {
        [BOT_ID]: {
          "group-A": [{ text: "a-before-approve", at: 1 }],
          "group-B": [{ text: "b-before-reject", at: 2 }],
        },
      },
    })}\n`,
  );

  hostServices = await node.createLocalServices({
    modeBuiltinProviderConfigFilePath: join(repoRoot, "config/provider/mode-builtin.json"),
  });
  const botsService = hostServices.get(services.IBotsService);

  // 未发现的群不能直接批准。
  await assert.rejects(
    () => botsService.approveBotGroup({ botId: BOT_ID, groupId: "missing-group" }),
    /Group not found/,
  );

  const approved = await botsService.approveBotGroup({ botId: BOT_ID, groupId: "group-A" });
  assert.equal(
    approved.groupChat?.permissions?.find((permission) => permission.groupId === "group-A")?.status,
    "approved",
  );
  assert.equal(
    approved.groupChat?.permissions?.find((permission) => permission.groupId === "group-B")?.status,
    "pending",
    "批准一个群不能影响其他待审批群",
  );
  assert.equal(
    readPersistedConfig().groupChat?.permissions?.find(
      (permission) => permission.groupId === "group-A",
    )?.status,
    "approved",
    "批准结果必须落盘",
  );

  const rejected = await botsService.rejectBotGroup({ botId: BOT_ID, groupId: "group-B" });
  assert.equal(
    rejected.groupChat?.permissions?.some((permission) => permission.groupId === "group-B"),
    false,
    "拒绝后授权记录必须删除",
  );

  const removed = await botsService.removeBotGroup({ botId: BOT_ID, groupId: "group-A" });
  assert.equal(removed.groupChat?.permissions?.length, 0, "移除后不应残留授权");

  // 群历史落盘有 2s 去抖；轮询到"两个群都被清空"为止（见 waitForGroupHistory 的说明）。
  const history = await waitForGroupHistory(
    configDir,
    (snapshot) =>
      snapshot.bots[BOT_ID]?.["group-A"] === undefined &&
      snapshot.bots[BOT_ID]?.["group-B"] === undefined,
    "拒绝/移除必须清空群 A 与群 B 历史",
  );
  assert.equal(history.bots[BOT_ID]?.["group-A"], undefined, "拒绝/移除必须清空群 A 历史");
  assert.equal(history.bots[BOT_ID]?.["group-B"], undefined, "拒绝必须清空群 B 历史");
});

test("群发现：首次群消息登记 pending；重复发现不重复登记；未授权只记历史", async () => {
  const configDir = node.getAppConfigDir();
  const current = JSON.parse(
    readFileSync(join(configDir, "bot-config.v3.json"), "utf8"),
  ) as { bots: Array<Record<string, unknown>> };
  current.bots.push({
    ...buildBotConfig().bots[0],
    id: "bot-2",
    name: "bot-2",
    enabled: true,
    groupChat: { activation: "mention" },
  });
  writeFileSync(join(configDir, "bot-config.v3.json"), `${JSON.stringify(current, null, 2)}\n`);

  const botsService = hostServices!.get(services.IBotsService);
  const inbound = (providerUserId: string, providerMessageId: string) => ({
    botId: "bot-2",
    text: "hi",
    actor: {
      provider: "wecom" as const,
      botId: "bot-2",
      providerUserId,
      chatType: "group" as const,
      chatId: "group-new",
      isMention: true,
      providerMessageId,
    },
  });

  assert.deepEqual(await botsService.handleInboundMessage(inbound("stranger-1", "m1")), []);
  assert.deepEqual(await botsService.handleInboundMessage(inbound("stranger-2", "m2")), []);

  const config = await botsService.getConfig();
  const permissions =
    config.bots.find((bot) => bot.id === "bot-2")?.groupChat?.permissions ?? [];
  assert.equal(
    permissions.filter((permission) => permission.groupId === "group-new").length,
    1,
    "同一群的多条消息只能登记一条 pending",
  );
  assert.equal(permissions[0]?.status, "pending");

  const history = await waitForGroupHistory(
    configDir,
    (snapshot) => (snapshot.bots["bot-2"]?.["group-new"]?.length ?? 0) >= 2,
    "未授权群消息只写历史，且两条都保留",
  );
  assert.equal(
    history.bots["bot-2"]?.["group-new"]?.length,
    2,
    "未授权群消息只写历史，且两条都保留",
  );
});

test("已批准群：非 @ 静默入历史；@ 后任何成员进入触发链路", async () => {
  const configDir = node.getAppConfigDir();
  const current = JSON.parse(
    readFileSync(join(configDir, "bot-config.v3.json"), "utf8"),
  ) as { bots: Array<Record<string, unknown>> };
  current.bots.push({
    ...buildBotConfig().bots[0],
    id: "bot-3",
    name: "bot-3",
    enabled: true,
    allowedWorkspaces: ["*"],
    groupChat: {
      activation: "mention",
      permissions: [
        {
          groupId: "group-live",
          groupName: "Live group",
          platform: "wecom",
          status: "approved",
          discoveredAt: 1,
        },
      ],
    },
  });
  writeFileSync(join(configDir, "bot-config.v3.json"), `${JSON.stringify(current, null, 2)}\n`);

  const botsService = hostServices!.get(services.IBotsService);
  const inbound = (providerUserId: string, providerMessageId: string, isMention: boolean) => ({
    botId: "bot-3",
    text: "hi",
    actor: {
      provider: "wecom" as const,
      botId: "bot-3",
      providerUserId,
      chatType: "group" as const,
      chatId: "group-live",
      isMention,
      providerMessageId,
    },
  });

  // 已批准群 + mention 模式：没有 @ 证据只写历史，不产生回复。
  assert.deepEqual(await botsService.handleInboundMessage(inbound("stranger-1", "m1", false)), []);

  // 已批准群 + @：任何成员都能通过群闸门；本用例没有可用工作区，
  // 因此停在 noWorkspaceAllowed，而不是被私聊绑定关系静默丢弃。
  const mentioned = await botsService.handleInboundMessage(inbound("stranger-2", "m2", true));
  assert.ok(mentioned.length > 0, "已批准群被 @ 后必须进入触发链路，不能静默");

  const config = await botsService.getConfig();
  const permissions =
    config.bots.find((bot) => bot.id === "bot-3")?.groupChat?.permissions ?? [];
  assert.equal(permissions.length, 1, "已批准群不应再被登记为 pending");
  assert.equal(permissions[0]?.status, "approved");

  const history = await waitForGroupHistory(
    configDir,
    (snapshot) => (snapshot.bots["bot-3"]?.["group-live"]?.length ?? 0) >= 1,
    "只有未 @ 的消息进入群历史，@ 触发的消息不重复写入",
  );
  assert.equal(
    history.bots["bot-3"]?.["group-live"]?.length,
    1,
    "只有未 @ 的消息进入群历史，@ 触发的消息不重复写入",
  );
});
