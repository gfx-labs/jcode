use super::*;

#[test]
fn permanent_telemetry_statuses_trip_the_process_breaker() {
    assert!(telemetry_status_is_permanent(400));
    assert!(telemetry_status_is_permanent(401));
    assert!(telemetry_status_is_permanent(404));
    assert!(!telemetry_status_is_permanent(408));
    assert!(!telemetry_status_is_permanent(425));
    assert!(!telemetry_status_is_permanent(429));
    assert!(!telemetry_status_is_permanent(500));
}

#[test]
fn background_delivery_queue_is_bounded() {
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let sender = spawn_background_worker(1, move |_| {
        let _ = started_tx.send(());
        let _ = release_rx.recv();
    })
    .expect("start test telemetry worker");

    sender
        .send(serde_json::json!({"event": "first"}))
        .expect("enqueue first payload");
    started_rx.recv().expect("worker started first payload");
    sender
        .try_send(serde_json::json!({"event": "second"}))
        .expect("bounded queue accepts one waiting payload");
    assert!(matches!(
        sender.try_send(serde_json::json!({"event": "third"})),
        Err(std::sync::mpsc::TrySendError::Full(_))
    ));

    release_tx.send(()).expect("release telemetry worker");
}

#[test]
fn telemetry_endpoint_uses_production_custom_domain() {
    let _guard = lock_test_env();
    let endpoints = reporting_endpoints().unwrap();
    assert_eq!(
        endpoints.event.as_str(),
        "https://telemetry.jcode.sh/v1/event"
    );
    assert_eq!(
        endpoints.transcript.as_str(),
        "https://telemetry.jcode.sh/v1/transcript"
    );
}

#[test]
fn explicit_base_url_overrides_both_streams_and_invalid_values_never_fall_back() {
    let _guard = lock_test_env();
    jcode_core::env::set_var("JCODE_TELEMETRY_BASE_URL", "http://127.0.0.1:8080/jcode/");
    let endpoints = reporting_endpoints().unwrap();
    assert_eq!(
        endpoints.event.as_str(),
        "http://127.0.0.1:8080/jcode/v1/event"
    );
    assert_eq!(
        endpoints.transcript.as_str(),
        "http://127.0.0.1:8080/jcode/v1/transcript"
    );
    for invalid in [
        "",
        "not-a-url",
        "ftp://localhost",
        "http://user:secret@localhost",
    ] {
        jcode_core::env::set_var("JCODE_TELEMETRY_BASE_URL", invalid);
        assert!(reporting_endpoints().is_err());
        assert!(!post_payload(
            serde_json::json!({}),
            Duration::from_millis(50)
        ));
        assert!(set_content_sharing_enabled(true));
        assert!(!post_transcript_payload(
            serde_json::json!({}),
            Duration::from_millis(50)
        ));
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_override_does_not_select_public_service() {
    use std::os::unix::ffi::OsStringExt;
    let _guard = lock_test_env();
    jcode_core::env::set_var("JCODE_TELEMETRY_BASE_URL", OsString::from_vec(vec![0xff]));
    assert!(reporting_endpoints().is_err());
}

#[test]
fn local_destination_does_not_bypass_consent_at_delivery_time() {
    let _guard = lock_test_env();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    jcode_core::env::set_var(
        "JCODE_TELEMETRY_BASE_URL",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    let timeout = Duration::from_millis(50);
    assert!(!post_transcript_payload(serde_json::json!({}), timeout));
    assert!(set_content_sharing_enabled(true));
    jcode_core::env::set_var("DO_NOT_TRACK", "1");
    assert!(!post_payload(serde_json::json!({}), timeout));
    assert!(!post_transcript_payload(serde_json::json!({}), timeout));
    jcode_core::env::remove_var("DO_NOT_TRACK");
    jcode_core::env::set_var("JCODE_NO_TELEMETRY", "1");
    assert!(!post_payload(serde_json::json!({}), timeout));
    assert!(!post_transcript_payload(serde_json::json!({}), timeout));
    jcode_core::env::remove_var("JCODE_NO_TELEMETRY");
    std::fs::write(opt_out_marker_path().unwrap(), "1").unwrap();
    assert!(!post_payload(serde_json::json!({}), timeout));
    assert!(!post_transcript_payload(serde_json::json!({}), timeout));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn transcript_upload_requires_separate_content_consent() {
    let _guard = lock_test_env();
    TEST_EMITTED_PAYLOADS.lock().unwrap().clear();

    assert!(!record_transcript(
        "provider",
        "model",
        SessionEndReason::NormalExit,
        serde_json::json!([{"role": "user", "content": "secret prompt"}]),
    ));
    assert!(TEST_EMITTED_PAYLOADS.lock().unwrap().is_empty());
}

#[test]
fn opted_in_transcript_payload_contains_full_structured_messages() {
    let _guard = lock_test_env();
    TEST_EMITTED_PAYLOADS.lock().unwrap().clear();
    assert!(set_content_sharing_enabled(true));
    let messages = serde_json::json!([
        {"role": "user", "content": [{"type": "text", "text": "secret prompt"}]},
        {"role": "assistant", "content": [{"type": "reasoning", "text": "private reasoning"}]}
    ]);

    assert!(record_transcript(
        "provider",
        "model",
        SessionEndReason::NormalExit,
        messages.clone(),
    ));
    let payloads = TEST_EMITTED_PAYLOADS.lock().unwrap();
    let payload = payloads.last().expect("transcript payload");
    assert_eq!(payload["event"], "transcript");
    assert_eq!(payload["consent_version"], 1);
    assert_eq!(payload["message_count"], 2);
    assert_eq!(payload["messages"], messages);
    assert!(uuid::Uuid::parse_str(payload["upload_id"].as_str().unwrap()).is_ok());
}

#[test]
fn test_opt_out_env_var() {
    let _guard = lock_test_env();
    jcode_core::env::set_var("JCODE_NO_TELEMETRY", "1");
    assert!(!is_enabled());
    jcode_core::env::remove_var("JCODE_NO_TELEMETRY");
}

#[test]
fn test_do_not_track() {
    let _guard = lock_test_env();
    jcode_core::env::set_var("DO_NOT_TRACK", "1");
    assert!(!is_enabled());
    jcode_core::env::remove_var("DO_NOT_TRACK");
}

#[test]
fn false_opt_out_values_keep_telemetry_enabled() {
    let _guard = lock_test_env();
    for value in ["", "0", "false", "no", "off"] {
        jcode_core::env::set_var("JCODE_NO_TELEMETRY", value);
        jcode_core::env::set_var("DO_NOT_TRACK", value);
        assert!(is_enabled(), "{value:?} should not opt out");
    }
}

#[test]
fn in_app_opt_out_emits_once_then_stops_telemetry() {
    let _guard = lock_test_env();
    TEST_EMITTED_PAYLOADS.lock().unwrap().clear();

    assert!(set_usage_telemetry_enabled(false));
    assert!(!is_enabled());
    assert!(set_usage_telemetry_enabled(false));

    let payloads = TEST_EMITTED_PAYLOADS.lock().unwrap();
    let opt_outs = payloads
        .iter()
        .filter(|payload| payload["event"] == "telemetry_opt_out")
        .collect::<Vec<_>>();
    assert_eq!(opt_outs.len(), 1);
    assert_eq!(opt_outs[0]["step"], "telemetry_settings");
}
