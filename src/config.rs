use std::path::{Path, PathBuf};

use serde::Serialize;

const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Serialize)]
pub struct Config {
    /// ITEM ID for 1Password aws legacy account
    pub op_legacy_item_id: Option<String>,
}

/// Create config dir if it doesn't exist.
/// Return config dir path.
pub fn create_config_dir() -> PathBuf {
    let home_dir = home::home_dir().unwrap();
    let config_dir = home_dir.join(".config");

    if !config_dir.exists() {
        fs_err::create_dir(&config_dir).unwrap();
    }

    let infratk_dir = config_dir.join("infratk");

    if !infratk_dir.exists() {
        fs_err::create_dir(&infratk_dir).unwrap();
    }

    infratk_dir
}

pub fn config_file(config_dir: &Path) -> PathBuf {
    config_dir.join(CONFIG_FILE)
}
