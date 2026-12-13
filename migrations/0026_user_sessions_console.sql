-- A login to the Console rather than the App. The two never open each other's routes: a
-- Console login is made only for an operator with two-factor login on, and lasts hours.
-- Existing logins, and those the previous release makes, are App logins.
ALTER TABLE user_sessions ADD COLUMN console boolean NOT NULL DEFAULT false;
