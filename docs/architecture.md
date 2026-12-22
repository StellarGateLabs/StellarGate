# StellarGate Architecture

This document describes the runtime components, data flow, payment state machine, and database ownership for StellarGate.

---

## Component diagram

```mermaid
graph TD
    subgraph External
        PAYER[Payer's wallet]
        STELLAR[(Stellar Network)]
        MERCHANT[Merchant application]
    end

    subgraph StellarGate
        subgraph HTTP["HTTP API (Axum)"]
            ROUTER[Router]
        end

        subgraph Background["Background tasks (supervised)"]
            STREAM[Horizon SSE listener]
            POLLER[Interval poller / reconciler]
            EXPIRY[Expiry sweeper]
            REDRIVE[Webhook redrive worker]
            RETENTION[Retention pruner]
        end

        SUPERVISOR[Supervisor]
        DB[(SQLite)]
        WEBHOOK[Webhook dispatcher]
    end

    subgraph Horizon
        HORIZON[Horizon HTTP API]
    end

    MERCHANT -->|POST /v1/payments| ROUTER
    ROUTER -->|read / write| DB
    ROUTER -->|inline dispatch| WEBHOOK
    WEBHOOK -->|POST signed event| MERCHANT

    PAYER -->|sends XLM/USDC with memo| STELLAR
    STELLAR -->|SSE transaction stream| STREAM
    STREAM -->|settle intent, write processed_transactions| DB
    STREAM -->|emit event| WEBHOOK

    POLLER -->|GET /accounts/:gateway/transactions| HORIZON
    POLLER -->|backfill missed transactions| DB
    POLLER -->|emit event| WEBHOOK

    EXPIRY -->|mark overdue pending intents expired| DB
    EXPIRY -->|emit payment.expired| WEBHOOK

    REDRIVE -->|retry undelivered rows| WEBHOOK

    RETENTION -->|prune old delivery rows + idempotency keys| DB

    SUPERVISOR -->|restart on panic| STREAM
    SUPERVISOR -->|restart on panic| POLLER
    SUPERVISOR -->|restart on panic| EXPIRY
    SUPERVISOR -->|restart on panic| REDRIVE
    SUPERVISOR -->|restart on panic| RETENTION
```

---

## Data flow: payment lifecycle

```mermaid
sequenceDiagram
    participant M as Merchant app
    participant API as HTTP API
    participant DB as SQLite
    participant STREAM as SSE listener / Poller
    participant W as Webhook dispatcher

    M->>API: POST /v1/payments {amount, asset, memo, webhook_url}
    API->>DB: INSERT payments (status=pending)
    API-->>M: 201 {id, destination_address, memo}

    Note over STREAM: Stellar tx arrives at gateway account
    STREAM->>DB: INSERT processed_transactions (dedup)
    STREAM->>DB: UPDATE payments SET status=completed|underpaid|overpaid
    STREAM->>W: dispatch payment.completed (or .underpaid / .overpaid)
    W->>M: POST signed webhook
    W->>DB: INSERT webhook_deliveries (status=delivered|failed)

    Note over W: On failure, redrive worker retries
    W-->>DB: UPDATE webhook_deliveries status=failed
    W->>M: POST signed webhook (retry)
```

---

## Payment state machine

```mermaid
stateDiagram-v2
    [*] --> pending : POST /v1/payments

    pending --> completed : exact payment received
    pending --> overpaid  : excess payment received
    pending --> underpaid : partial payment received
    pending --> expired   : TTL exceeded (expiry sweeper)

    underpaid --> completed : top-up brings total to exact amount
    underpaid --> overpaid  : top-up exceeds required amount
    underpaid --> expired   : TTL exceeded while still short

    completed --> [*]
    overpaid  --> [*]
    expired   --> [*]
```

**Terminal states** are `completed`, `overpaid`, and `expired`. Transitions into terminal states are guarded by an insert into `processed_transactions`; a duplicate Stellar transaction hash is ignored, making settlement idempotent.

---

## Webhook delivery state machine

```mermaid
stateDiagram-v2
    [*] --> pending : event emitted

    pending --> sending   : worker claims row (sets claimed_at)
    sending --> delivered : HTTP 2xx from merchant
    sending --> failed    : non-2xx / timeout / SSRF block

    failed --> sending : redrive worker retries
    delivered --> [*]
```

---

## Database table ownership

| Table | Owner(s) | Purpose |
|---|---|---|
| `payments` | HTTP API, SSE listener, Poller, Expiry sweeper | Payment intent lifecycle |
| `processed_transactions` | SSE listener, Poller | Dedup guard — one row per Stellar tx hash |
| `payment_alternatives` | SSE listener, Poller | Partial-payment tracking for underpaid intents |
| `webhook_deliveries` | Webhook dispatcher, Redrive worker | Delivery attempts and status |
| `merchants` | HTTP API (admin routes) | Merchant accounts |
| `api_keys` | HTTP API (admin routes) | Per-merchant API key hashes |
| `idempotency_keys` | HTTP API | Dedup for idempotent payment creates |
| `api_key_idempotency_keys` | HTTP API | Dedup for idempotent key issuance |
| `kv_state` | Config, Horizon listener | Persistent cursor for the SSE stream |

---

## Component responsibilities

| Component | File | Responsibility |
|---|---|---|
| HTTP API | `src/api/` | Route handling, auth, rate limiting, response serialisation |
| Horizon SSE listener | `src/horizon.rs` | Real-time stream of Stellar transactions; primary settlement path |
| Interval poller | `src/horizon.rs` | Periodic Horizon poll; reconciles transactions missed by the stream |
| Expiry sweeper | `src/expiry.rs` | Scans `payments` for intents past their `expires_at`; emits `payment.expired` |
| Webhook dispatcher | `src/webhook.rs` | HMAC-signed POST delivery; both inline (from listeners) and redrive |
| Redrive worker | `src/webhook.rs` | Re-attempts `failed` delivery rows left by a crash or timeout |
| Retention pruner | `src/retention.rs` | Deletes aged `webhook_deliveries` and `idempotency_keys` rows |
| Supervisor | `src/supervise.rs` | Monitors background tasks; restarts after panics up to a crash-loop threshold |
| Config | `src/config.rs` | Reads and validates all environment variables at startup; fails fast |
| DB | `src/db.rs` | SQLite pool via sqlx; inline migrations; idempotent schema evolution |
| Money | `src/money.rs` | Stroop-exact amount parsing and serialisation |
| SSRF guard | `src/ssrf.rs` | Resolves webhook URLs and rejects private/loopback targets |
