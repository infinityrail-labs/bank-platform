//! Tests for the client platform: isolation, rails, payouts, collections, webhooks.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use sqlx::PgPool;
use uuid::Uuid;

use super::fees::FeeRule;
use super::*;
use crate::auth::Auth;
use crate::rails::{
    CollectionRequest, Destination, PayoutRequest, Rail, RailAck, RailEvent, RailKind, Rails, RouteRule,
};
use crate::webhooks::{verify_signature_header, Webhooks};

const MASTER: &[u8] = b"0123456789abcdef0123456789abcdef";

fn vpa(v: &str) -> Destination {
    Destination::Vpa { vpa: v.into() }
}

fn upi_payout(account_id: Uuid, amount: Cents, to: &str) -> NewPayout {
    NewPayout { account_id, amount_minor: amount, rail: RailKind::Upi, destination: vpa(to) }
}

fn with_rails(pool: &PgPool, bank: &Bank, rails: Rails, allow_http: bool) -> Platform {
    Platform::new(pool.clone(), bank.clone(), MASTER.to_vec(), Arc::new(rails), allow_http)
}

/// A platform, plus one client ("Acme") with a test-mode context.
async fn setup(pool: PgPool) -> (Platform, Bank, TenantContext) {
    let bank = Bank::new(pool.clone()).await.unwrap();
    let platform = with_rails(&pool, &bank, Rails::new(), true);
    let ctx = new_context(&platform, "Acme", Mode::Test).await;
    (platform, bank, ctx)
}

async fn new_context(platform: &Platform, name: &str, mode: Mode) -> TenantContext {
    let tenant = platform.create_tenant(name, None).await.unwrap();
    context_for(platform, tenant.id, mode).await
}

async fn context_for(platform: &Platform, tenant_id: Uuid, mode: Mode) -> TenantContext {
    let (_, key) = platform.create_api_key(tenant_id, "server", mode).await.unwrap();
    platform.authenticate(&key, 1_000).await.unwrap()
}

/// A customer with one INR account holding `amount` (test mode: through the sandbox).
async fn funded(platform: &Platform, ctx: &TenantContext, external_ref: &str, amount: Cents) -> Uuid {
    let customer = platform.create_customer(ctx, external_ref, "Asha Rao").await.unwrap();
    let account = platform.create_account(ctx, customer.id, "INR", None).await.unwrap();
    if amount > 0 {
        platform.sandbox_fund(ctx, account.id, amount).await.unwrap();
    }
    account.id
}

async fn balance(platform: &Platform, ctx: &TenantContext, id: Uuid) -> Cents {
    platform.account_in_scope(ctx, id).await.unwrap().balance_minor
}

async fn event_types(platform: &Platform, ctx: &TenantContext) -> Vec<String> {
    let mut events = platform.events(ctx, 100, None).await.unwrap();
    events.reverse(); // oldest first
    events.into_iter().map(|e| e.event_type).collect()
}

// ======================= keys and tenants =======================

#[sqlx::test]
async fn api_keys_work_until_revoked_and_are_stored_only_as_hashes(pool: PgPool) {
    let (platform, _, _) = setup(pool.clone()).await;
    let tenant = platform.create_tenant("Beta", None).await.unwrap();
    let (info, key) = platform.create_api_key(tenant.id, "ci", Mode::Test).await.unwrap();
    assert!(key.starts_with("bk_test_") && key.len() == 72);
    assert!(key.starts_with(&info.prefix));

    let ctx = platform.authenticate(&key, 1_000).await.unwrap();
    assert_eq!((ctx.tenant_id, ctx.mode), (tenant.id, Mode::Test));

    let stored: Vec<String> = sqlx::query_scalar("SELECT key_hash FROM api_keys WHERE tenant_id = $1")
        .bind(tenant.id)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(stored.iter().all(|h| h != &key && h.len() == 64));

    for bad in ["", "bk_test_nope", "bk_live_0000", "Bearer x", "sk_test_abc"] {
        assert_eq!(platform.authenticate(bad, 1_000).await.unwrap_err(), BankError::Unauthenticated, "{bad}");
    }
    platform.revoke_api_key(tenant.id, info.id).await.unwrap();
    assert_eq!(platform.authenticate(&key, 1_000).await.unwrap_err(), BankError::Unauthenticated);
    assert_eq!(platform.revoke_api_key(tenant.id, info.id).await.unwrap_err(), BankError::ItemNotFound);
}

#[sqlx::test]
async fn a_suspended_client_is_locked_out_until_reactivated(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let (_, key) = platform.create_api_key(ctx.tenant_id, "again", Mode::Test).await.unwrap();
    platform.set_tenant_status(ctx.tenant_id, "suspended").await.unwrap();
    assert_eq!(platform.authenticate(&key, 1_000).await.unwrap_err(), BankError::TenantSuspended);
    platform.set_tenant_status(ctx.tenant_id, "active").await.unwrap();
    assert!(platform.authenticate(&key, 1_000).await.is_ok());
    assert_eq!(platform.set_tenant_status(ctx.tenant_id, "weird").await.unwrap_err(), BankError::InvalidAction);
}

// ======================= isolation =======================

#[sqlx::test]
async fn one_client_can_never_touch_anothers_accounts(pool: PgPool) {
    let (platform, _, acme) = setup(pool).await;
    let rival = new_context(&platform, "Rival", Mode::Test).await;
    let mine = funded(&platform, &acme, "c1", 50_000).await;
    let theirs = funded(&platform, &rival, "c1", 50_000).await; // same external_ref on purpose

    assert_eq!(platform.account_in_scope(&acme, theirs).await.unwrap_err(), BankError::AccountNotFound);
    assert_eq!(platform.history(&acme, theirs, 10, None).await.unwrap_err(), BankError::AccountNotFound);
    assert_eq!(platform.sandbox_fund(&acme, theirs, 1_000).await.unwrap_err(), BankError::AccountNotFound);
    // Sending money to, or from, another client's account is refused.
    assert_eq!(platform.transfer(&acme, mine, theirs, 100, None).await.unwrap_err(), BankError::AccountNotFound);
    assert_eq!(platform.transfer(&acme, theirs, mine, 100, None).await.unwrap_err(), BankError::AccountNotFound);
    assert_eq!(
        platform.create_payout(&acme, "k1", upi_payout(theirs, 100, "a@okbank")).await.unwrap_err(),
        BankError::AccountNotFound
    );
    // Customers and events are separate worlds too.
    let theirs_customer = platform.find_customer(&rival, "c1").await.unwrap().unwrap();
    assert_eq!(platform.get_customer(&acme, theirs_customer.id).await.unwrap_err(), BankError::ItemNotFound);
    assert_eq!(balance(&platform, &rival, theirs).await, 50_000);
    assert!(event_types(&platform, &rival).await.is_empty());
}

#[sqlx::test]
async fn test_mode_and_live_mode_are_separate_worlds_and_test_money_is_sandbox_only(pool: PgPool) {
    let (platform, _, test) = setup(pool).await;
    let live = context_for(&platform, test.tenant_id, Mode::Live).await;
    let test_account = funded(&platform, &test, "c1", 1_000).await;

    assert_eq!(platform.account_in_scope(&live, test_account).await.unwrap_err(), BankError::AccountNotFound);
    assert!(platform.find_customer(&live, "c1").await.unwrap().is_none());
    assert_eq!(platform.sandbox_fund(&live, test_account, 1).await.unwrap_err(), BankError::SandboxOnly);
    let live_customer = platform.create_customer(&live, "c1", "Live Asha").await.unwrap();
    let live_account = platform.create_account(&live, live_customer.id, "INR", None).await.unwrap();
    assert_eq!(platform.sandbox_fund(&live, live_account.id, 1).await.unwrap_err(), BankError::SandboxOnly);
    assert_eq!(
        platform.transfer(&live, live_account.id, test_account, 1, None).await.unwrap_err(),
        BankError::AccountNotFound
    );
}

#[sqlx::test]
async fn customers_are_created_once_per_reference_and_can_never_log_in(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let first = platform.create_customer(&ctx, "user-42", "Asha").await.unwrap();
    let again = platform.create_customer(&ctx, "user-42", "Someone Else").await.unwrap();
    assert_eq!((first.id, again.name.as_str()), (again.id, "Asha"));
    assert_eq!(platform.create_customer(&ctx, "", "x").await.unwrap_err(), BankError::InvalidRequest);

    let email: String =
        sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(first.id).fetch_one(&pool).await.unwrap();
    let auth = Auth::new(pool).unwrap();
    for password in ["!", "", "correct horse battery"] {
        assert_eq!(auth.login(&email, password, 1_000).await.unwrap_err(), BankError::InvalidCredentials);
    }
}

// ======================= transfers =======================

#[sqlx::test]
async fn transfers_between_a_clients_own_accounts_work_and_are_announced(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let a = funded(&platform, &ctx, "a", 10_000).await;
    let b = funded(&platform, &ctx, "b", 0).await;
    platform.transfer(&ctx, a, b, 2_500, Some("t-1".into())).await.unwrap();
    platform.transfer(&ctx, a, b, 2_500, Some("t-1".into())).await.unwrap(); // a retry
    assert_eq!((balance(&platform, &ctx, a).await, balance(&platform, &ctx, b).await), (7_500, 2_500));
    assert_eq!(event_types(&platform, &ctx).await.iter().filter(|t| *t == "transfer.completed").count(), 2);
    let page = platform.history(&ctx, b, 10, None).await.unwrap();
    assert_eq!(page.transactions.len(), 1);
}

// ======================= payouts =======================

#[sqlx::test]
async fn a_payout_the_bank_settles_at_once(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let payout = platform.create_payout(&ctx, "p-1", upi_payout(account, 40_000, "asha@okbank")).await.unwrap();
    assert_eq!(payout.status, "settled");
    assert!(payout.rail_reference.as_deref().is_some_and(|r| r.starts_with("SIM")));
    assert_eq!(balance(&platform, &ctx, account).await, 60_000);
    assert_eq!(event_types(&platform, &ctx).await, vec!["payout.created", "payout.settled"]);
    assert!(bank.verify_chain().await.unwrap().valid);
}

#[sqlx::test]
async fn a_payout_the_bank_refuses_gives_the_money_back(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let payout = platform.create_payout(&ctx, "p-1", upi_payout(account, 40_000, "asha@fail")).await.unwrap();
    assert_eq!((payout.status.as_str(), payout.failure_reason.as_deref()), ("failed", Some("simulated refusal")));
    assert_eq!(balance(&platform, &ctx, account).await, 100_000);
    assert_eq!(event_types(&platform, &ctx).await, vec!["payout.created", "payout.failed"]);
}

#[sqlx::test]
async fn a_pending_payout_finishes_later_and_finishing_twice_changes_nothing(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let payout = platform.create_payout(&ctx, "p-1", upi_payout(account, 40_000, "asha@pending")).await.unwrap();
    assert_eq!(payout.status, "processing");
    assert_eq!(balance(&platform, &ctx, account).await, 60_000);

    assert_eq!(platform.sandbox_settle_payout(&ctx, payout.id, true).await.unwrap().status, "settled");
    assert_eq!(platform.sandbox_settle_payout(&ctx, payout.id, true).await.unwrap().status, "settled");
    // A failure message arriving after settlement must NOT give the money back.
    assert_eq!(platform.sandbox_settle_payout(&ctx, payout.id, false).await.unwrap().status, "settled");
    assert_eq!(balance(&platform, &ctx, account).await, 60_000);
    assert_eq!(event_types(&platform, &ctx).await, vec!["payout.created", "payout.settled"]);
}

#[sqlx::test]
async fn a_processing_payout_that_then_fails_is_reversed_exactly_once(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let payout = platform.create_payout(&ctx, "p-1", upi_payout(account, 40_000, "asha@pending")).await.unwrap();
    platform.sandbox_settle_payout(&ctx, payout.id, false).await.unwrap();
    platform.sandbox_settle_payout(&ctx, payout.id, false).await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 100_000);
    // ...and a late "settled" for a reversed payout is flagged for a person, not ignored.
    assert_eq!(platform.sandbox_settle_payout(&ctx, payout.id, true).await.unwrap().status, "review");
    assert_eq!(balance(&platform, &ctx, account).await, 100_000);
    assert!(bank.verify_chain().await.unwrap().valid);
}

#[sqlx::test]
async fn a_payout_with_no_answer_keeps_the_money_held_for_review(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let payout = platform.create_payout(&ctx, "p-1", upi_payout(account, 40_000, "asha@timeout")).await.unwrap();
    assert_eq!(payout.status, "review");
    assert_eq!(balance(&platform, &ctx, account).await, 60_000); // NOT given back: it may have been sent
    assert_eq!(event_types(&platform, &ctx).await, vec!["payout.created", "payout.review"]);
}

#[sqlx::test]
async fn an_operator_can_settle_or_fail_a_payout_that_is_in_review(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let sent = platform.create_payout(&ctx, "a", upi_payout(account, 30_000, "x@timeout")).await.unwrap();
    let not_sent = platform.create_payout(&ctx, "b", upi_payout(account, 20_000, "y@timeout")).await.unwrap();
    let items = platform.review_payouts().await.unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.kind == "payout"));
    assert_eq!(balance(&platform, &ctx, account).await, 50_000);

    // After checking with the bank: the first went out, the second did not.
    platform.resolve_payout_review(sent.id, "confirm_settled").await.unwrap();
    platform.resolve_payout_review(not_sent.id, "mark_failed").await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 70_000);
    assert_eq!(platform.get_payout(&ctx, sent.id).await.unwrap().status, "settled");
    assert_eq!(platform.get_payout(&ctx, not_sent.id).await.unwrap().status, "failed");
    assert!(platform.review_payouts().await.unwrap().is_empty());
    assert_eq!(platform.resolve_payout_review(sent.id, "mark_failed").await.unwrap_err(), BankError::AlreadyResolved);
    assert_eq!(
        platform.resolve_payout_review(Uuid::new_v4(), "mark_failed").await.unwrap_err(),
        BankError::ItemNotFound
    );
    assert!(bank.verify_chain().await.unwrap().valid);

    let third = platform.create_payout(&ctx, "c", upi_payout(account, 1_000, "z@timeout")).await.unwrap();
    assert_eq!(platform.resolve_payout_review(third.id, "bogus").await.unwrap_err(), BankError::InvalidAction);
}

#[sqlx::test]
async fn bank_account_payouts_use_imps_neft_and_rtgs(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 500_000_000).await;
    let to = |n: &str| Destination::BankAccount {
        account_number: n.into(),
        ifsc: "HDFC0001234".into(),
        name: "Asha Rao".into(),
    };
    for (key, rail, amount) in
        [("a", RailKind::Imps, 1_000_000), ("b", RailKind::Neft, 1_000_000), ("c", RailKind::Rtgs, 30_000_000)]
    {
        let p = platform
            .create_payout(
                &ctx,
                key,
                NewPayout { account_id: account, amount_minor: amount, rail, destination: to("123456789012") },
            )
            .await
            .unwrap();
        assert_eq!((p.status.as_str(), p.rail.as_str()), ("settled", rail.as_str()));
    }
    let refused = platform
        .create_payout(
            &ctx,
            "d",
            NewPayout {
                account_id: account,
                amount_minor: 1_000_000,
                rail: RailKind::Imps,
                destination: to("000123456789"),
            },
        )
        .await
        .unwrap();
    assert_eq!(refused.status, "failed");
}

#[sqlx::test]
async fn bad_payouts_are_refused_before_any_money_moves(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let account = funded(&platform, &ctx, "c", 20_000).await;
    let cases = [
        ("k1", upi_payout(account, 20_001, "a@okbank"), BankError::InsufficientFunds),
        ("k2", upi_payout(account, 10_000_001, "a@okbank"), BankError::InvalidRail),
        ("k3", upi_payout(account, 50, "a@okbank"), BankError::InvalidRail),
        ("k4", upi_payout(account, 1_000, "not a vpa"), BankError::InvalidDestination),
        ("", upi_payout(account, 1_000, "a@okbank"), BankError::IdempotencyKeyRequired),
        (
            "k6",
            NewPayout { account_id: account, amount_minor: 1_000, rail: RailKind::Imps, destination: vpa("a@okbank") },
            BankError::InvalidDestination,
        ),
    ];
    for (key, request, expected) in cases {
        assert_eq!(platform.create_payout(&ctx, key, request).await.unwrap_err(), expected, "key {key:?}");
    }
    assert_eq!(balance(&platform, &ctx, account).await, 20_000);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM payouts").fetch_one(&pool).await.unwrap();
    assert_eq!(rows, 0);

    // Non-rupee accounts cannot use the Indian rails.
    let customer = platform.create_customer(&ctx, "usd", "Ben").await.unwrap();
    let usd = platform.create_account(&ctx, customer.id, "USD", None).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "k7", upi_payout(usd.id, 1_000, "a@okbank")).await.unwrap_err(),
        BankError::InvalidRail
    );
}

#[sqlx::test]
async fn retrying_a_payout_never_sends_money_twice(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let first = platform.create_payout(&ctx, "same", upi_payout(account, 30_000, "asha@okbank")).await.unwrap();
    let second = platform.create_payout(&ctx, "same", upi_payout(account, 30_000, "asha@okbank")).await.unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(balance(&platform, &ctx, account).await, 70_000);
    assert_eq!(
        platform.create_payout(&ctx, "same", upi_payout(account, 31_000, "asha@okbank")).await.unwrap_err(),
        BankError::IdempotencyConflict
    );
    assert_eq!(
        platform.create_payout(&ctx, "same", upi_payout(account, 30_000, "other@okbank")).await.unwrap_err(),
        BankError::IdempotencyConflict
    );
    // Another client may use the same key freely.
    let rival = new_context(&platform, "Rival", Mode::Test).await;
    let theirs = funded(&platform, &rival, "c", 100_000).await;
    assert!(platform.create_payout(&rival, "same", upi_payout(theirs, 30_000, "asha@okbank")).await.is_ok());
}

#[sqlx::test]
async fn simultaneous_retries_of_one_payout_send_it_once(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (platform, ctx) = (platform.clone(), ctx.clone());
            tokio::spawn(async move {
                platform.create_payout(&ctx, "same", upi_payout(account, 10_000, "asha@okbank")).await
            })
        })
        .collect();
    let mut ids = std::collections::HashSet::new();
    for h in handles {
        ids.insert(h.await.unwrap().unwrap().id);
    }
    assert_eq!(ids.len(), 1);
    assert_eq!(balance(&platform, &ctx, account).await, 90_000);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM payouts").fetch_one(&pool).await.unwrap();
    assert_eq!(rows, 1);
}

#[sqlx::test]
async fn live_mode_with_no_bank_connected_refuses_and_moves_nothing(pool: PgPool) {
    let (platform, bank, test) = setup(pool).await;
    let live = context_for(&platform, test.tenant_id, Mode::Live).await;
    let customer = platform.create_customer(&live, "c", "Asha").await.unwrap();
    let account = platform.create_account(&live, customer.id, "INR", None).await.unwrap();
    bank.deposit(account.id, 100_000).await.unwrap(); // real money would arrive through a collection
    assert_eq!(
        platform.create_payout(&live, "p", upi_payout(account.id, 1_000, "a@okbank")).await.unwrap_err(),
        BankError::RailNotConfigured
    );
    let ask = NewCollection { account_id: account.id, amount_minor: 1_000, payer_vpa: "p@okbank".into() };
    assert_eq!(platform.create_collection(&live, "c", ask).await.unwrap_err(), BankError::RailNotConfigured);
    assert_eq!(balance(&platform, &live, account.id).await, 100_000);
}

// ======================= collections =======================

fn ask(account_id: Uuid, amount: Cents, payer: &str) -> NewCollection {
    NewCollection { account_id, amount_minor: amount, payer_vpa: payer.into() }
}

#[sqlx::test]
async fn a_collection_the_payer_approves_credits_the_account(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 0).await;
    let c = platform.create_collection(&ctx, "c-1", ask(account, 25_000, "payer@okbank")).await.unwrap();
    assert_eq!(c.status, "succeeded");
    assert_eq!(balance(&platform, &ctx, account).await, 25_000);
    assert_eq!(event_types(&platform, &ctx).await, vec!["collection.created", "collection.succeeded"]);
    assert_eq!(platform.create_collection(&ctx, "c-1", ask(account, 25_000, "payer@okbank")).await.unwrap().id, c.id);
    assert_eq!(balance(&platform, &ctx, account).await, 25_000);
    assert_eq!(
        platform.create_collection(&ctx, "c-1", ask(account, 26_000, "payer@okbank")).await.unwrap_err(),
        BankError::IdempotencyConflict
    );
    assert!(bank.verify_chain().await.unwrap().valid);
}

#[sqlx::test]
async fn a_pending_collection_credits_once_when_approved_and_never_when_declined(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 0).await;
    let c = platform.create_collection(&ctx, "c-1", ask(account, 25_000, "payer@pending")).await.unwrap();
    assert_eq!((c.status.as_str(), balance(&platform, &ctx, account).await), ("pending", 0));
    platform.sandbox_resolve_collection(&ctx, c.id, true).await.unwrap();
    platform.sandbox_resolve_collection(&ctx, c.id, true).await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 25_000);

    let declined = platform.create_collection(&ctx, "c-2", ask(account, 9_000, "payer@pending")).await.unwrap();
    assert_eq!(platform.sandbox_resolve_collection(&ctx, declined.id, false).await.unwrap().status, "failed");
    assert_eq!(balance(&platform, &ctx, account).await, 25_000);

    let refused = platform.create_collection(&ctx, "c-3", ask(account, 9_000, "payer@fail")).await.unwrap();
    assert_eq!(refused.status, "failed");
}

#[sqlx::test]
async fn unanswered_requests_expire_and_a_late_payment_still_credits(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 0).await;
    let c = platform.create_collection(&ctx, "c-1", ask(account, 25_000, "payer@pending")).await.unwrap();
    assert_eq!(platform.expire_collections(c.created_at + 100).await.unwrap(), 0);
    assert_eq!(platform.expire_collections(c.created_at + 1_800).await.unwrap(), 1);
    assert_eq!(platform.get_collection(&ctx, c.id).await.unwrap().status, "expired");

    platform.sandbox_resolve_collection(&ctx, c.id, true).await.unwrap(); // the payer paid after all
    assert_eq!(balance(&platform, &ctx, account).await, 25_000);
    let events = platform.events(&ctx, 10, None).await.unwrap();
    let success = events.iter().find(|e| e.event_type == "collection.succeeded").unwrap();
    assert_eq!(success.payload["data"]["object"]["late"], true);
}

#[sqlx::test]
async fn collections_need_a_rupee_account_and_a_valid_payer(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "c", 0).await;
    let customer = platform.create_customer(&ctx, "u", "Ben").await.unwrap();
    let usd = platform.create_account(&ctx, customer.id, "USD", None).await.unwrap();
    assert_eq!(
        platform.create_collection(&ctx, "a", ask(usd.id, 1_000, "p@okbank")).await.unwrap_err(),
        BankError::InvalidRail
    );
    assert_eq!(
        platform.create_collection(&ctx, "b", ask(account, 1_000, "bad vpa")).await.unwrap_err(),
        BankError::InvalidDestination
    );
    assert_eq!(
        platform.create_collection(&ctx, "c", ask(account, 10_000_001, "p@okbank")).await.unwrap_err(),
        BankError::InvalidRail
    );
    assert_eq!(
        platform.create_collection(&ctx, "", ask(account, 1_000, "p@okbank")).await.unwrap_err(),
        BankError::IdempotencyKeyRequired
    );
}

// ======================= a real bank (a fake one standing in) =======================

/// Plays a partner bank's adapter: accepts everything, answers later by callback.
/// Callbacks look like  "settled:<id>", "failed:<id>", "paid:<id>"  with header x-sig: good.
struct FakeBankRail;

#[async_trait]
impl Rail for FakeBankRail {
    fn name(&self) -> &'static str {
        "fakebank"
    }
    async fn submit_payout(&self, _request: &PayoutRequest) -> Result<RailAck, crate::rails::RailError> {
        Ok(RailAck::Accepted { reference: "FB-PAYOUT-1".into() })
    }
    async fn request_collection(&self, _request: &CollectionRequest) -> Result<RailAck, crate::rails::RailError> {
        Ok(RailAck::Accepted { reference: "FB-COLLECT-1".into() })
    }
    fn parse_callback(&self, headers: &HeaderMap, body: &[u8]) -> Result<RailEvent, crate::rails::RailError> {
        use crate::rails::RailError::Rejected;
        if headers.get("x-sig").and_then(|v| v.to_str().ok()) != Some("good") {
            return Err(Rejected("bad signature".into()));
        }
        let text = String::from_utf8_lossy(body);
        let (kind, id) = text.split_once(':').ok_or(Rejected("shape".into()))?;
        let id = Uuid::parse_str(id.trim()).map_err(|_| Rejected("id".into()))?;
        Ok(match kind {
            "settled" => RailEvent::PayoutSettled { payout_id: id, reference: "FB-DONE".into() },
            "failed" => RailEvent::PayoutFailed { payout_id: id, reason: "bank said no".into() },
            "paid" => RailEvent::CollectionSucceeded { collection_id: id, reference: "FB-PAID".into() },
            _ => return Err(Rejected("kind".into())),
        })
    }
}

#[sqlx::test]
async fn live_mode_works_through_a_registered_bank_adapter_and_its_callbacks(pool: PgPool) {
    let bank = Bank::new(pool.clone()).await.unwrap();
    let mut rails = Rails::new();
    rails.register_live(RailKind::Upi, Arc::new(FakeBankRail));
    let platform = with_rails(&pool, &bank, rails, true);
    let tenant = platform.create_tenant("Acme", None).await.unwrap();
    let live = context_for(&platform, tenant.id, Mode::Live).await;
    let customer = platform.create_customer(&live, "c", "Asha").await.unwrap();
    let account = platform.create_account(&live, customer.id, "INR", None).await.unwrap().id;

    // Money arrives: the payer approves in their app, the bank calls us.
    let collection = platform.create_collection(&live, "in-1", ask(account, 50_000, "payer@okbank")).await.unwrap();
    assert_eq!((collection.status.as_str(), collection.rail_reference.as_deref()), ("pending", Some("FB-COLLECT-1")));
    let mut good = HeaderMap::new();
    good.insert("x-sig", "good".parse().unwrap());
    let paid = format!("paid:{}", collection.id);
    platform.handle_rail_callback("fakebank", &good, paid.as_bytes()).await.unwrap();
    platform.handle_rail_callback("fakebank", &good, paid.as_bytes()).await.unwrap(); // the bank retries
    assert_eq!(balance(&platform, &live, account).await, 50_000);

    // Money leaves: accepted now, settled by callback.
    let payout = platform.create_payout(&live, "out-1", upi_payout(account, 20_000, "asha@okbank")).await.unwrap();
    assert_eq!((payout.status.as_str(), payout.livemode), ("processing", true));
    platform.handle_rail_callback("fakebank", &good, format!("settled:{}", payout.id).as_bytes()).await.unwrap();
    assert_eq!(platform.get_payout(&live, payout.id).await.unwrap().status, "settled");

    // And one the bank refuses afterwards.
    let second = platform.create_payout(&live, "out-2", upi_payout(account, 10_000, "asha@okbank")).await.unwrap();
    platform.handle_rail_callback("fakebank", &good, format!("failed:{}", second.id).as_bytes()).await.unwrap();
    assert_eq!(balance(&platform, &live, account).await, 30_000);

    // A message that is not provably from the bank is refused, and an unknown rail does not exist.
    let forged = platform.handle_rail_callback("fakebank", &HeaderMap::new(), paid.as_bytes()).await;
    assert_eq!(forged.unwrap_err(), BankError::BadSignature);
    assert_eq!(platform.handle_rail_callback("nobank", &good, b"x").await.unwrap_err(), BankError::ItemNotFound);
    assert_eq!(platform.handle_rail_callback("simulator", &good, b"x").await.unwrap_err(), BankError::ItemNotFound);
    assert!(bank.verify_chain().await.unwrap().valid);
}

// ======================= events and webhooks =======================

/// A pretend client server that records every webhook it receives.
struct Receiver {
    url: String,
    seen: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    status: Arc<AtomicU16>,
}

async fn spawn_receiver(status: u16) -> Receiver {
    let seen: Arc<Mutex<Vec<(HeaderMap, Bytes)>>> = Arc::default();
    let code = Arc::new(AtomicU16::new(status));
    let (seen_in, code_in) = (seen.clone(), code.clone());
    let app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, body: Bytes| {
            let (seen, code) = (seen_in.clone(), code_in.clone());
            async move {
                seen.lock().unwrap().push((headers, body));
                StatusCode::from_u16(code.load(Ordering::SeqCst)).unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Receiver { url: format!("http://{addr}/hook"), seen, status: code }
}

#[sqlx::test]
async fn events_are_listed_for_catching_up_and_skipped_when_there_is_no_webhook_url(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let account = funded(&platform, &ctx, "c", 100_000).await;
    platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@okbank")).await.unwrap();
    let events = platform.events(&ctx, 10, None).await.unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e.status == "skipped"));
    assert_eq!(events[0].payload["type"], "payout.settled");
    assert_eq!(events[0].payload["livemode"], false);
    assert!(events[0].seq > events[1].seq);
    let older = platform.events(&ctx, 10, Some(events[0].seq)).await.unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].event_type, "payout.created");
}

#[sqlx::test]
async fn webhooks_are_delivered_signed_and_verifiable(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let receiver = spawn_receiver(200).await;
    platform.set_webhook_url(ctx.tenant_id, Some(&receiver.url)).await.unwrap();
    let account = funded(&platform, &ctx, "c", 100_000).await;
    platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@okbank")).await.unwrap();

    let sender = Webhooks::new(pool.clone(), platform.master_key(), true).unwrap();
    let now = now_secs() as i64;
    assert_eq!(sender.dispatch_due(now).await.unwrap(), 2); // payout.created and payout.settled (the funding was a sandbox deposit)
    assert_eq!(sender.dispatch_due(now).await.unwrap(), 0); // nothing left to send

    let secret = platform.webhook_secret(ctx.tenant_id).await.unwrap();
    let seen: Vec<(HeaderMap, Bytes)> = receiver.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    for (headers, body) in seen.iter() {
        let header = headers.get("x-bank-signature").unwrap().to_str().unwrap();
        assert!(verify_signature_header(&secret, header, body, now));
        assert!(!verify_signature_header("a-different-secret", header, body, now));
        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(headers.get("x-bank-event-id").unwrap().to_str().unwrap(), payload["id"].as_str().unwrap());
    }
    let statuses: Vec<String> = platform.events(&ctx, 10, None).await.unwrap().into_iter().map(|e| e.status).collect();
    assert!(statuses.iter().all(|s| s == "delivered"));
}

#[sqlx::test]
async fn a_failing_receiver_is_retried_with_growing_delays_then_given_up_on(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    let receiver = spawn_receiver(500).await;
    platform.set_webhook_url(ctx.tenant_id, Some(&receiver.url)).await.unwrap();
    let account = funded(&platform, &ctx, "c", 100_000).await;
    platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@fail")).await.unwrap();
    let sender = Webhooks::new(pool.clone(), platform.master_key(), true).unwrap();

    let mut now = now_secs() as i64;
    assert_eq!(sender.dispatch_due(now).await.unwrap(), 2);
    let next: Vec<i64> =
        sqlx::query_scalar("SELECT next_attempt_at FROM webhook_events ORDER BY id").fetch_all(&pool).await.unwrap();
    assert!(next.iter().all(|n| *n == now + 30), "first retry in 30 s");
    assert_eq!(sender.dispatch_due(now + 10).await.unwrap(), 0, "not yet");

    // The receiver recovers: the next attempt delivers both.
    receiver.status.store(200, Ordering::SeqCst);
    now += 31;
    assert_eq!(sender.dispatch_due(now).await.unwrap(), 2);
    let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_events WHERE status = 'delivered'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(delivered, 2);

    // A receiver that never recovers: after 12 attempts the event is marked failed.
    receiver.status.store(500, Ordering::SeqCst);
    let account2 = funded(&platform, &ctx, "d", 1_000).await;
    platform.create_payout(&ctx, "p2", upi_payout(account2, 500, "a@okbank")).await.unwrap();
    for _ in 0..12 {
        now += 7 * 3600;
        sender.dispatch_due(now).await.unwrap();
    }
    let failed: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_events WHERE status = 'failed'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(failed, 2);
    let attempts: Vec<i32> = sqlx::query_scalar("SELECT attempts FROM webhook_events WHERE status = 'failed'")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(attempts.iter().all(|a| *a == 12));
}

#[sqlx::test]
async fn rotating_the_secret_invalidates_the_old_one(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let old = platform.webhook_secret(ctx.tenant_id).await.unwrap();
    let new = platform.rotate_webhook_secret(ctx.tenant_id).await.unwrap();
    assert_ne!(old, new);
    assert_eq!(platform.webhook_secret(ctx.tenant_id).await.unwrap(), new);
    assert_eq!(platform.rotate_webhook_secret(Uuid::new_v4()).await.unwrap_err(), BankError::ItemNotFound);
}

#[sqlx::test]
async fn webhook_urls_are_checked_when_they_are_set(pool: PgPool) {
    let bank = Bank::new(pool.clone()).await.unwrap();
    let strict = with_rails(&pool, &bank, Rails::new(), false);
    assert_eq!(
        strict.create_tenant("Bad", Some("http://example.com/hook")).await.unwrap_err(),
        BankError::InvalidWebhookUrl
    );
    assert_eq!(
        strict.create_tenant("Bad", Some("https://169.254.169.254/latest")).await.unwrap_err(),
        BankError::InvalidWebhookUrl
    );
    let tenant = strict.create_tenant("Good", Some("https://hooks.example.com/bank")).await.unwrap();
    assert_eq!(
        strict.set_webhook_url(tenant.id, Some("https://localhost/x")).await.unwrap_err(),
        BankError::InvalidWebhookUrl
    );
    strict.set_webhook_url(tenant.id, None).await.unwrap();
}

// ======================= account controls =======================

#[sqlx::test]
async fn a_frozen_account_takes_money_in_but_sends_nothing_out(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 100_000).await;
    let other = funded(&platform, &ctx, "b", 0).await;
    let frozen = platform.freeze_account(&ctx, account, "suspected fraud").await.unwrap();
    assert_eq!((frozen.status.as_str(), frozen.frozen_reason.as_deref()), ("frozen", Some("suspected fraud")));

    assert_eq!(
        platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@okbank")).await.unwrap_err(),
        BankError::AccountFrozen
    );
    assert_eq!(platform.transfer(&ctx, account, other, 1_000, None).await.unwrap_err(), BankError::AccountFrozen);
    let owner = platform.account_in_scope(&ctx, account).await.unwrap().user_id;
    assert_eq!(bank.withdraw(owner, account, 1_000).await.unwrap_err(), BankError::AccountFrozen);
    // Money can still arrive, and the bank's own actions (refunds, chargebacks, recovery) are never blocked.
    platform.sandbox_fund(&ctx, account, 500).await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 100_500);
    {
        let mut tx = bank.pool().begin().await.unwrap();
        crate::receivables::create_and_sweep(&mut tx, account, 100_500, "dispute", "test").await.unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(balance(&platform, &ctx, account).await, 0);

    platform.unfreeze_account(&ctx, account).await.unwrap();
    assert_eq!(platform.account_in_scope(&ctx, account).await.unwrap().status, "active");
    assert!(event_types(&platform, &ctx).await.contains(&"account.frozen".to_string()));
}

#[sqlx::test]
async fn what_the_operator_froze_the_client_cannot_unfreeze(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 10_000).await;
    platform.operator_set_frozen(account, true, Some("court order")).await.unwrap();
    assert_eq!(platform.unfreeze_account(&ctx, account).await.unwrap_err(), BankError::FrozenByOperator);
    assert_eq!(
        platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@okbank")).await.unwrap_err(),
        BankError::AccountFrozen
    );
    platform.operator_set_frozen(account, false, None).await.unwrap();
    assert!(platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@okbank")).await.is_ok());
}

#[sqlx::test]
async fn per_payment_and_daily_limits_hold_and_reversals_free_the_allowance(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 1_000_000).await;
    platform.set_limits(&ctx, account, Some(300_000), Some(500_000)).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "big", upi_payout(account, 300_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    platform.create_payout(&ctx, "p1", upi_payout(account, 300_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "p2", upi_payout(account, 200_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    // A refused payout is returned and does not use up the day's allowance.
    platform.create_payout(&ctx, "p3", upi_payout(account, 200_000, "a@fail")).await.unwrap();
    platform.create_payout(&ctx, "p4", upi_payout(account, 200_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "p5", upi_payout(account, 1_000, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    // Limits can be cleared.
    platform.set_limits(&ctx, account, None, None).await.unwrap();
    platform.create_payout(&ctx, "p6", upi_payout(account, 1_000, "a@okbank")).await.unwrap();
    assert_eq!(platform.set_limits(&ctx, account, Some(0), None).await.unwrap_err(), BankError::InvalidAmount);
}

#[sqlx::test]
async fn simultaneous_payouts_cannot_slip_past_a_daily_limit(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 1_000_000).await;
    platform.set_limits(&ctx, account, None, Some(250_000)).await.unwrap();
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let (platform, ctx) = (platform.clone(), ctx.clone());
            tokio::spawn(async move {
                platform.create_payout(&ctx, &format!("k{i}"), upi_payout(account, 100_000, "a@okbank")).await
            })
        })
        .collect();
    let mut accepted = 0;
    for h in handles {
        if h.await.unwrap().is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 2);
    assert_eq!(balance(&platform, &ctx, account).await, 800_000);
}

/// The customer's id IS the user id the bank uses.
async fn user_of(_platform: &Platform, customer: Uuid) -> Uuid {
    customer
}

/// A customer with several accounts, funded, in the given currencies. Returns (customer id, account ids).
async fn customer_with_accounts(platform: &Platform, ctx: &TenantContext, currencies: &[&str]) -> (Uuid, Vec<Uuid>) {
    let customer = platform.create_customer(ctx, "multi", "Asha Rao").await.unwrap();
    let mut accounts = vec![];
    for currency in currencies {
        let account = platform.create_account(ctx, customer.id, currency, None).await.unwrap();
        platform.sandbox_fund(ctx, account.id, 1_000_000).await.unwrap();
        accounts.push(account.id);
    }
    (customer.id, accounts)
}

#[sqlx::test]
async fn a_customer_cap_covers_all_their_accounts_in_the_same_currency_only(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let (customer, accounts) = customer_with_accounts(&platform, &ctx, &["INR", "INR", "USD"]).await;
    let c = platform.set_customer_limit(&ctx, customer, Some(500_000)).await.unwrap();
    assert_eq!(c.daily_limit_minor, Some(500_000));
    assert_eq!(platform.get_customer(&ctx, customer).await.unwrap().daily_limit_minor, Some(500_000));

    // 300,000 from the first account, then 200,001 from the SECOND account: the customer is over the cap together.
    platform.create_payout(&ctx, "p1", upi_payout(accounts[0], 300_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "p2", upi_payout(accounts[1], 200_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    platform.create_payout(&ctx, "p3", upi_payout(accounts[1], 200_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "p4", upi_payout(accounts[0], 1_000, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded,
        "the cap is used up"
    );
    // The USD account is a different currency, so the INR cap does not count it: a USD withdrawal under the cap still works even though INR is used up,
    // while a further INR withdrawal is still refused.
    let (bank, user) = (&platform.bank, user_of(&platform, customer).await);
    let r = bank.withdraw(user, accounts[2], 400_000).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(bank.withdraw(user, accounts[0], 1_000).await.unwrap_err(), BankError::LimitExceeded);
}

#[sqlx::test]
async fn a_customer_cap_can_be_cleared_and_must_be_positive(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let (customer, accounts) = customer_with_accounts(&platform, &ctx, &["INR", "INR"]).await;
    platform.set_customer_limit(&ctx, customer, Some(100_000)).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "big", upi_payout(accounts[0], 100_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    assert_eq!(platform.set_customer_limit(&ctx, customer, Some(0)).await.unwrap_err(), BankError::InvalidAmount);
    assert_eq!(platform.set_customer_limit(&ctx, customer, Some(-5)).await.unwrap_err(), BankError::InvalidAmount);
    let cleared = platform.set_customer_limit(&ctx, customer, None).await.unwrap();
    assert_eq!(cleared.daily_limit_minor, None);
    platform.create_payout(&ctx, "ok", upi_payout(accounts[1], 500_000, "a@okbank")).await.unwrap();
}

#[sqlx::test]
async fn one_client_cannot_set_another_clients_customer_cap(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let other = new_context(&platform, "Other Co", Mode::Test).await;
    let (customer, _) = customer_with_accounts(&platform, &ctx, &["INR"]).await;
    assert!(platform.set_customer_limit(&other, customer, Some(1)).await.is_err());
    assert_eq!(platform.get_customer(&ctx, customer).await.unwrap().daily_limit_minor, None);
}

#[sqlx::test]
async fn simultaneous_payouts_from_different_accounts_cannot_slip_past_a_customer_cap(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let (customer, accounts) = customer_with_accounts(&platform, &ctx, &["INR", "INR", "INR"]).await;
    platform.set_customer_limit(&ctx, customer, Some(250_000)).await.unwrap();
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let (platform, ctx) = (platform.clone(), ctx.clone());
            let account = accounts[i % 3];
            tokio::spawn(async move {
                platform.create_payout(&ctx, &format!("k{i}"), upi_payout(account, 100_000, "a@okbank")).await
            })
        })
        .collect();
    let mut accepted = 0;
    for h in handles {
        if h.await.unwrap().is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 2, "each account is under its own limits, but together only two fit under 250,000");
}

#[sqlx::test]
async fn customers_without_kyc_get_the_clients_low_cap_and_verification_lifts_it(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    platform
        .set_tenant_limits(
            ctx.tenant_id,
            TenantLimits { unverified_daily_limit_minor: Some(50_000), ..Default::default() },
        )
        .await
        .unwrap();
    let customer = platform.create_customer(&ctx, "k", "Kiran").await.unwrap();
    assert_eq!(customer.kyc_status, "unverified");
    let account = platform.create_account(&ctx, customer.id, "INR", None).await.unwrap().id;
    platform.sandbox_fund(&ctx, account, 1_000_000).await.unwrap();

    platform.create_payout(&ctx, "a", upi_payout(account, 40_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "b", upi_payout(account, 20_000, "a@okbank")).await.unwrap_err(),
        BankError::KycRequired
    );
    platform.set_kyc_status(&ctx, customer.id, "verified").await.unwrap();
    platform.create_payout(&ctx, "b", upi_payout(account, 20_000, "a@okbank")).await.unwrap();
    assert!(event_types(&platform, &ctx).await.contains(&"customer.kyc_updated".to_string()));
    assert_eq!(platform.set_kyc_status(&ctx, customer.id, "maybe").await.unwrap_err(), BankError::InvalidAction);
}

#[sqlx::test]
async fn rejecting_kyc_freezes_every_account_of_the_customer(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let customer = platform.create_customer(&ctx, "k", "Kiran").await.unwrap();
    let a = platform.create_account(&ctx, customer.id, "INR", None).await.unwrap().id;
    let b = platform.create_account(&ctx, customer.id, "INR", None).await.unwrap().id;
    platform.set_kyc_status(&ctx, customer.id, "rejected").await.unwrap();
    for id in [a, b] {
        assert_eq!(platform.account_in_scope(&ctx, id).await.unwrap().status, "frozen");
    }
}

#[sqlx::test]
async fn client_wide_payout_limits_apply_across_all_its_accounts(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    platform
        .set_tenant_limits(
            ctx.tenant_id,
            TenantLimits {
                max_payout_minor: Some(200_000),
                daily_payout_limit_minor: Some(300_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let a = funded(&platform, &ctx, "a", 1_000_000).await;
    let b = funded(&platform, &ctx, "b", 1_000_000).await;
    assert_eq!(
        platform.create_payout(&ctx, "x", upi_payout(a, 200_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    platform.create_payout(&ctx, "p1", upi_payout(a, 200_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform.create_payout(&ctx, "p2", upi_payout(b, 100_001, "a@okbank")).await.unwrap_err(),
        BankError::LimitExceeded
    );
    platform.create_payout(&ctx, "p3", upi_payout(b, 100_000, "a@okbank")).await.unwrap();
    // Another client is not affected.
    let rival = new_context(&platform, "Rival", Mode::Test).await;
    let theirs = funded(&platform, &rival, "a", 1_000_000).await;
    platform.create_payout(&rival, "p1", upi_payout(theirs, 900_000, "a@okbank")).await.unwrap();
    assert_eq!(
        platform
            .set_tenant_limits(ctx.tenant_id, TenantLimits { max_payout_minor: Some(0), ..Default::default() })
            .await
            .unwrap_err(),
        BankError::InvalidRequest
    );
}

#[sqlx::test]
async fn a_per_client_rate_cap_reaches_the_request_context(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    assert_eq!(ctx.rate_limit_per_min, None);
    platform
        .set_tenant_limits(ctx.tenant_id, TenantLimits { api_rate_limit_per_min: Some(60), ..Default::default() })
        .await
        .unwrap();
    let (_, key) = platform.create_api_key(ctx.tenant_id, "second", Mode::Test).await.unwrap();
    assert_eq!(platform.authenticate(&key, 1_000).await.unwrap().rate_limit_per_min, Some(60));
}

#[sqlx::test]
async fn closing_needs_a_zero_balance_and_nothing_in_flight_and_a_closed_account_takes_no_money(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 10_000).await;
    let other = funded(&platform, &ctx, "b", 0).await;
    assert_eq!(platform.close_account(&ctx, account).await.unwrap_err(), BankError::AccountNotEmpty);
    let held = platform.create_payout(&ctx, "p", upi_payout(account, 10_000, "a@timeout")).await.unwrap();
    assert_eq!(held.status, "review");
    assert_eq!(platform.close_account(&ctx, account).await.unwrap_err(), BankError::AccountNotEmpty); // payout still in flight
    platform.resolve_payout_review(held.id, "confirm_settled").await.unwrap();
    assert_eq!(platform.close_account(&ctx, account).await.unwrap().status, "closed");

    assert_eq!(platform.transfer(&ctx, other, account, 1, None).await.unwrap_err(), BankError::AccountClosed);
    platform.sandbox_fund(&ctx, other, 500).await.unwrap();
    assert_eq!(platform.transfer(&ctx, other, account, 100, None).await.unwrap_err(), BankError::AccountClosed);
    assert_eq!(platform.sandbox_fund(&ctx, account, 100).await.unwrap_err(), BankError::AccountClosed);
    assert_eq!(
        platform.create_payout(&ctx, "q", upi_payout(account, 100, "a@okbank")).await.unwrap_err(),
        BankError::AccountClosed
    );
    assert_eq!(platform.unfreeze_account(&ctx, account).await.unwrap_err(), BankError::AccountClosed);
}

#[sqlx::test]
async fn a_client_can_list_its_customers_and_accounts_and_only_its_own(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let rival = new_context(&platform, "Rival", Mode::Test).await;
    for r in ["a", "b", "c"] {
        funded(&platform, &ctx, r, 1).await;
    }
    funded(&platform, &rival, "x", 1).await;
    assert_eq!(platform.list_customers(&ctx, 10, None).await.unwrap().len(), 3);
    assert_eq!(platform.list_accounts(&ctx, 10, None).await.unwrap().len(), 3);
    assert_eq!(platform.list_accounts(&ctx, 2, None).await.unwrap().len(), 2);
    assert_eq!(platform.list_customers(&rival, 10, None).await.unwrap().len(), 1);
}

// ======================= fees =======================

fn rule(fixed: Cents, bps: u32) -> FeeRule {
    FeeRule { fixed_minor: fixed, bps, min_minor: 0, max_minor: None }
}

async fn charge_for(platform: &Platform, ctx: &TenantContext, mode: &str, rules: &[(&str, FeeRule)]) {
    let schedule =
        FeeSchedule { mode: mode.into(), rules: rules.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() };
    platform.set_fee_schedule(ctx.tenant_id, schedule).await.unwrap();
}

async fn fee_account_balance(pool: &PgPool) -> Cents {
    sqlx::query_scalar("SELECT COALESCE(SUM(balance_minor), 0)::bigint FROM accounts WHERE owner = 'Platform fees'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn deduct_mode_takes_the_fee_with_the_payout_and_gives_it_back_if_the_payout_fails(pool: PgPool) {
    let (platform, bank, ctx) = setup(pool.clone()).await;
    charge_for(&platform, &ctx, "deduct", &[("upi", rule(200, 100))]).await; // 2.00 + 1%
    let account = funded(&platform, &ctx, "a", 100_000).await;

    let quote = platform.quote_fee(&ctx, "upi", 50_000).await.unwrap();
    assert_eq!((quote.fee_minor, quote.mode.as_str()), (700, "deduct"));
    let ok = platform.create_payout(&ctx, "p1", upi_payout(account, 50_000, "a@okbank")).await.unwrap();
    assert_eq!(ok.fee_minor, 700);
    assert_eq!(balance(&platform, &ctx, account).await, 100_000 - 50_000 - 700);
    assert_eq!(fee_account_balance(&pool).await, 700);

    let refused = platform.create_payout(&ctx, "p2", upi_payout(account, 20_000, "a@fail")).await.unwrap();
    assert_eq!(refused.status, "failed");
    assert_eq!(balance(&platform, &ctx, account).await, 100_000 - 50_000 - 700); // payout AND fee returned
    assert_eq!(fee_account_balance(&pool).await, 700);

    // A retry of the first payout is not charged again.
    platform.create_payout(&ctx, "p1", upi_payout(account, 50_000, "a@okbank")).await.unwrap();
    assert_eq!(fee_account_balance(&pool).await, 700);
    assert!(bank.verify_chain().await.unwrap().valid);
}

#[sqlx::test]
async fn the_account_must_cover_the_payout_and_its_fee(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    charge_for(&platform, &ctx, "deduct", &[("upi", rule(500, 0))]).await;
    let account = funded(&platform, &ctx, "a", 10_000).await;
    assert_eq!(
        platform.create_payout(&ctx, "p", upi_payout(account, 9_600, "a@okbank")).await.unwrap_err(),
        BankError::InsufficientFunds
    );
    assert_eq!(balance(&platform, &ctx, account).await, 10_000);
    platform.create_payout(&ctx, "p", upi_payout(account, 9_500, "a@okbank")).await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 0);
}

#[sqlx::test]
async fn invoice_mode_moves_no_money_but_totals_fees_for_billing(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    charge_for(&platform, &ctx, "invoice", &[("upi", rule(100, 0)), ("collect", rule(0, 50))]).await;
    let account = funded(&platform, &ctx, "a", 100_000).await;
    platform.create_payout(&ctx, "p1", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    platform.create_payout(&ctx, "p2", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    platform.create_payout(&ctx, "p3", upi_payout(account, 10_000, "a@fail")).await.unwrap(); // failed: fee reversed
    platform.create_collection(&ctx, "c1", ask(account, 200_000, "p@okbank")).await.unwrap();
    assert_eq!(balance(&platform, &ctx, account).await, 100_000 - 20_000 + 200_000); // no fee was deducted
    assert_eq!(fee_account_balance(&pool).await, 0);

    let lines = platform.billing(&ctx, 0, i64::MAX).await.unwrap();
    let upi = lines.iter().find(|l| l.rail == "upi").unwrap();
    assert_eq!((upi.count, upi.volume_minor, upi.fees_minor, upi.reversed_minor), (2, 20_000, 200, 100));
    let collect = lines.iter().find(|l| l.rail == "collect").unwrap();
    assert_eq!((collect.count, collect.fees_minor), (1, 1_000)); // 0.5% of 2,000.00
                                                                 // Test-mode fees are not billed to anyone: the operator invoice only counts live money.
    assert!(platform.operator_billing(0, i64::MAX).await.unwrap().is_empty());
}

#[sqlx::test]
async fn deduct_mode_on_collections_never_charges_more_than_arrived(pool: PgPool) {
    let (platform, _, ctx) = setup(pool.clone()).await;
    charge_for(&platform, &ctx, "deduct", &[("collect", rule(150, 0))]).await;
    let account = funded(&platform, &ctx, "a", 0).await;
    let c = platform.create_collection(&ctx, "c1", ask(account, 1_000, "p@okbank")).await.unwrap();
    assert_eq!(c.fee_minor, 150);
    assert_eq!(balance(&platform, &ctx, account).await, 850);
    assert_eq!(fee_account_balance(&pool).await, 150);
    charge_for(&platform, &ctx, "deduct", &[("collect", rule(5_000, 0))]).await;
    let tiny = platform.create_collection(&ctx, "c2", ask(account, 1_000, "p@okbank")).await.unwrap();
    assert_eq!(tiny.fee_minor, 0, "a fee bigger than the payment is waived");
}

#[sqlx::test]
async fn fee_schedules_are_validated_and_replace_the_old_one(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let bad =
        |mode: &str, rail: &str, r: FeeRule| FeeSchedule { mode: mode.into(), rules: [(rail.to_string(), r)].into() };
    assert_eq!(
        platform.set_fee_schedule(ctx.tenant_id, bad("sometimes", "upi", rule(1, 1))).await.unwrap_err(),
        BankError::InvalidRequest
    );
    assert_eq!(
        platform.set_fee_schedule(ctx.tenant_id, bad("deduct", "swift", rule(1, 1))).await.unwrap_err(),
        BankError::InvalidRequest
    );
    assert_eq!(
        platform.set_fee_schedule(ctx.tenant_id, bad("deduct", "upi", rule(1, 10_001))).await.unwrap_err(),
        BankError::InvalidRequest
    );
    assert_eq!(
        platform.set_fee_schedule(Uuid::new_v4(), bad("none", "upi", rule(1, 1))).await.unwrap_err(),
        BankError::ItemNotFound
    );
    charge_for(&platform, &ctx, "deduct", &[("upi", rule(100, 0)), ("imps", rule(300, 0))]).await;
    charge_for(&platform, &ctx, "invoice", &[("neft", rule(900, 0))]).await;
    let now = platform.fee_schedule(ctx.tenant_id).await.unwrap();
    assert_eq!((now.mode.as_str(), now.rules.len()), ("invoice", 1));
    assert_eq!(platform.quote_fee(&ctx, "upi", 1_000).await.unwrap().fee_minor, 0);
}

// ======================= several banks =======================

#[derive(Clone, Copy)]
enum Behave {
    Settle,
    Accept,
    NotSent,
    Unavailable,
    Reject,
}

/// A bank that always answers the same way, and counts how often it was asked.
struct Scripted {
    name: &'static str,
    behave: Behave,
    asked: Arc<std::sync::atomic::AtomicUsize>,
}

impl Scripted {
    fn answer(&self) -> Result<RailAck, crate::rails::RailError> {
        use crate::rails::RailError::*;
        self.asked.fetch_add(1, Ordering::SeqCst);
        match self.behave {
            Behave::Settle => Ok(RailAck::Settled { reference: format!("{}-REF", self.name) }),
            Behave::Accept => Ok(RailAck::Accepted { reference: format!("{}-REF", self.name) }),
            Behave::NotSent => Err(NotSent("connection refused".into())),
            Behave::Unavailable => Err(Unavailable("timed out".into())),
            Behave::Reject => Err(Rejected("beneficiary unknown".into())),
        }
    }
}

#[async_trait]
impl Rail for Scripted {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn submit_payout(&self, _: &PayoutRequest) -> Result<RailAck, crate::rails::RailError> {
        self.answer()
    }
    async fn request_collection(&self, _: &CollectionRequest) -> Result<RailAck, crate::rails::RailError> {
        self.answer()
    }
    fn parse_callback(&self, _: &HeaderMap, _: &[u8]) -> Result<RailEvent, crate::rails::RailError> {
        Err(crate::rails::RailError::Rejected("unused".into()))
    }
}

/// A live-mode client with money, connected to these banks for UPI. Returns how often each bank was asked.
async fn live_with(
    pool: &PgPool,
    banks: &[(&'static str, Behave)],
) -> (Platform, TenantContext, Uuid, Vec<Arc<std::sync::atomic::AtomicUsize>>) {
    let bank = Bank::new(pool.clone()).await.unwrap();
    let mut rails = Rails::new();
    let mut counters = Vec::new();
    for (name, behave) in banks {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        counters.push(asked.clone());
        rails.register_live(RailKind::Upi, Arc::new(Scripted { name, behave: *behave, asked }));
    }
    let platform = with_rails(pool, &bank, rails, true);
    let tenant = platform.create_tenant("Acme", None).await.unwrap();
    let live = context_for(&platform, tenant.id, Mode::Live).await;
    let customer = platform.create_customer(&live, "c", "Asha").await.unwrap();
    let account = platform.create_account(&live, customer.id, "INR", None).await.unwrap().id;
    bank.deposit(account, 1_000_000).await.unwrap();
    (platform, live, account, counters)
}

fn asked(counter: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
    counter.load(Ordering::SeqCst)
}

#[sqlx::test]
async fn when_the_first_bank_was_never_reached_the_next_one_is_used(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::NotSent), ("beta", Behave::Settle)]).await;
    let payout = platform.create_payout(&live, "p", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!((payout.status.as_str(), payout.rail_reference.as_deref()), ("settled", Some("beta-REF")));
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 1));
    let used: String =
        sqlx::query_scalar("SELECT adapter FROM payouts WHERE id = $1").bind(payout.id).fetch_one(&pool).await.unwrap();
    assert_eq!(used, "beta");
}

#[sqlx::test]
async fn an_unclear_answer_never_triggers_a_second_bank_because_it_could_pay_twice(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::Unavailable), ("beta", Behave::Settle)]).await;
    let payout = platform.create_payout(&live, "p", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!(payout.status, "review");
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 0));
    assert_eq!(balance(&platform, &live, account).await, 990_000);
}

#[sqlx::test]
async fn a_refusal_stops_the_search_because_another_bank_would_refuse_too(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::Reject), ("beta", Behave::Settle)]).await;
    let payout = platform.create_payout(&live, "p", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!(payout.status, "failed");
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 0));
    assert_eq!(balance(&platform, &live, account).await, 1_000_000);
}

#[sqlx::test]
async fn when_no_bank_could_be_reached_the_payout_fails_and_the_money_returns(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::NotSent), ("beta", Behave::NotSent)]).await;
    let payout = platform.create_payout(&live, "p", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!(payout.status, "failed");
    assert!(payout.failure_reason.unwrap().contains("nothing was sent"));
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 1));
    assert_eq!(balance(&platform, &live, account).await, 1_000_000);
}

#[sqlx::test]
async fn the_cheapest_bank_is_chosen_and_the_operator_can_tune_the_routes(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::Settle), ("beta", Behave::Settle)]).await;
    let rule = |fixed| RouteRule { cost_fixed_minor: fixed, ..RouteRule::default() };
    platform.set_route_rule(RailKind::Upi, "alpha", rule(500)).await.unwrap();
    platform.set_route_rule(RailKind::Upi, "beta", rule(100)).await.unwrap();
    platform.create_payout(&live, "p1", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (0, 1), "beta is cheaper");

    // Beta only takes small payments: a big one goes to alpha.
    platform.set_route_rule(RailKind::Upi, "beta", RouteRule { max_minor: Some(5_000), ..rule(100) }).await.unwrap();
    platform.create_payout(&live, "p2", upi_payout(account, 10_000, "a@okbank")).await.unwrap();
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 1));

    // Switch alpha off and beta cannot take it: no bank serves this payment, nothing moves.
    platform.set_route_rule(RailKind::Upi, "alpha", RouteRule { enabled: false, ..rule(500) }).await.unwrap();
    assert_eq!(
        platform.create_payout(&live, "p3", upi_payout(account, 10_000, "a@okbank")).await.unwrap_err(),
        BankError::RailUnavailable
    );
    assert_eq!(balance(&platform, &live, account).await, 980_000);

    let status = platform.rail_status().await.unwrap();
    assert_eq!(status.len(), 2);
    assert!(status.iter().any(|s| s.adapter == "alpha" && !s.enabled));
    assert_eq!(platform.set_route_rule(RailKind::Upi, "ghost", rule(1)).await.unwrap_err(), BankError::ItemNotFound);
    assert_eq!(
        platform.set_route_rule(RailKind::Upi, "alpha", RouteRule { cost_bps: 20_000, ..rule(1) }).await.unwrap_err(),
        BankError::InvalidRequest
    );
}

#[sqlx::test]
async fn a_bank_that_keeps_failing_is_skipped_for_a_while(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::NotSent), ("beta", Behave::Settle)]).await;
    for i in 0..3 {
        platform.create_payout(&live, &format!("p{i}"), upi_payout(account, 1_000, "a@okbank")).await.unwrap();
    }
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (3, 3));
    // Three failures in a row opened the circuit: alpha is not even asked now.
    platform.create_payout(&live, "p3", upi_payout(account, 1_000, "a@okbank")).await.unwrap();
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (3, 4));
    assert!(platform.rail_status().await.unwrap().iter().any(|s| s.adapter == "alpha" && s.circuit_open));
}

#[sqlx::test]
async fn collections_fail_over_the_same_way(pool: PgPool) {
    let (platform, live, account, asked_by) =
        live_with(&pool, &[("alpha", Behave::NotSent), ("beta", Behave::Accept)]).await;
    let c = platform.create_collection(&live, "c", ask(account, 5_000, "p@okbank")).await.unwrap();
    assert_eq!((c.status.as_str(), c.rail_reference.as_deref()), ("pending", Some("beta-REF")));
    assert_eq!((asked(&asked_by[0]), asked(&asked_by[1])), (1, 1));
}

#[sqlx::test]
async fn the_simulator_can_play_a_bank_that_is_down(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 10_000).await;
    let payout = platform.create_payout(&ctx, "p", upi_payout(account, 1_000, "a@down")).await.unwrap();
    assert_eq!(payout.status, "failed");
    assert_eq!(balance(&platform, &ctx, account).await, 10_000);
}

#[sqlx::test]
async fn the_operator_overview_counts_what_is_going_on(pool: PgPool) {
    let (platform, _, ctx) = setup(pool).await;
    let account = funded(&platform, &ctx, "a", 100_000).await;
    platform.create_payout(&ctx, "p1", upi_payout(account, 1_000, "a@okbank")).await.unwrap();
    platform.create_payout(&ctx, "p2", upi_payout(account, 1_000, "a@timeout")).await.unwrap();
    platform.freeze_account(&ctx, account, "test").await.unwrap();
    let overview = platform.overview().await.unwrap();
    assert_eq!((overview.tenants_active, overview.payouts_in_review, overview.accounts_frozen), (1, 1, 1));
    assert_eq!(overview.payouts_24h.get("settled"), Some(&1));
}
