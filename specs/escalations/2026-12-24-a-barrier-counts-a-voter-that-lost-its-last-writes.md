# A read barrier counts a voter that lost its last writes

**Status:** OPEN, to be closed by slice A of `I-L16` (ADR-047 Rev-3, R3-3). Found by reading, 2026-12-24 (adversary,
gate 1 of that section). No failing test yet: it is the first test of slice A.

**Lemmas:** `I-V3`, `I-V5`; also `I-L2` through election recovery. **Severity:** High.

**What happens.** An intent is acknowledged when `min_acks` voters hold it. Each syncs its store every 100 ms, not before
it answers (O4). A voter that loses power can therefore come back without an intent that was counted from it. A barrier
gathers the pending intents of `N − min_acks + 1` voters and takes that for everything acknowledged. It does not ask
whether a voter lost something.

**Execution** (`N = 3`, `min_acks = 2`):
1. `s` is acknowledged by nodes 1 and 3.
2. Node 3 loses power within 100 ms and comes back without `s`. Node 1 is cut off.
3. Node 2 leads. A barrier gathers from 2 and 3. That is enough, and the barrier is answered.
4. A POSIX read, a read that presents its token, or the check before a DELETE misses `s`.

`s` is not lost: node 1 still holds it, and it is incorporated when node 1 is back.

**Decision (architect default, 2026-12-24).** Recovery and barriers count only voters that are complete, as the floor's
round does, or have an answer from every voter. *Cost:* in the case above they are refused until node 1 is back. *Rejected:* a sync before each
acknowledgement, which O4 decided against for its cost.
