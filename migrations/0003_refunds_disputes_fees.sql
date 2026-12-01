-- Provider fees recorded per payment (the customer is credited the full amount;
-- the provider pays us out net of these, so we keep them for accounting).
ALTER TABLE card_payments
    ADD COLUMN fee_minor bigint NOT NULL DEFAULT 0 CHECK (fee_minor >= 0),
    ADD COLUMN tax_minor bigint NOT NULL DEFAULT 0 CHECK (tax_minor >= 0);

-- Refunds: money going back to the customer's card.
CREATE TABLE refunds (
    id                 uuid PRIMARY KEY,
    card_payment_id    uuid NOT NULL REFERENCES card_payments(id),
    provider_refund_id text UNIQUE,
    amount_minor       bigint NOT NULL CHECK (amount_minor > 0),
    -- pending: account already debited, waiting for the provider to finish
    -- processed: provider confirmed
    -- failed: provider refused; the debit was reversed
    -- review: unclear outcome or not enough funds; a human must look
    status             text NOT NULL CHECK (status IN ('pending', 'processed', 'failed', 'review')),
    origin             text NOT NULL CHECK (origin IN ('admin', 'provider')),
    created_at         bigint NOT NULL,
    updated_at         bigint NOT NULL
);
CREATE INDEX refunds_payment ON refunds (card_payment_id);

-- Disputes (chargebacks): the cardholder's bank takes the money back.
CREATE TABLE disputes (
    id                  uuid PRIMARY KEY,
    card_payment_id     uuid NOT NULL REFERENCES card_payments(id),
    provider_dispute_id text NOT NULL UNIQUE,
    amount_minor        bigint NOT NULL CHECK (amount_minor > 0),
    -- open: amount is held (debited) while the dispute is decided
    -- won: we won, the held amount was given back
    -- lost: we lost, the held amount stays debited for good
    -- review: could not hold the amount (customer already spent it); a human must look
    status              text NOT NULL CHECK (status IN ('open', 'won', 'lost', 'review')),
    created_at          bigint NOT NULL,
    updated_at          bigint NOT NULL
);
CREATE INDEX disputes_payment ON disputes (card_payment_id);
