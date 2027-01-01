//! External KMS provider abstraction (ADR-028, I-K16).
//!
//! Callers never branch on provider type. Every provider handles
//! wrap, unwrap, rotate, and health checks identically.

use std::fmt::Debug;

/// Opaque provider-specific key version.
pub type KmsEpochId = String;

/// KMS health status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KmsHealth {
    /// Provider is fully operational.
    Healthy,
    /// Provider is operational but degraded (e.g., high latency).
    Degraded(String),
    /// Provider cannot service requests.
    Unavailable(String),
}

/// Provider abstraction for tenant key management (I-K16).
///
/// Callers never branch on provider type. Every provider handles
/// wrap, unwrap, rotate, and health checks identically.
pub trait TenantKmsProvider: Send + Sync + Debug {
    /// Wrap (encrypt) a DEK derivation parameter with AAD binding (I-K17).
    fn wrap(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, KmsError>;

    /// Unwrap (decrypt) a previously wrapped blob with AAD verification.
    fn unwrap(&self, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>, KmsError>;

    /// Rotate the tenant's key, returning the new epoch ID.
    fn rotate(&self) -> Result<KmsEpochId, KmsError>;

    /// Health check -- connectivity + basic operation test.
    fn health_check(&self) -> KmsHealth;

    /// Provider name for logging.
    fn name(&self) -> &'static str;
}

/// Errors from KMS provider operations.
#[derive(Debug, thiserror::Error)]
pub enum KmsError {
    /// Wrap or unwrap cryptographic operation failed.
    #[error("wrap/unwrap failed: {0}")]
    CryptoError(String),

    /// AAD provided at unwrap does not match the AAD used at wrap time.
    #[error("AAD mismatch")]
    AadMismatch,

    /// The KEK has been destroyed and cannot be used.
    #[error("KEK destroyed")]
    KekDestroyed,
}

// ---------------------------------------------------------------------------
// Circuit breaker (ADR-028)
// ---------------------------------------------------------------------------

/// Circuit breaker state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation — requests pass through.
    Closed,
    /// Too many failures — requests fail immediately.
    Open,
    /// Probe in progress — one request allowed to test recovery.
    HalfOpen,
}

/// Circuit breaker for a KMS provider.
///
/// Opens after `threshold` consecutive failures, probes every
/// `probe_interval` to detect recovery.
pub struct CircuitBreaker {
    state: CircuitState,
    consecutive_failures: u32,
    threshold: u32,
    probe_interval_secs: u64,
    last_failure_epoch_secs: u64,
}

impl CircuitBreaker {
    /// Create a new circuit breaker.
    #[must_use]
    pub fn new(threshold: u32, probe_interval_secs: u64) -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            threshold,
            probe_interval_secs,
            last_failure_epoch_secs: 0,
        }
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> CircuitState {
        self.state
    }

    /// Check whether a request should be allowed (`ADR-028`, `I-K16`).
    #[must_use]
    pub fn allow_request(&self, now_epoch_secs: u64) -> bool {
        let code = match self.state {
            CircuitState::Closed => kiseki_crypto::key_epoch_dedup_kernel::CIRCUIT_CLOSED,
            CircuitState::Open => kiseki_crypto::key_epoch_dedup_kernel::CIRCUIT_OPEN,
            CircuitState::HalfOpen => kiseki_crypto::key_epoch_dedup_kernel::CIRCUIT_HALF_OPEN,
        };
        kiseki_crypto::key_epoch_dedup_kernel::circuit_breaker_allows_request(
            code,
            now_epoch_secs,
            self.last_failure_epoch_secs,
            self.probe_interval_secs,
        )
    }

    /// Record a successful operation.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.state = CircuitState::Closed;
    }

    /// Record a failure.
    pub fn record_failure(&mut self, now_epoch_secs: u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_failure_epoch_secs = now_epoch_secs;
        if self.consecutive_failures >= self.threshold {
            self.state = CircuitState::Open;
        }
    }

    /// Transition to half-open (for probing).
    pub fn try_half_open(&mut self, now_epoch_secs: u64) {
        if self.state == CircuitState::Open
            && kiseki_crypto::key_epoch_dedup_kernel::circuit_breaker_allows_request(
                kiseki_crypto::key_epoch_dedup_kernel::CIRCUIT_OPEN,
                now_epoch_secs,
                self.last_failure_epoch_secs,
                self.probe_interval_secs,
            )
        {
            self.state = CircuitState::HalfOpen;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circuit_breaker_opens_after_threshold() {
        let mut cb = CircuitBreaker::new(5, 30);
        assert_eq!(cb.state(), CircuitState::Closed);

        // 4 failures — still closed.
        for t in 1..=4 {
            cb.record_failure(t);
            assert_eq!(cb.state(), CircuitState::Closed);
        }

        // 5th failure — opens.
        cb.record_failure(5);
        assert_eq!(cb.state(), CircuitState::Open);

        // Requests fail immediately.
        assert!(!cb.allow_request(5));

        // After probe interval (30s), a probe is allowed.
        assert!(cb.allow_request(36));

        // Transition to half-open.
        cb.try_half_open(36);
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Successful probe closes the circuit.
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.allow_request(36));
    }
}
