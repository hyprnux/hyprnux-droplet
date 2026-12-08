//! The signed catalogue of droplets: the verification library, and the
//! engine side of the publication tool.
//!
//! A catalogue is one signed index that names every droplet and version
//! offered, with the digest of each version's manifest, the editions it is
//! published for and the list of withdrawals. The verification modules only
//! judge bytes that their caller read: they read no network, no store and no
//! clock, and they write nothing. The publication modules read the folders
//! of the publisher and write one new publication; they never sign, never
//! ask, never start a process but `gpgv` (to check), never touch the
//! network and need no root.
//!
//! - [`index`]: the typed index and the manifest of a version, with every
//!   rule of their format;
//! - [`anchors`]: the trust anchors read from root-owned folders;
//! - [`verify`]: the detached signature of an index checked against the
//!   anchors, its freshness, and the closed vocabulary of states;
//! - [`select`]: which version of a droplet a machine takes;
//! - [`layout`]: where the files of a publication live;
//! - [`build`]: the unsigned index and the objects of a new publication;
//! - [`check`]: a publication folder checked the way a machine will.

pub mod anchors;
pub mod build;
pub mod check;
pub mod index;
pub mod layout;
pub mod select;
pub mod verify;
