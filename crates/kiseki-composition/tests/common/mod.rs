//! Shared by the integration tests.
#![allow(dead_code, unreachable_pub, clippy::unwrap_used)]

use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_composition::naming::{NameKey, NameKeySource, NameToken, SealedAttribute, SealedName};
use kiseki_composition::sealing::DeltaCodecError;

pub mod name_key;
