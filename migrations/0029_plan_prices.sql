-- Billing (phase 4, docs/dashboard.md): the prices of a plan, which the operator sets (none are
-- in the code), and whether the plan is offered on the public pricing page.
-- One existing table (`plans`) is altered; `plan_prices` is new.

-- Shown on the pricing page and offered to workspaces in the App. A plan that is not public
-- can still be given to a tenant by an operator, and keeps its prices.
ALTER TABLE plans ADD COLUMN public boolean NOT NULL DEFAULT false;

-- What a plan costs for one period, in one currency. A plan without a price in a workspace's
-- currency and interval cannot be paid for.
CREATE TABLE plan_prices (
    plan       text        NOT NULL REFERENCES plans (name) ON UPDATE CASCADE ON DELETE CASCADE,
    currency   text        NOT NULL CHECK (currency IN ('BDT', 'USD')),
    cycle      text        NOT NULL CHECK (cycle IN ('month', 'year')),
    -- In the currency's minor unit: poisha for BDT, cents for USD.
    amount     bigint      NOT NULL CHECK (amount >= 0),
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (plan, currency, cycle)
);
