CREATE TABLE verteiler.accounts (
    instance_id text PRIMARY KEY,
    approved boolean,
    reserve_percent smallint NOT NULL,
    reserve_mode text NOT NULL CHECK (reserve_mode IN ('soft', 'hard')),
    plan_eur integer,
    max_parallel integer,
    seen_subscription boolean NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE verteiler.samples (
    instance_id text NOT NULL,
    pool_id text NOT NULL,
    window_id text NOT NULL,
    kind text NOT NULL,
    at timestamptz NOT NULL,
    used_percent double precision NOT NULL,
    resets_at timestamptz,
    running integer NOT NULL,
    PRIMARY KEY (instance_id, pool_id, window_id, at)
);

CREATE INDEX samples_at_idx ON verteiler.samples (at);

CREATE TABLE verteiler.decisions (
    id text PRIMARY KEY,
    at timestamptz NOT NULL,
    body jsonb NOT NULL
);

CREATE INDEX decisions_at_idx ON verteiler.decisions (at DESC);
