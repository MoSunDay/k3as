//! Pure planner cases for the bounded terminal-Build history (T8.3, Q56):
//! newest-N retention, active protection, chronological/deterministic
//! ordering, the name-order storm guard and the R1 current-tag protection
//! (`protected`: inside/outside the newest-N, identity, Failed hold).

use serde_json::{json, Value};

use crate::controllers::pipeline::plan::{history_key, latest_build_for_tag};
use crate::controllers::pipeline::BUILD_HISTORY_RETENTION;
use crate::object::name;

use super::super::{is_protected, retention_plan};
use super::{build, names, refs};

// ===================== pure planner =====================

#[test]
fn plan_keeps_the_newest_n_terminal_builds() {
    // Names run BACKWARDS in time (the real `<pipeline>-<tag>-<rand5>`
    // name is no time order): only the storage revision (wire string, Q10)
    // sequences them.
    let builds: Vec<Value> = (0..12)
        .map(|i| {
            let mut b = build(&format!("web-{:02}", 11 - i), "Succeeded");
            b["metadata"]["resourceVersion"] = json!((i + 1).to_string());
            b
        })
        .collect();
    let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None);
    assert_eq!(names(&plan), vec!["web-11", "web-10"]);
    // Exactly N stays: nothing else is named.
    assert_eq!(plan.len(), builds.len() - BUILD_HISTORY_RETENTION);
}

#[test]
fn plan_never_deletes_active_builds_even_when_they_sort_oldest() {
    let builds = vec![
        build("web-00-active", "Pending"),
        build("web-01-active", "Publishing"),
        build("web-02", "Succeeded"),
        build("web-03", "Failed"),
        build("web-04", "Building"),
    ];
    let plan = retention_plan(&refs(&builds), 1, None);
    // Only the two terminal builds compete; the single retained slot goes
    // to the newest terminal one. Every active build is absent.
    assert_eq!(names(&plan), vec!["web-02"]);
}

#[test]
fn plan_orders_by_timestamp_then_revision_then_name() {
    // The timestamp (once the apiserver stamps it) wins over both.
    let mut old = build("z-old", "Succeeded");
    old["metadata"]["creationTimestamp"] = json!("2026-01-01T00:00:00Z");
    old["metadata"]["resourceVersion"] = json!("99");
    let mut new = build("a-new", "Succeeded");
    new["metadata"]["creationTimestamp"] = json!("2026-01-02T00:00:00Z");
    new["metadata"]["resourceVersion"] = json!("1");
    let plan = retention_plan(&refs(&[new, old]), 1, None);
    assert_eq!(names(&plan), vec!["z-old"]);

    // No timestamp: the numeric revision wins over the name -- 9 is older
    // than 10 even though "10" < "9" as text, and "a-*" < "z-*".
    let mut rv9 = build("a-name", "Succeeded");
    rv9["metadata"]["resourceVersion"] = json!("9");
    let mut rv10 = build("z-name", "Succeeded");
    rv10["metadata"]["resourceVersion"] = json!("10");
    assert!(history_key(&rv9) < history_key(&rv10));
    let plan = retention_plan(&refs(&[rv10, rv9]), 1, None);
    assert_eq!(names(&plan), vec!["a-name"]);
    assert_eq!(plan[0].namespace, "default");

    // Same revision (synthetic objects, fake clients without revisions):
    // the name breaks the tie deterministically.
    let mut b = build("b", "Succeeded");
    b["metadata"]["resourceVersion"] = json!("5");
    let mut a = build("a", "Succeeded");
    a["metadata"]["resourceVersion"] = json!("5");
    let plan = retention_plan(&refs(&[b, a]), 1, None);
    assert_eq!(names(&plan), vec!["a"]);

    // A non-numeric revision still orders deterministically (raw string).
    let mut x = build("same", "Succeeded");
    x["metadata"]["resourceVersion"] = json!("alpha");
    let mut y = build("same", "Succeeded");
    y["metadata"]["resourceVersion"] = json!("beta");
    assert!(history_key(&x) < history_key(&y));
}

/// Storm guard. The pipeline flipped back to tag `dev` after ten `prod`
/// children: `web-dev-*` sorts BELOW every `web-prod-*`, so a NAME order
/// would evict the current tag's child on every pass -- `latest_build_for_tag`
/// would then find nothing and mint a new Build per resync (docker build +
/// push + promote storm, the hazard `plan::latest_build_for_tag` documents).
/// The revision order keeps the child: it is the newest. (That suffices only
/// while the current tag's child is INSIDE the newest-N; the flip back to a
/// child that already fell out of it is the R1 case below.)
#[test]
fn plan_never_evicts_the_newest_child_for_its_name() {
    let mut builds: Vec<Value> = (0..10)
        .map(|i| {
            let mut b = build(&format!("web-prod-r{i:02}"), "Succeeded");
            b["spec"]["image"]["tag"] = json!("prod");
            b["metadata"]["resourceVersion"] = json!((i + 1).to_string());
            b
        })
        .collect();
    let mut dev = build("web-dev-r00", "Succeeded");
    dev["spec"]["image"]["tag"] = json!("dev");
    dev["metadata"]["resourceVersion"] = json!("11");
    builds.push(dev);
    let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None);
    assert_eq!(
        names(&plan),
        vec!["web-prod-r00"],
        "the oldest child goes, not the newest"
    );

    // Converged after that single deletion, and the dev child is still the
    // promote path's "latest for tag" -- no rebuild is minted.
    let remaining: Vec<Value> = builds
        .iter()
        .filter(|b| name(b) != Some("web-prod-r00"))
        .cloned()
        .collect();
    let refs_left = refs(&remaining);
    assert!(retention_plan(&refs_left, BUILD_HISTORY_RETENTION, None).is_empty());
    assert_eq!(
        latest_build_for_tag(&refs_left, "dev").and_then(name),
        Some("web-dev-r00")
    );

    // Soak shape (scripts/soak-e2e.sh: tag `b$ITERS`, bump every 15
    // iterations, random suffix): at EVERY prefix length the newest child
    // stays out of the plan and exactly len-N go. (A name order would
    // instead pin the lexically largest -- ancient -- `b9x`/`b76` children
    // forever while the real history is reclaimed.)
    let soak: Vec<Value> = (0..40)
        .map(|k| {
            let mut b = build(&format!("sp-b{}-r{k}", 1 + 15 * k), "Succeeded");
            b["spec"]["image"]["tag"] = json!(format!("b{}", 1 + 15 * k));
            b["metadata"]["resourceVersion"] = json!((k + 1).to_string());
            b
        })
        .collect();
    for len in BUILD_HISTORY_RETENTION + 1..=soak.len() {
        let prefix = refs(&soak[..len]);
        let plan = retention_plan(&prefix, BUILD_HISTORY_RETENTION, None);
        let newest = name(&soak[len - 1]).unwrap();
        assert!(
            !names(&plan).contains(&newest),
            "prefix {len}: newest child {newest} evicted for {:?}",
            names(&plan)
        );
        assert_eq!(plan.len(), len - BUILD_HISTORY_RETENTION);
    }
}

#[test]
fn latest_build_and_retention_agree_on_the_revision_newest() {
    // Review fix: `latest_build_for_tag` and `retention_plan` share
    // `history_key`. Same tag, same creationTimestamp, name AND raw
    // revision string ordered against the true creation order: the numeric
    // resourceVersion selects the newest for BOTH decisions.
    let mut older = build("web-dev-zzzzz", "Succeeded");
    older["spec"]["image"]["tag"] = json!("dev");
    older["metadata"]["creationTimestamp"] = json!("2026-01-01T00:00:00Z");
    older["metadata"]["resourceVersion"] = json!("7");
    let mut newer = build("web-dev-aaaaa", "Succeeded");
    newer["spec"]["image"]["tag"] = json!("dev");
    newer["metadata"]["creationTimestamp"] = json!("2026-01-01T00:00:00Z");
    newer["metadata"]["resourceVersion"] = json!("12");
    assert!(history_key(&older) < history_key(&newer));

    // Promote path: the numeric revision wins over the random name.
    let builds = vec![older, newer.clone()];
    assert_eq!(
        latest_build_for_tag(&refs(&builds), "dev").and_then(name),
        Some("web-dev-aaaaa")
    );

    // Retention agrees ON THE ORDER: it names exactly the older same-tag
    // Build (no evict-the-current-tag storm) -- valid here because the
    // selected Build is inside the newest-N. When it is not, only the
    // reconcile's `protected` argument saves it (R1 cases below).
    let plan = retention_plan(&refs(&builds), 1, None);
    assert_eq!(names(&plan), vec!["web-dev-zzzzz"]);

    // After the sweep the surviving child is still the promote path's
    // "latest for tag".
    let remaining = vec![newer];
    assert!(retention_plan(&refs(&remaining), 1, None).is_empty());
    assert_eq!(
        latest_build_for_tag(&refs(&remaining), "dev").and_then(name),
        Some("web-dev-aaaaa")
    );
}

#[test]
fn plan_is_empty_for_short_histories_and_drops_all_at_zero_retention() {
    assert!(retention_plan(&[], BUILD_HISTORY_RETENTION, None).is_empty());
    let builds: Vec<Value> = (0..BUILD_HISTORY_RETENTION)
        .map(|i| build(&format!("web-{i:02}"), "Failed"))
        .collect();
    assert!(retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None).is_empty());
    // retain = 0 is a valid (if aggressive) policy: every terminal build goes.
    let plan = retention_plan(&refs(&builds), 0, None);
    assert_eq!(plan.len(), BUILD_HISTORY_RETENTION);
    // A malformed object without a name or namespace is never a candidate.
    let mut nameless = build("", "Succeeded");
    nameless["metadata"] = json!({});
    let mut nsless = build("nsless", "Succeeded");
    nsless["metadata"] = json!({"name": "nsless"});
    assert!(retention_plan(&[&nameless, &nsless], 0, None).is_empty());
}

// ===================== R1: current-tag protection =====================

/// Backlog shape of review blocker R1: one OLD `dev` child (the tag being
/// flipped back to) plus 12 newer `prod` children, all terminal, storage
/// revisions in creation order. The plain newest-10 plan names the dev
/// child first.
fn flip_back_history(dev_phase: &str) -> Vec<Value> {
    let mut dev = build("web-dev-r00", dev_phase);
    dev["spec"]["image"]["tag"] = json!("dev");
    dev["metadata"]["resourceVersion"] = json!("1");
    let mut builds = vec![dev];
    for i in 0..12 {
        let mut b = build(&format!("web-prod-r{i:02}"), "Succeeded");
        b["spec"]["image"]["tag"] = json!("prod");
        b["metadata"]["resourceVersion"] = json!((i + 2).to_string());
        builds.push(b);
    }
    builds
}

fn plan_names(plan: &[storage::Key]) -> Vec<String> {
    plan.iter().map(|k| k.name.clone()).collect()
}

#[test]
fn protected_inside_the_newest_n_leaves_the_plan_unchanged() {
    let builds = flip_back_history("Succeeded");
    let plain = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None);
    assert_eq!(
        names(&plain),
        vec!["web-dev-r00", "web-prod-r00", "web-prod-r01"]
    );
    // The newest child (prod-r11) and any child inside the newest 10
    // (prod-r05 is the 7th newest) are "protected" in name only: the plan
    // is identical to the plain one, nothing extra is kept.
    for idx in [1 + 11, 1 + 5] {
        let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, Some(&builds[idx]));
        assert_eq!(names(&plan), names(&plain), "protected idx {idx}");
    }
}

#[test]
fn protected_outside_the_newest_n_is_spared_and_the_bound_is_retain_plus_one() {
    let builds = flip_back_history("Succeeded");
    // Unprotected control: the plain plan reclaims the old dev child first.
    let plain = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None);
    assert_eq!(
        names(&plain),
        vec!["web-dev-r00", "web-prod-r00", "web-prod-r01"]
    );

    // Protected: ONLY the dev child leaves the plan -- the two oldest prod
    // children still go, so the newest 10 are all kept.
    let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, Some(&builds[0]));
    assert_eq!(names(&plan), vec!["web-prod-r00", "web-prod-r01"]);
    let gone = plan_names(&plan);
    let survivors: Vec<&Value> = builds
        .iter()
        .filter(|b| !gone.iter().any(|n| Some(n.as_str()) == name(b)))
        .collect();
    // Exactly the newest 10 plus the one protected child: bounded at N + 1.
    assert_eq!(survivors.len(), BUILD_HISTORY_RETENTION + 1);
    assert_eq!(name(survivors[0]), Some("web-dev-r00"));
    assert_eq!(
        latest_build_for_tag(&survivors, "dev").and_then(name),
        Some("web-dev-r00"),
        "the promote path still finds the current tag's Build"
    );

    // A protected child in the MIDDLE of the stale prefix (15 children ->
    // 5 stale, the 4th oldest protected) still names exactly stale - 1.
    let mut long = flip_back_history("Succeeded");
    for i in 12..14 {
        let mut b = build(&format!("web-prod-r{i:02}"), "Succeeded");
        b["spec"]["image"]["tag"] = json!("prod");
        b["metadata"]["resourceVersion"] = json!((i + 2).to_string());
        long.push(b);
    }
    let plan = retention_plan(&refs(&long), BUILD_HISTORY_RETENTION, Some(&long[3]));
    assert_eq!(
        names(&plan),
        vec![
            "web-dev-r00",
            "web-prod-r00",
            "web-prod-r01",
            "web-prod-r03"
        ]
    );

    // retain = 0 is still a valid policy: everything but the protected goes.
    let plan = retention_plan(&refs(&builds), 0, Some(&builds[0]));
    assert_eq!(plan.len(), builds.len() - 1);
    assert!(!names(&plan).contains(&"web-dev-r00"));
}

#[test]
fn protected_is_matched_by_namespace_name_and_uid() {
    let builds = flip_back_history("Succeeded");
    let dev = &builds[0];
    // Same name in ANOTHER namespace is a different object: never spared.
    let mut other_ns = dev.clone();
    other_ns["metadata"]["namespace"] = json!("team-b");
    assert!(!is_protected(dev, Some(&other_ns)));
    let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, Some(&other_ns));
    assert_eq!(
        names(&plan),
        vec!["web-dev-r00", "web-prod-r00", "web-prod-r01"],
        "a foreign object must not shield the same-named child"
    );
    // Same name in the same namespace: matched.
    assert!(is_protected(dev, Some(dev)));
    // Same namespace + name but both uids set and DIFFERENT: a recreated
    // Build under the same name is not the one the reconcile selected.
    let mut selected = dev.clone();
    selected["metadata"]["uid"] = json!("u-selected");
    let mut recreated = selected.clone();
    recreated["metadata"]["uid"] = json!("u-recreated");
    assert!(is_protected(&selected, Some(&selected)));
    assert!(!is_protected(&recreated, Some(&selected)));
    let mut stored = builds.clone();
    stored[0] = recreated;
    assert_eq!(
        names(&retention_plan(
            &refs(&stored),
            BUILD_HISTORY_RETENTION,
            Some(&selected)
        )),
        vec!["web-dev-r00", "web-prod-r00", "web-prod-r01"],
        "a recreated same-named child is not shielded"
    );
    // A uid on ONE side only (synthetic objects, fake clients): namespace +
    // name decide.
    assert!(is_protected(dev, Some(&selected)));
    assert!(is_protected(&selected, Some(dev)));
    assert_eq!(
        names(&retention_plan(
            &refs(&builds),
            BUILD_HISTORY_RETENTION,
            Some(&selected)
        )),
        vec!["web-prod-r00", "web-prod-r01"],
        "uid-less stored child vs uid-bearing selection: the same Build"
    );
    // Nothing protected.
    assert!(!is_protected(dev, None));
}

#[test]
fn a_failed_current_tag_build_stays_protected_while_the_tag_is_pending() {
    // A Failed hold never advances observedTag, so EVERY pass protects the
    // current tag's Failed child while the spec stays on the tag.
    let mut builds = flip_back_history("Failed");
    let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, Some(&builds[0]));
    assert_eq!(names(&plan), vec!["web-prod-r00", "web-prod-r01"]);
    // Apply the plan (what the sweep does): the backlog is drained to the
    // newest 10 + the protected Failed child, and the child is still there.
    let gone = plan_names(&plan);
    builds.retain(|b| !gone.iter().any(|n| Some(n.as_str()) == name(b)));
    assert_eq!(builds.len(), BUILD_HISTORY_RETENTION + 1);
    assert_eq!(name(&builds[0]), Some("web-dev-r00"));
    // Repeated passes with the same protection are stable: nothing more is
    // named, so the hold never loses its Build (no rebuild loop).
    for _ in 0..3 {
        let plan = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, Some(&builds[0]));
        assert!(plan.is_empty(), "{:?}", names(&plan));
    }
    // The unprotected control (what a CONVERGED pass passes): the plain
    // newest-N plan reclaims the old child again -- the bound is not leaked.
    let plain = retention_plan(&refs(&builds), BUILD_HISTORY_RETENTION, None);
    assert_eq!(names(&plain), vec!["web-dev-r00"]);
}
