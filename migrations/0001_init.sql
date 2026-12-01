-- Customers and their login sessions ------------------------------------------
CREATE TABLE users (
    id            uuid PRIMARY KEY,
    email         text NOT NULL UNIQUE,
    password_hash text NOT NULL,            -- Argon2id, never the password itself
    created_at    bigint NOT NULL
);

CREATE TABLE auth_sessions (
    token_hash text PRIMARY KEY,            -- SHA-256 of the token; the token itself is never stored
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at bigint NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX auth_sessions_user ON auth_sessions (user_id);

-- Accounts ---------------------------------------------------------------------
CREATE TABLE accounts (
    id                uuid PRIMARY KEY,
    user_id           uuid NOT NULL REFERENCES users(id),
    owner             text NOT NULL,
    currency          text NOT NULL,
    minor_unit_digits integer NOT NULL,
    -- The database itself refuses an overdrawn account, even if code has a bug.
    balance_minor     bigint NOT NULL DEFAULT 0 CHECK (balance_minor >= 0),
    created_at        bigint NOT NULL
);
CREATE INDEX accounts_user ON accounts (user_id);

-- Hash chain of every transaction ----------------------------------------------
CREATE TABLE chain_head (
    singleton  boolean PRIMARY KEY DEFAULT true CHECK (singleton),  -- exactly one row
    next_index bigint NOT NULL,
    head_hash  text NOT NULL
);

CREATE TABLE blocks (
    idx                 bigint PRIMARY KEY,
    prev_hash           text NOT NULL,
    hash                text NOT NULL,
    -- NULL for the genesis block; filled for every transaction.
    tx_id               uuid UNIQUE,
    account_id          uuid REFERENCES accounts(id),
    kind                text,
    currency            text,
    amount_minor        bigint,
    balance_after_minor bigint,
    created_at          bigint
);
CREATE INDEX blocks_account ON blocks (account_id, idx);

-- Append-only: the database refuses to change or delete history.
CREATE FUNCTION forbid_block_change() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'blocks are append-only';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER blocks_append_only
    BEFORE UPDATE OR DELETE ON blocks
    FOR EACH ROW EXECUTE FUNCTION forbid_block_change();

-- Exchange rates (units of currency per 1 USD, in millionths) -------------------
CREATE TABLE exchange_rates (
    code           text PRIMARY KEY,
    per_usd_micro  bigint NOT NULL CHECK (per_usd_micro > 0)
);
INSERT INTO exchange_rates (code, per_usd_micro) VALUES ('USD', 1000000);

-- Transfers remembered by idempotency key ---------------------------------------
CREATE TABLE transfers (
    user_id         uuid NOT NULL REFERENCES users(id),
    idempotency_key text NOT NULL,
    from_account    uuid NOT NULL,
    to_account      uuid NOT NULL,
    amount_minor    bigint NOT NULL,
    receipt         jsonb NOT NULL,
    created_at      bigint NOT NULL,
    PRIMARY KEY (user_id, idempotency_key)
);

-- UPI payment sessions -----------------------------------------------------------
CREATE TABLE payment_sessions (
    id           uuid PRIMARY KEY,
    account_id   uuid NOT NULL REFERENCES accounts(id),
    amount_minor bigint NOT NULL CHECK (amount_minor > 0),
    currency     text NOT NULL,
    status       text NOT NULL CHECK (status IN ('pending', 'paid')),
    upi_uri      text NOT NULL,
    created_at   bigint NOT NULL,
    expires_at   bigint NOT NULL,
    utr          text UNIQUE                -- a bank reference can pay only one session
);
