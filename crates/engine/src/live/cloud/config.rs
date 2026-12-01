//! The person's saved cloud voice settings. Saving them grants nothing and
//! opens nothing: every session still needs its own disclosure and gesture.

use serde::{Deserialize, Serialize};

use super::{CloudVoiceSettings, CloudVoiceSettingsError};
use crate::{Engine, database};

/// Cloud voice is off until the person turns it on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudVoiceConfig {
    pub enabled: bool,
    pub settings: Option<CloudVoiceSettings>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudVoiceConfigError {
    Settings(CloudVoiceSettingsError),
    /// Turned on without any server settings.
    Missing,
    Storage,
}

impl CloudVoiceConfigError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Settings(error) => error.message(),
            Self::Missing => "Enter the server settings before turning cloud voice on.",
            Self::Storage => "Cloud voice settings could not be read or saved.",
        }
    }
}

impl Engine {
    pub fn cloud_voice_config(&self) -> Result<CloudVoiceConfig, CloudVoiceConfigError> {
        let storage = |_| CloudVoiceConfigError::Storage;
        let saved = database(&self.database)
            .map_err(storage)?
            .cloud_voice_settings()
            .map_err(storage)?;
        saved.map_or_else(
            || Ok(CloudVoiceConfig::default()),
            |saved| serde_json::from_str(&saved).map_err(|_| CloudVoiceConfigError::Storage),
        )
    }

    /// Save settings the engine would propose a session from, on or off. An
    /// empty, switched-off configuration forgets them.
    pub fn save_cloud_voice_config(
        &self,
        config: &CloudVoiceConfig,
    ) -> Result<(), CloudVoiceConfigError> {
        let saved = match &config.settings {
            Some(settings) => {
                self.propose_cloud_voice(settings.clone())
                    .map_err(CloudVoiceConfigError::Settings)?;
                Some(serde_json::to_string(config).map_err(|_| CloudVoiceConfigError::Storage)?)
            }
            None if config.enabled => return Err(CloudVoiceConfigError::Missing),
            None => None,
        };
        let storage = |_| CloudVoiceConfigError::Storage;
        database(&self.database)
            .map_err(storage)?
            .save_cloud_voice_settings(saved.as_deref())
            .map_err(storage)
    }
}
