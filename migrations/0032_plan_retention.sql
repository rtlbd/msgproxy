-- Data (phase 5, docs/dashboard.md): how long a plan keeps the texts of its tenants' messages.
-- Past it, the retention job (`src/data.rs`) clears a finished message's text and template
-- parameters, and the text of inbound messages; counts, attempts and billing records stay.
-- NULL keeps texts forever. Only `plans` is altered.
--
-- Plans that exist now get NULL: an upgrade deletes nothing until the operator sets a
-- retention (`plan set --retention-days`). Plans created from now on get 90 days unless told
-- otherwise, the previous release's included.
ALTER TABLE plans ADD COLUMN retention_days integer CHECK (retention_days > 0);
ALTER TABLE plans ALTER COLUMN retention_days SET DEFAULT 90;
