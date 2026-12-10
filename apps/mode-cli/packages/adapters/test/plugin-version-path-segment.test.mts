// 插件缓存路径的版本段加固回归（docs/specs/plugin-sync-service.md §4d.2）。
// 源码从 ../dist 导入，先 build：pnpm --filter @mode/adapters build。
//
// 背景：`<version>` 取自安装包自带 plugin.json，属远程可控输入。白名单保留 `.`，
// 于是 `version:".."` 会通过 sanitizePluginId，再被 path.join 吃掉最后一段，
// 让安装目标从 cache/<mkt>/<name>/<version> 退化成 cache/<mkt>。
import assert from "node:assert/strict";
import { isAbsolute, join, relative, sep } from "node:path";
import test from "node:test";

import { toSafeVersionSegment } from "../dist/plugins/helpers.js";
import { getPluginCacheDir } from "../dist/plugins/marketplace.js";

const STORAGE = join(sep, "mode-storage");
const MARKET = "my-market";
const NAME = "my-plugin";

/**
 * 目标必须严格是 cache/<market>/<name>/<version> 的孙目录，不能上浮。
 *
 * 判据是**路径语义**而不是字面量：`..-..` 这种是合法的单级目录名（sanitize 把分隔符换成了
 * `-`），不算上浮；只有整段为 `.` / `..` 才会真的改变层级。
 */
function assertNestedUnderName(target: string): void {
  const rel = relative(join(STORAGE, "cache", MARKET, NAME), target);
  assert.ok(!isAbsolute(rel), `目标不应是绝对路径：${target}`);
  const segments = rel.split(/[\\/]/);
  assert.equal(segments.length, 1, `版本应只占一级路径段，实际：${rel}`);
  assert.ok(
    segments[0] !== "." && segments[0] !== "..",
    `版本段不得是当前/上级目录：${JSON.stringify(rel)}`,
  );
}

test("版本段：正常版本原样保留", () => {
  assert.equal(toSafeVersionSegment("1.2.3"), "1.2.3");
  assert.equal(toSafeVersionSegment("v0.0.143"), "v0.0.143");
  assert.equal(toSafeVersionSegment("1.0.0-beta.1"), "1.0.0-beta.1");
  assert.equal(toSafeVersionSegment(" 2.0.0 "), "2.0.0");
});

test("版本段：纯点与空白按未知版本兜底，不产生目录上浮", () => {
  for (const raw of [".", "..", "...", "....", "   ", ""]) {
    assert.equal(toSafeVersionSegment(raw), "0.0.0", `输入 ${JSON.stringify(raw)} 应兜底`);
  }
});

test("版本段：路径分隔符被替换为单级段，不会跳出插件目录", () => {
  for (const raw of ["../../../../.ssh", "a/b", "a\\b", "../.."]) {
    const segment = toSafeVersionSegment(raw);
    assert.ok(!segment.includes("/") && !segment.includes("\\"), `不应残留分隔符：${segment}`);
    assert.ok(segment !== ".." && !/^\.+$/.test(segment), `不应是纯点段：${segment}`);
  }
});

test("缓存目录：恶意版本不能让安装目标上浮到市场目录", () => {
  for (const raw of ["..", ".", "../..", "../../../../.ssh", "   "]) {
    const target = getPluginCacheDir(STORAGE, MARKET, NAME, raw);
    assertNestedUnderName(target);
  }
});

test("缓存目录：正常版本保持既有布局", () => {
  assert.equal(
    getPluginCacheDir(STORAGE, MARKET, NAME, "1.2.3"),
    join(STORAGE, "cache", MARKET, NAME, "1.2.3"),
  );
});
