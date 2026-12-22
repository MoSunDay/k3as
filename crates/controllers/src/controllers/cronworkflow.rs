//! CronWorkflow reconciler adapter (TODO **T7.3 Scope C**, decision **Q30**;
//! extraction **Q42**).
//!
//! Scheduling (5-field cron next-fire math, active-child claim, concurrency
//! policy) lives in the pinned `arust-workflow` repo (`workflow-engine`,
//! Q38/Q42); status field spellings follow `api::argoproj::cron`. This
//! adapter bridges the in-process [`Client`] onto the engine's `Kube` seam.

use std::sync::Arc;

use serde_json::Value;

use crate::client::Client;
use crate::controllers::workflow_bridge::{from_engine, EngineClient};
use crate::error::ControllerError;

/// Reconcile one `argoproj.io/v1alpha1` CronWorkflow into scheduled child
/// Workflows.
pub async fn reconcile(client: &Arc<dyn Client>, cwf: &Value) -> Result<(), ControllerError> {
    workflow_engine::cron::reconcile(
        &EngineClient {
            client,
            llm_target: None,
        },
        cwf,
    )
    .await
    .map_err(from_engine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::StorageClient;
    use serde_json::json;
    use storage::{EmbeddedStorage, Key, KeyPrefix};
    use workflow_engine::cron::{parse_timezone_offset_secs, schedule_is_due};

    #[test]
    fn timezone_offset_and_schedule_due_honor_asia_shanghai_and_offsets() {
        assert_eq!(parse_timezone_offset_secs(""), Some(0));
        assert_eq!(parse_timezone_offset_secs("UTC"), Some(0));
        assert_eq!(parse_timezone_offset_secs("Asia/Shanghai"), Some(8 * 3600));
        assert_eq!(parse_timezone_offset_secs("+08:00"), Some(8 * 3600));
        assert_eq!(
            parse_timezone_offset_secs("UTC-05:30"),
            Some(-(5 * 3600 + 1800))
        );
        assert_eq!(parse_timezone_offset_secs("Etc/GMT-8"), Some(8 * 3600));
        assert_eq!(parse_timezone_offset_secs("Mars/Olympus"), None);

        // 2026-01-01T23:59:00Z = 2026-01-02 07:59:00 Asia/Shanghai
        let last_utc: i64 = 1_767_311_940;
        // 2026-01-02T00:00:00Z = 2026-01-02 08:00:00 Asia/Shanghai
        let at_8am_cst: i64 = 1_767_312_000;
        let tz_cst = parse_timezone_offset_secs("Asia/Shanghai").unwrap();
        assert!(
            schedule_is_due("0 8 * * *", last_utc, at_8am_cst, tz_cst),
            "0 8 * * * in Asia/Shanghai must fire at 00:00Z (08:00 CST)"
        );
        assert!(
            !schedule_is_due("0 8 * * *", last_utc, at_8am_cst, 0),
            "0 8 * * * in UTC must NOT fire at 00:00Z"
        );
    }

    #[tokio::test]
    async fn cronworkflow_propagates_workflow_metadata_annotations_and_rejects_bad_tz() {
        let store = Arc::new(EmbeddedStorage::new());
        let client: Arc<dyn Client> = Arc::new(StorageClient::new(store));

        // 1. Valid CronWorkflow with workflowMetadata.annotations + Asia/Shanghai.
        let cwf = json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "CronWorkflow",
            "metadata": {"name": "nightly", "namespace": "default", "uid": "cwf-1"},
            "spec": {
                "schedules": ["* * * * *"],
                "timezone": "Asia/Shanghai",
                "workflowMetadata": {
                    "labels": {"team": "ai"},
                    "annotations": {
                        "init-pro.io/rootfs": "/",
                        "custom.io/trace": "enabled"
                    }
                },
                "workflowSpec": {"entrypoint": "main", "templates": []}
            }
        });
        client
            .create(
                &Key::new("argoproj.io", "cronworkflows", "default", "nightly"),
                cwf.clone(),
            )
            .await
            .unwrap();
        let stored = client
            .get(&Key::new(
                "argoproj.io",
                "cronworkflows",
                "default",
                "nightly",
            ))
            .await
            .unwrap()
            .unwrap();
        reconcile(&client, &stored).await.unwrap();

        let wfs = client
            .list(&KeyPrefix::new(
                "argoproj.io",
                "workflows",
                Some("default".into()),
            ))
            .await
            .unwrap();
        assert_eq!(wfs.len(), 1);
        assert_eq!(
            wfs[0].pointer("/metadata/annotations/init-pro.io~1rootfs"),
            Some(&json!("/"))
        );
        assert_eq!(
            wfs[0].pointer("/metadata/annotations/custom.io~1trace"),
            Some(&json!("enabled"))
        );
        assert_eq!(wfs[0].pointer("/metadata/labels/team"), Some(&json!("ai")));

        // 2. Invalid timezone -> SubmissionError, zero children created.
        let bad = json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "CronWorkflow",
            "metadata": {"name": "bad-tz", "namespace": "default", "uid": "cwf-2"},
            "spec": {
                "schedules": ["* * * * *"],
                "timezone": "Mars/Olympus",
                "workflowSpec": {}
            }
        });
        let bad_key = Key::new("argoproj.io", "cronworkflows", "default", "bad-tz");
        client.create(&bad_key, bad).await.unwrap();
        let bad_stored = client.get(&bad_key).await.unwrap().unwrap();
        reconcile(&client, &bad_stored).await.unwrap();
        let after = client.get(&bad_key).await.unwrap().unwrap();
        assert_eq!(
            after.pointer("/status/conditions/0/type"),
            Some(&json!("SubmissionError"))
        );
        assert!(after
            .pointer("/status/conditions/0/message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Mars/Olympus"));
        let wfs_after = client
            .list(&KeyPrefix::new(
                "argoproj.io",
                "workflows",
                Some("default".into()),
            ))
            .await
            .unwrap();
        assert_eq!(
            wfs_after.len(),
            1,
            "bad timezone must not fire a child workflow"
        );
    }
}
