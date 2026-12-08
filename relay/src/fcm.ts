import { LIMITS, b64url, pemBody } from "./lib.ts";

interface FcmRequest {
  platform: "fcm";
  token: string;
  data: Record<string, string>;
  collapse_key?: string | null;
}

interface ServiceAccount {
  project_id: string;
  client_email: string;
  private_key: string;
}

const TOKEN_URL = "https://oauth2.googleapis.com/token";
const SCOPE = "https://www.googleapis.com/auth/firebase.messaging";

function object(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseFcm(value: unknown): FcmRequest | string {
  if (!object(value)) return "expected a JSON object";
  const allowed = new Set(["platform", "token", "data", "collapse_key"]);
  for (const key of Object.keys(value)) if (!allowed.has(key)) return `unexpected field: ${key}`;
  if (value.platform !== "fcm") return "platform must be fcm";
  if (typeof value.token !== "string" || !/^[!-~]{1,4096}$/.test(value.token)) return "bad token";
  if (value.collapse_key != null && (typeof value.collapse_key !== "string" || !value.collapse_key
      || new TextEncoder().encode(value.collapse_key).length > LIMITS.id)) return "bad collapse_key";
  if (!object(value.data)) return "bad data";

  const limits = { title: LIMITS.title, body: LIMITS.body, category: LIMITS.id, session: LIMITS.id, machine: 255, request: LIMITS.id };
  for (const key of Object.keys(value.data)) if (!Object.hasOwn(limits, key)) return `unexpected data field: ${key}`;
  for (const [key, limit] of Object.entries(limits)) {
    const field = value.data[key];
    if (key === "request" && field === undefined) continue;
    if (typeof field !== "string" || [...field].length > limit) return `bad data.${key}`;
    if (!field && key !== "session" && key !== "category") return `bad data.${key}`;
  }
  return value as unknown as FcmRequest;
}

export function fcmPayload(p: FcmRequest) {
  return {
    message: {
      token: p.token,
      data: p.data,
      android: {
        priority: "high",
        ttl: "3600s",
        collapse_key: p.collapse_key ?? undefined,
      },
    },
  };
}

async function signJwt(account: ServiceAccount, now: number): Promise<string> {
  const key = await crypto.subtle.importKey("pkcs8", pemBody(account.private_key), {
    name: "RSASSA-PKCS1-v1_5", hash: "SHA-256",
  }, false, ["sign"]);
  const header = b64url(JSON.stringify({ alg: "RS256", typ: "JWT" }));
  const claims = b64url(JSON.stringify({
    iss: account.client_email, aud: TOKEN_URL, scope: SCOPE, iat: now, exp: now + 3600,
  }));
  const input = `${header}.${claims}`;
  const sig = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", key, new TextEncoder().encode(input));
  return `${input}.${b64url(new Uint8Array(sig))}`;
}

async function exchange(account: ServiceAccount) {
  const assertion = await signJwt(account, Math.floor(Date.now() / 1000));
  const r = await fetch(TOKEN_URL, {
    method: "POST",
    body: new URLSearchParams({ grant_type: "urn:ietf:params:oauth:grant-type:jwt-bearer", assertion }),
  });
  if (!r.ok) throw new Error(`Google OAuth returned HTTP ${r.status}`);
  const result = await r.json() as { access_token?: string; expires_in?: number };
  if (!result.access_token || !result.expires_in) throw new Error("invalid Google OAuth response");
  return { token: result.access_token, expires: Date.now() + (result.expires_in - 60) * 1000 };
}

type AccessToken = Awaited<ReturnType<typeof exchange>>;
let cache: { secret: string; account: ServiceAccount; access?: AccessToken } | undefined;

async function getAccount(secret: string) {
  if (!cache || cache.secret !== secret) {
    const account = JSON.parse(secret) as ServiceAccount;
    if (!/^[a-z0-9-]+$/.test(account.project_id) || typeof account.client_email !== "string" || !account.client_email
        || typeof account.private_key !== "string" || !account.private_key) {
      throw new Error("invalid FCM service account");
    }
    cache = { secret, account };
  }
  const current = cache;
  if (!current.access || Date.now() >= current.access.expires) {
    current.access = await exchange(current.account);
  }
  return { project: current.account.project_id, token: current.access.token };
}

export async function deliverFcm(p: FcmRequest, secret: string) {
  const { project, token } = await getAccount(secret);
  const r = await fetch(`https://fcm.googleapis.com/v1/projects/${project}/messages:send`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify(fcmPayload(p)),
  });
  if (r.ok) return { result: "sent" };
  const body = await r.json().catch(() => ({})) as { error?: { details?: { errorCode?: string }[] } };
  if (r.status === 404 || (Array.isArray(body.error?.details) && body.error.details.some((d) => d?.errorCode === "UNREGISTERED"))) {
    return { result: "bad_token", reason: "UNREGISTERED" };
  }
  return { result: "failed", reason: `FCM HTTP ${r.status}` };
}
