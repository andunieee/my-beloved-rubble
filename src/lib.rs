//! Core library for My Beloved Rubble (`mbr`): content-addressed file
//! folders in the spirit of git-annex.
//!
//! A "rubble folder" is any directory that has been attached with
//! [`Repo::init`]. Regular files dropped into it are, on the next scan,
//! moved into a hidden `.mbr/blobs/` store addressed by their SHA-256 hash and
//! replaced by a relative symlink, so they keep opening normally:
//!
//! ```text
//! folder/
//!   .mbr/
//!     blobs/fa/2e/fa2e38…   actual content
//!     db/                   metadata: paths, blobs, remotes, settings
//!                           (an iroh-docs replica, see [`db`])
//!     rclone.conf           rclone configuration, written from the metadata
//!     local.json            this machine's master password and backup records
//!   fruits.png -> .mbr/blobs/fa/2e/fa2e38…
//! ```
//!
//! Blobs can be pushed to / fetched from rclone remotes, named on the
//! remote purely by hash (sharded `fa/2e/fa2e38…`, no metadata) and
//! encrypted with the master password ([`remotes`]). The
//! database itself is backed up separately, encrypted with a master
//! password ([`metadata`]); local per-machine state lives in [`state`].

pub mod backends;
pub mod db;
pub mod meta;
pub mod metadata;
pub mod peers;
pub mod rclone;
pub mod remotes;
pub mod repo;
pub mod shrink;
pub mod state;
pub mod thumbs;
pub mod util;

pub use repo::Repo;
