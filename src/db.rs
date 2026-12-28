use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Acquire, Pool, Row, Sqlite};
use std::str::FromStr;
use std::time::Duration;

pub type Db = Pool<Sqlite>;

/// Connection options the service runs with in production: WAL so a single
/// writer and many readers proceed concurrently, `synchronous = NORMAL` (safe
/// under WAL), and a busy timeout so contending writers wait rather than fail
/// with `SQLITE_BUSY`.
///
/// Kept in the library rather than `main.rs` so tests can assert the PRAGMAs
/// each pooled connection actually ends up with (issue #642): builder methods
/// on `SqliteConnectOptions` have been renamed or re-defaulted across sqlx
/// majors before, and a silent change here would only show up as lock
/// contention in production.
pub fn connect_options(database_url: &str, busy_timeout: Duration) -> Result<SqliteConnectOptions> {
    Ok(SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(busy_timeout)
        /* SQLite disables foreign-key enforcement per connection by default,
        so declaring `REFERENCES` in the schema is not enough: without this
        every pooled connection would happily accept an orphan row. Set it
        explicitly rather than relying on a sqlx default that has changed
        across majors (issue #271). */
        .foreign_keys(true))
}

/// Open the SQLite pool with [`connect_options`].
pub async fn open_pool(
    database_url: &str,
    max_connections: u32,
    busy_timeout: Duration,
) -> Result<Db> {
    Ok(SqlitePoolOptions::new()
        .max_connections(max_connections)
        .connect_with(connect_options(database_url, busy_timeout)?)
        .await?)
}

/// Normalize a raw SQLite timestamp to strict RFC 3339 UTC with a Z suffix.
///
/// Handles both legacy rows (`"2026-04-29 15:00:00"` / `"2026-04-29T15:00:00"`)
/// and already-correct rows (`"2026-04-29T15:00:00Z"`). Any value that doesn't
/// look like a 19-character datetime is returned unchanged so we never silently
/// corrupt unexpected data.
fn normalize_ts(raw: &str) -> String {
    let s = raw.trim();
    // Already has an explicit offset/Z — nothing to do.
    if s.ends_with('Z') || s.contains('+') {
        return s.to_string();
    }
    // Replace the space separator with T if present, then append Z.
    if s.len() == 19 {
        let with_t = s.replacen(' ', "T", 1);
        return format!("{with_t}Z");
    }
    s.to_string()
}

/// Creates and upgrades the schema. Databases created before the status CHECK
/// constraints existed also need [`enforce_status_checks`], which `main` runs
/// right after this function.
pub async fn migrate(pool: &Db) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS payments (
            id TEXT PRIMARY KEY,
            merchant_id TEXT NOT NULL DEFAULT 'anonymous',
            destination_address TEXT NOT NULL,
            memo TEXT NOT NULL UNIQUE,
            amount TEXT NOT NULL,
            asset TEXT NOT NULL DEFAULT 'XLM',
            asset_issuer TEXT,
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'completed', 'underpaid', 'expired')),
            webhook_url TEXT,
            webhook_events TEXT,
            tx_hash TEXT,
            paid_amount TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            expires_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now','+1 hour')),
            price_currency TEXT,
            price_amount TEXT,
            quote_rate TEXT,
            quoted_at TEXT
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Bring pre-existing payment tables up to schema. New databases already have
    `expires_at` from the CREATE TABLE above; older ones need it added in
    place. SQLite rejects a non-constant DEFAULT on ALTER ... ADD COLUMN, so we
    add it nullable and backfill below. */
    let has_expires_at: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('payments') WHERE name = 'expires_at'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_expires_at == 0 {
        sqlx::query("ALTER TABLE payments ADD COLUMN expires_at TEXT")
            .execute(&mut *tx)
            .await?;
    }
    /* Backfill any row without an expiry (legacy rows, or rows inserted in the
    brief window before the column existed). `created_at + 1h` mirrors the
    default TTL; SQLite's date functions accept the stored RFC 3339 `Z` form. */
    sqlx::query(
        "UPDATE payments
            SET expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', created_at, '+1 hour')
          WHERE expires_at IS NULL",
    )
    .execute(&mut *tx)
    .await?;

    /* `webhook_events` (issue #1257) is the per-intent subscription list: a
    JSON array of event names the merchant wants delivered to the intent's
    `webhook_url`. NULL means "every event", which preserves the behaviour
    existing receivers were built against; an empty array means "no events",
    i.e. the URL is kept but nothing is dispatched to it. */
    let has_webhook_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('payments') WHERE name = 'webhook_events'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_webhook_events == 0 {
        sqlx::query("ALTER TABLE payments ADD COLUMN webhook_events TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* `asset_issuer` completes the asset identity of an intent. Only the code
    used to be stored, so which USDC (say) a historical row referred to lived in
    process configuration and changed whenever `ACCEPTED_ASSETS` was edited
    (issue #223). Existing databases get the column added in place; it is
    nullable by design — NULL means the native asset, which has no issuer.
    Rows created before this migration are backfilled, best-effort, from the
    configured allow-list by [`backfill_asset_issuers`]. */
    let has_asset_issuer: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('payments') WHERE name = 'asset_issuer'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_asset_issuer == 0 {
        sqlx::query("ALTER TABLE payments ADD COLUMN asset_issuer TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* A fiat-priced intent (`price` on POST /payments) records the quote it was
    priced at: the fiat currency and amount, the rate used, and when it was
    taken. Its expiry is the intent's own `expires_at`, so the quote lapses with
    the TTL. All four are nullable: NULL means the intent was created with an
    on-chain `amount` and has no quote. */
    for (column, decl) in [
        ("price_currency", "TEXT"),
        ("price_amount", "TEXT"),
        ("quote_rate", "TEXT"),
        ("quoted_at", "TEXT"),
    ] {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('payments') WHERE name = ?",
        )
        .bind(column)
        .fetch_one(&mut *tx)
        .await?;
        if present == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE payments ADD COLUMN {column} {decl}"
            )))
            .execute(&mut *tx)
            .await?;
        }
    }

    /* `memo_type` (issue #1254): `"text"` for the default 8-character hex memo,
    `"id"` for a u64 numeric MEMO_ID memo needed by custodial exchanges and
    wallets that only accept numeric memo inputs. Existing rows default to
    `"text"`. */
    let has_memo_type: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('payments') WHERE name = 'memo_type'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_memo_type == 0 {
        sqlx::query("ALTER TABLE payments ADD COLUMN memo_type TEXT NOT NULL DEFAULT 'text'")
            .execute(&mut *tx)
            .await?;
    }

    /* idx_payments_memo duplicates the automatic unique index SQLite creates for
    the UNIQUE constraint on payments.memo (issue #1002). Drop it so every
    insert/update no longer maintains two identical index entries. The unique
    constraint index still satisfies any lookup by memo. */
    sqlx::query("DROP INDEX IF EXISTS idx_payments_memo")
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_payments_status ON payments(status)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_payments_created_id ON payments(created_at DESC, id DESC)",
    )
    .execute(&mut *tx)
    .await?;
    /* Composite index for merchant-scoped list, count and summary queries
    (issue #1001). Every merchant-facing query filters on merchant_id first;
    without a leading merchant_id index those queries walk the global
    created_at index and discard other merchants' rows. This index serves
    list_payments (offset), list_payments_keyset and payments_summary. */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_payments_merchant_created
         ON payments(merchant_id, created_at DESC, id DESC)",
    )
    .execute(&mut *tx)
    .await?;
    /* Partial composite index for the watchable-status queries (list_pending,
    expire_overdue, find_pending_by_memo) that run on every poll/sweep cycle.
    SQLite can satisfy both the `status IN (...)` filter and the `expires_at`
    comparison from this one index instead of scanning every matching-status
    row before evaluating expiry (issue #270). */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_payments_status_expires_at ON payments(status, expires_at)
         WHERE status IN ('pending', 'underpaid')",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS webhook_deliveries (
            id TEXT PRIMARY KEY,
            payment_id TEXT NOT NULL,
            url TEXT NOT NULL,
            payload TEXT NOT NULL,
            event_type TEXT,
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sending', 'delivered', 'failed')),
            attempts INTEGER NOT NULL DEFAULT 0,
            last_attempt TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Bring pre-existing delivery tables up to schema. `event_type` records
    which event the payload represents so a redelivery can echo the original
    `X-StellarGate-Event` header instead of guessing. Rows written before this
    column existed stay NULL; readers fall back to the `event` field inside the
    stored payload. */
    let has_event_type: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('webhook_deliveries') WHERE name = 'event_type'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_event_type == 0 {
        sqlx::query("ALTER TABLE webhook_deliveries ADD COLUMN event_type TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* Back-fill `event_type` for legacy rows whose column is NULL but whose
    stored payload carries an `event` field (issue #237). This makes the
    FALLBACK_EVENT path in `WebhookDelivery::event` genuinely unreachable for
    rows this gateway wrote — the fallback is only needed for payloads that
    could not be parsed at all (corruption, manual edits), which should never
    happen for rows we inserted ourselves.
    The JSON path expression `json_extract(payload, '$.event')` returns NULL
    when the field is absent, keeping those rows NULL (they remain for the
    fallback). This is a no-op for rows that already have event_type set. */
    sqlx::query(
        "UPDATE webhook_deliveries
            SET event_type = json_extract(payload, '$.event')
          WHERE event_type IS NULL
            AND json_extract(payload, '$.event') IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;

    /* `acknowledged_at` records that somebody has seen a terminal failure and
    acted on it — set by the bulk requeue/acknowledge endpoint. It exists so
    retention can distinguish "this failure was dealt with" from "nobody has
    looked at this yet", and refuse to delete the latter (issue #319). Rows
    that predate the column are NULL, i.e. unacknowledged, which is the safe
    reading: we do not know that anyone saw them. */
    let has_acknowledged_at: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('webhook_deliveries') WHERE name = 'acknowledged_at'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_acknowledged_at == 0 {
        sqlx::query("ALTER TABLE webhook_deliveries ADD COLUMN acknowledged_at TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* Manual redeliveries must not share the automatic redrive budget (issue
    #235). `manual_attempts` is incremented by POST .../redeliver; the redrive
    worker only looks at `attempts`. */
    let has_manual_attempts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('webhook_deliveries') WHERE name = 'manual_attempts'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_manual_attempts == 0 {
        sqlx::query(
            "ALTER TABLE webhook_deliveries ADD COLUMN manual_attempts INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&mut *tx)
        .await?;
    }

    /* `claimed_at` supports the atomic claim step (issue #993): the redrive
    worker and manual redeliver both write `status = 'sending'` with this
    timestamp before sending, so a concurrent second caller sees `status NOT IN
    ('pending','failed')` and backs off. Stale `sending` rows left by a crash
    are detected by comparing `claimed_at` against a grace window. */
    let has_claimed_at: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('webhook_deliveries') WHERE name = 'claimed_at'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_claimed_at == 0 {
        sqlx::query("ALTER TABLE webhook_deliveries ADD COLUMN claimed_at TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* Durable key/value state — used by the Horizon poller to persist its
    paging cursor so it resumes exactly where it left off across restarts. */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS kv_state (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Merchants are provisioned via POST /merchants. The raw API key is never
    stored; only its SHA-256 hex digest is persisted so a DB breach does not
    expose live credentials. `api_key_hash` is nullable: it exists only for
    compatibility with merchants created before the `api_keys` table (one row
    per credential) became the source of truth — a merchant provisioned today
    has its keys exclusively in `api_keys` and carries no value here. */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS merchants (
            id TEXT PRIMARY KEY,
            api_key_hash TEXT UNIQUE,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* API keys, one row per credential rather than one per merchant, so a key
    can be rotated (issue a second, revoke the first) and revoked individually
    without disturbing the merchant record.

    Only the SHA-256 digest is stored; `prefix` keeps the first few characters
    of the raw key so an operator can tell two keys apart in a list without the
    secret being recoverable. `revoked_at` is a tombstone rather than a delete
    so an audit trail survives revocation.

    `scope` bounds what the key may do (see [`KeyScope`]). */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS api_keys (
            id TEXT PRIMARY KEY,
            merchant_id TEXT NOT NULL,
            key_hash TEXT NOT NULL UNIQUE,
            prefix TEXT NOT NULL,
            label TEXT,
            scope TEXT NOT NULL DEFAULT 'write' CHECK (scope IN ('read', 'write')),
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            last_used_at TEXT,
            revoked_at TEXT,
            expires_at TEXT
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Databases created before optional key expiry (issue #1198) lack the
    column. Add it nullable: NULL means the key never expires. */
    let has_key_expires_at: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('api_keys') WHERE name = 'expires_at'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if has_key_expires_at == 0 {
        sqlx::query("ALTER TABLE api_keys ADD COLUMN expires_at TEXT")
            .execute(&mut *tx)
            .await?;
    }

    /* idx_api_keys_hash duplicates the automatic unique index SQLite creates for
    the UNIQUE constraint on api_keys.key_hash (issue #1002). The constraint
    index already serves every hash lookup, so the explicit index only wastes
    a write on every insert/update. Drop it; the constraint index remains. */
    sqlx::query("DROP INDEX IF EXISTS idx_api_keys_hash")
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_api_keys_merchant ON api_keys(merchant_id)")
        .execute(&mut *tx)
        .await?;

    /* Defense-in-depth for issue #621: `revoke_api_key` already refuses to
    revoke a merchant's last active key atomically, but this trigger enforces
    the same invariant in the database itself, so any other code path (or a
    future regression) that tombstones the final active key is rejected
    within the same statement/transaction. "Active" here means usable: not
    revoked and not past `expires_at` (issue #1198), so an expired key cannot
    keep a merchant's revocation guard satisfied. */
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS trg_api_keys_keep_one_active
         BEFORE UPDATE OF revoked_at ON api_keys
         WHEN OLD.revoked_at IS NULL
          AND NEW.revoked_at IS NOT NULL
          AND (SELECT COUNT(*) FROM api_keys
                WHERE merchant_id = OLD.merchant_id AND revoked_at IS NULL
                  AND (expires_at IS NULL
                       OR expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now'))) <= 1
         BEGIN
             SELECT RAISE(ABORT, 'last_active_key');
         END",
    )
    .execute(&mut *tx)
    .await?;

    /* Carry pre-existing single-key merchants across. Their raw key is not
    recoverable, but the hash is all authentication needs, so keys issued
    before this table existed keep working. The prefix is unknown for those
    rows — mark them rather than inventing one. */
    sqlx::query(
        "INSERT OR IGNORE INTO api_keys (id, merchant_id, key_hash, prefix, label, created_at)
         SELECT lower(hex(randomblob(16))), id, api_key_hash, 'legacy', 'migrated', created_at
           FROM merchants
          WHERE api_key_hash IS NOT NULL AND api_key_hash <> ''",
    )
    .execute(&mut *tx)
    .await?;

    /* `webhook_deliveries` is queried by payment_id on every delivery listing
    and by the redrive worker; without this it is a full scan (issue #112). */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_payment
         ON webhook_deliveries(payment_id)",
    )
    .execute(&mut *tx)
    .await?;

    /* Partial index covering the redrive worker's per-tick query (issue #239).
    The query filters on `status IN ('pending', 'failed')` plus `attempts <
    max_attempts`, then applies date arithmetic over `last_attempt` /
    `created_at`. Two properties matter here:

    1. The `WHERE status IN ('pending', 'failed')` partial clause keeps the
       index tiny: in steady state almost every row is `delivered` and therefore
       immediately excluded — a full table index would grow without bound and
       still need to visit the status check first.
    2. Including `attempts`, `last_attempt`, and `created_at` in the index
       covers the remaining predicates as much as SQLite's limited expression
       indexing allows; the date-arithmetic expression is not sargable, but
       narrowing the candidate set to the handful of non-delivered, under-cap
       rows first is where the dominant win is.

    Verified with EXPLAIN QUERY PLAN: `list_redrivable_deliveries` now shows
    "SEARCH webhook_deliveries USING INDEX idx_webhook_deliveries_redrive"
    instead of a full table scan (see `redrive_index_is_used` test). */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_redrive
         ON webhook_deliveries(status, attempts, last_attempt, created_at)
         WHERE status IN ('pending', 'failed')",
    )
    .execute(&mut *tx)
    .await?;

    /* prune_webhook_deliveries filters on COALESCE(last_attempt, created_at)
    for status IN ('delivered', 'failed'). The redrive partial index above
    covers only 'pending'/'failed', so 'delivered' rows — the vast majority
    at steady state — were previously unindexed, forcing a full table scan
    on every retention batch while holding the write lock (issue #1000).
    This non-partial index on (status, last_attempt, created_at) covers
    both the status filter and the date range for every terminal status. */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_status_activity
         ON webhook_deliveries(status, last_attempt, created_at)",
    )
    .execute(&mut *tx)
    .await?;

    /* Idempotency keys for payment creation. A key is unique per merchant and
    maps to the payment id minted for the first request that used it, so a
    client retrying after a network blip gets the original payment back
    instead of a duplicate intent. */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS idempotency_keys (
            merchant_id TEXT NOT NULL,
            idempotency_key TEXT NOT NULL,
            payment_id TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            PRIMARY KEY (merchant_id, idempotency_key)
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* prune_idempotency_keys filters on created_at; without this index every
    batch scans the whole table while holding the write lock (issue #1000). */
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_idempotency_keys_created_at
         ON idempotency_keys(created_at)",
    )
    .execute(&mut *tx)
    .await?;

    /* Idempotency keys for API key issuance, kept apart from the payment table
    above because the value is a key id, not a payment id. Scoped per merchant
    like payment keys. */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS api_key_idempotency_keys (
            merchant_id TEXT NOT NULL,
            idempotency_key TEXT NOT NULL,
            key_id TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            PRIMARY KEY (merchant_id, idempotency_key)
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Every on-chain transaction we credit to an intent, one row per
    (payment_id, tx_hash, operation_index). The cumulative received amount for
    an intent is the SUM of `amount_stroops` over its rows, so re-seeing a
    transaction (on a later poll cycle, over the stream, or from a concurrent
    reconciler) is an idempotent no-op instead of a double-credit.
    `amount_stroops` is the integer stroop value so SUM is exact.

    `operation_index` distinguishes multiple payment operations that share the
    same transaction hash (e.g. a wallet that splits one payment into two ops
    in one Stellar transaction). Without it the second operation would hit a
    PRIMARY KEY conflict and be silently dropped, leaving the intent
    under-credited (issue #613). It is derived from the Horizon operation's
    own paging token, which encodes a per-operation sequence number; existing
    rows default to 0 via migration (issue #616). */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS processed_transactions (
            payment_id TEXT NOT NULL,
            /* The transaction hash is part of the dedup key, so an empty value
            would make every unhashed record collide and silently discard all
            but the first (issue #224). Reject it in the schema as well as at
            the write path. */
            tx_hash TEXT NOT NULL CHECK (tx_hash <> ''),
            /* Index of this operation within its transaction (0-based). Used
            together with tx_hash to uniquely identify a single payment
            operation so that a multi-op transaction credits each op
            independently (issue #613). Defaults to 0 for rows added before
            this column existed (issue #616). */
            operation_index INTEGER NOT NULL DEFAULT 0,
            amount_stroops INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            PRIMARY KEY (payment_id, tx_hash, operation_index)
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Extra `(asset, amount)` pairs a multi-asset intent accepts (issue #1204).
    Every pair of such an intent is stored here, in the order the merchant
    listed them, including the first one, which is also mirrored into
    `payments` for single-asset readers. Intents created with a single asset
    have no rows here. Like `processed_transactions`, rows are not keyed by a
    foreign key, so rebuilding `payments` cannot cascade-delete them. */
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS payment_alternatives (
            payment_id TEXT NOT NULL,
            asset TEXT NOT NULL,
            asset_issuer TEXT,
            amount TEXT NOT NULL,
            position INTEGER NOT NULL,
            PRIMARY KEY (payment_id, asset, asset_issuer)
        )",
    )
    .execute(&mut *tx)
    .await?;

    /* Migration: add `operation_index` to existing databases that were created
    before issue #613 was fixed. SQLite forbids a non-constant DEFAULT on
    ALTER TABLE ADD COLUMN, but 0 is a constant and correct: every row written
    by the old code represented the sole (or first) payment operation in its
    transaction, so index 0 is accurate and preserves the received-amount
    ledger without requiring a data backfill (issue #616). */
    let has_op_index: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('processed_transactions')
         WHERE name = 'operation_index'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !has_op_index {
        sqlx::query(
            "ALTER TABLE processed_transactions ADD COLUMN operation_index INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&mut *tx)
        .await?;
    }

    /* Backfill from legacy rows that recorded only the most-recent `tx_hash`
    and a cumulative `paid_amount`, so upgrading preserves the received-amount
    ledger for intents that are still in flight. Idempotent via ON CONFLICT, so
    it is safe to run on every startup. */
    let legacy = sqlx::query(
        "SELECT id, tx_hash, paid_amount FROM payments
         WHERE tx_hash IS NOT NULL AND tx_hash <> '' AND paid_amount IS NOT NULL",
    )
    .fetch_all(&mut *tx)
    .await?;
    for row in &legacy {
        let id: String = row.get("id");
        let tx_hash: String = row.get("tx_hash");
        let paid_amount: String = row.get("paid_amount");
        if let Some(stroops) = crate::money::parse_stroops(&paid_amount) {
            sqlx::query(
                "INSERT INTO processed_transactions (payment_id, tx_hash, operation_index, amount_stroops)
                 VALUES (?, ?, 0, ?)
                 ON CONFLICT(payment_id, tx_hash, operation_index) DO NOTHING",
            )
            .bind(&id)
            .bind(&tx_hash)
            .bind(stroops)
            .execute(&mut *tx)
            .await?;
        }
    }

    /* Rows written before issue #224 was fixed may carry an empty `tx_hash`,
    where two distinct unhashed records collapsed onto one primary key. We do
    not delete them — the amount they carry was really received, and dropping
    the row would silently reduce an intent's paid total — but we surface them
    so an operator can reconcile against the ledger by hand. */
    let unhashed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM processed_transactions WHERE tx_hash = ''")
            .fetch_one(&mut *tx)
            .await?;
    if unhashed > 0 {
        tracing::warn!(
            rows = unhashed,
            "processed_transactions contains rows with an empty tx_hash, written before \
             unhashed Horizon records were rejected; these may under-count an intent's \
             received amount and should be reconciled against Horizon by hand"
        );
    }

    /* Normalise legacy rows that were written by the old datetime('now') default,
    which produced "YYYY-MM-DD HH:MM:SS" (space, no Z). Safe to run on every
    startup — the WHERE clause skips rows that are already RFC 3339. */
    for tbl_col in [
        ("payments", "created_at"),
        ("payments", "updated_at"),
        ("webhook_deliveries", "created_at"),
    ] {
        let sql = format!(
            "UPDATE {} SET {col} = replace({col}, ' ', 'T') || 'Z' WHERE {col} NOT LIKE '%T%'",
            tbl_col.0,
            col = tbl_col.1
        );
        // Table and column names come from the fixed list above, never from
        // input, so interpolating them is safe.
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Statuses the API and the watcher write. The CHECK constraints keep any other
/// value out of these tables: a row with an unknown status is handled by no
/// query, so it is never swept, redriven or pruned.
const PAYMENT_STATUSES: [&str; 4] = ["pending", "completed", "underpaid", "expired"];
const WEBHOOK_DELIVERY_STATUSES: [&str; 4] = ["pending", "sending", "delivered", "failed"];

/// Final DDL for `payments`, used when rebuilding a table created before the
/// CHECK existed. Matches the fresh-database statement in [`migrate`].
const PAYMENTS_REBUILD_DDL: &str = "CREATE TABLE payments (
            id TEXT PRIMARY KEY,
            merchant_id TEXT NOT NULL DEFAULT 'anonymous',
            destination_address TEXT NOT NULL,
            memo TEXT NOT NULL UNIQUE,
            amount TEXT NOT NULL,
            asset TEXT NOT NULL DEFAULT 'XLM',
            asset_issuer TEXT,
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'completed', 'underpaid', 'expired')),
            webhook_url TEXT,
            webhook_events TEXT,
            tx_hash TEXT,
            paid_amount TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            expires_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now','+1 hour')),
            price_currency TEXT,
            price_amount TEXT,
            quote_rate TEXT,
            quoted_at TEXT
        )";

/// Final DDL for `webhook_deliveries`, used when rebuilding a table created
/// before the CHECK existed.
const WEBHOOK_DELIVERIES_REBUILD_DDL: &str = "CREATE TABLE webhook_deliveries (
            id TEXT PRIMARY KEY,
            payment_id TEXT NOT NULL,
            url TEXT NOT NULL,
            payload TEXT NOT NULL,
            event_type TEXT,
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sending', 'delivered', 'failed')),
            attempts INTEGER NOT NULL DEFAULT 0,
            last_attempt TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
            acknowledged_at TEXT,
            manual_attempts INTEGER NOT NULL DEFAULT 0,
            claimed_at TEXT
        )";

const PAYMENTS_INDEXES: [&str; 4] = [
    "CREATE INDEX IF NOT EXISTS idx_payments_memo ON payments(memo)",
    "CREATE INDEX IF NOT EXISTS idx_payments_status ON payments(status)",
    "CREATE INDEX IF NOT EXISTS idx_payments_created_id ON payments(created_at DESC, id DESC)",
    "CREATE INDEX IF NOT EXISTS idx_payments_status_expires_at ON payments(status, expires_at)
         WHERE status IN ('pending', 'underpaid')",
];

const WEBHOOK_DELIVERIES_INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_payment ON webhook_deliveries(payment_id)",
    "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_redrive
         ON webhook_deliveries(status, attempts, last_attempt, created_at)
         WHERE status IN ('pending', 'failed')",
];

/// Rows whose status is outside the allowed set, as `(table, status, count)`.
/// Empty when every row is valid.
pub async fn out_of_set_statuses(pool: &Db) -> Result<Vec<(String, String, i64)>> {
    let checks: Vec<(&str, &[&str])> = vec![
        ("payments", &PAYMENT_STATUSES[..]),
        ("webhook_deliveries", &WEBHOOK_DELIVERY_STATUSES[..]),
    ];

    let mut found = Vec::new();
    for (table, allowed) in checks {
        let placeholders = vec!["?"; allowed.len()].join(", ");
        let sql = format!(
            "SELECT status, COUNT(*) FROM {table} WHERE status NOT IN ({placeholders}) GROUP BY status"
        );
        let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
        for status in allowed {
            query = query.bind(*status);
        }
        for (status, count) in query.fetch_all(pool).await? {
            found.push((table.to_string(), status, count));
        }
    }
    Ok(found)
}

/// True when `table` exists and its stored DDL has no status CHECK.
async fn lacks_status_check(pool: &Db, table: &str) -> Result<bool> {
    let ddl: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_optional(pool)
            .await?;
    Ok(ddl.is_some_and(|sql| !sql.contains("CHECK (status IN")))
}

/// Adds the status CHECK to tables created before it existed.
///
/// Reports every row whose status is outside the allowed set. When any such row
/// exists, the constraint is not added: the rebuild would fail on that row, and
/// the row is what needs fixing. The warning names each offending value.
pub async fn enforce_status_checks(pool: &Db) -> Result<()> {
    let out_of_set = out_of_set_statuses(pool).await?;
    if !out_of_set.is_empty() {
        for (table, status, count) in &out_of_set {
            tracing::warn!(
                table = %table,
                status = %status,
                count,
                "rows with a status outside the allowed set; status CHECK not added"
            );
        }
        return Ok(());
    }

    if lacks_status_check(pool, "payments").await? {
        rebuild_table(pool, "payments", PAYMENTS_REBUILD_DDL, &PAYMENTS_INDEXES).await?;
    }
    if lacks_status_check(pool, "webhook_deliveries").await? {
        rebuild_table(
            pool,
            "webhook_deliveries",
            WEBHOOK_DELIVERIES_REBUILD_DDL,
            &WEBHOOK_DELIVERIES_INDEXES,
        )
        .await?;
    }
    Ok(())
}

/// Rebuilds `table` from `create` and copies every row across.
///
/// Runs with foreign keys off on one connection. Dropping `payments` with them
/// on would cascade-delete its deliveries. Foreign keys are switched back on
/// afterwards whether or not the rebuild succeeded.
async fn rebuild_table(pool: &Db, table: &str, create: &str, indexes: &[&str]) -> Result<()> {
    let mut conn = pool.acquire().await?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await?;

    let outcome = rebuild_on(&mut *conn, table, create, indexes).await;

    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await?;
    outcome
}

/// The transactional body of [`rebuild_table`]: copy, drop, create, restore,
/// index, then `foreign_key_check`. Commits only if the check is clean.
async fn rebuild_on(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    create: &str,
    indexes: &[&str],
) -> Result<()> {
    let mut tx = conn.begin().await?;

    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TEMP TABLE {table}_rebuild_src AS SELECT * FROM {table}"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&mut *tx)
        .await?;
    sqlx::query(create).execute(&mut *tx).await?;

    let columns: Vec<String> =
        sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .fetch_all(&mut *tx)
            .await?;
    let column_list = columns.join(", ");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} ({column_list}) SELECT {column_list} FROM temp.{table}_rebuild_src"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE temp.{table}_rebuild_src")))
        .execute(&mut *tx)
        .await?;

    for index in indexes {
        sqlx::query(index).execute(&mut *tx).await?;
    }

    if !sqlx::query::<sqlx::Sqlite>("PRAGMA foreign_key_check")
        .fetch_all(&mut *tx)
        .await?
        .is_empty()
    {
        anyhow::bail!("foreign key check failed after rebuilding {table}");
    }

    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Payment {
    pub id: String,
    pub merchant_id: String,
    pub destination_address: String,
    pub memo: String,
    pub amount: String,
    pub asset: String,
    /// Issuer of the asset this intent was priced in, as an `G…` account id.
    /// `None` means the native asset (XLM), which has no issuer.
    ///
    /// Persisted at creation time from the accepted-asset allow-list so that
    /// editing `ACCEPTED_ASSETS` later cannot retroactively change which asset
    /// a historical intent refers to (issue #223).
    pub asset_issuer: Option<String>,
    pub status: String,
    pub webhook_url: Option<String>,
    /// Per-intent webhook subscription (issue #1257): a JSON array of event
    /// names (`"payment.completed"`, …) that should be dispatched to
    /// `webhook_url`. `None` means every event — the behaviour existing
    /// receivers were built against, so an absent list must keep delivering
    /// new event types as they are introduced.
    pub webhook_events: Option<String>,
    pub tx_hash: Option<String>,
    pub paid_amount: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// When this intent stops being `pending` and is swept to `expired`.
    pub expires_at: String,
    /// Fiat currency the intent was priced in, when created with `price`.
    pub price_currency: Option<String>,
    /// The fiat amount the intent was priced at, when created with `price`.
    pub price_amount: Option<String>,
    /// Fiat per one unit of `asset` used to convert `price_amount` into
    /// `amount`, when created with `price`.
    pub quote_rate: Option<String>,
    /// When the quote was taken, when created with `price`.
    pub quoted_at: Option<String>,
    /// Memo type for this intent: `"text"` (default, 8-character hex) or
    /// `"id"` (u64 numeric memo for exchanges/wallets that only accept
    /// numeric MEMO_ID inputs — issue #1254).
    pub memo_type: String,
}

fn row_to_payment(row: &sqlx::sqlite::SqliteRow) -> Payment {
    Payment {
        id: row.get("id"),
        merchant_id: row.get("merchant_id"),
        destination_address: row.get("destination_address"),
        memo: row.get("memo"),
        amount: row.get("amount"),
        asset: row.get("asset"),
        asset_issuer: row.get("asset_issuer"),
        status: row.get("status"),
        webhook_url: row.get("webhook_url"),
        webhook_events: row.get("webhook_events"),
        tx_hash: row.get("tx_hash"),
        paid_amount: row.get("paid_amount"),
        created_at: normalize_ts(&row.get::<String, _>("created_at")),
        updated_at: normalize_ts(&row.get::<String, _>("updated_at")),
        expires_at: normalize_ts(&row.get::<String, _>("expires_at")),
        price_currency: row.get("price_currency"),
        price_amount: row.get("price_amount"),
        quote_rate: row.get("quote_rate"),
        quoted_at: row.get::<Option<String>, _>("quoted_at").map(|t| normalize_ts(&t)),
        memo_type: row.get::<Option<String>, _>("memo_type").unwrap_or_else(|| "text".to_string()),
    }
}

/// Fields needed to insert a new payment intent.
pub struct NewPayment<'a> {
    pub id: &'a str,
    pub merchant_id: &'a str,
    pub destination_address: &'a str,
    pub memo: &'a str,
    pub amount: &'a str,
    /// Issuer of `asset`, or `None` for the native asset. Resolved from the
    /// accepted-asset allow-list by the caller and stored alongside the code so
    /// the pair is a complete asset identity (issue #223).
    pub asset_issuer: Option<&'a str>,
    pub asset: &'a str,
    pub webhook_url: Option<&'a str>,
    /// Serialized JSON array of subscribed webhook event names, or `None` for
    /// "all events" (issue #1257). The caller has already validated the names
    /// against [`crate::webhook::EVENT_TYPES`].
    pub webhook_events: Option<&'a str>,
    /// Seconds from now until the intent expires. The expiry timestamp is
    /// computed by SQLite at insert time as `now + ttl_secs`.
    pub ttl_secs: i64,
    /// Memo type: `"text"` (default) or `"id"` (issue #1254).
    pub memo_type: &'a str,
}

/// The fiat quote an intent was priced at, persisted alongside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentQuote {
    /// Fiat currency code, e.g. `USD`.
    pub currency: String,
    /// The fiat amount being charged, e.g. `10.00`.
    pub price_amount: String,
    /// Fiat per one unit of the intent's asset, e.g. `0.12`.
    pub rate: String,
}

pub async fn create_payment(pool: &Db, new: NewPayment<'_>) -> Result<Payment> {
    create_payment_quoted(pool, new, None).await
}

/// [`create_payment`], additionally recording the fiat `quote` the intent's
/// `amount` was derived from. `quoted_at` is stamped by SQLite at insert time,
/// on the same clock as `created_at`.
pub async fn create_payment_quoted(
    pool: &Db,
    new: NewPayment<'_>,
    quote: Option<&PaymentQuote>,
) -> Result<Payment> {
    create_payment_with_pairs(pool, new, quote, &[]).await
}

/// One `(asset, amount)` pair an intent accepts (issue #1204).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedPair {
    pub asset: String,
    /// Issuer of `asset`, or `None` for the native asset.
    pub asset_issuer: Option<String>,
    pub amount: String,
}

/// [`create_payment_quoted`], additionally recording every pair in `pairs` as an
/// acceptable payment for the intent. When `pairs` is non-empty, the first
/// pair must be the one in `new` (it is also the intent's primary asset). The
/// intent and its pairs are inserted in one transaction.
pub async fn create_payment_with_pairs(
    pool: &Db,
    new: NewPayment<'_>,
    quote: Option<&PaymentQuote>,
    pairs: &[AcceptedPair],
) -> Result<Payment> {
    /* Canonicalize every amount: parse to stroops, then convert back to the
    canonical string representation. This ensures "10.00", "10.0", and "10"
    all serialize identically, eliminating spurious string-based comparisons
    across create/get/webhook responses. Request input has already been held
    to the strict format by the API layer (issue #1187); this canonicalization
    is what makes the echoed amount predictable. */
    let canonical_amount =
        crate::money::parse_stroops(new.amount).ok_or_else(|| anyhow::anyhow!("Invalid amount"))?;
    let canonical_amount = crate::money::stroops_to_string(canonical_amount);
    let mut canonical_pairs = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let stroops = crate::money::parse_stroops(&pair.amount)
            .ok_or_else(|| anyhow::anyhow!("Invalid amount"))?;
        canonical_pairs.push(AcceptedPair {
            asset: pair.asset.clone(),
            asset_issuer: pair.asset_issuer.clone(),
            amount: crate::money::stroops_to_string(stroops),
        });
    }

    /* Compute the expiry as `now + ttl_secs` in SQLite so it shares the exact
    clock and RFC 3339 format as created_at. */
    let ttl_modifier = format!("{:+} seconds", new.ttl_secs);
    /* The fiat quote columns are written in the same INSERT as the row itself,
    inside the transaction below, so an intent either carries its full pricing
    context or none of it. */
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "INSERT INTO payments (id, merchant_id, destination_address, memo, amount, asset, asset_issuer,
                               webhook_url, webhook_events, expires_at,
                               price_currency, price_amount, quote_rate, quoted_at, memo_type)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ','now',?), ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'), ?)
         RETURNING id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                   webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                   price_currency, price_amount, quote_rate, quoted_at, memo_type",
    )
    .bind(new.id)
    .bind(new.merchant_id)
    .bind(new.destination_address)
    .bind(new.memo)
    .bind(&canonical_amount)
    .bind(new.asset)
    .bind(new.asset_issuer)
    .bind(new.webhook_url)
    .bind(new.webhook_events)
    .bind(&ttl_modifier)
    .bind(quote.map(|q| q.currency.as_str()))
    .bind(quote.map(|q| q.price_amount.as_str()))
    .bind(quote.map(|q| q.rate.as_str()))
    .bind(new.memo_type)
    .fetch_one(&mut *tx)
    .await?;

    /* Persist every accepted pair in listing order; the first pair is the
    primary one the row itself carries (issue #1204). */
    for (position, pair) in canonical_pairs.iter().enumerate() {
        sqlx::query(
            "INSERT INTO payment_alternatives (payment_id, asset, asset_issuer, amount, position)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(payment_id, asset, asset_issuer) DO UPDATE SET amount = excluded.amount",
        )
        .bind(new.id)
        .bind(&pair.asset)
        .bind(pair.asset_issuer.as_deref())
        .bind(&pair.amount)
        .bind(position as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(row_to_payment(&row))
}

/// Look up the payment id previously minted for `(merchant_id, key)`, if any.
pub async fn find_payment_id_by_idempotency_key(
    pool: &Db,
    merchant_id: &str,
    key: &str,
) -> Result<Option<String>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT payment_id FROM idempotency_keys WHERE merchant_id = ? AND idempotency_key = ?",
    )
    .bind(merchant_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(id)
}

/// Record the payment id minted for `(merchant_id, key)`. If the key already
/// exists (e.g. a concurrent request won the race), the existing mapping is left
/// untouched and the winning payment id is returned; otherwise `payment_id` is
/// stored and returned.
pub async fn save_idempotency_key(
    pool: &Db,
    merchant_id: &str,
    key: &str,
    payment_id: &str,
) -> Result<String> {
    sqlx::query(
        "INSERT INTO idempotency_keys (merchant_id, idempotency_key, payment_id)
         VALUES (?, ?, ?)
         ON CONFLICT(merchant_id, idempotency_key) DO NOTHING",
    )
    .bind(merchant_id)
    .bind(key)
    .bind(payment_id)
    .execute(pool)
    .await?;

    // Re-read so a concurrent insert that won the race returns the canonical id.
    let stored = find_payment_id_by_idempotency_key(pool, merchant_id, key)
        .await?
        .unwrap_or_else(|| payment_id.to_string());
    Ok(stored)
}

pub async fn get_payment(pool: &Db, id: &str) -> Result<Option<Payment>> {
    let row = sqlx::query(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;

    Ok(row.as_ref().map(row_to_payment))
}

/// SQL predicate matching the `webhook_status` the list response reports for a
/// payment: `none` when there is no webhook or no delivery yet, `delivered` when
/// the latest delivery succeeded, `failing` otherwise. Bound as `?` twice (the
/// null-check and the comparison), so callers pass the filter value twice.
const WEBHOOK_STATUS_FILTER: &str = "(? IS NULL OR (
           CASE WHEN payments.webhook_url IS NULL THEN 'none'
                ELSE COALESCE((
                    SELECT CASE WHEN wd.status = 'delivered' THEN 'delivered' ELSE 'failing' END
                      FROM webhook_deliveries wd
                     WHERE wd.payment_id = payments.id
                     ORDER BY wd.created_at DESC, wd.id DESC LIMIT 1
                ), 'none')
           END) = ?)";

pub async fn list_payments(
    pool: &Db,
    merchant_id: &str,
    status: Option<&str>,
    created_after: Option<&str>,
    created_before: Option<&str>,
    webhook_status: Option<&str>,
    limit: i64,
    offset: i64,
    ascending: bool,
) -> Result<(Vec<Payment>, i64)> {
    let rows = sqlx::query(&format!(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE merchant_id = ?
           AND (? IS NULL OR status = ?)
           AND (? IS NULL OR created_at >= ?)
           AND (? IS NULL OR created_at <= ?)
           AND {WEBHOOK_STATUS_FILTER}
         ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
    ))
    .bind(merchant_id)
    .bind(status)
    .bind(status)
    .bind(created_after)
    .bind(created_after)
    .bind(created_before)
    .bind(created_before)
    .bind(webhook_status)
    .bind(webhook_status)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM payments
         WHERE merchant_id = ?
           AND (? IS NULL OR status = ?)
           AND (? IS NULL OR created_at >= ?)
           AND (? IS NULL OR created_at <= ?)
           AND {WEBHOOK_STATUS_FILTER}"
    ))
    .bind(merchant_id)
    .bind(status)
    .bind(status)
    .bind(created_after)
    .bind(created_after)
    .bind(created_before)
    .bind(created_before)
    .bind(webhook_status)
    .bind(webhook_status)
    .fetch_one(pool)
    .await?;

    Ok((rows.iter().map(row_to_payment).collect(), total))
}

pub async fn list_payments_keyset(
    pool: &Db,
    merchant_id: &str,
    status: Option<&str>,
    created_after: Option<&str>,
    created_before: Option<&str>,
    webhook_status: Option<&str>,
    limit: i64,
    cursor: Option<(&str, &str)>,
    ascending: bool,
) -> Result<Vec<Payment>> {
    let (cursor_ts, cursor_id) = cursor.unwrap_or(("9999-12-31T23:59:59Z", ""));
    let rows = sqlx::query(&format!(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE merchant_id = ?
           AND (? IS NULL OR status = ?)
           AND (? IS NULL OR created_at >= ?)
           AND (? IS NULL OR created_at <= ?)
           AND {WEBHOOK_STATUS_FILTER}
           AND (? = '' OR created_at < ? OR (created_at = ? AND id < ?))
         ORDER BY created_at DESC, id DESC LIMIT ?"
    ))
    .bind(merchant_id)
    .bind(status)
    .bind(status)
    .bind(created_after)
    .bind(created_after)
    .bind(created_before)
    .bind(created_before)
    .bind(webhook_status)
    .bind(webhook_status)
    .bind(cursor_id)
    .bind(cursor_ts)
    .bind(cursor_ts)
    .bind(cursor_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    Ok(rows.iter().map(row_to_payment).collect())
}

pub async fn payments_summary(pool: &Db, merchant_id: &str) -> Result<Vec<(String, i64)>> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT status, COUNT(*) FROM payments WHERE merchant_id = ? GROUP BY status ORDER BY status",
    )
    .bind(merchant_id)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// All payments still awaiting confirmation or top-up, oldest first. Rows whose
/// TTL has elapsed are excluded even if the sweeper hasn't transitioned them
/// yet, so an overdue intent is never polled.
pub async fn list_pending(pool: &Db) -> Result<Vec<Payment>> {
    let rows = sqlx::query(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE status IN ('pending', 'underpaid')
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now')
         ORDER BY created_at ASC",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.iter().map(row_to_payment).collect())
}

/// Return the oldest non-expired open intent without loading full payment rows.
pub async fn earliest_open_created_at(pool: &Db) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT MIN(created_at) FROM payments
         WHERE status IN ('pending', 'underpaid')
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now')",
    )
    .fetch_one(pool)
    .await
    .map_err(Into::into)
}

/// Count open (non-expired `pending`/`underpaid`) intents whose
/// `destination_address` is not `gateway`. After the gateway account is rotated,
/// these still tell payers to pay the old address, which nothing watches (#1183).
pub async fn count_open_intents_not_at(pool: &Db, gateway: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments
         WHERE status IN ('pending', 'underpaid')
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now')
           AND destination_address != ?",
    )
    .bind(gateway)
    .fetch_one(pool)
    .await
    .map_err(Into::into)
}

/// Transition up to `batch_size` watchable payments whose TTL has elapsed to
/// `expired`, returning the rows that were swept so the caller can fire
/// `payment.expired` webhooks. The batch bound keeps each sweep's result set
/// small on a large backlog (issue #885). Each row is updated with a guard on a
/// watchable status so a payment that settles concurrently is left untouched
/// and not double-reported.
pub async fn expire_overdue(pool: &Db, batch_size: i64) -> Result<Vec<Payment>> {
    let overdue = sqlx::query(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE status IN ('pending', 'underpaid')
           AND expires_at <= strftime('%Y-%m-%dT%H:%M:%SZ','now')
         ORDER BY created_at ASC
         LIMIT ?",
    )
    .bind(batch_size)
    .fetch_all(pool)
    .await?;

    let mut expired = Vec::new();
    for row in &overdue {
        let mut payment = row_to_payment(row);
        let result = sqlx::query(
            "UPDATE payments
                SET status = 'expired',
                    updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
              WHERE id = ? AND status IN ('pending', 'underpaid')",
        )
        .bind(&payment.id)
        .execute(pool)
        .await?;

        /* Only report rows we actually transitioned; a concurrent settlement
        may have flipped the status out from under us. */
        if result.rows_affected() == 1 {
            payment.status = "expired".to_string();
            expired.push(payment);
        }
    }

    Ok(expired)
}

pub async fn find_pending_by_memo(pool: &Db, memo: &str, memo_type: &str) -> Result<Option<Payment>> {
    let row = sqlx::query(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE memo = ?
           AND memo_type = ?
           AND status IN ('pending', 'underpaid')
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now')",
    )
    .bind(memo)
    .bind(memo_type)
    .fetch_optional(pool)
    .await?;

    Ok(row.as_ref().map(row_to_payment))
}

/// Like [`find_pending_by_memo`] but matches any status — used to detect
/// payments arriving after an intent has already been settled or expired.
/// Such payments must still be recorded and reported to the merchant (issue
/// #232), even though the intent's terminal status must not change.
pub async fn find_by_memo_any_status(pool: &Db, memo: &str, memo_type: &str) -> Result<Option<Payment>> {
    let row = sqlx::query(
        "SELECT id, merchant_id, destination_address, memo, amount, asset, asset_issuer, status,
                webhook_url, webhook_events, tx_hash, paid_amount, created_at, updated_at, expires_at,
                price_currency, price_amount, quote_rate, quoted_at, memo_type
         FROM payments
         WHERE memo = ?
           AND memo_type = ?
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(memo)
    .bind(memo_type)
    .fetch_optional(pool)
    .await?;

    Ok(row.as_ref().map(row_to_payment))
}

    Ok(row.as_ref().map(row_to_payment))
}

impl Payment {
    /// The `(asset, amount)` pair this intent's own columns currently price in.
    pub fn current_pair(&self) -> AcceptedPair {
        AcceptedPair {
            asset: self.asset.clone(),
            asset_issuer: self.asset_issuer.clone(),
            amount: self.amount.clone(),
        }
    }

    /// A copy of this intent priced in `pair` instead of its own asset, used to
    /// verify or describe a payment made in that asset.
    pub fn with_pair(&self, pair: &AcceptedPair) -> Payment {
        let mut priced = self.clone();
        priced.asset = pair.asset.clone();
        priced.asset_issuer = pair.asset_issuer.clone();
        priced.amount = pair.amount.clone();
        priced
    }
}

/// Every `(asset, amount)` pair `payment` accepts, in the order the merchant
/// listed them. An intent created with one asset stores no extra rows, so its
/// own pair is returned.
pub async fn accepted_pairs(pool: &Db, payment: &Payment) -> Result<Vec<AcceptedPair>> {
    let rows = sqlx::query(
        "SELECT asset, asset_issuer, amount FROM payment_alternatives
         WHERE payment_id = ? ORDER BY position",
    )
    .bind(&payment.id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(vec![payment.current_pair()]);
    }
    Ok(rows
        .iter()
        .map(|row| AcceptedPair {
            asset: row.get("asset"),
            asset_issuer: row.get("asset_issuer"),
            amount: row.get("amount"),
        })
        .collect())
}

/// Price a multi-asset intent in `pair`, the first accepted pair a payment
/// matched (issue #1204). The lock is taken only while the intent is `pending`
/// with nothing yet received, so a payment in a different asset that races it
/// cannot re-price the intent. Returns `true` when this call took the lock.
pub async fn lock_intent_pair(pool: &Db, id: &str, pair: &AcceptedPair) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE payments
            SET asset = ?, asset_issuer = ?, amount = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
          WHERE id = ?
            AND status = 'pending'
            AND paid_amount IS NULL",
    )
    .bind(&pair.asset)
    .bind(pair.asset_issuer.as_deref())
    .bind(&pair.amount)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Transition a payment to a new status, returning `true` when the row was
/// actually updated.
///
/// The `WHERE … AND status IN ('pending', 'underpaid')` guard is the key to
/// single-settlement under concurrent reconciliation (issue #155): SQLite's
/// serialized write path ensures that exactly one of two racing UPDATE
/// statements will match a row still in a watchable state. The loser sees
/// `rows_affected() == 0` and knows it must skip the webhook.
pub async fn update_payment_status(
    pool: &Db,
    id: &str,
    status: &str,
    tx_hash: &str,
    paid_amount: &str,
) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE payments
            SET status = ?, tx_hash = ?, paid_amount = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
          WHERE id = ?
            AND status IN ('pending', 'underpaid')",
    )
    .bind(status)
    .bind(tx_hash)
    .bind(paid_amount)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Record that transaction `tx_hash` operation `operation_index`, worth
/// `amount_stroops`, has been credited to intent `payment_id`. Returns `true`
/// when this is the first time the operation was recorded for the intent, and
/// `false` when it was already present (a re-seen record on a later poll
/// cycle, over the stream, or from a concurrent reconciler).
///
/// The `(payment_id, tx_hash, operation_index)` primary key plus
/// `ON CONFLICT DO NOTHING` makes this the atomic dedup point: SQLite
/// serialises writers, so exactly one of two racing inserts for the same
/// operation observes `rows_affected() == 1`.
///
/// Multiple operations within the same transaction each carry a distinct
/// `operation_index` (0, 1, 2, …), so they are each tracked independently —
/// a transaction with two payment operations for the same intent now credits
/// both instead of silently discarding the second (issues #614, #615).
pub async fn record_processed_tx(
    pool: &Db,
    payment_id: &str,
    tx_hash: &str,
    operation_index: i64,
    amount_stroops: i64,
) -> Result<bool> {
    /* An empty hash is not a hash: it would make every unhashed record share
    one primary key, so the first would be credited and every later one
    silently dropped as "already processed" (issue #224). Callers must skip
    such records; reaching here with one is a bug, so it is an error rather
    than a quiet `false` (which reads as "already recorded"). */
    if tx_hash.is_empty() {
        anyhow::bail!("refusing to record a processed transaction with an empty tx_hash");
    }

    let result = sqlx::query(
        "INSERT INTO processed_transactions (payment_id, tx_hash, operation_index, amount_stroops)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(payment_id, tx_hash, operation_index) DO NOTHING",
    )
    .bind(payment_id)
    .bind(tx_hash)
    .bind(operation_index)
    .bind(amount_stroops)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Sum of every transaction recorded against `payment_id`, in stroops. This is
/// the authoritative received-amount ledger for an intent — independent of how
/// many transactions arrived, or the order they were seen in.
pub async fn sum_processed_stroops(pool: &Db, payment_id: &str) -> Result<i64> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_stroops), 0) FROM processed_transactions WHERE payment_id = ?",
    )
    .bind(payment_id)
    .fetch_one(pool)
    .await?;
    Ok(total)
}

/// One on-chain operation credited to a payment, as recorded in
/// `processed_transactions`.
#[derive(Debug, Clone)]
pub struct ProcessedTransaction {
    pub tx_hash: String,
    pub operation_index: i64,
    pub amount_stroops: i64,
    pub recorded_at: String,
}

/// Every transaction operation credited to `payment_id`, oldest first. The
/// caller is responsible for checking that the payment belongs to the merchant.
pub async fn list_processed_transactions(
    pool: &Db,
    payment_id: &str,
) -> Result<Vec<ProcessedTransaction>> {
    let rows = sqlx::query(
        "SELECT tx_hash, operation_index, amount_stroops, created_at
         FROM processed_transactions WHERE payment_id = ?
         ORDER BY created_at ASC, tx_hash ASC, operation_index ASC",
    )
    .bind(payment_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|row| ProcessedTransaction {
            tx_hash: row.get("tx_hash"),
            operation_index: row.get("operation_index"),
            amount_stroops: row.get("amount_stroops"),
            recorded_at: row.get("created_at"),
        })
        .collect())
}

/// Read a value from the durable key/value state table, if present.
pub async fn get_state(pool: &Db, key: &str) -> Result<Option<String>> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM kv_state WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(value)
}

/// Key recording that the one-off `asset_issuer` backfill has already run, so
/// it is never applied twice.
const ASSET_ISSUER_BACKFILL_KEY: &str = "schema_backfill_asset_issuer_v1";

/// Backfill `payments.asset_issuer` for rows created before the column existed,
/// using the currently-configured accepted-asset allow-list.
///
/// This runs exactly once per database (guarded by a marker in `kv_state`),
/// because it is a *best-effort* reconstruction: the issuer a historical intent
/// was actually priced in was never recorded, so all we can do is assume it was
/// the one configured for that asset code today. Running it repeatedly would
/// let a later `ACCEPTED_ASSETS` edit rewrite history a second time, which is
/// exactly the problem the column exists to prevent (issue #223).
///
/// Native assets are left NULL — they have no issuer. Rows whose asset code is
/// no longer in the allow-list are also left NULL, since there is nothing left
/// to reconstruct from.
pub async fn backfill_asset_issuers(
    pool: &Db,
    accepted_assets: &[crate::config::AcceptedAsset],
) -> Result<()> {
    if get_state(pool, ASSET_ISSUER_BACKFILL_KEY).await?.is_some() {
        return Ok(());
    }

    let mut filled = 0u64;
    for asset in accepted_assets {
        let Some(issuer) = asset.issuer.as_deref() else {
            continue;
        };
        let result = sqlx::query(
            "UPDATE payments SET asset_issuer = ? WHERE asset = ? AND asset_issuer IS NULL",
        )
        .bind(issuer)
        .bind(&asset.code)
        .execute(pool)
        .await?;
        filled += result.rows_affected();
    }

    set_state(pool, ASSET_ISSUER_BACKFILL_KEY, "done").await?;
    if filled > 0 {
        tracing::info!(
            rows = filled,
            "backfilled payments.asset_issuer from the configured accepted assets; \
             rows created before this migration are best-effort"
        );
    }
    Ok(())
}

/// Insert or update a value in the durable key/value state table.
pub async fn set_state(pool: &Db, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO kv_state (key, value, updated_at)
         VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'))
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn memo_exists(pool: &Db, memo: &str) -> Result<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payments WHERE memo = ?")
        .bind(memo)
        .fetch_one(pool)
        .await?;
    Ok(count > 0)
}

/// Record an outbound webhook delivery. `event_type` is the event name the
/// payload carries (e.g. `payment.underpaid`); it is persisted so a later
/// redelivery can reproduce the original `X-StellarGate-Event` header.
pub async fn save_webhook_delivery(
    pool: &Db,
    id: &str,
    payment_id: &str,
    url: &str,
    payload: &str,
    event_type: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO webhook_deliveries (id, payment_id, url, payload, event_type) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(payment_id)
    .bind(url)
    .bind(payload)
    .bind(event_type)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_webhook_delivery(
    pool: &Db,
    id: &str,
    status: &str,
    attempts: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE webhook_deliveries SET status = ?, attempts = ?, claimed_at = NULL, last_attempt = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id = ?",
    )
    .bind(status)
    .bind(attempts)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the outcome of a forced manual redelivery (issue #992).
///
/// Unlike `update_webhook_delivery`, this never downgrades a row whose status
/// is already `"delivered"`:
/// - On success, writes `status = "delivered"` unconditionally (fine — it was
///   already delivered).
/// - On failure, only increments `manual_attempts` and updates `last_attempt`;
///   it leaves `status` and `attempts` exactly as they were, so a previously
///   delivered row stays `"delivered"` and is never re-eligible for the redrive
///   worker.
///
/// Returns `true` when the row was updated (always, unless the id doesn't
/// exist).
pub async fn record_forced_redeliver_outcome(
    pool: &Db,
    id: &str,
    succeeded: bool,
) -> Result<()> {
    if succeeded {
        // A successful forced redelivery is unambiguously good — write
        // delivered unconditionally.
        sqlx::query(
            "UPDATE webhook_deliveries
                SET status = 'delivered',
                    manual_attempts = manual_attempts + 1,
                    claimed_at = NULL,
                    last_attempt = strftime('%Y-%m-%dT%H:%M:%SZ','now')
              WHERE id = ?",
        )
        .bind(id)
        .execute(pool)
        .await?;
    } else {
        // Failed forced redelivery: bump manual_attempts only, never touch
        // status/attempts, so a delivered row cannot become eligible for the
        // redrive worker. The forced-redelivery lease on `claimed_at` is
        // released either way (issue #1259), so a later forced retry is not
        // locked out by this one.
        sqlx::query(
            "UPDATE webhook_deliveries
                SET manual_attempts = manual_attempts + 1,
                    claimed_at = NULL,
                    last_attempt = strftime('%Y-%m-%dT%H:%M:%SZ','now')
              WHERE id = ?",
        )
        .bind(id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Mark a failed webhook delivery as acknowledged so retention may compact it.
pub async fn acknowledge_webhook_delivery(pool: &Db, payment_id: &str, delivery_id: &str) -> Result<bool> {
    let result = sqlx::query("UPDATE webhook_deliveries SET acknowledged_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id = ? AND payment_id = ? AND status = 'failed' AND acknowledged_at IS NULL")
        .bind(delivery_id).bind(payment_id).execute(pool).await?;
    Ok(result.rows_affected() > 0)
}

/// Atomically claim a delivery row for sending (issue #993).
///
/// Transitions `status` from `pending` or `failed` to `sending`, but only if
/// the row is currently in one of those two states. Returns `true` when the
/// claim succeeded (this goroutine owns the row), `false` when another caller
/// won the race (or the row is already delivered/sending).
///
/// A claimed row must be released by calling `update_webhook_delivery` with
/// the final outcome. Stale `sending` rows — left behind by a crash — are
/// reset to `failed` by `list_redrivable_deliveries` once `claimed_at` is
/// older than the redrive grace window, so the redrive worker picks them up.
pub async fn claim_webhook_delivery(pool: &Db, id: &str) -> Result<bool> {
    let affected = sqlx::query(
        "UPDATE webhook_deliveries
            SET status = 'sending',
                claimed_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
          WHERE id = ?
            AND status IN ('pending', 'failed')",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// Row counts per `webhook_deliveries` status, for the
/// `stellargate_webhook_deliveries{status=…}` gauge (issue #1258). A single
/// GROUP BY over the status column — indexed by
/// `idx_webhook_deliveries_status_activity` — so refreshing the gauge stays
/// cheap even with a large delivery table. Statuses with zero rows are absent
/// from the result; the caller renders them as zero.
pub async fn webhook_delivery_status_counts(pool: &Db) -> Result<Vec<(String, i64)>> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT status, COUNT(*) FROM webhook_deliveries GROUP BY status",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Age, in seconds, of the oldest `webhook_deliveries` row currently claimed
/// for sending (issue #1258). `None` when nothing is in `sending`, including
/// the legitimate in-flight window: a claim a few seconds old is an ordinary
/// send in progress, while a steadily growing value means rows are stuck —
/// a crash mid-send, or a target blocked after the claim was taken.
pub async fn oldest_sending_claim_age_secs(pool: &Db) -> Result<Option<i64>> {
    let age: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(strftime('%s','now') - strftime('%s', MIN(claimed_at)) AS INTEGER)
         FROM webhook_deliveries
         WHERE status = 'sending' AND claimed_at IS NOT NULL",
    )
    .fetch_optional(pool)
    .await?;
    Ok(age)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WebhookDelivery {
    pub id: String,
    pub payment_id: String,
    pub url: String,
    pub payload: String,
    /// The event this payload represents. `None` only for rows written before
    /// the column existed — use [`WebhookDelivery::event`] to read it.
    pub event_type: Option<String>,
    pub status: String,
    pub attempts: i64,
    /// Merchant-initiated redeliveries. Ignored by the redrive worker's budget
    /// (issue #235); exposed on listing so operators can tell the two apart.
    pub manual_attempts: i64,
    pub last_attempt: Option<String>,
    /// When somebody acted on this delivery — requeued it, or explicitly
    /// acknowledged it. `None` means nobody has looked at it yet, which is
    /// what keeps a terminal failure exempt from retention (issue #319).
    pub acknowledged_at: Option<String>,
    /// When this row was claimed for sending (issue #993). Set to `now` by
    /// `claim_webhook_delivery`; cleared (set to NULL) on final outcome write.
    /// Used to detect stale `sending` rows left by a crash.
    pub claimed_at: Option<String>,
    pub created_at: String,
}

/// Event name used when a legacy row has no `event_type` and its stored payload
/// cannot be parsed. This sentinel is intentionally non-actionable: a receiver
/// that routes on `payment.completed` (the old fallback) could fulfil an order
/// because a payload failed to parse — which is precisely the risk #237 closes.
/// Receivers must treat `payment.unknown` as an opaque signal to look the
/// payment up via `GET /v1/payments/:id` rather than acting on the event name
/// directly.
const FALLBACK_EVENT: &str = "payment.unknown";

impl WebhookDelivery {
    /// The event name to report for this delivery, falling back to the `event`
    /// field of the stored payload for rows written before `event_type`
    /// existed (and for which the migration backfill could not extract the
    /// field — e.g. corrupted or externally written rows). If neither source
    /// yields a value, returns [`FALLBACK_EVENT`] (`"payment.unknown"`), which
    /// is intentionally non-actionable: a caller receiving that value must
    /// fetch the full record via `GET /v1/payments/:id` rather than acting on
    /// the event name directly (issue #237).
    pub fn event(&self) -> String {
        if let Some(event) = &self.event_type {
            return event.clone();
        }
        // Reach here only for rows whose payload could not be used by the
        // migration backfill (or rows written after the column existed but
        // somehow NULL — not possible through normal code paths). The backfill
        // already tried json_extract; we try a full parse here as a last resort
        // before falling back to the sentinel.
        serde_json::from_str::<serde_json::Value>(&self.payload)
            .ok()
            .and_then(|v| v.get("event")?.as_str().map(str::to_string))
            .unwrap_or_else(|| FALLBACK_EVENT.to_string())
    }
}

fn row_to_webhook_delivery(row: &sqlx::sqlite::SqliteRow) -> WebhookDelivery {
    WebhookDelivery {
        id: row.get("id"),
        payment_id: row.get("payment_id"),
        url: row.get("url"),
        payload: row.get("payload"),
        event_type: row.get("event_type"),
        status: row.get("status"),
        attempts: row.get("attempts"),
        manual_attempts: row.get("manual_attempts"),
        last_attempt: row.get("last_attempt"),
        acknowledged_at: row.get("acknowledged_at"),
        claimed_at: row.get("claimed_at"),
        created_at: normalize_ts(&row.get::<String, _>("created_at")),
    }
}

/// Deliveries eligible for the background redrive worker: not yet delivered,
/// under the attempt cap, and idle long enough that no in-flight `dispatch()`
/// call for the same row can still be running.
///
/// A delivery row's status only changes at the *end* of a `dispatch()` call
/// (success, final failure, or an SSRF rejection); while an attempt is still
/// in progress the row stays `pending` with no signal that work is under way.
/// `grace_secs` is the idle window past `last_attempt` (or `created_at` for a
/// row never attempted) that a row must clear before being considered stuck
/// rather than merely in flight — callers must size it comfortably above the
/// worst-case inline delivery time so this worker never races a live
/// `dispatch()` for the same row. It is also the hard floor under the
/// exponential backoff below, so a row is never touched sooner than this
/// regardless of `attempts`.
///
/// A row that has failed at least once (`attempts > 0`) additionally has to
/// clear an exponential backoff — `backoff_initial_secs * 2^(attempts-1)`,
/// capped at `backoff_max_secs` — before it is considered eligible again.
/// A row with `attempts == 0` (left behind by a crash between insert and its
/// first send, not a delivery failure) is exempt from this backoff and is
/// gated by `grace_secs` alone.
pub async fn list_redrivable_deliveries(
    pool: &Db,
    max_attempts: i64,
    grace_secs: i64,
    backoff_initial_secs: i64,
    backoff_max_secs: i64,
) -> Result<Vec<WebhookDelivery>> {
    sqlx::query(
        "UPDATE webhook_deliveries SET status = 'failed', claimed_at = NULL
         WHERE status = 'sending' AND claimed_at IS NOT NULL
           AND datetime(claimed_at, '+' || ? || ' seconds') <= datetime('now')",
    )
    .bind(grace_secs)
    .execute(pool)
    .await?;
    let rows = sqlx::query(
        "SELECT id, payment_id, url, payload, event_type, status, attempts, manual_attempts, last_attempt, acknowledged_at, claimed_at, created_at
         FROM webhook_deliveries
         WHERE status IN ('pending', 'failed')
           AND attempts < ?
           AND datetime(COALESCE(last_attempt, created_at), '+' || (
                 CASE WHEN attempts = 0 THEN ?
                      ELSE MAX(?, MIN(? * (1 << MIN(attempts - 1, 32)), ?))
                 END
               ) || ' seconds') <= datetime('now')
         ORDER BY created_at ASC",
    )
    .bind(max_attempts)
    .bind(grace_secs)
    .bind(grace_secs)
    .bind(backoff_initial_secs)
    .bind(backoff_max_secs)
    .fetch_all(pool)
    .await?;

    Ok(rows.iter().map(row_to_webhook_delivery).collect())
}

/// Get all webhook deliveries for a payment, ordered by created_at descending.
pub async fn list_webhook_deliveries(pool: &Db, payment_id: &str) -> Result<Vec<WebhookDelivery>> {
    let rows = sqlx::query(
        "SELECT id, payment_id, url, payload, event_type, status, attempts, manual_attempts, last_attempt, acknowledged_at, claimed_at, created_at
         FROM webhook_deliveries WHERE payment_id = ? ORDER BY created_at DESC",
    )
    .bind(payment_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.iter().map(row_to_webhook_delivery).collect())
}

/// Return the latest delivery status for each payment in `payment_ids`,
/// fetching only `payment_id` and `status` (not the full payload blobs).
/// Payments with no delivery rows are absent from the result.
pub async fn latest_webhook_status_for_payments(
    pool: &Db,
    payment_ids: &[&str],
) -> Result<std::collections::HashMap<String, String>> {
    if payment_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    // Build a single query with an IN-list.  SQLite has a default
    // SQLITE_LIMIT_VARIABLE_NUMBER of 999; a page is capped at 100 rows so
    // this is always safe.
    let placeholders = payment_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT payment_id, status
           FROM webhook_deliveries AS wd
          WHERE payment_id IN ({placeholders})
            AND id = (
                  SELECT id FROM webhook_deliveries
                   WHERE payment_id = wd.payment_id
                   ORDER BY created_at DESC, id DESC LIMIT 1
                )"
    );
    let mut q = sqlx::query(&sql);
    for id in payment_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(pool).await?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in &rows {
        use sqlx::Row;
        let pid: String = row.get("payment_id");
        let status: String = row.get("status");
        map.insert(pid, status);
    }
    Ok(map)
}

/// Get a specific webhook delivery by id.
pub async fn get_webhook_delivery(pool: &Db, id: &str) -> Result<Option<WebhookDelivery>> {
    let row = sqlx::query(
        "SELECT id, payment_id, url, payload, event_type, status, attempts, manual_attempts, last_attempt, acknowledged_at, claimed_at, created_at
         FROM webhook_deliveries WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;

    Ok(row.as_ref().map(row_to_webhook_delivery))
}

/// Probe database connectivity. Returns `Ok(())` if the pool can execute a
/// trivial query, or `Err` if the database is unreachable.
pub async fn ping(pool: &Db) -> Result<()> {
    sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(pool)
        .await?;
    Ok(())
}

/// Resolve the on-disk path from a `sqlite:` `DATABASE_URL`, for file-size
/// metrics. Returns `None` for `sqlite::memory:` or anything else with no
/// backing file to `stat()`.
fn sqlite_path(database_url: &str) -> Option<&str> {
    let rest = database_url.strip_prefix("sqlite:")?;
    let rest = rest.split('?').next().unwrap_or(rest);
    let rest = rest.trim_start_matches("//");
    if rest.is_empty() || rest == ":memory:" {
        return None;
    }
    Some(rest)
}

/// Sizes, in bytes, of the main database file and its `-wal`/`-shm`
/// companions, for the `stellargate_db_file_size_bytes` gauge (issue: missing
/// DB metrics). Each is `None` when the file doesn't exist yet (a `-wal`
/// before the first write, or any of them for an in-memory database) rather
/// than an error — a fresh deployment legitimately has no WAL file.
///
/// Returns `(main, wal, shm)`.
pub fn file_sizes(database_url: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let Some(path) = sqlite_path(database_url) else {
        return (None, None, None);
    };
    let stat = |p: String| std::fs::metadata(p).ok().map(|m| m.len());
    (
        stat(path.to_string()),
        stat(format!("{path}-wal")),
        stat(format!("{path}-shm")),
    )
}

/* ---------------------------------------------------------------------------
Merchant API-key management
--------------------------------------------------------------------------- */

/// Hash a raw API key with SHA-256, returning the hex digest.
/// This is the only representation stored in the database.
fn hash_api_key(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// Create a merchant and its first API key, atomically — a merchant that
/// exists with no way to authenticate would be unusable and un-fixable through
/// the API.
///
/// The raw key must be shown to the caller once; it is not recoverable.
///
/// `merchants.api_key_hash` exists only for backward compatibility with
/// databases created before `api_keys` became the source of truth.  New
/// merchants leave it NULL; authentication goes exclusively through `api_keys`.
pub async fn create_merchant(pool: &Db, id: &str, raw_key: &str, prefix: &str) -> Result<String> {
    let mut tx = pool.begin().await?;

    sqlx::query("INSERT INTO merchants (id) VALUES (?)")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    let key_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO api_keys (id, merchant_id, key_hash, prefix, label)
         VALUES (?, ?, ?, ?, 'initial')",
    )
    .bind(&key_id)
    .bind(id)
    .bind(hash_api_key(raw_key))
    .bind(prefix)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(key_id)
}

/* ---------------------------------------------------------------------------
Retention
--------------------------------------------------------------------------- */

/// Rows removed per statement. Deleting in batches keeps each write lock short:
/// SQLite has a single writer, so one unbounded `DELETE` over a large table
/// would stall every payment write until it finished.
pub const PRUNE_BATCH: i64 = 500;

/// Delete one batch of idempotency keys older than `retention_days`.
///
/// A key only has to outlive the window in which a client might retry the
/// create it guarded. Past that it is dead weight, and the table has no other
/// bound (issue #110).
///
/// Returns how many rows went; the caller loops until a batch comes back
/// short.
pub async fn prune_idempotency_keys(pool: &Db, retention_days: i64) -> Result<u64> {
    let cutoff = format!("-{retention_days} days");
    let n = sqlx::query(
        "DELETE FROM idempotency_keys
          WHERE rowid IN (
              SELECT rowid FROM idempotency_keys
               WHERE created_at < strftime('%Y-%m-%dT%H:%M:%SZ','now',?)
               LIMIT ?
          )",
    )
    .bind(&cutoff)
    .bind(PRUNE_BATCH)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n)
}

/// Prune one batch of webhook deliveries that have finished and aged out.
///
/// A row is aged out once it has been idle for `retention_days`: the age is
/// measured from the **last activity** (`COALESCE(last_attempt, created_at)`),
/// not `created_at`. A delivery the redrive worker retried for days and that
/// finally reached a terminal state today must not be deleted on the next
/// retention tick merely because it was *created* more than `retention_days`
/// ago — the window is meant to keep a terminal record available for
/// investigation for N days after it became terminal (issue #999).
///
/// What happens to an aged terminal row depends on the outcome:
///
/// - `delivered` rows are deleted.
/// - `failed` rows that have been **acknowledged** (`acknowledged_at IS NOT
///   NULL`) are deleted — somebody saw the failure and acted, so it returns to
///   ordinary retention.
/// - `failed` rows that **nobody has acknowledged** are exempt from deletion:
///   they are the evidence for "we never received your webhook", and that
///   question usually arrives long after the fact. They are **compacted**
///   instead — `payload` is cleared — so the record stays queryable
///   indefinitely at a few hundred bytes (issue #998).
///
/// A `pending` row is never eligible on either path: the redrive worker still
/// owns it, and pruning it would silently drop a delivery the merchant is owed.
/// The worker marks rows `failed` once attempts are exhausted, so nothing stays
/// exempt forever (issue #111).
///
/// Returns how many rows were touched (deleted or compacted). The caller loops
/// until a batch comes back short; compaction is idempotent (`payload <> ''`),
/// so a compacted row drops out of the working set and stops counting as work.
pub async fn prune_webhook_deliveries(pool: &Db, retention_days: i64) -> Result<u64> {
    let cutoff = format!("-{retention_days} days");

    // Delete rows that have aged out AND are safe to forget: delivered rows,
    // and failed rows somebody has acknowledged.
    let deleted = sqlx::query(
        "DELETE FROM webhook_deliveries
          WHERE rowid IN (
              SELECT rowid FROM webhook_deliveries
               WHERE COALESCE(last_attempt, created_at) < strftime('%Y-%m-%dT%H:%M:%SZ','now',?)
                 AND (
                     status = 'delivered'
                     OR (status = 'failed' AND acknowledged_at IS NOT NULL)
                 )
               LIMIT ?
          )",
    )
    .bind(&cutoff)
    .bind(PRUNE_BATCH)
    .execute(pool)
    .await?
    .rows_affected();

    // An unacknowledged failure past the window is compacted, not deleted: the
    // row survives with its payload cleared. `payload <> ''` keeps this
    // idempotent — a row already compacted is not touched again, so it does
    // not re-enter the retention worker's working set on every cycle.
    let compacted = sqlx::query(
        "UPDATE webhook_deliveries SET payload = ''
          WHERE rowid IN (
              SELECT rowid FROM webhook_deliveries
               WHERE COALESCE(last_attempt, created_at) < strftime('%Y-%m-%dT%H:%M:%SZ','now',?)
                 AND status = 'failed'
                 AND acknowledged_at IS NULL
                 AND payload <> ''
               LIMIT ?
          )",
    )
    .bind(&cutoff)
    .bind(PRUNE_BATCH)
    .execute(pool)
    .await?
    .rows_affected();

    Ok(deleted + compacted)
}

/// A key as exposed to an operator. Never carries the secret — only a
/// prefix, so two keys can be told apart in a list.
#[derive(Debug, Clone)]
pub struct ApiKeyInfo {
    pub id: String,
    pub prefix: String,
    pub label: Option<String>,
    pub scope: KeyScope,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
    pub expires_at: Option<String>,
    /// True once `expires_at` has passed. Computed by the database against the
    /// same clock `find_merchant_by_key` uses, so the two always agree.
    pub expired: bool,
}

/// Characters of the raw key kept in `prefix` for display.
const KEY_PREFIX_LEN: usize = 12;

/// Mint a new API key: 256 bits from the OS CSPRNG, hex-encoded behind an
/// `sg_` marker.
///
/// Deliberately not a UUID. A v4 UUID carries only 122 random bits and spends
/// 6 of them encoding its version and variant, which is fine for an identifier
/// and wrong for a bearer credential. The `sg_` marker makes a leaked key
/// recognisable in logs and lets secret scanners match on it.
///
/// Returns `(raw_key, prefix)`. The raw key is shown once and never stored.
pub fn generate_api_key() -> (String, String) {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let raw = format!("sg_{}", hex::encode(bytes));
    let prefix = raw.chars().take(KEY_PREFIX_LEN).collect();
    (raw, prefix)
}

/// What an API key is allowed to do.
///
/// `Read` keys can call the GET routes only. `Write` keys can also create
/// payments, acknowledge webhook deliveries and trigger redelivery or test
/// sends. Keys default to `Write` so existing integrations keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyScope {
    Read,
    Write,
}

impl KeyScope {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyScope::Read => "read",
            KeyScope::Write => "write",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(KeyScope::Read),
            "write" => Some(KeyScope::Write),
            _ => None,
        }
    }
}

/// Store a new API key for a merchant. Only the digest is persisted.
///
/// `expires_at` is a Unix timestamp (seconds, UTC); `None` means the key never
/// expires. It is stored in the same `YYYY-MM-DDTHH:MM:SSZ` form as every other
/// timestamp so it compares correctly against `strftime('now')` in SQL.
pub async fn create_api_key(
    pool: &Db,
    merchant_id: &str,
    raw_key: &str,
    prefix: &str,
    label: Option<&str>,
    expires_at: Option<i64>,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO api_keys (id, merchant_id, key_hash, prefix, label, expires_at)
         VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ', ?, 'unixepoch'))",
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(hash_api_key(raw_key))
    .bind(prefix)
    .bind(label)
    .bind(expires_at)
    .execute(pool)
    .await?
    .rows_affected();
    Ok((inserted > 0).then_some(id))
}

/// Outcome of an idempotent key issuance.
#[derive(Debug)]
pub enum IssuedKey {
    /// A new key was minted; the caller holds its secret.
    Created(String),
    /// The idempotency key was already used; carries the earlier key's id.
    /// No new secret was minted, so the caller never sees this one.
    Replayed(String),
    /// The merchant is at its active-key cap; nothing was minted or recorded.
    LimitReached,
}

/// Issue a key under `(merchant_id, idempotency_key)`. The mapping row and the
/// key row are written in one transaction, so a replay can never observe a
/// mapping to a key that does not exist, and a lost race mints no second key.
/// If the active-key cap is reached, the transaction is rolled back, so the
/// idempotency key is not consumed and a retry can succeed once a key is revoked.
pub async fn create_api_key_idempotent(
    pool: &Db,
    merchant_id: &str,
    idempotency_key: &str,
    raw_key: &str,
    prefix: &str,
    label: Option<&str>,
    scope: KeyScope,
    max_active: u32,
) -> Result<IssuedKey> {
    let id = uuid::Uuid::new_v4().to_string();
    let mut tx = pool.begin().await?;

    let reserved = sqlx::query(
        "INSERT INTO api_key_idempotency_keys (merchant_id, idempotency_key, key_id)
         VALUES (?, ?, ?)
         ON CONFLICT(merchant_id, idempotency_key) DO NOTHING",
    )
    .bind(merchant_id)
    .bind(idempotency_key)
    .bind(&id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if reserved == 0 {
        let existing: String = sqlx::query_scalar(
            "SELECT key_id FROM api_key_idempotency_keys
             WHERE merchant_id = ? AND idempotency_key = ?",
        )
        .bind(merchant_id)
        .bind(idempotency_key)
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        return Ok(IssuedKey::Replayed(existing));
    }

    let inserted = sqlx::query(
        "INSERT INTO api_keys (id, merchant_id, key_hash, prefix, label, scope)
         SELECT ?, ?, ?, ?, ?, ?
          WHERE (SELECT COUNT(*) FROM api_keys
                  WHERE merchant_id = ? AND revoked_at IS NULL) < ?",
    )
    .bind(&id)
    .bind(merchant_id)
    .bind(hash_api_key(raw_key))
    .bind(prefix)
    .bind(label)
    .bind(scope.as_str())
    .bind(merchant_id)
    .bind(i64::from(max_active))
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if inserted == 0 {
        tx.rollback().await?;
        return Ok(IssuedKey::LimitReached);
    }

    tx.commit().await?;
    Ok(IssuedKey::Created(id))
}

/// Fetch one key's metadata for a merchant. Never returns the secret.
pub async fn get_api_key_info(pool: &Db, merchant_id: &str, key_id: &str) -> Result<Option<ApiKeyInfo>> {
    let row: Option<(String, String, Option<String>, String, String, Option<String>, Option<String>)> =
        sqlx::query_as(
            "SELECT id, prefix, label, scope, created_at, last_used_at, revoked_at
               FROM api_keys WHERE merchant_id = ? AND id = ?",
        )
        .bind(merchant_id)
        .bind(key_id)
        .fetch_optional(pool)
        .await?;

    Ok(row.map(|(id, prefix, label, scope, created_at, last_used_at, revoked_at)| ApiKeyInfo {
        id,
        prefix,
        label,
        scope: KeyScope::parse(&scope).unwrap_or(KeyScope::Write),
        created_at,
        last_used_at,
        revoked_at,
    }))
}

/// Resolve a raw API key to its merchant, rejecting revoked and expired keys.
///
/// Also refreshes `last_used_at`, but at most once a minute per key: this runs
/// on every authenticated request, and SQLite takes a write lock for each
/// update, so touching it unconditionally would put a write in the path of
/// every read. Minute granularity is plenty to spot a key that has gone quiet
/// or one that is being used when it should not be.
pub async fn authenticate_key(
    pool: &Db,
    raw_key: &str,
) -> Result<Option<(String, String, KeyScope)>> {
    let hash = hash_api_key(raw_key);

    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id, merchant_id, scope FROM api_keys
          WHERE key_hash = ?
            AND revoked_at IS NULL
            AND (expires_at IS NULL OR expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;

    let Some((key_id, merchant_id, scope)) = row else {
        return Ok(None);
    };
    // The CHECK constraint guarantees a valid value. Fail closed to `Read` if
    // that ever stops holding, so an unknown value can never grant writes.
    let scope = KeyScope::parse(&scope).unwrap_or(KeyScope::Read);

    /* The last_used_at write is a best-effort activity marker (at most once a
    minute). If it fails — SQLITE_BUSY under write contention, a momentarily
    full disk — we log and carry on rather than turning a valid authenticated
    request into a 500 (issue #1003). */
    if let Err(e) = sqlx::query(
        "UPDATE api_keys
            SET last_used_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
          WHERE id = ?
            AND (last_used_at IS NULL
                 OR last_used_at < strftime('%Y-%m-%dT%H:%M:%SZ','now','-60 seconds'))",
    )
    .bind(&key_id)
    .execute(pool)
    .await
    {
        tracing::warn!(key_id = %key_id, error = %e, "failed to update last_used_at; ignoring");
    }

    Ok(Some((merchant_id, key_id, scope)))
}

/// Every key issued to a merchant, newest first, including revoked ones so the
/// history stays visible.
pub async fn list_api_keys(pool: &Db, merchant_id: &str) -> Result<Vec<ApiKeyInfo>> {
    /// (id, prefix, label, created_at, last_used_at, revoked_at, expires_at, expired)
    /// as selected below.
    type KeyRow = (
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    );

    let rows: Vec<KeyRow> = sqlx::query_as(
        "SELECT id, prefix, label, created_at, last_used_at, revoked_at, expires_at,
                (expires_at IS NOT NULL
                 AND expires_at <= strftime('%Y-%m-%dT%H:%M:%SZ','now')) AS expired
               FROM api_keys WHERE merchant_id = ? ORDER BY created_at DESC, id DESC",
    )
    .bind(merchant_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, prefix, label, created_at, last_used_at, revoked_at, expires_at, expired)| {
                ApiKeyInfo {
                    id,
                    prefix,
                    label,
                    created_at,
                    last_used_at,
                    revoked_at,
                    expires_at,
                    expired,
                }
            },
        )
        .collect())
}

/// The outcome of an atomic revocation attempt (issue #247).
///
/// The previous implementation called `count_active_api_keys` and then
/// `revoke_api_key` in two separate statements. Two concurrent revocations of
/// a merchant's two remaining keys would each read a count of 2, each pass the
/// guard, and both succeed — locking the merchant out. SQLite's serialised
/// write path makes it safe to fold the guard into the UPDATE's `WHERE` clause
/// and inspect `rows_affected`, exactly as `update_payment_status` and
/// `expire_overdue` do.
#[derive(Debug, PartialEq, Eq)]
pub enum RevokeKeyOutcome {
    /// The key was revoked successfully, at the given `revoked_at`.
    Revoked { revoked_at: String },
    /// The key exists and is active, but it is the merchant's only remaining
    /// active key — revoking it would lock them out.
    LastActiveKey,
    /// The key exists for this merchant but was already revoked. Carries the
    /// original revocation time so retries can be reported as idempotent.
    AlreadyRevoked { revoked_at: String },
    /// No key with that id exists for this merchant (never existed or wrong
    /// merchant).
    NotFound,
}

/// Revoke a key atomically. Scoped by merchant so one merchant cannot revoke
/// another's. The last-active-key guard is embedded in the `WHERE` clause, so
/// it is enforced under SQLite's serialised write path rather than as a
/// separate check-then-act pair that concurrent requests can both pass.
///
/// Returns:
/// - [`RevokeKeyOutcome::Revoked`] if the key was revoked.
/// - [`RevokeKeyOutcome::LastActiveKey`] if the key exists but is the only
///   remaining active key. The caller should issue a replacement first.
/// - [`RevokeKeyOutcome::AlreadyRevoked`] if the key exists but was already
///   revoked, with its original `revoked_at`.
/// - [`RevokeKeyOutcome::NotFound`] if no key with that id exists for this
///   merchant.
pub async fn revoke_api_key(
    pool: &Db,
    merchant_id: &str,
    key_id: &str,
) -> Result<RevokeKeyOutcome> {
    // The subquery `(SELECT COUNT(*) … WHERE … AND revoked_at IS NULL) > 1`
    // is evaluated atomically with the UPDATE under SQLite's single-writer
    // serialisation. If it evaluates to false (only one active key left), the
    // UPDATE matches zero rows — the same outcome as when the key does not
    // exist. RETURNING yields the new `revoked_at` only when the row changed.
    // Otherwise a second, read-only query tells the remaining cases apart.
    let revoked: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE api_keys
            SET revoked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
          WHERE id = ?
            AND merchant_id = ?
            AND revoked_at IS NULL
            AND (SELECT COUNT(*) FROM api_keys
                  WHERE merchant_id = ? AND revoked_at IS NULL
                    AND (expires_at IS NULL
                         OR expires_at > strftime('%Y-%m-%dT%H:%M:%SZ','now'))) > 1",
    )
    .bind(key_id)
    .bind(merchant_id)
    .bind(merchant_id)
    .fetch_optional(pool)
    .await?;

    if let Some(Some(revoked_at)) = revoked {
        return Ok(RevokeKeyOutcome::Revoked { revoked_at });
    }

    // rows_affected == 0: the key does not exist, is already revoked, or is the
    // last active key. Distinguish them with a read query.
    let existing: Option<Option<String>> = sqlx::query_scalar(
        "SELECT revoked_at FROM api_keys WHERE id = ? AND merchant_id = ?",
    )
    .bind(key_id)
    .bind(merchant_id)
    .fetch_optional(pool)
    .await?;

    match existing {
        None => Ok(RevokeKeyOutcome::NotFound),
        Some(None) => Ok(RevokeKeyOutcome::LastActiveKey),
        Some(Some(revoked_at)) => Ok(RevokeKeyOutcome::AlreadyRevoked { revoked_at }),
    }
}

/// Number of usable keys a merchant has. Retained for callers that need a
/// count for informational purposes; the revocation guard itself is now
/// embedded atomically inside [`revoke_api_key`] (issue #247).
pub async fn count_active_api_keys(pool: &Db, merchant_id: &str) -> Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_keys WHERE merchant_id = ? AND revoked_at IS NULL",
    )
    .bind(merchant_id)
    .fetch_one(pool)
    .await?;
    Ok(n)
}

/// Whether a merchant exists, so key endpoints can 404 rather than silently
/// operating on nothing.
pub async fn merchant_exists(pool: &Db, merchant_id: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM merchants WHERE id = ?")
        .bind(merchant_id)
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_db() -> Db {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite pool should connect");
        migrate(&pool)
            .await
            .expect("migrations should apply cleanly");
        pool
    }

    fn shared_memory_dsn() -> String {
        format!(
            "sqlite:file:{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        )
    }

    /// An upgrade must not lock out merchants whose keys predate the
    /// `api_keys` table. This simulates a pre-upgrade database — the old
    /// `merchants.api_key_hash` schema with no `api_keys` table — runs the
    /// migration over it, and checks the original key still authenticates.
    ///
    /// Getting this wrong would revoke every live credential on deploy, with
    /// no way to recover them: the raw keys are unrecoverable by design.
    #[tokio::test]
    async fn legacy_single_key_merchants_survive_the_api_keys_migration() {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite pool should connect");

        // The schema as it existed before api_keys.
        sqlx::query(
            "CREATE TABLE merchants (
                id TEXT PRIMARY KEY,
                api_key_hash TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
            )",
        )
        .execute(&pool)
        .await
        .expect("creating the legacy merchants table should succeed");

        let legacy_key = "3f1c9a7e-0b2d-4e5f-8a6b-7c8d9e0f1a2b"; // an old UUID key
        sqlx::query("INSERT INTO merchants (id, api_key_hash) VALUES (?, ?)")
            .bind("legacy-merchant")
            .bind(hash_api_key(legacy_key))
            .execute(&pool)
            .await
            .expect("inserting the legacy merchant row should succeed");

        migrate(&pool)
            .await
            .expect("migrations should apply successfully");

        assert_eq!(
            find_merchant_by_key(&pool, legacy_key)
                .await
                .expect("legacy key lookup by find_merchant_by_key should succeed"),
            Some("legacy-merchant".to_string()),
            "a key issued before the api_keys table must keep working"
        );

        // It is now a first-class key: listable, and revocable once replaced.
        let keys = list_api_keys(&pool, "legacy-merchant")
            .await
            .expect("listing API keys for the legacy merchant should succeed");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].prefix, "legacy");
        assert!(keys[0].revoked_at.is_none());
    }

    /// Pins the key format across `rand` upgrades: `sg_` + 64 lowercase hex
    /// chars (256 bits), with a `KEY_PREFIX_LEN`-char display prefix.
    #[test]
    fn generated_api_key_has_stable_length_and_alphabet() {
        let (raw, prefix) = generate_api_key();
        let body = raw.strip_prefix("sg_").expect("key starts with sg_");
        assert_eq!(body.len(), 64);
        assert!(
            body.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
        assert_eq!(prefix.len(), KEY_PREFIX_LEN);
        assert!(raw.starts_with(&prefix));
        assert_ne!(raw, generate_api_key().0);
    }

    /// Revoking a key must take effect immediately for authentication.
    ///
    /// A second key is issued first so the guard against revoking a
    /// merchant's *only* active key (issue #247) doesn't fire here — that
    /// guard has its own dedicated coverage elsewhere.
    #[tokio::test]
    async fn revoked_keys_stop_authenticating() {
        let pool = memory_db().await;
        let (raw, prefix) = generate_api_key();
        let key_id = create_merchant(&pool, "m1", &raw, &prefix)
            .await
            .expect("creating merchant m1 should succeed");
        let (raw2, prefix2) = generate_api_key();
        create_api_key(&pool, "m1", &raw2, &prefix2, None, None)
            .await
            .expect("creating a second API key for the merchant should succeed")
            .expect("the merchant is under the cap, so the key should be inserted");

        assert_eq!(
            find_merchant_by_key(&pool, &raw)
                .await
                .expect("merchant lookup by raw key should succeed"),
            Some("m1".to_string())
        );

        assert!(matches!(
            revoke_api_key(&pool, "m1", &key_id)
                .await
                .expect("revoking an active key should succeed"),
            RevokeKeyOutcome::Revoked { .. }
        ));
        assert_eq!(
            find_merchant_by_key(&pool, &raw)
                .await
                .expect("lookup of a revoked key should succeed"),
            None
        );

        // Revoking again is idempotent: it reports the original revocation.
        assert!(matches!(
            revoke_api_key(&pool, "m1", &key_id)
                .await
                .expect("revoke_api_key should succeed for an existing key"),
            RevokeKeyOutcome::AlreadyRevoked { .. }
        ));
    }

    /// Generated keys must be unique and carry full entropy.
    #[tokio::test]
    async fn generated_keys_are_unique_and_prefixed() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..500 {
            let (raw, prefix) = generate_api_key();
            assert!(raw.starts_with("sg_"));
            assert_eq!(raw.len(), 67);
            assert!(raw.starts_with(&prefix));
            assert!(seen.insert(raw), "generated a duplicate key");
        }
    }

    fn new_payment<'a>(id: &'a str, memo: &'a str, ttl_secs: i64) -> NewPayment<'a> {
        NewPayment {
            id,
            merchant_id: "m",
            destination_address: "GGATEWAY",
            memo,
            amount: "10",
            asset: "XLM",
            asset_issuer: None,
            webhook_url: None,
            webhook_events: None,
            ttl_secs,
            memo_type: "text",
        }
    }

    #[tokio::test]
    async fn create_sets_expiry_from_ttl() {
        let pool = memory_db().await;
        // A one-hour TTL lands the expiry strictly in the future...
        let live = create_payment(&pool, new_payment("a", "MEMOA", 3600))
            .await
            .expect("payment with a positive TTL should be created");
        assert!(live.expires_at > live.created_at);
        // ...while a negative TTL produces an already-overdue expiry.
        let dead = create_payment(&pool, new_payment("b", "MEMOB", -10))
            .await
            .expect("payment with a negative TTL should be created");
        assert!(dead.expires_at < dead.created_at);
    }

    #[tokio::test]
    async fn list_pending_excludes_overdue_even_before_sweep() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("live", "MEMOL", 3600))
            .await
            .expect("live payment should be created");
        create_payment(&pool, new_payment("dead", "MEMOD", -10))
            .await
            .expect("overdue payment should be created");

        let pending = list_pending(&pool)
            .await
            .expect("list_pending should succeed");
        let ids: Vec<&str> = pending.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["live"]);
    }

    #[tokio::test]
    async fn count_open_intents_not_at_counts_only_stale_open_destinations() {
        let pool = memory_db().await;
        // Open intent at the current gateway: not stale.
        create_payment(&pool, new_payment("current", "MEMOC", 3600))
            .await
            .expect("payment should be created");
        // Open intent at an old gateway: stale.
        create_payment(
            &pool,
            NewPayment {
                destination_address: "GOLDGATEWAY",
                ..new_payment("old", "MEMOO", 3600)
            },
        )
        .await
        .expect("payment should be created");
        // Expired intent at an old gateway: not open, so not counted.
        create_payment(
            &pool,
            NewPayment {
                destination_address: "GOLDGATEWAY",
                ..new_payment("dead", "MEMOD", -10)
            },
        )
        .await
        .expect("payment should be created");

        let stale = count_open_intents_not_at(&pool, "GGATEWAY")
            .await
            .expect("count should succeed");
        assert_eq!(stale, 1);
    }

    #[tokio::test]
    async fn underpaid_payment_remains_findable_for_topup() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("partial", "MEMOP", 3600))
            .await
            .expect("payment should be created");
        update_payment_status(&pool, "partial", "underpaid", "TX1", "3")
            .await
            .expect("payment should transition to underpaid");

        let found = find_pending_by_memo(&pool, "MEMOP", "text")
            .await
            .expect("find_pending_by_memo should succeed")
            .expect("a pending intent should exist for memo MEMOP");
        assert_eq!(found.id, "partial");
        assert_eq!(found.status, "underpaid");
        assert_eq!(found.paid_amount.as_deref(), Some("3"));
    }

    #[tokio::test]
    async fn overdue_underpaid_payment_expires() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("partial-dead", "MEMOX", -10))
            .await
            .expect("creating the overdue underpaid payment should succeed");
        update_payment_status(&pool, "partial-dead", "underpaid", "TX1", "3")
            .await
            .expect("marking the payment underpaid should succeed");

        assert!(
            find_pending_by_memo(&pool, "MEMOX", "text")
                .await
                .expect("find_pending_by_memo should succeed for the overdue memo")
                .is_none()
        );

        let expired = expire_overdue(&pool, 1000)
            .await
            .expect("first expire_overdue sweep should succeed");
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, "partial-dead");
        assert_eq!(expired[0].status, "expired");
    }

    #[tokio::test]
    async fn expire_overdue_transitions_and_is_idempotent() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("live", "MEMOL", 3600))
            .await
            .expect("creating the live payment should succeed");
        create_payment(&pool, new_payment("dead", "MEMOD", -10))
            .await
            .expect("creating the overdue payment should succeed");

        // First sweep expires exactly the overdue intent and returns it.
        let expired = expire_overdue(&pool, 1000)
            .await
            .expect("first expire_overdue sweep should succeed");
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, "dead");
        assert_eq!(expired[0].status, "expired");

        // GET /payments/:id reflects the expired status.
        let fetched = get_payment(&pool, "dead")
            .await
            .expect("get_payment should succeed for the expired intent")
            .expect("the expired intent should exist");
        assert_eq!(fetched.status, "expired");
        // The live intent is untouched.
        assert_eq!(
            get_payment(&pool, "live")
                .await
                .expect("get_payment should succeed for the live intent")
                .expect("the live intent should exist")
                .status,
            "pending"
        );

        // A second sweep is a no-op — nothing is double-reported.
        assert_eq!(
            expire_overdue(&pool, 1000)
                .await
                .expect("second expire_overdue sweep should succeed")
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_excludes_delivered_and_over_cap() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR1", 3600))
            .await
            .expect("creating payment p1 should succeed");

        save_webhook_delivery(
            &pool,
            "delivered",
            "p1",
            "http://x",
            "{}",
            "payment.completed",
        )
        .await
        .expect("saving the delivered webhook row should succeed");
        update_webhook_delivery(&pool, "delivered", "delivered", 1)
            .await
            .expect("marking the delivered webhook row should succeed");

        save_webhook_delivery(
            &pool,
            "over-cap",
            "p1",
            "http://x",
            "{}",
            "payment.completed",
        )
        .await
        .expect("saving the over-cap webhook row should succeed");
        update_webhook_delivery(&pool, "over-cap", "failed", 8)
            .await
            .expect("marking the over-cap webhook row should succeed");

        save_webhook_delivery(
            &pool,
            "eligible",
            "p1",
            "http://x",
            "{}",
            "payment.completed",
        )
        .await
        .expect("saving the eligible webhook row should succeed");

        let candidates = list_redrivable_deliveries(&pool, 8, 0, 0, 0)
            .await
            .expect("list_redrivable_deliveries should succeed");
        let ids: Vec<&str> = candidates.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["eligible"],
            "only the pending row under the attempt cap must be redrivable"
        );
    }

    #[tokio::test]
    async fn record_processed_tx_is_idempotent_and_sums_over_the_set() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p", "MEMOTX", 3600))
            .await
            .expect("creating payment p should succeed");

        // First time a transaction is seen it is recorded and counted.
        assert!(
            record_processed_tx(&pool, "p", "TX_A", 0, 40_000_000)
                .await
                .expect("first record_processed_tx for TX_A should succeed")
        );
        assert_eq!(
            sum_processed_stroops(&pool, "p")
                .await
                .expect("sum_processed_stroops should succeed for intent p"),
            40_000_000
        );

        // Re-seeing the same transaction + operation index is a no-op — no double credit.
        assert!(
            !record_processed_tx(&pool, "p", "TX_A", 0, 40_000_000)
                .await
                .expect("repeat record_processed_tx for TX_A should succeed")
        );
        assert_eq!(
            sum_processed_stroops(&pool, "p")
                .await
                .expect("sum_processed_stroops should succeed for intent p"),
            40_000_000
        );

        // A distinct transaction adds to the running total.
        assert!(
            record_processed_tx(&pool, "p", "TX_B", 0, 30_000_000)
                .await
                .expect("record_processed_tx for TX_B should succeed")
        );
        assert_eq!(
            sum_processed_stroops(&pool, "p")
                .await
                .expect("sum_processed_stroops should succeed for intent p"),
            70_000_000
        );

        // Re-seeing an *earlier* transaction after a later one is still a no-op,
        // regardless of order (issue #119).
        assert!(
            !record_processed_tx(&pool, "p", "TX_A", 0, 40_000_000)
                .await
                .expect("re-seeing an earlier record_processed_tx for TX_A should succeed")
        );
        assert_eq!(
            sum_processed_stroops(&pool, "p")
                .await
                .expect("sum_processed_stroops should succeed for intent p"),
            70_000_000
        );

        // A second operation within TX_A (different operation_index) IS a new credit (issue #613).
        assert!(
            record_processed_tx(&pool, "p", "TX_A", 1, 20_000_000)
                .await
                .expect("record_processed_tx for TX_A operation 1 should succeed")
        );
        assert_eq!(
            sum_processed_stroops(&pool, "p")
                .await
                .expect("sum_processed_stroops should succeed for intent p"),
            90_000_000
        );

        // Rows are scoped per intent.
        assert_eq!(
            sum_processed_stroops(&pool, "other")
                .await
                .expect("sum_processed_stroops should succeed for intent other"),
            0
        );
    }

    #[tokio::test]
    async fn migrate_backfills_processed_transactions_from_legacy_rows() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("legacy", "MEMOLEG", 3600))
            .await
            .expect("create_payment should succeed");
        // Simulate a pre-#119 underpaid intent: only the latest tx_hash and the
        // cumulative paid_amount were persisted.
        update_payment_status(&pool, "legacy", "underpaid", "TX_OLD", "3")
            .await
            .expect("update_payment_status should succeed");
        // The join table is empty until a backfill runs.
        assert_eq!(
            sum_processed_stroops(&pool, "legacy")
                .await
                .expect("sum_processed_stroops should succeed before backfilling legacy rows"),
            0
        );

        // A subsequent migrate() (as on the next startup) backfills the ledger.
        migrate(&pool)
            .await
            .expect("migrations should apply cleanly on re-run");
        assert_eq!(
            sum_processed_stroops(&pool, "legacy")
                .await
                .expect("sum_processed_stroops should succeed after backfilling legacy rows"),
            30_000_000
        );
        // And it is idempotent across restarts.
        migrate(&pool)
            .await
            .expect("migrations should apply cleanly on re-run");
        assert_eq!(
            sum_processed_stroops(&pool, "legacy")
                .await
                .expect("sum_processed_stroops should succeed after repeated backfill"),
            30_000_000
        );
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_respects_grace_window() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR2", 3600))
            .await
            .expect("create_payment should succeed");
        save_webhook_delivery(&pool, "fresh", "p1", "http://x", "{}", "payment.completed")
            .await
            .expect("save_webhook_delivery should succeed");

        // Freshly inserted, so a large grace window makes it ineligible...
        assert!(
            list_redrivable_deliveries(&pool, 8, 3600, 0, 0)
                .await
                .expect("list_redrivable_deliveries should succeed for the fresh row")
                .is_empty()
        );
        // ...while a zero grace window makes it immediately eligible.
        assert_eq!(
            list_redrivable_deliveries(&pool, 8, 0, 0, 0)
                .await
                .expect("list_redrivable_deliveries should succeed with a zero grace window")
                .len(),
            1
        );
    }

    /// Issue #1259: two forced redeliveries racing on a delivered row must be
    /// serialized. The status-preserving `claimed_at` compare-and-set is what
    /// the loser's request resolves against, so asserting its single-winner
    /// behaviour here is the DB-level half of the concurrency guarantee.
    #[tokio::test]
    async fn forced_redelivery_claim_serializes_concurrent_sends() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOFORCE", 3600))
            .await
            .expect("create_payment should succeed");
        save_webhook_delivery(&pool, "dup", "p1", "http://x", "{}", "payment.completed")
            .await
            .expect("save_webhook_delivery should succeed");
        update_webhook_delivery(&pool, "dup", "delivered", 1)
            .await
            .expect("marking the delivery delivered should succeed");

        // Winner of the race: the claim lands.
        assert!(
            claim_forced_redelivery(&pool, "dup")
                .await
                .expect("first forced claim should succeed"),
            "the first concurrent forced redelivery must win the claim"
        );
        // Loser of the race: the identical compare-and-set that the second
        // concurrent request executes finds claimed_at already set (and
        // fresh), so it is refused — the caller maps that to
        // 409 delivery_already_claimed.
        assert!(
            !claim_forced_redelivery(&pool, "dup")
                .await
                .expect("second forced claim should succeed"),
            "the second concurrent forced redelivery must lose the claim"
        );

        // The claim must not have changed the row's status (issue #992).
        let delivery = get_webhook_delivery(&pool, "dup")
            .await
            .expect("delivery lookup should succeed")
            .expect("delivery row should exist");
        assert_eq!(delivery.status, "delivered");

        // The outcome write releases the lease, so a later forced retry is
        // not locked out by a crashed or completed predecessor.
        record_forced_redeliver_outcome(&pool, "dup", false)
            .await
            .expect("recording the forced outcome should succeed");
        assert!(
            claim_forced_redelivery(&pool, "dup")
                .await
                .expect("post-outcome forced claim should succeed"),
            "releasing the claimed_at lease must re-enable a forced redelivery"
        );
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_recovers_stale_sending_rows() {
        // Simulates a crash between the claim and the final outcome write.
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR4", 3600))
            .await
            .expect("create_payment should succeed");
        save_webhook_delivery(&pool, "stuck", "p1", "http://x", "{}", "payment.completed")
            .await
            .expect("save_webhook_delivery should succeed");
        assert!(claim_webhook_delivery(&pool, "stuck").await.expect("claim should succeed"));

        // Inside the grace window the claim is still considered live.
        assert!(
            list_redrivable_deliveries(&pool, 8, 3600, 0, 0)
                .await
                .expect("list should succeed inside the grace window")
                .is_empty()
        );
        // Past the grace window the stale claim is released and redriven.
        let rows = list_redrivable_deliveries(&pool, 8, 0, 0, 0)
            .await
            .expect("list should succeed past the grace window");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "stuck");
        assert_eq!(rows[0].status, "failed");
        assert!(rows[0].claimed_at.is_none());
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_exempts_never_attempted_rows_from_backoff() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR3", 3600))
            .await
            .expect("creating payment p1 should succeed");
        save_webhook_delivery(
            &pool,
            "crashed",
            "p1",
            "http://x",
            "{}",
            "payment.completed",
        )
        .await
        .expect("saving the crashed webhook row should succeed");

        // attempts == 0 (never sent) is gated by grace_secs alone, not the
        // exponential backoff, even with a huge backoff floor configured.
        assert_eq!(
            list_redrivable_deliveries(&pool, 8, 0, 3600, 3600)
                .await
                .expect("list_redrivable_deliveries should succeed for the never-attempted row")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_backs_off_exponentially_after_a_failure() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR4", 3600))
            .await
            .expect("creating payment p1 should succeed");
        save_webhook_delivery(&pool, "flaky", "p1", "http://x", "{}", "payment.completed")
            .await
            .expect("saving the flaky webhook row should succeed");
        update_webhook_delivery(&pool, "flaky", "failed", 1)
            .await
            .expect("marking the flaky webhook row failed should succeed");

        // One failed attempt (attempts=1): backoff = initial * 2^0 = initial.
        // A huge initial delay makes it ineligible even with grace_secs=0.
        assert!(
            list_redrivable_deliveries(&pool, 8, 0, 3600, 3600)
                .await
                .expect("list_redrivable_deliveries should succeed during backoff")
                .is_empty(),
            "a row with a recent failure must wait out the backoff delay"
        );
        // grace_secs is a floor under the backoff: even with backoff disabled
        // (initial=max=0), a large grace_secs still holds the row back.
        assert!(
            list_redrivable_deliveries(&pool, 8, 3600, 0, 0)
                .await
                .expect("list_redrivable_deliveries should succeed with grace_secs floor")
                .is_empty(),
            "grace_secs must floor eligibility even when backoff computes to 0"
        );
    }

    #[tokio::test]
    async fn list_redrivable_deliveries_caps_attempt_33_at_the_configured_max() {
        let pool = memory_db().await;
        create_payment(&pool, new_payment("p1", "MEMOR33", 3600))
            .await
            .expect("creating payment p1 should succeed");
        save_webhook_delivery(
            &pool,
            "many-failures",
            "p1",
            "http://x",
            "{}",
            "payment.completed",
        )
        .await
        .expect("saving the many-failures webhook row should succeed");
        update_webhook_delivery(&pool, "many-failures", "failed", 33)
            .await
            .expect("marking the many-failures webhook row failed should succeed");

        // At attempt 33, the uncapped factor is 2^32. With the accepted
        // one-day extreme, the row must use the 86,400-second cap without
        // evaluating an overflowing initial * factor product.
        sqlx::query(
            "UPDATE webhook_deliveries
                SET last_attempt = strftime('%Y-%m-%dT%H:%M:%SZ','now','-86399 seconds')
              WHERE id = 'many-failures'",
        )
        .execute(&pool)
        .await
        .expect("UPDATE of last_attempt to -86399 seconds should succeed");
        assert!(
            list_redrivable_deliveries(&pool, 34, 0, 86_400, 86_400)
                .await
                .expect("list_redrivable_deliveries should succeed at attempt 33")
                .is_empty(),
            "attempt 33 must remain ineligible until the configured cap elapses"
        );

        sqlx::query(
            "UPDATE webhook_deliveries
                SET last_attempt = strftime('%Y-%m-%dT%H:%M:%SZ','now','-86401 seconds')
              WHERE id = 'many-failures'",
        )
        .execute(&pool)
        .await
        .expect("UPDATE last_attempt to -86401 seconds should succeed");
        assert_eq!(
            list_redrivable_deliveries(&pool, 34, 0, 86_400, 86_400)
                .await
                .expect("list_redrivable_deliveries should succeed after the cap elapsed")
                .len(),
            1,
            "attempt 33 must become eligible immediately after the cap"
        );
    }

    /// The partial index on `webhook_deliveries` must exist after migration
    /// (issue #239) — this is a precondition for the index-scan assertion below.
    #[tokio::test]
    async fn redrive_partial_index_exists_after_migration() {
        let pool = memory_db().await;

        let index_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'index'
               AND name = 'idx_webhook_deliveries_redrive'",
        )
        .fetch_one(&pool)
        .await
        .expect("sqlite_master index count query should succeed");

        assert_eq!(
            index_exists, 1,
            "idx_webhook_deliveries_redrive must exist after db::migrate"
        );

        let table: String = sqlx::query_scalar(
            "SELECT tbl_name FROM sqlite_master
             WHERE type = 'index'
               AND name = 'idx_webhook_deliveries_redrive'",
        )
        .fetch_one(&pool)
        .await
        .expect("sqlite_master index table-name query should succeed");

        assert_eq!(table, "webhook_deliveries");
    }

    /// EXPLAIN QUERY PLAN for the redrive worker's inner query must reference
    /// the partial index, not a full table scan (issue #239).
    ///
    /// We assert that at least one plan step's `detail` column mentions the
    /// index by name, which would not happen on a full scan.
    #[tokio::test]
    async fn redrive_index_is_used_by_list_redrivable_deliveries() {
        let pool = memory_db().await;

        let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN
             SELECT id FROM webhook_deliveries
             WHERE status IN ('pending', 'failed')
               AND attempts < 8
             ORDER BY created_at ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("EXPLAIN QUERY PLAN should succeed");

        let uses_index = plan_rows
            .iter()
            .any(|(_, _, _, detail)| detail.contains("idx_webhook_deliveries_redrive"));

        assert!(
            uses_index,
            "EXPLAIN QUERY PLAN must reference idx_webhook_deliveries_redrive. \
             Plan was:\n{:#?}",
            plan_rows
                .iter()
                .map(|(_, _, _, d)| d.as_str())
                .collect::<Vec<_>>()
        );
    }

    // ── prune_webhook_deliveries (issues #998, #999) ────────────────────────

    /// `prune_webhook_deliveries` implements the documented retention policy:
    /// delivered and acknowledged-failed rows are deleted, while an
    /// unacknowledged failed row is compacted (payload cleared, row kept) so
    /// the evidence of a never-acknowledged failure stays queryable (issue
    /// #998).
    #[tokio::test]
    async fn prune_compacts_unacknowledged_failures_and_deletes_acknowledged() {
        let pool = memory_db().await;

        let rows: [(&str, &str, i64, Option<&str>); 3] = [
            // Aged delivered — deleted.
            ("del", "delivered", 60, None),
            // Aged failed, acknowledged — deleted (returned to ordinary retention).
            ("ack", "failed", 60, Some("2024-01-01T00:00:00Z")),
            // Aged failed, unacknowledged — compacted, not deleted.
            ("unack", "failed", 60, None),
        ];
        for (id, status, age_days, ack) in rows {
            sqlx::query(
                "INSERT INTO webhook_deliveries
                 (id, payment_id, url, payload, status, created_at, acknowledged_at)
                 VALUES (?, 'p', 'https://e.example/h', '{\"event\":\"payment.completed\"}', ?,
                         strftime('%Y-%m-%dT%H:%M:%SZ','now', ?), ?)",
            )
            .bind(id)
            .bind(status)
            .bind(format!("-{age_days} days"))
            .bind(ack)
            .execute(&pool)
            .await
            .unwrap();
        }

        // prune_webhook_deliveries is batched; drain it fully.
        while prune_webhook_deliveries(&pool, 30).await.unwrap() > 0 {}

        let del: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM webhook_deliveries WHERE id = 'del'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let ack: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM webhook_deliveries WHERE id = 'ack'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(del, 0, "aged delivered row must be deleted");
        assert_eq!(ack, 0, "aged acknowledged-failed row must be deleted");

        let unack_present: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM webhook_deliveries WHERE id = 'unack'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(unack_present, 1, "unacknowledged failure must survive pruning");
        let unack_payload: String =
            sqlx::query_scalar("SELECT payload FROM webhook_deliveries WHERE id = 'unack'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            unack_payload, "",
            "unacknowledged failure must be compacted (payload cleared), not deleted"
        );

        // A compacted row is inert: a further prune pass touches nothing.
        let touched = prune_webhook_deliveries(&pool, 30).await.unwrap();
        assert_eq!(
            touched, 0,
            "a compacted row must not be re-touched on the next cycle"
        );
    }

    /// `prune_webhook_deliveries` ages rows by last activity, not `created_at`:
    /// a delivery created long ago but retried today is still within the window
    /// and must not be pruned (issue #999).
    #[tokio::test]
    async fn prune_ages_by_last_attempt_not_created_at() {
        let pool = memory_db().await;
        // Created 40 days ago — past a 30-day window on created_at alone — but
        // the redrive worker retried it today, so last_attempt is now.
        sqlx::query(
            "INSERT INTO webhook_deliveries
             (id, payment_id, url, payload, status, attempts, created_at, last_attempt)
             VALUES ('retried-today', 'p', 'https://e.example/h', '{\"event\":\"x\"}', 'failed', 5,
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','-40 days'),
                     strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        )
        .execute(&pool)
        .await
        .unwrap();

        let touched = prune_webhook_deliveries(&pool, 30).await.unwrap();
        assert_eq!(
            touched, 0,
            "a delivery retried today must not be pruned under a 30-day window"
        );

        let payload: String =
            sqlx::query_scalar("SELECT payload FROM webhook_deliveries WHERE id = 'retried-today'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            payload, "{\"event\":\"x\"}",
            "an in-window failure must keep its payload"
        );
    }

    // ── file_sizes / sqlite_path (issue: missing DB metrics) ────────────────

    #[test]
    fn file_sizes_is_none_for_in_memory_database() {
        let (main, wal, shm) = file_sizes("sqlite::memory:");
        assert_eq!((main, wal, shm), (None, None, None));
    }

    #[test]
    fn file_sizes_reports_the_main_file_and_absent_wal_shm() {
        let contents = b"pretend sqlite header bytes";
        let path =
            std::env::temp_dir().join(format!("stellargate-metrics-test-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, contents).expect("writing the fake database file should succeed");

        let url = format!("sqlite:{}", path.display());
        let (main, wal, shm) = file_sizes(&url);
        assert_eq!(
            main,
            Some(contents.len() as u64),
            "main file size must be reported"
        );
        assert_eq!(wal, None, "no -wal file exists yet");
        assert_eq!(shm, None, "no -shm file exists yet");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_sizes_strips_query_parameters_before_stat() {
        // The shared-memory DSN other tests in this module use
        // (`sqlite:file:<uuid>?mode=memory&cache=shared`) has no on-disk
        // file, but must not panic or attempt to stat a path still carrying
        // its `?mode=...` query string.
        let (main, wal, shm) = file_sizes(&shared_memory_dsn());
        assert_eq!((main, wal, shm), (None, None, None));
    }
}
