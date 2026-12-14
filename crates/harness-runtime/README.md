# harness-runtime

The agent loop, permissions, hooks, sub-agents, and session stores for Harness.
`docs/ARCHITECTURE.md` at the repository root describes the loop. This file
covers session storage: what `FileSessionStore` writes to disk, what it
guarantees, and how it recovers from crashes.

## Session storage

A `SessionStore` keeps two things per session:

- a **snapshot**: the `Session` as of the last durable event (transcript,
  status, usage, next sequence number);
- an **event log**: every `Event` the agent emitted, in order.

`Agent::emit` appends the event to the log first and then saves the snapshot.
Stream deltas (`EventKind::is_transient()`) are appended without a snapshot
save, because the complete message that follows supersedes them.

`MemoryStore` keeps both in memory. `FileSessionStore` keeps them on disk and
is described below.

### On-disk layout

```
<root>/
  <session id as 32 hex digits>/
    session.json     snapshot: one line of compact JSON, replaced atomically
    events.jsonl     event log: one JSON event per line, append-only
    summary.json     what a session list shows; rebuilt from session.json if needed
    session.lock     present while a holder has the session locked
    *.tmp            a file being written; renamed over its target when complete
  .deleted-<id>-<random>/   a session directory on its way to being removed
```

Only directories named like a session ID are sessions. Anything else in the
root is ignored by listing.

`session.json` and `events.jsonl` are the data. `summary.json` and
`session.lock` can be deleted at any time while no store is running: the
summary is rebuilt, and a lock without a live holder means nothing.

### Durability

| Operation | What is on stable storage when the call returns |
| --- | --- |
| `append` of a durable event | The event and every delta before it, written and synced (`fdatasync`). |
| `append` of a stream delta | Nothing yet. The delta is in memory. |
| `save` | The complete new snapshot, synced before it is renamed over the old one. |

A reader of `session.json` sees the old snapshot or the new one in full, never
a mixture: the new content is written to a temporary file and renamed into
place.

Buffered deltas are written to the log, without a sync, at the first of:

- the next durable `append` for the session (deltas first, so order is kept);
- `events()`, `journal()`, or `flush()` on the same store;
- `FileStoreOptions::transient_flush_interval` after the delta arrived
  (50 ms by default);
- the buffer reaching `FileStoreOptions::max_buffered_bytes` (256 KiB);
- the store being dropped, or the log being evicted from the open-log cache.

So a process that is killed can lose the deltas of the last 50 ms, and a
machine that loses power can lose every delta since the last durable event.
Neither loses a durable event that `append` acknowledged, and neither loses
any part of the transcript: deltas are never part of the snapshot.

Limits of these guarantees:

- The rename of a new snapshot is atomic but its directory entry is not
  synced. After a power failure the previous snapshot may reappear. The event
  log still holds every acknowledged event.
- On macOS, `fsync` hands data to the drive without forcing the drive's own
  cache to flush. The store does not issue `F_FULLFSYNC`.
- A delta accepted for a session whose directory was deleted a moment earlier
  is discarded at the next flush; the following `append` reports `NotFound`.

The store keeps up to `FileStoreOptions::max_open_logs` (64) log files open
and closes the least recently used one beyond that. Before each write it
checks that the open file still is the one at the log's path and has the
length this store expects. A session directory that was deleted yields
`StoreError::NotFound` instead of a write into an unlinked file, and an append
by another writer is noticed before the next write (see below).

### Sequence numbers

Events of a session are numbered from 1 without gaps. `append` accepts only
the next number and otherwise returns `StoreError::SequenceConflict` without
writing anything. The file store learns the last number from the tail of the
log when it first appends to a session, so the check holds across restarts.

After a crash in the middle of a response, the log is ahead of the snapshot by
the deltas that were streaming. `load` recognises a tail made only of deltas
and returns the snapshot with `next_sequence` moved past it, so the session
can be resumed. A log that is ahead by a *durable* event means the snapshot
was not saved after that event; `load` returns the snapshot as stored and the
next `append` fails with `SequenceConflict`. Rebuild the session from the log
(`replay`) in that case.

### Recovery from a torn write

A crash during an append can leave a partial record at the end of
`events.jsonl`. No caller was told that event was stored.

- `events()` returns the events before the partial record and logs a warning.
- `FileSessionStore::journal()` returns the same prefix plus a
  `JournalIssue::TruncatedFinalLine` saying where the partial record starts.
  It also validates sequence numbers, which `events()` leaves to replay and
  verification.
- Reading never modifies the log. The next `append` to the session removes
  the partial record first, so the new event is never glued to it.

A complete line that is not an event cannot be explained by an interrupted
append. `events()` then fails with `StoreError::CorruptJournal`, which carries
the line and byte offset, and `append` refuses to write after it. `journal()`
still returns the readable prefix and `valid_prefix_len`; truncating the file
to that length (after copying it) makes the session usable again at the cost
of the events after the damage.

A durable append that fails part-way (a full disk, an I/O error, a failed
sync) returns the error and cuts the partial record off before the store
writes to that log again.

### Locking

`SessionStore::lock(id)` claims a session until the returned `SessionGuard` is
dropped. A second claim, from this process or another, fails with
`StoreError::Locked`, which names the holder. The lock is advisory: `save` and
`append` do not check it, so every writer has to take it. `delete` does take
it. Stores without locking return a guard for which `is_exclusive()` is false.

The file store creates `session.lock` with `create_new`. The file holds the
holder's process ID, host name, the time it took the lock, and a random token
that proves ownership when the lock is released.

A holder that crashes leaves its lock file behind. Such a lock is taken over
when its holder is gone, which is decided like this:

- **Holder on this host**: is its process alive? Linux looks at `/proc/<pid>`;
  other Unix systems run `kill -0 <pid>`, which sends no signal. A lock whose
  process is alive is never taken over, however old it is.
- **Holder on another host, or a process that cannot be checked** (a network
  file system, or a platform with neither probe): the holder refreshes the
  lock file's modification time every `LockTiming::heartbeat_interval` (5 s).
  The lock is stale once that time is older than `LockTiming::stale_after`
  (30 s).

The crate forbids `unsafe`, so it cannot call `kill(2)` or `flock(2)` itself;
that is why the process check goes through `/proc` or a child process.

Limits:

- Process IDs are reused. If a holder crashes and an unrelated process gets
  its ID, the lock looks held until that process exits.
  `FileSessionStore::break_lock(id)` removes a lock regardless of holder.
- The heartbeat comparison uses wall clocks. Hosts that share a session
  directory need clocks that agree to well within `stale_after`.
- Two processes that judge the same lock stale at the same moment can race
  for it. The takeover renames the stale file away and checks that it moved
  the file it judged, and every holder re-reads its token on each heartbeat
  (`SessionGuard::is_lost()`). That narrows the race; it does not close it on
  file systems without atomic rename.

Without the lock, two writers to one session are still stopped from
corrupting the log in most cases: a store sees that the log grew behind its
back before its next write and the second writer gets a `SequenceConflict`.
Two appends that land between each other's check and write are not caught.
Use the lock.

### Deletion

`SessionStore::delete(id)` removes a session. The file store takes the session
lock (so a session in use is refused with `StoreError::Locked`), renames the
directory to `.deleted-<id>-<random>` in one step, and then removes it. A
concurrent reader therefore sees the whole session or `NotFound`. If the
process dies between the rename and the removal, the leftover directory is
removed the next time a store opens the root. Sessions spawned by the deleted
session (its sub-agents) are separate sessions and are kept.

### Listing

`list()` reads `summary.json` of each session: ID, title, status, `updated_at`,
message count, parent ID, and workspace. `save` writes it after the snapshot,
stamped with the size and modification time of the snapshot it describes. A
summary that is missing, unreadable, or stamped for a different snapshot is
ignored: the snapshot is parsed instead and the summary rewritten. Sessions
saved before summaries existed are indexed by the first listing.

A session whose snapshot cannot be parsed is left out of the listing and
logged; it does not fail the call.

### Schema versions

`migration.rs` adds a `schema_version` field to snapshots and events written
before versions existed. The store reads records with or without the field
and does not write it, so everything the store writes is version 0 to
`detect_schema_version`, and a snapshot the store rewrites after a migration
is version 0 again. `tests/fixtures/storage-current/` holds a session exactly
as the store writes it today; `tests/store_migration.rs` fails when that shape
changes.

### Measurements

`cargo run --release -p harness-runtime --example store_bench` compares the
store with a copy of the implementation it replaced. On an Apple-silicon
laptop (APFS), otherwise idle:

| Workload | Before | After |
| --- | --- | --- |
| Append 10,000 stream deltas and one durable event | 261 ms | 13 ms |
| List 1,000 sessions with 200-message transcripts | 99 ms | 16 ms |
| Save a 2,000-message snapshot | 5.2 ms, 1,144,346 bytes | 5.1 ms, 962,275 bytes |

The snapshot save did not get faster, because 4.3 ms of it is the sync and
rename that a session with no transcript pays too. What would help is saving
less often. The store cannot decide that on its own: `Agent::emit` waits for
each save before it appends the next event, so there is never a later durable
event queued behind a save, and a save that returned without a current
snapshot would break the contract that `tests/failure_injection.rs` pins. The
saving has to come from the agent saving once after a group of events it
emits back to back.
