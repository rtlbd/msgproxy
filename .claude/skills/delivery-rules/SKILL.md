---
name: delivery-rules
description: The at-most-once delivery rules of msgproxy and how to verify OpenWA's behaviour before changing them. Use before editing src/openwa.rs (classify, classify_transport), src/dispatcher.rs (process, pinning, failover, leases), src/store.rs claim/lease queries, or the delivery-semantics section of docs/architecture.md, and whenever a change could make msgproxy send a message to another number.
---

# Delivery rules: never send a message twice

msgproxy's core promise is **at most once per message** towards WhatsApp. Every change to how a
node's answer is handled must keep these invariants. They are tested; do not weaken a test to
make a change pass.

## Invariants

1. **Fail over only on proof.** A message moves to another session only after an answer that
   proves the request never reached an engine (`SendOutcome::NotSent`). Everything uncertain is
   `Ambiguous`.
2. **Ambiguous pins.** After an ambiguous attempt the message is `pinned` to that session and
   retried only there, with the same `Idempotency-Key: mp-<message id>`. OpenWA then either sends
   (it had released the key) or answers `409 IDEMPOTENCY_OUTCOME_UNKNOWN` → status `unknown`.
3. **Takeover pins.** A message reclaimed from an expired lease (`prev_status == "sending"`) with
   a `session_id` is pinned: the crashed worker may have called the node.
4. **Fencing.** Every write after a claim carries `WHERE lease_id = $claim`. `begin_attempt`
   (which records the session before the HTTP call) must succeed, or the worker must not send.
5. **Deadline.** `ttl` ≤ 12 h, so pinned retries stay inside OpenWA's 24 h key window. At the
   deadline: pinned → `unknown`, otherwise → `failed`.
6. **Receipts only move forward**: `sent → delivered → read`; `failed` only from `sent`.
7. **Health only removes candidates.** A session cooldown, an open node circuit
   (`node_circuit_open`) and a session in recovery make a session ineligible; they never make
   another session eligible for a pinned message. A pinned message waits.
8. **A release keeps the pin.** A message handed back unsent on shutdown (`store::release`)
   keeps `pinned` as `process` computed it, so a message taken over from a crashed worker
   still only ever retries its own session.
9. **The circuit breaker counts the node, not the session.** Only a failed poll or a connection
   that could not be opened counts (`SendResult::connect_failed`). An answer or timeout of an
   accepted send is about one session: counting it would let one tenant's broken session stop
   the node for everybody.
10. **A session's row is never deleted.** Deleting a session (`store::retire_session`) keeps
    the row, unassigned and `gone`: `messages.session_id` is `ON DELETE SET NULL`, and a pinned
    message whose session became NULL would otherwise look like a message without a pin target.
    `process` ends such a message `unknown` instead of routing it.
11. **Status change and event are one transaction.** `mark_sent` / `finish` / `apply_receipt`
    and `events::message_changed` commit together, and only when the lease-fenced update
    applied.

## OpenWA's rule (the reason for invariant 1)

Verified in OpenWA's source, `modules/message/idempotency/run-idempotent-send.js`
(`sendFailureProvesNothingSent`): a failure releases the key only if the engine marked it
nothing-sent; **any other engine failure marks the key failed, whatever its HTTP status.**
So a `4xx` from inside the engine does not prove "not sent". msgproxy's table is in
`docs/architecture.md#delivery-semantics`; each row has a reason.

## Before changing a classification: read OpenWA, do not guess

The wa-gateway image ships OpenWA's compiled source. Extract it into a scratch directory and read
the code path for the status or `code` you are changing:

```bash
mkdir -p /tmp/openwa-src
docker run --rm --entrypoint sh -v /tmp/openwa-src:/out ghcr.io/rtlbd/wa-gateway:<tag> \
  -c 'cp -r /app/dist /out/ && chmod -R a+rX /out'
cd /tmp/openwa-src/dist
grep -rn "markNothingSent\|markOutcomeUnknown\|markEngineSendFailure" --include=*.js .
less modules/message/idempotency/run-idempotent-send.js
less common/errors/engine-not-sent.error.js
```

Use the same OpenWA version as the nodes (wa-gateway's `Dockerfile` pins it). When wa-gateway
upgrades OpenWA, re-read these files: a new error class or `code` may need a new row.

`docs/openapi.json` in the wa-gateway repository lists each route's statuses and stable error
`code`s (`ENGINE_PAGE_RELOADING`, `IDEMPOTENCY_KEY_IN_PROGRESS`, `IDEMPOTENCY_OUTCOME_UNKNOWN`, …).
Branch on `code`, never on `message` text.

## A change to the rules needs all of these

1. The code (`src/openwa.rs` `classify`, or `src/dispatcher.rs` `process`).
2. A unit test in `src/openwa.rs` for the new row.
3. An integration test in `tests/flows.rs` that shows where the message goes, including that the
   other session received **no** request when it must not (`h.sends_to(..).is_empty()`).
   Routing, breaker, recovery and shutdown flows are in `tests/resilience.rs`; the fair claim
   is in `tests/limits.rs`.
4. The table in `docs/architecture.md#delivery-semantics`, with the reason.
5. A mutation check: temporarily break the rule (for example, map the status to `NotSent`) and
   confirm a test fails, then restore it.

If you are unsure whether an answer can follow a real send, classify it `Ambiguous`. A message
that waits or ends `unknown` is a smaller harm than one delivered twice.
