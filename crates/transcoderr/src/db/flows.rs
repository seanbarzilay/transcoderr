use crate::db::now_unix;
use crate::flow::Flow;
use sqlx::SqlitePool;

#[derive(Debug, Clone)]
pub struct FlowRow {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub yaml_source: String,
    pub parsed_json: String,
    pub version: i64,
}

pub async fn insert(
    pool: &SqlitePool,
    name: &str,
    yaml: &str,
    parsed: &Flow,
) -> anyhow::Result<i64> {
    let parsed_json = serde_json::to_string(parsed)?;
    let now = now_unix();
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO flows (name, enabled, yaml_source, parsed_json, version, updated_at) \
         VALUES (?, 1, ?, ?, 1, ?) RETURNING id",
    )
    .bind(name)
    .bind(yaml)
    .bind(&parsed_json)
    .bind(now)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO flow_versions (flow_id, version, yaml_source, created_at) VALUES (?, 1, ?, ?)",
    )
    .bind(id)
    .bind(yaml)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get_by_name(pool: &SqlitePool, name: &str) -> anyhow::Result<Option<FlowRow>> {
    let row = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE name = ?",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(id, name, enabled, yaml_source, parsed_json, version)| FlowRow {
            id,
            name,
            enabled: enabled != 0,
            yaml_source,
            parsed_json,
            version,
        },
    ))
}

pub async fn list_enabled_for_radarr(
    pool: &SqlitePool,
    event: &str,
) -> anyhow::Result<Vec<FlowRow>> {
    let all = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut out = vec![];
    for (id, name, enabled, yaml_source, parsed_json, version) in all {
        let flow: Flow = serde_json::from_str(&parsed_json)?;
        let matches = flow.triggers.iter().any(|t| match t {
            crate::flow::Trigger::Radarr(events) => events.iter().any(|e| e == event),
            _ => false,
        });
        if matches {
            out.push(FlowRow {
                id,
                name,
                enabled: enabled != 0,
                yaml_source,
                parsed_json,
                version,
            });
        }
    }
    Ok(out)
}

pub async fn list_enabled_for_sonarr(
    pool: &SqlitePool,
    event: &str,
) -> anyhow::Result<Vec<FlowRow>> {
    let all = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut out = vec![];
    for (id, name, enabled, yaml_source, parsed_json, version) in all {
        let flow: Flow = serde_json::from_str(&parsed_json)?;
        let matches = flow.triggers.iter().any(|t| match t {
            crate::flow::Trigger::Sonarr(events) => events.iter().any(|e| e == event),
            _ => false,
        });
        if matches {
            out.push(FlowRow {
                id,
                name,
                enabled: enabled != 0,
                yaml_source,
                parsed_json,
                version,
            });
        }
    }
    Ok(out)
}

pub async fn list_enabled_for_lidarr(
    pool: &SqlitePool,
    event: &str,
) -> anyhow::Result<Vec<FlowRow>> {
    let all = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut out = vec![];
    for (id, name, enabled, yaml_source, parsed_json, version) in all {
        let flow: Flow = serde_json::from_str(&parsed_json)?;
        let matches = flow.triggers.iter().any(|t| match t {
            crate::flow::Trigger::Lidarr(events) => events.iter().any(|e| e == event),
            _ => false,
        });
        if matches {
            out.push(FlowRow {
                id,
                name,
                enabled: enabled != 0,
                yaml_source,
                parsed_json,
                version,
            });
        }
    }
    Ok(out)
}

/// Returns all enabled flows whose YAML wires any event for the given
/// source kind. Used by the manual-trigger path (Browse Radarr/Sonarr
/// pages), which fans out across every matching flow regardless of
/// event semantics — the operator already chose to trigger.
pub async fn list_enabled_for_kind(
    pool: &SqlitePool,
    kind: crate::arr::Kind,
) -> anyhow::Result<Vec<FlowRow>> {
    let all = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut out = vec![];
    for (id, name, enabled, yaml_source, parsed_json, version) in all {
        let flow: Flow = serde_json::from_str(&parsed_json)?;
        let matches = flow.triggers.iter().any(|t| match (kind, t) {
            (crate::arr::Kind::Radarr, crate::flow::Trigger::Radarr(events)) => !events.is_empty(),
            (crate::arr::Kind::Sonarr, crate::flow::Trigger::Sonarr(events)) => !events.is_empty(),
            (crate::arr::Kind::Lidarr, crate::flow::Trigger::Lidarr(events)) => !events.is_empty(),
            _ => false,
        });
        if matches {
            out.push(FlowRow {
                id,
                name,
                enabled: enabled != 0,
                yaml_source,
                parsed_json,
                version,
            });
        }
    }
    Ok(out)
}

pub async fn list_enabled_for_webhook(
    pool: &SqlitePool,
    name: &str,
) -> anyhow::Result<Vec<FlowRow>> {
    let all = sqlx::query_as::<_, (i64, String, i64, String, String, i64)>(
        "SELECT id, name, enabled, yaml_source, parsed_json, version FROM flows WHERE enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut out = vec![];
    for (id, flow_name, enabled, yaml_source, parsed_json, version) in all {
        let flow: Flow = serde_json::from_str(&parsed_json)?;
        let matches = flow.triggers.iter().any(|t| match t {
            crate::flow::Trigger::Webhook(n) => n == name,
            _ => false,
        });
        if matches {
            out.push(FlowRow {
                id,
                name: flow_name,
                enabled: enabled != 0,
                yaml_source,
                parsed_json,
                version,
            });
        }
    }
    Ok(out)
}

/// Point every flow's `notify` steps at a notifier's new name.
///
/// Flows reference notifiers by name (`with.channel`), so a rename has to
/// rewrite them or they stop delivering. Each rewritten flow gets a new
/// version, exactly as if it had been edited by hand. Returns the names of
/// the flows that changed. Runs inside the caller's transaction so a failure
/// leaves both the notifier and the flows untouched.
pub async fn rename_notifier_refs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    old: &str,
    new: &str,
) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(i64, String, String, i64)> =
        sqlx::query_as("SELECT id, name, yaml_source, version FROM flows")
            .fetch_all(&mut **tx)
            .await?;
    let mut changed = vec![];
    for (id, name, yaml, version) in rows {
        let new_yaml = match crate::flow::rename::rename_notify_channel(&yaml, old, new) {
            Ok(Some(y)) => y,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(flow = %name, error = %e, "skipping unparseable flow while renaming notifier");
                continue;
            }
        };
        let parsed = match crate::flow::parse_flow(&new_yaml) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(flow = %name, error = %e, "skipping flow whose rewritten YAML does not parse");
                continue;
            }
        };
        let parsed_json = serde_json::to_string(&parsed)?;
        let next = version + 1;
        let now = now_unix();
        sqlx::query(
            "UPDATE flows SET yaml_source = ?, parsed_json = ?, version = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&new_yaml)
        .bind(&parsed_json)
        .bind(next)
        .bind(now)
        .bind(id)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO flow_versions (flow_id, version, yaml_source, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(next)
        .bind(&new_yaml)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        changed.push(name);
    }
    Ok(changed)
}
