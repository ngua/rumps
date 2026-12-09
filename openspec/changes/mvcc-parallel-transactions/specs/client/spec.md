## MODIFIED Requirements

### Requirement: Collect streaming
`Txn::collect()`, `Client::collect()` and `Locals::collect()` SHALL take a `scan: impl Into<Scan>` and a `limit: Option<u64>`, and SHALL return `Entries`, a boxed `futures::Stream` of `Result<(Key, Value)>`. The stream parses the NDJSON response body line-by-line. The scan's bounds and direction, and the limit when present, SHALL be forwarded to the RPC. A scan that reaches no key with a value SHALL yield an empty stream.

#### Scenario: Stream all entries
- **WHEN** `txn.collect("PATIENT", Scan::default(), None).await?` is called
- **THEN** the client sends `{"op": "global.collect", "txn": "<token>", "name": "PATIENT"}` and returns a stream yielding each NDJSON line as a parsed `(Key, Value)` tuple

#### Scenario: Stream with scan bounds
- **WHEN** `txn.collect("LOG", scan, Some(100)).await?` is called with a `Scan` specifying bounds and direction
- **THEN** the RPC includes `start`, `end`, `dir`, and/or `limit` fields as appropriate

#### Scenario: Partial consumption
- **WHEN** the caller drops the stream before it is fully consumed
- **THEN** the underlying HTTP connection is closed; no resource leak occurs

#### Scenario: Nothing in range
- **WHEN** `txn.collect("PATIENT", scan, None).await?` is called with a `Scan` whose range contains no key with a value
- **THEN** the stream ends without yielding an item

### Requirement: Txn operations
`Txn` SHALL expose methods mirroring `Transaction` for all `global.*` ops. Each method sends the corresponding RPC with the stored transaction token.

| Method                               | RPC Op               | Return Type                              |
|--------------------------------------|----------------------|------------------------------------------|
| `get(name, key)`                     | `global.get`         | `Result<Option<Value>>`                  |
| `set(name, key, value)`              | `global.set`         | `Result<()>`                             |
| `increment(name, key, amount)`       | `global.increment`   | `Result<Value>`                          |
| `delete(name, key)`                  | `global.delete`      | `Result<()>`                             |
| `kill(name, key)`                    | `global.kill`        | `Result<()>`                             |
| `data(name, key)`                    | `global.data`        | `Result<DataStatus>`                     |
| `order(name, prefix, after)`         | `global.order`       | `Result<Option<Subscript>>`              |
| `query(name, after)`                 | `global.query`       | `Result<Option<Key>>`                    |
| `collect(name, scan, limit)`         | `global.collect`     | `Result<Entries>`                        |

The `name` parameter SHALL be `&str` (the global name without `^` prefix; the client is always in the global namespace for transaction ops).

#### Scenario: get existing key
- **WHEN** `txn.get("PATIENT", &key![123, "NAME"]).await` is called
- **THEN** the client sends `{"op": "global.get", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"]}` and returns `Ok(Some(value!("Alice")))`

#### Scenario: get missing key
- **WHEN** `txn.get("PATIENT", &key![999]).await` is called for a nonexistent key
- **THEN** the client returns `Ok(None)`

#### Scenario: set
- **WHEN** `txn.set("PATIENT", &key![123, "AGE"], value!(30)).await` is called
- **THEN** the client sends the corresponding `global.set` RPC and returns `Ok(())`

#### Scenario: delete
- **WHEN** `txn.delete("PATIENT", &key![123, "NAME"]).await` is called
- **THEN** the client sends `{"op": "global.delete", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"]}` and returns `Ok(())`

### Requirement: Local operations
`Client::locals()` SHALL return a `Locals` handle for the session's local variables. `Locals` SHALL expose the same operations as `Txn`, with the same method names, signatures and return types, and each method SHALL send the corresponding `local.*` RPC op without a `"txn"` field. Creating a `Locals` handle SHALL be cheap, so `client.locals()` can be called for every operation.

| Method                               | RPC Op               | Return Type                              |
|--------------------------------------|----------------------|------------------------------------------|
| `get(name, key)`                     | `local.get`          | `Result<Option<Value>>`                  |
| `set(name, key, value)`              | `local.set`          | `Result<()>`                             |
| `increment(name, key, amount)`       | `local.increment`    | `Result<Value>`                          |
| `delete(name, key)`                  | `local.delete`       | `Result<()>`                             |
| `kill(name, key)`                    | `local.kill`         | `Result<()>`                             |
| `data(name, key)`                    | `local.data`         | `Result<DataStatus>`                     |
| `order(name, prefix, after)`         | `local.order`        | `Result<Option<Subscript>>`              |
| `query(name, after)`                 | `local.query`        | `Result<Option<Key>>`                    |
| `collect(name, scan, limit)`         | `local.collect`      | `Result<Entries>`                        |

#### Scenario: set and get round-trip
- **WHEN** `client.locals().set("TEMP", &key!["x"], value!(42)).await` is followed by `client.locals().get("TEMP", &key!["x"]).await`
- **THEN** the client sends `local.set` and then `local.get`, and the get returns `Ok(Some(value!(42)))`

#### Scenario: delete
- **WHEN** `client.locals().delete("TEMP", &key!["x"]).await` is called
- **THEN** the client sends `{"op": "local.delete", "name": "TEMP", "key": ["x"]}` and returns `Ok(())`
