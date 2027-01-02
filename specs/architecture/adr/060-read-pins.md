# ADR-060: Read pins

**Status**: Accepted (rev 3, 2026-12-28), as a design. Rev 1 did not pass Gate 1 (4 High, 4 Medium, 3 Low); rev 2 did,
on five conditions, which rev 3 has (parity file, "Gate 1 of ADR-060"). Which slices are built is in the parity file.

**Slot check**: no ADR title or text covers read pins. ADR-013 and ADR-014 own what a POSIX and an S3
read may return, ADR-033 and ADR-034 splits and merges, ADR-040 the composition store, ADR-059 the rights;
none is changed in what it decided. This builds `I-V4` and D27d (issue #333).

## Problem

A client that reads many objects of a namespace, while others write there, has no way to see one
state of it. `I-V4` promises a pin with a bounded lifetime, its kernel is proven, and nothing serves it.

## Decisions

**D1. What a pin is.** A pin is made for a namespace. In each shard of the namespace's map it is an entry of
the shard's replicated state: an id, the tenant, the namespace, a time to live, `w`, the shard's tip when
the log took it, the shard's key range at that moment, and the index of the entry in the shard's Raft log. It keeps the prefix `w` readable. There is no cut across shards
(`theorem.md` (R)): each has its own `w`. Every write that was acknowledged before the pin was asked for is in its
prefix: the shard's leader settles its intents first, as for a POSIX read. The entry is made as well in every shard that was merged into
one of these, and so on: such a shard is in no map and still counts the references of the rows that it gave (ADR-034 §2a).

*Order.* A shard that rows came from gets its entry before the shard that has them now, by the line of splits and merges that a
shard was born from. An object that is deleted between the two entries is then in no prefix, or its chunks are kept.

A pin holds if the ranges of its entries tile the namespace's key space, without a gap and without an overlap, and every shard in the line of one of them has an entry. *Since ADR-034 §2b rev 3:* a shard whose counts have gone to the one that it was merged into needs none, and gets none from then on. The entries are made in the order of the keys. If a split or merge came between, the entries are released and made anew.

**D2. How long.** The client says how long, up to the namespace's longest, and 60 s if it says nothing (`clamp_pin_ttl_ms`).
The longest is 5 minutes unless the tenant's admin sets less for the namespace; 0 means no pins. A pin ends when it is released, or when its time is over. Nobody
can prolong it; who needs longer makes another, of a later state.

*Whose clock.* The age of a pin is in the shard's replicated state. While there are pins the leader adds, every 5 s, the time that has passed
since its last addition was applied, by its monotonic clock; a pin's first addition only starts its count. An addition names the one that it follows, and any other is ignored: one that is sent twice counts once.
A new leader counts from when it has the last one applied, not from before. The state machine ends
what is older than its time to live (`is_pin_expired`). A new leader goes on from there and loses at most 5 s and the election. So a pin is never shorter than was asked, and
longer only by about 10 s and that. Clients are told what was asked for, counted from before the first entry was made.

**D3. What it keeps.** While a shard has a pin,
- its log is not pruned beyond `w` (`pin_protects_sequence`), and not until 10 s after the pin's end: a node that is cut off may still answer by it (D4);
- a chunk whose row in the shard lost its last reference after the pin's entry, by the index of the Raft log, is kept. The tip would not do: a decrement does not move it, and a shard that was merged has no other entries. No node frees its copy, a drain moves it, and repair makes
  it whole again, as if it were referenced. When no pin keeps it any more it is one without a reference, and its grace begins.

A pin holds up neither a split nor a merge: the snapshots of D4 have the rows of before, and the parent goes on counting their
references. A destroyed key is destroyed: a pin does not hold up a crypto-shred.

**D4. Who can read by it.** A node applies a shard's log up to exactly `w` and then takes a snapshot of its
composition store, which it holds until the pin has gone. That the store is at `w`, and has it as a fold of the log, is read from the snapshot itself. It asks for pins after it has read entries from the log, so it cannot pass a `w` unseen. A node that was not there,
that started since, or that got the shard's rows as a whole from another node has no snapshot, and answers *unavailable*, never "not found".

The store has the rows of all shards. From the snapshot for a shard only the rows count that the shard has in it (row attribution, ADR-040 §D6.2)
and whose key is in the range of the pin's entry, and a name only if the row that it leads to counts. A pinned read uses these and nothing else: not the cache
of rows, not writes that are on their way, not what is known of deletes since.

A node answers by a pin only while it has a confirmation of the shard, at most 10 s old
(`READ_CONFIRMATION_MAX`), that still has the pin. A node that is cut off never hears of a pin's end. So it drops the snapshot when it has known the pin for the
longest time that there is and those 10 s; nobody was told that a pin holds that long.

**D5. How old it may be.** A read that names a pin is an object read whose preference is the pin's age
(`I-CS2`). A compliance bound cannot be overridden (`I-K9`): a namespace that has one takes no pins, and if it gets one, the pins that it has
are not read by any more. This is judged at every read.

**D6. Rights.** A pin gives no rights. Whoever may know of the namespace may make one. Each read by it is
judged as (Z) says: the lists of the prefix that it is answered from, with the namespace's list and policy of now. ADR-059 D7 has two rules for judging by
several shards, and they hold here: what a row or the namespace's list was judged by, and what has gone from a shard, must be in the snapshots; a position in a shard without an entry is not. Otherwise a reader for whom a directory was opened after it was
cleaned would see what it was cleaned of. An ordinary read waits for its node to catch up; a pin never does, so the answer is *unavailable*. In effect a change of
the namespace's own list or policy ends the use of older pins at once.

One shard is left out of the first rule. Every namespace has an own shard besides those in its map, and what a list was judged by names it too. If the pin has no entry there, it is in no map of the
namespace and never was, so it has none of its objects and names, and nothing that was seen there can matter.

*A directory that is closed after the pin was made.* By an older pin it is read as before, until the pin ends: that is what (Z) and `I-Acc9` permit an object read whose preference is the pin's age,
and to judge what was there then by the list of now would show what was replaced before a directory was opened. It lasts 5 minutes at most. Who needs it at once
closes the namespace, or sets its longest pin to 0, which ends the use of all its pins.

Whether the namespace-wide part is in the snapshots is judged before an object is looked for, so the answer does not tell which ids there are. Another tenant's namespace is answered as one that
does not exist. What a namespace allows is told only to who may know of it.

**D7. How many.** A shard has at most 1,024 pins, and a tenant as many as are still free after it (so one alone gets 512). One more is refused
(RESOURCE_EXHAUSTED). A shard's leader takes pins five times a second at most and puts those that wait into one command, so they share a `w` and a snapshot. It takes releases in the same way, and one
of a pin that the shard does not have puts nothing in the log.

**D8. Where.** The native API: to make one, to release it, and to read an object, look at it (each by name or by id) and list, by a pin. These are calls of their own
(`MakeReadPin`, `ReleaseReadPin`, `GetObjectByPin`, `HeadObjectByPin`, `ListObjectsByPin`): the framed binding has no room for a new field in a message that there is.
S3 and NFS have no word for it. A server of one node without a Raft log has no pins: nobody there counts their age (UNIMPLEMENTED). `view.proto`'s `AcquirePinRequest` names a view by an id that no shipped view
has; the namespace takes its place. The id is 128 random bits. Who knows it, and is of its tenant, can use and release it. If a pin cannot be made in every shard, its entries are released.

*What the theorem's pin is.* It expires when the client was told that it does, which is before any entry ends. A release takes it away before the first
entry goes.

## Consequences

- With a pin, chunks and store keep up to 5 minutes of overwritten data. The nodes' embedded database keeps old versions of all its
  rows while it has a snapshot, those of other tenants too: rows, not content.
- A pin does not outlive the restart of all nodes that can answer by it.
- What the pin makes readable is what was readable then to who may read now. It is no backup.

- While a split has cut a shard's log and is not in the map yet, no pin can be made: to ask waits up to 10 s and is then
  refused as *unavailable*. The same goes for a merge.
- A directory that is made, or given another list, while a pin is being made can leave the pin without what its rights were judged by.
  Reads below it by that pin are then *unavailable*; another pin has it.
- A client that goes away while its pin is being made leaves entries that nobody will use. They end by their time.

## Alternatives

- *A journal of what each change replaced*, kept while there are pins. It would outlive a restart. It is
  another store to keep in step with the first, and the embedded database has snapshots.
- *Splits and merges wait for pins* (rev 1). Writes wait while a split is under way, so a reader could stop a shard's writers.
- *The end of a pin by a wall clock.* One wrong clock would end pins early, or never.
- *Pins only at the node that the client talks to.* Then no other node knows not to free a chunk.

## Amendment (2027-01-02): a pin is read at a member

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 12, 13 and 18 of `specs/implementation/phase-32-order.md`). Until then: every node has the shards and keeps the snapshots of D4.

Only the members of a shard have its rows, so only they have the snapshot of a pin. A node without the shard asks a member, and the next one if that came to the shard after the pin was made. If none has it, the answer is *unavailable*, as in D4. Pins are made and released
at the shards' leaders, as before.
