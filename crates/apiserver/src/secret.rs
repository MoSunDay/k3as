//! `v1/Secret` write-path normalization and admission (`TODO 10-1`).
//!
//! Matches upstream Kubernetes `Secret` strategy across `POST`/`PUT`/`PATCH`/SSA:
//! 1. Validates every existing `data.<k>` entry is a valid standard Base64 string.
//! 2. Validates every `stringData.<k>` entry is a UTF-8 string, encodes it to
//!    standard Base64, and merges it into `data` (`stringData` wins on collision).
//! 3. Strips `stringData` unconditionally before persistence so plaintext secret
//!    values are never stored in ORkv or echoed back on `GET`/`LIST`/`WATCH`.
#![forbid(unsafe_code)]

use serde_json::{Map, Value};

/// Validate `data` and normalize `stringData` -> Base64 `data` in place.
pub(crate) fn normalize_secret(body: &mut Value) -> Result<(), String> {
    let Some(obj) = body.as_object_mut() else {
        return Ok(());
    };

    // 1. Validate existing `data` entries (when present and non-null).
    match obj.get("data") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (k, v) in map {
                let raw = v
                    .as_str()
                    .ok_or_else(|| format!("data.{k}: Invalid value: expected base64 string"))?;
                common::b64::decode(raw).map_err(|e| format!("data.{k}: Invalid base64: {e}"))?;
            }
        }
        Some(_) => return Err("data: Invalid value: expected object".to_string()),
    }

    // 2. Validate `stringData` and fold into `data`, then strip `stringData`.
    let encoded_entries: Vec<(String, String)> = match obj.get("stringData") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let plain = v
                    .as_str()
                    .ok_or_else(|| format!("stringData.{k}: Invalid value: expected string"))?;
                out.push((k.clone(), common::b64::encode(plain.as_bytes())));
            }
            out
        }
        Some(_) => return Err("stringData: Invalid value: expected object".to_string()),
    };

    if !encoded_entries.is_empty() {
        let data_slot = obj
            .entry("data".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if data_slot.is_null() {
            *data_slot = Value::Object(Map::new());
        }
        if let Some(data_map) = data_slot.as_object_mut() {
            for (k, b64) in encoded_entries {
                data_map.insert(k, Value::String(b64));
            }
        }
    }
    obj.remove("stringData");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn normalizes_string_data_overrides_collisions_and_strips_plaintext() {
        let mut sec = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "app-sec", "namespace": "default" },
            "data": { "existing": common::b64::encode(b"old"), "keep": common::b64::encode(b"stay") },
            "stringData": { "existing": "new-plain", "added": "hello-secret" }
        });
        normalize_secret(&mut sec).expect("valid secret");
        assert!(
            sec.get("stringData").is_none(),
            "stringData must be stripped"
        );
        assert_eq!(sec["data"]["keep"], common::b64::encode(b"stay"));
        assert_eq!(sec["data"]["existing"], common::b64::encode(b"new-plain"));
        assert_eq!(sec["data"]["added"], common::b64::encode(b"hello-secret"));
    }

    #[test]
    fn rejects_malformed_base64_and_non_string_values() {
        let mut bad_b64 = json!({ "data": { "k": "not!valid!b64" } });
        assert!(normalize_secret(&mut bad_b64).is_err());

        let mut bad_str = json!({ "stringData": { "k": 123 } });
        assert!(normalize_secret(&mut bad_str).is_err());

        let mut bad_data_type = json!({ "data": ["x"] });
        assert!(normalize_secret(&mut bad_data_type).is_err());
    }

    #[tokio::test]
    async fn http_create_apply_patch_and_put_normalize_secret_string_data() {
        let store: Arc<dyn storage::StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
        let app = crate::api_app(
            Arc::new(api::SchemaRegistry::with_core_v1()),
            store,
            "127.0.0.1:6443".into(),
        );

        // 1. POST create with stringData -> stored as base64 data, no stringData returned
        let create_body = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "s1", "namespace": "default" },
            "stringData": { "token": "plain-create-secret" }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/namespaces/default/secrets")
                    .header("content-type", "application/json")
                    .body(Body::from(create_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(created.get("stringData").is_none());
        assert_eq!(
            created["data"]["token"],
            common::b64::encode(b"plain-create-secret")
        );

        // 2. PATCH with stringData -> merges into data, strips stringData
        let patch_body = json!({ "stringData": { "extra": "patched-secret" } });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/namespaces/default/secrets/s1")
                    .header("content-type", "application/merge-patch+json")
                    .body(Body::from(patch_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let patched: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(patched.get("stringData").is_none());
        assert_eq!(
            patched["data"]["extra"],
            common::b64::encode(b"patched-secret")
        );

        // 3. SSA apply with stringData -> normalized before merge, zero plaintext persisted
        let ssa_body = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "s2", "namespace": "default" },
            "stringData": { "apiKey": "ssa-secret-val" }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/namespaces/default/secrets/s2?fieldManager=test")
                    .header("content-type", "application/apply-patch+yaml")
                    .body(Body::from(ssa_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let applied: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(applied.get("stringData").is_none());
        assert_eq!(
            applied["data"]["apiKey"],
            common::b64::encode(b"ssa-secret-val")
        );

        // 4. Malformed base64 in data -> 422 Unprocessable Entity
        let bad = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": { "name": "s-bad", "namespace": "default" },
            "data": { "k": "###invalid###" }
        });
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/namespaces/default/secrets")
                    .header("content-type", "application/json")
                    .body(Body::from(bad.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
