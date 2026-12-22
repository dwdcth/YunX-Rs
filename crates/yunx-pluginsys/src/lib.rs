pub mod dom;
pub mod fetch;
pub mod manager;

pub use fetch::FetchResult;
pub use manager::{Link, Manager, PLUGIN_DIR_NAME, ParseResult, Plugin, glob_match};
