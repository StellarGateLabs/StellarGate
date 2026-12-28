# Deployment

This document describes how to deploy the gateway in production.

## Health and readiness probes

- `GET /health` — liveness. Returns `200` while the process is running.
- `GET /ready` — readiness. Pings the database and checks Horizon reachability.

### Do not proxy probes publicly

`/ready` and `/health` are intended for the orchestrator / load balancer only.
They are unauthenticated and are exempt from the API rate limiter, so they must
not be reachable from the public internet.

- Point probes at the container directly (e.g. `http://app:3000/ready` on the
  Docker network) or at an internal-only listener, not through the public
  reverse proxy.
- If you front the gateway with Caddy (see `deploy/Caddyfile`), block
  `/ready` and `/health` on the public site block (the stock Caddyfile does
  this).

Exposing `/ready` publicly lets anonymous callers drive outbound Horizon
requests and can get the gateway's egress IP rate-limited by Horizon, which
degrades payment detection.

## Shutdown grace

The gateway honours `SHUTDOWN_GRACE_SECS` (default 30) while draining HTTP and
background tasks. Docker Compose should set `stop_grace_period` a few seconds
**above** that budget so the process is not SIGKILL'd mid-drain — the root
`docker-compose.yml` and `deploy/docker-compose.prod.yml` use `35s`.

## Resource limits

`deploy/docker-compose.prod.yml` sets CPU and memory limits sized for a small
always-on VM (see comments in that file). Dev defaults live in the root
`docker-compose.yml` and can be overridden with `COMPOSE_CPU_LIMIT` /
`COMPOSE_MEMORY_LIMIT` / `COMPOSE_MEMORY_RESERVATION`.

## Backup procedure

The SQLite database lives in the `stellargate_data` volume (`/data` in the app
container). To back up:

1. `docker compose … stop app` (or pause traffic at the proxy).
2. Copy `/data/stellargate.db` and any `-wal`/`-shm` siblings from the volume.
3. Start the stack again.

Restore by placing the files back into a fresh volume before first boot.

## Forward-only migrations

Schema changes are applied only through idempotent statements in `db::migrate`
on every startup — there is no down migration. Roll forward with a fixed
release image; see [MIGRATIONS.md](MIGRATIONS.md).

## Operating

- **Metrics:** scrape `GET /metrics` with `Authorization: Bearer <METRICS_TOKEN>` from a trusted network (blocked at the Caddy edge by default).
- **Edge limits:** `deploy/Caddyfile` caps request bodies at 256KB (the app's `MAX_BODY_BYTES`). It has no request rate limiting: for edge rate limiting, build Caddy with the optional third-party `rate_limit` module, or add an upstream firewall / load-balancer rule. The app still enforces its own per-IP buckets.
- **Logs:** container stdout; set `RUST_LOG` in `stellargate.env`. Structured JSON via `LOG_FORMAT=json` when supported by your release.

## Environment

See `.env.example` and `deploy/stellargate.env.example` for configuration.
`PORT` defaults to `3000`; the API listens on `BIND_ADDR` (default all IPv4
interfaces). Settings in a `.env` file are read at startup, including
`RUST_LOG` and `PORT` (used by `stellargate healthcheck`). Variables already
set in the process environment take precedence over `.env`.

## Publishing a SEP-1 stellar.toml (issue #1255)

Wallets and block explorers resolve the gateway account's `home_domain` to
`https://<home_domain>/.well-known/stellar.toml` and display the organization
name, logo, and contact details found there. Without it, the account appears
as a bare key with no metadata.

### 1. Set home_domain on the gateway account

Submit a Stellar `Set Options` operation that sets `home_domain` to your
domain (e.g. `pay.example.com`). The simplest way is with the Stellar
Laboratory or the `stellar-sdk`:

```
home_domain: "pay.example.com"
```

This is a one-time on-chain operation; it costs one base fee (100 stroops).

### 2. Serve stellar.toml at /.well-known/stellar.toml

Create the file at the path your web server serves as
`https://pay.example.com/.well-known/stellar.toml`. A minimal example:

```toml
NETWORK_PASSPHRASE="Public Global Stellar Network ; September 2015"

[DOCUMENTATION]
ORG_NAME="Acme Payments"
ORG_URL="https://acme.example.com"
ORG_LOGO="https://acme.example.com/logo.png"
ORG_DESCRIPTION="Payment processing for Acme"

[[ACCOUNTS]]
"GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5"
```

Replace the account key with your gateway's public key
(`GATEWAY_PUBLIC` in `stellargate.env`).

### 3. Serve it through Caddy

If you are using the provided `deploy/Caddyfile`, add a `handle` block to
serve the static file (or a `respond` with inline content):

```caddy
handle /.well-known/stellar.toml {
    root * /etc/caddy/well-known
    file_server
}
```

Place `stellar.toml` in `/etc/caddy/well-known/stellar.toml` on the host
(or the container that runs Caddy). The file must be served with
`Content-Type: text/plain` and from the exact path
`/.well-known/stellar.toml`; Caddy's `file_server` sets the correct type
automatically.

The `Access-Control-Allow-Origin: *` header is required so wallets running
in a browser can fetch the file:

```caddy
handle /.well-known/stellar.toml {
    header Access-Control-Allow-Origin *
    root * /etc/caddy/well-known
    file_server
}
```

## Upgrades and rollback

Pin `STELLARGATE_VERSION` in `deploy/stellargate.env` to a released GHCR tag,
then `systemctl restart stellargate` (or `docker compose up -d --pull always`).

## Rotating secrets

### ADMIN_PROVISIONING_SECRET

`ADMIN_PROVISIONING_SECRET` authenticates the `/v1/merchants` provisioning
endpoints. It is read from the environment at startup; the process must be
restarted to pick up a new value.

**To rotate after a suspected leak:**

1. Generate a new secret (e.g. `openssl rand -hex 32`).
2. Update the value in `deploy/stellargate.env` (or your secrets manager).
3. Restart the gateway: `docker compose up -d` or `systemctl restart stellargate`.
4. The old secret stops working immediately after the restart. Any in-flight
   provisioning requests that arrived with the old secret and had not yet
   received a response will fail; the caller must retry with the new credential.
   No payment data is affected — this secret guards provisioning only.

### METRICS_TOKEN

`METRICS_TOKEN` gates the `GET /metrics` endpoint. It is also read at startup
and requires a restart to change.

**To rotate:**

1. Update `METRICS_TOKEN` in your environment / secrets store.
2. Restart the gateway.
3. Update the `Authorization: Bearer <token>` header in your Prometheus scrape
   config (or `prometheus.yml`) before the next scrape interval. If you update
   Prometheus first the scrape will return `401` until the gateway restarts; if
   you restart first scrapes return `401` until Prometheus picks up the new
   config. Either order causes at most one missed scrape interval.

### WEBHOOK_SECRET

For `WEBHOOK_SECRET` rotation (used to sign outbound webhook payloads with
`X-Webhook-Signature`), see the guidance in [WEBHOOK_REFERENCE.md](WEBHOOK_REFERENCE.md)
(issue #874). The same restart-then-update pattern applies: deploy the new
secret, restart the gateway, then update receivers to verify with the new key.
During the restart window any in-flight webhook deliveries signed with the old
key may fail signature verification at the receiver; redelivery (via
`POST /v1/payments/{id}/webhooks/{delivery_id}/redeliver`) will re-sign them
with the current secret.
