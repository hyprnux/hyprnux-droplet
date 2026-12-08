//! The signed catalogue of droplets: the pure verification library.
//!
//! A catalogue is one signed index that names every droplet and version
//! offered, with the digest of each version's manifest, the editions it is
//! published for and the list of withdrawals. This module only judges bytes
//! that its caller read: it reads no network, no store and no clock, and it
//! writes nothing.
//!
//! - [`index`]: the typed index and the manifest of a version, with every
//!   rule of their format;
//! - [`anchors`]: the trust anchors read from root-owned folders;
//! - [`verify`]: the detached signature of an index checked against the
//!   anchors, its freshness, and the closed vocabulary of states;
//! - [`select`]: which version of a droplet a machine takes.

pub mod anchors;
pub mod index;
pub mod select;
pub mod verify;
