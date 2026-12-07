## MODIFIED Requirements

### Requirement: StorageError to HTTP status mapping
The server SHALL map `StorageError` variants to HTTP status codes:

| StorageError variant          | HTTP Status | Rationale                        |
|-------------------------------|-------------|----------------------------------|
| `WriteConflict`               | `409`       | Transaction isolation violation  |
| `TransactionNotActive`        | `410`       | Transaction expired or already ended |
| `TransactionTimeout`          | `408`       | Request timeout                  |
| `GlobalRequiresTransaction`   | `400`       | Missing required txn token       |
| `WrongValueType`              | `400`       | Type mismatch in operation       |
| `InvalidOperation`            | `400`       | Invalid request                  |
| `InvalidConfiguration`        | `400`       | Invalid parameters               |
| `IntegerOverflow`             | `400`       | Numeric overflow in increment    |
| `KeyTooLarge`                 | `413`       | Key over the size limit          |
| `ValueTooLarge`               | `413`       | Value over the size limit        |
| `TooManyConcurrentTransactions` | `429`     | Server at capacity               |
| `Poisoned`                    | `503`       | Database refuses commits until reopened |
| `MemoryLimitExceeded`         | `507`       | Memory limit reached             |
| `KeyNotFound`                 | `500`       | Internal B-tree lookup fault     |
| All other variants            | `500`       | Internal server error            |

#### Scenario: Write conflict
- **WHEN** `txn.commit` encounters `StorageError::WriteConflict`
- **THEN** the server returns `409` with the conflict details in the error message

#### Scenario: Transaction not active
- **WHEN** a `global.set` is called with a transaction that has already been committed
- **THEN** the server returns `410` with `{"error": "Transaction ... is not active (state: ...)"}`

#### Scenario: Too many transactions
- **WHEN** `txn.start` encounters `StorageError::TooManyConcurrentTransactions`
- **THEN** the server returns `429` with the limit in the error message

#### Scenario: Value too large
- **WHEN** `global.set` is called with a value over `max_value_bytes`
- **THEN** the server returns `413` with the limit in the error message

#### Scenario: Locals memory limit reached
- **WHEN** `local.set` encounters `StorageError::MemoryLimitExceeded`
- **THEN** the server returns `507`

#### Scenario: Poisoned database
- **WHEN** `txn.commit` encounters `StorageError::Poisoned`
- **THEN** the server returns `503`

#### Scenario: Internal storage error
- **WHEN** an I/O error or WAL error occurs
- **THEN** the server returns `500` with `{"error": "..."}`
