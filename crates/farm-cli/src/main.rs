//! `farm`: the owner's CLI for the device farm.
//!
//! Overrides node schedules for a limited time (`farm node pause`,
//! `farm node open`) using the owner token. Agents never get this tool.

#[cfg_attr(
    test,
    expect(
        clippy::missing_const_for_fn,
        reason = "an empty main in the test harness; goes away with the first real code"
    )
)]
fn main() {}
