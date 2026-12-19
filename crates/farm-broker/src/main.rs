//! Device farm broker.
//!
//! Accepts lease requests from agents, starts device jobs in Nomad from
//! predefined templates, tracks lease deadlines and node schedules, and serves
//! the same operations as MCP tools over HTTP.

#[cfg_attr(
    test,
    expect(
        clippy::missing_const_for_fn,
        reason = "an empty main in the test harness; goes away with the first real code"
    )
)]
fn main() {}
