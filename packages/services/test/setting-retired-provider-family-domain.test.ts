// 已下线 `providerFamilyDomain` 的读取边界清理（settingService.read 的前置步骤）。
//
// 背景：`providerFamilyDomainSchema` 去智谱化后只剩 `"zai" | "bigmodel"` 两个**已下线**
// 取值。存量 setting.json 里可能有别的历史值，而 `settingService.read` 用
// `appSettingsSchema.safeParse(...)`，任一字段非法就整体 `return defaultSettings()`
// ——主题、快捷键、最近工作区、模型选择全部丢失。实测启动日志里
// `read failed schema validation ... providerFamilyDomain: Invalid option` 即此形态。
//
// `purgeRetiredProviderFamilyDomain` 在读取边界丢掉该键，不让退役字段陪葬整份配置。
import assert from "node:assert/strict";
import test from "node:test";

import { appSettingsSchema } from "@mode/shared";

const { purgeRetiredProviderFamilyDomain } = await import(
  "../src/setting/legacyAccountConnectionSettings.js"
);

test("已下线取值被移除，其余字段原样保留", () => {
  const input = {
    lastActiveTabIndex: 3,
    providerFamilyDomain: "legacy-zhipu",
    memoryEnabled: true,
  };
  const output = purgeRetiredProviderFamilyDomain(input) as Record<string, unknown>;
  assert.equal(Object.hasOwn(output, "providerFamilyDomain"), false, "退役字段必须被移除");
  assert.equal(output.memoryEnabled, true, "其它字段不受影响");
  assert.equal(output.lastActiveTabIndex, 3, "其它字段不受影响");
});

test("合法保留值不动（zai / bigmodel）", () => {
  for (const value of ["zai", "bigmodel"]) {
    const input = { providerFamilyDomain: value };
    const output = purgeRetiredProviderFamilyDomain(input) as Record<string, unknown>;
    assert.equal(output.providerFamilyDomain, value, `${value} 是 schema 合法值，应保留`);
  }
});

test("没有该键时返回原对象（不改写、不产生新对象）", () => {
  const input = { lastActiveTabIndex: 1 };
  assert.equal(purgeRetiredProviderFamilyDomain(input), input, "无该键应原样返回");
});

test("非对象输入原样返回（数组 / null / 标量）", () => {
  assert.equal(purgeRetiredProviderFamilyDomain(null), null);
  assert.deepEqual(purgeRetiredProviderFamilyDomain([1, 2]), [1, 2]);
  assert.equal(purgeRetiredProviderFamilyDomain("x"), "x");
});

test("清理后整份设置能通过 schema 校验（回归：不再整体回退默认值）", () => {
  // 模拟存量文件：一个已下线取值 + 几个 schema 里真实存在的用户设置。
  // 字段名不能想当然——`theme` 属于 UI 偏好，不在 AppSettings 里。
  const legacy = {
    providerFamilyDomain: "retired-value",
    lastActiveTabIndex: 2,
    nativeSearchEnhancementsEnabled: false,
    memoryEnabled: true,
  };
  // 未清理时，schema 校验必然失败（这正是缺陷）。
  assert.equal(appSettingsSchema.safeParse(legacy).success, false, "未清理时应校验失败");
  // 清理后必须通过，且用户设置存活。
  const parsed = appSettingsSchema.safeParse(purgeRetiredProviderFamilyDomain(legacy));
  assert.equal(parsed.success, true, "清理后必须能通过校验");
  if (parsed.success) {
    assert.equal(parsed.data.lastActiveTabIndex, 2, "用户最近 tab 必须保留");
    assert.equal(parsed.data.nativeSearchEnhancementsEnabled, false, "用户开关必须保留");
    assert.equal(parsed.data.memoryEnabled, true, "用户开关必须保留");
  }
});
