# Integrating in an afternoon

You are a company that wants to hold customer money, send payouts and collect payments over
UPI / IMPS / NEFT / RTGS, without building a banking core. You call this API from YOUR servers.

## 0. What you need
- An API key pair from the operator (`bk_test_...` and later `bk_live_...`). Keys are shown once.
- A webhook URL on your side (https, public). Optional: you can poll `GET /v1/events` instead.

## 1. First call (test key, 2 minutes)
```bash
export KEY=bk_test_...        BASE=https://api.example.com
curl -s $BASE/v1/me -H "Authorization: Bearer $KEY"

# a customer (your own id for them goes in external_ref; repeating the call is safe)
curl -s -X POST $BASE/v1/customers -H "Authorization: Bearer $KEY" -H 'content-type: application/json' \
     -d '{"external_ref":"user-42","name":"Asha Rao"}'

# an account for them, with pretend money (test mode only)
curl -s -X POST $BASE/v1/customers/<customer id>/accounts -H "Authorization: Bearer $KEY" -H 'content-type: application/json' -d '{"currency":"INR"}'
curl -s -X POST $BASE/v1/sandbox/accounts/<account id>/fund -H "Authorization: Bearer $KEY" -H 'content-type: application/json' -d '{"amount_minor":100000}'

# send Rs 250.00 to a UPI address. The Idempotency-Key makes retries safe: use YOUR order id.
curl -s -X POST $BASE/v1/payouts -H "Authorization: Bearer $KEY" -H 'content-type: application/json' \
     -H 'Idempotency-Key: order-1001' \
     -d '{"account_id":"<account id>","amount_minor":25000,"rail":"upi","destination":{"vpa":"asha@okbank"}}'
```
Money is always an integer in the smallest unit: `25000` paise = INR 250.00.

Or use an SDK (each is one small, tested file; see "SDKs" below), or generate a client for any other
language from `openapi.yaml` (for example with `openapi-generator`).

## 2. The sandbox: make every outcome happen on demand
The test mode bank is a simulator. The destination decides what it answers:

| Rail | Magic value | Result |
|---|---|---|
| UPI payout or collection | VPA ends `@fail` | the bank refuses (payout is `failed`, money returns) |
| | VPA ends `@pending` | accepted, stays `processing` / `pending` until you finish it |
| | VPA ends `@timeout` | no answer: payout goes to `review`, money stays held |
| | anything else | succeeds at once |
| IMPS / NEFT / RTGS payout | account number starts `000` | refused |
| | starts `111` | accepted, stays `processing` |
| | starts `999` | no answer (`review`) |
| | anything else | succeeds at once |

Finish a slow one yourself: `POST /v1/sandbox/payouts/<id>/settle|fail`, `POST /v1/sandbox/collections/<id>/succeed|fail`.

## 3. Payout status, what to do with each
| Status | Meaning | You |
|---|---|---|
| `settled` | The money reached the beneficiary. | Mark the order paid. |
| `processing` | The bank has it, no final answer yet. | Wait for `payout.settled` or `payout.failed`. |
| `failed` | The bank refused. The money is back in the account. | Tell your user, offer a retry (NEW Idempotency-Key). |
| `review` | The bank gave no clear answer. It may have been sent. The money stays held. | Do NOT retry. The operator checks with the bank and resolves it; you get `payout.settled` or `payout.failed`. |

## 4. Webhooks
We POST each event to your URL. Verify it BEFORE trusting it:
```python
from bank_client import verify_webhook
secret = bank.webhook_secret()            # fetch once, keep it secret
ok = verify_webhook(secret, request.headers["X-Bank-Signature"], request.body)   # raw bytes!
```
The signature is `X-Bank-Signature: t=<unix>,v1=<hex>` where `v1` = HMAC-SHA256(secret, `"<t>.<raw body>"`).
Reject if `t` is older than 5 minutes. Answer any 2xx. If you answer anything else (or time out after 10 s) we retry
with growing delays for about two days, so make your handler idempotent: the event `id` never changes.
Events: `payout.created|settled|failed|review`, `collection.created|succeeded|failed|expired`, `transfer.completed`.
If your server was down, catch up with `GET /v1/events` (newest first, page with `before=<seq>`).

## 5. Rules worth knowing
- Transfers work between YOUR accounts only. One client can never reach another's accounts.
- Test and live are separate worlds: ids from one do not exist in the other.
- A collect request credits the account only after the payer approves. It expires after 30 minutes; a payment arriving later still credits and the event says `"late": true`.
- Limits per rail (UPI up to INR 1,00,000, IMPS up to 5,00,000, RTGS from 2,00,000): see `openapi.yaml`. Your bank agreement may set tighter ones.
- Every key may make 1,200 requests a minute; ask for more if you need it.

## 6. Going live
1. The operator connects a partner-bank adapter for each rail you need (docs/RAILS.md) and tests it with the bank.
2. You switch the key to `bk_live_...`. Nothing else in your code changes.
3. Make a tiny real payout and collection first; reconcile them against the bank statement.
4. Subscribe to `payout.review` and alert a human when it fires.

## 7. SDKs
| Language | Where | Needs |
|---|---|---|
| Python | `python/bank_client.py` (bank-sdks repo) | nothing (standard library) |
| JavaScript / Node 18+ | `js/bank-client.mjs` (bank-sdks repo) | nothing (built-in `fetch`) |
| Dart / Flutter | `dart/lib/bank_client.dart` (bank-sdks repo) | `http`, `crypto` |

All three have the same methods (`createCustomer`, `createAccount`, `createPayout`, `freezeAccount`, `verifyWebhook`, ...), retry
safely, and verify webhook signatures the same way. Every one is tested against a live server.
**Use them from your SERVER. An API key must never be shipped inside a mobile or web app.**

## 8. Controlling your customers' accounts
- **Freeze** an account (`POST /v1/accounts/:id/freeze`): money can still arrive, nothing can leave (payouts, transfers out: `403`). Unfreeze with `/unfreeze`. What the operator froze, only the operator can unfreeze.
- **Limits** (`PUT /v1/accounts/:id/limits`): the largest single payment and the largest total in any 24 hours (`422` when exceeded). `null` clears a limit.
- **Per-customer cap** (`PUT /v1/customers/:id/limits` with `{"daily_limit_minor": 500000}`, or `null` to remove): the total a customer may send out of ALL their accounts of one currency in 24 hours. Past it: `403`, "over a limit". It is checked in the same database transaction as the money move with the customer locked, so two accounts cannot each slip under it. Transfers between the customer's own accounts count too. Per-account limits and your client-wide limits still apply as well.
- **KYC** (`POST /v1/customers/:id/kyc`): you run the identity checks, you tell us the result. A customer who is not `verified` is held to the daily cap the operator set for you (`403`, "identity verification is required"). `rejected` freezes all the customer's accounts.
- **Close** an account (`POST /v1/accounts/:id/close`): zero balance and nothing in flight, then it takes no more money.
- You get webhooks for `account.frozen`, `account.unfrozen`, `account.closed` and `customer.kyc_updated`.
- The operator may also set limits that apply to your whole company (largest payout, payouts per 24 hours); `GET /v1/me` shows them. Hitting one is `422`.

## 9. Fees
The operator sets your price per rail: a fixed amount plus a percentage, with an optional minimum and maximum.
`GET /v1/fees/quote?rail=upi&amount_minor=100000` tells you the cost BEFORE you send. Three modes:
`none` (free), `deduct` (taken from the same account with the payment, and given back if the payout fails: the account must cover payment AND fee),
`invoice` (nothing is taken; `GET /v1/billing` is your statement and you are invoiced). Every payout and collection is charged once, however often it is retried.

## 10. The client portal
Open `/portal` and sign in with your API key: customers, accounts, payouts, collections, events and webhook delivery, fees, and (with a test key) buttons to settle or fail pending payments.
