# Fix #1252, #1253, #1259, #1256

## Summary

- **Idempotent replay header (#1252)**: every replayed `POST /v1/payments`
  response (both the stored-key hit and the concurrent-race path) now returns
  `200 OK` with `Idempotent-Replayed: true`, the Stripe / IETF
  idempotency-key draft convention. Fresh creates keep returning `201 Created`
  and never carry the header. The header is exposed via CORS (`expose_headers`)
  and documented in README, `openapi.yaml` (new `IdempotentReplayed` header
  component referenced from the `200` replay response).
- **Rate-limit rejection metrics (#1253)**: added
  `metrics::RateLimitMetrics` (per-bucket atomic counters, held on
  `AppState.rate_limit_metrics`), incremented on every rejection in both the
  IP-keyed `rate_limit_middleware` and the per-merchant
  `merchant_redeliver_limit_middleware`. `GET /metrics` now renders
  `stellargate_rate_limited_total{bucket="payments|merchants|redeliver|merchant_redeliver|default"}`
  for every bucket, including untouched ones, plus README bucket-table docs.
- **Serialized forced redeliveries (#1259)**: forced redeliveries of a
  `delivered` row previously skipped the atomic claim entirely, so two racing
  `?force=true` requests both sent the event with fresh signatures. They now
  claim through a new status-preserving compare-and-set lease,
  `db::claim_forced_redelivery`, which sets `claimed_at` only when it is NULL
  or older than a 60-second grace window and never touches `status` (so the
  redrive worker still ignores delivered rows, per #992). The loser gets
  `409 delivery_already_claimed`. `db::record_forced_redeliver_outcome` clears
  `claimed_at` on both success and failure so the lease is always released. DB
  and claim-selection tests cover the winner/loser pair, status preservation,
  and lease release.
- **Opt-in `payment.created` webhook (#1256)**: new
  `WEBHOOK_EMIT_PAYMENT_CREATED` config flag (default `false`, so existing
  receivers never see a new event type). When enabled and the intent carries a
  `webhook_url`, create spawns the dispatch on a detached task, so
  `POST /v1/payments` latency is unchanged. The event reuses the standard
  payload/signing/delivery-recording path (`event: "payment.created"`).
  Documented in README (event table + env table + env example) and
  WEBHOOK_REFERENCE.md.

## Repo repair included

`src/api/payments.rs` reached this branch with a mangled `create` handler: a
half-written duplicate `create` referencing undefined `entries` /
`accepted_asset`, a `CreatePaymentRequest` missing the `accept` / `price`
fields, and missing `PriceRequest` / `AcceptEntry` / `resolve_asset` /
`resolve_accepted_pairs` / `to_json_with_network` definitions. This branch
restores that path (single-asset `amount`, fiat `price`, multi-asset `accept`,
issuer-preserving asset resolution, network-labelled serialization) so the
handlers above could be implemented coherently, and adds the missing
`ListQuery.order` field used by the list handler.

## Testing

Not run in this environment, per instruction. Added unit tests that cover:
rate-limit bucket counters/rendering, forced-redelivery claim winner/loser
selection, and the DB-level forced-claim serialization and lease release.

Closes #1252
Closes #1253
Closes #1259
Closes #1256
