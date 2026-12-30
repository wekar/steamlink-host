//! Networking for steamlink-host.
//!
//! * [`remote`]: UDP 27036, discovery, PIN pairing and session start.
//! * [`stream`]: UDP 27031, the streaming session.

pub mod crypto;
pub mod discovery;
pub mod fec;
pub mod hid;
pub mod remote;
pub mod status;
pub mod store;
pub mod stream;
pub mod transport;
