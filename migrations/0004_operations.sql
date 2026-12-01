-- ---- Card payments: remember what the provider actually reported, allow "rejected" ----
ALTER TABLE card_payments DROP CONSTRAINT card_payments_status_check;
ALTER TABLE card_payments ADD CONSTRAINT card_payments_status_check
    CHECK (status IN ('created', 'captured', 'failed', 'review', 'rejected'));
ALTER TABLE card_payments
    ADD COLUMN reported_amount_minor bigint,
    ADD COLUMN reported_currency     text,
    ADD COLUMN reported_payment_id   text;

-- ---- Disputes: evidence sent to contest them ----
ALTER TABLE disputes
    ADD COLUMN contest_summary text,
    ADD COLUMN contested_at    bigint;

-- ---- Receivables: money a customer owes the bank (lost dispute, refund on spent money) ----
CREATE TABLE receivables (
    id              uuid PRIMARY KEY,
    account_id      uuid NOT NULL REFERENCES accounts(id),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    collected_minor bigint NOT NULL DEFAULT 0,
    status          text NOT NULL CHECK (status IN ('open', 'collected', 'written_off')),
    source          text NOT NULL,          -- 'dispute' or 'refund' or 'review'
    reason          text NOT NULL,
    note            text,
    created_at      bigint NOT NULL,
    updated_at      bigint NOT NULL,
    CHECK (collected_minor >= 0 AND collected_minor <= amount_minor)
);
CREATE INDEX receivables_open ON receivables (status, account_id);

-- ---- UPI: late payments are credited and flagged; unmatched money is never lost ----
ALTER TABLE payment_sessions ADD COLUMN paid_late boolean NOT NULL DEFAULT false;

CREATE TABLE unmatched_confirmations (
    id               uuid PRIMARY KEY,
    session_id       uuid,                  -- what the bank said it was for (may not exist)
    utr              text NOT NULL UNIQUE,
    amount_minor     bigint NOT NULL CHECK (amount_minor > 0),
    reason           text NOT NULL,
    status           text NOT NULL CHECK (status IN ('open', 'credited', 'dismissed')),
    resolved_account uuid,
    created_at       bigint NOT NULL,
    updated_at       bigint NOT NULL
);

-- ---- Settlement reports imported from the provider ----
CREATE TABLE settlement_lines (
    id                  uuid PRIMARY KEY,
    settlement_id       text NOT NULL,
    provider_payment_id text NOT NULL,      -- for kind 'refund' this holds the provider refund id
    kind                text NOT NULL CHECK (kind IN ('payment', 'refund')),
    amount_minor        bigint NOT NULL CHECK (amount_minor >= 0),
    fee_minor           bigint NOT NULL DEFAULT 0 CHECK (fee_minor >= 0),
    tax_minor           bigint NOT NULL DEFAULT 0 CHECK (tax_minor >= 0),
    currency            text NOT NULL,
    settled_at          bigint,
    imported_at         bigint NOT NULL,
    UNIQUE (settlement_id, provider_payment_id, kind)
);

-- ---- Everything an administrator does, append-only ----
CREATE TABLE admin_audit (
    id     bigserial PRIMARY KEY,
    at     bigint NOT NULL,
    actor  text NOT NULL,
    action text NOT NULL,
    target text,
    detail jsonb NOT NULL DEFAULT '{}'
);
CREATE FUNCTION forbid_audit_change() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'the audit log is append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER admin_audit_append_only
    BEFORE UPDATE OR DELETE ON admin_audit
    FOR EACH ROW EXECUTE FUNCTION forbid_audit_change();

-- ---- Chain anchors: head hashes recorded over time, to be published outside the bank ----
CREATE TABLE chain_anchors (
    id         bigserial PRIMARY KEY,
    head_index bigint NOT NULL,
    head_hash  text NOT NULL,
    created_at bigint NOT NULL
);
CREATE TRIGGER chain_anchors_append_only
    BEFORE UPDATE OR DELETE ON chain_anchors
    FOR EACH ROW EXECUTE FUNCTION forbid_audit_change();
