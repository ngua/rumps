## MODIFIED Requirements

### Requirement: Shared in-memory database for locals
All sessions SHALL share a single in-memory `Database` for local variable storage. Local variables are stored under `Name::Local` with the session's internal `u64` ID prepended to the key. This provides session isolation through key prefixing rather than separate database instances. The shared database SHALL be built with `max_memory_bytes` set from the `session.locals_max_memory_bytes` configuration option, which SHALL default to `256 MiB` and covers all sessions together. A local write rejected for memory SHALL fail with `StorageError::MemoryLimitExceeded` and SHALL NOT affect other sessions' existing locals.

#### Scenario: Local set with key prefix
- **WHEN** session with internal ID `7` calls `local.set` with `name: "TEMP", key: ["x"]`
- **THEN** the server calls `db.set(&local!("TEMP"), &key![7, "x"], val)` on the shared in-memory database

#### Scenario: Local get with key prefix
- **WHEN** session with internal ID `7` calls `local.get` with `name: "TEMP", key: ["x"]`
- **THEN** the server calls `db.get(&local!("TEMP"), &key![7, "x"])` and returns the result

#### Scenario: Default locals limit
- **WHEN** the server starts without `session.locals_max_memory_bytes`
- **THEN** the shared locals database has a `256 MiB` limit

#### Scenario: Locals limit reached
- **WHEN** the shared locals database is over its limit and a session calls `local.set`
- **THEN** the call fails with `MemoryLimitExceeded`, every other session's locals still read back, and `local.kill` still succeeds
