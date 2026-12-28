//! The runtime written in Coil (`compiler/src/prelude/rt.coil`), as the
//! backends take it: its compiled bodies, the layout of its state, and a
//! program's start as a body.

mod bodies;
pub mod layout;
mod start;

#[cfg(target_family = "wasm")]
pub use bodies::prepare_inside;
pub use bodies::{HOST_TRIPLE, Target, bodies, inside, start_reading, write_carried};
pub use start::{case_number, case_starts, may_cycle, named_labels, reached, start_body};
