mod client;
mod events;

pub use client::NiriClient;
pub use events::{run_event_loop, StateUpdate};
