//! Doors that are open to anybody have places: so many for an address, and so many for a
//! tenant (ADR-059 D4). Whoever finds none waits a moment, and is then sent away.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many of one address are looked at together. Many jobs of a tenant may start at once
/// behind one address: the others wait.
pub(crate) const OF_AN_ADDRESS: usize = 64;
/// How many of one tenant are.
#[cfg(any(feature = "native", feature = "s3"))]
pub(crate) const OF_A_TENANT: usize = 256;
const PLACE_WAIT: Duration = Duration::from_secs(5);

/// How many addresses or tenants without a request may be remembered.
const MAX_IDLE: usize = 1024;

/// Where a connection is from. The TLS listener puts it in every request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Source(IpAddr);

impl Source {
    pub(crate) fn of(address: IpAddr) -> Self {
        Self(match address.to_canonical() {
            // Whoever has one address of such a network has them all.
            IpAddr::V6(v6) => {
                let network = u128::from(v6) & (u128::MAX << 64);
                Ipv6Addr::from(network).into()
            }
            v4 @ IpAddr::V4(_) => v4,
        })
    }
}

/// Places for requests, so many for each `K`.
pub(crate) struct Places<K> {
    each: usize,
    of: Mutex<HashMap<K, Arc<Semaphore>>>,
}

impl<K: Eq + Hash> Places<K> {
    pub(crate) fn new(each: usize) -> Self {
        let of = Mutex::default();
        Self { each, of }
    }

    /// A place of `whose`, for as long as the answer is kept; `None` if none becomes free.
    pub(crate) async fn take(&self, whose: K) -> Option<OwnedSemaphorePermit> {
        let place = self.wait(whose);
        tokio::time::timeout(PLACE_WAIT, place).await.ok()?
    }

    /// The same, however long it takes.
    pub(crate) async fn wait(&self, whose: K) -> Option<OwnedSemaphorePermit> {
        self.of(whose).acquire_owned().await.ok()
    }

    /// The same, if one is free now.
    #[cfg(feature = "nfs")]
    pub(crate) fn take_now(&self, whose: K) -> Option<OwnedSemaphorePermit> {
        self.of(whose).try_acquire_owned().ok()
    }

    fn of(&self, whose: K) -> Arc<Semaphore> {
        let mut of = self.of.lock().unwrap_or_else(PoisonError::into_inner);
        if of.len() >= MAX_IDLE {
            // A place that is taken or waited for holds on to them.
            of.retain(|_, places| Arc::strong_count(places) > 1);
        }
        let places = of.entry(whose);
        Arc::clone(places.or_insert_with(|| Arc::new(Semaphore::new(self.each))))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn places_that_nobody_holds_are_forgotten() {
        let places = Places::new(1);
        let held = places.take(0).await.unwrap();
        for n in 1..5000 {
            assert!(places.take(n).await.is_some());
            assert!(places.of.lock().unwrap().len() <= MAX_IDLE);
        }
        let kept = Arc::clone(&places.of.lock().unwrap()[&0]);
        assert_eq!(kept.available_permits(), 0);
        drop(held);
    }

    #[test]
    fn a_network_is_one_address() {
        let of = |text: &str| Source::of(text.parse().unwrap());
        assert_eq!(of("2001:db8::1"), of("2001:db8::ffff:0:1"));
        assert_ne!(of("2001:db8::1"), of("2001:db8:0:1::1"));
        assert_ne!(of("10.0.0.1"), of("10.0.0.2"));
        assert_eq!(of("::ffff:10.0.0.1"), of("10.0.0.1"));
        assert_ne!(of("::ffff:10.0.0.1"), of("::ffff:10.0.0.2"));
    }
}
