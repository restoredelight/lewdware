//! Async sync primitives that no runtime provides on its own. Everything else comes from the
//! smol ecosystem (`async-channel`, `async-lock`, `async-broadcast`, `event-listener`).

pub mod watch;
