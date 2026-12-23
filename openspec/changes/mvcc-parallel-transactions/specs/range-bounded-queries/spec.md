## RENAMED Requirements

- FROM: `### Requirement: Bound adjustment at the collect_internal layer`
- TO: `### Requirement: Bound adjustment at the entries_at layer`

## MODIFIED Requirements

### Requirement: Bound adjustment at the entries_at layer

The cursor's `seek` and `seek_back` are bound-unaware; with `Seek::At(k)` they land on the first key `>= k` (forward) and the last key `<= k` (backward). `BTree::entries_at` SHALL translate `Bounds` into the correct seek target and SHALL skip the initial entry when the bound is `Excluded`. Specifically:

**Forward iteration** (seek position determined by start bound):
- `Unbounded`: `Cursor::seek(tree, root, Seek::Edge)` (from the beginning)
- `Included(k)`: `Cursor::seek(tree, root, Seek::At(&k))`; the first entry (key == `k`) is yielded
- `Excluded(k)`: `Cursor::seek(tree, root, Seek::At(&k))`; if the first entry's key == `k`, skip it (advance once without yielding)

**Reverse iteration** (seek position determined by end bound):
- `Unbounded`: `Cursor::seek_back(tree, root, Seek::Edge)` (from the end)
- `Included(k)`: `Cursor::seek_back(tree, root, Seek::At(&k))`; the first entry (key == `k`) is yielded
- `Excluded(k)`: `Cursor::seek_back(tree, root, Seek::At(&k))`; if the first entry's key == `k`, skip it (advance_back once without yielding)

When `entries_at` is given `past: Some(p)`, the seek target SHALL be `Seek::Past(p)` in place of the one the near bound gives; entries outside the near bound are still skipped.

#### Scenario: Forward, Included start
- **WHEN** forward iteration with range `key_a..key_b` seeks to `key_a`
- **THEN** `key_a` IS yielded (start bound is `Included`)

#### Scenario: Forward, Excluded start
- **WHEN** forward iteration with `Scan::from(Some(&key_a))` seeks to `key_a`
- **THEN** `key_a` is NOT yielded; the cursor advances past it because the start bound is `Excluded`

#### Scenario: Reverse, Included end
- **WHEN** reverse iteration with range `key_a..=key_b` seeks back to `key_b`
- **THEN** `key_b` IS yielded (end bound is `Included`)

#### Scenario: Reverse, Excluded end
- **WHEN** reverse iteration with `Bounds::new(Included(key_a), Excluded(key_b))` and `Dir::Reverse` seeks back to `key_b`
- **THEN** `key_b` is NOT yielded; the cursor advances back past it because the end bound is `Excluded`
