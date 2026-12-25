use anyhow::{Context, Result};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
    TransactionTrait,
};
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
        ensure_database_backend_enabled(&config.url)?;
        let connection_url = normalize_sqlite_url(&config.url)?;

        let mut opt = ConnectOptions::new(&connection_url);
        opt.max_connections(config.max_connections)
            .connect_timeout(Duration::from_secs(config.connect_timeout))
            .idle_timeout(Duration::from_secs(600))
            .max_lifetime(Duration::from_secs(3600))
            .sqlx_logging(true);

        let redacted_url = redact_database_url(&connection_url);
        info!("Connecting to database: {}", redacted_url);
        let connection = Database::connect(opt).await.map_err(|err| {
            let msg = scrub_database_error(&connection_url, &redacted_url, &err.to_string());
            anyhow::anyhow!("failed to connect to database {redacted_url}: {msg}")
        })?;

        // PostgreSQL DDL is not safe when multiple replicas run the same
        // migration concurrently. Serialize startup migrations inside a
        // transaction so the xact lock releases on commit or rollback.
        if connection.get_database_backend() == DbBackend::Postgres {
            let transaction = connection.begin().await?;
            transaction
                .execute(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT pg_advisory_xact_lock(7778890)".to_string(),
                ))
                .await?;
            Migrator::up(&transaction, None).await?;
            transaction.commit().await?;
        } else {
            Migrator::up(&connection, None).await?;
        }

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

fn ensure_database_backend_enabled(database_url: &str) -> Result<()> {
    let scheme = url::Url::parse(database_url)
        .ok()
        .map(|u| u.scheme().to_ascii_lowercase())
        .or_else(|| {
            let lower = database_url.trim().to_ascii_lowercase();
            if lower.starts_with("sqlite:") {
                Some("sqlite".to_string())
            } else if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
                Some("postgres".to_string())
            } else {
                None
            }
        });

    match scheme.as_deref() {
        Some("sqlite") => {
            #[cfg(not(feature = "sqlite"))]
            anyhow::bail!(
                "SQLite database URL configured, but liveman was built without the `sqlite` feature (rebuild with `--features sqlite`)"
            );
            #[cfg(feature = "sqlite")]
            Ok(())
        }
        Some("postgres" | "postgresql") => {
            #[cfg(not(feature = "postgres"))]
            anyhow::bail!(
                "PostgreSQL database URL configured, but liveman was built without the `postgres` feature (rebuild with `--features postgres`)"
            );
            #[cfg(feature = "postgres")]
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn redact_database_url(database_url: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(database_url) {
        let mut changed = false;
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("***"));
            changed = true;
        }
        let has_password_query = parsed
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("password"));
        if has_password_query {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| {
                    if k.eq_ignore_ascii_case("password") {
                        (k.into_owned(), "***".to_string())
                    } else {
                        (k.into_owned(), v.into_owned())
                    }
                })
                .collect();
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
            drop(qp);
            changed = true;
        }
        return if changed {
            parsed.to_string()
        } else {
            database_url.to_string()
        };
    }
    if database_url.contains('@') || database_url.to_ascii_lowercase().contains("password=") {
        return "<redacted database URL>".to_string();
    }
    database_url.to_string()
}

fn scrub_database_error(connection_url: &str, redacted_url: &str, raw_error: &str) -> String {
    let mut msg = raw_error.replace(connection_url, redacted_url);
    if let Ok(parsed) = url::Url::parse(connection_url) {
        if let Some(pw) = parsed.password().filter(|pw| !pw.is_empty()) {
            msg = msg.replace(pw, "***");
        }
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("password") && !v.is_empty() {
                msg = msg.replace(v.as_ref(), "***");
            }
        }
    }
    msg
}

#[cfg(feature = "postgres")]
#[doc(hidden)]
pub async fn create_test_postgres_database(admin_url: &str) -> Result<(String, String)> {
    let mut parsed = url::Url::parse(admin_url).context("invalid PostgreSQL admin URL")?;
    let db_name = format!("liveman_test_{}", uuid::Uuid::new_v4().simple());
    let admin = Database::connect(admin_url).await?;
    admin
        .execute(Statement::from_string(
            DbBackend::Postgres,
            format!("CREATE DATABASE \"{db_name}\""),
        ))
        .await?;
    let _ = admin.close().await;
    parsed.set_path(&format!("/{db_name}"));
    Ok((parsed.to_string(), db_name))
}

#[cfg(feature = "postgres")]
#[doc(hidden)]
pub async fn drop_test_postgres_database(admin_url: &str, db_name: &str) -> Result<()> {
    anyhow::ensure!(
        db_name.starts_with("liveman_test_")
            && db_name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
        "invalid test PostgreSQL database name: {db_name}"
    );
    let admin = Database::connect(admin_url).await?;
    admin
        .execute(Statement::from_string(
            DbBackend::Postgres,
            format!("DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE)"),
        ))
        .await?;
    let _ = admin.close().await;
    Ok(())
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

    #[test]
    fn redacts_only_database_passwords() {
        assert_eq!(
            redact_database_url("postgresql://live777:supersecret@db.internal:5432/live777"),
            "postgresql://live777:***@db.internal:5432/live777"
        );
        assert_eq!(
            redact_database_url("postgresql://live777@db.internal:5432/live777?password=secret"),
            "postgresql://live777@db.internal:5432/live777?password=***"
        );
        assert_eq!(
            redact_database_url("postgresql://live777@db.internal:5432/live777"),
            "postgresql://live777@db.internal:5432/live777"
        );
        assert_eq!(
            redact_database_url("sqlite://./liveman.db?mode=rwc"),
            "sqlite://./liveman.db?mode=rwc"
        );
        assert_eq!(
            redact_database_url("not a valid url user:secret@host/db"),
            "<redacted database URL>"
        );
        assert_eq!(
            redact_database_url("host=db password=secret dbname=live777"),
            "<redacted database URL>"
        );
        let url = "postgresql://live777:supersecret@db.internal:5432/live777?password=qsecret";
        let redacted = redact_database_url(url);
        let scrubbed = scrub_database_error(
            url,
            &redacted,
            "failed for supersecret and qsecret while dialing",
        );
        assert!(
            !scrubbed.contains("supersecret"),
            "password leaked: {scrubbed}"
        );
        assert!(
            !scrubbed.contains("qsecret"),
            "query password leaked: {scrubbed}"
        );
    }

    #[test]
    fn validates_compiled_database_backends() {
        for url in ["sqlite::memory:", "sqlite://./liveman.db?mode=rwc"] {
            let res = ensure_database_backend_enabled(url);
            if cfg!(feature = "sqlite") {
                assert!(res.is_ok(), "{url}: {res:?}");
            } else {
                let msg = res.unwrap_err().to_string();
                assert!(msg.contains("sqlite"), "unexpected error: {msg}");
            }
        }

        for url in [
            "postgres://live777:supersecret@db.internal:5432/live777",
            "postgresql://live777:supersecret@db.internal:5432/live777",
        ] {
            let res = ensure_database_backend_enabled(url);
            if cfg!(feature = "postgres") {
                assert!(res.is_ok(), "{url}: {res:?}");
            } else {
                let msg = res.unwrap_err().to_string();
                assert!(msg.contains("postgres"), "unexpected error: {msg}");
                assert!(!msg.contains("supersecret"), "password leaked: {msg}");
            }
        }

        #[cfg(not(feature = "sqlite"))]
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("must-not-exist.db");
            let cfg = DatabaseConfig {
                url: format!("sqlite://{}?mode=rwc", path.display()),
                max_connections: 1,
                connect_timeout: 1,
            };
            let rt = tokio::runtime::Runtime::new().unwrap();
            let err = rt.block_on(DatabaseService::new(&cfg)).err().unwrap();
            assert!(
                err.to_string().contains("sqlite"),
                "unexpected error: {err}"
            );
            assert!(
                !path.exists(),
                "sqlite file must not be created when feature is disabled"
            );
        }
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn connect_failure_redacts_database_credentials() {
        let cfg = DatabaseConfig {
            url: "postgresql://live777:supersecret@127.0.0.1:1/live777".to_string(),
            max_connections: 1,
            connect_timeout: 1,
        };
        let err = DatabaseService::new(&cfg).await.err().unwrap().to_string();
        assert!(
            err.contains("postgresql://live777:***@127.0.0.1:1/live777"),
            "expected redacted URL in error: {err}"
        );
        assert!(
            !err.contains("supersecret"),
            "password leaked in error: {err}"
        );
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn postgres_concurrent_startup_migrations_and_recordings_index() {
        let Some(admin_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL")
            .ok()
            .filter(|v| !v.is_empty())
        else {
            return;
        };
        let (db_url, db_name) = create_test_postgres_database(&admin_url).await.unwrap();
        let result = async {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let url = db_url.clone();
                handles.push(tokio::spawn(async move {
                    let cfg = DatabaseConfig {
                        url,
                        max_connections: 2,
                        connect_timeout: 10,
                    };
                    DatabaseService::new(&cfg).await
                }));
            }
            let mut services = Vec::with_capacity(handles.len());
            for handle in handles {
                services.push(handle.await??);
            }
            let conn = services[0].get_connection();
            let record = crate::service::recordings_index::RecordingsIndexService::upsert(
                conn,
                "pg-smoke",
                "2026-12-25",
                "recordings/pg-smoke/manifest.mpd",
            )
            .await?;
            let listed = crate::service::recordings_index::RecordingsIndexService::list_by_stream(
                conn, "pg-smoke",
            )
            .await?;
            anyhow::ensure!(
                listed.len() == 1,
                "expected 1 recording, got {}",
                listed.len()
            );
            anyhow::ensure!(listed[0].id == record.id, "recording id mismatch");
            anyhow::ensure!(
                listed[0].mpd_path == "recordings/pg-smoke/manifest.mpd",
                "recording mpd_path mismatch"
            );
            for service in services {
                let _ = service.connection.close().await;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let drop_result = drop_test_postgres_database(&admin_url, &db_name).await;
        result.unwrap();
        drop_result.unwrap();
    }
}
