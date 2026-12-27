// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub use crate::config::default_config_path;
use crate::config::{load_config_file, save_config_file};

/// Application settings persisted alongside trusted skill directories.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    pub recovery_retention_days: u32,
    pub recovery_max_mb: u64,
    pub status_only_mode: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            recovery_retention_days: 7,
            recovery_max_mb: 500,
            status_only_mode: true,
        }
    }
}

/// Errors produced when loading or saving `AppSettings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    Io(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::Io(msg) => write!(f, "settings I/O error: {msg}"),
        }
    }
}

impl Error for SettingsError {}

struct SettingsState {
    config_path: PathBuf,
    settings: AppSettings,
}

/// Thread-safe persistent store for `AppSettings` sharing the JSON config file with `SkillsConfig`.
#[derive(Clone)]
pub struct SettingsStore {
    state: Arc<Mutex<SettingsState>>,
}

impl SettingsStore {
    /// Loads settings from the default configuration file path.
    pub fn load_default() -> Result<Self, SettingsError> {
        Self::load_from(default_config_path())
    }

    /// Loads settings from the given JSON configuration file path.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, SettingsError> {
        let config_path = path.as_ref().to_path_buf();
        let cfg = load_config_file(&config_path).map_err(SettingsError::Io)?;
        Ok(Self {
            state: Arc::new(Mutex::new(SettingsState {
                config_path,
                settings: cfg.settings,
            })),
        })
    }

    /// Returns the path of the backing JSON configuration file.
    pub fn config_path(&self) -> PathBuf {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.config_path.clone()
    }

    /// Returns a snapshot of the current settings.
    pub fn get(&self) -> AppSettings {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.settings.clone()
    }

    /// Replaces settings and saves them without clobbering `trusted_skill_dirs`.
    pub fn set(&self, settings: AppSettings) -> Result<(), SettingsError> {
        let (config_path, prev) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.settings.clone();
            state.settings = settings.clone();
            (state.config_path.clone(), prev)
        };

        if let Err(err) = persist_settings(&config_path, &settings) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.settings = prev;
            return Err(err);
        }
        Ok(())
    }

    /// Mutates settings in place and persists them to disk.
    pub fn update<F>(&self, f: F) -> Result<AppSettings, SettingsError>
    where
        F: FnOnce(&mut AppSettings),
    {
        let (config_path, next, prev) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.settings.clone();
            f(&mut state.settings);
            (state.config_path.clone(), state.settings.clone(), prev)
        };

        if let Err(err) = persist_settings(&config_path, &next) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.settings = prev;
            return Err(err);
        }
        Ok(next)
    }

    /// Persists the current settings without clobbering `trusted_skill_dirs`.
    pub fn save(&self) -> Result<(), SettingsError> {
        let (config_path, settings) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (state.config_path.clone(), state.settings.clone())
        };
        persist_settings(&config_path, &settings)
    }
}

fn persist_settings(config_path: &Path, settings: &AppSettings) -> Result<(), SettingsError> {
    let mut cfg = load_config_file(config_path).map_err(SettingsError::Io)?;
    cfg.settings = settings.clone();
    save_config_file(config_path, &cfg).map_err(SettingsError::Io)
}
