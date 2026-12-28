/**
 * StellarGate TypeScript client
 *
 * Generated types come from openapi.yaml via openapi-typescript.
 * HTTP calls are made via openapi-fetch, which maps the generated types onto
 * fetch so every request and response is fully typed with no hand-written
 * interfaces.
 *
 * Usage:
 *   import { createClient, verifyWebhook } from "@stellargatelabs/stellargate-client";
 *
 *   const sg = createClient({ apiKey: "sgk_live_…" });
 *
 *   const { data, error } = await sg.POST("/v1/payments", {
 *     body: { amount: "10.00", asset: "USDC", … },
 *   });
 */

import createFetchClient, { type Client } from "openapi-fetch";
import type { paths } from "./schema.js";
import { createHmac, timingSafeEqual } from "crypto";

export type { paths };

// ── Client factory ────────────────────────────────────────────────────────────

export interface StellarGateClientOptions {
  /** API key issued by POST /v1/merchants/{id}/keys — prefixed `sgk_`. */
  apiKey: string;
  /**
   * Base URL of the StellarGate instance.
   * Defaults to `http://localhost:3000` for local development.
   */
  baseUrl?: string;
  /**
   * Custom fetch implementation. Useful in environments without a global
   * `fetch` (Node 16) or for testing.
   */
  fetch?: typeof globalThis.fetch;
}

/**
 * Create a typed StellarGate API client.
 *
 * The returned client is an openapi-fetch `Client<paths>`, so every method
 * (`GET`, `POST`, `DELETE`) is typed end-to-end against the generated schema.
 *
 * @example
 * ```ts
 * const sg = createClient({ apiKey: "sgk_live_abc123" });
 *
 * const { data, error } = await sg.GET("/v1/payments/{id}", {
 *   params: { path: { id: "pay_xyz" } },
 * });
 * ```
 */
export function createClient(options: StellarGateClientOptions): Client<paths> {
  const { apiKey, baseUrl = "http://localhost:3000", fetch: customFetch } = options;

  return createFetchClient<paths>({
    baseUrl,
    fetch: customFetch,
    headers: {
      Authorization: `Bearer ${apiKey}`,
      "Content-Type": "application/json",
    },
  });
}

// ── Admin client factory ──────────────────────────────────────────────────────

export interface StellarGateAdminClientOptions {
  /**
   * Value of the `ADMIN_SECRET` environment variable set on the server.
   * Required for merchant-management endpoints.
   */
  adminSecret: string;
  /** Base URL of the StellarGate instance. */
  baseUrl?: string;
  fetch?: typeof globalThis.fetch;
}

/**
 * Create a client authenticated with the admin secret instead of an API key.
 * Use this for merchant provisioning (POST /v1/merchants) and similar
 * admin-only operations.
 */
export function createAdminClient(
  options: StellarGateAdminClientOptions,
): Client<paths> {
  const { adminSecret, baseUrl = "http://localhost:3000", fetch: customFetch } = options;

  return createFetchClient<paths>({
    baseUrl,
    fetch: customFetch,
    headers: {
      "X-Admin-Secret": adminSecret,
      "Content-Type": "application/json",
    },
  });
}

// ── Idempotency helper ────────────────────────────────────────────────────────

/**
 * Attach an `Idempotency-Key` header to a request options object.
 *
 * Pass the returned object as the second argument to `sg.POST(…)`:
 *
 * ```ts
 * const { data } = await sg.POST("/v1/payments", withIdempotencyKey({
 *   body: { … },
 * }));
 * ```
 */
export function withIdempotencyKey<T extends { headers?: Record<string, string> }>(
  options: T,
  key?: string,
): T & { headers: Record<string, string> } {
  const idempotencyKey = key ?? crypto.randomUUID();
  return {
    ...options,
    headers: {
      ...options.headers,
      "Idempotency-Key": idempotencyKey,
    },
  };
}

// ── Webhook verification helper ───────────────────────────────────────────────

export interface WebhookVerificationOptions {
  /**
   * The shared `WEBHOOK_SECRET` configured on the StellarGate server.
   * Keep this out of client-side code — verification belongs on your server.
   */
  secret: string;
  /**
   * Maximum age in seconds for a webhook timestamp before the request is
   * rejected as a potential replay. Defaults to 300 (5 minutes).
   */
  toleranceSeconds?: number;
}

export interface WebhookHeaders {
  /** Value of the `X-StellarGate-Timestamp` header. */
  "x-stellargate-timestamp": string;
  /** Value of the `X-StellarGate-Signature` header. */
  "x-stellargate-signature": string;
}

export class WebhookVerificationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "WebhookVerificationError";
  }
}

/**
 * Verify a StellarGate webhook request and return the parsed payload.
 *
 * StellarGate signs webhooks with HMAC-SHA256 over `"{timestamp}.{rawBody}"`,
 * binding the signature to a timestamp to prevent replay attacks.
 *
 * Call this in your webhook handler **before** processing the event. Throws
 * `WebhookVerificationError` if the signature is invalid or the timestamp is
 * outside the tolerance window.
 *
 * @example
 * ```ts
 * // Express
 * app.post("/webhook", express.raw({ type: "application/json" }), (req, res) => {
 *   let event;
 *   try {
 *     event = verifyWebhook(req.body, req.headers as WebhookHeaders, {
 *       secret: process.env.WEBHOOK_SECRET!,
 *     });
 *   } catch (err) {
 *     return res.status(400).send("Invalid signature");
 *   }
 *   console.log("Verified event:", event.event);
 *   res.sendStatus(200);
 * });
 * ```
 *
 * @param rawBody   The raw request body as a Buffer or string. Do **not** pass
 *                  the parsed JSON object — the signature is over the raw bytes.
 * @param headers   An object containing the `x-stellargate-timestamp` and
 *                  `x-stellargate-signature` headers (case-insensitive keys).
 * @param options   Verification options including the shared secret.
 * @returns         The parsed JSON payload.
 */
export function verifyWebhook(
  rawBody: Buffer | string,
  headers: WebhookHeaders | Record<string, string | string[] | undefined>,
  options: WebhookVerificationOptions,
): Record<string, unknown> {
  const { secret, toleranceSeconds = 300 } = options;

  // Header names from real HTTP servers arrive lower-cased.
  const getHeader = (name: string): string => {
    const value = (headers as Record<string, string | string[] | undefined>)[
      name.toLowerCase()
    ];
    if (!value) {
      throw new WebhookVerificationError(`Missing header: ${name}`);
    }
    return Array.isArray(value) ? value[0] : value;
  };

  const timestamp = getHeader("x-stellargate-timestamp");
  const signature = getHeader("x-stellargate-signature");

  const ts = parseInt(timestamp, 10);
  if (isNaN(ts)) {
    throw new WebhookVerificationError("Invalid timestamp header");
  }

  const now = Math.floor(Date.now() / 1000);
  if (Math.abs(now - ts) > toleranceSeconds) {
    throw new WebhookVerificationError(
      `Timestamp ${ts} is outside the ${toleranceSeconds}s tolerance window`,
    );
  }

  const body = typeof rawBody === "string" ? rawBody : rawBody.toString("utf8");
  const payload = `${timestamp}.${body}`;

  const expected = createHmac("sha256", secret).update(payload).digest("hex");
  const expectedBuf = Buffer.from(expected, "utf8");
  const actualBuf = Buffer.from(signature, "utf8");

  // Use timing-safe comparison to prevent timing side-channel attacks.
  if (
    expectedBuf.length !== actualBuf.length ||
    !timingSafeEqual(expectedBuf, actualBuf)
  ) {
    throw new WebhookVerificationError("Signature mismatch");
  }

  try {
    return JSON.parse(body) as Record<string, unknown>;
  } catch {
    throw new WebhookVerificationError("Payload is not valid JSON");
  }
}
