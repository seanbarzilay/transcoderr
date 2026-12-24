mod common;

use common::boot;
use serde_json::json;

#[tokio::test]
async fn flows_crud_round_trip() {
    let app = boot().await;
    let client = reqwest::Client::new();

    // empty list
    let list: Vec<serde_json::Value> = client
        .get(format!("{}/api/flows", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.is_empty());

    let yaml = r#"
name: t
triggers:
  - radarr: [downloaded]
steps:
  - use: probe
"#;
    let created: serde_json::Value = client
        .post(format!("{}/api/flows", app.url))
        .json(&json!({"name":"t","yaml":yaml}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["version"], 1);

    let detail: serde_json::Value = client
        .get(format!("{}/api/flows/{id}", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["yaml_source"].as_str().unwrap(), yaml);

    let yaml2 = r#"
name: t
triggers:
  - radarr: [downloaded, upgraded]
steps:
  - use: probe
"#;
    let upd = client
        .put(format!("{}/api/flows/{id}", app.url))
        .json(&json!({"yaml":yaml2,"enabled":true}))
        .send()
        .await
        .unwrap();
    assert!(upd.status().is_success());

    let detail2: serde_json::Value = client
        .get(format!("{}/api/flows/{id}", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail2["version"], 2);
}

const TOGGLE_YAML: &str = r#"
name: toggle-me
triggers:
  - radarr: [downloaded]
steps:
  - use: probe
"#;

async fn create_flow(client: &reqwest::Client, url: &str, name: &str) -> i64 {
    let created: serde_json::Value = client
        .post(format!("{url}/api/flows"))
        .json(&json!({"name": name, "yaml": TOGGLE_YAML}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    created["id"].as_i64().unwrap()
}

async fn flow_detail(client: &reqwest::Client, url: &str, id: i64) -> serde_json::Value {
    client
        .get(format!("{url}/api/flows/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn patch_enabled_toggles_without_touching_yaml_or_version() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_flow(&client, &app.url, "toggle-me").await;
    let other = create_flow(&client, &app.url, "leave-me-alone").await;

    let before = flow_detail(&client, &app.url, id).await;
    assert_eq!(before["enabled"], true);
    assert_eq!(before["version"], 1);

    // Turn off.
    let resp = client
        .patch(format!("{}/api/flows/{id}", app.url))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let summary: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(summary["enabled"], false);
    assert_eq!(summary["version"], 1);

    // "Reload": a fresh read shows it is still off, YAML and version intact.
    let after = flow_detail(&client, &app.url, id).await;
    assert_eq!(after["enabled"], false);
    assert_eq!(after["version"], before["version"]);
    assert_eq!(after["yaml_source"], before["yaml_source"]);
    assert_eq!(after["parsed_json"], before["parsed_json"]);
    let list: Vec<serde_json::Value> = client
        .get(format!("{}/api/flows", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = list.iter().find(|f| f["id"] == id).unwrap();
    assert_eq!(row["enabled"], false);
    assert_eq!(row["version"], 1);

    // No new version history row, and the other flow is untouched.
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow_versions WHERE flow_id = ?")
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);
    assert_eq!(flow_detail(&client, &app.url, other).await["enabled"], true);

    // Turn back on.
    let resp = client
        .patch(format!("{}/api/flows/{id}", app.url))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let again = flow_detail(&client, &app.url, id).await;
    assert_eq!(again["enabled"], true);
    assert_eq!(again["version"], 1);
    assert_eq!(again["yaml_source"], before["yaml_source"]);
}

#[tokio::test]
async fn patch_enabled_is_idempotent() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_flow(&client, &app.url, "idem").await;
    for _ in 0..2 {
        let resp = client
            .patch(format!("{}/api/flows/{id}", app.url))
            .json(&json!({"enabled": false}))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }
    let d = flow_detail(&client, &app.url, id).await;
    assert_eq!(d["enabled"], false);
    assert_eq!(d["version"], 1);
}

#[tokio::test]
async fn patch_enabled_rejects_unknown_flow_and_bad_body() {
    let app = boot().await;
    let client = reqwest::Client::new();

    let missing = client
        .patch(format!("{}/api/flows/9999", app.url))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    let id = create_flow(&client, &app.url, "bad-body").await;
    let bad = client
        .patch(format!("{}/api/flows/{id}", app.url))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(bad.status().is_client_error());
    assert_eq!(flow_detail(&client, &app.url, id).await["enabled"], true);
}

#[tokio::test]
async fn disabled_flow_is_not_picked_up_by_triggers() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_flow(&client, &app.url, "trigger-gate").await;
    let n = |pool| async move {
        transcoderr::db::flows::list_enabled_for_radarr(pool, "downloaded")
            .await
            .unwrap()
            .len()
    };
    assert_eq!(n(&app.pool).await, 1);
    client
        .patch(format!("{}/api/flows/{id}", app.url))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(n(&app.pool).await, 0);
}
