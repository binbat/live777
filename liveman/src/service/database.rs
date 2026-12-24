use anyhow::{Context, Result};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use std::{path::PathBuf, time::Duration};
use tracing::info;

use crate::migration::Migrator;
use sea_orm_migration::MigratorTrait;

use crate::config::Database as DatabaseConfig;

#[derive(Clone)]
pub struct DatabaseService {
    pub connection: DatabaseConnection,
}

impl DatabaseService {
    pub async fn new(config: &DatabaseConfig) -> Result<Self> {
        let connection_url = normalize_sqlite_url(&config.url)?;

        let mut opt = ConnectOptions::new(&connection_url);
        opt.max_connections(config.max_connections)
            .connect_timeout(Duration::from_secs(config.connect_timeout))
            .idle_timeout(Duration::from_secs(600))
            .max_lifetime(Duration::from_secs(3600))
            .sqlx_logging(true);

        info!("Connecting to database: {}", connection_url);
        let connection = Database::connect(opt).await?;

        // Run migrations to ensure tables exist
        Migrator::up(&connection, None).await?;

        info!("Database connection established and migrations completed");

        Ok(Self { connection })
    }

    pub fn get_connection(&self) -> &DatabaseConnection {
        &self.connection
    }
}

pub(crate) fn normalize_sqlite_url(database_url: &str) -> Result<String> {
    if !database_url.starts_with("sqlite:") {
        return Ok(database_url.to_string());
    }

    let url_body = database_url.trim_start_matches("sqlite:");
    if url_body.starts_with(":memory:") {
        return Ok(database_url.to_string());
    }

    let mut parts = url_body.splitn(2, '?');
    let path_section = parts.next().unwrap_or("");
    let query_section = parts.next();

    if path_section.is_empty() {
        return Ok(database_url.to_string());
    }

    let mut path_without_prefix = path_section.trim_start_matches("//");
    if path_without_prefix.is_empty() {
        return Ok(database_url.to_string());
    }
    if cfg!(windows) && is_slash_prefixed_windows_drive(path_without_prefix) {
        path_without_prefix = &path_without_prefix[1..];
    }

    let mut db_path = PathBuf::from(path_without_prefix);
    if !db_path.is_absolute() {
        db_path = std::env::current_dir()?.join(db_path);
    }

    if let Some(parent) = db_path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create database directory: {:?}", parent))?;
    }

    if !db_path.exists() {
        std::fs::File::create(&db_path)
            .with_context(|| format!("failed to create sqlite database file at {:?}", db_path))?;
    }

    let mut normalized_path = db_path.to_string_lossy().to_string();
    if cfg!(windows) {
        normalized_path = normalized_path.replace('\\', "/");
    }

    let normalized_url = format_sqlite_url(
        &normalized_path,
        db_path.is_absolute(),
        query_section,
        cfg!(windows),
    );

    Ok(normalized_url)
}

fn is_slash_prefixed_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

fn format_sqlite_url(
    raw_path: &str,
    is_absolute: bool,
    query_section: Option<&str>,
    is_windows: bool,
) -> String {
    let normalized_path = if is_windows {
        raw_path.replace('\\', "/")
    } else {
        raw_path.to_string()
    };
    let mut normalized_url = if is_absolute {
        format!("sqlite:///{normalized_path}")
    } else {
        format!("sqlite://{normalized_path}")
    };
    if let Some(query) = query_section {
        normalized_url.push('?');
        normalized_url.push_str(query);
    }
    normalized_url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_url_is_unchanged() {
        assert_eq!(
            normalize_sqlite_url("sqlite::memory:").unwrap(),
            "sqlite::memory:"
        );
    }

    #[test]
    fn normalized_tempdir_url_parses_with_url_crate() {
        let dir = tempfile::tempdir().unwrap();
        let raw = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("usage.db").display()
        );
        let normalized = normalize_sqlite_url(&raw).unwrap();
        url::Url::parse(&normalized).expect("normalized sqlite URL must parse");
    }

    #[test]
    fn windows_drive_path_formats_to_parseable_three_slash_url() {
        let raw_win_path = r"C:\Users\RUNNER~1\AppData\Local\Temp\.tmpZJMmEK\usage.db";
        let unnormalized = format!("sqlite://{raw_win_path}?mode=rwc");
        assert!(
            url::Url::parse(&unnormalized).is_err(),
            "unnormalized Windows sqlite URL should reproduce url 2.5.9 rejection"
        );
        let formatted = format_sqlite_url(raw_win_path, true, Some("mode=rwc"), true);
        assert_eq!(
            formatted,
            "sqlite:///C:/Users/RUNNER~1/AppData/Local/Temp/.tmpZJMmEK/usage.db?mode=rwc"
        );
        url::Url::parse(&formatted).expect("normalized Windows sqlite URL must parse");
    }
}
