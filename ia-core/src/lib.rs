pub mod account;
pub mod ai;
pub mod auth;
pub mod client;
pub mod collection;
pub mod concurrency;
pub mod config;
pub mod disk_pool;
pub mod download;
pub mod error;
pub mod files;
pub mod format;
pub mod fs_util;
pub mod identifier;
pub mod joblog;
pub mod metadata;
pub mod rate_limit;
pub mod retry;
pub mod scandata;
pub mod search;
pub mod speedtest;
pub mod spreadsheet;
pub(crate) mod stall;
pub mod tasks;
pub mod types;
pub mod update;
pub mod upload;
pub mod user_agent;
pub mod verify;

pub use client::IaClient;
pub use concurrency::AdaptiveLimiter;
pub use config::IaConfig;
pub use error::{write_json_error, IaError, JsonError, JsonErrorBody, Result};
pub use retry::RetryStats;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
