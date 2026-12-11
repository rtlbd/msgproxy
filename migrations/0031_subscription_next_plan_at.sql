-- Billing (phase 4): when a plan paid for in advance takes over. A renewal paid before the
-- running period ends buys the next period, at the price of the plan chosen for it
-- (`next_plan`); the tenant moves to that plan when the period it paid for starts, not when
-- that period ends. NULL: `next_plan` (if any) waits for the end of the period paid for, as
-- before. One existing table (`subscriptions`), a nullable column.
ALTER TABLE subscriptions ADD COLUMN next_plan_at timestamptz;
