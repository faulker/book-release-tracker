//! Hot-reloadable dashboard/runtime settings shared between the web handlers
//! and the daemon scheduler. Bind address, ABS credentials, and enabling the
//! dashboard still need a process restart; everything here can change live.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;

/// Subset of config the running daemon can refresh without restarting.
#[derive(Debug, Clone)]
pub struct LiveSettings {
    pub interval: Duration,
    pub timezone: String,
    pub library_ids: Vec<String>,
    pub run_timeout: Option<Duration>,
    pub hardcover_language: Option<String>,
}

impl LiveSettings {
    pub fn from_config(config: &crate::config::Config) -> Self {
        let interval_days = config.check.interval_days.max(1);
        Self {
            interval: Duration::from_secs(interval_days * 86_400),
            timezone: config.dashboard.timezone.clone(),
            library_ids: config.audiobookshelf.library_ids.clone(),
            run_timeout: config.check.run_timeout(),
            hardcover_language: Some(config.hardcover.language.clone())
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty()),
        }
    }
}

/// Shared handle for live settings.
pub type LiveSettingsHandle = Arc<RwLock<LiveSettings>>;

/// Builds a new shared handle from config.
pub fn new_handle(config: &crate::config::Config) -> LiveSettingsHandle {
    Arc::new(RwLock::new(LiveSettings::from_config(config)))
}
