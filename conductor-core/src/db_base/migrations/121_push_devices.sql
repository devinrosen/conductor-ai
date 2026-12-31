-- The iPhone app's devices that take Apple push from the API server (#4045).
--
-- push_devices: one row per APNs device token, registered with `POST /api/push/devices` and
-- removed with `DELETE /api/push/devices/{token}`, or when APNs answers that the token is gone.
-- push_devices.rs has all SQL on the table.
CREATE TABLE IF NOT EXISTS push_devices (
    -- The APNs device token, in hex.
    token       TEXT PRIMARY KEY,
    -- Which APNs host serves it: the sandbox for `development`.
    environment TEXT NOT NULL CHECK (environment IN ('development', 'production')),
    -- A JSON array of the kinds of push it takes, e.g. ["needs_you","idle"]; empty for none.
    kinds       TEXT NOT NULL DEFAULT '[]',
    -- The device's own name for this server, repeated in every push to it.
    server_ref  TEXT,
    -- RFC 3339.
    created_at  TEXT NOT NULL,
    -- RFC 3339.
    updated_at  TEXT NOT NULL
);
