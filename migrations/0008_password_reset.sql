-- Forgot-password: one emailed 6-digit code per person, valid for 10 minutes, five tries.
-- Only a hash of the code is stored. Asking again replaces the old code.
CREATE TABLE password_resets (
    user_id      uuid    PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    code_hash    text    NOT NULL,
    requested_at bigint  NOT NULL,
    expires_at   bigint  NOT NULL,
    failures     integer NOT NULL DEFAULT 0
);
