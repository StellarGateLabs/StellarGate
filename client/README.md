# @stellargatelabs/stellargate-client

Typed TypeScript client for the StellarGate API, generated from `openapi.yaml` via [openapi-typescript](https://github.com/drwpow/openapi-typescript) and [openapi-fetch](https://github.com/drwpow/openapi-typescript/tree/main/packages/openapi-fetch).

## Installation

```sh
npm install @stellargatelabs/stellargate-client
```

## Usage

### Merchant API calls

```ts
import { createClient, withIdempotencyKey } from "@stellargatelabs/stellargate-client";

const sg = createClient({
  apiKey: process.env.STELLARGATE_API_KEY!,
  baseUrl: "https://your-stellargate-instance.example.com",
});

// Create a payment intent (idempotent)
const { data, error } = await sg.POST("/v1/payments", withIdempotencyKey({
  body: {
    amount: "10.00",
    asset: "USDC:GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
    memo: "order-9876",
    webhook_url: "https://your-app.example.com/webhook",
  },
}));

if (error) {
  console.error("Failed to create payment:", error);
} else {
  console.log("Pay to:", data.destination_address, "memo:", data.memo);
}

// Fetch a payment
const { data: payment } = await sg.GET("/v1/payments/{id}", {
  params: { path: { id: "pay_xyz" } },
});

// List payments
const { data: list } = await sg.GET("/v1/payments", {
  params: { query: { status: "completed", limit: 20 } },
});
```

### Admin operations

```ts
import { createAdminClient } from "@stellargatelabs/stellargate-client";

const admin = createAdminClient({
  adminSecret: process.env.STELLARGATE_ADMIN_SECRET!,
});

// Create a merchant
const { data: merchant } = await admin.POST("/v1/merchants", {
  body: { name: "Acme Corp", webhook_url: "https://acme.example.com/hook" },
});

// Issue an API key
const { data: key } = await admin.POST("/v1/merchants/{id}/keys", {
  params: { path: { id: merchant!.id } },
  body: { label: "production" },
});
console.log("API key (shown once):", key!.secret);
```

### Verifying webhooks

**Always verify on the server side.** Never expose `WEBHOOK_SECRET` to browsers.

```ts
import { verifyWebhook, WebhookVerificationError } from "@stellargatelabs/stellargate-client";

// Express example (use express.raw() to get the Buffer before JSON parsing)
app.post("/webhook", express.raw({ type: "application/json" }), (req, res) => {
  let event: Record<string, unknown>;
  try {
    event = verifyWebhook(req.body, req.headers, {
      secret: process.env.WEBHOOK_SECRET!,
      toleranceSeconds: 300, // default: 5 minutes
    });
  } catch (err) {
    if (err instanceof WebhookVerificationError) {
      return res.status(400).json({ error: err.message });
    }
    throw err;
  }

  switch (event.event) {
    case "payment.completed":
      // fulfil the order
      break;
    case "payment.expired":
      // notify the customer
      break;
  }

  res.sendStatus(200);
});
```

## Regenerating types

Types are generated from the `openapi.yaml` at the root of this repository:

```sh
cd client
npm run generate   # writes src/schema.d.ts
npm run build      # compiles to dist/
```

The CI workflow (`release.yml`) runs this automatically on every tagged release before publishing to npm.
