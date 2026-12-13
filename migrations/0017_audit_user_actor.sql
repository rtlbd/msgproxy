-- People who log in to the dashboard act in the audit log as 'user': `actor_id` is the user's
-- id and `actor_name` their e-mail address.
--
-- The new check allows more than the old one, so every existing row satisfies it: it is added
-- NOT VALID, which does not read the table, and is enforced on every row written from now on.
ALTER TABLE audit_log
    DROP CONSTRAINT audit_log_actor_type_check,
    ADD CONSTRAINT audit_log_actor_type_check
        CHECK (actor_type IN ('api_key', 'operator', 'system', 'user')) NOT VALID;
