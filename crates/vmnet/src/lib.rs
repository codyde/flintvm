// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! Guest networking backend: `SocketVmnetBackend` talks to the socket_vmnet daemon
//! (no sudo; the daemon holds the privileged vmnet interface).

mod socket_vmnet;
pub use socket_vmnet::{SocketVmnetBackend, generate_mac, mac_for_clone};
