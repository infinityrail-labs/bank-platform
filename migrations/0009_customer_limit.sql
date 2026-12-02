-- A daily cap for ONE customer across ALL their accounts (in the currency of the account being debited).
-- Null means no customer-level cap. Per-account limits and the client-wide limits still apply as before.
ALTER TABLE users ADD COLUMN daily_limit_minor bigint CHECK (daily_limit_minor IS NULL OR daily_limit_minor > 0);
