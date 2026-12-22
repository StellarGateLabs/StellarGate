use crate::api::payments::{AppError, JsonBody};
use crate::{AppState, db};
use axum::{
    body::to_bytes,
    Json,
    extract::{ConnectInfo, Extension, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use governor::clock::{Clock, DefaultClock};
use governor::middleware::StateInformationMiddleware;
use ipnet::IpNet;
use moka::sync::Cache;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use tower_http::{
    cors::CorsLayer,
    limit::RequestBodyLimitLayer,
    request_id::{MakeRequestId, MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    set_header::SetResponseHeaderLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

mod payments;
mod webhooks;

/// Maximum byte length of a caller-supplied `X-Request-Id` we will trust.
/// Values longer than this are replaced with a generated UUID (issue #1009).
const REQUEST_ID_MAX_LEN: usize = 64;

/// A `MakeRequestId` that validates an incoming `X-Request-Id` before
/// keeping it. A well-formed value (≤ 64 characters of `[A-Za-z0-9._-]`) is
/// preserved as-is. Any other value — overlong, containing disallowed
/// characters, or absent — is replaced with a fresh UUID so audit log lines
/// are never flooded with attacker-controlled data (issue #1009).
#[derive(Clone, Default)]
struct MakeValidatedRequestId;

impl MakeRequestId for MakeValidatedRequestId {
    fn make_request_id<B>(&mut self, req: &axum::http::Request<B>) -> Option<tower_http::request_id::RequestId> {
        // Check whether the caller supplied a value that passes validation.
        if let Some(existing) = req.headers().get("x-request-id") {
            if let Ok(s) = existing.to_str() {
                if s.len() <= REQUEST_ID_MAX_LEN
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
                {
                    // Well-formed: keep it. Return None so SetRequestIdLayer
                    // leaves the existing header value in place.
                    return None;
                }
            }
            // Malformed or overlong: fall through to generate a fresh UUID.
        }
        // No value, or invalid value: generate a UUID.
        MakeRequestUuid.make_request_id(req)
    }
}

/// Reject request bodies larger than this (256 KiB) before they hit a handler.
const MAX_BODY_BYTES: usize = 256 * 1024;

/// The authenticated merchant ID injected by the auth middleware.
#[derive(Clone)]
pub struct AuthenticatedMerchant(pub String);

/// The ID of the API key that authenticated the request. Inserted by
/// `auth_middleware` alongside [`AuthenticatedMerchant`]; included in audit
/// log lines so a leaked key can be traced back to specific actions (issue
/// #1249).
#[derive(Clone)]
pub struct AuthenticatedKeyId(pub String);

/// The scope of the key that authenticated the request. Inserted by
/// `auth_middleware` alongside [`AuthenticatedMerchant`]; read by
/// `require_write_scope`.
#[derive(Clone, Copy)]
pub struct AuthenticatedKeyScope(pub db::KeyScope);

/// Maximum number of distinct IP+bucket keys tracked at once.
/// Once this is reached, moka evicts the least-recently-used entry,
/// bounding resident memory regardless of key cardinality.
const RATE_LIMITER_MAX_KEYS: u64 = 10_000;

/// How long a per-key limiter is retained after its last access.
/// Keys for IPs that go quiet are automatically reclaimed.
const RATE_LIMITER_IDLE_TTL: Duration = Duration::from_secs(60);

/// Sentinel returned by `client_ip_key` when no peer address and no trusted
/// forwarding headers are available. Every such request shares this single
/// key so a caller cannot mint arbitrarily many limiter buckets by varying a
/// header — the safe, fail-closed behaviour.
pub(crate) const CLIENT_IP_UNKNOWN: &str = "unknown";

#[derive(Clone)]
struct RateLimitState {
    requests_per_sec: u32,
    /// Bounded, TTL-evicting cache of per-(bucket, IP) rate limiters.
    ///
    /// Replaces the previous `Mutex<HashMap<...>>`:
    /// - Capacity is capped at `RATE_LIMITER_MAX_KEYS` entries (moka evicts
    ///   via a W-TinyLFU policy when the cap is hit).
    /// - Each entry expires `RATE_LIMITER_IDLE_TTL` after its last access,
    ///   so limiter state for quiet IPs is automatically reclaimed.
    /// - moka uses internal sharding, eliminating the single global lock that
    ///   the old `Mutex` imposed.
    limiters: Cache<String, Arc<governor::DefaultDirectRateLimiter<StateInformationMiddleware>>>,
    /// CIDR blocks trusted to supply `X-Forwarded-For` / `X-Real-IP`, copied
    /// from `Config` at startup so the middleware can attribute each request
    /// to the real client (issue #330).
    trusted_proxies: Vec<IpNet>,
    /// Per-bucket 429 counters shared with `GET /metrics` (issue #1253).
    metrics: crate::metrics::RateLimitMetrics,
}

const X_RATELIMIT_LIMIT: HeaderName = HeaderName::from_static("x-ratelimit-limit");
const X_RATELIMIT_REMAINING: HeaderName = HeaderName::from_static("x-ratelimit-remaining");
const X_RATELIMIT_RESET: HeaderName = HeaderName::from_static("x-ratelimit-reset");

impl RateLimitState {
    fn new(
        requests_per_sec: u32,
        trusted_proxies: Vec<IpNet>,
        metrics: crate::metrics::RateLimitMetrics,
    ) -> Self {
        let limiters = Cache::builder()
            .max_capacity(RATE_LIMITER_MAX_KEYS)
            .time_to_idle(RATE_LIMITER_IDLE_TTL)
            .build();
        Self {
            requests_per_sec: requests_per_sec.max(1),
            limiters,
            trusted_proxies,
            metrics,
        }
    }
}

/// Per-merchant limiter guarding `POST /payments/{id}/webhooks/{delivery_id}/redeliver`
/// (issue #468).
///
/// The IP-keyed `"redeliver"` bucket in [`rate_limit_middleware`] already
/// bounds this endpoint, but only per source address. A single authenticated
/// merchant issuing requests from many addresses (rotating egress IPs, a
/// pool of workers, a proxy fleet) is not bound by it at all, and could
/// otherwise drive an unbounded redelivery storm against their own webhook
/// endpoint — or, since the request is made with our outbound client, look
/// like one against a downstream receiver. Keying on [`AuthenticatedMerchant`]
/// instead closes that gap regardless of how many addresses a merchant's
/// traffic comes from.
///
/// Deliberately separate from `RateLimitState`: it runs only inside
/// `payments_authed`, after `auth_middleware` has populated the
/// [`AuthenticatedMerchant`] extension, so it can be keyed on merchant
/// identity rather than address.
#[derive(Clone)]
struct MerchantRedeliverLimitState {
    requests_per_sec: u32,
    limiters: Cache<String, Arc<governor::DefaultDirectRateLimiter>>,
    /// Per-bucket 429 counter shared with `GET /metrics` (issue #1253), keyed
    /// under the `merchant_redeliver` bucket label.
    metrics: crate::metrics::RateLimitMetrics,
}

impl MerchantRedeliverLimitState {
    fn new(requests_per_sec: u32, metrics: crate::metrics::RateLimitMetrics) -> Self {
        let limiters = Cache::builder()
            .max_capacity(RATE_LIMITER_MAX_KEYS)
            .time_to_idle(RATE_LIMITER_IDLE_TTL)
            .build();
        Self {
            requests_per_sec: requests_per_sec.max(1),
            limiters,
            metrics,
        }
    }
}

/* Every `from_fn` / `from_fn_with_state` middleware in this module uses the
`(State<_>?, extractors…, req: Request, next: Next) -> Response` shape, with
the non-generic `Next` and `axum::extract::Request` (= `Request<Body>`). That
is the form axum 0.8 requires, so none of them need changing for the upgrade
(issue #634); keep new middleware to the same shape. */

/// Rejects a redelivery request once the calling merchant has exceeded their
/// share of `RATE_LIMIT_REQUESTS_PER_SEC` on this endpoint, independent of
/// which address(es) the requests arrive from. Must run after
/// `auth_middleware` — it requires the [`AuthenticatedMerchant`] extension.
async fn merchant_redeliver_limit_middleware(
    State(limit): State<MerchantRedeliverLimitState>,
    Extension(AuthenticatedMerchant(merchant_id)): Extension<AuthenticatedMerchant>,
    req: Request,
    next: Next,
) -> axum::response::Response {
    let limiter = limit.limiters.get_with(merchant_id, || {
        Arc::new(governor::RateLimiter::direct(governor::Quota::per_second(
            NonZeroU32::new(limit.requests_per_sec)
                .expect("requests_per_sec is clamped to at least 1"),
        )))
    });

    if let Err(not_until) = limiter.check() {
        // Counted under the per-merchant redeliver bucket (issue #1253).
        limit.metrics.record_rejected("merchant_redeliver");
        let wait = not_until.wait_time_from(DefaultClock::default().now());
        let retry_after = retry_after_secs(wait);
        let quota = governor::Quota::per_second(
            NonZeroU32::new(limit.requests_per_sec).expect("clamped to at least one"),
        );
        let reset = reset_secs(quota, 0, wait);
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "rate limit exceeded",
                "code": "rate_limit_exceeded"
            })),
        )
            .into_response();
        set_rate_limit_headers(response.headers_mut(), limit.requests_per_sec, 0, reset);
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("1")),
        );
        return response;
    }

    next.run(req).await
}

pub fn router(state: Arc<AppState>) -> axum::Router {
    let cors = build_cors(&state.config);
    let rate_limit = RateLimitState::new(
        state.config.rate_limit_requests_per_sec,
        state.config.trusted_proxy_cidrs.clone(),
        state.rate_limit_metrics.clone(),
    );
    // Constructed once and shared across both the `/v1` and legacy mounts
    // (`api_v1` is called for each) so a merchant's quota is a single pool
    // regardless of which prefix they call through — matching how the IP-keyed
    // `rate_limit` bucket above is already shared across both mounts.
    let merchant_redeliver_limit = MerchantRedeliverLimitState::new(
        state.config.rate_limit_requests_per_sec,
        state.rate_limit_metrics.clone(),
    );
    let request_timeout = Duration::from_secs(state.config.request_timeout_secs);
    let hsts = hsts_value(&state.config.network);

    axum::Router::new()
        .route("/", get(root))
        .route("/health", get(health))
        .route("/ready", get(ready))
        /* Gated behind METRICS_TOKEN (issue #250) — unset by default, which
        denies every request rather than exposing auth/webhook counters
        anonymously. See `require_metrics_token`. */
        .route(
            "/metrics",
            get(metrics_handler).route_layer(middleware::from_fn_with_state(
                state.clone(),
                require_metrics_token,
            )),
        )
        /* Operator dashboard. The assets are static and carry no data, so they
        are served unauthenticated — every figure they display is fetched by
        the browser from the same authenticated endpoints a merchant would
        call directly, using an API key the operator supplies. */
        .merge(dashboard_routes())
        /* The versioned API surface, mounted twice.
        `/v1` is canonical. The same routes stay mounted unprefixed so every
        existing integrator keeps working — shipping versioning by breaking all
        current callers at once would be precisely the failure versioning
        exists to prevent (issue #121). Legacy responses carry `Deprecation`
        and `Link` headers pointing at their `/v1` equivalent, so a client can
        discover the move from a response it already parses. */
        .nest("/v1", api_v1(&state, merchant_redeliver_limit.clone()))
        .merge(api_v1(&state, merchant_redeliver_limit).layer(middleware::from_fn(mark_deprecated)))
        .fallback(not_found)
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeValidatedRequestId))
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        /* Outside the limit layer so it sees the bare 413 that tower-http
        returns for an oversized Content-Length, before any handler runs. */
        .layer(middleware::from_fn(payload_too_large_json))
        .layer(middleware::from_fn_with_state(
            rate_limit,
            rate_limit_middleware,
        ))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .layer(middleware::from_fn(request_timeout_json_body))
        .layer(cors)
        /* Baseline security headers on every response, not just the static
        dashboard assets. Every JSON response — a payment record, a freshly
        minted API key, a webhook URL — was previously sent with no headers
        at all, leaving it MIME-sniffable, cacheable, and free to leak ids
        through referrers. Applied outermost so they also cover responses the
        inner layers generate (rate-limit 429s, timeout 408s, and the router's
        404/405 fallbacks).
        `nosniff` and `referrer-policy` override any inner value because a
        stricter setting elsewhere is never correct (payment ids travel in
        URLs). `cache-control` is `if_not_present` so a handler that
        legitimately opts in to caching is not blindly clobbered, while the
        API endpoints — which return a plaintext key once, or payment detail —
        get `no-store` by default. Only `Strict-Transport-Security` is
        conditional: TLS is terminated at Caddy and the app cannot assert HSTS
        with any confidence on a testnet where that termination is absent.
        The dashboard's Content-Security-Policy is left untouched. */
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::HeaderName::from_static("strict-transport-security"),
            hsts,
        ))
        .with_state(state)
}

/// Dashboard asset routes, gzip/brotli compressed (#802). `Vary:
/// Accept-Encoding` is set by `dashboard_asset` so caches key on encoding.
fn dashboard_routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/dashboard/admin", get(dashboard_admin_html))
        .route("/dashboard/admin.js", get(dashboard_admin_js))
        .route("/dashboard/manifest.webmanifest", get(dashboard_manifest))
        .route("/dashboard/icon.svg", get(dashboard_icon_svg))
        .route("/dashboard/icon-192.png", get(dashboard_icon_192))
        .route("/dashboard/icon-512.png", get(dashboard_icon_512))
        .route("/dashboard", get(dashboard_html))
        .route("/manifest.webmanifest", get(dashboard_manifest))
        .route("/icon.svg", get(dashboard_icon_svg))
        .route("/dashboard/app.css", get(dashboard_css))
        .route("/dashboard/app.js", get(dashboard_js))
        .route("/dashboard/favicon.svg", get(dashboard_favicon))
        .route("/dashboard/i18n.js", get(dashboard_i18n))
        .route("/dashboard/format.js", get(dashboard_format_js))
        /* The dashboard is split into DOM-free modules so their logic can be
        unit tested with `node --test` (issue #723). Each is still an
        individually allow-listed route: an unknown file under
        /dashboard/ falls through to the JSON 404 and is never read from
        disk, so nothing under static/ is exposed by accident. */
        .route("/dashboard/session.js", get(dashboard_session_js))
        .route("/dashboard/prefs.js", get(dashboard_prefs_js))
        .route("/dashboard/sort.js", get(dashboard_sort_js))
        .route("/dashboard/svg.js", get(dashboard_svg_js))
        .route("/dashboard/state.js", get(dashboard_state_js))
        .route("/dashboard/keys.js", get(dashboard_keys_js))
        .route("/dashboard/vendor/qrcode.js", get(dashboard_qrcode_js))
        .route("/dashboard/theme.js", get(dashboard_theme_js))
        .route("/dashboard/prefs.js", get(dashboard_prefs_js))
        .route("/dashboard/sort.js", get(dashboard_sort_js))
        .layer(tower_http::compression::CompressionLayer::new())
}

/// The `Strict-Transport-Security` header value, or none on non-public
/// networks. TLS is terminated by the reverse proxy in front of the app, so
/// asserting HSTS is only meaningful where that termination is guaranteed to
/// exist — on a `public` network deployment. On testnet (no enforced TLS) a
/// `max-age` HSTS header would be sent to browsers over plain HTTP, where it
/// is ignored but still misleading; returning `None` lets the caller keep the
/// header absent entirely.
fn hsts_value(network: &str) -> Option<HeaderValue> {
    (network == "public").then(|| HeaderValue::from_static("max-age=63072000; includeSubDomains"))
}

/// The versioned API surface: everything that forms the public contract.
///
/// Operational endpoints (`/health`, `/ready`, `/metrics`, `/dashboard`, `/`)
/// are deliberately excluded. They are infrastructure rather than contract —
/// a probe URL that moved with every API revision would break liveness checks
/// and scrape configs for no benefit.
fn api_v1(
    state: &Arc<AppState>,
    merchant_redeliver_limit: MerchantRedeliverLimitState,
) -> axum::Router<Arc<AppState>> {
    /* Merchant provisioning and API key lifecycle. All admin-gated behind
    ADMIN_PROVISIONING_SECRET: this service has no self-service signup, and
    minting or revoking a credential is an operator action. The admin layer
    goes on each `MethodRouter` for the same reason as the merchant auth layer
    below — a 405 on a known path stays a 405 rather than becoming a 401. */
    let admin_layer = || middleware::from_fn_with_state(state.clone(), require_admin_secret);
    let auth_layer = || middleware::from_fn_with_state(state.clone(), auth_middleware);
    let write_scope = || middleware::from_fn(require_write_scope);
    let merchants = axum::Router::new()
        .route("/", post(provision_merchant).route_layer(admin_layer()))
        .route(
            "/{id}/keys",
            post(issue_api_key)
                .get(list_api_keys)
                .route_layer(admin_layer()),
        )
        .route(
            "/{id}/keys/{key_id}",
            axum::routing::delete(revoke_api_key).route_layer(admin_layer()),
        );

    /* Auth middleware on the write + list routes and the webhook listing.
    The per-payment status endpoint handles credentials itself, because it
    serves both authenticated and anonymous callers — see
    `payments::get_by_id`.

    The auth layer is attached to each `MethodRouter` rather than to the
    enclosing `Router` with `route_layer`. That distinction is what decides
    whether a wrong method on a known path answers 405 or 401 (#635): a
    `route_layer` wraps the `MethodRouter` itself, so it runs *before* axum has
    worked out that the method is not allowed and an anonymous `PUT /payments`
    gets a 401 — which tells an integrator their credentials are bad when
    really their verb is. Layering the methods instead lets axum reject the verb
    first, and the request never reaches the credential check. */
    let authed = |m: axum::routing::MethodRouter<Arc<AppState>>| {
        m.route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
    };

    /* Write routes also carry `require_write_scope`, placed below the auth
    layer so it sees the key scope. A read-only key on one of these gets 403
    before the handler runs; GET routes accept any valid key. */
    let payments_authed = axum::Router::new()
        .route(
            "/",
            authed(post(payments::create).route_layer(write_scope()).get(payments::list)),
        )
        .route("/{id}/webhooks", authed(get(payments::list_webhooks)))
        .route("/{id}/transactions", authed(get(payments::list_transactions)))
        .route("/{id}/webhooks/{delivery_id}/acknowledge", authed(post(payments::acknowledge_webhook)));

    /* Redelivery gets its own sub-router so `merchant_redeliver_limit_middleware`
    (issue #468) applies only here, not to every authenticated payments route.
    It triggers a merchant-scoped outbound request, so on top of the auth
    middleware every other route here also gets, it additionally needs a
    limiter keyed on the caller's identity rather than their address —
    layered outside-in as auth (runs first, populates the merchant identity)
    then the merchant limiter (runs second, reads it). The last `route_layer`
    added is the outermost, so auth must stay below the limiter here —
    `test_redeliver_runs_auth_before_merchant_limiter` pins this order. */
    let redeliver = axum::Router::new().route(
        "/{id}/webhooks/{delivery_id}/redeliver",
        post(payments::redeliver_webhook)
            .route_layer(middleware::from_fn_with_state(
                merchant_redeliver_limit.clone(),
                merchant_redeliver_limit_middleware,
            ))
            .route_layer(write_scope())
            .route_layer(auth_layer()),
    );

    /* Test delivery (#1048). It makes the same kind of outbound request as
    redelivery, so it gets the same credential check and the same per-merchant
    limiter, sharing that quota. Nothing is written to `webhook_deliveries`. */
    let webhooks = axum::Router::new().route(
        "/test",
        post(webhooks::send_test)
            .route_layer(middleware::from_fn_with_state(
                merchant_redeliver_limit,
                merchant_redeliver_limit_middleware,
            ))
            .route_layer(write_scope())
            .route_layer(auth_layer()),
    );

    /* The summary aggregates one merchant's payments, so it needs the same
    credential check as the list it summarises. It is layered per method for
    the same reason as `payments_authed` (#635): a `route_layer` here would run
    auth before axum rejected a wrong verb, answering 401 where 405 is correct. */
    let summary = get(payments::summary).route_layer(middleware::from_fn_with_state(
        state.clone(),
        auth_middleware,
    ));

    axum::Router::new()
        .nest("/merchants", merchants)
        /* Public, unauthenticated (issue #812). Inside `api_v1` so it is
        reachable as `/v1/network` like every other contract route. */
        .route("/network", get(network_info))
        .route("/assets", get(list_assets))
        .route("/status", get(status_info))
        .nest(
            "/payments",
            axum::Router::new()
                .merge(payments_authed)
                .merge(redeliver)
                .route("/summary", summary)
                /* `get_by_id` handles its own credential check, because it serves
                both authenticated and anonymous callers — a payer confirming their
                  own payment has no API key. See `payments::get_by_id`. */
                .route("/{id}", get(payments::get_by_id)),
        )
        // The test-delivery router lives at `/v1/webhooks/test` (issue #1144).
        .merge(webhooks)
}

async fn status_info() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}
/// Tag a response served from an unversioned path as deprecated.
///
/// `Deprecation` and `Link: rel="successor-version"` are the RFC 8594 /
/// RFC 8288 way of saying this, so a client can find the replacement in a
/// response it is already parsing rather than by reading release notes.
///
/// No `Sunset` header is emitted. That header is a commitment to a removal
/// date, and inventing one here would announce a promise nobody has made —
/// see the deprecation policy in the README.
async fn mark_deprecated(req: Request, next: Next) -> axum::response::Response {
    let successor = format!("/v1{}", req.uri().path());
    let mut res = next.run(req).await;

    let headers = res.headers_mut();
    headers.insert(
        axum::http::HeaderName::from_static("deprecation"),
        HeaderValue::from_static("true"),
    );
    if let Ok(link) = HeaderValue::from_str(&format!("<{successor}>; rel=\"successor-version\"")) {
        headers.insert(header::LINK, link);
    }
    res
}

/// Authenticates via the `Authorization: Bearer <key>` header, injecting
/// [`AuthenticatedMerchant`] into request extensions on success.
///
/// Every outcome is both logged (`source_ip` + `reason`, at a level matched
/// to severity — failures visible by default, success at `debug` to avoid
/// flooding logs) and counted in `AuthMetrics` (issue #139), so
/// credential-stuffing or a misconfigured client shows up in logs/metrics
/// instead of silently returning 401s.
async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> axum::response::Response {
    let source_ip = client_ip_key(&req, &state.config.trusted_proxy_cidrs);

    let raw_key = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string);

    let Some(key) = raw_key else {
        tracing::warn!(
            %source_ip,
            reason = "missing_key",
            "auth denied: missing or malformed Authorization header"
        );
        state.auth_metrics.record_failure_missing_key();
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid Authorization header", "code": "unauthorized" })),
        )
            .into_response();
    };

    match db::authenticate_key(&state.pool, &key).await {
        Ok(Some((merchant_id, key_id, scope))) => {
            tracing::debug!(%source_ip, %merchant_id, %key_id, "auth succeeded");
            state.auth_metrics.record_success();
            req.extensions_mut()
                .insert(AuthenticatedMerchant(merchant_id));
            req.extensions_mut().insert(AuthenticatedKeyId(key_id));
            req.extensions_mut().insert(AuthenticatedKeyScope(scope));
            next.run(req).await
        }
        Ok(None) => {
            tracing::warn!(
                %source_ip,
                reason = "invalid_key",
                "auth denied: API key did not match any merchant"
            );
            state.auth_metrics.record_failure_invalid_key();
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid API key", "code": "unauthorized" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(%source_ip, error = %e, "auth errored: merchant key lookup failed");
            state.auth_metrics.record_failure_internal_error();
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "internal server error", "code": "internal_error" })),
            )
                .into_response()
        }
    }
}

/// The operator a request authenticated as, set by `require_admin_secret` and
/// read by the admin handlers so audit logs name the person, not a shared role.
#[derive(Clone)]
struct AdminActor(String);

/// The `actor` recorded in audit logs for an admin request.
fn admin_actor(req: &Request) -> String {
    req.extensions()
        .get::<AdminActor>()
        .map_or_else(|| "unknown".to_string(), |a| a.0.clone())
}

/// Guards the admin routes with an operator credential sent via the
/// `X-Admin-Secret` header. The value may be a named `ADMIN_TOKENS` entry
/// (its name becomes the audit `actor`) or the legacy shared
/// `ADMIN_PROVISIONING_SECRET` (actor `admin`). With neither configured,
/// provisioning is disabled rather than left open.
async fn require_admin_secret(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> axum::response::Response {
    let configured = &state.config.admin_provisioning_secret;
    let tokens = &state.config.admin_tokens;

    // No credential configured at all means provisioning is disabled — reject
    // immediately without touching any caller-supplied value (issue #244).
    if configured.is_empty() && tokens.is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "merchant provisioning is disabled", "code": "provisioning_disabled" })),
        )
            .into_response();
    }

    // Reject a missing or non-UTF-8 header before any comparison.
    let Some(provided) = req
        .headers()
        .get("x-admin-secret")
        .and_then(|v| v.to_str().ok())
    else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid admin secret", "code": "unauthorized" })),
        )
            .into_response();
    };

    // Compare SHA-256 digests in constant time (issue #244).
    //
    // `str` equality short-circuits on the first differing byte, leaking a
    // prefix-match oracle. Hashing both sides with SHA-256 normalises them to
    // fixed-length byte arrays; `==` on `[u8; 32]` uses a fixed-time
    // comparison in the standard library, removing the oracle. Salting is
    // unnecessary here — we are comparing a caller-supplied value against a
    // configured secret, not storing a password. Named tokens are stored as
    // digests already, so the caller's digest is matched against each of them.
    use sha2::{Digest, Sha256};
    let provided_digest = Sha256::digest(provided.as_bytes());

    let matches = provided_digest
        .iter()
        .zip(configured_digest.iter())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0;
    if !matches {
        tracing::warn!("admin authentication failed");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid admin secret", "code": "unauthorized" })),
        )
            .into_response();
    };

    req.extensions_mut().insert(AdminActor(actor));
    next.run(req).await
}

/// Guards `GET /metrics` with a shared bearer token sent via the standard
/// `Authorization: Bearer <token>` header (the form Prometheus's own
/// `authorization` scrape config emits, so no custom scrape-config surgery is
/// needed). An unset `METRICS_TOKEN` disables the endpoint entirely rather
/// than leaving the auth/webhook counters it exposes open to anonymous
/// callers (issue #250).
async fn require_metrics_token(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> axum::response::Response {
    let configured = &state.config.metrics_token;

    // An empty configured token means scraping is disabled — reject
    // immediately without touching any caller-supplied value, mirroring
    // `require_admin_secret`.
    if configured.is_empty() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid metrics token", "code": "unauthorized" })),
        )
            .into_response();
    }

    // Reject a missing or malformed Authorization header before any comparison.
    let Some(provided) = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        tracing::warn!("metrics authentication failed: missing bearer token");
        state.auth_metrics.record_failure_metrics_token();
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid metrics token", "code": "unauthorized" })),
        )
            .into_response();
    };

    // Compare SHA-256 digests without an early exit — see `require_admin_secret`
    // for the rationale (issue #244). Folding every byte difference keeps the
    // comparison time independent of where the digests first differ.
    use sha2::{Digest, Sha256};
    let provided_digest = Sha256::digest(provided.as_bytes());
    let configured_digest = Sha256::digest(configured.as_bytes());

    let matches = provided_digest
        .iter()
        .zip(configured_digest.iter())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0;
    if !matches {
        tracing::warn!("metrics authentication failed: invalid token");
        state.auth_metrics.record_failure_metrics_token();
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid metrics token", "code": "unauthorized" })),
        )
            .into_response();
    }

    next.run(req).await
}

/// Gives a `408` produced by `TimeoutLayer` the standard JSON error envelope.
///
/// `TimeoutLayer::with_status_code` only sets the status, so clients that parse
/// every non-2xx body as `{"error", "code"}` get an empty body (issue #1207).
/// Must sit outside `TimeoutLayer` so it sees the timeout response it rewrites.
async fn request_timeout_json_body(req: Request, next: Next) -> axum::response::Response {
    let mut res = next.run(req).await;
    if res.status() != StatusCode::REQUEST_TIMEOUT {
        return res;
    }
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    *res.body_mut() = axum::body::Body::from(
        json!({ "error": "request timed out", "code": "request_timeout" }).to_string(),
    );
    res
}

/// `POST /merchants` — provision a new merchant and return its API key once.
/// Requires the `X-Admin-Secret` header (see `require_admin_secret`).
async fn provision_merchant(
    State(state): State<Arc<AppState>>,
    req_parts: Request,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let source_ip = client_ip_key(&req_parts, &state.config.trusted_proxy_cidrs);
    let request_id = request_id(req_parts.headers());
    let actor = admin_actor(&req_parts);

    let merchant_id = uuid::Uuid::new_v4().to_string();
    let (raw_key, prefix) = db::generate_api_key();

    let key_id = db::create_merchant(&state.pool, &merchant_id, &raw_key, &prefix)
        .await
        .map_err(|e| {
            // Issue #125: swallowing this left an operator with a 500 and no
            // way to tell a disk error from a UNIQUE collision.
            tracing::error!(error = %e, "failed to provision merchant");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "internal server error", "code": "internal_error" })),
            )
        })?;

    tracing::info!(
        audit = true,
        action = "merchant.provision",
        actor = %actor,
        outcome = "created",
        %merchant_id,
        %key_id,
        %source_ip,
        %request_id,
        "merchant provisioned"
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "merchant_id": merchant_id,
            "api_key": raw_key,
            "key_id": key_id,
        })),
    ))
}

/// `POST /merchants/:id/keys` — issue an additional API key.
///
/// Rotation is issue-then-revoke rather than replace-in-place: the new key is
/// live immediately while the old one keeps working, so a merchant can deploy
/// the new credential before retiring the old one and never has a window with
/// no valid key. Admin-gated, like provisioning.
async fn issue_api_key(
    State(state): State<Arc<AppState>>,
    Path(merchant_id): Path<String>,
    req: Request,
) -> Result<impl IntoResponse, AppError> {
    if !db::merchant_exists(&state.pool, &merchant_id).await? {
        return Err(AppError::not_found(
            "merchant_not_found",
            "merchant not found",
        ));
    }

    let actor = admin_actor(&req);
    let content_type = req.headers().get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()).unwrap_or("");
    /* Optional Idempotency-Key, scoped per merchant. An empty value is absent. */
    let idempotency_key = req
        .headers()
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned);
    let bytes = to_bytes(req.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| AppError::bad_request("invalid_request", "invalid request body"))?;
    let body = if bytes.is_empty() {
        IssueKeyRequest::default()
    } else {
        if !content_type.starts_with("application/json") {
            return Err(AppError::unsupported_media_type(
                "unsupported_media_type",
                "Content-Type must be application/json",
            ));
        }
        serde_json::from_slice::<IssueKeyRequest>(&bytes)
            .map_err(|_| AppError::bad_request("invalid_request", "invalid request body"))?
    };
    let label = body.label;
    if let Some(l) = &label
        && l.len() > 100
    {
        return Err(AppError::bad_request(
            "invalid_label",
            "label exceeds max length of 100 characters",
        ));
    }

    // Optional RFC 3339 expiry. Parsed here so a malformed or already-past
    // value is rejected up front rather than silently minting a dead key.
    let expires_at = match body.expires_at.as_deref() {
        None => None,
        Some(raw) => {
            let parsed = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
                .map_err(|_| {
                    AppError::bad_request(
                        "invalid_expires_at",
                        "expires_at must be an RFC 3339 timestamp",
                    )
                })?;
            if parsed <= time::OffsetDateTime::now_utc() {
                return Err(AppError::bad_request(
                    "invalid_expires_at",
                    "expires_at must be in the future",
                ));
            }
            Some(parsed.unix_timestamp())
        }
    };

    let (raw_key, prefix) = db::generate_api_key();
    let key_id = db::create_api_key(
        &state.pool,
        &merchant_id,
        &raw_key,
        &prefix,
        label.as_deref(),
        expires_at,
    )
    .await?;

    tracing::info!(
        audit = true,
        action = "api_key.issue",
        actor = %actor,
        outcome = "issued",
        %merchant_id,
        %key_id,
        "api key issue replayed by idempotency key"
    );

    Ok((
        StatusCode::OK,
        Json(json!({
            "key_id": info.id,
            "prefix": info.prefix,
            "label": info.label,
            "scope": info.scope.as_str(),
            "replayed": true,
            "revoke_if_secret_not_received": true,
        })),
    ))
}

/// `GET /merchants/:id/keys` — list a merchant's keys.
///
/// Returns metadata only. The secret is unrecoverable by design, so this can
/// never leak a usable credential; `prefix` exists so an operator can identify
/// which key to revoke.
async fn list_api_keys(
    State(state): State<Arc<AppState>>,
    Path(merchant_id): Path<String>,
) -> Result<Json<Value>, AppError> {
    if !db::merchant_exists(&state.pool, &merchant_id).await? {
        return Err(AppError::not_found(
            "merchant_not_found",
            "merchant not found",
        ));
    }

    let keys = db::list_api_keys(&state.pool, &merchant_id).await?;
    Ok(Json(json!({
        "merchant_id": merchant_id,
        "keys": keys.iter().map(|k| json!({
            "key_id": k.id,
            "prefix": k.prefix,
            "label": k.label,
            "scope": k.scope.as_str(),
            "created_at": k.created_at,
            "last_used_at": k.last_used_at,
            "revoked_at": k.revoked_at,
            "expires_at": k.expires_at,
            "expired": k.expired,
            "active": k.revoked_at.is_none() && !k.expired,
        })).collect::<Vec<_>>(),
    })))
}

/// `DELETE /merchants/:id/keys/:key_id` — revoke a key immediately.
///
/// Refuses to revoke a merchant's last active key. Doing so would lock them
/// out of an API that has no self-service recovery, turning a routine
/// revocation into an incident; issue a replacement first.
async fn revoke_api_key(
    State(state): State<Arc<AppState>>,
    Path((merchant_id, key_id)): Path<(String, String)>,
    req_parts: axum::extract::Request,
) -> Result<impl IntoResponse, AppError> {
    // Extract the source IP for audit logging before we consume req_parts.
    let source_ip = client_ip_key(&req_parts, &state.config.trusted_proxy_cidrs);
    let request_id = req_parts
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    let actor = admin_actor(&req_parts);

    if !db::merchant_exists(&state.pool, &merchant_id).await? {
        return Err(AppError::not_found(
            "merchant_not_found",
            "merchant not found",
        ));
    }

    // The guard against revoking the last active key is now enforced atomically
    // inside the UPDATE via a subquery (issue #247). The previous
    // check-then-act split (count_active_api_keys → revoke_api_key) could be
    // bypassed by two concurrent revocations of a merchant's two remaining
    // keys: both would read a count of 2, both pass the guard, and both
    // succeed, locking the merchant out. RevokeKeyOutcome::LastActiveKey is
    // returned when the atomic guard fires.
    match db::revoke_api_key(&state.pool, &merchant_id, &key_id).await? {
        db::RevokeKeyOutcome::Revoked { revoked_at } => {
            tracing::warn!(
                audit = true,
                action = "api_key.revoke",
                actor = %actor,
                outcome = "revoked",
                %merchant_id,
                %key_id,
                source_ip = %source_ip,
                request_id = %request_id,
                "api key revoked"
            );
            Ok((
                StatusCode::OK,
                Json(json!({ "key_id": key_id, "revoked": true, "revoked_at": revoked_at })),
            ))
        }
        // Idempotent: a retry after a network error reports the original revocation.
        db::RevokeKeyOutcome::AlreadyRevoked { revoked_at } => Ok((
            StatusCode::OK,
            Json(json!({ "key_id": key_id, "revoked": true, "revoked_at": revoked_at })),
        )),
        db::RevokeKeyOutcome::LastActiveKey => Err(AppError::conflict(
            "last_active_key",
            "cannot revoke a merchant's only active key — issue a replacement first",
        )),
        db::RevokeKeyOutcome::NotFound => Err(AppError::not_found(
            "key_not_found",
            "no active key with that id for this merchant",
        )),
    }
}

#[derive(serde::Deserialize, Default)]
struct IssueKeyRequest {
    label: Option<String>,
    /// Optional RFC 3339 instant after which the key is rejected.
    expires_at: Option<String>,
}

async fn dashboard_manifest(headers: HeaderMap) -> impl IntoResponse {
    dashboard_asset(
        include_str!("../../static/manifest.webmanifest"),
        "application/manifest+json",
        &headers,
    )
}

async fn dashboard_icon_svg(headers: HeaderMap) -> impl IntoResponse {
    dashboard_asset(include_str!("../../static/icon.svg"), "image/svg+xml", &headers)
}

async fn dashboard_icon_192(_headers: HeaderMap) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        include_bytes!("../../static/icon-192.png").as_slice(),
    )
}

async fn dashboard_icon_512(_headers: HeaderMap) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        include_bytes!("../../static/icon-512.png").as_slice(),
    )
}

async fn rate_limit_middleware(
    State(rate_limit): State<RateLimitState>,
    req: Request,
    next: Next,
) -> axum::response::Response {
    if let Some(bucket) = rate_limited_bucket(&req) {
        let key = rate_limit_key(bucket, &req, &rate_limit.trusted_proxies);
        let base_rps = rate_limit.requests_per_sec;
        let effective_rps = base_rps
            .saturating_mul(bucket_rate_multiplier(bucket))
            .max(1);
        /* `get_with` clones the `Arc` out of the cache rather than handing back a
        guard, so nothing borrowed from the cache is held across the `.await`
        below. */
        let limiter = rate_limit.limiters.get_with(key, || {
            Arc::new(
                governor::RateLimiter::direct(governor::Quota::per_second(
                    NonZeroU32::new(effective_rps).expect("effective_rps is clamped to at least 1"),
                ))
                .with_middleware::<StateInformationMiddleware>(),
            )
        });

        match limiter.check() {
            Ok(snapshot) => {
                let remaining = snapshot.remaining_burst_capacity();
                let reset = reset_secs(snapshot.quota(), remaining, Duration::ZERO);
                let mut response = next.run(req).await;
                set_rate_limit_headers(response.headers_mut(), effective_rps, remaining, reset);
                return response;
            }
            Err(not_until) => {
                /* Count the rejection under its bucket (issue #1253): a 429
                outside the logs is invisible to operators and alerting. */
                rate_limit.metrics.record_rejected(bucket);
                let wait = not_until.wait_time_from(DefaultClock::default().now());
                let retry_after = retry_after_secs(wait);
                let reset = reset_secs(not_until.quota(), 0, wait);
                let mut response = (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({
                        "error": "rate limit exceeded",
                        "code": "rate_limit_exceeded"
                    })),
                )
                    .into_response();
                let headers = response.headers_mut();
                if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                    headers.insert(header::RETRY_AFTER, value);
                }
                set_rate_limit_headers(headers, effective_rps, 0, reset);
                return response;
            }
        }
    }

    next.run(req).await
}

/// Convert a governor wait duration to a `Retry-After` value in whole seconds,
/// rounded up with a floor of 1.
///
/// `Retry-After` is an integer number of seconds per RFC 9110. Rounding up
/// rather than truncating means a client that obeys the header never retries
/// into another immediate rejection. The floor of 1 means a near-zero wait
/// (sub-millisecond replenish) still tells the client to pause rather than
/// retry immediately.
pub(crate) fn retry_after_secs(wait: Duration) -> u64 {
    let secs = wait.as_secs_f64().ceil() as u64;
    secs.max(1)
}

/// Compute seconds until a rate-limit bucket is back to full capacity.
///
/// `Reset` is time-to-full, not time-to-one-cell (`Retry-After`). A client
/// that uses `Reset` to know when it can burst again needs the full replenish
/// window, not just the next single-cell wait.
///
/// - `quota`     — the bucket's replenishment policy.
/// - `remaining` — cells currently available (0 = drained).
/// - `next_wait` — time until the next single cell is available (from governor's
///   `not_until.wait_time_from(...)`).
///
/// Formula: `max(cells_missing × period_per_cell, next_wait)`, rounded up.
/// Returns 0 when the bucket is already full (`remaining == burst`).
pub(crate) fn reset_secs(quota: governor::Quota, remaining: u32, next_wait: Duration) -> u64 {
    let missing = quota.burst_size().get().saturating_sub(remaining);
    let refill = quota.replenish_interval().saturating_mul(missing);
    // `next_wait` already covers the first missing cell on the throttled
    // path, so it replaces one interval rather than adding to the total.
    let total = refill.max(next_wait);
    total.as_secs_f64().ceil() as u64
}

fn set_rate_limit_headers(headers: &mut HeaderMap, limit: u32, remaining: u32, reset: u64) {
    for (name, value) in [
        (X_RATELIMIT_LIMIT, limit as u64),
        (X_RATELIMIT_REMAINING, remaining as u64),
        (X_RATELIMIT_RESET, reset),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value.to_string()) {
            headers.insert(name, value);
        }
    }
}

/// Identifies which rate-limit bucket a request falls into, or `None` for
/// probe/operational endpoints that are exempt from rate limiting.
///
/// `None` means the request is completely outside the rate limiter — not even
/// the generous "default" bucket. `/health` and `/ready` are
/// cheap, come from a trusted orchestrator rather than the public internet,
/// and their whole purpose is to stay answerable when the system is under
/// stress. Sharing a bucket with merchant traffic would mean a load spike that
/// trips the limiter could also turn an orchestrator's own liveness probe into
/// a `429`.
///
/// Every request is assigned a bucket so all routes are protected by default.
/// Write and sensitive routes use named buckets that receive the base quota
/// (`requests_per_sec × 1`). Read-only routes fall into the `"default"` bucket
/// which receives a more generous quota (`requests_per_sec × 5`) to avoid
/// throttling normal polling.
///
/// Redelivery is bucketed by shape rather than by path: the URL carries a
/// payment and delivery id, and keying on those would let every id mint its
/// own limiter entry — both an unbounded map and a trivially bypassed limit.
fn rate_limited_bucket(req: &Request) -> Option<&'static str> {
    let path = req.uri().path();

    // Probe/operational endpoints are exempt from rate limiting entirely.
    // These are cheap infrastructure requests that must remain answerable
    // even when the service is under load.
    if req.method() == axum::http::Method::GET {
        match path {
            "/health" | "/ready" => return None,
            // v1-prefixed operational paths are also exempt.
            "/v1/health" | "/v1/ready" => return None,
            _ => {}
        }
    }

    if req.method() == axum::http::Method::POST {
        return match path {
            "/payments" | "/v1/payments" => Some("payments"),
            "/merchants" | "/v1/merchants" => Some("merchants"),
            _ if (path.starts_with("/payments/") || path.starts_with("/v1/payments/"))
                && path.ends_with("/redeliver") =>
            {
                Some("redeliver")
            }
            // Key issuance: POST /merchants/:id/keys — credential lifecycle
            // belongs in the "merchants" write bucket, not the default read
            // bucket that gives it 5× the quota (issue #243).
            _ if path.starts_with("/merchants/") || path.starts_with("/v1/merchants/") => {
                Some("merchants")
            }
            _ => Some("default"),
        };
    }
    // DELETE is a write/destructive operation. Key revocation
    // (DELETE /merchants/:id/keys/:key_id) must be treated as a write like
    // POST /merchants, not as cheap read-only traffic (issue #243).
    if req.method() == axum::http::Method::DELETE
        && (path.starts_with("/merchants/") || path.starts_with("/v1/merchants/"))
        && path.contains("/keys/")
    {
        return Some("merchants");
    }
    // All other non-POST requests (GET, etc.) fall into the default bucket so
    // that payment enumeration and webhook listing are covered by a baseline
    // limit.
    Some("default")
}

/// Returns the rate multiplier for a bucket.
///
/// Write/sensitive buckets get the base rate (× 1). Read-only traffic gets a
/// higher allowance (× 5) so normal API consumers aren't throttled by polling.
fn bucket_rate_multiplier(bucket: &str) -> u32 {
    match bucket {
        "payments" | "merchants" | "redeliver" => 1,
        _ => 5,
    }
}

/// Keyed by bucket + client so each bucket is rate-limited independently —
/// provisioning a merchant should never eat into a client's payment quota (or
/// vice versa).
fn rate_limit_key(bucket: &str, req: &Request, trusted_proxies: &[IpNet]) -> String {
    format!("{bucket}:{}", client_ip_key(req, trusted_proxies))
}

/// Resolve the client IP used for rate-limit bucketing and auth-log source
/// attribution.
///
/// `X-Forwarded-For` and `X-Real-IP` are client-supplied, so they are honoured
/// ONLY when the socket peer is a configured trusted proxy
/// (`TRUSTED_PROXY_CIDRS`). In every other case the peer's own address is used
/// and the headers are ignored entirely:
///
/// - Untrusted peer (or no trusted proxies configured): the peer address wins,
///   so a caller cannot rotate a header per request to evade rate limiting or
///   poison the auth logs.
/// - Trusted peer: the rightmost `X-Forwarded-For` hop that is not itself a
///   trusted proxy is taken as the client, falling back to `X-Real-IP` and
///   then the peer address. This preserves per-client attribution behind a
///   reverse proxy without letting the proxy chain be forged.
/// - No peer address available: fail closed to a single shared key
///   ([`CLIENT_IP_UNKNOWN`]) with a one-time warning, regardless of headers.
fn client_ip_key(req: &Request, trusted_proxies: &[IpNet]) -> String {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| *addr);
    client_ip_key_from_parts(peer, req.headers(), trusted_proxies)
}

/// The part of [`client_ip_key`] that doesn't need a whole [`Request`] —
/// split out so handlers that only have a [`ConnectInfo`] extractor and a
/// [`HeaderMap`] (rather than the raw request) can compute the same
/// attributed source IP for audit logging (issue #305).
pub(crate) fn client_ip_key_from_parts(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[IpNet],
) -> String {
    let Some(addr) = peer else {
        warn_missing_connect_info_once();
        return CLIENT_IP_UNKNOWN.to_string();
    };

    let peer_ip = addr.ip();

    // Untrusted peer: the forwarding headers are ignored entirely.
    if !trusted_proxies.iter().any(|net| net.contains(&peer_ip)) {
        return peer_ip.to_string();
    }

    // Trusted peer: walk X-Forwarded-For from the rightmost hop, skipping hops
    // that are themselves trusted proxies, and take the first remaining value.
    if let Some(value) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        for hop in value.split(',').map(str::trim).rev() {
            if hop.is_empty() {
                continue;
            }
            match hop.parse::<IpAddr>() {
                // A hop that is itself a trusted proxy was added by a proxy we
                // trust — keep walking left toward the real client.
                Ok(ip) if trusted_proxies.iter().any(|net| net.contains(&ip)) => continue,
                // First hop that is not a trusted proxy: this is the client.
                Ok(ip) => return ip.to_string(),
                // Unparseable value: cannot be a trusted proxy, so treat it as
                // the client rather than guessing.
                Err(_) => return hop.to_string(),
            }
        }
    }

    // No X-Forwarded-For, or every hop was a trusted proxy: fall back to the
    // single-value X-Real-IP header, also gated on the trusted peer.
    if let Some(value) = headers.get("x-real-ip").and_then(|v| v.to_str().ok())
        && let Ok(ip) = value.trim().parse::<IpAddr>()
        && !trusted_proxies.iter().any(|net| net.contains(&ip))
    {
        return ip.to_string();
    }

    peer_ip.to_string()
}

/// Extracts `X-Request-Id`, set on every request by `SetRequestIdLayer`
/// before it reaches a handler. Falls back to `"-"` for the (untestable in
/// production, but real in unit tests that call a handler directly) case
/// where the layer didn't run.
pub(crate) fn request_id(headers: &HeaderMap) -> String {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string()
}

/// Warn once (per process) when a request has no peer address, i.e. the router
/// is being served without `into_make_service_with_connect_info`. From then on
/// every such request shares a single fail-closed client key, so an operator
/// embedding the router sees exactly one warning instead of one per request.
fn warn_missing_connect_info_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "no ConnectInfo peer address on request: forwarding headers are ignored and all \
             such requests share one client key. Serve the router with \
             into_make_service_with_connect_info to restore per-client attribution."
        );
    });
}

fn build_cors(cfg: &crate::config::Config) -> CorsLayer {
    use axum::http::HeaderName;
    use tower_http::cors::AllowOrigin;

    let origins = &cfg.cors_allowed_origins;

    if origins.is_empty() {
        if cfg.network == "public" {
            tracing::error!(
                "CORS_ALLOWED_ORIGINS is not set on a public-network deployment. \
                 Denying all origins by default."
            );
            return CorsLayer::new();
        }
        tracing::warn!(
            "CORS_ALLOWED_ORIGINS is not set on a testnet deployment. \
             Falling back to permissive CORS for development and test environments."
        );
        return CorsLayer::permissive();
    }

    let allow_origins: Vec<axum::http::HeaderValue> = origins
        .iter()
        .map(|o| {
            o.parse().unwrap_or_else(|e| {
                // Origins are validated in Config::from_env, so this branch is
                // unreachable in production. Treat it as a programming error.
                panic!("BUG: unparseable CORS origin {o:?} reached build_cors: {e}")
            })
        })
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(allow_origins))
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::DELETE,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("content-type"),
            HeaderName::from_static("authorization"),
            HeaderName::from_static("idempotency-key"),
            HeaderName::from_static("x-admin-secret"),
        ])
        .expose_headers([
            HeaderName::from_static("x-request-id"),
            HeaderName::from_static("deprecation"),
            HeaderName::from_static("link"),
            HeaderName::from_static("idempotent-replayed"),
            header::RETRY_AFTER,
            X_RATELIMIT_LIMIT,
            X_RATELIMIT_REMAINING,
            X_RATELIMIT_RESET,
        ])
}

/// Service root.
///
/// A browser gets sent to the dashboard; anything else gets the version string.
/// Hosting platforms hand you the root URL ("open in browser"), so a bare line
/// of text there reads as "nothing is running" and gives no hint that a UI
/// exists one path away.
///
/// The split is on `Accept`, not User-Agent: `fetch()` and `curl` send `*/*`
/// and keep the plaintext response, so the dashboard's own version lookup and
/// any uptime check are unaffected.
async fn root(headers: axum::http::HeaderMap) -> impl IntoResponse {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));

    if wants_html {
        axum::response::Redirect::temporary("/dashboard").into_response()
    } else {
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            concat!("StellarGate API v", env!("CARGO_PKG_VERSION")),
        )
            .into_response()
    }
}

async fn health() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

/// Readiness probe — returns 200 only when both the database AND Horizon are
/// reachable. A pod that cannot reach Horizon cannot detect on-chain payments;
/// routing traffic to it is worse than routing it elsewhere (issue #172).
///
/// Uses a 3-second timeout on the Horizon check so a slow node never hangs
/// the probe. The check is skipped when no gateway is configured
/// (STELLAR_GATEWAY_PUBLIC=UNCONFIGURED) since without a gateway there is no
/// on-chain work to do.
async fn ready(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // 1. Database must respond.
    if db::ping(&state.pool).await.is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "reason": "database unreachable" })),
        )
            .into_response();
    }

    // 2. Horizon must respond (only when a gateway wallet is configured).
    if state.config.gateway_configured()
        && let Err(reason) = check_horizon_ready(&state).await
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "reason": reason })),
        )
            .into_response();
    }

    (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response()
}

/// Probe Horizon with a hard 3-second timeout.
/// Returns Ok(()) only when the root answers 2xx with a JSON body whose
/// `network_passphrase` matches `STELLAR_NETWORK`. Anything else (a 404 from a
/// mistyped URL, a captive portal, an auth-walled proxy, another web server)
/// means the poller would fail, so the pod must not report ready.
async fn check_horizon_ready(state: &Arc<AppState>) -> Result<(), String> {
    let url = state.config.horizon_url.trim_end_matches('/').to_string();
    let probe = async {
        let resp = state
            .http
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("Horizon unreachable: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("Horizon returned {status}"));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|_| "Horizon root did not return JSON".to_string())?;
        match body.get("network_passphrase").and_then(Value::as_str) {
            Some(p) if p == network_passphrase(&state.config.network) => Ok(()),
            Some(_) => Err("Horizon network_passphrase does not match STELLAR_NETWORK".to_string()),
            None => Err("STELLAR_HORIZON_URL is not a Horizon server".to_string()),
        }
    };
    tokio::time::timeout(Duration::from_millis(3_000), probe)
        .await
        .unwrap_or_else(|_| Err("Horizon health check timed out".to_string()))
}

/// `GET /metrics` — Prometheus-compatible plain-text metrics snapshot.
async fn metrics_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (main_bytes, wal_bytes, shm_bytes) = db::file_sizes(&state.config.database_url);
    let db_snap = crate::metrics::DbSnapshot {
        pool_size: state.pool.size(),
        pool_idle: state.pool.num_idle() as u32,
        pool_max: state.config.db_pool_max_connections,
        main_bytes,
        wal_bytes,
        shm_bytes,
    };
    let body = crate::metrics::render(
        &state.webhook_metrics,
        &state.webhook_delivery_state,
        &state.auth_metrics,
        &state.task_health,
        &state.horizon_metrics,
        &state.http_metrics,
        &state.payment_metrics,
        &state.rate_limit_metrics,
        &db_snap,
        &state.trustline_metrics,
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
}

/* The dashboard is compiled into the binary rather than read from disk, so a
deployment stays a single artifact with no asset path to configure and no way
for the two to drift apart.

Each JS module is named after the route it is served on (`static/format.js` →
`/dashboard/format.js`). That is not cosmetic: the modules import each other
with relative specifiers, which resolve both in the browser and under
`node --test` (issue #723). An absolute `/dashboard/...` specifier works in the
page and then fails to resolve in the unit-test runner, which is precisely the
browser coupling the split was meant to remove. */
const DASHBOARD_HTML: &str = include_str!("../../static/dashboard.html");
const DASHBOARD_CSS: &str = include_str!("../../static/dashboard.css");
const DASHBOARD_JS: &str = include_str!("../../static/dashboard.js");
const DASHBOARD_FORMAT_JS: &str = include_str!("../../static/format.js");
const DASHBOARD_SESSION_JS: &str = include_str!("../../static/session.js");
const DASHBOARD_PREFS_JS: &str = include_str!("../../static/prefs.js");
const DASHBOARD_SORT_JS: &str = include_str!("../../static/sort.js");
const DASHBOARD_SVG_JS: &str = include_str!("../../static/svg.js");
const DASHBOARD_STATE_JS: &str = include_str!("../../static/state.js");
const DASHBOARD_KEYS_JS: &str = include_str!("../../static/keys.js");
const DASHBOARD_QRCODE_JS: &str = include_str!("../../static/vendor/qrcode.js");
const DASHBOARD_FAVICON: &str = include_str!("../../static/favicon.svg");
const DASHBOARD_I18N_JS: &str = include_str!("../../static/i18n.js");
const DASHBOARD_THEME_JS: &str = include_str!("../../static/dashboard-theme.js");
const DASHBOARD_PREFS_JS: &str = include_str!("../../static/prefs.js");
const DASHBOARD_SORT_JS: &str = include_str!("../../static/sort.js");

/// Locks the dashboard to its own origin: no third-party script, style, frame
/// or connection. The page ships no inline script or style, so this needs no
/// `unsafe-inline` escape hatch.
const DASHBOARD_CSP: &str = "default-src 'none'; \
     script-src 'self'; \
     style-src 'self'; \
     img-src 'self'; \
     manifest-src 'self'; \
     connect-src 'self'; \
     form-action 'none'; \
     frame-ancestors 'none'; \
     base-uri 'none'; \
     require-trusted-types-for 'script'";

fn dashboard_asset(body: &'static str, content_type: &'static str, req: &HeaderMap) -> Response {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut h);
    let etag = format!("\"{:x}-{:x}\"", h.finish(), body.len());
    let mut resp = if req
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag || t.trim() == "*"))
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (
            [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
            body,
        )
            .into_response()
    };
    let h = resp.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag is ascii"));
    // no-cache: store it, but revalidate every time so updates show at once.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(DASHBOARD_CSP));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

fn network_passphrase(network: &str) -> &'static str {
    if network == "public" {
        "Public Global Stellar Network ; September 2015"
    } else {
        "Test SDF Network ; September 2015"
    }
}

async fn network_info(State(state): State<Arc<AppState>>) -> Json<Value> {
    let passphrase = network_passphrase(&state.config.network);
    Json(json!({ "network": state.config.network, "network_passphrase": passphrase }))
}

/// `GET /v1/assets` — list the asset codes and issuers this gateway accepts.
///
/// Unauthenticated, like `/network`, because it exposes nothing
/// merchant-specific. Integrators need this to build SEP-7 URIs and populate
/// checkout forms without hard-coding asset codes (issue #1011).
///
/// `receivable` reflects the gateway's trustline for each asset as of the last
/// trustline check (issue #1191). `reason` says why an asset is not receivable:
/// `no_trustline`, `unauthorized`, or `unverified` (never confirmed by a check).
async fn list_assets(State(state): State<Arc<AppState>>) -> Json<Value> {
    let tm = &state.trustline_metrics;
    let assets: Vec<Value> = state
        .config
        .accepted_assets
        .iter()
        .map(|a| {
            // Native XLM needs no trustline, so it is always receivable.
            let (receivable, reason) = if a.issuer.is_none() {
                (true, None)
            } else {
                match tm.is_missing(&a.code) {
                    Some(false) => (true, None),
                    Some(true) if tm.is_unauthorized(&a.code) == Some(true) => {
                        (false, Some("unauthorized"))
                    }
                    Some(true) => (false, Some("no_trustline")),
                    None => (false, Some("unverified")),
                }
            };
            json!({
                "code": a.code,
                "issuer": a.issuer,
                "receivable": receivable,
                "reason": reason,
            })
        })
        .collect();
    Json(json!({ "assets": assets, "network": state.config.network }))
}

async fn dashboard_i18n(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_I18N_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_html(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_HTML, "text/html; charset=utf-8", &headers)
}

async fn dashboard_css(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_CSS, "text/css; charset=utf-8", &headers)
}

async fn dashboard_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_format_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_FORMAT_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_session_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_SESSION_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_prefs_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_PREFS_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_sort_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_SORT_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_svg_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_SVG_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_state_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_STATE_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_keys_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_KEYS_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_qrcode_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_QRCODE_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_theme_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_THEME_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_prefs_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_PREFS_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_sort_js(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_SORT_JS, "text/javascript; charset=utf-8", &headers)
}

async fn dashboard_favicon(headers: HeaderMap) -> Response {
    dashboard_asset(DASHBOARD_FAVICON, "image/svg+xml", &headers)
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "not found", "code": "not_found" })),
    )
}

/// Replace tower-http's plain-text `413` (from `RequestBodyLimitLayer`) with
/// the standard `{"error", "code"}` envelope. Only the status is inspected, so
/// any other 413 would be rewritten too; no handler here returns one.
async fn payload_too_large_json(req: Request, next: Next) -> Response {
    let res = next.run(req).await;
    if res.status() != StatusCode::PAYLOAD_TOO_LARGE {
        return res;
    }
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({
            "error": "request body exceeds the maximum allowed size",
            "code": "payload_too_large",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum_test::TestServer;
    use tower_http::timeout::TimeoutLayer;

    /// Exercises the exact `TimeoutLayer` construction used in `router()`,
    /// against a router small enough to run with millisecond durations —
    /// `request_timeout_secs` itself is whole seconds, too coarse for a fast test.
    fn timeout_test_router(timeout: Duration) -> axum::Router {
        axum::Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }),
            )
            .route("/fast", get(|| async { "ok" }))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                timeout,
            ))
            .layer(middleware::from_fn(request_timeout_json_body))
    }

    #[tokio::test]
    async fn slow_handler_is_aborted_with_408() {
        let server = TestServer::try_new(timeout_test_router(Duration::from_millis(20)))
            .expect("timeout test router should build");
        let response = server.get("/slow").await;
        response.assert_status(StatusCode::REQUEST_TIMEOUT);
        response.assert_json(&json!({ "error": "request timed out", "code": "request_timeout" }));
    }

    #[tokio::test]
    async fn fast_handler_is_unaffected() {
        let server = TestServer::new(timeout_test_router(Duration::from_millis(200)));
        let response = server.get("/fast").await;
        response.assert_status_ok();
    }

    // ── client_ip_key (issue #330) ───────────────────────────────────────────

    /// Build a bare request with an optional peer IP and headers, the inputs
    /// `client_ip_key` actually reads (extensions + headers).
    fn req_with(peer: Option<&str>, headers: &[(&str, &str)]) -> Request<axum::body::Body> {
        let mut req = Request::builder().body(axum::body::Body::empty()).unwrap();
        if let Some(ip) = peer {
            let addr = SocketAddr::new(ip.parse().unwrap(), 0);
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        for (name, value) in headers {
            req.headers_mut().insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        req
    }

    fn cidrs(list: &[&str]) -> Vec<IpNet> {
        list.iter().map(|c| c.parse().unwrap()).collect()
    }

    /// TEST-NET-3 (RFC 5737) — documentation IPs, safe to use as fake clients.
    const PEER: &str = "203.0.113.9";
    const FAKE_CLIENT: &str = "198.51.100.7";

    #[test]
    fn untrusted_peer_ignores_spoofed_forwarding_headers() {
        let req = req_with(
            Some(PEER),
            &[
                ("x-forwarded-for", FAKE_CLIENT),
                ("x-real-ip", "198.51.100.8"),
            ],
        );
        assert_eq!(
            client_ip_key(&req, &cidrs(&["10.0.0.0/8"])),
            PEER,
            "an untrusted peer must be attributed by its own address"
        );
    }

    #[test]
    fn headers_ignored_when_no_trusted_proxies_configured() {
        // The acceptance criterion: with TRUSTED_PROXY_CIDRS unset, forwarding
        // headers are ignored regardless of ConnectInfo.
        let req = req_with(Some(PEER), &[("x-forwarded-for", FAKE_CLIENT)]);
        assert_eq!(client_ip_key(&req, &[]), PEER);
    }

    #[test]
    fn trusted_proxy_chain_takes_rightmost_non_trusted_hop() {
        // Peer is a trusted proxy; the chain was appended by trusted proxies
        // (rightmost first), so the leftmost client survives.
        let req = req_with(
            Some("10.0.0.1"),
            &[("x-forwarded-for", "198.51.100.7, 10.0.0.5, 10.0.0.1")],
        );
        assert_eq!(client_ip_key(&req, &cidrs(&["10.0.0.0/8"])), FAKE_CLIENT);
    }

    #[test]
    fn trusted_proxy_chain_of_only_trusted_hops_falls_back_to_peer() {
        let req = req_with(
            Some("10.0.0.1"),
            &[("x-forwarded-for", "10.0.0.9, 10.0.0.1")],
        );
        assert_eq!(client_ip_key(&req, &cidrs(&["10.0.0.0/8"])), "10.0.0.1");
    }

    #[test]
    fn trusted_proxy_honors_x_real_ip_when_no_forwarded_for() {
        let req = req_with(Some("10.0.0.1"), &[("x-real-ip", FAKE_CLIENT)]);
        assert_eq!(client_ip_key(&req, &cidrs(&["10.0.0.0/8"])), FAKE_CLIENT);
    }

    #[test]
    fn missing_connect_info_fails_closed_to_shared_key() {
        // Router served without connect info: headers must never be trusted,
        // and every request shares one key rather than minting per-header ones.
        let req = req_with(None, &[("x-forwarded-for", FAKE_CLIENT)]);
        assert_eq!(
            client_ip_key(&req, &cidrs(&["10.0.0.0/8"])),
            CLIENT_IP_UNKNOWN
        );
    }

    #[test]
    fn plain_peer_with_no_headers_uses_peer_address() {
        let req = req_with(Some(PEER), &[]);
        assert_eq!(client_ip_key(&req, &cidrs(&["10.0.0.0/8"])), PEER);
    }

    // ── reset_and_retry_after (issue #327) ───────────────────────────────────
    //
    // These are where the "derived, not fabricated" claim is actually pinned.
    // The integration tests cannot do it: every quota the service builds is a
    // `Quota::per_second(n)`, under which one cell replenishes in `1/n` seconds,
    // so the wait is always sub-second and `Retry-After` — an integer per
    // RFC 9110 — rounds to `1` at every configured rate. The hard-coded `1` was
    // numerically indistinguishable from the truth for every reachable
    // configuration, which is precisely why it survived review.
    //
    // A slow quota is where the two diverge, so that is what these use. They
    // also mean the derivation stays correct if the quota shape ever changes
    // (a per-minute window, a burst allowance) without anyone remembering that
    // a constant elsewhere encodes an assumption about it.

    /// A ten-minute replenish interval: the derived answer is 600, a fabricated
    /// one is 1.
    #[test]
    fn retry_after_follows_a_slow_quota_instead_of_a_constant() {
        assert_eq!(retry_after_secs(Duration::from_secs(600)), 600);
    }

    #[test]
    fn retry_after_rounds_up_rather_than_truncating() {
        // 1.4s truncated to 1 would retry into another rejection.
        assert_eq!(retry_after_secs(Duration::from_millis(1_400)), 2);
    }

    #[test]
    fn retry_after_never_tells_a_client_to_retry_immediately() {
        assert_eq!(retry_after_secs(Duration::ZERO), 1);
        assert_eq!(retry_after_secs(Duration::from_millis(1)), 1);
    }

    fn slow_quota(period: Duration, burst: u32) -> governor::Quota {
        governor::Quota::with_period(period)
            .unwrap()
            .allow_burst(NonZeroU32::new(burst).unwrap())
    }

    #[test]
    fn reset_is_zero_when_the_bucket_is_untouched() {
        let quota = slow_quota(Duration::from_secs(60), 5);
        assert_eq!(reset_secs(quota, 5, Duration::ZERO), 0);
    }

    #[test]
    fn reset_counts_every_missing_cell_not_just_the_next_one() {
        // 3 of 5 cells spent, one minute each to replenish → 180s to full.
        let quota = slow_quota(Duration::from_secs(60), 5);
        assert_eq!(reset_secs(quota, 2, Duration::ZERO), 180);
    }

    #[test]
    fn reset_on_a_drained_bucket_covers_the_whole_refill() {
        // Empty, with the next cell 60s out: still 5 × 60s to full capacity.
        let quota = slow_quota(Duration::from_secs(60), 5);
        assert_eq!(reset_secs(quota, 0, Duration::from_secs(60)), 300);
    }

    /// `Reset` is time-to-full and `Retry-After` is time-to-one-cell, so the
    /// former can never be the smaller of the two. A client that waited
    /// `Reset` and still got throttled would have no way to make progress.
    #[test]
    fn reset_is_never_shorter_than_retry_after() {
        let quota = slow_quota(Duration::from_secs(600), 1);
        let wait = Duration::from_secs(600);
        assert!(reset_secs(quota, 0, wait) >= retry_after_secs(wait));
    }

    // ── rate_limited_bucket — probe exemption ────────────────────────────────

    fn method_req(method: axum::http::Method, path: &str) -> Request<axum::body::Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    #[test]
    fn probe_endpoints_bypass_the_rate_limiter() {
        for path in ["/health", "/ready"] {
            assert_eq!(
                rate_limited_bucket(&method_req(axum::http::Method::GET, path)),
                None,
                "{path} must return None so rate_limit_middleware skips it entirely"
            );
        }
    }

    /// `/metrics` is token-guarded and rate limited, so a wrong `METRICS_TOKEN`
    /// cannot be brute-forced at line rate (issue #1156).
    #[test]
    fn metrics_is_rate_limited() {
        assert_eq!(
            rate_limited_bucket(&method_req(axum::http::Method::GET, "/metrics")),
            Some("default")
        );
    }

    /// The exemption is scoped to exactly the two probe paths — it must not
    /// widen into "every GET is exempt", which would silently undo the
    /// per-IP protection on payment enumeration and webhook listing.
    #[test]
    fn other_get_routes_still_fall_into_the_default_bucket() {
        assert_eq!(
            rate_limited_bucket(&method_req(axum::http::Method::GET, "/payments/abc")),
            Some("default")
        );
    }

    #[test]
    fn test_rate_limit_bucket_assignment_all_routes() {
        use axum::http::Method;
        let cases = [
            (Method::POST, "/payments", Some("payments")),
            (Method::POST, "/v1/payments", Some("payments")),
            (Method::POST, "/merchants", Some("merchants")),
            (Method::POST, "/v1/merchants", Some("merchants")),
            (
                Method::POST,
                "/payments/x/webhooks/y/redeliver",
                Some("redeliver"),
            ),
            (
                Method::POST,
                "/v1/payments/x/webhooks/y/redeliver",
                Some("redeliver"),
            ),
            // Key issuance: POST to /merchants/:id/keys must be in the
            // write "merchants" bucket, not the 5× read default (issue #243).
            (Method::POST, "/merchants/abc/keys", Some("merchants")),
            (Method::POST, "/v1/merchants/abc/keys", Some("merchants")),
            // Key revocation: DELETE is a destructive write, same bucket (issue #243).
            (
                Method::DELETE,
                "/merchants/abc/keys/key-id",
                Some("merchants"),
            ),
            (
                Method::DELETE,
                "/v1/merchants/abc/keys/key-id",
                Some("merchants"),
            ),
            (Method::GET, "/health", None),
        ];

        for (method, path, expected_bucket) in cases {
            let req = method_req(method.clone(), path);
            assert_eq!(
                rate_limited_bucket(&req),
                expected_bucket,
                "{method} {path}"
            );
        }
    }

    #[test]
    fn test_bucket_rate_multiplier() {
        assert_eq!(bucket_rate_multiplier("payments"), 1);
        assert_eq!(bucket_rate_multiplier("merchants"), 1);
        assert_eq!(bucket_rate_multiplier("redeliver"), 1);
        assert_eq!(bucket_rate_multiplier("default"), 5);
        assert_eq!(bucket_rate_multiplier("unknown"), 5);
    }

    // ── baseline security headers (issue #251) ──────────────────────────────

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    /// Build a full `Config` for a header test. Mostly mirrors `expiry`'s
    /// helper; the only field that varies here is `network`.
    fn header_test_config(network: &str) -> crate::config::Config {
        use crate::config::{AcceptedAsset, ListenerMode};
        crate::config::Config {
            port: 0,
            database_url: "sqlite::memory:".into(),
            network: network.into(),
            horizon_url: "https://horizon.invalid".into(),
            gateway_public: "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5".into(),
            accepted_assets: AcceptedAsset::default_list(),
            webhook_secret: "a-very-long-and-secure-webhook-signing-secret-32-chars".into(),
            webhook_retry_attempts: 1,
            webhook_retry_delay_ms: 0,
            webhook_retry_max_delay_ms: 60_000,
            allowed_webhook_schemes: vec!["https".into()],
            webhook_timeout_secs: 10,
            webhook_redrive_interval_secs: 30,
            webhook_redrive_concurrency: 4,
            webhook_redrive_max_attempts: 8,
            webhook_redrive_grace_secs: 60,
            webhook_redrive_backoff_initial_secs: 0,
            webhook_redrive_backoff_max_secs: 0,
            retention_interval_secs: 3600,
            webhook_delivery_retention_days: 30,
            idempotency_retention_days: 7,
            poll_interval_secs: 10,
            poll_max_pages_per_cycle: 50,
            payment_ttl_secs: 3600,
            fiat_rates: Vec::new(),
            rate_limit_requests_per_sec: 1000,
            webhook_emit_payment_created: false,
            db_pool_max_connections: 5,
            max_active_api_keys_per_merchant: 10,
            db_busy_timeout_ms: 5000,
            cors_allowed_origins: vec![],
            listener_mode: ListenerMode::Poll,
            webhook_allow_private_targets: false,
            admin_provisioning_secret: String::new(),
            admin_tokens: Vec::new(),
            metrics_token: String::new(),
            request_timeout_secs: 30,
            stream_idle_timeout_secs: 30,
            trusted_proxy_cidrs: vec![],
        }
    }

    /// The exact `AppState` construction `router()` expects, backed by an
    /// in-memory SQLite pool so routing — and the header layers — run for real.
    async fn header_test_state(network: &str) -> Arc<AppState> {
        header_test_state_with_config(header_test_config(network)).await
    }

    async fn header_test_state_with_config(cfg: crate::config::Config) -> Arc<AppState> {
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::from_str(&cfg.database_url)
                    .unwrap()
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        crate::db::migrate(&pool).await.unwrap();
        Arc::new(AppState {
            pool,
            config: cfg,
            http: reqwest::Client::new(),
            webhook_http: reqwest::Client::new(),
            webhook_metrics: crate::metrics::WebhookMetrics::new(),
            auth_metrics: crate::metrics::AuthMetrics::new(),
            horizon_metrics: crate::metrics::HorizonMetrics::new(),
            trustline_metrics: crate::metrics::TrustlineMetrics::new(),
            http_metrics: crate::metrics::HttpMetrics::new(),
            payment_metrics: crate::metrics::PaymentMetrics::new(),
            rate_limit_metrics: crate::metrics::RateLimitMetrics::new(),
            task_health: crate::TaskHealth::new(),
            webhook_delivery_state: crate::metrics::WebhookDeliveryState::new(),
        })
    }

    #[tokio::test]
    async fn webhook_test_endpoint_requires_credentials() {
        let state = header_test_state("testnet").await;
        let server = TestServer::new(router(state));

        let res = server
            .post("/v1/webhooks/test")
            .json(&json!({ "url": "https://example.com/hook" }))
            .await;
        res.assert_status(StatusCode::UNAUTHORIZED);
    }

    /// Representatives of the three acceptance criteria:
    /// 1. nosniff + Referrer-Policy + Cache-Control on an API response;
    /// 2. HSTS emitted only on public-network deployments;
    /// 3. the dashboard's stricter CSP preserved, not overwritten.
    #[tokio::test]
    async fn api_responses_carry_baseline_security_headers() {
        let state = header_test_state("testnet").await;
        let server = TestServer::new(router(state));

        // A representative API response: the 404 envelope is generated by the
        // router's own fallback, so it is a pure API response with no handler
        // that could set these headers itself.
        let res = server.get("/payments/does-not-exist").await;
        res.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(res.header("x-content-type-options"), "nosniff");
        assert_eq!(res.header("referrer-policy"), "no-referrer");
        assert_eq!(res.header("cache-control"), "no-store");
    }

    /// An oversized body is rejected by `RequestBodyLimitLayer` before routing,
    /// so it must still come back in the JSON error envelope.
    #[tokio::test]
    async fn oversized_body_returns_json_envelope() {
        let state = header_test_state("testnet").await;
        let server = TestServer::new(router(state));

        let res = server
            .post("/v1/webhooks/test")
            .content_type("application/json")
            .bytes(vec![b' '; MAX_BODY_BYTES + 1].into())
            .await;
        res.assert_status(StatusCode::PAYLOAD_TOO_LARGE);
        let body: Value = res.json();
        assert_eq!(body["code"], "payload_too_large");
        assert!(body["error"].is_string());
    }

    #[tokio::test]
    async fn hsts_is_emitted_only_on_public_network() {
        let public = TestServer::new(router(header_test_state("public").await));
        let testnet = TestServer::new(router(header_test_state("testnet").await));

        let public_ok = public.get("/health").await;
        public_ok.assert_status_ok();
        assert!(
            public_ok
                .header("strict-transport-security")
                .to_str()
                .unwrap_or("")
                .contains("max-age=")
        );

        let testnet_ok = testnet.get("/health").await;
        testnet_ok.assert_status_ok();
        assert!(!testnet_ok.contains_header("strict-transport-security"));
    }

    #[tokio::test]
    async fn dashboard_csp_survives_the_global_header_layers() {
        let state = header_test_state("testnet").await;
        let server = TestServer::new(router(state));

        let res = server.get("/dashboard").await;
        res.assert_status_ok();
        // The dashboard's own, stricter CSP must not be clobbered.
        assert_eq!(res.header("content-security-policy"), DASHBOARD_CSP);
        // And it still gets the baseline headers like everything else.
        assert_eq!(res.header("x-content-type-options"), "nosniff");
    }

    // ── GET /metrics gating (issue #250) ─────────────────────────────────────

    /// With `METRICS_TOKEN` unset (the default), `/metrics` must refuse every
    /// request — including one that supplies a bearer token, since there is
    /// nothing configured to check it against.
    #[tokio::test]
    async fn metrics_unset_token_refuses_every_request() {
        let mut cfg = header_test_config("testnet");
        cfg.metrics_token = String::new();
        let state = header_test_state_with_config(cfg).await;
        let server = TestServer::new(router(state));

        let res = server.get("/metrics").await;
        res.assert_status(StatusCode::UNAUTHORIZED);

        let res = server
            .get("/metrics")
            .add_header(header::AUTHORIZATION, "Bearer anything-at-all")
            .await;
        res.assert_status(StatusCode::UNAUTHORIZED);
    }

    /// The acceptance criterion: with the gate enabled (`METRICS_TOKEN` set),
    /// an unauthenticated scrape — no header at all — is refused.
    #[tokio::test]
    async fn metrics_enabled_refuses_an_unauthenticated_scrape() {
        let mut cfg = header_test_config("testnet");
        cfg.metrics_token = "a-strong-metrics-token-32-chars-long".into();
        let state = header_test_state_with_config(cfg).await;
        let server = TestServer::new(router(state));

        let res = server.get("/metrics").await;
        res.assert_status(StatusCode::UNAUTHORIZED);
    }

    /// A wrong bearer token is refused just like a missing one.
    #[tokio::test]
    async fn metrics_enabled_refuses_the_wrong_token() {
        let mut cfg = header_test_config("testnet");
        cfg.metrics_token = "a-strong-metrics-token-32-chars-long".into();
        let state = header_test_state_with_config(cfg).await;
        let server = TestServer::new(router(state));

        let res = server
            .get("/metrics")
            .add_header(header::AUTHORIZATION, "Bearer the-wrong-token")
            .await;
        res.assert_status(StatusCode::UNAUTHORIZED);
    }

    /// The correct bearer token is accepted and returns the Prometheus
    /// exposition body.
    #[tokio::test]
    async fn metrics_enabled_accepts_the_correct_token() {
        let mut cfg = header_test_config("testnet");
        cfg.metrics_token = "a-strong-metrics-token-32-chars-long".into();
        let state = header_test_state_with_config(cfg).await;
        let server = TestServer::new(router(state));

        let res = server
            .get("/metrics")
            .add_header(
                header::AUTHORIZATION,
                "Bearer a-strong-metrics-token-32-chars-long",
            )
            .await;
        res.assert_status_ok();
        assert!(res.text().contains("stellargate_auth_attempts_total"));
    }

    /// Builds the full production router (issue #629). axum 0.8 panics at
    /// router build time on the old `/:param` capture syntax, so a bad path
    /// fails here in CI rather than at startup. Also checks that a
    /// parameterised route actually matches on both the `/v1` and legacy
    /// mounts: an unauthenticated request reaching the auth middleware gets
    /// 401, whereas an unmatched path would fall through to the 404 fallback.
    #[tokio::test]
    async fn full_router_builds_and_matches_path_params() {
        let server = TestServer::new(router(header_test_state("testnet").await));

        for path in [
            "/v1/payments/some-id/webhooks",
            "/payments/some-id/webhooks",
        ] {
            server
                .get(path)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }
    }

    // ── MakeValidatedRequestId (issue #1009) ────────────────────────────────

    #[test]
    fn valid_request_id_is_preserved() {
        // A well-formed id stays; MakeValidatedRequestId returns None to leave
        // the existing header in place.
        let mut maker = MakeValidatedRequestId;
        let req = Request::builder()
            .header("x-request-id", "abc-123_ok.id")
            .body(axum::body::Body::empty())
            .unwrap();
        // Well-formed → no replacement generated (returns None).
        assert!(
            maker.make_request_id(&req).is_none(),
            "a valid x-request-id must not be replaced"
        );
    }

    #[test]
    fn oversized_request_id_is_replaced() {
        let mut maker = MakeValidatedRequestId;
        let long_id = "a".repeat(REQUEST_ID_MAX_LEN + 1);
        let req = Request::builder()
            .header("x-request-id", &long_id)
            .body(axum::body::Body::empty())
            .unwrap();
        // Oversized → a fresh UUID is returned.
        assert!(
            maker.make_request_id(&req).is_some(),
            "an oversized x-request-id must be replaced with a generated UUID"
        );
    }

    #[test]
    fn malformed_request_id_is_replaced() {
        let mut maker = MakeValidatedRequestId;
        // Contains a space and angle brackets — invalid characters.
        let req = Request::builder()
            .header("x-request-id", "<injected log line>")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            maker.make_request_id(&req).is_some(),
            "a malformed x-request-id must be replaced with a generated UUID"
        );
    }

    #[test]
    fn missing_request_id_generates_new_uuid() {
        let mut maker = MakeValidatedRequestId;
        let req = Request::builder()
            .body(axum::body::Body::empty())
            .unwrap();
        // No header present → a fresh UUID is returned.
        assert!(
            maker.make_request_id(&req).is_some(),
            "a missing x-request-id must result in a generated UUID"
        );
    }

    // ── GET /v1/assets (issue #1011) ─────────────────────────────────────────

    #[tokio::test]
    async fn assets_endpoint_returns_configured_allow_list() {
        use crate::config::AcceptedAsset;

        let mut cfg = header_test_config("testnet");
        cfg.accepted_assets = vec![
            AcceptedAsset {
                code: "XLM".into(),
                issuer: None,
            },
            AcceptedAsset {
                code: "USDC".into(),
                issuer: Some("GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5".into()),
            },
        ];
        let state = header_test_state_with_config(cfg).await;
        let server = TestServer::new(router(state));

        let res = server.get("/v1/assets").await;
        res.assert_status_ok();

        let body: serde_json::Value = res.json();
        assert_eq!(body["network"], "testnet");
        let arr = body["assets"].as_array().expect("/v1/assets must return an assets array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["code"], "XLM");
        assert!(arr[0]["issuer"].is_null());
        assert_eq!(arr[1]["code"], "USDC");
        assert_eq!(
            arr[1]["issuer"],
            "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5"
        );
    }

    /// `receivable` and `reason` come from the last trustline check (issue #1191).
    #[tokio::test]
    async fn assets_endpoint_reports_receivable_from_last_trustline_check() {
        use crate::config::AcceptedAsset;

        let issuer = "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5";
        let mut cfg = header_test_config("testnet");
        cfg.accepted_assets = ["XLM", "USDC", "EURC", "BTC", "ETH"]
            .into_iter()
            .map(|code| AcceptedAsset {
                code: code.into(),
                issuer: (code != "XLM").then(|| issuer.into()),
            })
            .collect();
        let state = header_test_state_with_config(cfg).await;
        // USDC usable, EURC absent, BTC present but unauthorized; ETH never checked.
        state.trustline_metrics.record_check_full(
            ["USDC", "EURC", "BTC"],
            &["EURC".to_string(), "BTC".to_string()],
            &["BTC".to_string()],
            &[],
        );
        let server = TestServer::new(router(state));

        let res = server.get("/v1/assets").await;
        res.assert_status_ok();
        let body: serde_json::Value = res.json();
        let arr = body.as_array().expect("/v1/assets must return a JSON array");

        let by_code = |code: &str| arr.iter().find(|a| a["code"] == code).expect("asset listed");
        assert_eq!(by_code("XLM")["receivable"], true);
        assert!(by_code("XLM")["reason"].is_null());
        assert_eq!(by_code("USDC")["receivable"], true);
        assert!(by_code("USDC")["reason"].is_null());
        assert_eq!(by_code("EURC")["receivable"], false);
        assert_eq!(by_code("EURC")["reason"], "no_trustline");
        assert_eq!(by_code("BTC")["receivable"], false);
        assert_eq!(by_code("BTC")["reason"], "unauthorized");
        assert_eq!(by_code("ETH")["receivable"], false);
        assert_eq!(by_code("ETH")["reason"], "unverified");
    }

    // ── Timeout inside CORS (issue #1008) ───────────────────────────────────

    /// A timed-out request from an allowed origin must carry CORS headers
    /// so a browser can read the 408 instead of seeing an opaque network error.
    #[tokio::test]
    async fn timeout_response_carries_cors_headers() {
        use tower_http::cors::CorsLayer;

        // Build a minimal router that mirrors the layer order in `router()`:
        // TimeoutLayer sits *inside* CorsLayer.
        let test_router = axum::Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    "done"
                }),
            )
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                Duration::from_millis(20),
            ))
            .layer(CorsLayer::permissive());

        let server = TestServer::new(test_router);
        let res = server
            .get("/slow")
            .add_header(
                axum::http::header::ORIGIN,
                "https://dashboard.example.com",
            )
            .await;
        res.assert_status(StatusCode::REQUEST_TIMEOUT);
        // CorsLayer must have added the ACAO header because it wraps TimeoutLayer.
        assert!(
            res.contains_header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            "408 from a timed-out request must include Access-Control-Allow-Origin"
        );
    }
}

async fn dashboard_admin_html(headers: HeaderMap) -> Response {
    dashboard_asset(
        include_str!("../../static/admin.html"),
        "text/html; charset=utf-8",
        &headers,
    )
}

async fn dashboard_admin_js(headers: HeaderMap) -> Response {
    dashboard_asset(
        include_str!("../../static/admin.js"),
        "text/javascript; charset=utf-8",
        &headers,
    )
}
