//! Kerberos, as far as a server needs it (ADR-059 D3): to take a ticket that was made with a
//! key that is here, and to sign and seal with whoever showed it.
//!
//! It asks nobody: no KDC, no file of the machine and no clock but the one it is given. Whose
//! keys these are, and whether what they vouch for still counts, is not decided here.

mod context;
mod der;
mod etype;
mod keytab;
#[cfg(any(test, feature = "test-tickets"))]
pub mod testing;
mod ticket;

pub use context::{Context, SealFailed};
pub use etype::{Etype, Key};
pub use keytab::{Keytab, LeftOut, NoKeytab};
pub use ticket::{accept, Accepted, NoContext, Principal, ServiceKey, CLOCKS, LIFE};
