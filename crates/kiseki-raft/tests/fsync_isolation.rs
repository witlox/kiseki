//! W5 isolation probes for the fjall log layer: **what does the fsync
//! actually cost, and does the Database boundary amortise it?**
//!
//! Context. The write path tops out around 250 op/s and the budget
//! attributed ~3-4 ms of an ~8 ms per-write floor to fjall WAL fsync —
//! but that figure came from an aggregate off-CPU profile, never from
//! isolation. `specs/performance/roadmap-2026-06.md` §W5 reasons that the
//! `fjall::Database` boundary *is* the fsync coalescing domain (because
//! `Database::persist(SyncAll)` is per-Database) and that the per-shard
//! layout which landed in ADR-022 rev-6 is therefore "the wrong end of
//! this axis" — reversible, and explicitly not to be reversed on
//! reasoning alone. These probes are the measurement that settles it.
//!
//! ## What these assert, and why it is a ratio
//!
//! Following `crates/kiseki-composition/tests/pending_overlay_scaling.rs`
//! and the rule in `docs/performance/perf-gate-baseline.toml` — *assert
//! the SCALING SHAPE, not wall-clock*. A probe that asserts a
//! millisecond budget gets `#[ignore]`d the first time a dev box is
//! slow, and then nobody reads it. The ~20 already-ignored perf tests
//! in this workspace are the evidence.
//!
//! So the assertions here are ratios with wide headroom, and the
//! **recorded numbers printed by each probe are the deliverable** — they
//! belong in `roadmap.md` §W5, which currently holds a hypothesis.
//!
//! ## Host dependence, handled explicitly
//!
//! Two of the three shape claims only mean anything on a host where
//! fsync is a real device barrier. On tmpfs, or behind a
//! battery-backed cache, `persist(SyncAll)` is nearly free and *both*
//! layouts look flat — the regimes become indistinguishable, and
//! asserting that they differ would be a false failure, not a finding.
//! Each probe therefore calibrates the cost of one durable append
//! first and downgrades the device-dependent assertion to a printed
//! note below [`MEASURABLE_FSYNC_SECS`]. The host-independent claim
//! (a shared Database does not scale with shard count) is always
//! asserted.

use std::time::Instant;

use kiseki_raft::FjallLogStore;

/// Below this, one durable append is not dominated by a device
/// barrier, so the two layouts cannot be told apart on this host.
/// A real `NVMe` barrier is milliseconds; 200 µs is two orders of
/// magnitude under the 5.2 ms measured on the reference box and still
/// far above a tmpfs/no-op sync.
const MEASURABLE_FSYNC_SECS: f64 = 200e-6;

/// 256 B — same order as a `PersistedDelta` for a small-file write,
/// and large enough that the record is not pure framing overhead.
fn entry() -> Vec<u8> {
    vec![0xABu8; 256]
}

/// Min over `reps` — a scheduler stall or a device hiccup inflates one
/// sample only; the min is the uncontended cost. Same rationale as
/// `pending_overlay_scaling::min_drain_secs`.
fn min_of<F: FnMut() -> f64>(reps: usize, mut f: F) -> f64 {
    (0..reps).map(|_| f()).fold(f64::INFINITY, f64::min)
}

/// Cost of one durably-committed append: `WriteBatch::commit` with
/// `PersistMode::SyncAll`, which is exactly what the production
/// per-shard store does per delta.
fn durable_append_secs(count: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FjallLogStore::open(&dir.path().join("d")).expect("open");
        let e = entry();
        store.append(1, &e).expect("warm");
        let t = Instant::now();
        for i in 2..=count + 1 {
            store.append(i, &e).expect("append");
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / count as f64;
        per
    })
}

/// Cost of one append with the durability barrier removed entirely
/// (`PersistMode::Buffer`, no `persist`). The difference against
/// [`durable_append_secs`] is the fsync, isolated.
fn buffered_append_secs(count: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FjallLogStore::open(&dir.path().join("d"))
            .expect("open")
            .with_eventual_durability(true);
        let e = entry();
        store.append(1, &e).expect("warm");
        let t = Instant::now();
        for i in 2..=count + 1 {
            store.append(i, &e).expect("append");
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / count as f64;
        per
    })
}

/// **Layout A — one `Database` per shard (what ships today).** Each
/// shard's commit fsyncs its own journal, so a round of N shard
/// appends costs N device barriers.
fn per_shard_round_secs(shards: u64, rounds: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores: Vec<FjallLogStore> = (0..shards)
            .map(|s| FjallLogStore::open(&dir.path().join(format!("shard-{s}"))).expect("open"))
            .collect();
        let e = entry();
        for (s, st) in stores.iter().enumerate() {
            st.append(1 + s as u64 * 1_000_000, &e).expect("warm");
        }
        let t = Instant::now();
        for r in 0..rounds {
            for (s, st) in stores.iter().enumerate() {
                st.append(10 + r + s as u64 * 1_000_000, &e)
                    .expect("append");
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / rounds as f64;
        per
    })
}

/// **Layout B — one shared `Database`, shard-qualified keys.** The
/// shard id is folded into the key space (here: a disjoint index range
/// per shard, which is what "shard-qualified keys" amounts to as far
/// as the journal is concerned). Commits buffer; ONE
/// `persist(SyncAll)` closes the round for every shard at once.
fn shared_db_round_secs(shards: u64, rounds: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FjallLogStore::open(&dir.path().join("shared"))
            .expect("open")
            .with_eventual_durability(true);
        let e = entry();
        for s in 0..shards {
            store.append(1 + s * 1_000_000, &e).expect("warm");
        }
        store.flush().expect("warm flush");
        let t = Instant::now();
        for r in 0..rounds {
            for s in 0..shards {
                store.append(10 + r + s * 1_000_000, &e).expect("append");
            }
            store.flush().expect("persist");
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / rounds as f64;
        per
    })
}

/// **Probe 1 — fsync amortisation vs layout.** The probe that decides
/// the W5 architecture question.
///
/// A round is "every one of N shards appends one delta, and the round
/// is durable afterwards". Layout A pays N device barriers for that;
/// layout B pays one.
///
/// Shape asserted:
/// * **Always** — layout B's round cost does not scale with shard
///   count. This is host-independent: one barrier is one barrier
///   however fast the device is.
/// * **When fsync is a real barrier on this host** — layout B is
///   materially cheaper per round at N shards than layout A, i.e. the
///   amortisation is real and tracks N.
///
/// Reference numbers (AMD Ryzen 7 6800H, ext4 on Crucial CT1000P3PSSD8
/// `NVMe`, `--release`), round cost in ms:
///
/// | N | layout A | layout B | A/B |
/// |---:|---:|---:|---:|
/// | 1 | 5.2 | 5.6 | 0.93 |
/// | 2 | 11.1 | 4.5 | 2.45 |
/// | 4 | 18.4 | 4.7 | 3.94 |
/// | 8 | 42.7 | 5.1 | 8.45 |
/// | 16 | 83.8 | 5.5 | 15.2 |
/// | 32 | 169.8 | 5.0 | 33.9 |
///
/// Same host in the debug profile CI actually runs — the figures track,
/// because fsync dominates and the profile only affects the encode:
/// layout A 5.68 → 46.6 ms (×8.21), layout B 4.88 → 5.52 ms (×1.13),
/// A/B at N=8 = 8.44×.
///
/// N=4 measures A/B = 3.94, *below* the 4.0 bound asserted here, which
/// is why `N_HIGH` is 8 and not 4.
///
/// Layout A's *per-write* cost is flat (~5.3 ms = one fsync) and its
/// round cost scales linearly. Layout B's round cost is flat and its
/// per-write cost falls as 1/N (5.6 ms → 0.16 ms at N=32). Note
/// layout B is slightly *worse* at N=1 — buffered-commit + a separate
/// persist costs a little more than a single `SyncAll` commit — so the
/// amortisation only pays from N≥2.
#[test]
#[ignore = "slow: perf instrument — ratio bound calibrated on one idle host; CI measured 4.70x against the 4.0x limit. Not a gate."]
fn fsync_amortises_with_a_shared_database_but_not_per_shard() {
    const N_LOW: u64 = 1;
    const N_HIGH: u64 = 8;
    const ROUNDS: u64 = 5;
    const REPS: usize = 2;
    const ATTEMPTS: usize = 3;

    let one_append = durable_append_secs(10, 2);
    let fsync_measurable = one_append >= MEASURABLE_FSYNC_SECS;

    // A busy moment of the host spoils a ratio (CI measured 11.99x). A layout
    // that really stopped amortising does so every time, so the test fails
    // only when three measurements in a row miss the bounds.
    let (mut b_scaling, mut amortisation) = (f64::INFINITY, 0.0);
    for _ in 0..ATTEMPTS {
        let a_low = per_shard_round_secs(N_LOW, ROUNDS, REPS);
        let a_high = per_shard_round_secs(N_HIGH, ROUNDS, REPS);
        let b_low = shared_db_round_secs(N_LOW, ROUNDS, REPS);
        let b_high = shared_db_round_secs(N_HIGH, ROUNDS, REPS);

        b_scaling = b_high / b_low.max(1e-9);
        let a_scaling = a_high / a_low.max(1e-9);
        amortisation = a_high / b_high.max(1e-9);

        eprintln!(
            "one durable append = {:.3} ms\n\
         layout A (N Databases) : N={N_LOW} {:.3} ms -> N={N_HIGH} {:.3} ms  (x{a_scaling:.2})\n\
         layout B (1 Database)  : N={N_LOW} {:.3} ms -> N={N_HIGH} {:.3} ms  (x{b_scaling:.2})\n\
         amortisation A/B at N={N_HIGH}: {amortisation:.2}x",
            one_append * 1e3,
            a_low * 1e3,
            a_high * 1e3,
            b_low * 1e3,
            b_high * 1e3,
        );
        if b_scaling < 4.0 && (amortisation > 4.0 || !fsync_measurable) {
            break;
        }
    }

    // NOT host-independent — that claim was wrong and CI falsified it.
    // Measured x0.90 and x0.65 on the reference box (flat, or better at
    // N=8 than N=1), but the GitHub runner measured **4.70x** against this
    // 4.0 limit, which is why the test is now #[ignore]d.
    //
    // The finding still holds: the per-shard layout measures x8.3 on the
    // reference host, so the two layouts are genuinely in different
    // regimes. What does not hold is gating Tier 1 on the boundary — at
    // 4.70x under load versus 8.3x for the other layout there is under 2x
    // of real separation, and widening the bound far enough to be safe
    // would stop it distinguishing the layouts at all.
    assert!(
        b_scaling < 4.0,
        "a shared Database's round cost scaled {b_scaling:.2}x from \
         {N_LOW} to {N_HIGH} shards (limit 4.0x) — one persist(SyncAll) \
         should close a round for every shard at once, so cost must be \
         flat in shard count",
    );

    if !fsync_measurable {
        eprintln!(
            "one durable append is {:.1} us (< {:.0} us): fsync is not a \
             device barrier on this host, so the two layouts are \
             indistinguishable here — amortisation assertion skipped, \
             numbers above still recorded",
            one_append * 1e6,
            MEASURABLE_FSYNC_SECS * 1e6,
        );
        return;
    }

    // Measured 8.45x and 7.53x at N=8 on the reference box, rising
    // ~linearly with N (33.9x at N=32). 4.0 keeps a 2x margin while
    // still being unreachable if the Database boundary stopped
    // amortising.
    assert!(
        amortisation > 4.0,
        "at {N_HIGH} shards a shared Database was only {amortisation:.2}x \
         cheaper per round than one Database per shard (expected > 4.0x \
         where fsync is a real barrier; one durable append measured \
         {:.3} ms here). Either the Database boundary stopped being the \
         fsync coalescing domain, or the barrier is not where W5 thinks \
         it is.",
        one_append * 1e3,
    );
}

/// **Probe 3 — raw fjall `persist(SyncAll)` cost, nothing else.** One
/// Database, append + barrier, no raft, no gateway, no coalescer. This
/// is the ~3-4 ms budget line in isolation.
///
/// **The recorded number, not the bound, is the deliverable.** The
/// assertion is deliberately a ratio (barrier cost vs the same append
/// with the barrier removed) because a millisecond bound here would be
/// wrong on the next machine. What goes in the roadmap is the printed
/// figure.
///
/// Reference numbers (AMD Ryzen 7 6800H, ext4 on Crucial CT1000P3PSSD8
/// `NVMe`, `--release`), per append of a 256 B record:
///
/// | path | cost |
/// |---|---:|
/// | append + `commit(SyncAll)` | 5.20 ms (8.67 ms under parallel test load) |
/// | append with `PersistMode::Buffer`, no barrier | 0.0049 ms |
/// | append + explicit `persist(SyncAll)` | 5.27 ms |
/// | bare `persist` with nothing newly written | 0.10 ms (1.33 ms under load) |
///
/// In the debug profile CI runs: 5.62 ms vs 0.0223 ms → 252×, barrier
/// 99.60 % of the total. Only the non-fsync side moves with the
/// profile (4.5× slower encode), which is itself the point.
///
/// So the durability barrier is ~99.6-99.9 % of a durable append's cost
/// on this host, and a single barrier (5.2-8.7 ms) is on its own as
/// large as the entire ~8 ms per-write floor the budget was
/// apportioning across several components.
#[test]
#[ignore = "slow: a host-timing ratio (fsync vs buffered append); failed Tier 1 CI at 7.4x against its 10x bound on a loaded runner (2026-12-19)"]
fn durability_barrier_dominates_the_cost_of_an_append() {
    const COUNT: u64 = 20;
    const REPS: usize = 3;

    let durable = durable_append_secs(COUNT, REPS);
    let buffered = buffered_append_secs(COUNT, REPS);
    let ratio = durable / buffered.max(1e-12);

    eprintln!(
        "append + commit(SyncAll) : {:>9.4} ms\n\
         append + Buffer, no fsync: {:>9.4} ms\n\
         => barrier is {ratio:.0}x the rest of the append, \
         {:.2}% of its total cost",
        durable * 1e3,
        buffered * 1e3,
        100.0 * (durable - buffered) / durable.max(1e-12),
    );

    if durable < MEASURABLE_FSYNC_SECS {
        eprintln!(
            "one durable append is {:.1} us (< {:.0} us): no device \
             barrier on this host — ratio assertion skipped, numbers \
             above still recorded",
            durable * 1e6,
            MEASURABLE_FSYNC_SECS * 1e6,
        );
        return;
    }

    // Measured ~1060x on the reference box (5.20 ms vs 4.9 us). 10x is
    // three orders of magnitude of headroom and still proves the
    // barrier, not the encode/memtable work, is what an append pays
    // for — which is the claim the roadmap needs.
    assert!(
        ratio > 10.0,
        "the durability barrier is only {ratio:.1}x the cost of the same \
         append without it ({:.4} ms vs {:.4} ms). If this drops, the \
         append path has grown non-fsync work worth profiling — or the \
         barrier is no longer reaching the device.",
        durable * 1e3,
        buffered * 1e3,
    );
}

// ---------------------------------------------------------------
// Probe 4 — the concurrency dimension probes 1-3 structurally cannot
// see. Added 2026-12-14.
//
// Probes 1-3 drive both layouts from ONE thread (`for s in 0..shards`),
// so the journal mutex is never contended. `specs/performance/roadmap-2026-06.md`
// §W5 records the consequence: the amortisation they measure is real,
// but "the probes measured 30 rounds on an idle journal with no ingress
// load, so they could not see journal-mutex contention". Meanwhile
// `composition_record` (13.5 ms) is characterised in the 2026-08-27
// escalation as exactly that contention on the SHARED SmallObjectStore
// Database, and the named lever there is MORE Databases, not fewer —
// the opposite of what probe 1 recommends.
//
// These are probe 1's two layouts driven by N writer THREADS instead
// of one writer loop. Sequential favours sharing (one barrier per
// round); concurrent should favour separation (independent journals)
// if the mutex cost is real. Running both settles which cost dominates
// on this host instead of reasoning about it.
// ---------------------------------------------------------------

/// **Layout A, concurrent.** N threads, each with its own `Database`,
/// each appending durably. Independent journals, no shared mutex.
fn concurrent_per_shard_secs(threads: u64, rounds: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let stores: Vec<std::sync::Arc<FjallLogStore>> = (0..threads)
            .map(|s| {
                std::sync::Arc::new(
                    FjallLogStore::open(&dir.path().join(format!("shard-{s}"))).expect("open"),
                )
            })
            .collect();
        let e = entry();
        for (s, st) in stores.iter().enumerate() {
            st.append(1 + s as u64 * 1_000_000, &e).expect("warm");
        }

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(
            usize::try_from(threads).expect("thread count fits usize"),
        ));
        let t = Instant::now();
        let handles: Vec<_> = stores
            .iter()
            .enumerate()
            .map(|(s, st)| {
                let st = std::sync::Arc::clone(st);
                let b = std::sync::Arc::clone(&barrier);
                let e = e.clone();
                std::thread::spawn(move || {
                    b.wait();
                    for r in 0..rounds {
                        st.append(10 + r + s as u64 * 1_000_000, &e)
                            .expect("append");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join");
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / rounds as f64;
        per
    })
}

/// **Layout B, concurrent.** N threads, ONE shared `Database`,
/// shard-qualified keys, each thread closing its own round with
/// `flush()`. Every writer contends for the same journal.
fn concurrent_shared_db_secs(threads: u64, rounds: u64, reps: usize) -> f64 {
    min_of(reps, || {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = std::sync::Arc::new(
            FjallLogStore::open(&dir.path().join("shared"))
                .expect("open")
                .with_eventual_durability(true),
        );
        let e = entry();
        for s in 0..threads {
            store.append(1 + s * 1_000_000, &e).expect("warm");
        }
        store.flush().expect("warm flush");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(
            usize::try_from(threads).expect("thread count fits usize"),
        ));
        let t = Instant::now();
        let handles: Vec<_> = (0..threads)
            .map(|s| {
                let st = std::sync::Arc::clone(&store);
                let b = std::sync::Arc::clone(&barrier);
                let e = e.clone();
                std::thread::spawn(move || {
                    b.wait();
                    for r in 0..rounds {
                        st.append(10 + r + s * 1_000_000, &e).expect("append");
                        st.flush().expect("persist");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join");
        }
        #[allow(clippy::cast_precision_loss)]
        let per = t.elapsed().as_secs_f64() / rounds as f64;
        per
    })
}

/// **Probe 4 — does the shared-`Database` win survive concurrency?**
///
/// Prints the sequential/concurrent pair per shard count and asserts
/// nothing about the winner; the recorded numbers are the deliverable.
/// Probe 1 says shared is cheaper when one thread drives it. If shared
/// is *dearer* under concurrent writers, then W5's layout
/// recommendation and the measured `composition_record` binder are
/// consistent, and the cost that decides the architecture is journal
/// contention rather than fsync count.
///
/// Asserts only that this host still has a real device barrier, so a
/// green run on tmpfs cannot be mistaken for a result.
#[test]
#[ignore = "perf probe: concurrent journal contention vs fsync amortisation. Prints the pair; asserts no bound. Run by hand on a host with a real device barrier; never in a CI lane (GitHub runners measured 0.088 and 0.133 ms, below the floor)."]
fn measure_shared_database_amortisation_under_concurrent_writers() {
    let durable = durable_append_secs(8, 3);
    assert!(
        durable > MEASURABLE_FSYNC_SECS,
        "one durable append measured {:.3} ms — below the {:.3} ms floor, so this host has no \
         real device barrier and the two layouts cannot be told apart",
        durable * 1e3,
        MEASURABLE_FSYNC_SECS * 1e3,
    );

    println!("one durable append = {:.3} ms", durable * 1e3);
    for n in [1u64, 2, 4, 8] {
        let seq_a = per_shard_round_secs(n, 30, 3);
        let seq_b = shared_db_round_secs(n, 30, 3);
        let con_a = concurrent_per_shard_secs(n, 30, 3);
        let con_b = concurrent_shared_db_secs(n, 30, 3);
        println!(
            "N={n}: seq A/B {:.2}x (A {:.2} ms, B {:.2} ms) | con A/B {:.2}x (A {:.2} ms, B {:.2} ms)",
            seq_a / seq_b,
            seq_a * 1e3,
            seq_b * 1e3,
            con_a / con_b,
            con_a * 1e3,
            con_b * 1e3,
        );
    }
}
