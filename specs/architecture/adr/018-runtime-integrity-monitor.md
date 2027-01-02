# ADR-018: Runtime Integrity Monitor

**Status**: Accepted; amended 2027-01-02 (below)
**Date**: 2026-04-17
**Context**: ADV-ARCH-04 (master key in memory), analyst backpass contention 1

## Decision

A runtime integrity monitor runs as a side process on every storage node,
detecting signs of key material extraction attempts.

### Detection signals

| Signal | Detection method | Severity |
|---|---|---|
| ptrace attachment to kiseki processes | Monitor /proc/pid/status TracerPid | Critical |
| /proc/pid/mem reads on kiseki processes | inotify/audit on /proc/pid/mem | Critical |
| Debugger presence (gdb, lldb, strace) | Process enumeration | High |
| Core dump generation attempt | Monitor core_pattern, catch SIGABRT | Critical |
| Unexpected LD_PRELOAD on kiseki processes | Check /proc/pid/environ at startup | High |
| Process memory mapping changes | Monitor /proc/pid/maps periodically | Medium |

### Response

1. **Alert**: cluster admin + affected tenant admin(s) immediately
2. **Log**: audit event with full context (pid, signal, timestamp)
3. **Optional auto-response** (configurable):
   - Rotate system master key (new epoch, invalidate cached key)
   - Evict cached tenant KEKs (force re-fetch from KMS)
   - Kill the suspect process
4. **Do NOT**: shut down the storage node (availability over prevention —
   the attacker may already have the key; shutting down just causes an outage)

### Performance impact

Negligible. The monitor checks /proc periodically (every 1-5 seconds),
not on every crypto operation. Crypto operations themselves are not
a performance concern:
- HKDF derivation: ~1μs per call, ~25,000 calls/sec at line rate = ~25ms CPU/sec
- AES-256-GCM (the actual encryption): with AES-NI, ~5-10% of one core at 200 Gbps
- The bottleneck is the AEAD data encryption, not key derivation or monitoring

## Consequences

- Additional process per storage node (lightweight)
- Linux-specific (/proc-based detection); needs platform abstraction for other OS
- Not a prevention mechanism — it's detection and response
- False positives possible (legitimate debugging during development);
  monitor should be disableable in dev/test mode

## Amendment 2027-01-02: refuse first, then watch, from inside the process

Until this date nothing of this ADR ran. What was built differs from the text above, and where
they differ this section holds.

**The server and the keyserver refuse.** The first thing each does is `prctl(PR_SET_DUMPABLE, 0)`.
From then on no other program of the same user can attach to it or open its `/proc/<pid>/mem`; only root
can, and root can't be kept out by a process. Together with the core limit of 0 (I-O3) this closes
what the table above only detects. A read of `/proc/<pid>/mem` is therefore not watched: as a user
it fails, and `inotify` sees no reads in procfs.

**Each watches itself, every second, from a thread that does nothing else.** A process beside it would have to be allowed to look into
the memory that this is about, and could be stopped without anybody noticing.

| Sign | How it is seen |
|---|---|
| a debugger or tracer | `TracerPid` of every thread (one can attach to a single thread) |
| core dumps allowed again | `RLIMIT_CORE` is not 0 |
| memory readable again | the process is dumpable |
| a library from outside | `LD_PRELOAD`, `LD_AUDIT` or `/etc/ld.so.preload`, at the start |
| it stood still | five seconds or more between two looks |
| it cannot look | `/proc/self/task` cannot be read, for instance without free file descriptors |

A debugger stops all threads when it attaches, this one among them, and its `TracerPid` is gone when
they go on. So a debugger that holds the process is not seen as one: what is seen is that time is
missing. A server that was stopped with a signal, or got no processor time, gives the same sign.

Not watched: the names of running programs (a debugger that isn't attached does no harm, and one
with another name would pass), and changes of the memory map (a server maps memory all the time).

**What happens.** An error in the log, the metric `kiseki_memory_exposed{sign}`, and an audit record
of the class `SecurityDowngradeEnabled`: one for the cluster, with the node, and one for each tenant
whose key the node has in memory, without it. A tenant whose key comes into memory later is told
then of what is still there. A keyserver has the keys of all tenants, and records
for the cluster only. A record that can't be written is tried again until it is. A sign that stays
is told once; one that comes and goes at most every 10 minutes.

**Nothing is done by itself.** The node goes on serving. It can't rotate the system key (ADR-007 and
ADR-025 leave that to an administrator: `kiseki-admin keys rotate`), and killing the debugger would
need rights over other people's programs.

**Under the `dev` profile** nothing is refused or watched.

**Limits.** Root sees everything, and can take the watch out of the process. Missed is:

- a debugger that holds the process for less than five seconds, or ends it while it holds it;
- `perf record -p` and a read of `/proc/<pid>/mem` by root: neither attaches;
- a library that hides itself before the program's first line runs.

Between the start of the program and its first line another program of its user can open its memory,
and keep that open: Linux asks for the right when the file is opened, not when it is read. Who wants
to close this as well installs the two programs so that their user can run them and not read them
(owner root, mode 0711): Linux then lets nobody else look from the start on. Programs that look into
a running server as its own user (`gdb`, `strace`, `perf record -p`) stop working; as root they work.

A client is not watched. A mount has keys of its tenant in memory if it reads from the storage nodes
itself, and it runs on a machine that the tenant's own administrators look after.
