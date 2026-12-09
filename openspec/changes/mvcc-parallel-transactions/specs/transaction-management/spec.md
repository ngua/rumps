## MODIFIED Requirements

### Requirement: Transaction token binding
`global.*` write ops (`set`, `increment`, `delete`, `kill`) SHALL require a `"txn"` field containing a valid transaction UUID. `global.*` read ops (`get`, `data`, `order`, `query`, `collect`) SHALL accept an optional `"txn"` field; when present, the read executes within that transaction's snapshot; when absent, the server reads directly from the `Database`. An invalid or expired token SHALL return `410`.

#### Scenario: Valid transaction token
- **WHEN** a `global.set` request includes a valid `"txn"` token
- **THEN** the server uses the corresponding `Transaction` to execute the write

#### Scenario: Read with transaction token
- **WHEN** a `global.get` request includes a valid `"txn"` token
- **THEN** the server uses the corresponding `Transaction` to execute the read (snapshot isolation within that transaction)

#### Scenario: Read without transaction token
- **WHEN** a `global.get` request omits the `"txn"` field
- **THEN** the server reads directly from the `Database` (implicit read-only snapshot)

#### Scenario: Invalid transaction token
- **WHEN** a `global.get` request includes a `"txn"` token that does not match any active transaction
- **THEN** the server returns `410` with `{"error": "transaction not found or expired"}`

#### Scenario: Transaction token from wrong session
- **WHEN** session A creates a transaction and session B tries to use its token
- **THEN** the server returns `403` with an error indicating the transaction belongs to another session

