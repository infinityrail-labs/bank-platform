-- ===== Account controls: freeze, close, limits =====
ALTER TABLE accounts
    ADD COLUMN status              text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'frozen', 'closed')),
    ADD COLUMN frozen_reason       text,
    ADD COLUMN frozen_by           text CHECK (frozen_by IN ('tenant', 'operator')),
    ADD COLUMN per_txn_limit_minor bigint CHECK (per_txn_limit_minor > 0),
    ADD COLUMN daily_limit_minor   bigint CHECK (daily_limit_minor > 0);

-- KYC state of a client's customer (the client runs the KYC; we enforce what the state allows).
ALTER TABLE users
    ADD COLUMN kyc_status text NOT NULL DEFAULT 'unverified' CHECK (kyc_status IN ('unverified', 'pending', 'verified', 'rejected'));

CREATE INDEX blocks_account_time ON blocks (account_id, created_at);

-- ===== Per-client limits, rate cap and pricing =====
ALTER TABLE tenants
    ADD COLUMN max_payout_minor             bigint CHECK (max_payout_minor > 0),
    ADD COLUMN daily_payout_limit_minor     bigint CHECK (daily_payout_limit_minor > 0),
    -- daily outflow cap for customers who are not KYC-verified (0 = they cannot send money out)
    ADD COLUMN unverified_daily_limit_minor bigint CHECK (unverified_daily_limit_minor >= 0),
    ADD COLUMN api_rate_limit_per_min       integer CHECK (api_rate_limit_per_min > 0),
    -- none: no fees. deduct: taken from the account at once. invoice: recorded and billed to the client.
    ADD COLUMN fee_mode                     text NOT NULL DEFAULT 'none' CHECK (fee_mode IN ('none', 'deduct', 'invoice'));

CREATE TABLE tenant_fees (
    tenant_id   uuid NOT NULL REFERENCES tenants(id),
    rail        text NOT NULL CHECK (rail IN ('upi', 'imps', 'neft', 'rtgs', 'collect')),
    fixed_minor bigint NOT NULL DEFAULT 0 CHECK (fixed_minor >= 0),
    bps         integer NOT NULL DEFAULT 0 CHECK (bps BETWEEN 0 AND 10000),   -- 100 bps = 1%
    min_minor   bigint NOT NULL DEFAULT 0 CHECK (min_minor >= 0),
    max_minor   bigint CHECK (max_minor >= 0),
    PRIMARY KEY (tenant_id, rail)
);

CREATE TABLE fee_ledger (
    id          uuid PRIMARY KEY,
    tenant_id   uuid NOT NULL REFERENCES tenants(id),
    mode        text NOT NULL CHECK (mode IN ('test', 'live')),
    kind        text NOT NULL CHECK (kind IN ('payout', 'collection')),
    item_id     uuid NOT NULL,
    account_id  uuid NOT NULL REFERENCES accounts(id),
    rail        text NOT NULL,
    currency    text NOT NULL,
    base_minor  bigint NOT NULL,
    fee_minor   bigint NOT NULL CHECK (fee_minor >= 0),
    charged_via text NOT NULL CHECK (charged_via IN ('deduct', 'invoice')),
    status      text NOT NULL CHECK (status IN ('charged', 'reversed')),
    created_at  bigint NOT NULL,
    updated_at  bigint NOT NULL,
    UNIQUE (kind, item_id)                  -- a payout or collection is charged once, ever
);
CREATE INDEX fee_ledger_tenant_time ON fee_ledger (tenant_id, mode, created_at);

ALTER TABLE payouts     ADD COLUMN fee_minor bigint NOT NULL DEFAULT 0, ADD COLUMN adapter text;
ALTER TABLE collections ADD COLUMN fee_minor bigint NOT NULL DEFAULT 0, ADD COLUMN adapter text;

-- ===== Routing across several banks =====
CREATE TABLE rail_routes (
    rail             text NOT NULL CHECK (rail IN ('upi', 'imps', 'neft', 'rtgs')),
    adapter          text NOT NULL,
    priority         integer NOT NULL DEFAULT 100,          -- lower is tried first, after cost
    enabled          boolean NOT NULL DEFAULT true,
    min_minor        bigint NOT NULL DEFAULT 0,
    max_minor        bigint,
    cost_fixed_minor bigint NOT NULL DEFAULT 0,             -- what THIS bank charges us, to pick the cheapest
    cost_bps         integer NOT NULL DEFAULT 0 CHECK (cost_bps BETWEEN 0 AND 10000),
    PRIMARY KEY (rail, adapter)
);
