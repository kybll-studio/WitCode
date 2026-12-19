//! Native Rust storage foundation for WitCode v4.2.0 (paths, atomic files, SQLite migrations,
//! credential encryption and keyring-backed secure storage).
//!
//! All on-disk formats, migration ids/checksums, error codes and credential containers are kept
//! compatible with the upstream TypeScript implementation. No Node.js runtime is used.

pub mod atomic_file;
pub mod credentials;
pub mod error;
pub mod hex;
pub mod paths;
pub mod sqlite;
