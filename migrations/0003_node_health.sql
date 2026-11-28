-- Node circuit breaker state and session recovery after a node outage.

-- One row per configured wa-gateway node, shared by every msgproxy instance. The circuit is
-- open while `circuit_opened_at` is set: closed -> open (until `circuit_open_until`) -> probing
-- (the next poll) -> closed, or open again for longer.
CREATE TABLE nodes (
    name                 text        PRIMARY KEY,
    consecutive_failures integer     NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    -- When the current run of failures began. NULL while the node answers.
    failing_since        timestamptz,
    circuit_opened_at    timestamptz,
    circuit_open_until   timestamptz,
    -- Times the circuit opened in a row; lengthens the next open period.
    circuit_trips        integer     NOT NULL DEFAULT 0 CHECK (circuit_trips >= 0),
    circuit_closed_at    timestamptz,
    last_success_at      timestamptz,
    last_failure_at      timestamptz,
    last_error           text,
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CHECK ((circuit_opened_at IS NULL) = (circuit_open_until IS NULL))
);

ALTER TABLE sessions
    -- Last time the node listed the session as ready with an engine.
    ADD COLUMN last_ready_at       timestamptz,
    -- Set while msgproxy is bringing the session back after its node came back.
    ADD COLUMN recovery_started_at timestamptz,
    ADD COLUMN recovery_attempts   integer NOT NULL DEFAULT 0 CHECK (recovery_attempts >= 0),
    ADD COLUMN recovery_next_at    timestamptz;
