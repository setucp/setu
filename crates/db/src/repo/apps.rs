//! `apps` repo: catalogue entries and their validated manifests.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use crate::{map_db_error, AppError};

#[derive(Debug, Clone)]
pub struct App {
    pub id: String,
    pub name: String,
    pub homepage: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct AppVersion {
    pub id: String,
    pub app_id: String,
    pub version: String,
    pub manifest: Value,
    pub channel: String,
    pub published_at: DateTime<Utc>,
}

/// The outcome of [`Apps::publish_version`].
#[derive(Debug, Clone)]
pub struct Published {
    pub version: AppVersion,
    /// `false` when the same manifest was already published.
    pub created: bool,
    /// Lowercase hex SHA-256 of the manifest JSON as given, for the audit row.
    pub sha256: String,
}

/// SHA-256 of a manifest's compact JSON.
fn manifest_sha256(manifest: &Value) -> Result<String, AppError> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(manifest).map_err(|e| {
        tracing::error!(error = %e, "manifest serialisation failed");
        AppError::internal()
    })?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

/// Repository accessor; build via [`crate::Db::apps`].
pub struct Apps<'a> {
    pool: &'a PgPool,
}

impl<'a> Apps<'a> {
    pub(crate) fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// Insert (or refresh) an app and publish one of its versions from a
    /// validated manifest JSON object (`{ app: { id, name, version,
    /// homepage? }, … }`). A published version is immutable (S-L3):
    /// publishing it again with the same manifest is a no-op
    /// (`created == false`, the `apps` row is not refreshed either), and
    /// with a different manifest a conflict that changes nothing.
    ///
    /// "The same manifest" is JSON equality with the stored one. Callers
    /// re-serialise a parsed manifest, so a field added to the manifest
    /// types later must carry `skip_serializing_if` for its empty value,
    /// or every version published before it would read as changed.
    #[allow(clippy::redundant_closure_for_method_calls)] // reviewed: kept as-is (R150)
    pub async fn publish_version(&self, manifest: &Value) -> Result<Published, AppError> {
        let app = manifest
            .get("app")
            .ok_or_else(|| AppError::validation("manifest.app missing"))?;
        let field = |key: &str| {
            app.get(key)
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::validation(format!("manifest.app.{key} missing")))
                .map(str::to_string)
        };
        let app_id = field("id")?;
        let version = field("version")?;
        let name = field("name")?;
        let homepage = app
            .get("homepage")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let sha256 = manifest_sha256(manifest)?;
        let mut tx = self.pool.begin().await.map_err(map_db_error)?;
        sqlx::query!(
            "INSERT INTO apps (id, name, homepage, updated_at)
             VALUES ($1, $2, $3, now())
             ON CONFLICT (id) DO UPDATE
               SET name = excluded.name,
                   homepage = excluded.homepage,
                   updated_at = now()",
            app_id,
            name,
            homepage,
        )
        .execute(&mut *tx)
        .await
        .map_err(map_db_error)?;

        let inserted = sqlx::query_as!(
            AppVersionRow,
            "INSERT INTO app_versions (id, app_id, version, manifest)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (app_id, version) DO NOTHING
             RETURNING id, app_id, version, manifest, channel, published_at",
            setu_common::new_id(),
            app_id,
            version,
            manifest,
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db_error)?;
        let (row, created) = if let Some(row) = inserted {
            (row, true)
        } else {
            let existing = sqlx::query_as!(
                AppVersionRow,
                "SELECT id, app_id, version, manifest, channel, published_at
                 FROM app_versions WHERE app_id = $1 AND version = $2",
                app_id,
                version,
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(map_db_error)?;
            if existing.manifest != *manifest {
                // Dropping `tx` rolls the apps refresh back too.
                return Err(AppError::conflict(format!(
                    "{app_id} {version} is already published with another manifest; \
                     publish a new version"
                )));
            }
            (existing, false)
        };
        if created {
            tx.commit().await.map_err(map_db_error)?;
        } else {
            // A no-op: roll the `apps` refresh back with it.
            tx.rollback().await.map_err(map_db_error)?;
        }
        Ok(Published {
            version: row.into_version(),
            created,
            sha256,
        })
    }

    pub async fn list(&self) -> Result<Vec<App>, AppError> {
        sqlx::query_as!(
            AppRow,
            "SELECT id, name, homepage, created_at, updated_at
             FROM apps ORDER BY id",
        )
        .fetch_all(self.pool)
        .await
        .map_err(map_db_error)
        .map(|rows| {
            rows.into_iter()
                .map(|r| App {
                    id: r.id,
                    name: r.name,
                    homepage: r.homepage,
                    created_at: r.created_at,
                    updated_at: r.updated_at,
                })
                .collect()
        })
    }

    pub async fn get(&self, app_id: &str) -> Result<App, AppError> {
        sqlx::query_as!(
            AppRow,
            "SELECT id, name, homepage, created_at, updated_at
             FROM apps WHERE id = $1",
            app_id,
        )
        .fetch_optional(self.pool)
        .await
        .map_err(map_db_error)?
        .map(|r| App {
            id: r.id,
            name: r.name,
            homepage: r.homepage,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
        .ok_or_else(|| AppError::not_found("app not found"))
    }

    #[allow(clippy::redundant_closure_for_method_calls)] // reviewed: kept as-is (R150)
    pub async fn versions(&self, app_id: &str) -> Result<Vec<AppVersion>, AppError> {
        sqlx::query_as!(
            AppVersionRow,
            "SELECT id, app_id, version, manifest, channel, published_at
             FROM app_versions WHERE app_id = $1 ORDER BY published_at DESC, version DESC",
            app_id,
        )
        .fetch_all(self.pool)
        .await
        .map_err(map_db_error)
        .map(|rows| rows.into_iter().map(|r| r.into_version()).collect())
    }

    #[allow(clippy::redundant_closure_for_method_calls)] // reviewed: kept as-is (R150)
    pub async fn version(&self, app_id: &str, version: &str) -> Result<AppVersion, AppError> {
        sqlx::query_as!(
            AppVersionRow,
            "SELECT id, app_id, version, manifest, channel, published_at
             FROM app_versions WHERE app_id = $1 AND version = $2",
            app_id,
            version,
        )
        .fetch_optional(self.pool)
        .await
        .map_err(map_db_error)?
        .map(|r| r.into_version())
        .ok_or_else(|| AppError::not_found("app version not found"))
    }
}

#[derive(sqlx::FromRow)]
struct AppRow {
    id: String,
    name: String,
    homepage: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct AppVersionRow {
    id: String,
    app_id: String,
    version: String,
    manifest: Value,
    channel: String,
    published_at: DateTime<Utc>,
}

impl AppVersionRow {
    fn into_version(self) -> AppVersion {
        AppVersion {
            id: self.id,
            app_id: self.app_id,
            version: self.version,
            manifest: self.manifest,
            channel: self.channel,
            published_at: self.published_at,
        }
    }
}
