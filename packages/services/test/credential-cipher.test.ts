/**
 * 凭据静态加密（AES-256-GCM）：往返、格式、失败语义。
 *
 * 为什么补这一组：`credentialCipherProvider.ts` 是所有凭据（设备令牌、LAN 配对
 * token、v3 私钥引用）的加密出口，此前**没有任何加解密测试** —— 服务层测试只
 * 覆盖 `list` 前缀枚举，且全部消费者都用假凭据（`createFakeCredentials`）。
 * 也就是说密文格式、密钥派生、解密失败的错误码都可以在不触发任何测试的情况下改坏。
 */
import assert from "node:assert/strict";
import test from "node:test";

import { CREDENTIAL_DECRYPT_ERROR_CODE } from "@mode/shared";

import { createCredentialCipherProvider } from "../src/credential/providers/credentialCipherProvider.js";

const SECRET_ENV = { MODE_CREDENTIAL_SECRET: "unit-test-secret-value" };

test("往返：加密后能解出原文", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const plaintext = '{"accessToken":"tok_123","refreshToken":"ref_456"}';
  const encrypted = cipher.encrypt(plaintext);

  assert.notEqual(encrypted, plaintext, "不得返回明文");
  assert.equal(encrypted.startsWith("enc:v1:"), true, "必须带版本前缀");
  assert.equal(cipher.decrypt(encrypted), plaintext);
});

test("同一明文两次加密得到不同密文（IV 随机）", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const first = cipher.encrypt("same-plaintext");
  const second = cipher.encrypt("same-plaintext");

  assert.notEqual(first, second, "IV 必须每次随机，否则相同密钥可被关联");
  assert.equal(cipher.decrypt(first), "same-plaintext");
  assert.equal(cipher.decrypt(second), "same-plaintext");
});

test("密文结构为 enc:v1:<iv>.<tag>.<ciphertext>，三段均为 base64url", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const parts = cipher.encrypt("payload").slice("enc:v1:".length).split(".");

  assert.equal(parts.length, 3);
  // 12 字节 IV → base64url 16 字符；16 字节 authTag → 22 字符（无填充）。
  assert.equal(Buffer.from(parts[0]!, "base64url").length, 12, "IV 必须 12 字节");
  assert.equal(Buffer.from(parts[1]!, "base64url").length, 16, "authTag 必须 16 字节");
  assert.equal(Buffer.from(parts[2]!, "base64url").length, "payload".length);
});

test("未加密的旧值原样返回（兼容升级路径）", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  // 旧版本明文落盘的凭据必须在读取时原样返回，否则升级即丢失登录态。
  assert.equal(cipher.decrypt("plain-legacy-token"), "plain-legacy-token");
  assert.equal(cipher.decrypt(""), "");
});

test("空字符串可以加密并解回", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  assert.equal(cipher.decrypt(cipher.encrypt("")), "");
});

test("UTF-8 与长文本往返无损", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const plaintext = `${"中文🙂".repeat(500)}${"x".repeat(10_000)}`;
  assert.equal(cipher.decrypt(cipher.encrypt(plaintext)), plaintext);
});

test("换密钥后解密失败并给出稳定错误码", () => {
  const encoder = createCredentialCipherProvider({ env: SECRET_ENV });
  const encrypted = encoder.encrypt("secret");
  const decoder = createCredentialCipherProvider({
    env: { MODE_CREDENTIAL_SECRET: "a-different-secret" },
  });

  assert.throws(
    () => decoder.decrypt(encrypted),
    (error: unknown) =>
      error instanceof Error &&
      (error as { code?: string }).code === CREDENTIAL_DECRYPT_ERROR_CODE &&
      /密钥不匹配或密文已损坏/u.test(error.message),
    "错误码必须稳定：调用方靠它决定「重新登录」而不是「重试」",
  );
});

test("密文被篡改（authTag 不匹配）时失败，不返回半截明文", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const encrypted = cipher.encrypt("tamper-me");
  const [prefix, payload] = ["enc:v1:", encrypted.slice("enc:v1:".length)];
  const [iv, tag, body] = payload!.split(".");

  // 翻转密文最后一字节：GCM 必须拒绝，而不是返回错误明文。
  const bytes = Buffer.from(body!, "base64url");
  bytes[bytes.length - 1] = bytes[bytes.length - 1]! ^ 0xff;
  const tampered = `${prefix}${iv}.${tag}.${bytes.toString("base64url")}`;

  assert.throws(
    () => cipher.decrypt(tampered),
    (error: unknown) =>
      error instanceof Error && (error as { code?: string }).code === CREDENTIAL_DECRYPT_ERROR_CODE,
  );
});

test("格式非法的密文按协议错误拒绝", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const cases = [
    "enc:v1:", // 空 payload
    "enc:v1:onlyonepart",
    "enc:v1:a.b", // 缺第三段
    "enc:v1:a.b.c.d", // 多一段
  ];
  for (const value of cases) {
    assert.throws(
      () => cipher.decrypt(value),
      (error: unknown) =>
        error instanceof Error &&
        (error as { code?: string }).code === CREDENTIAL_DECRYPT_ERROR_CODE,
      `应拒绝：${value}`,
    );
  }
});

test("IV 或 authTag 长度非法时拒绝（防止截断攻击）", () => {
  const cipher = createCredentialCipherProvider({ env: SECRET_ENV });
  const encrypted = cipher.encrypt("length-check");
  const payload = encrypted.slice("enc:v1:".length);
  const [iv, tag, body] = payload.split(".");

  const shortIv = Buffer.from(iv!, "base64url").subarray(0, 8).toString("base64url");
  assert.throws(
    () => cipher.decrypt(`enc:v1:${shortIv}.${tag}.${body}`),
    (error: unknown) =>
      error instanceof Error && /IV 长度非法/u.test(error.message),
  );

  const shortTag = Buffer.from(tag!, "base64url").subarray(0, 8).toString("base64url");
  assert.throws(
    () => cipher.decrypt(`enc:v1:${iv}.${shortTag}.${body}`),
    (error: unknown) =>
      error instanceof Error && /AuthTag 长度非法/u.test(error.message),
  );
});

test("未配置 MODE_CREDENTIAL_SECRET 时回落到设备派生密钥（同机可解）", () => {
  // 回退路径的密钥由 平台+home+用户名 派生：同一台机器上必须能自解，
  // 否则首次启动写入的凭据在下次启动就读不出来。
  const first = createCredentialCipherProvider({ env: {} });
  const second = createCredentialCipherProvider({ env: {} });
  const plaintext = "fallback-secret";
  assert.equal(second.decrypt(first.encrypt(plaintext)), plaintext);
});
