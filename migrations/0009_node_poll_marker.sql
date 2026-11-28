-- The instant of a node's last good poll. Sessions that poll listed as ready carry the same
-- instant in `last_ready_at`, which is how recovery knows exactly which sessions were up
-- before an outage began.
ALTER TABLE nodes ADD COLUMN last_polled_at timestamptz;
