//! Filters on `$expiresAt`, which every entity has and nothing else does.

use std::ops::Bound;

use golemdb_api::{Bounds, CellName, CellNameRef, EqValue, Filter, marker};

use crate::config::EXPIRES_AT;

/// An empty projection: a query returns keys only.
pub const NO_CELLS: [&str; 0] = [];

pub fn name(name: &str) -> CellName {
    CellNameRef::raw(name.as_bytes()).into()
}

pub fn expires_at(block: u64) -> Filter {
    Filter::Eq {
        field: name(EXPIRES_AT),
        value: EqValue::of(marker::U64, block),
    }
}

pub fn expires_between(lower: Bound<u64>, upper: Bound<u64>) -> Filter {
    Filter::Range {
        field: name(EXPIRES_AT),
        bounds: Bounds::new(marker::U64, lower, upper),
    }
}

/// Every entity.
pub fn entities() -> Filter {
    Filter::Exists {
        field: name(EXPIRES_AT),
        ty: None,
    }
}
