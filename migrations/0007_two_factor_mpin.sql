-- Two-factor sign-in (one-time codes from an authenticator app) and the MPIN -------------
ALTER TABLE users
    ADD COLUMN totp_secret       text,                       -- base32, set when setup starts
    ADD COLUMN totp_enabled      boolean NOT NULL DEFAULT false,
    ADD COLUMN totp_last_step    bigint  NOT NULL DEFAULT 0, -- the last 30-second step accepted: a code works once
    ADD COLUMN mpin_hash         text,                       -- Argon2id of the 6-digit MPIN, never the MPIN
    ADD COLUMN mpin_failures     integer NOT NULL DEFAULT 0,
    ADD COLUMN mpin_locked_until bigint  NOT NULL DEFAULT 0;

-- One-time recovery codes for a lost phone: stored hashed, each works once.
CREATE TABLE recovery_codes (
    user_id   uuid   NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_hash text   NOT NULL,
    used_at   bigint,
    PRIMARY KEY (user_id, code_hash)
);

-- A password was right but a code is still needed: a 5-minute challenge with a try limit.
CREATE TABLE mfa_challenges (
    token_hash text PRIMARY KEY,
    user_id    uuid    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at bigint  NOT NULL,
    failures   integer NOT NULL DEFAULT 0
);
CREATE INDEX mfa_challenges_user ON mfa_challenges (user_id);
