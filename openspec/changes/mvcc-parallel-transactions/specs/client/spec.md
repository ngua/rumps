## MODIFIED Requirements

### Requirement: Collect streaming
`RemoteTxn::collect()` and `Client::collect()` SHALL return a `futures::Stream` of `Result<(Key, Value)>`. The stream parses the NDJSON response body line-by-line. Optional `Scan` parameters (bounds, direction, limit) SHALL be forwarded to the RPC. A scan that reaches no key with a value SHALL yield an empty stream.

#### Scenario: Stream all entries
- **WHEN** `txn.collect("PATIENT", None).await?` is called
- **THEN** the client sends `{"op": "global.collect", "txn": "<token>", "name": "PATIENT"}` and returns a stream yielding each NDJSON line as a parsed `(Key, Value)` tuple

#### Scenario: Stream with scan bounds
- **WHEN** `txn.collect("LOG", Some(scan)).await?` is called with a `Scan` specifying bounds and direction
- **THEN** the RPC includes `start`, `end`, `dir`, and/or `limit` fields as appropriate

#### Scenario: Partial consumption
- **WHEN** the caller drops the stream before it is fully consumed
- **THEN** the underlying HTTP connection is closed; no resource leak occurs

#### Scenario: Nothing in range
- **WHEN** `txn.collect("PATIENT", Some(scan)).await?` is called with a `Scan` whose range contains no key with a value
- **THEN** the stream ends without yielding an item
