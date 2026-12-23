#![cfg(unix)]

mod support;

use std::time::{Duration, Instant};

use hiroute_control_protocol::v1::{ReportUsageBatchRequest, SyncConfigRequest};
use support::{ApiFixture, Harness, SLOW_DELAY, call, instance, wait_for};
use tonic::{Code, Request};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_tls_rpcs_review_every_call_and_reject_without_business_effects() {
    let api = ApiFixture::start().await;
    let mut harness = Harness::start(&api, Duration::from_secs(1)).await;

    for report in [false, true] {
        let rpc = if report {
            "ReportUsageBatch"
        } else {
            "SyncConfig"
        };
        let initial_effects = harness.effects.snapshot();
        let baseline = initial_effects.instance_updates;
        for (token, expected) in [
            ("invalid-issuer", Code::Unauthenticated),
            ("expired", Code::Unauthenticated),
            ("invalid-audience", Code::Unauthenticated),
            ("wrong-returned-audience", Code::Unauthenticated),
            ("wrong-sa", Code::PermissionDenied),
            ("missing-uid", Code::Unauthenticated),
            ("multiple-uids", Code::Unauthenticated),
            ("wrong-uid", Code::PermissionDenied),
            ("wrong-pod", Code::PermissionDenied),
            ("api-error", Code::Unavailable),
        ] {
            let reviewed = api.count(token).entered;
            let status = call(&mut harness.client, report, token, Some(instance()), None)
                .await
                .unwrap_err();
            assert_eq!(status.code(), expected, "{rpc} {token}");
            assert_eq!(
                harness.effects.snapshot(),
                initial_effects,
                "{rpc} {token} effects"
            );
            assert_eq!(harness.auth.in_flight(), 0);
            assert_eq!(api.count(token).entered, reviewed + 1);
            assert!(!status.message().contains("management-review-credential"));
            assert!(!status.message().contains(token));
            println!(
                "receipt rpc={rpc} case={token} code={:?} configuration_disclosures=0 instance_updates=0 accounting_writes=0 in_flight=0",
                status.code()
            );
        }
        for field in ["namespace", "service_account", "pod_name", "pod_uid"] {
            let mut claimed = instance();
            match field {
                "namespace" => claimed.namespace = "other".into(),
                "service_account" => claimed.service_account = "other".into(),
                "pod_name" => claimed.pod_name = "other".into(),
                "pod_uid" => claimed.pod_uid = "other".into(),
                _ => unreachable!(),
            }
            let status = call(&mut harness.client, report, "valid", Some(claimed), None)
                .await
                .unwrap_err();
            assert_eq!(
                status.code(),
                Code::PermissionDenied,
                "{rpc} claimed {field}"
            );
            assert_eq!(harness.effects.count(), baseline);
            println!(
                "receipt rpc={rpc} case=claimed-{field} code={:?} business_effects=0",
                status.code()
            );
        }
        let status = call(&mut harness.client, report, "valid", None, None)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated);
        assert_eq!(harness.effects.count(), baseline);

        let status = if report {
            harness
                .client
                .report_usage_batch(Request::new(ReportUsageBatchRequest {
                    instance: Some(instance()),
                    ..Default::default()
                }))
                .await
                .err()
                .unwrap()
        } else {
            harness
                .client
                .sync_config(Request::new(SyncConfigRequest {
                    instance: Some(instance()),
                    ..Default::default()
                }))
                .await
                .err()
                .unwrap()
        };
        assert_eq!(status.code(), Code::Unauthenticated);
        assert_eq!(harness.effects.count(), baseline);

        let reviewed = api.count("valid").entered;
        assert_eq!(harness.effects.snapshot(), initial_effects);
        for _ in 0..2 {
            call(&mut harness.client, report, "valid", Some(instance()), None)
                .await
                .unwrap();
        }
        assert_eq!(api.count("valid").entered, reviewed + 2);
        let after = harness.effects.snapshot();
        assert_eq!(after.instance_updates, baseline + 2);
        assert_eq!(
            after.configuration_reads,
            initial_effects.configuration_reads + if report { 0 } else { 2 }
        );
        assert_eq!(
            after.accounting_writes,
            initial_effects.accounting_writes + if report { 2 } else { 0 }
        );
        println!("side_effect_query rpc={rpc} before={initial_effects:?} after={after:?}");
        println!(
            "receipt rpc={rpc} case=valid repeated_calls=2 token_reviews=2 business_dispatches=2"
        );
    }

    api.rotate_management_credential();
    for report in [false, true] {
        call(&mut harness.client, report, "valid", Some(instance()), None)
            .await
            .unwrap();
    }
    println!("receipt case=management-token-rotation both_rpcs=success");

    api.stop();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let baseline = harness.effects.count();
    for report in [false, true] {
        let status = call(&mut harness.client, report, "valid", Some(instance()), None)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(harness.effects.count(), baseline);
        println!(
            "receipt report={report} case=api-unreachable code={:?} business_effects=0",
            status.code()
        );
    }
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apiserver_timeout_releases_in_flight_and_late_results_have_no_effect() {
    let api = ApiFixture::start().await;
    let mut harness = Harness::start(&api, Duration::from_millis(120)).await;
    for report in [false, true] {
        let baseline = harness.effects.count();
        let started = Instant::now();
        let status = call(
            &mut harness.client,
            report,
            "slow-configured",
            Some(instance()),
            None,
        )
        .await
        .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert!(elapsed >= Duration::from_millis(90), "{elapsed:?}");
        assert!(elapsed < SLOW_DELAY, "{elapsed:?}");
        wait_for(|| harness.auth.in_flight() == 0).await;
        assert_eq!(harness.effects.count(), baseline);
        call(&mut harness.client, report, "valid", Some(instance()), None)
            .await
            .unwrap();
        assert_eq!(harness.effects.count(), baseline + 1);
        tokio::time::sleep(SLOW_DELAY).await;
        assert_eq!(harness.effects.count(), baseline + 1);
        println!(
            "receipt report={report} case=apiserver-slow wait_ms={} configured_limit_ms=120 in_flight=0 late_business_effects=0 subsequent_valid=success api_cancelled={}",
            elapsed.as_millis(),
            api.count("slow-configured").cancelled
        );
    }
    assert_eq!(api.count("slow-configured").entered, 2);
    assert_eq!(api.count("slow-configured").cancelled, 2);
    assert_eq!(api.count("slow-configured").finished, 0);

    let baseline = harness.effects.count();
    let status = call(
        &mut harness.client,
        false,
        "slow-late",
        Some(instance()),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::DeadlineExceeded);
    wait_for(|| harness.auth.in_flight() == 0).await;
    wait_for(|| api.count("slow-late").finished == 1).await;
    assert_eq!(harness.effects.count(), baseline);
    call(&mut harness.client, false, "valid", Some(instance()), None)
        .await
        .unwrap();
    println!(
        "receipt case=late-grant attempted_grants=1 business_effects=0 in_flight=0 subsequent_valid=success"
    );
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_deadline_and_caller_cancel_release_review_and_allow_follow_up() {
    let api = ApiFixture::start().await;
    let mut harness = Harness::start(&api, Duration::from_secs(2)).await;
    for report in [false, true] {
        let baseline = harness.effects.count();
        let started = Instant::now();
        let status = call(
            &mut harness.client,
            report,
            "slow-deadline",
            Some(instance()),
            Some(Duration::from_millis(70)),
        )
        .await
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(
            status.code(),
            Code::DeadlineExceeded | Code::Cancelled
        ));
        assert!(elapsed < SLOW_DELAY, "{elapsed:?}");
        wait_for(|| harness.auth.in_flight() == 0).await;
        assert_eq!(harness.effects.count(), baseline);
        call(&mut harness.client, report, "valid", Some(instance()), None)
            .await
            .unwrap();
        assert_eq!(harness.effects.count(), baseline + 1);
        println!(
            "receipt report={report} case=inbound-deadline wait_ms={} inbound_limit_ms=70 configured_limit_ms=2000 in_flight=0 business_effects=0 subsequent_valid=success",
            elapsed.as_millis()
        );

        let baseline = harness.effects.count();
        let previous = api.count("slow-cancel").entered;
        let mut client = harness.client.clone();
        let pending = tokio::spawn(async move {
            call(&mut client, report, "slow-cancel", Some(instance()), None).await
        });
        wait_for(|| api.count("slow-cancel").entered == previous + 1).await;
        assert_eq!(harness.auth.in_flight(), 1);
        let started = Instant::now();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        wait_for(|| harness.auth.in_flight() == 0).await;
        let elapsed = started.elapsed();
        assert!(elapsed < SLOW_DELAY, "{elapsed:?}");
        assert_eq!(harness.effects.count(), baseline);
        call(&mut harness.client, report, "valid", Some(instance()), None)
            .await
            .unwrap();
        assert_eq!(harness.effects.count(), baseline + 1);
        tokio::time::sleep(SLOW_DELAY).await;
        assert_eq!(harness.effects.count(), baseline + 1);
        println!(
            "receipt report={report} case=caller-cancel drain_ms={} in_flight=0 late_business_effects=0 subsequent_valid=success",
            elapsed.as_millis()
        );
    }
    for token in ["slow-deadline", "slow-cancel"] {
        wait_for(|| api.count(token).cancelled == 2).await;
        assert_eq!(api.count(token).entered, 2);
        assert_eq!(api.count(token).finished, 0);
    }
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn positive_review_cache_reuses_pod_identity_but_not_denials_or_changed_scope() {
    let api = ApiFixture::start().await;
    let mut harness = Harness::start_with_cache(
        &api,
        hiroute_management_rpc::KubeReviewCacheConfig {
            bearer_refresh_ms: 0,
            ..Default::default()
        },
    )
    .await;
    call(&mut harness.client, false, "valid", Some(instance()), None)
        .await
        .unwrap();
    call(&mut harness.client, true, "valid", Some(instance()), None)
        .await
        .unwrap();
    assert_eq!(api.count("valid").entered, 1);
    let mut changed = instance();
    changed.process_epoch = "next-process".into();
    call(&mut harness.client, false, "valid", Some(changed), None)
        .await
        .unwrap();
    assert_eq!(api.count("valid").entered, 1);
    for _ in 0..2 {
        let mut changed = instance();
        changed.pod_uid = "other-uid".into();
        assert_eq!(
            call(&mut harness.client, false, "valid", Some(changed), None)
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            call(
                &mut harness.client,
                false,
                "expired",
                Some(instance()),
                None
            )
            .await
            .unwrap_err()
            .code(),
            Code::Unauthenticated
        );
    }
    assert_eq!(api.count("valid").entered, 3);
    assert_eq!(api.count("expired").entered, 2);
    let effects = harness.effects.count();
    assert!(matches!(
        call(
            &mut harness.client,
            false,
            "valid",
            Some(instance()),
            Some(Duration::ZERO)
        )
        .await
        .unwrap_err()
        .code(),
        Code::DeadlineExceeded | Code::Cancelled
    ));
    assert_eq!(harness.effects.count(), effects);
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_same_identity_reviews_share_one_call_without_occupying_other_permits() {
    let api = ApiFixture::start().await;
    let gate = api.hold("flight-valid");
    let mut harness = Harness::start_with_cache_and_capacity(
        &api,
        hiroute_management_rpc::KubeReviewCacheConfig {
            positive_ttl_ms: 500,
            ..Default::default()
        },
        2,
    )
    .await;
    gate.add_permits(1);
    call(
        &mut harness.client,
        false,
        "flight-valid",
        Some(instance()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(api.count("flight-valid").entered, 1);
    tokio::time::sleep(Duration::from_millis(550)).await;

    let mut calls = Vec::new();
    for index in 0..16 {
        let mut client = harness.client.clone();
        calls.push(tokio::spawn(async move {
            call(
                &mut client,
                index % 2 == 0,
                "flight-valid",
                Some(instance()),
                None,
            )
            .await
        }));
    }
    wait_for(|| api.count("flight-valid").entered >= 2).await;
    // The response gate keeps the review pending while the other HTTP/2
    // streams reach authentication. No API response races the assertions.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(api.count("flight-valid").entered, 2);
    assert_eq!(harness.auth.in_flight(), 1);
    tokio::time::timeout(
        Duration::from_millis(500),
        call(&mut harness.client, false, "valid", Some(instance()), None),
    )
    .await
    .expect("a different token can use the other review permit")
    .unwrap();
    assert_eq!(api.count("valid").entered, 1);
    assert_eq!(api.count("flight-valid").finished, 1);
    gate.add_permits(16);
    for pending in calls {
        pending.await.unwrap().unwrap();
    }
    assert_eq!(api.count("flight-valid").entered, 2);
    assert_eq!(api.count("flight-valid").finished, 2);
    assert_eq!(harness.auth.in_flight(), 0);
    let effects = harness.effects.snapshot();
    assert_eq!(effects.instance_updates, 18);
    assert_eq!(effects.configuration_reads, 10);
    assert_eq!(effects.accounting_writes, 8);
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_rejections_share_the_current_review_and_later_calls_review_again() {
    for (token, expected) in [
        ("flight-denied", Code::Unauthenticated),
        ("flight-unavailable", Code::Unavailable),
    ] {
        let api = ApiFixture::start().await;
        let gate = api.hold(token);
        let mut harness = Harness::start_with_cache_and_capacity(
            &api,
            hiroute_management_rpc::KubeReviewCacheConfig::default(),
            2,
        )
        .await;
        let mut calls = Vec::new();
        for index in 0..12 {
            let mut client = harness.client.clone();
            calls.push(tokio::spawn(async move {
                call(&mut client, index % 2 == 0, token, Some(instance()), None).await
            }));
        }
        wait_for(|| api.count(token).entered >= 1).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(api.count(token).entered, 1, "{token}");
        assert_eq!(harness.auth.in_flight(), 1);
        call(&mut harness.client, false, "valid", Some(instance()), None)
            .await
            .unwrap();
        gate.add_permits(12);
        for pending in calls {
            assert_eq!(
                pending.await.unwrap().unwrap_err().code(),
                expected,
                "{token}"
            );
        }
        assert_eq!(api.count(token).entered, 1, "{token}");
        assert_eq!(harness.effects.count(), 1);
        let status = call(&mut harness.client, false, token, Some(instance()), None)
            .await
            .unwrap_err();
        assert_eq!(status.code(), expected);
        assert_eq!(api.count(token).entered, 2, "failures must not be cached");
        assert_eq!(harness.effects.count(), 1);
        assert_eq!(harness.auth.in_flight(), 0);
        harness.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabling_positive_cache_keeps_concurrent_per_call_reviews() {
    let api = ApiFixture::start().await;
    let gate = api.hold("flight-valid");
    let harness = Harness::start_with_cache_and_capacity(
        &api,
        hiroute_management_rpc::KubeReviewCacheConfig {
            positive_ttl_ms: 0,
            ..Default::default()
        },
        4,
    )
    .await;
    let mut calls = Vec::new();
    for index in 0..8 {
        let mut client = harness.client.clone();
        calls.push(tokio::spawn(async move {
            call(
                &mut client,
                index % 2 == 0,
                "flight-valid",
                Some(instance()),
                None,
            )
            .await
        }));
    }
    wait_for(|| api.count("flight-valid").entered == 4).await;
    assert_eq!(harness.auth.in_flight(), 4);
    gate.add_permits(8);
    for pending in calls {
        pending.await.unwrap().unwrap();
    }
    assert_eq!(api.count("flight-valid").entered, 8);
    assert_eq!(harness.effects.count(), 8);
    assert_eq!(harness.auth.in_flight(), 0);
    harness.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_rpc_deadline_does_not_cancel_the_shared_review() {
    let api = ApiFixture::start().await;
    let gate = api.hold("flight-valid");
    let mut harness = Harness::start_with_cache_and_capacity(
        &api,
        hiroute_management_rpc::KubeReviewCacheConfig::default(),
        2,
    )
    .await;
    let mut client = harness.client.clone();
    let leader = tokio::spawn(async move {
        call(&mut client, false, "flight-valid", Some(instance()), None).await
    });
    wait_for(|| api.count("flight-valid").entered == 1).await;
    let status = call(
        &mut harness.client,
        true,
        "flight-valid",
        Some(instance()),
        Some(Duration::from_millis(60)),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        status.code(),
        Code::DeadlineExceeded | Code::Cancelled
    ));
    assert_eq!(api.count("flight-valid").entered, 1);
    assert_eq!(api.count("flight-valid").cancelled, 0);
    assert_eq!(harness.auth.in_flight(), 1);
    assert_eq!(harness.effects.count(), 0);
    gate.add_permits(1);
    leader.await.unwrap().unwrap();
    assert_eq!(harness.effects.count(), 1);
    assert_eq!(api.count("flight-valid").entered, 1);
    assert_eq!(harness.auth.in_flight(), 0);
    harness.finish().await;
}
