import type { WebCredentialStore, WebDeviceProfile, WebDeviceSummary } from "./accountTypes.js";
import { generateWebIdentity, importWebIdentity, exportWebIdentity } from "./identity.js";
import {
  clearWebAuth,
  deleteWebProfile,
  loadOrCreateWebProfile,
  normalizeWebServerUrl,
  readWebError,
  readWebJson,
  saveWebProfile,
  webRandomUUID,
} from "./accountSupport.js";
import {
  pollGithubDeviceLogin as pollDeviceLogin,
  pollGithubOAuthLogin as pollOAuthLogin,
  startGithubDeviceLogin as startDeviceLogin,
  startGithubOAuthLogin as startOAuthLogin,
  WebApiError,
  type WebGithubChallenge,
  type WebGithubPoll,
} from "./githubLogin.js";
import { WEB_PEER_GET_TIMEOUT_MS, webGet, webMutate, webRequestFetch } from "./webRequest.js";

export type { WebGithubChallenge, WebGithubPoll } from "./githubLogin.js";
export { WebApiError } from "./githubLogin.js";

export type { WebCredentialStore, WebDeviceProfile, WebDeviceSummary } from "./accountTypes.js";

export async function exchangeGithubAccessToken(
  serverUrl: string,
  accessToken: string,
  fetchImpl: typeof fetch,
): Promise<string> {
  const response = await webMutate(fetchImpl, `${normalizeWebServerUrl(serverUrl)}/api/v1/auth/github`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ accessToken, clientLabel: "web" }),
  });
  const body = await readWebJson(response);
  if (!response.ok) throw new WebApiError(response.status, readWebError(body, "GitHub 登录失败"));
  if (typeof body.sessionToken !== "string") throw new Error("登录响应缺少 sessionToken");
  return body.sessionToken;
}

export class WebAccountClient {
  private profile: WebDeviceProfile | null = null;

  constructor(
    private readonly options: {
      store: WebCredentialStore;
      fetchImpl?: typeof fetch;
      serverUrl?: string;
      deviceName?: string;
    },
  ) {}

  async loginWithGithubToken(githubAccessToken: string): Promise<WebDeviceProfile> {
    const profile = await this.ensureProfile();
    const sessionToken = await exchangeGithubAccessToken(
      profile.serverUrl,
      githubAccessToken,
      this.options.fetchImpl ?? fetch,
    );
    return await this.loginWithSessionToken(sessionToken);
  }

  async beginGithubDeviceLogin(): Promise<WebGithubChallenge> {
    const profile = await this.ensureProfile();
    return await startDeviceLogin(this.loginContext(profile.serverUrl));
  }

  /** GitHub OAuth App 回调登录；服务端未配置时返回 null，调用方回落 Device Flow。 */
  async beginGithubOAuthLogin(returnUrl?: string): Promise<WebGithubChallenge | null> {
    const profile = await this.ensureProfile();
    return await startOAuthLogin({
      ...this.loginContext(profile.serverUrl),
      ...(returnUrl ? { returnUrl } : {}),
    });
  }

  async pollGithubOAuthLogin(state: string, pollToken: string): Promise<WebGithubPoll> {
    const profile = await this.ensureProfile();
    return await pollOAuthLogin({
      ...this.loginContext(profile.serverUrl),
      state,
      pollToken,
      complete: (sessionToken) => this.loginWithSessionToken(sessionToken),
    });
  }

  async pollGithubDeviceLogin(deviceCode: string): Promise<WebGithubPoll> {
    const profile = await this.ensureProfile();
    return await pollDeviceLogin({
      ...this.loginContext(profile.serverUrl),
      deviceCode,
      complete: (sessionToken) => this.loginWithSessionToken(sessionToken),
    });
  }

  private loginContext(serverUrl: string): { serverUrl: string; fetchImpl: typeof fetch } {
    return { serverUrl, fetchImpl: this.options.fetchImpl ?? fetch };
  }

  async loginWithSessionToken(sessionToken: string): Promise<WebDeviceProfile> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    let profile = await this.ensureProfile();
    try {
      profile = await this.registerDevice(profile, sessionToken, fetchImpl);
    } catch (error) {
      if (!(error instanceof WebApiError) || error.status !== 409) throw error;
      // deviceId/身份已被其他账号占用或撤销：轮换后重试一次。
      profile = await this.rotateProfile(profile);
      profile = await this.registerDevice(profile, sessionToken, fetchImpl);
    }
    await saveWebProfile(this.options.store, profile);
    this.profile = profile;
    return profile;
  }

  async getProfile(): Promise<WebDeviceProfile> {
    return await this.ensureProfile();
  }

  async listHosts(): Promise<WebDeviceSummary[]> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    let profile = await this.ensureProfile();
    if (!profile.accessToken) throw new Error("Web 设备尚未登录");
    const filterSelf = (devices: WebDeviceSummary[]): WebDeviceSummary[] =>
      devices.filter((device) => device.role === "host" && device.deviceId !== profile.deviceId);
    try {
      return filterSelf(await this.listDevices(profile.serverUrl, profile.accessToken, fetchImpl));
    } catch (error) {
      if (!(error instanceof WebApiError) || error.status !== 401) throw error;
      profile = await this.refresh(profile, fetchImpl);
      // 刷新后要写回内存：/v3 随后用 getProfile() 取 token 建链，否则会拿旧 token。
      this.profile = profile;
      await saveWebProfile(this.options.store, profile);
      return filterSelf(await this.listDevices(profile.serverUrl, profile.accessToken!, fetchImpl));
    }
  }

  /**
   * 重命名账号内任意设备（`PATCH /api/v1/devices/:id`）。
   *
   * 授权与 DELETE 同口径：同账号 Web 会话可改账号内任意设备，设备凭证只能改自己。
   * 只改展示名，不影响 identity_key / 凭据 / membership，因此不会断已有授权关系
   * 或进行中的会话。只回 `{ deviceId, name }`，由调用方合并进已有条目——
   * 这里凭空构造 `WebDeviceSummary` 会把 `identityKey` / `online` / `addresses` 填成假值。
   */
  async renameDevice(deviceId: string, name: string): Promise<{ deviceId: string; name: string }> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    const profile = await this.ensureProfile();
    if (!profile.accessToken) throw new Error("Web 设备尚未登录");
    const trimmed = name.trim();
    // 与设备注册/服务端的 name 约束保持一致（非空、至多 64 字符），
    // 先在本地挡掉可以省一次往返、也能给出即时反馈。
    if (trimmed.length === 0 || trimmed.length > 64) {
      throw new Error("名称必须是 1-64 个字符");
    }
    // PATCH 只改展示名，幂等，允许重试一次。
    const response = await webRequestFetch(
      fetchImpl,
      `${profile.serverUrl}/api/v1/devices/${encodeURIComponent(deviceId)}`,
      {
        method: "PATCH",
        headers: {
          authorization: `Bearer ${profile.accessToken}`,
          "content-type": "application/json",
        },
        body: JSON.stringify({ name: trimmed }),
      },
    );
    const body = await readWebJson(response);
    if (!response.ok) {
      throw new WebApiError(response.status, readWebError(body, "重命名设备失败"));
    }
    const device = (body as { device?: { deviceId?: unknown; name?: unknown } }).device;
    const renamedName = typeof device?.name === "string" ? device.name : trimmed;
    return { deviceId, name: renamedName };
  }

  /**
   * 撤销设备（`DELETE /api/v1/devices/:id`）。
   *
   * 服务端是软删除（`revoked_at`）并断开该设备的在线连接：被撤销的设备凭据随即失效，
   * 需要重新登录才能再注册。因此 UI 必须先让用户确认，不要在点击时静默执行。
   */
  async deleteDevice(deviceId: string): Promise<void> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    const profile = await this.ensureProfile();
    if (!profile.accessToken) throw new Error("Web 设备尚未登录");
    // DELETE 幂等（服务端软删），重试安全。
    const response = await webRequestFetch(
      fetchImpl,
      `${profile.serverUrl}/api/v1/devices/${encodeURIComponent(deviceId)}`,
      {
        method: "DELETE",
        headers: { authorization: `Bearer ${profile.accessToken}` },
      },
    );
    if (!response.ok) {
      const body = await readWebJson(response);
      throw new WebApiError(response.status, readWebError(body, "删除设备失败"));
    }
  }

  async refreshTokens(): Promise<WebDeviceProfile> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    const next = await this.refresh(await this.ensureProfile(), fetchImpl);
    await saveWebProfile(this.options.store, next);
    this.profile = next;
    return next;
  }

  /** 退出登录但保留设备身份与账号记录，便于在 `/v3` 重新选择该账号。 */
  async signOut(): Promise<void> {
    await clearWebAuth(this.options.store, this.options.serverUrl);
    this.profile = null;
  }

  async logout(): Promise<void> {
    const current =
      this.profile ??
      (this.options.serverUrl
        ? await loadOrCreateWebProfile(this.options.store, {
            serverUrl: this.options.serverUrl,
          })
        : null);
    if (current) await deleteWebProfile(this.options.store, current.serverUrl);
    this.profile = null;
  }

  get identity() {
    return importWebIdentity(this.profile?.privateKey ?? "");
  }

  private async ensureProfile(): Promise<WebDeviceProfile> {
    if (!this.profile) {
      this.profile = await loadOrCreateWebProfile(this.options.store, {
        ...(this.options.serverUrl ? { serverUrl: this.options.serverUrl } : {}),
        ...(this.options.deviceName ? { deviceName: this.options.deviceName } : {}),
      });
    }
    return this.profile;
  }

  private async rotateProfile(profile: WebDeviceProfile): Promise<WebDeviceProfile> {
    const identity = generateWebIdentity();
    const next: WebDeviceProfile = {
      ...profile,
      deviceId: webRandomUUID(),
      privateKey: exportWebIdentity(identity),
      accessToken: null,
      refreshToken: null,
    };
    await saveWebProfile(this.options.store, next);
    this.profile = next;
    return next;
  }

  private async registerDevice(
    profile: WebDeviceProfile,
    sessionToken: string,
    fetchImpl: typeof fetch,
  ): Promise<WebDeviceProfile> {
    const response = await webMutate(fetchImpl, `${profile.serverUrl}/api/v1/devices`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${sessionToken}`,
      },
      body: JSON.stringify({
        device: {
          deviceId: profile.deviceId,
          name: profile.deviceName,
          role: "client",
          platform: "web",
          identityKey: this.identity.identityKey,
        },
      }),
    });
    const body = await readWebJson(response);
    if (!response.ok) throw new WebApiError(response.status, readWebError(body, "设备注册失败"));
    if (typeof body.accessToken !== "string" || typeof body.refreshToken !== "string") {
      throw new Error("设备注册响应缺少 token");
    }
    return { ...profile, accessToken: body.accessToken, refreshToken: body.refreshToken };
  }

  private async refresh(
    profile: WebDeviceProfile,
    fetchImpl: typeof fetch,
  ): Promise<WebDeviceProfile> {
    if (!profile.refreshToken) throw new Error("refresh token 缺失，请重新登录");
    // refresh token 单次消费：重发同一 token 会被判重放并撤销整个 family。
    const response = await webMutate(fetchImpl, `${profile.serverUrl}/api/v1/devices/refresh`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ deviceId: profile.deviceId, refreshToken: profile.refreshToken }),
    });
    const body = await readWebJson(response);
    if (!response.ok) throw new WebApiError(response.status, readWebError(body, "token 刷新失败"));
    if (typeof body.accessToken !== "string" || typeof body.refreshToken !== "string") {
      throw new Error("token 刷新响应缺少 token");
    }
    return { ...profile, accessToken: body.accessToken, refreshToken: body.refreshToken };
  }

  /** device token 请求：401 刷新一次再重试；其它非 2xx 抛 `WebApiError`。 */
  private async deviceRequest(
    path: string,
    init: { method?: string; body?: unknown } = {},
  ): Promise<Record<string, unknown>> {
    const fetchImpl = this.options.fetchImpl ?? fetch;
    let profile = await this.ensureProfile();
    if (!profile.accessToken) throw new Error("Web 设备尚未登录");
    const send = async (accessToken: string) => {
      const method = init.method ?? "GET";
      const send_ = method === "GET" ? webGet : webMutate;
      const response = await send_(fetchImpl, `${profile.serverUrl}${path}`, {
        method,
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${accessToken}`,
        },
        ...(init.body === undefined ? {} : { body: JSON.stringify(init.body) }),
      });
      return { response, body: await readWebJson(response) };
    };
    let result = await send(profile.accessToken);
    if (result.response.status === 401) {
      profile = await this.refresh(profile, fetchImpl);
      await saveWebProfile(this.options.store, profile);
      this.profile = profile;
      result = await send(profile.accessToken!);
    }
    if (!result.response.ok) {
      throw new WebApiError(result.response.status, readWebError(result.body, "配对请求失败"));
    }
    return result.body;
  }

  private async listDevices(
    serverUrl: string,
    accessToken: string,
    fetchImpl: typeof fetch,
  ): Promise<WebDeviceSummary[]> {
    const response = await webGet(
      fetchImpl,
      `${serverUrl}/api/v1/devices`,
      { headers: { authorization: `Bearer ${accessToken}` } },
      { timeoutMs: WEB_PEER_GET_TIMEOUT_MS },
    );
    const body = await readWebJson(response);
    if (!response.ok)
      throw new WebApiError(response.status, readWebError(body, "读取设备目录失败"));
    const items = Array.isArray(body.items) ? body.items : [];
    return items.flatMap((entry) => {
      if (!entry || typeof entry !== "object") return [];
      const item = entry as {
        device?: Record<string, unknown>;
        online?: unknown;
        addresses?: unknown;
      };
      const device = item.device;
      if (
        !device ||
        typeof device.deviceId !== "string" ||
        typeof device.name !== "string" ||
        (device.role !== "host" && device.role !== "client") ||
        typeof device.platform !== "string"
      ) {
        return [];
      }
      return [
        {
          deviceId: device.deviceId,
          name: device.name,
          role: device.role,
          platform: device.platform,
          identityKey: typeof device.identityKey === "string" ? device.identityKey : "",
          online: item.online === true,
          addresses: Array.isArray(item.addresses)
            ? item.addresses.filter((value): value is string => typeof value === "string")
            : [],
        },
      ];
    });
  }
}
