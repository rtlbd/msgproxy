-- Operators: people who may log in to the Console (docs/dashboard.md). Granted and revoked only
-- with `msgproxy user operator grant|revoke`, never from the web. NULL: not an operator.
ALTER TABLE users ADD COLUMN operator_since timestamptz;
