-- ===== The platform: client companies ("tenants") that integrate through an API =====

CREATE TABLE tenants (
    id                     uuid PRIMARY KEY,
    name                   text NOT NULL,
    status                 text NOT NULL CHECK (status IN ('active', 'suspended')),
    webhook_url            text,
    -- The signing secret is derived from the platform master key + tenant id + this number,
    -- never stored. Bumping the number rotates the secret.
    webhook_secret_version integer NOT NULL DEFAULT 1,
    created_at             bigint NOT NULL
);

CREATE TABLE api_keys (
    id           uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL REFERENCES tenants(id),
    name         text NOT NULL,
    mode         text NOT NULL CHECK (mode IN ('test', 'live')),
    prefix       text NOT NULL,              -- first characters, to recognise a key; not secret
    key_hash     text NOT NULL UNIQUE,       -- SHA-256 of the key; the key itself is shown once
    created_at   bigint NOT NULL,
    revoked_at   bigint,
    last_used_at bigint
);
CREATE INDEX api_keys_tenant ON api_keys (tenant_id);

-- A tenant's end customers are rows in `users` that cannot log in (no usable password).
-- Everything else (accounts, ledger, ownership checks) works unchanged.
ALTER TABLE users
    ADD COLUMN tenant_id    uuid REFERENCES tenants(id),
    ADD COLUMN mode         text CHECK (mode IN ('test', 'live')),
    ADD COLUMN external_ref text,            -- the client's own id for this customer
    ADD COLUMN display_name text,
    ADD CONSTRAINT users_tenant_fields CHECK (
        (tenant_id IS NULL AND mode IS NULL AND external_ref IS NULL)
        OR (tenant_id IS NOT NULL AND mode IS NOT NULL AND external_ref IS NOT NULL)
    );
CREATE UNIQUE INDEX users_tenant_ref ON users (tenant_id, mode, external_ref) WHERE tenant_id IS NOT NULL;

-- ===== Payouts: money leaving through a rail (UPI, IMPS, NEFT, RTGS) =====
CREATE TABLE payouts (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL REFERENCES tenants(id),
    mode            text NOT NULL CHECK (mode IN ('test', 'live')),
    account_id      uuid NOT NULL REFERENCES accounts(id),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    currency        text NOT NULL,
    rail            text NOT NULL CHECK (rail IN ('upi', 'imps', 'neft', 'rtgs')),
    destination     jsonb NOT NULL,
    -- pending: debited, rail not asked yet / answer not stored
    -- processing: rail accepted it, waiting for the final result
    -- settled: money reached the beneficiary
    -- failed: rail refused it, money returned to the account
    -- review: unclear outcome, money stays held until a person decides
    status          text NOT NULL CHECK (status IN ('pending', 'processing', 'settled', 'failed', 'review')),
    rail_reference  text,
    failure_reason  text,
    idempotency_key text NOT NULL,
    created_at      bigint NOT NULL,
    updated_at      bigint NOT NULL,
    UNIQUE (tenant_id, mode, idempotency_key)
);
CREATE INDEX payouts_account ON payouts (account_id);

-- ===== Collections: money coming in through a rail (UPI collect request) =====
CREATE TABLE collections (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL REFERENCES tenants(id),
    mode            text NOT NULL CHECK (mode IN ('test', 'live')),
    account_id      uuid NOT NULL REFERENCES accounts(id),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    currency        text NOT NULL,
    rail            text NOT NULL CHECK (rail IN ('upi')),
    payer           jsonb NOT NULL,
    status          text NOT NULL CHECK (status IN ('pending', 'succeeded', 'failed', 'expired')),
    rail_reference  text,
    failure_reason  text,
    idempotency_key text NOT NULL,
    expires_at      bigint NOT NULL,
    created_at      bigint NOT NULL,
    updated_at      bigint NOT NULL,
    UNIQUE (tenant_id, mode, idempotency_key)
);
CREATE INDEX collections_account ON collections (account_id);

-- ===== Webhook outbox: events to deliver to the client, written in the SAME transaction as the change =====
CREATE TABLE webhook_events (
    id              uuid PRIMARY KEY,
    -- Strict order of events, even within the same second. Clients page by this number.
    seq             bigserial NOT NULL UNIQUE,
    tenant_id       uuid NOT NULL REFERENCES tenants(id),
    livemode        boolean NOT NULL,
    event_type      text NOT NULL,
    payload         jsonb NOT NULL,
    -- skipped: the client had no webhook URL (they can still read it from GET /v1/events)
    status          text NOT NULL CHECK (status IN ('pending', 'delivered', 'failed', 'skipped')),
    attempts        integer NOT NULL DEFAULT 0,
    next_attempt_at bigint NOT NULL,
    last_error      text,
    created_at      bigint NOT NULL,
    delivered_at    bigint
);
CREATE INDEX webhook_events_due ON webhook_events (next_attempt_at) WHERE status = 'pending';
CREATE INDEX webhook_events_tenant ON webhook_events (tenant_id, seq DESC);
