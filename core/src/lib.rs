//! The durable log that the agent buffers in and the server writes ahead to. Verus proves the
//! code of this crate; `disk.rs` has what it assumes about the operating system.

// Most lines are proofs, and the other suggestions are harder to prove.
#![allow(
    clippy::assign_op_pattern,
    clippy::collapsible_if,
    clippy::len_zero,
    clippy::too_many_lines
)]

pub mod disk;
pub mod frame;
pub mod help;
pub mod journal;
pub mod lines;
pub mod private;
pub mod queue;
