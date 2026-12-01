//! The person's saved cloud voice settings. Only what they typed or chose
//! about the server is kept; the key, audio, replies and receipts are never
//! written here.

use agent_core::inference::Result;
use rusqlite::{OptionalExtension, params};

use crate::{SqliteStore, sql_error};

impl SqliteStore {
    /// The saved settings as the engine wrote them, if any.
    pub fn cloud_voice_settings(&self) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT settings FROM cloud_voice_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error)
    }

    /// Replace the saved settings, which must be JSON, or forget them.
    pub fn save_cloud_voice_settings(&mut self, settings: Option<&str>) -> Result<()> {
        match settings {
            Some(settings) => self.connection.execute(
                "INSERT INTO cloud_voice_settings (id, settings) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET settings = excluded.settings",
                params![settings],
            ),
            None => self
                .connection
                .execute("DELETE FROM cloud_voice_settings", []),
        }
        .map_err(sql_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cloud_voice_settings_start_empty_persist_and_can_be_forgotten() {
        let dir = directory("cloud-voice-settings");
        let path = dir.join("chat.sqlite3");
        let mut db = SqliteStore::open_test_fixture(&path).unwrap();
        assert_eq!(db.cloud_voice_settings().unwrap(), None);
        db.save_cloud_voice_settings(Some(r#"{"enabled":false}"#))
            .unwrap();
        db.save_cloud_voice_settings(Some(r#"{"enabled":true}"#))
            .unwrap();
        assert!(db.save_cloud_voice_settings(Some("not json")).is_err());
        drop(db);
        let mut db = SqliteStore::open_test_fixture(&path).unwrap();
        assert_eq!(
            db.cloud_voice_settings().unwrap().as_deref(),
            Some(r#"{"enabled":true}"#)
        );
        db.save_cloud_voice_settings(None).unwrap();
        assert_eq!(db.cloud_voice_settings().unwrap(), None);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn schema_twenty_upgrades_with_no_cloud_voice_settings() {
        let dir = directory("cloud-voice-upgrade");
        let path = dir.join("chat.sqlite3");
        let conversation = {
            let mut db = SqliteStore::open_test_fixture(&path).unwrap();
            let conversation = agent_core::chat::ChatStore::create(&mut db).unwrap().id;
            db.connection
                .execute_batch("DROP TABLE cloud_voice_settings; PRAGMA user_version = 20;")
                .unwrap();
            conversation
        };
        let db = SqliteStore::open_test_fixture(&path).unwrap();
        assert_eq!(db.cloud_voice_settings().unwrap(), None);
        assert_eq!(
            agent_core::chat::ChatStore::get(&db, conversation)
                .unwrap()
                .id,
            conversation
        );
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
