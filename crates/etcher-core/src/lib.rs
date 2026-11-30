//! Core flashing logic for etcher-rs: image sources, decompression,
//! partition-table inspection, drive/image safety checks and the writer.

pub mod aligned;
pub mod constraints;
pub mod device;
pub mod error;
pub mod partitions;
pub mod source;
pub mod writer;

pub use error::{Error, Result};
