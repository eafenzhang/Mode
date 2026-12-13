import { RemoteV3ApiError } from "./api.js";

/**
 * 401/403/409 都意味着「这套 client 凭证已经不能再用」，需要重新注册而非继续刷新。
 * Control WS 的 4002（invalid device credential）同理，但它不是 HTTP 错误。
 */
export function isClientCredentialFailure(error: unknown): boolean {
  if (error instanceof RemoteV3ApiError) {
    return error.status === 401 || error.status === 403 || error.status === 409;
  }
  return error instanceof Error && /4002|invalid device credential/u.test(error.message);
}

/**
 * 日志用的短原因。
 *
 * 带上服务端的错误文案：`http_401` 单独出现时无法区分「token 过期」「设备被撤销」
 * 「账号不匹配」——这三种的恢复动作完全不同。文案来自服务端的 `{error:{message}}`，
 * 是给人看的诊断信息，不含 token 本身（凭据从不进响应体）。
 */
export function describeFailure(error: unknown): string {
  if (error instanceof RemoteV3ApiError) {
    const detail = error.message.trim().slice(0, 80);
    return detail ? `http_${error.status} ${detail}` : `http_${error.status}`;
  }
  return error instanceof Error ? error.message.slice(0, 60) : "unknown";
}
