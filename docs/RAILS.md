# Connecting a real bank (writing a rail adapter)

This software does not connect to NPCI (UPI) or to card networks itself: only a licensed bank, or its
payment provider, can. You partner with one, and write ONE small adapter for their API. Nothing else
changes: clients keep using the same `/v1` API.

## What the adapter does
Implement the `Rail` trait (`src/rails/mod.rs`):

```rust
#[async_trait]
impl Rail for MyBankRail {
    fn name(&self) -> &'static str { "mybank" }            // callback URL: POST /rails/mybank/callback
    async fn submit_payout(&self, r: &PayoutRequest) -> Result<RailAck, RailError>;
    async fn request_collection(&self, r: &CollectionRequest) -> Result<RailAck, RailError>;
    fn parse_callback(&self, headers: &HeaderMap, body: &[u8]) -> Result<RailEvent, RailError>;
}
```
`src/tenant/tests.rs` contains `FakeBankRail`, a complete working adapter used by the tests: copy its shape.

### The three answers, and why they matter
| Return | When | What the platform does |
|---|---|---|
| `Ok(Settled)` | The bank already completed it. | Marks it done. |
| `Ok(Accepted)` | The bank has it; the result comes later. | Waits for your callback. |
| `Err(Rejected)` | The bank DEFINITELY refused (a clear 4xx, an explicit failure code). | Puts the money back. |
| `Err(NotSent)` | You are CERTAIN nothing left your side: the connection could not even be opened, or your own circuit breaker is open. | Tries the NEXT bank, if there is one. If none is left the payout fails and the money returns. |
| `Err(Unavailable)` | Anything unclear: timeout, connection reset, 5xx, unreadable answer. | Keeps the money held and raises `payout.review` for a person. It does NOT try another bank. |

**Getting these answers right is the most important job of an adapter.** Returning `Rejected` for a timeout can pay a
beneficiary twice (money put back although the bank did send it). Returning `NotSent` when the request MAY have reached the
bank can make a second bank pay it as well. When unsure, say `Unavailable`: the money is held and a person decides.

### Sending
- Send OUR id (`payout_id`, `collection_id`) to the bank as the reference/idempotency key, so a repeated call never creates a second payment at the bank.
- Set short timeouts (10 s). Never retry a payout inside the adapter without the bank's idempotency guarantee.
- Never log account numbers, tokens or full bodies.

### Receiving (`parse_callback`)
- Verify the bank's signature (or mTLS client identity, or the IP allow-list the bank gave you) FIRST. If you cannot prove the message is genuine return `Err(Rejected)`: the platform answers 401.
- Map the bank's status codes onto the four `RailEvent`s. The platform applies them idempotently, so the bank may repeat messages.

## Registering it
In `src/main.rs`, where `rails::Rails::new()` is created, register your adapter per rail:
```rust
let mut rails = rails::Rails::new();
rails.register_live(RailKind::Upi, Arc::new(MyBankRail::new(config)));
rails.register_live(RailKind::Imps, Arc::new(MyBankRail::new(config)));
```
Until you do, a live key gets `503 no live connection to this rail is configured` and NO money moves.
Test keys always use the simulator.

## Before real money
- Run the bank's certification / UAT scenarios with the platform in front, using a test (UAT) key of the bank, not a live one.
- Reconcile every payout against the bank's statement daily; `GET /admin/review` should be empty.
- Add the bank's callback addresses to your proxy allow-list.

## Several banks for one rail
Register more than one adapter for a rail (their names must differ) and the platform routes between them:
```rust
rails.register_live(RailKind::Upi, Arc::new(BankA::new(config_a)));
rails.register_live(RailKind::Upi, Arc::new(BankB::new(config_b)));
```
- **Choice**: the bank that costs us least for this amount, then the lower priority number, then the name. Tune it in the operator console (Banks tab) or `PUT /admin/rails/routes`: priority, on/off, smallest and largest amount, fixed + percentage cost.
- **Failover** only after `NotSent` (see above). After `Rejected` the search stops (another bank would refuse too); after `Unavailable` it stops (a second payment could pay twice).
- **Circuit breaker**: after 3 failures in a row a bank is left alone for 30 seconds, so a dead bank does not slow every payment. `GET /admin/rails` shows `circuit_open`.
- If no bank can serve a payment (all off, out of range, or circuits open) the client gets `503` and NOTHING moves.
- A callback reaches the right adapter by name: `POST /rails/<name>/callback`.
