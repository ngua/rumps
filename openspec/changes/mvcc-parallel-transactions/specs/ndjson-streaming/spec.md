## MODIFIED Requirements

### Requirement: Collect entry format
Each NDJSON line SHALL contain `"key"` (the full key path as a JSON array) and `"value"` (the value at that key using wire encoding). Only keys that have a value are streamed, so `"value"` is never `null`, and a key that has descendants but no value produces no line. The server SHALL serialize each `(Key, Value)` item of the `collect` stream as one line, and the client SHALL parse each line into a `(Key, Value)`, rejecting a line whose `"value"` is missing or `null` as malformed.

#### Scenario: Entry with value
- **WHEN** a node at key `[100, "NAME"]` has value `"Alice"`
- **THEN** the NDJSON line is `{"key": [100, "NAME"], "value": "Alice"}`

#### Scenario: Key with descendants but no value
- **WHEN** `[100, "NAME"]` has value `"Alice"` and `[100]` has no value
- **THEN** the stream contains the line `{"key": [100, "NAME"], "value": "Alice"}` and no line for `[100]`

#### Scenario: Line without a value
- **WHEN** the client receives the line `{"key": [100], "value": null}`
- **THEN** the stream yields an error for that line
