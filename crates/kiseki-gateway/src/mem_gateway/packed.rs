//! Pieces of a tenant that has its data compressed (I-K14, ADR-044 "Compressed chunks").

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use kiseki_common::ids::{ChunkRef, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::tenancy::DedupPolicy;
use kiseki_crypto::compress::{pack, unpack};
use kiseki_crypto::error::CryptoError;
use kiseki_crypto::object_key::packed_len;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

use super::{InMemoryGateway, MAX_PLAINTEXT_PER_CHUNK};
use crate::error::GatewayError;
use crate::places::Places;

/// More than this takes a thread of its own: it would hold up what else runs on this one.
const ON_THIS_THREAD: usize = 64 * 1024;

/// Longer than this nobody waits for a turn: the client is told to ask again.
const TURN_WAIT: Duration = Duration::from_secs(30);

/// How many of those run at once: each takes a core, and up to three times the room of a piece.
static AT_ONCE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(at_once())));
/// And of one tenant: half of them, so that the others get their turn.
static OF_A_TENANT: LazyLock<Places<OrgId>> = LazyLock::new(|| Places::new(share()));

fn share() -> usize {
    at_once().div_ceil(2)
}

/// A turn of `tenant`, as long as it is kept.
async fn turn_of(
    tenant: OrgId,
    within: Duration,
) -> Result<[OwnedSemaphorePermit; 2], GatewayError> {
    let both = async {
        let own = OF_A_TENANT.wait(tenant).await?;
        let common = Arc::clone(&AT_ONCE).acquire_owned().await.ok()?;
        Some([own, common])
    };
    let turn = tokio::time::timeout(within, both).await.ok().flatten();
    turn.ok_or_else(|| {
        GatewayError::ServiceUnavailable(
            "too much of this tenant's data is being compressed or unpacked; try again".into(),
        )
    })
}

/// Half of the cores.
fn at_once() -> usize {
    let cores = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
    (cores / 2).clamp(2, 16)
}

fn fault(e: &CryptoError) -> GatewayError {
    GatewayError::Upstream(e.to_string())
}

/// `what` of `bytes`, which may take long if they are many.
async fn aside<T: Send + 'static>(
    tenant: OrgId,
    bytes: &[u8],
    is_long: bool,
    what: impl FnOnce(&[u8]) -> Result<T, CryptoError> + Send + 'static,
) -> Result<T, GatewayError> {
    let done = if is_long {
        let turn = turn_of(tenant, TURN_WAIT).await?;
        let own = Zeroizing::new(bytes.to_vec());
        // The turn is over when the work is, also if nobody waits for it any more.
        let done = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            what(&own)
        });
        done.await
            .map_err(|e| GatewayError::Upstream(e.to_string()))?
    } else {
        what(bytes)
    };
    done.map_err(|e| fault(&e))
}

/// What is stored in the place of `piece`, if it is compressed. A part of an upload that is
/// longer than a piece of an object ever is stays as it is: whoever reads one byte of it would
/// unpack it all (ADR-044 C1).
pub(super) async fn packed(
    tenant: OrgId,
    piece: &[u8],
) -> Result<Option<Zeroizing<Vec<u8>>>, GatewayError> {
    if piece.len() > MAX_PLAINTEXT_PER_CHUNK {
        return Ok(None);
    }
    aside(tenant, piece, piece.len() > ON_THIS_THREAD, pack).await
}

/// The piece of `len` bytes that `chunk` refers to, of what was stored for it. The reference
/// says whether it is compressed; the caller has opened its secret, so that is sure.
pub(super) async fn piece_of(
    tenant: OrgId,
    chunk: &ChunkRef,
    stored: Vec<u8>,
    len: usize,
) -> Result<Vec<u8>, GatewayError> {
    if packed_len(&chunk.wrapped_secret).is_none() {
        return Ok(stored);
    }
    if len > MAX_PLAINTEXT_PER_CHUNK {
        return Err(GatewayError::Upstream(format!(
            "a compressed chunk of {len} bytes: none is made that long"
        )));
    }
    let stored = Zeroizing::new(stored);
    aside(tenant, &stored, len > ON_THIS_THREAD, move |s| {
        unpack(s, len)
    })
    .await
}

impl InMemoryGateway {
    /// Whether what `tenant` writes in `namespace` now is to be compressed.
    pub(super) async fn compresses(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        if self.dedup_policy != DedupPolicy::TenantIsolated {
            return false;
        }
        let control = self
            .control_read
            .read()
            .lock_or_die("mem_gateway.control_read")
            .clone();
        match control {
            Some(control) => control.compresses(namespace, tenant).await,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use kiseki_common::ids::ChunkId;

    use super::*;

    const A: OrgId = OrgId(uuid::Uuid::from_u128(1));
    const B: OrgId = OrgId(uuid::Uuid::from_u128(2));

    /// ADR-044 C1: the longest piece is compressed, and one byte more is not.
    #[tokio::test]
    async fn a_part_longer_than_a_piece_is_left_as_it_is() {
        let part = vec![0; MAX_PLAINTEXT_PER_CHUNK + 1];
        assert!(packed(A, &part).await.unwrap().is_none());
        assert!(packed(A, &part[1..]).await.unwrap().is_some());
    }

    /// ADR-044 C5: nobody unpacks more than a piece, whatever the row says.
    #[tokio::test]
    async fn a_row_that_says_more_than_a_piece_is_refused() {
        let zeros = vec![0; MAX_PLAINTEXT_PER_CHUNK + 1];
        let stored = pack(&zeros).unwrap().unwrap().to_vec();
        let secret = vec![0; kiseki_crypto::object_key::WRAPPED_SECRET_LEN + 4];
        let named = ChunkRef::new(ChunkId([1; 32]), secret);
        let refused = piece_of(A, &named, stored, zeros.len()).await.unwrap_err();
        assert!(refused.to_string().contains("that long"), "{refused}");
    }

    /// Counts how many run now, and how many at most did.
    #[derive(Default)]
    struct Runs {
        now: AtomicUsize,
        most: AtomicUsize,
    }

    impl Runs {
        fn one(&self, takes: Duration) {
            let now = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            std::thread::sleep(takes);
            self.now.fetch_sub(1, SeqCst);
        }
    }

    async fn run(runs: &Arc<Runs>, tenant: OrgId, takes: Duration) -> Result<(), GatewayError> {
        let runs = Arc::clone(runs);
        let what = move |_: &[u8]| {
            runs.one(takes);
            Ok(())
        };
        aside(tenant, b"x", true, what).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_so_many_run_at_once() {
        let runs = Arc::new(Runs::default());
        let of = |n: usize| OrgId(uuid::Uuid::from_u128(n as u128 % 4));
        let all = (0..8 * at_once()).map(|n| run(&runs, of(n), Duration::from_millis(5)));
        let all = futures::future::join_all(all).await;
        assert!(all.into_iter().all(|done| done.is_ok()));
        let most = runs.most.load(SeqCst);
        assert!((1..=at_once()).contains(&most), "{most}");
    }

    /// One tenant's turns are half of all, whatever it asks for, and the others need not wait
    /// until it is through.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tenant_leaves_turns_to_the_others() {
        let runs = Arc::new(Runs::default());
        let many = (0..20 * at_once()).map(|_| {
            let runs = Arc::clone(&runs);
            tokio::spawn(async move { run(&runs, A, Duration::from_millis(100)).await })
        });
        let many: Vec<_> = many.collect();
        while runs.now.load(SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let other = Arc::new(Runs::default());
        run(&other, B, Duration::ZERO).await.unwrap();
        assert!(many.iter().any(|m| !m.is_finished()), "it did not wait");
        for one in many {
            one.await.unwrap().unwrap();
        }
        let most = runs.most.load(SeqCst);
        assert!((1..=share()).contains(&most), "{most}");
    }

    /// The work of a client that hung up goes on, and so its turn does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_lasts_as_long_as_the_work() {
        let runs = Arc::new(Runs::default());
        for _ in 0..4 * at_once() {
            let one = run(&runs, A, Duration::from_millis(300));
            // Long enough to begin if there is a turn.
            let _ = tokio::time::timeout(Duration::from_millis(5), one).await;
        }
        let most = runs.most.load(SeqCst);
        assert!((1..=share()).contains(&most), "{most}");
    }

    /// Whoever gets no turn is told to come back.
    #[tokio::test]
    async fn nobody_waits_for_ever() {
        let mut held = Vec::new();
        for _ in 0..share() {
            held.push(turn_of(A, Duration::from_secs(1)).await.unwrap());
        }
        let none = turn_of(A, Duration::from_millis(20));
        let none = tokio::time::timeout(Duration::from_secs(5), none).await;
        let none = none.expect("it waits on").unwrap_err();
        assert!(
            matches!(none, GatewayError::ServiceUnavailable(_)),
            "{none}"
        );
        held.pop();
        let _turn = turn_of(A, Duration::from_secs(1)).await.unwrap();
    }
}
