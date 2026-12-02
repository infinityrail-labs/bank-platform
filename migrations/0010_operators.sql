-- Named bank staff with limited roles. Each operator has their OWN token (shown once, stored only as a SHA-256 hash),
-- so the audit log can say WHO did something, and one person can be switched off without changing everyone's token.
-- The ADMIN_TOKEN from the environment still works and counts as the "admin" role (the owner / break-glass key).
CREATE TABLE operators (
    id          uuid    PRIMARY KEY,
    name        text    NOT NULL CHECK (name ~ '^[A-Za-z0-9 ._-]{1,40}$'),
    role        text    NOT NULL CHECK (role IN ('viewer', 'support', 'finance', 'admin')),
    token_hash  text    NOT NULL UNIQUE,
    created_at  bigint  NOT NULL,
    disabled_at bigint
);
