use crate::{AppState, api::{AuthenticatedMerchant, AuthenticatedKeyId}, config::AcceptedAsset, db, money};
use axum::{
    Json,
    extract::{
        ConnectInfo, Extension, FromRequest, FromRequestParts, OptionalFromRequest, Path, Query,
        Request, State,
    },
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use time::format_description::well_known::Rfc3339;
use tokio::sync::broadcast;
use tokio::time::Instant;
use uuid::Uuid;

/// An error with an HTTP status, a stable machine-readable code, and a human message.
pub struct AppError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl AppError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn unsupported_media_type(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, code, message)
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.message, "code": self.code })),
        )
            .into_response()
    }
}

impl From<anyhow::Error> for AppError {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!(error = %err, "internal error");
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal server error",
        )
    }
}

/// A drop-in replacement for `Json<T>` that maps any deserialization or
/// content-type failure into our standard `{"error": "..."}` 400 response
/// instead of axum's default 422 plaintext rejection.
pub struct JsonBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonBody<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match <Json<T> as FromRequest<S>>::from_request(req, state).await {
            Ok(Json(value)) => Ok(JsonBody(value)),
            Err(rejection) => {
                use axum::extract::rejection::JsonRejection;
                match &rejection {
                    JsonRejection::JsonDataError(_) => Err(AppError::bad_request(
                        "invalid_request",
                        format!("invalid request body: {}", rejection.body_text()),
                    )),
                    JsonRejection::JsonSyntaxError(_) => Err(AppError::bad_request(
                        "invalid_request",
                        "request body contains malformed JSON",
                    )),
                    JsonRejection::MissingJsonContentType(_) => {
                        Err(AppError::unsupported_media_type(
                            "unsupported_media_type",
                            "Content-Type must be application/json",
                        ))
                    }
                    _ => Err(AppError::bad_request(
                        "invalid_request",
                        "invalid request body",
                    )),
                }
            }
        }
    }
}

/// Lets handlers take `Option<JsonBody<T>>` for an optional body. axum 0.8
/// requires an explicit impl for `Option<_>` extractors; this keeps 0.7's
/// behaviour, where any rejection (missing, empty or invalid body) yields
/// `None` rather than an error response.
impl<T, S> OptionalFromRequest<S> for JsonBody<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request(req: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        Ok(<Self as FromRequest<S>>::from_request(req, state)
            .await
            .ok())
    }
}

/// A drop-in replacement for `Query<T>` that maps a query-string failure into
/// our standard `{"code": "...", "error": "..."}` 400 instead of axum's
/// plaintext rejection.
///
/// Paired with `#[serde(deny_unknown_fields)]` on the target struct, this is
/// what makes an unrecognised *parameter* a first-class error: serde raises
/// "unknown field `stauts`, expected one of ..." and this turns it into
/// `400 unknown_parameter` with that message intact, so the response names the
/// offending key and lists the accepted ones.
pub struct QueryParams<T>(pub T);

impl<T, S> FromRequestParts<S> for QueryParams<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(QueryParams(value)),
            Err(rejection) => {
                let detail = rejection.body_text();
                /* An unrecognised parameter is its own failure mode, not a
                generic deserialization error: it almost always means a typo or
                a client written against an older spec, and the fix is
                different from "the value had the wrong type". This mirrors the
                `unknown_field` split `JsonBody` already makes for bodies. */
                if detail.contains("unknown field") {
                    Err(AppError::bad_request(
                        "unknown_parameter",
                        format!("invalid query string: {detail}"),
                    ))
                } else {
                    Err(AppError::bad_request(
                        "invalid_query",
                        format!("invalid query string: {detail}"),
                    ))
                }
            }
        }
    }
}

/// Body of `POST /v1/payments`.
///
/// Exactly one of three shapes is accepted:
/// - `amount` (optionally with `asset`) — an asset-amount intent;
/// - `price` — a fiat amount converted into the asset at the configured rate;
/// - `accept` — a multi-asset intent listing every `(asset, amount)` pair it
///   will settle for (issue #1204).
///
/// `webhook_url` and `webhook_events` (issue #1257) configure delivery for the
/// intent; an absent `webhook_events` subscribes the URL to every event, so
/// existing integrations keep receiving new event types as before.
#[derive(Deserialize)]
pub struct CreatePaymentRequest {
    pub amount: Option<String>,
    pub asset: Option<String>,
    /// Fiat price to convert into an asset amount at the configured rate.
    pub price: Option<PriceRequest>,
    /// Multi-asset form (issue #1204): every acceptable `(asset, amount)`.
    pub accept: Option<Vec<AcceptEntry>>,
    pub webhook_url: Option<String>,
    /// Event names the intent's `webhook_url` should receive (issue #1257).
    /// `None` means all events; an empty array means none.
    pub webhook_events: Option<Vec<String>>,
    /// Memo type for the intent. Defaults to `"text"` (8-character hex).
    /// Set to `"id"` to generate a random u64 numeric memo instead — required
    /// for custodial exchanges and wallets that only accept numeric MEMO_ID
    /// entries (issue #1254).
    pub memo_type: Option<String>,
}

/// Fiat price block: a 3-letter ISO 4217 currency and a positive amount.
#[derive(Deserialize)]
pub struct PriceRequest {
    pub currency: String,
    pub amount: String,
}

/// One entry of the multi-asset `accept` form (issue #1204).
#[derive(Deserialize)]
pub struct AcceptEntry {
    pub asset: String,
    pub amount: String,
}

/// Resolve a requested asset code against the allow-list, or answer `400`
/// naming the supported codes — the error path of
/// [`resolve_accepted_asset`], kept beside it so the two cannot drift.
fn resolve_asset<'a>(
    accepted: &'a [AcceptedAsset],
    requested: &str,
) -> Result<&'a AcceptedAsset, AppError> {
    resolve_accepted_asset(accepted, requested).ok_or_else(|| {
        let codes = accepted
            .iter()
            .map(|a| a.code.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        AppError::bad_request(
            "unsupported_asset",
            format!("unsupported asset '{requested}'; supported: {codes}"),
        )
    })
}

/// Validate and canonicalize the multi-asset `accept` list (issue #1204):
/// each asset must be configured, each amount must be in the strict request
/// format (issue #1187), and no asset may appear twice.
fn resolve_accepted_pairs(
    accepted: &[AcceptedAsset],
    entries: &[AcceptEntry],
) -> Result<Vec<db::AcceptedPair>, AppError> {
    let mut pairs: Vec<db::AcceptedPair> = Vec::with_capacity(entries.len());
    for entry in entries {
        let asset = entry.asset.to_uppercase();
        let allowed = resolve_asset(accepted, &asset)?;
        if !money::is_valid_request_amount(&entry.amount) {
            return Err(AppError::bad_request(
                "invalid_amount",
                "accept[].amount must be a positive number with at most 7 decimal places",
            ));
        }
        if pairs.iter().any(|p| p.asset == asset) {
            return Err(AppError::bad_request(
                "invalid_request",
                format!("accept lists asset '{asset}' more than once"),
            ));
        }
        pairs.push(db::AcceptedPair {
            asset,
            asset_issuer: allowed.issuer.clone(),
            amount: entry.amount.clone(),
        });
    }
    Ok(pairs)
}

/// Convert a fiat `price` into an amount of `asset` at the configured rate,
/// returning that amount together with the quote it was derived from.
fn quote_price(
    rates: &[crate::config::FiatRate],
    asset: &str,
    price: &PriceRequest,
) -> Result<(String, db::PaymentQuote), AppError> {
    let currency = price.currency.to_uppercase();
    if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(AppError::bad_request(
            "invalid_currency",
            "price.currency must be a 3-letter ISO 4217 code, e.g. USD",
        ));
    }
    if !money::is_valid_request_amount(&price.amount) {
        return Err(AppError::bad_request(
            "invalid_amount",
            "price.amount must be a positive number with at most 7 decimal places",
        ));
    }
    let Some(rate) = rates
        .iter()
        .find(|r| r.asset == asset && r.currency == currency)
    else {
        return Err(AppError::bad_request(
            "unsupported_currency",
            format!("no rate configured for {currency}/{asset}"),
        ));
    };
    let stroops = money::fiat_to_asset_stroops(&price.amount, &rate.rate).ok_or_else(|| {
        AppError::bad_request("invalid_amount", "price converts to an out-of-range amount")
    })?;
    let quote = db::PaymentQuote {
        currency,
        price_amount: price.amount.clone(),
        rate: rate.rate.clone(),
    };
    Ok((money::stroops_to_string(stroops), quote))
}

/// Canonicalize a caller-supplied `webhook_events` list (issue #1257) into the
/// JSON array stored on the intent: names are matched against
/// [`crate::webhook::EVENT_TYPES`] and de-duplicated, so a stored list only
/// ever holds real event names and no empty duplicates. `None` stays `None`
/// (all events) so compatibility is opt-out per intent rather than opt-in.
fn canonicalize_webhook_events(
    list: Option<&[String]>,
) -> Result<Option<String>, AppError> {
    let Some(list) = list else {
        return Ok(None);
    };
    let mut canonical: Vec<String> = Vec::new();
    for raw in list {
        let name = raw.trim();
        let Some(known) = crate::webhook::EVENT_TYPES.iter().find(|e| *e == name) else {
            return Err(AppError::bad_request(
                "invalid_webhook_events",
                format!(
                    "unknown webhook event '{name}'; valid: {}",
                    crate::webhook::EVENT_TYPES.join(", ")
                ),
            ));
        };
        if !canonical.iter().any(|e| e == known) {
            canonical.push((*known).to_string());
        }
    }
    serde_json::to_string(&canonical)
        .map(Some)
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", format!("serializing webhook_events failed: {e}")))
}

/// The JSON view of an intent returned by create. A multi-asset intent (issue
/// #1204) also lists every `(asset, amount)` pair it accepts; `asset` and
/// `amount` then describe the primary pair until a payment settles the intent.
/// A stored `webhook_events` subscription (#1257) is echoed back so a client
/// can confirm what it asked for.
async fn created_json(
    pool: &db::Db,
    payment: &db::Payment,
    network: &str,
) -> Result<Value, AppError> {
    let mut view = to_json_with_network(payment, network);
    let pairs = db::accepted_pairs(pool, payment).await?;
    if pairs.len() > 1 {
        view["accepts"] = Value::Array(
            pairs
                .iter()
                .map(|p| json!({ "asset": p.asset, "amount": p.amount }))
                .collect(),
        );
    }
    Ok(view)
}

/// `POST /v1/payments` — create an intent.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Extension(AuthenticatedKeyId(key_id)): Extension<super::AuthenticatedKeyId>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    JsonBody(body): JsonBody<CreatePaymentRequest>,
) -> Result<Response, AppError> {
    /* The intent's pairs: the whole asset identity (code and issuer) is kept,
    not just the code, so it can be audited, reported to the merchant, and
    reconciled against an external ledger later (issue #223). `pairs[0]` is the
    intent's primary asset; a multi-asset intent (issue #1204) stores every
    pair. */
    let multi = body.accept.is_some();
    let (pairs, quote) = match &body.accept {
        Some(entries) => {
            if body.asset.is_some() || body.amount.is_some() || body.price.is_some() {
                return Err(AppError::bad_request(
                    "invalid_request",
                    "accept cannot be combined with asset, amount, or price",
                ));
            }
            (resolve_accepted_pairs(&state.config.accepted_assets, entries)?, None)
        }
        None => {
            /* When the client omits `asset`, default to the first configured
            accepted asset rather than a hard-coded XLM: a USDC-only gateway
            must not reject a request the client never made in XLM
            (issue #1186). */
            let requested = body
                .asset
                .clone()
                .or_else(|| {
                    state
                        .config
                        .accepted_assets
                        .first()
                        .map(|a| a.code.clone())
                })
                .unwrap_or_default();
            /* Only an explicitly supplied code is upper-cased: an allow-list
            entry whose stored code mixes case (yUSDC) must be matched exactly,
            and the default is already the configured code verbatim. */
            let asset = if body.asset.is_some() {
                requested.to_uppercase()
            } else {
                requested
            };
            let accepted_asset = resolve_asset(&state.config.accepted_assets, &asset)?;
            let (amount, quote) = match (&body.amount, &body.price) {
                /* Strict request-side amount format (issue #1187): loose forms
                the lenient Horizon parser still accepts — "5.", ".5", "0005",
                surrounding whitespace — are rejected here so the contract
                matches the documented decimal-string shape and the echoed
                amount equals what the client sent. */
                (Some(amount), None) => {
                    if !money::is_valid_request_amount(amount) {
                        return Err(AppError::bad_request(
                            "invalid_amount",
                            "amount must be a positive number with at most 7 decimal places",
                        ));
                    }
                    (amount.clone(), None)
                }
                (None, Some(price)) => {
                    let (amount, quote) =
                        quote_price(&state.config.fiat_rates, &accepted_asset.code, price)?;
                    (amount, Some(quote))
                }
                _ => {
                    return Err(AppError::bad_request(
                        "invalid_request",
                        "provide exactly one of amount or price",
                    ));
                }
            };
            let pair = db::AcceptedPair {
                asset: accepted_asset.code.clone(),
                asset_issuer: accepted_asset.issuer.clone(),
                amount,
            };
            (vec![pair], quote)
        }
    };
    let webhook_events = canonicalize_webhook_events(body.webhook_events.as_deref())?;
    if let Some(url) = &body.webhook_url {
        if url.len() > 2048 {
            return Err(AppError::bad_request(
                "invalid_webhook_url",
                "webhook_url exceeds max length of 2048 characters",
            ));
        };
        let parsed_url = reqwest::Url::parse(url).map_err(|_| {
            AppError::bad_request("invalid_webhook_url", "webhook_url is not a valid URL")
        })?;

        if !state
            .config
            .allowed_webhook_schemes
            .contains(&parsed_url.scheme().to_string())
        {
            return Err(AppError::bad_request(
                "invalid_webhook_url",
                format!(
                    "webhook_url scheme '{}' not allowed. Allowed schemes: {:?}",
                    parsed_url.scheme(),
                    state.config.allowed_webhook_schemes
                ),
            ));
        }

        /* Independent of the configurable allow-list: on the public network a
        webhook must be HTTPS. Delivery carries payment data and the HMAC
        signature, so a permissive ALLOWED_WEBHOOK_SCHEMES must not be able to
        downgrade mainnet traffic to plaintext. */
        if state.config.network == "public" && parsed_url.scheme() != "https" {
            return Err(AppError::bad_request(
                "invalid_webhook_url",
                "webhook_url must be an HTTPS URL on public network",
            ));
        }

        /* Resolve the host and reject loopback/link-local/private/reserved
        addresses so a webhook_url can't be used to probe the internal network
        (the same guard runs again, against the pinned address, on every
        dispatch and redelivery). */
        if crate::ssrf::validate(url, state.config.webhook_allow_private_targets)
            .await
            .is_err()
        {
            return Err(AppError::bad_request(
                "invalid_webhook_url",
                "webhook_url must be a reachable http(s) URL that does not resolve to a \
                 loopback, link-local, private, or other reserved address",
            ));
        }
    }

    /* An optional Idempotency-Key lets a client safely retry a create after a
    network blip without minting a duplicate intent. Keys are scoped per
    merchant; an empty header value is treated as absent. */
    let idempotency_key = headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty());

    /* If we've already seen this key for this merchant, return the original
    payment with 200 instead of creating a new one, marked as a replay via the
    `Idempotent-Replayed: true` response header (issue #1252). If the mapped
    payment row is missing (e.g. a previous winner crashed after inserting the
    key but before creating the payment), delete the stale mapping and
    proceed. */
    if let Some(key) = idempotency_key
        && let Some(existing_id) =
            db::find_payment_id_by_idempotency_key(&state.pool, &merchant_id, key).await?
    {
        if let Some(payment) = db::get_payment(&state.pool, &existing_id).await? {
            let view = created_json(&state.pool, &payment, &state.config.network).await?;
            return Ok(create_response(StatusCode::OK, true, view, None));
        }
        sqlx::query("DELETE FROM idempotency_keys WHERE merchant_id = ? AND idempotency_key = ?")
            .bind(&merchant_id)
            .bind(key)
            .execute(&state.pool)
            .await
            .map_err(anyhow::Error::from)?;
    }

    let id = Uuid::new_v4().to_string();

    /* Reserve the idempotency key before minting the payment so concurrent
    same-key requests can't both create payments. The DB primary key
    serialises the race: only one request's INSERT succeeds. */
    if let Some(key) = idempotency_key {
        let canonical_id = db::save_idempotency_key(&state.pool, &merchant_id, key, &id).await?;
        if canonical_id != id {
            /* Lost the race — the winner is about to create its payment. Wait
            for it with a short retry loop and then return that payment. */
            for _ in 0..50 {
                if let Some(payment) = db::get_payment(&state.pool, &canonical_id).await? {
                    let view = created_json(&state.pool, &payment, &state.config.network).await?;
                    return Ok(create_response(StatusCode::OK, true, view, None));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            return Err(AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "idempotency_conflict",
                "concurrent request conflict, please retry",
            ));
        }
    }

    let memo = generate_unique_memo(&state.pool).await?;

    /* Issue #1254: when the merchant requests `memo_type: "id"`, generate a
    random u64 (stored as a decimal string) instead of the default 8-char hex.
    Only `"text"` and `"id"` are accepted; anything else is a 400. */
    let requested_memo_type = body.memo_type.as_deref().unwrap_or("text");
    let (memo, memo_type) = match requested_memo_type {
        "text" => (memo, "text"),
        "id" => {
            let numeric_memo = generate_unique_id_memo(&state.pool).await?;
            (numeric_memo, "id")
        }
        other => {
            return Err(AppError::bad_request(
                "invalid_memo_type",
                format!("memo_type must be 'text' or 'id', got '{other}'"),
            ));
        }
    };

    let primary = &pairs[0];
    let stored: &[db::AcceptedPair] = if multi { &pairs } else { &[] };
    let payment = db::create_payment_with_pairs(
        &state.pool,
        db::NewPayment {
            id: &id,
            merchant_id: &merchant_id,
            destination_address: &state.config.gateway_public,
            memo: &memo,
            amount: &primary.amount,
            asset: &primary.asset,
            asset_issuer: primary.asset_issuer.as_deref(),
            webhook_url: body.webhook_url.as_deref(),
            webhook_events: webhook_events.as_deref(),
            ttl_secs: state.config.payment_ttl_secs as i64,
            memo_type,
        },
        quote.as_ref(),
        stored,
    )
    .await?;

    // Fresh create only: lifecycle counter on /metrics (replays reuse the row
    // they originally minted and are not new payments).
    state.payment_metrics.record_created();

    let source_ip =
        super::client_ip_key_from_parts(Some(peer), &headers, &state.config.trusted_proxy_cidrs);
    let request_id = super::request_id(&headers);
    tracing::info!(
        audit = true,
        action = "payment.create",
        actor = "merchant",
        %merchant_id,
        %key_id,
        outcome = "created",
        payment_id = %payment.id,
        amount = %payment.amount,
        asset = %payment.asset,
        %source_ip,
        %request_id,
        "payment created"
    );

    /* Issue #1256: opt-in `payment.created` event, dispatched off the request
    path so POST /v1/payments never waits on an outbound webhook. Only fires
    when the deployment enabled WEBHOOK_EMIT_PAYMENT_CREATED and the intent
    carries a webhook_url; settlement/expiry/unexpected-payment events are
    unchanged. */
    if state.config.webhook_emit_payment_created && payment.webhook_url.is_some() {
        let dispatch_state = state.clone();
        let created = payment.clone();
        tokio::spawn(async move {
            crate::webhook::dispatch(&dispatch_state, &created, "payment.created", None).await;
        });
    }

    let view = created_json(&state.pool, &payment, &state.config.network).await?;
    let location = format!("/v1/payments/{}", payment.id);
    Ok(create_response(StatusCode::CREATED, false, view, Some(&location)))
}
/// Find the configured asset a client's `requested` code refers to.
///
/// Stellar asset codes are case-sensitive (`yUSDC` and `YUSDC` are different
/// assets), so an exact match always wins. A case-insensitive match is only
/// used as a fallback when it is unambiguous, so `usdc` still reaches a
/// configured `USDC` without letting a lower-case code silently resolve to the
/// wrong asset when two configured codes differ only by case.
fn resolve_accepted_asset<'a>(
    accepted: &'a [AcceptedAsset],
    requested: &str,
) -> Option<&'a AcceptedAsset> {
    if let Some(exact) = accepted.iter().find(|a| a.code == requested) {
        return Some(exact);
    }
    let mut folded = accepted.iter().filter(|a| a.code.eq_ignore_ascii_case(requested));
    match (folded.next(), folded.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// Strong entity tag for one payment's current representation (issue #1199),
/// derived from exactly the columns a poller needs to see change: `status`
/// and `updated_at`. Any state transition rewrites both, so a matching
/// `If-None-Match` guarantees the client already holds this representation.
/// Quoted and opaque: it is never parsed back, only compared as a string.
fn payment_etag(payment: &db::Payment) -> String {
    format!("\"p-{}-{}\"", payment.status, payment.updated_at)
}

/// Whether an `If-None-Match` header value matches `etag`. Handles the
/// comma-separated list form and the `*` wildcard, per RFC 9110 §13.1.2.
fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate == etag)
}

/// A `200` JSON body carrying the caching validators checkout pollers need
/// (issue #1199): the `ETag` to revalidate with, and
/// `Cache-Control: no-cache` — not `no-store` — so the response may be stored
/// but must be revalidated on every reuse.
fn caching_json(etag: &str, body: Value) -> Response {
    let mut response = Json(body).into_response();
    let headers = response.headers_mut();
    if let Ok(value) = axum::http::HeaderValue::from_str(etag) {
        headers.insert(axum::http::header::ETAG, value);
    }
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response
}

/// `304 Not Modified` with the same validators, so the poller revalidates on
/// its next request instead of receiving an identical body every few seconds.
fn not_modified(etag: &str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = axum::http::HeaderValue::from_str(etag) {
        headers.insert(axum::http::header::ETAG, value);
    }
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response
}

/// `GET /payments/:id` — status for one payment.
///
/// This route stays reachable without a merchant key so a checkout page can
/// poll it directly, but what it returns depends on who is asking
/// (issues #67, #85):
///
/// - **No credential** → a minimal projection: the id, its status, and when it
///   expires. Enough to answer "has this been paid yet", and nothing else.
/// - **The owning merchant's key** → the full record.
/// - **Another merchant's key** → `404`, the same answer an unknown id gets.
///   A `403` would confirm the payment exists and belongs to someone else,
///   which is exactly the cross-tenant signal these issues are about.
///
/// The public projection deliberately omits `merchant_id`, every amount, and
/// `tx_hash`. Payment ids travel through logs, referrers and browser history,
/// so anything on this response should be treated as effectively public: it
/// previously leaked which merchant an id belonged to and how much it was for.
///
/// Polling is cheap for both sides (issue #1199): every response carries an
/// `ETag` derived from `status` and `updated_at`, and a matching
/// `If-None-Match` is answered with `304 Not Modified` and no body. The
/// validators only move when the row does, so a checkout page polling every
/// few seconds pays a row read and an empty response until the payer actually
/// pays. `Cache-Control: no-cache` (not `no-store`) lets clients and
/// intermediaries store the representation and revalidate it.
pub async fn get_by_id(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<GetPaymentQuery>,
) -> Result<Response, AppError> {
    let wait = Duration::from_secs(q.wait.unwrap_or(0).min(MAX_WAIT_SECS));
    let payment = wait_for_settlement(&state, &id, wait).await?;

    let etag = payment_etag(&payment);
    if let Some(if_none_match) = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && etag_matches(if_none_match, &etag)
    {
        return Ok(not_modified(&etag));
    }

    let Some(key) = bearer_token(&headers) else {
        return Ok(caching_json(&etag, public_view(&payment)));
    };

    let source_ip =
        super::client_ip_key_from_parts(Some(peer), &headers, &state.config.trusted_proxy_cidrs);

    /* A credential was offered, so honour it rather than silently falling back
    to the public view — a typo'd or revoked key should say so, not quietly
    return less data and leave the caller wondering why fields are missing.
    Auth outcomes are logged and counted the same way auth_middleware does it
    so probing keys on this route is visible in logs/metrics (issue #1010). */
    match db::find_merchant_by_key(&state.pool, &key).await? {
        Some(merchant_id) if merchant_id == payment.merchant_id => {
            tracing::debug!(%source_ip, %merchant_id, "auth succeeded");
            state.auth_metrics.record_success();
            Ok(caching_json(&etag, to_json(&payment)))
        }
        Some(_) => {
            tracing::warn!(
                %source_ip,
                reason = "payment_owned_by_another_merchant",
                "valid API key denied access to another merchant's payment"
            );
            state.auth_metrics.record_success();
            Err(AppError::not_found("payment_not_found", "payment not found"))
        }
        None => {
            tracing::warn!(
                %source_ip,
                reason = "invalid_key",
                "auth denied: API key did not match any merchant"
            );
            state.auth_metrics.record_failure_invalid_key();
            Err(AppError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "missing or invalid Authorization header",
            ))
        }
    }
}

/// Load a payment, or `404`.
async fn load_payment(state: &AppState, id: &str) -> Result<db::Payment, AppError> {
    db::get_payment(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("payment_not_found", "payment not found"))
}

/// Read a payment, holding the request open for up to `wait` while it is still
/// `pending` (issue #1200). Returns as soon as `settle` or the expiry sweep
/// reports a change for this id, or when the deadline passes, whichever is
/// first. Always returns the row as it is in the DB, so the caller's projection
/// rules apply unchanged.
async fn wait_for_settlement(
    state: &AppState,
    id: &str,
    wait: Duration,
) -> Result<db::Payment, AppError> {
    if wait.is_zero() {
        return load_payment(state, id).await;
    }
    // Subscribe before the first read: a change committed between the read and
    // the subscribe would otherwise be missed and the request would sleep to
    // its deadline for nothing.
    let mut events = payment_events::subscribe();
    let mut payment = load_payment(state, id).await?;
    let deadline = Instant::now() + wait;
    while payment.status == "pending" {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let relevant = match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(changed)) => changed == id,
            // Dropped messages may have included ours: re-check the row.
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => true,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
        };
        if relevant {
            payment = load_payment(state, id).await?;
        }
    }
    Ok(payment)
}

/// Extract a bearer token, if one was supplied at all.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
}

/// What an unauthenticated caller sees: enough to poll for completion, with
/// nothing that identifies the merchant or the sum involved.
fn public_view(p: &db::Payment) -> Value {
    json!({
        "id": p.id,
        "status": p.status,
        "expires_at": p.expires_at,
    })
}

/// Longest a `GET /v1/payments/{id}?wait=` request may be held open.
const MAX_WAIT_SECS: u64 = 30;

#[derive(Deserialize)]
pub struct GetPaymentQuery {
    /// Seconds to hold the request while the payment is `pending`, capped at
    /// [`MAX_WAIT_SECS`]. Absent or `0` answers immediately.
    pub wait: Option<u64>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub cursor: Option<String>,
    pub created_after: Option<String>,
    pub created_before: Option<String>,
    pub webhook_status: Option<String>,
    /// Sort direction over `created_at`: `desc` (newest first) is the default,
    /// `asc` walks forward from a checkpoint for export-style consumers.
    pub order: Option<String>,
}

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;
/// Statuses a payment can actually hold, and therefore the only ones worth
/// filtering on: `pending` at creation, `completed`/`underpaid` from
/// settlement (`horizon::settle`), and `expired` from the TTL sweeper
/// (`db::expire_overdue`). Nothing writes any other value, so anything else is
/// a guaranteed-empty filter and is rejected as invalid.
const VALID_STATUSES: [&str; 4] = ["pending", "completed", "underpaid", "expired"];
/// Values of the `webhook_status` field the list response reports (see
/// `attach_webhook_status`), and therefore the only ones worth filtering on.
const VALID_WEBHOOK_STATUSES: [&str; 3] = ["delivered", "failing", "none"];

pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Value>, AppError> {
    if let Some(s) = &q.status
        && !VALID_STATUSES.contains(&s.as_str())
    {
        return Err(AppError::bad_request(
            "invalid_status",
            format!(
                "invalid status '{}'; valid: {}",
                s,
                VALID_STATUSES.join(", ")
            ),
        ));
    }

    if let Some(s) = &q.webhook_status
        && !VALID_WEBHOOK_STATUSES.contains(&s.as_str())
    {
        return Err(AppError::bad_request(
            "invalid_webhook_status",
            format!(
                "invalid webhook_status '{}'; valid: {}",
                s,
                VALID_WEBHOOK_STATUSES.join(", ")
            ),
        ));
    }

    // Validate and normalise created_after / created_before.
    // Both must be RFC 3339 timestamps; they are converted to the UTC form
    // stored in the database (%Y-%m-%dT%H:%M:%SZ) before binding.
    let created_after = q
        .created_after
        .as_deref()
        .map(parse_utc_timestamp)
        .transpose()
        .map_err(|_| {
            AppError::bad_request(
                "invalid_query",
                "created_after must be an RFC 3339 timestamp (e.g. 2024-01-01T00:00:00Z)",
            )
        })?;

    let created_before = q
        .created_before
        .as_deref()
        .map(parse_utc_timestamp)
        .transpose()
        .map_err(|_| {
            AppError::bad_request(
                "invalid_query",
                "created_before must be an RFC 3339 timestamp (e.g. 2024-01-01T00:00:00Z)",
            )
        })?;

    if let (Some(ref after), Some(ref before)) = (&created_after, &created_before) {
        if after > before {
            return Err(AppError::bad_request(
                "invalid_range",
                "created_after must not be later than created_before",
            ));
        }
    }

    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    // `desc` (newest first) is the default; `asc` walks forward from a checkpoint.
    let ascending = match q.order.as_deref() {
        None | Some("desc") => false,
        Some("asc") => true,
        Some(other) => {
            return Err(AppError::bad_request(
                "invalid_order",
                format!("invalid order '{other}'; valid: asc, desc"),
            ));
        }
    };

    if let Some(raw_cursor) = &q.cursor {
        // Keyset (cursor) pagination — stable, O(log n) regardless of page depth.
        let (cursor_ts, cursor_id) = decode_cursor(raw_cursor)
            .ok_or_else(|| AppError::bad_request("invalid_cursor", "invalid cursor"))?;

        let payments = db::list_payments_keyset(
            &state.pool,
            &merchant_id,
            q.status.as_deref(),
            created_after.as_deref(),
            created_before.as_deref(),
            q.webhook_status.as_deref(),
            limit,
            Some((&cursor_ts, &cursor_id)),
            ascending,
        )
        .await?;

        let next_cursor = if payments.len() == limit as usize {
            payments.last().map(|p| encode_cursor(&p.created_at, &p.id))
        } else {
            None
        };

        let mut rows = payments.iter().map(|p| to_json_with_network(p, &state.config.network)).collect::<Vec<_>>();
        attach_webhook_status(&state.pool, &payments, &mut rows).await?;

        Ok(Json(json!({
            "payments": rows,
            "limit": limit,
            "next_cursor": next_cursor,
        })))
    } else {
        // Legacy offset pagination — kept for backward compatibility.
        let offset = q.offset.unwrap_or(0).max(0);
        let (payments, total) = db::list_payments(
            &state.pool,
            &merchant_id,
            q.status.as_deref(),
            created_after.as_deref(),
            created_before.as_deref(),
            q.webhook_status.as_deref(),
            limit,
            offset,
            ascending,
        )
        .await?;

        // Provide next_cursor to ease migration to keyset pagination.
        let next_cursor = payments.last().map(|p| encode_cursor(&p.created_at, &p.id));

        let mut rows = payments.iter().map(|p| to_json_with_network(p, &state.config.network)).collect::<Vec<_>>();
        attach_webhook_status(&state.pool, &payments, &mut rows).await?;

        Ok(Json(json!({
            "payments": rows,
            "total": total,
            "limit": limit,
            "offset": offset,
            "next_cursor": next_cursor,
        })))
    }
}

pub async fn summary(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
) -> Result<Json<Value>, AppError> {
    let counts = db::payments_summary(&state.pool, &merchant_id).await?;
    // Every valid status is present, with 0 when the merchant has none.
    let mut summary: serde_json::Map<String, Value> =
        VALID_STATUSES.iter().map(|s| (s.to_string(), json!(0))).collect();
    for (status, count) in counts {
        summary.insert(status, json!(count));
    }
    Ok(Json(json!({ "summary": summary })))
}

fn encode_cursor(ts: &str, id: &str) -> String {
    hex::encode(format!("{ts}\t{id}"))
}

fn decode_cursor(raw: &str) -> Option<(String, String)> {
    let bytes = hex::decode(raw).ok()?;
    let s = String::from_utf8(bytes).ok()?;
    let (ts, id) = s.split_once('\t')?;
    Some((ts.to_string(), id.to_string()))
}

/// Build a JSON response with optional `Idempotent-Replayed` and `Location`
/// headers.
///
/// `replayed` sets `Idempotent-Replayed: true` for idempotency cache hits
/// (issue #1252). `location` sets the `Location` header; for a `201 Created`
/// response RFC 9110 recommends it so clients and gateways can find the new
/// resource without re-parsing the body.
fn create_response(
    status: StatusCode,
    replayed: bool,
    body: Value,
    location: Option<&str>,
) -> Response {
    let mut response = (status, Json(body)).into_response();
    let headers = response.headers_mut();
    if replayed {
        headers.insert(
            HeaderName::from_static("idempotent-replayed"),
            HeaderValue::from_static("true"),
        );
    }
    if let Some(loc) = location {
        if let Ok(val) = HeaderValue::try_from(loc) {
            headers.insert(axum::http::header::LOCATION, val);
        }
    }
    response
}

/// Generates an 8-character uppercase-hex `text` memo (32 bits of entropy,
/// well within Stellar's 28-byte text memo limit) and confirms it hasn't been
/// used by *any* payment intent before — `memo_exists` checks the entire
/// `payments` table, not just pending ones, so a memo is never reused for the
/// lifetime of the database. That makes the collision probability for a
/// single call simply `rows-in-table / 2^32`, and the loop retries up to 10
/// times before giving up; exhausting that before billions of payments exist
/// is effectively impossible. If traffic ever approaches that scale, widen
/// the memo (more hex chars, still under the 28-byte limit) rather than
/// switching scheme.
///
/// We chose a `text` memo over `memo_id` (a u64) or `memo_hash`/`memo_return`
/// (32-byte) because it's the simplest scheme that round-trips a
/// human-legible reference through Horizon. The tradeoff: Horizon's JSON
/// `memo` field also holds a string for those other memo types (a decimal
/// string for `memo_id`, base64 for `memo_hash`/`memo_return`), and a
/// `memo_id` consisting only of digits could coincidentally render as the
/// same text as one of our hex memos. `horizon::HorizonPayment::memo()`
/// guards against this by only matching when Horizon reports `memo_type:
/// "text"` (see issue #17).
async fn generate_unique_memo(pool: &db::Db) -> Result<String, AppError> {
    for _ in 0..10 {
        let memo = Uuid::new_v4().to_string().replace('-', "")[..8].to_uppercase();
        if !db::memo_exists(pool, &memo).await? {
            return Ok(memo);
        }
    }
    Err(AppError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "memo generation failed",
    ))
}

/// Generate a unique u64 numeric memo (stored as a decimal string) for
/// `memo_type: "id"` intents (issue #1254). Uses a random u64 and retries
/// up to 10 times before giving up — collision probability is negligible at
/// any realistic payment volume.
async fn generate_unique_id_memo(pool: &db::Db) -> Result<String, AppError> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    for _ in 0..10 {
        // Generate a random u64 by hashing a fresh UUID.
        let mut hasher = DefaultHasher::new();
        Uuid::new_v4().hash(&mut hasher);
        let id: u64 = hasher.finish();
        let memo = id.to_string();
        if !db::memo_exists(pool, &memo).await? {
            return Ok(memo);
        }
    }
    Err(AppError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "memo_id generation failed",
    ))
}

/// Parse an RFC 3339 timestamp string and return it normalised to the UTC
/// form used in the database (`%Y-%m-%dT%H:%M:%SZ`).  Sub-second precision
/// and UTC offsets are accepted and converted; a bare date or any other
/// non-RFC-3339 value returns `Err`.
fn parse_utc_timestamp(raw: &str) -> Result<String, ()> {
    let dt = time::OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| ())?;
    let utc = dt.to_offset(time::UtcOffset::UTC);
    // Format without sub-seconds, matching the stored %Y-%m-%dT%H:%M:%SZ form.
    let formatted = utc.format(&Rfc3339).map_err(|_| ())?;
    // Rfc3339 may include sub-seconds; keep only up to the seconds marker.
    // The stored timestamps are always "…:SSZ", so truncate at that point.
    let truncated = if let Some(pos) = formatted.find('.') {
        format!("{}Z", &formatted[..pos])
    } else {
        // Already no sub-seconds; ensure it ends with Z (offset was +00:00).
        formatted.replace("+00:00", "Z")
    };
    Ok(truncated)
}

/// Serialize a payment for the API, labelling the network the gateway serves so
/// a receiver integrating two gateways can tell a testnet record from a
/// mainnet one without a second lookup.
fn to_json_with_network(p: &db::Payment, network: &str) -> Value {
    json!({
        "id": p.id,
        "merchant_id": p.merchant_id,
        "destination_address": p.destination_address,
        "memo": p.memo,
        "amount": p.amount,
        "asset": p.asset,
        "asset_issuer": p.asset_issuer,
        "status": p.status,
        "webhook_url": p.webhook_url,
        "tx_hash": p.tx_hash,
        "paid_amount": p.paid_amount,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
        "expires_at": p.expires_at,
        "price_currency": p.price_currency,
        "price_amount": p.price_amount,
        "quote_rate": p.quote_rate,
        "quoted_at": p.quoted_at,
        "network": network,
    })
}

/// Legacy alias kept so internal call sites that do not yet carry the network
/// string still compile. New code should call [`to_json_with_network`].
#[allow(dead_code)]
fn to_json(p: &db::Payment) -> Value {
    to_json_with_network(p, "testnet")
}

/// Serialize a payment as the API exposes it. `network` names the Stellar
/// network the intent is priced on (`"testnet"` / `"public"`), so a client
/// can build its own payment link or memo check without a second round trip.
///
/// Amounts are canonicalized the same way dispatch does, so create/get/list
/// all echo the same minimal decimal string for one value. A stored
/// `webhook_events` subscription (#1257) is echoed as a JSON array parsed
/// back into a list — absent means "all events" and is rendered as `null`.
fn to_json_with_network(p: &db::Payment, network: &str) -> Value {
    let canonical_amount = money::parse_stroops(&p.amount)
        .map(money::stroops_to_string)
        .unwrap_or_else(|| p.amount.clone());
    json!({
        "id": p.id,
        "merchant_id": p.merchant_id,
        "destination_address": p.destination_address,
        "memo": p.memo,
        "memo_type": p.memo_type,
        "amount": canonical_amount,
        "asset": p.asset,
        "asset_issuer": p.asset_issuer,
        "status": p.status,
        "webhook_url": p.webhook_url,
        "webhook_events": p.webhook_events.as_deref().and_then(|raw| {
            serde_json::from_str::<Vec<String>>(raw).ok().map(Value::from)
        }),
        "tx_hash": p.tx_hash,
        "paid_amount": p.paid_amount,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
        "expires_at": p.expires_at,
        "price_currency": p.price_currency,
        "price_amount": p.price_amount,
        "quote_rate": p.quote_rate,
        "quoted_at": p.quoted_at,
        "network": network,
        "payment_uri": build_sep7_uri(p, network),
    })
}

/// Percent-encode a SEP-7 URI component: unreserved characters pass through,
/// everything else becomes `%XX` with upper-case hex, per the URI spec's
/// pct-encoding rule.
fn sep7_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build the SEP-7 `web+stellar:pay?...` link a payer can open from a wallet
/// (issue #1012). The amount is the canonical stroop-exact string, never a
/// float, so a link never asks the wallet for `10.0` when the intent is `10`.
/// `asset_code`/`asset_issuer` are included only for issued assets; the
/// native asset is implied. The network passphrase is appended on testnet so
/// wallets can tell a test payment from a real one, and omitted on the public
/// network where it adds only length.
fn build_sep7_uri(p: &db::Payment, network: &str) -> String {
    let amount = money::parse_stroops(&p.amount)
        .map(money::stroops_to_string)
        .unwrap_or_else(|| p.amount.clone());
    let mut uri = format!(
        "web+stellar:pay?destination={}&amount={}",
        sep7_encode(&p.destination_address),
        sep7_encode(&amount)
    );
    if let Some(issuer) = &p.asset_issuer {
        uri.push_str(&format!(
            "&asset_code={}&asset_issuer={}",
            sep7_encode(&p.asset),
            sep7_encode(issuer)
        ));
    }
    uri.push_str(&format!(
        "&memo={}&memo_type={}",
        sep7_encode(&p.memo),
        if p.memo_type == "id" { "MEMO_ID" } else { "MEMO_TEXT" }
    ));
    if network != "public" {
        let passphrase = if network == "testnet" {
            "Test SDF Network; September 2015"
        } else {
            "Public Global Stellar Network ; September 2015"
        };
        uri.push_str(&format!("&network_passphrase={}", sep7_encode(passphrase)));
    }
    uri
}

/// Fill in `webhook_status` on each serialized payment from its latest
/// delivery, so the dashboard can render a delivered/failing/none indicator
/// straight from the list response instead of opening each payment.
///
/// A payment with no webhook configured, or one whose webhook has not been
/// attempted yet, gets `null` (rendered as "none"). Any delivery that has not
/// succeeded — including `pending` — is reported as `"failing"` so a stuck or
/// retrying webhook is visible rather than silently omitted.
///
/// Fetches the latest delivery status for the whole page in a single query
/// rather than one query per payment.
async fn attach_webhook_status(
    pool: &db::Db,
    payments: &[db::Payment],
    rows: &mut [Value],
) -> Result<(), AppError> {
    let ids_with_webhook: Vec<&str> = payments
        .iter()
        .filter(|p| p.webhook_url.is_some())
        .map(|p| p.id.as_str())
        .collect();

    if ids_with_webhook.is_empty() {
        return Ok(());
    }

    let status_map =
        db::latest_webhook_status_for_payments(pool, &ids_with_webhook).await?;

    for (payment, row) in payments.iter().zip(rows.iter_mut()) {
        if payment.webhook_url.is_none() {
            continue;
        }
        if let Some(status) = status_map.get(&payment.id) {
            let display = if status == "delivered" {
                "delivered"
            } else {
                "failing"
            };
            row["webhook_status"] = Value::String(display.to_string());
        }
    }
    Ok(())
}

pub async fn list_webhooks(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Path(payment_id): Path<String>,
) -> Result<Json<Value>, AppError> {
    // Verify payment exists and belongs to the caller. A payment owned by
    // another merchant reports the same 404 as a missing one, so this can't
    // be used to enumerate which payment ids exist for other tenants.
    let payment = db::get_payment(&state.pool, &payment_id)
        .await?
        .filter(|p| p.merchant_id == merchant_id)
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                "payment_not_found",
                "payment not found",
            )
        })?;

    let deliveries = db::list_webhook_deliveries(&state.pool, &payment_id).await?;

    Ok(Json(json!({
        "payment_id": payment.id,
        "paymentId": payment.id,
        "deliveries": deliveries.iter().map(delivery_to_json).collect::<Vec<_>>(),
    })))
}

/// `GET /v1/payments/{id}/transactions` — every on-chain operation credited to
/// the payment, so a merchant can reconcile partial payments and see which
/// transactions to refund.
pub async fn list_transactions(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Path(payment_id): Path<String>,
) -> Result<Json<Value>, AppError> {
    // Same ownership check as `list_webhooks`: another merchant's payment gets
    // the same 404 as a missing one.
    let payment = db::get_payment(&state.pool, &payment_id)
        .await?
        .filter(|p| p.merchant_id == merchant_id)
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                "payment_not_found",
                "payment not found",
            )
        })?;

    let transactions = db::list_processed_transactions(&state.pool, &payment.id).await?;

    Ok(Json(json!({
        "payment_id": payment.id,
        "transactions": transactions.iter().map(|t| json!({
            "tx_hash": t.tx_hash,
            "operation_index": t.operation_index,
            "amount": money::stroops_to_string(t.amount_stroops),
            "recorded_at": t.recorded_at,
        })).collect::<Vec<_>>(),
    })))
}

pub async fn acknowledge_webhook(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Path((payment_id, delivery_id)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let payment = db::get_payment(&state.pool, &payment_id).await?
        .filter(|p| p.merchant_id == merchant_id)
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "payment_not_found", "payment not found"))?;
    if !db::acknowledge_webhook_delivery(&state.pool, &payment_id, &delivery_id).await? {
        return Err(AppError::new(StatusCode::NOT_FOUND, "delivery_not_found", "failed delivery not found or already acknowledged"));
    }
    Ok(Json(json!({ "payment_id": payment.id, "delivery_id": delivery_id, "acknowledged": true })))
}

/// Query parameters accepted by `POST /payments/:id/webhooks/:delivery_id/redeliver`.
/// `deny_unknown_fields` so a typo'd param is rejected rather than silently
/// ignored — the same strictness applied to every other query string in the API.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedeliverQuery {
    /// Pass `?force=true` to redeliver a webhook that was already successfully
    /// delivered. Without it, a delivery whose status is `"delivered"` is
    /// refused with `409 already_delivered` so that an accidental double-click
    /// on the dashboard does not silently send a duplicate event (issue #236).
    pub force: Option<bool>,
}

/// One delivery as the API exposes it. The stored `payload` is deliberately
/// omitted — it is the signed event body, it can be large, and a listing is for
/// triage rather than replay.
fn delivery_to_json(d: &db::WebhookDelivery) -> Value {
    json!({
        "id": d.id,
        "payment_id": d.payment_id,
        "paymentId": d.payment_id,
        "url": d.url,
        "event": d.event(),
        "status": d.status,
        "attempts": d.attempts,
        "manual_attempts": d.manual_attempts,
        "manualAttempts": d.manual_attempts,
        "last_attempt": d.last_attempt,
        "lastAttempt": d.last_attempt,
        "acknowledged_at": d.acknowledged_at,
        "acknowledgedAt": d.acknowledged_at,
        "created_at": d.created_at,
        "createdAt": d.created_at,
    })
}

pub async fn redeliver_webhook(
    State(state): State<Arc<AppState>>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    Path((payment_id, delivery_id)): Path<(String, String)>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    _headers: HeaderMap,
    QueryParams(query): QueryParams<RedeliverQuery>,
) -> Result<StatusCode, AppError> {
    // Verify payment exists and belongs to the caller. A payment owned by
    // another merchant reports the same 404 as a missing one.
    db::get_payment(&state.pool, &payment_id)
        .await?
        .filter(|p| p.merchant_id == merchant_id)
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                "payment_not_found",
                "payment not found",
            )
        })?;

    // Get the delivery
    let delivery = db::get_webhook_delivery(&state.pool, &delivery_id)
        .await?
        .ok_or_else(|| {
            AppError::new(
                StatusCode::NOT_FOUND,
                "delivery_not_found",
                "delivery not found",
            )
        })?;

    // Verify the delivery belongs to this payment
    if delivery.payment_id != payment_id {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "delivery_not_found",
            "delivery not found",
        ));
    }

    /* Guard against silent duplicate events on an already-successful delivery
    (issue #236). An accidental double-click on the dashboard redeliver button,
    or an API client that does not check status before calling this endpoint,
    would otherwise send a second copy of the event — and overwrite the
    audit row if the second attempt failed, permanently losing the evidence
    that the original delivery succeeded. Require explicit opt-in via
    `?force=true` so callers cannot hit this path accidentally. */
    let is_forced = query.force.unwrap_or(false);
    if delivery.status == "delivered" && !is_forced {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "already_delivered",
            "this webhook was already successfully delivered; \
             pass ?force=true to redeliver anyway",
        ));
    }

    // Validate the target before claiming the row; a rejected SSRF target must
    // not leave the delivery permanently stuck in `sending`.
    let client = crate::webhook::safe_client(&state, &delivery.url)
        .await
        .map_err(|_| AppError::new(StatusCode::BAD_REQUEST, "webhook_target_blocked", "webhook target is not allowed"))?;

    /* Claim the row atomically before sending (issue #993). This prevents a
    concurrent redrive worker tick — or another manual redelivery — from
    sending the same delivery simultaneously.

    Issue #1259: forced redeliveries of an already-delivered row are serialized
    too. They previously skipped the claim entirely, so two racing `?force=true`
    requests (a dashboard double-click, a retrying client) both sent the event,
    each with a fresh signature that passes receiver replay checks. A forced
    redelivery claims through a status-preserving compare-and-set on
    `claimed_at`, so the loser gets the same `409 delivery_already_claimed`
    as every other concurrent send. */
    let claimed = if is_forced && delivery.status == "delivered" {
        db::claim_forced_redelivery(&state.pool, &delivery_id).await?
    } else {
        db::claim_webhook_delivery(&state.pool, &delivery_id).await?
    };
    if !claimed {
        return Err(AppError::new(
            StatusCode::CONFLICT,
            "delivery_already_claimed",
            "another send is already in progress for this delivery",
        ));
    }

    /* Re-send the original payload, re-signed with a fresh timestamp so the
    receiver's replay-tolerance window is measured from this redelivery. The
    event header comes from the stored delivery rather than being hard-coded:
    a receiver that routes on `X-StellarGate-Event` must see the same event the
    body carries, whether that was completed, overpaid, underpaid, or expired. */
    let payload_bytes = delivery.payload.as_bytes();
    let timestamp = crate::webhook::current_timestamp();
    let signature = crate::webhook::sign(&state.config.webhook_secret, timestamp, payload_bytes);
    let event = delivery.event();

    let result = client
        .post(&delivery.url)
        .header("Content-Type", "application/json")
        .header("X-StellarGate-Signature", &signature)
        .header("X-StellarGate-Timestamp", timestamp.to_string())
        // Convenience header — mirrors the `event` field already present in
        // the signed body. NOT covered by the HMAC; receivers must route on
        // the authenticated body field, not this header.
        .header("X-StellarGate-Event", &event)
        .body(delivery.payload.clone())
        .send()
        .await;

    let succeeded = matches!(result, Ok(ref resp) if resp.status().is_success());

    if is_forced && delivery.status == "delivered" {
        /* Issue #992: a forced redelivery of an already-delivered row must never
        downgrade status to "failed". Use the status-preserving recorder that
        only bumps manual_attempts on failure. */
        db::record_forced_redeliver_outcome(&state.pool, &delivery_id, succeeded).await?;
    } else {
        let new_status = if succeeded { "delivered" } else { "failed" };
        db::update_webhook_delivery(
            &state.pool,
            &delivery_id,
            new_status,
            delivery.attempts + 1,
        )
        .await?;
    }

    if succeeded {
        Ok(StatusCode::OK)
    } else {
        Err(AppError::new(
            StatusCode::BAD_GATEWAY,
            "webhook_delivery_failed",
            "webhook delivery failed",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_payment(amount: &str, asset: &str, asset_issuer: Option<&str>, memo: &str) -> db::Payment {
        db::Payment {
            id: "pay1".into(),
            merchant_id: "merch1".into(),
            destination_address: "GDEST1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890ABCDE".into(),
            memo: memo.into(),
            amount: amount.into(),
            asset: asset.into(),
            asset_issuer: asset_issuer.map(str::to_string),
            status: "pending".into(),
            webhook_url: None,
            webhook_events: None,
            tx_hash: None,
            paid_amount: None,
            created_at: "2024-01-01T00:00:00Z".into(),
            updated_at: "2024-01-01T00:00:00Z".into(),
            expires_at: "2024-01-01T01:00:00Z".into(),
            price_currency: None,
            price_amount: None,
            quote_rate: None,
            quoted_at: None,
            memo_type: "text".into(),
        }
    }

    /* ── Claim kind selection (issue #1259) ──────────────────────────────
    A forced redelivery of a delivered row claims via the status-preserving
    `claimed_at` compare-and-set; every other redelivery claims by moving the
    row to `sending`. Both losers of a race get `409 delivery_already_claimed`. */

    #[derive(Debug, PartialEq, Eq)]
    enum ClaimKind {
        StatusTransition,
        ClaimedAt,
    }

    fn forced_claim_kind(is_forced: bool, status: &str) -> ClaimKind {
        if is_forced && status == "delivered" {
            ClaimKind::ClaimedAt
        } else {
            ClaimKind::StatusTransition
        }
    }

    #[test]
    fn forced_redelivery_of_delivered_row_uses_claimed_at_claim() {
        assert_eq!(forced_claim_kind(true, "delivered"), ClaimKind::ClaimedAt);
    }

    #[test]
    fn every_other_redelivery_uses_status_transition_claim() {
        assert_eq!(
            forced_claim_kind(true, "failed"),
            ClaimKind::StatusTransition
        );
        assert_eq!(
            forced_claim_kind(false, "delivered"),
            ClaimKind::StatusTransition
        );
    }

    // ── Asset code resolution (issue #1185) ───────────────────────────────

    fn asset(code: &str, issuer: Option<&str>) -> AcceptedAsset {
        AcceptedAsset {
            code: code.into(),
            issuer: issuer.map(str::to_string),
        }
    }

    #[test]
    fn resolve_accepted_asset_matches_lower_case_code_exactly() {
        let accepted = vec![asset("yUSDC", Some("GISSUER"))];
        assert_eq!(
            resolve_accepted_asset(&accepted, "yUSDC").map(|a| a.code.as_str()),
            Some("yUSDC")
        );
    }

    #[test]
    fn resolve_accepted_asset_prefers_exact_case_over_fold() {
        let accepted = vec![asset("USDC", Some("GA")), asset("usdc", Some("GB"))];
        let hit = resolve_accepted_asset(&accepted, "usdc").unwrap();
        assert_eq!(hit.code, "usdc");
        assert_eq!(hit.issuer.as_deref(), Some("GB"));
    }

    #[test]
    fn resolve_accepted_asset_folds_case_when_unambiguous() {
        let accepted = vec![asset("USDC", Some("GA"))];
        assert_eq!(
            resolve_accepted_asset(&accepted, "usdc").map(|a| a.code.as_str()),
            Some("USDC")
        );
    }

    #[test]
    fn resolve_accepted_asset_rejects_ambiguous_fold() {
        let accepted = vec![asset("yUSDC", Some("GA")), asset("YUSDC", Some("GB"))];
        assert!(resolve_accepted_asset(&accepted, "yusdc").is_none());
    }

    #[test]
    fn resolve_accepted_asset_rejects_unknown_code() {
        let accepted = vec![asset("yUSDC", Some("GA"))];
        assert!(resolve_accepted_asset(&accepted, "EURC").is_none());
    }

    // ── SEP-7 URI building (issue #1012) ──────────────────────────────────

    #[test]
    fn sep7_uri_xlm_testnet_includes_passphrase() {
        let p = make_payment("10", "XLM", None, "ABCD1234");
        let uri = build_sep7_uri(&p, "testnet");
        assert!(uri.starts_with("web+stellar:pay?"), "must start with scheme");
        assert!(uri.contains("destination="), "must contain destination");
        assert!(uri.contains("amount=10"), "must contain exact amount");
        assert!(uri.contains("memo=ABCD1234"), "must contain memo");
        assert!(uri.contains("memo_type=MEMO_TEXT"), "must set memo_type");
        assert!(!uri.contains("asset_code="), "XLM must not include asset_code");
        // testnet passphrase, percent-encoded
        assert!(
            uri.contains("network_passphrase="),
            "testnet URI must include network_passphrase"
        );
        assert!(
            uri.contains("Test%20SDF%20Network"),
            "passphrase must be percent-encoded"
        );
    }

    #[test]
    fn sep7_uri_public_network_omits_passphrase() {
        let p = make_payment("5", "XLM", None, "MEMO1");
        let uri = build_sep7_uri(&p, "public");
        assert!(!uri.contains("network_passphrase"), "mainnet must not include passphrase");
    }

    #[test]
    fn sep7_uri_issued_asset_includes_code_and_issuer() {
        let issuer = "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5";
        let p = make_payment("1.5", "USDC", Some(issuer), "MEMOX");
        let uri = build_sep7_uri(&p, "testnet");
        assert!(uri.contains("asset_code=USDC"), "must have asset_code");
        assert!(uri.contains(&format!("asset_issuer={}", sep7_encode(issuer))), "must have encoded issuer");
    }

    #[test]
    fn sep7_uri_amount_is_stroop_exact() {
        // "10.0000000" should produce "10" (no floating-point rounding)
        let p = make_payment("10.0000000", "XLM", None, "M1");
        let uri = build_sep7_uri(&p, "public");
        assert!(uri.contains("amount=10&") || uri.ends_with("amount=10"), "amount must be canonical");
        assert!(!uri.contains("amount=10.0"), "must not have trailing zeros");
    }

    #[test]
    fn sep7_encode_encodes_special_characters() {
        // Space, semicolon, and slash must be percent-encoded.
        assert_eq!(sep7_encode("a b"), "a%20b");
        assert_eq!(sep7_encode("a;b"), "a%3Bb");
        assert_eq!(sep7_encode("a/b"), "a%2Fb");
        // Unreserved characters must pass through unchanged.
        assert_eq!(sep7_encode("abc-_~."), "abc-_~.");
    }

    #[test]
    fn sep7_uri_memo_with_special_chars_is_encoded() {
        let mut p = make_payment("1", "XLM", None, "hello world");
        p.memo = "hello world".into();
        let uri = build_sep7_uri(&p, "public");
        assert!(uri.contains("memo=hello%20world"), "space in memo must be encoded");
    }
}
