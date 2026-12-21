//! The deployment profile (owner decision, 2026-12-19): `KISEKI_PROFILE`
//! is `production`, `test` or `dev`. Unset means production, so a
//! forgotten setting fails safe. Rules that production enforces and dev
//! or test only warn about read it here (D26c-i, D26a-iv).

/// Where a kiseki process runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// The default: every safety rule refuses rather than warns.
    Production,
    /// CI and test harnesses.
    Test,
    /// A developer's machine.
    Dev,
}

impl Profile {
    /// The environment variable that names the profile.
    pub const ENV: &'static str = "KISEKI_PROFILE";

    /// Parse a `KISEKI_PROFILE` value. `None` or blank is production; any
    /// value other than `production`, `test` or `dev` is an error, so a
    /// typo cannot select a weaker profile.
    ///
    /// # Errors
    /// An unknown value.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim) {
            None | Some("" | "production") => Ok(Self::Production),
            Some("test") => Ok(Self::Test),
            Some("dev") => Ok(Self::Dev),
            Some(other) => Err(format!(
                "{}=`{other}` is not one of production, test, dev",
                Self::ENV
            )),
        }
    }

    /// The profile from the environment.
    ///
    /// # Errors
    /// As [`Self::parse`].
    pub fn from_env() -> Result<Self, String> {
        Self::parse(std::env::var(Self::ENV).ok().as_deref())
    }

    /// Whether this is the production profile.
    #[must_use]
    pub fn is_production(self) -> bool {
        self == Self::Production
    }

    /// The profile's name, as `KISEKI_PROFILE` spells it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Test => "test",
            Self::Dev => "dev",
        }
    }
}

/// D26c: whether a process may run when core dumps could not be disabled.
/// Production refuses, since `I-O3` puts the gateway in a tenant's trust
/// domain only with its keys excluded from dumps; test and dev warn.
///
/// # Errors
/// Production with core dumps still enabled.
pub fn core_dump_verdict(profile: Profile, disabled: Result<(), String>) -> Result<(), String> {
    match disabled {
        Ok(()) => Ok(()),
        Err(e) if !profile.is_production() => {
            tracing::warn!(error = %e, "could not disable core dumps (I-O3, D26c)");
            Ok(())
        }
        Err(e) => Err(format!(
            "core dumps could not be disabled ({e}); under the production profile a node \
             holding tenant keys must exclude them from dumps (I-O3, D26c)"
        )),
    }
}

/// D26c-i: whether a process may run when key memory could not be locked
/// (`mlocked` false). Production refuses; test and dev run (the caller
/// warns).
///
/// # Errors
/// Production with key memory that could not be locked.
pub fn key_memory_lock_verdict(profile: Profile, mlocked: bool) -> Result<(), String> {
    if mlocked || !profile.is_production() {
        return Ok(());
    }
    Err(
        "key material cannot be locked in memory (mlock failed): refusing to start \
         under the production profile. Raise RLIMIT_MEMLOCK or grant CAP_IPC_LOCK, \
         or set KISEKI_PROFILE=dev|test (D26c-i)"
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_is_production_and_typos_refuse() {
        assert_eq!(Profile::parse(None).unwrap(), Profile::Production);
        assert_eq!(Profile::parse(Some(" ")).unwrap(), Profile::Production);
        assert_eq!(
            Profile::parse(Some("production")).unwrap(),
            Profile::Production
        );
        assert_eq!(Profile::parse(Some("test")).unwrap(), Profile::Test);
        assert_eq!(Profile::parse(Some("dev")).unwrap(), Profile::Dev);
        for bad in ["prod", "Production", "development", "staging"] {
            assert!(Profile::parse(Some(bad)).is_err(), "{bad}");
        }
    }

    /// D26c-i: production stops without locked key memory; dev and test run.
    #[test]
    fn only_production_refuses_enabled_core_dumps() {
        let failed = || Err("EPERM".to_owned());
        assert!(core_dump_verdict(Profile::Production, failed()).is_err());
        assert!(core_dump_verdict(Profile::Production, Ok(())).is_ok());
        assert!(core_dump_verdict(Profile::Test, failed()).is_ok());
        assert!(core_dump_verdict(Profile::Dev, failed()).is_ok());
    }

    #[test]
    fn only_production_refuses_unlocked_key_memory() {
        assert!(key_memory_lock_verdict(Profile::Production, false).is_err());
        assert!(key_memory_lock_verdict(Profile::Production, true).is_ok());
        assert!(key_memory_lock_verdict(Profile::Test, false).is_ok());
        assert!(key_memory_lock_verdict(Profile::Dev, false).is_ok());
    }
}
