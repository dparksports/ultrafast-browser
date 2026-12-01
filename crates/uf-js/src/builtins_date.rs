//! `Date`: installed in a later step of this change (placeholder, so the crate compiles).

use crate::intrinsics::Intrinsics;

pub(crate) fn install(_intr: &mut Intrinsics) {}

/// The string a date shows where no script can run.
pub(crate) fn date_to_string(t: f64) -> String {
    crate::number::fmt_num(t)
}
