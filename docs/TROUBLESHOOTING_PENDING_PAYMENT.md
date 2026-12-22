# Troubleshooting: "Payment sent but intent still pending"

The most common support question for a payment gateway: a payer reports they
sent funds, but the intent is still `pending`. This guide walks through the
most likely causes in order of frequency.

---

## 1. Confirm the intent state

```
GET /v1/payments/:id
```

Check these fields:

| Field | What to look for |
|---|---|
| `status` | Should be `completed`, `overpaid`, or `underpaid` after a matched payment. If still `pending`, none of the conditions below were met. |
| `expires_at` | If in the past and `status` is `expired`, the intent window closed before the payment arrived or was detected. |
| `asset` / `asset_issuer` | Note the expected asset and issuer for comparison below. |
| `memo` | The exact memo the payer must include. Case-sensitive. |
| `destination_address` | The gateway's receiving address. |

---

## 2. Find the transaction on a block explorer

Open [Stellar Expert](https://stellar.expert/) or [StellarChain](https://stellarchain.io/) and search by the payer's address or by the transaction hash if the payer has it.

Confirm:

- The transaction is **confirmed on-chain** (not just submitted).
- The **destination** matches `destination_address` from the intent.
- The **memo** matches exactly — including case, type (`MEMO_TEXT` vs `MEMO_HASH`), and no leading/trailing whitespace.
- The **asset code and issuer** match the intent. A payment in XLM against a USDC intent, or a payment using an unofficial USDC issuer, will not be credited.

---

## 3. Check the most common mismatch causes

### Wrong or missing memo

The gateway matches payments to intents by their text memo. If the payer omits
the memo, sends a hash memo, or types it incorrectly, the payment arrives as
`payment.unexpected` on the gateway address rather than crediting the intent.

**Check:** Search the explorer for the transaction and expand the memo field.
Compare byte-for-byte to the `memo` on the intent.

### Wrong asset or issuer

StellarGate accepts the asset configured in `ACCEPTED_ASSETS`. Payments in a
different asset code, or the same code from a different issuer, are not
credited.

**Check:** The explorer shows asset code and issuer on each payment operation.
Compare to `asset` and `asset_issuer` on the intent.

### Claimable balance instead of a direct payment

Some wallets send a claimable balance instead of a direct payment operation.
The gateway only watches for `payment` and `path_payment` operations — a
claimable balance is never credited.

**Check:** The explorer shows operation type. If you see `create_claimable_balance`
rather than `payment`, the payer's wallet used the wrong operation type.

### Muxed address

A wallet that sends to a muxed address (M…) derived from the gateway address
may produce a transaction that looks correct on-chain but does not match the
simple G… destination the gateway registers against.

**Check:** The explorer will show the base G… address as the recipient. If the
payer's wallet generated an M… address, compare the embedded G… account to
`destination_address`.

### Missing trustline

For non-XLM assets, the gateway address must hold a trustline for the asset.
If the trustline is missing, the network rejects the payment before it lands.

**Check:** The explorer will show the transaction as `failed` with
`op_no_trust`. Check the gateway account's trustlines via
`GET https://horizon.stellar.org/accounts/:gateway_address`.

### Path-payment amount discrepancy

A path payment converts through intermediate assets before delivery.
The delivered amount may differ from the sent amount. If the delivered amount
is below the intent's `amount` after conversion, the intent records as
`underpaid`.

**Check:** Expand the transaction in the explorer and look at the path-payment
operation's `amount` (what arrived) vs `source_amount` (what left the payer).

---

## 4. Check the poller cursor age

If none of the above match, the gateway may have fallen behind on the Horizon
stream.

```
GET /metrics
```

Look for:

```
stellargate_horizon_cursor_age_seconds
```

If this value is high (more than a few minutes), the poller has stalled. Also
check:

```
stellargate_horizon_poll_errors_total
```

A rising error counter indicates Horizon connectivity or rate-limiting issues.

**To verify the cursor directly:** query the `kv_state` table (or check the
`/metrics` output) for `horizon_cursor`. Compare to the latest ledger sequence
on the network. A large gap means the poller is behind.

---

## 5. Check task health

The gateway runs three background tasks: the Horizon poller, the redrive
worker, and the retention worker. A panic in any of them will cause it to exit
and restart.

Look for these log lines to confirm each task is running:

```
horizon poller started
webhook redrive worker started
retention worker started
```

A missing startup line means the task did not start (misconfiguration) or
restarted after a panic. Look for `WARN` or `ERROR` lines around the gap.

---

## 6. Check for an expired intent

If `expires_at` is in the past and `status` is `expired`, the intent window
closed. The payer may have sent funds after expiry, in which case the payment
lands as `payment.unexpected` on the gateway address (not credited to the
intent). The payer must be refunded manually.

**Check:** Look for `payment.unexpected` webhook events against the gateway
address around the payment time.

---

## 7. Relevant log lines

| Log message | Meaning |
|---|---|
| `payment settled` with `action = payment.settle` | The poller matched a transaction to an intent successfully. |
| `unexpected payment received` | A payment arrived but no matching intent was found (wrong memo, expired, or the intent was already terminal). |
| `horizon poll error` | The poller failed to fetch from Horizon; check Horizon connectivity. |
| `horizon cursor advanced` | Normal operation; shows the ledger sequence the poller just processed. |
| `webhook dispatch failed` | A delivery attempt failed; check the webhook delivery listing for the intent. |

---

## 8. Summary checklist

- [ ] Intent `status` is still `pending` (not `expired`).
- [ ] Transaction appears on-chain as confirmed.
- [ ] Destination address matches `destination_address` on the intent.
- [ ] Memo matches exactly (text, case, no extra whitespace).
- [ ] Asset code and issuer match the intent.
- [ ] No claimable balance — payment operation type is `payment` or `path_payment`.
- [ ] Not a muxed address mismatch.
- [ ] Trustline exists on the gateway account for the asset.
- [ ] `stellargate_horizon_cursor_age_seconds` is low (poller is live).
- [ ] All three background tasks show startup log lines.
