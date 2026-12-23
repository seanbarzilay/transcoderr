use serde_json::Value;
use sqlx::SqlitePool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NotifierRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub config_json: String,
}

pub async fn upsert(
    pool: &SqlitePool,
    name: &str,
    kind: &str,
    config: &Value,
) -> anyhow::Result<i64> {
    let cj = serde_json::to_string(config)?;
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO notifiers (name, kind, config_json) VALUES (?, ?, ?)
         ON CONFLICT (name) DO UPDATE SET kind = excluded.kind, config_json = excluded.config_json
         RETURNING id",
    )
    .bind(name)
    .bind(kind)
    .bind(cj)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("notifier not found")]
    NotFound,
    #[error(
        "A notifier named \"{0}\" already exists. Pick a different name; nothing was changed."
    )]
    NameTaken(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<sqlx::Error> for UpdateError {
    fn from(e: sqlx::Error) -> Self {
        UpdateError::Other(e.into())
    }
}

/// Update the notifier with this `id` in place, including renaming it.
///
/// Unlike [`upsert`], which is keyed by name, this never creates a row. If
/// `name` belongs to a different notifier nothing changes and
/// [`UpdateError::NameTaken`] is returned. On a rename, flows that name the
/// old one in a `notify` step are rewritten in the same transaction so they
/// keep delivering.
pub async fn update(
    pool: &SqlitePool,
    id: i64,
    name: &str,
    kind: &str,
    config: &Value,
) -> Result<(), UpdateError> {
    let cj = serde_json::to_string(config).map_err(anyhow::Error::from)?;
    let mut tx = pool.begin().await?;
    let current: String = sqlx::query_scalar("SELECT name FROM notifiers WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(UpdateError::NotFound)?;
    let renamed = current != name;
    if renamed {
        let taken: Option<i64> =
            sqlx::query_scalar("SELECT id FROM notifiers WHERE name = ? AND id != ?")
                .bind(name)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if taken.is_some() {
            return Err(UpdateError::NameTaken(name.to_string()));
        }
    }
    let res = sqlx::query("UPDATE notifiers SET name = ?, kind = ?, config_json = ? WHERE id = ?")
        .bind(name)
        .bind(kind)
        .bind(cj)
        .bind(id)
        .execute(&mut *tx)
        .await;
    match res {
        Ok(_) => {}
        // Lost a race with a concurrent rename/create to the same name.
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(UpdateError::NameTaken(name.to_string()));
        }
        Err(e) => return Err(e.into()),
    }
    if renamed {
        crate::db::flows::rename_notifier_refs(&mut tx, &current, name).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn get_by_name(pool: &SqlitePool, name: &str) -> anyhow::Result<Option<NotifierRow>> {
    Ok(
        sqlx::query_as("SELECT id, name, kind, config_json FROM notifiers WHERE name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?,
    )
}
