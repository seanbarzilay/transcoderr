//! Renaming a notifier must update that notifier in place, refuse a name that
//! another notifier already has, and keep flows that reference it by name
//! (`notify` steps' `channel:`) working.

mod common;

use common::boot;
use serde_json::{json, Value};

async fn create_notifier(client: &reqwest::Client, url: &str, name: &str, hook: &str) -> i64 {
    let resp: Value = client
        .post(format!("{url}/api/notifiers"))
        .json(&json!({"name": name, "kind": "webhook", "config": {"url": hook}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    resp["id"].as_i64().unwrap()
}

async fn list_notifiers(client: &reqwest::Client, url: &str) -> Vec<Value> {
    client
        .get(format!("{url}/api/notifiers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn create_flow(client: &reqwest::Client, url: &str, name: &str, yaml: &str) -> i64 {
    let resp: Value = client
        .post(format!("{url}/api/flows"))
        .json(&json!({"name": name, "yaml": yaml}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    resp["id"].as_i64().unwrap()
}

fn put_body(name: &str, hook: &str) -> Value {
    json!({"name": name, "kind": "webhook", "config": {"url": hook}})
}

#[tokio::test]
async fn rename_updates_the_same_row() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_notifier(&client, &app.url, "old-name", "https://example.com/a").await;

    let resp = client
        .put(format!("{}/api/notifiers/{id}", app.url))
        .json(&put_body("new-name", "https://example.com/a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let list = list_notifiers(&client, &app.url).await;
    assert_eq!(list.len(), 1, "rename must not create a second notifier");
    assert_eq!(list[0]["id"].as_i64().unwrap(), id);
    assert_eq!(list[0]["name"], "new-name");
}

#[tokio::test]
async fn saving_without_renaming_still_updates_config() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_notifier(&client, &app.url, "same", "https://example.com/a").await;

    let resp = client
        .put(format!("{}/api/notifiers/{id}", app.url))
        .json(&put_body("same", "https://example.com/b"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let list = list_notifiers(&client, &app.url).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["config"]["url"], "https://example.com/b");
}

#[tokio::test]
async fn rename_to_a_taken_name_is_refused_and_changes_nothing() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let a = create_notifier(&client, &app.url, "a", "https://example.com/a").await;
    let _b = create_notifier(&client, &app.url, "b", "https://example.com/b").await;
    let flow_yaml = "name: f\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: a\n      template: hi\n";
    let flow = create_flow(&client, &app.url, "f", flow_yaml).await;

    // Rename "a" to "b", and try to change its URL in the same request.
    let resp = client
        .put(format!("{}/api/notifiers/{a}", app.url))
        .json(&put_body("b", "https://example.com/changed"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"b\" already exists"), "got: {body}");

    let list = list_notifiers(&client, &app.url).await;
    assert_eq!(list.len(), 2);
    let a_row = list.iter().find(|n| n["id"].as_i64() == Some(a)).unwrap();
    assert_eq!(a_row["name"], "a");
    assert_eq!(a_row["config"]["url"], "https://example.com/a");
    let b_row = list.iter().find(|n| n["name"] == "b").unwrap();
    assert_eq!(b_row["config"]["url"], "https://example.com/b");

    // The flow still points at "a" and wasn't versioned.
    let detail: Value = client
        .get(format!("{}/api/flows/{flow}", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["yaml_source"], flow_yaml);
    assert_eq!(detail["version"], 1);
}

#[tokio::test]
async fn update_of_unknown_notifier_is_404_and_creates_nothing() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let resp = client
        .put(format!("{}/api/notifiers/999", app.url))
        .json(&put_body("ghost", "https://example.com/a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert!(list_notifiers(&client, &app.url).await.is_empty());
}

#[tokio::test]
async fn empty_name_is_rejected() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_notifier(&client, &app.url, "keep", "https://example.com/a").await;
    let resp = client
        .put(format!("{}/api/notifiers/{id}", app.url))
        .json(&put_body("   ", "https://example.com/a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(list_notifiers(&client, &app.url).await[0]["name"], "keep");
}

#[tokio::test]
async fn rename_rewrites_flows_that_reference_the_old_name() {
    let app = boot().await;
    let client = reqwest::Client::new();
    let id = create_notifier(&client, &app.url, "tg-main", "https://example.com/a").await;
    let _other = create_notifier(&client, &app.url, "tg-main-2", "https://example.com/b").await;

    let uses = "name: uses\ntriggers: [{ webhook: x }]\nsteps:\n  # ping me\n  - use: notify\n    with:\n      channel: tg-main   # primary\n      template: ok\non_failure:\n  - use: notify\n    with: { channel: \"tg-main\", template: bad }\n";
    let other = "name: other\ntriggers: [{ webhook: x }]\nsteps:\n  - use: notify\n    with:\n      channel: tg-main-2\n      template: ok\n";
    let uses_id = create_flow(&client, &app.url, "uses", uses).await;
    let other_id = create_flow(&client, &app.url, "other", other).await;

    let resp = client
        .put(format!("{}/api/notifiers/{id}", app.url))
        .json(&put_body("tg-renamed", "https://example.com/a"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let uses_detail: Value = client
        .get(format!("{}/api/flows/{uses_id}", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        uses_detail["yaml_source"],
        uses.replace("tg-main", "tg-renamed"),
        "both references are rewritten and comments survive"
    );
    assert_eq!(uses_detail["version"], 2);
    assert_eq!(
        uses_detail["parsed_json"]["steps"][0]["with"]["channel"],
        "tg-renamed"
    );
    assert_eq!(
        uses_detail["parsed_json"]["on_failure"][0]["with"]["channel"],
        "tg-renamed"
    );

    // A flow using a different notifier whose name merely starts the same is untouched.
    let other_detail: Value = client
        .get(format!("{}/api/flows/{other_id}", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other_detail["yaml_source"], other);
    assert_eq!(other_detail["version"], 1);

    // The edit is recorded in the flow's version history.
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow_versions WHERE flow_id = ?")
        .bind(uses_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(versions, 2);

    // The notify step resolves the renamed notifier by its new name.
    assert!(
        transcoderr::db::notifiers::get_by_name(&app.pool, "tg-renamed")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        transcoderr::db::notifiers::get_by_name(&app.pool, "tg-main")
            .await
            .unwrap()
            .is_none()
    );
}
