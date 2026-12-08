pub mod catalog;
pub mod core;
pub mod engine;
pub mod error;
pub mod repo;
#[cfg(test)]
mod test_dirs;

pub use error::DropletError;
pub type Result<T> = std::result::Result<T, DropletError>;
