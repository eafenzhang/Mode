import type {
  ProviderFamilyConnectionSelectionSettings,
  ProviderFamilyDomain,
} from "@mode/shared";
import { readFile } from "node:fs/promises";

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export interface LegacyTeamConnection {
  readonly family: ProviderFamilyDomain;
  readonly productId: string;
  readonly projectId: string;
}

/** 仅迁移器解释旧键；组织信息由 Host 的只读 OAuth 查询注入。退役旧版后删除。 */
export function readIncompleteLegacyTeamConnections(value: unknown): LegacyTeamConnection[] {
  if (!needsLegacyAccountConnectionMigration(value)) return [];
  const raw = record(value);
  const modes = record(raw.modelProviderFamilyModes);
  const keys = record(raw.modelProviderFamilySelectedKeys);
  return (["zai", "bigmodel"] as const).flatMap((family) => {
    if (modes[family] === "apiKey") return [];
    const prefix = `team-plan:builtin:${family}-coding-plan:`;
    const key = typeof keys[family] === "string" ? keys[family].trim() : "";
    if (!key.startsWith(prefix)) return [];
    try {
      const parts = key
        .slice(prefix.length)
        .split(":")
        .map((part) => decodeURIComponent(part).trim());
      if (parts.length !== 2 || parts.some((part) => !part)) return [];
      return [{ family, productId: parts[0]!, projectId: parts[1]! }];
    } catch {
      return [];
    }
  });
}

export async function readLegacyAccountConnectionSettingsFile(
  filePath: string,
): Promise<Record<string, unknown>> {
  try {
    return record(JSON.parse(await readFile(filePath, "utf8")));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return {};
    throw error;
  }
}

export function needsLegacyAccountConnectionMigration(value: unknown): boolean {
  const raw = record(value);
  return (
    !Object.hasOwn(raw, "providerFamilyConnectionSelections") &&
    (Object.hasOwn(raw, "modelProviderFamilySelectedKeys") ||
      Object.hasOwn(raw, "modelProviderFamilyModes"))
  );
}

/** 仅在 settings 文件读取边界导入旧连接；运行时代码不能再解释旧导航 key。 */
export function migrateLegacyAccountConnectionSettings(value: unknown): unknown {
  if (!needsLegacyAccountConnectionMigration(value)) return value;
  const raw = record(value);
  const modes = record(raw.modelProviderFamilyModes);
  const keys = record(raw.modelProviderFamilySelectedKeys);
  const selections: ProviderFamilyConnectionSelectionSettings = {};  for (const family of ["zai", "bigmodel"] as const) {
    // API 实例由 Provider 配置迁移负责；旧 API 模式不是一个账号套餐。
    if (modes[family] === "apiKey") continue;
    const key = typeof keys[family] === "string" ? keys[family].trim() : "";
    if (key === `coding-plan:builtin:${family}-start-plan`) {
      selections[family] = { kind: "start-plan" };
    } else if (key === `coding-plan:builtin:${family}-coding-plan`) {
      selections[family] = { kind: "individual-coding-plan" };
    } else {
      const prefix = `team-plan:builtin:${family}-coding-plan:`;
      if (!key.startsWith(prefix)) continue;
      try {
        const parts = key
          .slice(prefix.length)
          .split(":")
          .map((part) => decodeURIComponent(part).trim());
        // 旧 project-only key 无法确定组织，保留原字段而非捏造新版 Team 身份。
        if (parts.length !== 3 || parts.some((part) => !part)) continue;
        const [productId, organizationId, projectId] = parts as [string, string, string];
        selections[family] = { kind: "team-coding-plan", productId, organizationId, projectId };
      } catch {
        // 损坏的编码只影响这一项，不能让整个 setting.json 回退成默认值。
      }
    }
  }
  return { ...raw, providerFamilyConnectionSelections: selections };
}

/** 旧字段仅供回滚保留，禁止暴露回 AppSettings 或参与当前运行判断；退役旧版后删除。 */
export function retainLegacyAccountConnectionFields(value: unknown): Record<string, unknown> {
  const raw = record(value);
  return Object.fromEntries(
    ["modelProviderFamilyModes", "modelProviderFamilySelectedKeys"]
      .filter((key) => Object.hasOwn(raw, key))
      .map((key) => [key, raw[key]]),
  );
}

/**
 * 清理**已下线**的 `providerFamilyDomain` 取值，避免一条退役字段作废整份设置。
 *
 * 为什么需要：`providerFamilyDomainSchema` 在去智谱化后只剩 `"zai" | "bigmodel"`——
 * 两个**已下线**取值。存量用户的 setting.json 里可能是别的历史值（或不带该键但
 * `providerFamilyDomainMigrated=false` 的过渡形态）。`settingService.read` 用的是
 * `appSettingsSchema.safeParse(...)`，任何一处 field 校验失败就 `return defaultSettings()`
 * ——**整份设置被回退**：主题、快捷键、最近工作区、模型选择全丢。实测启动日志里
 * `read failed schema validation ... providerFamilyDomain: Invalid option` 就是这个形态。
 *
 * 语义上该字段已经退役（`retiredProviderFamilySettingsPurged` 这个标记本来就是为清理留的），
 * 所以读取边界直接丢弃它，而不是让整份配置陪葬。保留 `providerFamilyDomainMigrated`
 * 等标记不动——它们仍参与其它迁移判断。
 *
 * 与 `migrateLegacyAccountConnectionSettings` 同层：都只在**读取边界**做，运行时代码
 * 不解释退役字段。
 */
export function purgeRetiredProviderFamilyDomain(value: unknown): unknown {
  if (!value || typeof value !== "object" || Array.isArray(value)) return value;
  const raw = value as Record<string, unknown>;
  if (!Object.hasOwn(raw, "providerFamilyDomain")) return value;
  if (raw.providerFamilyDomain === "zai" || raw.providerFamilyDomain === "bigmodel") return value;
  const { providerFamilyDomain: _retired, ...rest } = raw;
  return rest;
}
