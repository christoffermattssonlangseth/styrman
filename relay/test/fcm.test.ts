import { test } from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, verify } from "node:crypto";
import worker from "../src/index.ts";
import { sha256Hex } from "../src/lib.ts";
import { parseFcm } from "../src/fcm.ts";

const push = {
  platform: "fcm",
  token: "Android:Registration-Token_42",
  collapse_key: "perm-S",
  data: {
    title: "Codex · styrman",
    body: "Needs your approval",
    machine: "Mac",
    session: "S",
    category: "PERMISSION",
    request: "r1",
  },
};

test("FCM requests allow only bounded string data and preserve the token", () => {
  assert.deepEqual(parseFcm(push), push);
  assert.equal(typeof parseFcm({ ...push, notification: {} }), "string");
  assert.equal(typeof parseFcm({ ...push, data: { ...push.data, command: "secret" } }), "string");
  assert.equal(typeof parseFcm({ ...push, data: { ...push.data, session: 42 } }), "string");
  assert.equal(typeof parseFcm({ ...push, token: "token with spaces" }), "string");
});

test("authenticated FCM relay signs and caches OAuth credentials and reports revoked tokens", async (t) => {
  const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
  const entries = new Map([["install:id", await sha256Hex("secret")]]);
  const env = {
    INSTALLS: { get: async (k: string) => entries.get(k), put: async (k: string, v: string) => entries.set(k, v) },
    FCM_SERVICE_ACCOUNT: JSON.stringify({
      project_id: "styrman-test",
      client_email: "service@example.com",
      private_key: privateKey.export({ type: "pkcs8", format: "pem" }),
    }),
  } as unknown as Parameters<typeof worker.fetch>[1];
  let exchanges = 0;
  let sends = 0;
  t.mock.method(globalThis, "fetch", async (url: string, init: RequestInit) => {
    if (url === "https://oauth2.googleapis.com/token") {
      exchanges++;
      const form = init.body as URLSearchParams;
      assert.equal(form.get("grant_type"), "urn:ietf:params:oauth:grant-type:jwt-bearer");
      const [header, claims, sig] = form.get("assertion")!.split(".");
      assert.equal(JSON.parse(Buffer.from(header, "base64url").toString()).alg, "RS256");
      assert.ok(verify("sha256", Buffer.from(`${header}.${claims}`), publicKey, Buffer.from(sig, "base64url")));
      const jwt = JSON.parse(Buffer.from(claims, "base64url").toString());
      assert.equal(jwt.aud, url);
      assert.equal(jwt.iss, "service@example.com");
      assert.equal(jwt.scope, "https://www.googleapis.com/auth/firebase.messaging");
      assert.equal(jwt.exp - jwt.iat, 3600);
      return Response.json({ access_token: "access", expires_in: 3600 });
    }
    assert.equal(url, "https://fcm.googleapis.com/v1/projects/styrman-test/messages:send");
    assert.equal(new Headers(init.headers).get("authorization"), "Bearer access");
    assert.deepEqual(JSON.parse(init.body as string), {
      message: { token: push.token, data: push.data, android: { priority: "high", ttl: "3600s", collapse_key: "perm-S" } },
    });
    if (++sends === 1) return Response.json({ name: "message" });
    if (sends === 2) return Response.json({}, { status: 404 });
    return Response.json({ error: { details: [{ errorCode: "UNREGISTERED" }] } }, { status: 400 });
  });
  const send = (secret: string) => worker.fetch(new Request("https://relay.example/v1/fcm", {
    method: "POST", headers: { authorization: `Bearer id.${secret}` }, body: JSON.stringify(push),
  }), env);
  assert.equal((await send("wrong")).status, 401);
  assert.deepEqual(await (await send("secret")).json(), { result: "sent" });
  assert.deepEqual(await (await send("secret")).json(), { result: "bad_token", reason: "UNREGISTERED" });
  assert.deepEqual(await (await send("secret")).json(), { result: "bad_token", reason: "UNREGISTERED" });
  assert.equal(exchanges, 1);
  assert.equal(sends, 3);
});
