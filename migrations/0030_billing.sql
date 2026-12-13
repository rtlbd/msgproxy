-- Billing (phase 4, docs/dashboard.md): each workspace's subscription, its invoices, the
-- payments made through SSLCommerz, Stripe or a bank transfer, refunds, and the providers'
-- callbacks already processed. Only new tables.
--
-- Renewal is manual: a workspace pays for its next period through a provider's hosted
-- checkout. No card is stored and nothing is charged on its own.

-- A workspace's subscription. Its plan is the tenant's plan (`tenants.plan`): there is one
-- plan per tenant, whichever door changed it. A tenant without a row here (made at the CLI,
-- or before billing was turned on) is not billed.
CREATE TABLE subscriptions (
    tenant_id            uuid        PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    status               text        NOT NULL
        CHECK (status IN ('trialing', 'active', 'past_due', 'suspended', 'cancelled')),
    -- What its invoices are in, and the length of a period.
    currency             text        NOT NULL CHECK (currency IN ('BDT', 'USD')),
    cycle                text        NOT NULL CHECK (cycle IN ('month', 'year')),
    trial_ends_at        timestamptz,
    -- The period paid for.
    current_period_start timestamptz,
    current_period_end   timestamptz,
    -- Ends at the end of the period paid for instead of waiting for a payment.
    cancel_at_period_end boolean     NOT NULL DEFAULT false,
    -- A downgrade waiting for the end of the period paid for.
    next_plan            text        REFERENCES plans (name) ON UPDATE CASCADE ON DELETE SET NULL,
    -- Since when a payment is due (the end of the trial or of the period).
    past_due_since       timestamptz,
    -- Billing suspended the tenant (`tenants.status`), and a payment lifts it. An operator's
    -- own suspension is never lifted by a payment.
    suspended_tenant     boolean     NOT NULL DEFAULT false,
    -- The end (of the trial or of the period) the "ending soon" reminder was sent for.
    reminded_for         timestamptz,
    -- Billing details printed on invoices.
    billing_name         text,
    billing_address      text,
    -- The customer's BIN (Bangladesh) or VAT number.
    billing_tax_id       text,
    -- Where receipts and reminders go besides the owner.
    billing_email        text,
    status_changed_at    timestamptz NOT NULL,
    created_at           timestamptz NOT NULL,
    updated_at           timestamptz NOT NULL
);

-- Gapless invoice numbers: the one row is updated in the transaction that issues an invoice.
CREATE TABLE invoice_numbers (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    last     bigint  NOT NULL
);
INSERT INTO invoice_numbers (only_row, last) VALUES (true, 0);

-- What a workspace owes, or paid, for a period (`renewal`) or for the rest of a period on a
-- bigger plan (`upgrade`). Amounts are in the currency's minor unit; `total = subtotal + vat`.
-- Seller and buyer are copied in as they were when it was issued.
CREATE TABLE invoices (
    id             uuid        PRIMARY KEY,
    tenant_id      uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    number         bigint      NOT NULL UNIQUE,
    kind           text        NOT NULL CHECK (kind IN ('renewal', 'upgrade')),
    -- The plan's name when it was issued (a plan can be deleted later).
    plan           text        NOT NULL,
    currency       text        NOT NULL CHECK (currency IN ('BDT', 'USD')),
    cycle          text        NOT NULL CHECK (cycle IN ('month', 'year')),
    period_start   timestamptz NOT NULL,
    period_end     timestamptz NOT NULL,
    subtotal       bigint      NOT NULL CHECK (subtotal >= 0),
    -- VAT in basis points (1500: 15 %), and its amount.
    vat_rate_bp    integer     NOT NULL DEFAULT 0 CHECK (vat_rate_bp >= 0),
    vat            bigint      NOT NULL CHECK (vat >= 0),
    total          bigint      NOT NULL CHECK (total = subtotal + vat),
    status         text        NOT NULL CHECK (status IN ('open', 'paid', 'void')),
    seller_name    text,
    seller_address text,
    seller_tax_id  text,
    buyer_name     text,
    buyer_address  text,
    buyer_tax_id   text,
    buyer_email    text,
    issued_at      timestamptz NOT NULL,
    due_at         timestamptz NOT NULL,
    paid_at        timestamptz,
    voided_at      timestamptz,
    CHECK (period_end > period_start)
);
CREATE INDEX invoices_tenant ON invoices (tenant_id, issued_at DESC);
-- At most one open invoice of each kind per workspace: a new checkout pays the open one.
CREATE UNIQUE INDEX invoices_one_open ON invoices (tenant_id, kind) WHERE status = 'open';

-- One attempt to pay an invoice: a checkout started with a provider, or a bank transfer an
-- operator marked paid. Its id is the transaction id the provider is given.
CREATE TABLE payments (
    id               uuid        PRIMARY KEY,
    tenant_id        uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    invoice_id       uuid        NOT NULL REFERENCES invoices (id) ON DELETE CASCADE,
    provider         text        NOT NULL CHECK (provider IN ('sslcommerz', 'stripe', 'bank')),
    -- `review`: money arrived but was not applied (SSLCommerz marked it risky, or the invoice
    -- was already paid): an operator decides.
    status           text        NOT NULL
        CHECK (status IN ('pending', 'paid', 'failed', 'cancelled', 'review')),
    amount           bigint      NOT NULL CHECK (amount >= 0),
    currency         text        NOT NULL CHECK (currency IN ('BDT', 'USD')),
    -- The provider's checkout: SSLCommerz's session key, Stripe's Checkout Session id.
    provider_session text,
    -- The provider's payment: SSLCommerz's val_id, Stripe's PaymentIntent, a bank reference.
    provider_payment text,
    -- Why it failed or waits for review.
    detail           text,
    -- Refunded so far (refunds are made at the provider and recorded by an operator).
    refunded         bigint      NOT NULL DEFAULT 0 CHECK (refunded >= 0 AND refunded <= amount),
    created_at       timestamptz NOT NULL,
    updated_at       timestamptz NOT NULL,
    paid_at          timestamptz
);
CREATE INDEX payments_tenant  ON payments (tenant_id, created_at DESC);
CREATE INDEX payments_created ON payments (created_at DESC);
CREATE INDEX payments_invoice ON payments (invoice_id);

-- Money given back, recorded by an operator after refunding at the provider.
CREATE TABLE refunds (
    id          uuid        PRIMARY KEY,
    payment_id  uuid        NOT NULL REFERENCES payments (id) ON DELETE CASCADE,
    tenant_id   uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    amount      bigint      NOT NULL CHECK (amount > 0),
    currency    text        NOT NULL CHECK (currency IN ('BDT', 'USD')),
    reason      text,
    created_at  timestamptz NOT NULL
);
CREATE INDEX refunds_created ON refunds (created_at);
CREATE INDEX refunds_payment ON refunds (payment_id);

-- Providers' callbacks already applied, by the provider's own id (SSLCommerz's val_id,
-- Stripe's event id): a callback that comes again changes nothing, as `webhook_events` does
-- for nodes. Only verified callbacks are recorded.
CREATE TABLE payment_events (
    provider    text        NOT NULL CHECK (provider IN ('sslcommerz', 'stripe')),
    event_id    text        NOT NULL,
    payment_id  uuid        REFERENCES payments (id) ON DELETE CASCADE,
    kind        text        NOT NULL,
    received_at timestamptz NOT NULL,
    PRIMARY KEY (provider, event_id)
);
CREATE INDEX payment_events_received ON payment_events (received_at);
