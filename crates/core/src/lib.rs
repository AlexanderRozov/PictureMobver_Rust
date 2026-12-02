//! Domain models and stable contracts for PictureMobver.
//!
//! This crate deliberately has no dependency on a GUI toolkit, an HTTP client,
//! SQLite, or a platform API. The other crates implement these contracts.

pub mod buffer;
pub mod duplicates;
pub mod gallery;
pub mod models;
pub mod retouch;
pub mod sort;

pub use buffer::ImagePageBuffer;
pub use models::*;
pub use sort::FileSortService;
