//! What a trace holds, and what it must not.

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use opentelemetry::trace::SpanId;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use tower::ServiceExt;

/// In its own file, and so its own process: the tracer is global.
#[tokio::test(flavor = "multi_thread")]
async fn requests_become_traces_without_job_ids() {
    let spans = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(spans.clone())
        .build();
    opentelemetry::global::set_tracer_provider(provider);
    let web = std::env::temp_dir().join(format!("sheetsolver-telemetry-{}", std::process::id()));
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("index.html"), "<!doctype html>").unwrap();
    let app = api::router(&api::Config {
        web_dir: Some(web.clone()),
        client_ip_header: Some(header::HeaderName::from_static("cf-connecting-ip")),
        // Small, so that debug builds are fast.
        queue_size: 64,
        ..api::Config::default()
    });
    let send = |method: &str, uri: &str, body: &str| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("cf-connecting-ip", "203.0.113.5")
            .header(
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )
            .body(Body::from(body.to_owned()))
            .unwrap();
        app.clone().oneshot(request)
    };

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../data/instances/tests__bin_packing_3nvo.json"
    );
    let instance: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let job = serde_json::json!({ "instance": instance, "time_limit": 1 }).to_string();
    let response = send("POST", "/jobs", &job).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let id = body["id"].as_str().unwrap().to_owned();
    send("GET", &format!("/jobs/{id}"), "").await.unwrap();
    // The UI's own page is not worth a trace; a file that isn't there is.
    assert_eq!(send("GET", "/", "").await.unwrap().status(), 200);
    assert_eq!(send("GET", "/x.php?x=1", "").await.unwrap().status(), 404);
    for _ in 0..100 {
        if spans.get_finished_spans().unwrap().len() == 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    std::fs::remove_dir_all(web).unwrap();
    let found = spans.get_finished_spans().unwrap();
    assert_eq!(found.len(), 4, "{found:?}");
    let all = format!("{found:?}");
    assert!(!all.contains(&id), "the job's id is in a span");
    assert!(
        !all.contains("0af7651916cd43dd8448eb211c80319c"),
        "took the caller's trace id"
    );
    assert!(all.contains("203.0.113.5") && all.contains("/x.php"));
    let find = |name: &str| {
        found
            .iter()
            .find(|span| span.name == name)
            .unwrap_or_else(|| panic!("no span {name}: {all}"))
    };
    let submitted = find("POST /jobs");
    assert_eq!(submitted.parent_span_id, SpanId::INVALID);
    assert_eq!(
        find("solve").parent_span_id,
        submitted.span_context.span_id()
    );
    find("GET /jobs/{id}");
    find("GET");
}
