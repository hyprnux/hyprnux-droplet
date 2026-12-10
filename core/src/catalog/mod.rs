//! The signed catalogue of droplets: the verification library, the store
//! that keeps the admitted copy, and the engine side of the publication
//! tool.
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
//! The store modules are the root side of the machine: [`admit`] reads what
//! an unprivileged fetch left behind and, after checking every byte again,
//! gives it to [`store`]; [`reader`] is what every command that reads the
//! catalogue does with the store. Nothing there reads the network.
//!
//! - [`index`]: the typed index and the manifest of a version, with every
//!   rule of their format;
//! - [`anchors`]: the trust anchors read from root-owned folders;
//! - [`verify`]: the detached signature of an index checked against the
//!   anchors, its freshness, and the closed vocabulary of states;
//! - [`select`]: which version of a droplet a machine takes;
//! - [`layout`]: where the files of a publication live;
//! - [`build`]: the unsigned index and the objects of a new publication;
//! - [`check`]: a publication folder checked the way a machine will;
//! - [`store`]: the admitted copy, written by a dedicated writer and
//!   published by one rename;
//! - [`admit`]: the admission of a fetch into the store;
//! - [`reader`]: the store read and verified again, with the withdrawals it
//!   keeps;
//! - [`load`]: what a read of the store gives the engine, droplet by droplet:
//!   the candidates read from the store by their digests, and what else the
//!   catalogue says (withdrawals, repair-only droplets, why a version was
//!   passed over);
//! - [`merge`]: which copy wins when the package and the catalogue both have
//!   a droplet;
//! - [`overlay`]: the read, the load and the merge as one call, for every
//!   command and the window, with the store, the anchors and the clock of the
//!   system.
//!
//! The fetch side is what runs before admission, without any privilege:
//!
//! - [`config`]: `catalog.toml`, the source, the switch of the automatic
//!   search and the choices of the administrator;
//! - [`curl`]: the one place that starts the transfer program, with a fixed
//!   argument list and a bounded read;
//! - [`fetch`]: the unprivileged pass that leaves the folder `admit` reads.
//!
//! The two passes are units of the machine, and the one place that starts
//! them on request is [`units`]: it runs the fetch, then the admission, and
//! reads the status the admission wrote.

pub mod admit;
pub mod anchors;
pub mod build;
pub mod check;
pub mod config;
pub mod curl;
pub mod fetch;
pub mod index;
pub mod layout;
pub mod load;
pub mod merge;
pub mod overlay;
pub mod reader;
pub mod select;
pub mod store;
pub mod units;
pub mod verify;
