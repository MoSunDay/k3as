//! Unit tests for the PATCH optimistic-concurrency retry policy
//! (`patch_conflict.rs`, T1.2c follow-up): classification of merge/strategic/
//! JSON-Patch bodies, the explicit-RV "no replay" rule, the JSON-Patch RV
//! `test` assertion against the live revision, and the wire-type validation
//! that turns a non-string / malformed `metadata.resourceVersion` into a
//! `400 Invalid` instead of "no precondition".

use crate::patch_conflict::patch_precondition;

const MERGE: &str = "application/merge-patch+json";
const STRATEGIC: &str = "application/strategic-merge-patch+json";
const JSON: &str = "application/json-patch+json";
const APPLY: &str = "application/apply-patch+yaml";

#[test]
fn plain_merge_patch_is_retryable() {
    let p = patch_precondition(MERGE, br#"{"spec":{"replicas":3}}"#).unwrap();
    assert!(p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(7));
}

#[test]
fn strategic_merge_patch_is_retryable() {
    let p = patch_precondition(STRATEGIC, br#"{"data":{"b":"2"}}"#).unwrap();
    assert!(p.retries_on_conflict());
}

#[test]
fn merge_patch_with_rv_is_not_retryable() {
    let p = patch_precondition(
        MERGE,
        br#"{"metadata":{"resourceVersion":"9"},"data":{"a":"1"}}"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(9));
}

#[test]
fn zero_or_null_rv_means_no_precondition() {
    assert!(
        patch_precondition(MERGE, br#"{"metadata":{"resourceVersion":"0"}}"#)
            .unwrap()
            .retries_on_conflict()
    );
    assert!(
        patch_precondition(MERGE, br#"{"metadata":{"resourceVersion":null}}"#)
            .unwrap()
            .retries_on_conflict()
    );
    assert!(
        patch_precondition(MERGE, br#"{"metadata":{"resourceVersion":""}}"#)
            .unwrap()
            .retries_on_conflict()
    );
}

#[test]
fn non_string_rv_is_invalid_never_a_precondition() {
    let cases: &[&[u8]] = &[
        br#"{"metadata":{"resourceVersion":9}}"#,
        br#"{"metadata":{"resourceVersion":-1}}"#,
        br#"{"metadata":{"resourceVersion":1.5}}"#,
        br#"{"metadata":{"resourceVersion":true}}"#,
        br#"{"metadata":{"resourceVersion":[1]}}"#,
        br#"{"metadata":{"resourceVersion":{"x":1}}}"#,
    ];
    for patch in cases {
        assert!(
            patch_precondition(MERGE, patch).is_err(),
            "non-string RV must be 400 Invalid: {patch:?}"
        );
    }
}

#[test]
fn malformed_numeric_string_is_invalid() {
    let cases: &[&[u8]] = &[
        br#"{"metadata":{"resourceVersion":"abc"}}"#,
        br#"{"metadata":{"resourceVersion":"-1"}}"#,
        br#"{"metadata":{"resourceVersion":"1.5"}}"#,
    ];
    for patch in cases {
        assert!(
            patch_precondition(MERGE, patch).is_err(),
            "malformed RV string must be 400 Invalid: {patch:?}"
        );
    }
}

#[test]
fn json_patch_test_op_is_not_retryable() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":"9"}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(9));
    assert!(p.check_rv_test(9).is_ok());
    assert!(p.check_rv_test(8).is_err(), "stale test must fail");
}

#[test]
fn json_patch_test_op_with_non_string_rv_is_invalid() {
    let cases: &[&[u8]] = &[
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":9}]"#,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":true}]"#,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":null}]"#,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":"abc"}]"#,
    ];
    for patch in cases {
        assert!(
            patch_precondition(JSON, patch).is_err(),
            "non-string/malformed test RV must be 400 Invalid: {patch:?}"
        );
    }
}

#[test]
fn json_patch_test_op_with_zero_or_empty_is_an_explicit_failing_assertion() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":"0"}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(0));
    assert!(p.check_rv_test(7).is_err());

    let p = patch_precondition(
        JSON,
        br#"[{"op":"test","path":"/metadata/resourceVersion","value":""}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(7));
    assert!(p.check_rv_test(7).is_err());
}

#[test]
fn json_patch_without_rv_is_retryable() {
    let p = patch_precondition(JSON, br#"[{"op":"add","path":"/data/b","value":"2"}]"#).unwrap();
    assert!(p.retries_on_conflict());
}

#[test]
fn json_patch_remove_rv_is_no_precondition() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"remove","path":"/metadata/resourceVersion"}]"#,
    )
    .unwrap();
    assert!(p.retries_on_conflict());
}

#[test]
fn json_patch_copy_into_rv_is_explicit_but_unenforceable() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"copy","from":"/data/rv","path":"/metadata/resourceVersion"}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(7), "CAS keeps the read revision");
}

#[test]
fn json_patch_multiple_rv_ops_keep_the_cas_and_the_test() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"replace","path":"/metadata/resourceVersion","value":"4"},
             {"op":"test","path":"/metadata/resourceVersion","value":"4"}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(9), Some(4));
    assert!(p.check_rv_test(4).is_ok());
    assert!(p.check_rv_test(3).is_err());
}

#[test]
fn json_patch_whole_metadata_replace_carries_the_rv_precondition() {
    let p = patch_precondition(
        JSON,
        br#"[{"op":"replace","path":"/metadata","value":{"name":"x","resourceVersion":"9"}}]"#,
    )
    .unwrap();
    assert!(!p.retries_on_conflict());
    assert_eq!(p.cas_revision(7), Some(9));
}

#[test]
fn json_patch_whole_metadata_replace_with_invalid_rv_is_invalid() {
    assert!(patch_precondition(
        JSON,
        br#"[{"op":"replace","path":"/metadata","value":{"name":"x","resourceVersion":9}}]"#
    )
    .is_err());
}

#[test]
fn apply_patch_is_never_retryable() {
    assert!(!patch_precondition(APPLY, br#"{"spec":{"replicas":3}}"#)
        .unwrap()
        .retries_on_conflict());
}

#[test]
fn malformed_patch_is_classified_as_retryable_and_rejected_later() {
    assert!(patch_precondition(MERGE, b"{not json")
        .unwrap()
        .retries_on_conflict());
    assert!(patch_precondition(JSON, b"{not json")
        .unwrap()
        .retries_on_conflict());
}
