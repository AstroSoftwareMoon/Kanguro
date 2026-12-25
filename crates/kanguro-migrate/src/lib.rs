//! `kanguro switch`: move a server from Docker to Kanguro and back.
//!
//! Rules that every function here respects:
//! * Docker's data is only read. The only thing changed in Docker is the restart
//!   policy (saved first) and whether a container is running.
//! * A service never runs in both places. Before anything starts in Kanguro the
//!   original is stopped and will not start by itself again.
//! * Every step is written to a journal before it happens, so an interruption,
//!   even a power cut, is resolved on the next start.

pub mod copy;
pub mod docker;
pub mod plan;
pub mod switch;
pub mod wings;

pub use docker::Docker;
pub use plan::{Group, Item, Plan, examine};
pub use switch::{Journal, Options, Outcome, Ui, cleanup, cleanup_check, recover_at_boot, rollback, rollback_check, run};
