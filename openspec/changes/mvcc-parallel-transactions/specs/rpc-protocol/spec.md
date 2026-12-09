## MODIFIED Requirements

### Requirement: Global operations
The system SHALL support the following `global.*` ops. Write ops (`set`, `increment`, `delete`, `kill`) require a `"txn"` field with a valid transaction token. Read ops (`get`, `data`, `order`, `query`, `collect`) accept an optional `"txn"` field: when present, the read executes within that transaction's snapshot; when absent, the read delegates to `Database` directly (implicit read-only snapshot). All ops except `global.list` require a `"name"` field.

| Op                 | `txn`        | Other Required Fields   | Response             | Rust API (txn) / (no txn)                    |
|--------------------|--------------|-------------------------|----------------------|----------------------------------------------|
| `global.get`       | optional     | `name`, `key`           | `{"value": ...}`     | `Transaction::get` / `Database::get`         |
| `global.set`       | **required** | `name`, `key`, `value`  | `{"ok": true}`       | `Transaction::set`                           |
| `global.increment` | **required** | `name`, `key`, `amount` | `{"value": ...}`     | `Transaction::increment`                     |
| `global.delete`    | **required** | `name`, `key`           | `{"ok": true}`       | `Transaction::delete`                        |
| `global.kill`      | **required** | `name`, `key`           | `{"ok": true}`       | `Transaction::kill`                          |
| `global.data`      | optional     | `name`, `key`           | `{"status": "..."}`  | `Transaction::data` / `Database::data`       |
| `global.order`     | optional     | `name`, `prefix`        | `{"subscript": ...}` | `Transaction::order` / `Database::order`     |
| `global.query`     | optional     | `name`                  | `{"key": [...]}`     | `Transaction::query` / `Database::query`     |
| `global.collect`   | optional     | `name`                  | NDJSON stream        | `Transaction::collect` / `Database::collect` |
| `global.list`      | n/a          | (none)                  | `{"globals": [...]}` | `Database::list_globals`                     |

`global.list` operates at the database level and SHALL NOT accept a `txn` field. It still requires a valid session (i.e. `X-Session-Id` header).

#### Scenario: global.get with transaction
- **WHEN** a request contains `{"op": "global.get", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"]}`
- **THEN** the server calls `Transaction::get` and returns `{"value": "Alice"}` or `{"value": null}`

#### Scenario: global.get without transaction
- **WHEN** a request contains `{"op": "global.get", "name": "PATIENT", "key": [123, "NAME"]}` with no `"txn"` field
- **THEN** the server calls `Database::get` and returns `{"value": "Alice"}` or `{"value": null}`

#### Scenario: global.set
- **WHEN** a request contains `{"op": "global.set", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"], "value": "Alice"}`
- **THEN** the server calls `Transaction::set` and returns `{"ok": true}`

#### Scenario: global.increment
- **WHEN** a request contains `{"op": "global.increment", "txn": "<token>", "name": "COUNTER", "key": ["visits"], "amount": 1}`
- **THEN** the server calls `Transaction::increment` and returns `{"value": 42}` (the new value)

#### Scenario: global.delete
- **WHEN** a request contains `{"op": "global.delete", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"]}`
- **THEN** the server calls `Transaction::delete`, which removes the value at `[123, "NAME"]` and keeps its descendants, and returns `{"ok": true}`

#### Scenario: global.delete without transaction
- **WHEN** a request contains `{"op": "global.delete", "name": "PATIENT", "key": [123, "NAME"]}` with no `"txn"` field
- **THEN** the server returns `403` (`Error::TxnRequired`) and removes nothing, as it does for `global.kill` without a `"txn"` field

#### Scenario: global.kill
- **WHEN** a request contains `{"op": "global.kill", "txn": "<token>", "name": "PATIENT", "key": [123]}`
- **THEN** the server calls `Transaction::kill` and returns `{"ok": true}`

#### Scenario: global.data with transaction
- **WHEN** a request contains `{"op": "global.data", "txn": "<token>", "name": "PATIENT", "key": [123]}`
- **THEN** the server calls `Transaction::data` and returns `{"status": "both"}`

#### Scenario: global.data without transaction
- **WHEN** a request contains `{"op": "global.data", "name": "PATIENT", "key": [123]}` with no `"txn"` field
- **THEN** the server calls `Database::data` and returns `{"status": "both"}`

#### Scenario: global.order
- **WHEN** a request contains `{"op": "global.order", "txn": "<token>", "name": "PATIENT", "prefix": [], "after": 123}`
- **THEN** the server calls `Transaction::order` and returns `{"subscript": 124}` or `{"subscript": null}`

#### Scenario: global.query
- **WHEN** a request contains `{"op": "global.query", "txn": "<token>", "name": "PATIENT", "after": [123, "NAME"]}`
- **THEN** the server calls `Transaction::query` and returns `{"key": [124, "AGE"]}` or `{"key": null}`

#### Scenario: global.list
- **WHEN** a request contains `{"op": "global.list"}` with a valid `X-Session-Id` header
- **THEN** the server calls `Database::list_globals` and returns `{"globals": ["PATIENT", "ORDER"]}`

