-- Card payments (credit and debit). Card numbers are NEVER stored here:
-- the customer enters them on the payment provider's own checkout.
CREATE TABLE card_payments (
    id                  uuid PRIMARY KEY,
    user_id             uuid NOT NULL REFERENCES users(id),
    account_id          uuid NOT NULL REFERENCES accounts(id),
    amount_minor        bigint NOT NULL CHECK (amount_minor > 0),
    currency            text NOT NULL,
    -- created: waiting for the customer to pay
    -- captured: provider confirmed the money, account credited
    -- failed: we could not create the order at the provider
    -- review: provider reported something odd (wrong amount): NOT credited, a human must look
    status              text NOT NULL CHECK (status IN ('created', 'captured', 'failed', 'review')),
    provider_order_id   text UNIQUE,
    provider_payment_id text UNIQUE,        -- one provider payment can credit only once
    created_at          bigint NOT NULL,
    updated_at          bigint NOT NULL
);
CREATE INDEX card_payments_user ON card_payments (user_id);
