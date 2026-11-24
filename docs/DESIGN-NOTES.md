# Design notes and decisions

## Scope for the first iteration

Build a single-process embedded key-value engine. Do not add replication, SQL, transactions, a network protocol, or a distributed coordinator yet. Those are later projects and would obscure the storage correctness work.

## Initial API target (not implemented yet)

```rust
pub trait KvStore {
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()>;
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn delete(&self, key: &[u8]) -> Result<()>;
}
```

The first version will use byte keys and byte values. UTF-8 assumptions belong in higher-level examples, not the storage engine.

## Durability decision to make in Milestone 2

Start with a strict per-write durability mode: append a complete WAL record and call `sync_data` before acknowledging the write. Later add configurable group commit and explicitly document the durability window. Never claim a write is durable before the selected sync policy says it is.

## Recovery policy

- A short final record is a torn tail and may be truncated to the last valid byte offset.
- A checksum mismatch is corruption and must cause recovery to fail loudly in the initial implementation.
- An invalid record in the middle of the log must never be silently skipped.

## Sequence semantics

Sequence numbers are strictly increasing within one database history. For a key, the record with the largest visible sequence number wins. Deletes are represented as tombstones, not physical removal from the memtable or SSTable.
