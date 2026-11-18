//! The OpenAPI document, Prometheus metrics, and request spans.

#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;

use mindmount_proto::wire::{
    COPY_SOURCE_HEADER, COPY_SOURCE_IF_MATCH_HEADER, MANIFEST_QUERY, NOT_STARTED_HEADER,
    TENANT_HEADER,
};
use std::sync::{Mutex, OnceLock};

use reqwest::Method;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

/// Every `/v1` path routed in `api::routes`.
const EXPECTED_PATHS: [&str; 23] = [
    "/v1/files/{path}",
    "/v1/stat",
    "/v1/list",
    "/v1/glob",
    "/v1/grep",
    "/v1/tree",
    "/v1/changes",
    "/v1/feed",
    "/v1/versions",
    "/v1/restore",
    "/v1/history/purge",
    "/v1/tenant/settings",
    "/v1/acl",
    "/v1/acl/readable-ids",
    "/v1/anchors",
    "/v1/links",
    "/v1/edit",
    "/v1/metadata",
    "/v1/move",
    "/v1/delete-folder",
    "/v1/batch",
    "/v1/read-batch",
    "/v1/lookup",
];

/// The method routes in `api::routes`: files GET/HEAD/PUT/DELETE/PATCH (5), settings GET/PUT (2),
/// acl GET/PUT/DELETE (3), anchors GET/PUT/DELETE (3), links POST/DELETE (2), and one each
/// for the other 18 paths.
const EXPECTED_OPERATIONS: usize = 33;

const OPENAPI_METHODS: [&str; 5] = ["get", "head", "put", "post", "delete"];
const OPENAPI_PATCH: &str = "patch";

async fn openapi_document(app: &common::TestApp) -> serde_json::Value {
    app.client
        .get(app.url("/v1/openapi.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn openapi_lists_every_operation() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let paths = document["paths"].as_object().unwrap();
    for path in EXPECTED_PATHS {
        assert!(paths.contains_key(path), "missing {path}");
    }
    assert_eq!(paths.len(), EXPECTED_PATHS.len(), "{:?}", paths.keys());
    let operations: usize = paths
        .values()
        .map(|ops| ops.as_object().unwrap().len())
        .sum();
    assert_eq!(operations, EXPECTED_OPERATIONS);
}

fn collect_refs(value: &serde_json::Value, refs: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(reference)) = map.get("$ref") {
                refs.push(reference.clone());
            }
            map.values().for_each(|child| collect_refs(child, refs));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|child| collect_refs(child, refs)),
        _ => {}
    }
}

#[tokio::test]
async fn openapi_is_version_3_1_and_every_schema_reference_resolves() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    assert!(
        document["openapi"].as_str().unwrap().starts_with("3.1"),
        "{}",
        document["openapi"]
    );
    let schemas = document["components"]["schemas"].as_object().unwrap();
    let mut refs = Vec::new();
    collect_refs(&document, &mut refs);
    assert!(!refs.is_empty());
    for reference in refs {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .unwrap_or_else(|| panic!("unexpected reference {reference}"));
        assert!(schemas.contains_key(name), "unresolved {reference}");
    }
}

/// Each documented operation reaches a handler: the router neither rejects the method (405)
/// nor falls through to its empty-bodied 404.
#[tokio::test]
async fn every_documented_operation_is_routed() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    for (path, operations) in document["paths"].as_object().unwrap() {
        let url_path = path.replace("{path}", "routed-check.md");
        for method in operations.as_object().unwrap().keys() {
            assert!(
                OPENAPI_METHODS.contains(&method.as_str()) || method == OPENAPI_PATCH,
                "{method} {path}"
            );
            let method = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
            let response = app
                .client
                .request(method.clone(), app.url(&url_path))
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            assert_ne!(status, 405, "{method} {path}");
            if status == 404 && method != Method::HEAD {
                let body = response.text().await.unwrap();
                assert!(!body.is_empty(), "{method} {path} fell through the router");
            }
        }
    }
}

const ALL_METHODS: [&str; 6] = ["GET", "HEAD", "PUT", "POST", "DELETE", "PATCH"];

/// Router to document: every path registered in `api::routes` is documented, and every
/// method a documented path answers is documented (axum serves HEAD with a GET handler).
#[tokio::test]
async fn every_routed_operation_is_documented() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let paths = document["paths"].as_object().unwrap();

    let routed: Vec<String> = common::route_blocks()
        .into_iter()
        .map(|route| route.path.replace("{*path}", "{path}"))
        .collect();
    assert_eq!(routed.len(), EXPECTED_PATHS.len(), "{routed:?}");
    for path in &routed {
        assert!(
            paths.contains_key(path),
            "{path} is routed but not documented"
        );
    }

    for (path, operations) in paths {
        let documented: Vec<String> = operations
            .as_object()
            .unwrap()
            .keys()
            .map(|method| method.to_uppercase())
            .collect();
        let url_path = path.replace("{path}", "routed-check.md");
        for method in ALL_METHODS {
            let served_by_get = method == "HEAD" && documented.iter().any(|m| m == "GET");
            if documented.iter().any(|m| m == method) || served_by_get {
                continue;
            }
            let response = app
                .client
                .request(
                    Method::from_bytes(method.as_bytes()).unwrap(),
                    app.url(&url_path),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                405,
                "{method} {path} is routed but not documented"
            );
        }
    }
}

#[tokio::test]
async fn metrics_count_requests_by_route() {
    let app = common::TestApp::spawn().await;
    app.root().put_text("/m.md", "x").await;
    let body = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("mindmount_http_requests_total"), "{body}");
    assert!(
        body.contains("mindmount_http_request_duration_seconds"),
        "{body}"
    );
    assert!(body.contains(r#"route="/v1/files/{*path}""#), "{body}");
    assert!(
        !body.contains(r#"route="/v1/files/m.md""#),
        "raw paths are never labels: {body}"
    );
}

/// Metrics are public, so a status must be counted as the caller saw it: a request blocked
/// by a hidden file counts as 404, never as the 409 that would reveal the file.
#[tokio::test]
async fn metrics_count_the_concealed_status() {
    let app = common::TestApp::spawn().await;
    app.root().put_text("/vault/s.md", "x").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    let response = app
        .user("alice")
        .request(Method::DELETE, "/v1/files/vault/s.md/x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);

    let body = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let file_deletes = |status: &str| {
        format!(
            r#"mindmount_http_requests_total{{method="DELETE",route="/v1/files/{{*path}}",status="{status}"}}"#
        )
    };
    assert!(body.contains(&file_deletes("404")), "{body}");
    assert!(!body.contains(&file_deletes("409")), "{body}");
}

#[tokio::test]
async fn metrics_and_openapi_carry_the_request_id() {
    let app = common::TestApp::spawn().await;
    for url in [app.metrics_url("/metrics"), app.url("/v1/openapi.json")] {
        let response = app.client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200, "{url}");
        assert!(response.headers().contains_key("x-request-id"), "{url}");
    }
}

/// `/metrics` is unauthenticated, so no request may add a label value of its own choosing:
/// an arbitrary method (answered 405, and counted) is labelled `other`.
#[tokio::test]
async fn metrics_label_unknown_methods_as_other() {
    let app = common::TestApp::spawn().await;
    let invented = Method::from_bytes(b"ZZZINVENTED").unwrap();
    let response = app
        .client
        .request(invented, app.url("/v1/stat?path=/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);

    let body = app
        .client
        .get(app.metrics_url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("ZZZINVENTED"), "{body}");
    assert!(
        body.contains(r#"method="other",route="/v1/stat",status="405""#),
        "{body}"
    );
}

/// Every field recorded on any span in this test binary, as (name, value), whether set when
/// the span opened or recorded later.
fn recorded_span_fields() -> &'static Mutex<Vec<(String, String)>> {
    static FIELDS: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        tracing::subscriber::set_global_default(Registry::default().with(SpanFieldRecorder))
            .expect("install the span recorder");
        Mutex::new(Vec::new())
    })
}

fn recorded_values(field: &str) -> Vec<String> {
    recorded_span_fields()
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == field)
        .map(|(_, value)| value.clone())
        .collect()
}

struct SpanFieldRecorder;

impl<S: tracing::Subscriber> Layer<S> for SpanFieldRecorder {
    fn on_new_span(&self, attributes: &Attributes<'_>, _id: &Id, _context: Context<'_, S>) {
        attributes.record(&mut FieldVisitor);
    }

    fn on_record(&self, _id: &Id, values: &Record<'_>, _context: Context<'_, S>) {
        values.record(&mut FieldVisitor);
    }
}

struct FieldVisitor;

impl Visit for FieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        recorded_span_fields()
            .lock()
            .unwrap()
            .push((field.name().to_owned(), value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}").trim_matches('"').to_owned();
        recorded_span_fields()
            .lock()
            .unwrap()
            .push((field.name().to_owned(), value));
    }
}

#[tokio::test]
async fn request_spans_carry_the_request_id() {
    recorded_span_fields();
    let app = common::TestApp::spawn().await;

    let given = app
        .client
        .get(app.url("/v1/stat"))
        .query(&[("path", "/")])
        .header("x-request-id", "span-req-1")
        .send()
        .await
        .unwrap();
    assert_eq!(given.headers()["x-request-id"], "span-req-1");

    let generated = app.client.get(app.url("/health")).send().await.unwrap();
    let generated_id = generated.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();

    let recorded = recorded_values("request_id");
    assert!(recorded.contains(&"span-req-1".to_owned()), "{recorded:?}");
    assert!(recorded.contains(&generated_id), "{recorded:?}");
}

/// The tenant's UUID is on the request span, never the principal, which is a caller name.
#[tokio::test]
async fn request_spans_record_the_tenant_id() {
    recorded_span_fields();
    let app = common::TestApp::spawn().await;
    let tenant = app.tenant_id().await.to_string();
    let stat = app
        .root()
        .request(Method::GET, "/v1/stat?path=/")
        .send()
        .await
        .unwrap();
    assert_eq!(stat.status(), 200);

    let recorded = recorded_values("tenant");
    assert!(recorded.contains(&tenant), "{recorded:?}");
}

const MAX_REQUEST_ID_BYTES: usize = 128;

/// Logs and traces name the route template, never the requested file path or query values.
#[tokio::test]
async fn request_spans_record_the_route_template_not_the_path() {
    recorded_span_fields();
    let app = common::TestApp::spawn().await;
    app.root().put_text("/span-secret/plan.md", "x").await;
    let stat = app
        .client
        .get(app.url("/v1/stat"))
        .query(&[("path", "/span-secret/plan.md")])
        .header(TENANT_HEADER, &app.tenant)
        .send()
        .await
        .unwrap();
    assert_eq!(stat.status(), 200);

    let fields = recorded_span_fields().lock().unwrap().clone();
    assert!(
        fields
            .iter()
            .all(|(_, value)| !value.contains("span-secret")),
        "{fields:?}"
    );
    let routes = recorded_values("route");
    assert!(
        routes.contains(&"/v1/files/{*path}".to_owned()),
        "{routes:?}"
    );
    assert!(routes.contains(&"/v1/stat".to_owned()), "{routes:?}");
}

/// An oversized incoming request id is replaced, so a caller cannot push arbitrary amounts
/// of text into every log line and error body.
#[tokio::test]
async fn an_oversized_request_id_is_replaced() {
    let app = common::TestApp::spawn().await;
    let longest = "r".repeat(MAX_REQUEST_ID_BYTES);
    let kept = app
        .client
        .get(app.url("/health"))
        .header("x-request-id", &longest)
        .send()
        .await
        .unwrap();
    assert_eq!(kept.headers()["x-request-id"], longest.as_str());

    let oversized = "r".repeat(MAX_REQUEST_ID_BYTES + 1);
    let replaced = app
        .client
        .get(app.url("/health"))
        .header("x-request-id", &oversized)
        .send()
        .await
        .unwrap();
    let id = replaced.headers()["x-request-id"].to_str().unwrap();
    assert_ne!(id, oversized);
    assert!(uuid::Uuid::parse_str(id).is_ok(), "{id}");
}

/// Every operation that parses a JSON body or a query string can answer 400 for a
/// malformed one, so the document must say so.
#[tokio::test]
async fn every_operation_with_a_body_or_query_documents_400() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let mut missing = Vec::new();
    for (path, operations) in document["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            if !OPENAPI_METHODS.contains(&method.as_str()) && method != OPENAPI_PATCH {
                continue;
            }
            let json_body = operation["requestBody"]["content"]
                .get("application/json")
                .is_some();
            let query = operation["parameters"]
                .as_array()
                .is_some_and(|parameters| {
                    parameters
                        .iter()
                        .any(|parameter| parameter["in"] == "query")
                });
            if (json_body || query) && operation["responses"].get("400").is_none() {
                missing.push(format!("{method} {path}"));
            }
        }
    }
    assert!(missing.is_empty(), "no 400 documented: {missing:?}");
}

/// Request bodies are strict (`deny_unknown_fields`), and the document must say so.
#[tokio::test]
async fn request_body_schemas_forbid_unknown_fields() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let names = [
        "EditRequest",
        "MoveRequest",
        "BatchItems",
        "BatchPut",
        "BatchDelete",
    ];
    for name in names {
        assert_eq!(
            document["components"]["schemas"][name]["additionalProperties"], false,
            "{name}"
        );
    }
}

/// The document says which conditional headers each file operation takes, and that a
/// write can refuse a malformed condition.
#[tokio::test]
async fn conditional_file_operations_document_if_none_match_and_400() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let file = &document["paths"]["/v1/files/{path}"];
    for method in ["get", "head", "put", "delete"] {
        let documents_header = file[method]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|parameter| parameter["in"] == "header" && parameter["name"] == "if-none-match");
        assert!(documents_header, "{method} documents If-None-Match");
    }
    for method in ["put", "delete"] {
        assert!(
            file[method]["responses"].get("400").is_some(),
            "{method} documents 400"
        );
    }
}

/// A read with `at` needs `fs:versions`, so every operation that takes `at` documents 403.
#[tokio::test]
async fn operations_that_read_the_past_document_403() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let paths = &document["paths"];
    for (path, method) in [
        ("/v1/files/{path}", "get"),
        ("/v1/files/{path}", "head"),
        ("/v1/stat", "get"),
        ("/v1/list", "get"),
    ] {
        assert!(
            paths[path][method]["responses"].get("403").is_some(),
            "{method} {path} documents 403"
        );
    }
}

/// A settings change can be made conditional on the settings an admin read (B-21).
#[tokio::test]
async fn tenant_settings_document_their_etag_and_if_match() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let put = &document["paths"]["/v1/tenant/settings"]["put"];
    let documents_if_match = put["parameters"].as_array().is_some_and(|parameters| {
        parameters
            .iter()
            .any(|parameter| parameter["in"] == "header" && parameter["name"] == "if-match")
    });
    assert!(documents_if_match, "{put}");
    assert!(put["responses"].get("412").is_some(), "{put}");
}

/// The buffered-body cap's 503 says the request did not start, so a client may send an edit
/// or a batch again.
#[tokio::test]
async fn the_buffered_body_cap_documents_its_not_started_header() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    for path in ["/v1/edit", "/v1/batch"] {
        let unavailable = &document["paths"][path]["post"]["responses"]["503"];
        assert!(
            unavailable["headers"].get(NOT_STARTED_HEADER).is_some(),
            "{path}: {unavailable}"
        );
    }
}

/// The parameters an operation documents, as `(in, name)`.
fn documented_parameters(operation: &serde_json::Value) -> Vec<(String, String)> {
    operation["parameters"]
        .as_array()
        .map(|parameters| {
            parameters
                .iter()
                .map(|parameter| {
                    (
                        parameter["in"].as_str().unwrap_or_default().to_owned(),
                        parameter["name"].as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Chunked storage: `?manifest` on a read and on the writes, the copy headers on `PUT`, and
/// no presigned redirect any more.
#[tokio::test]
async fn file_operations_document_the_manifest_and_the_copy_headers() {
    let app = common::TestApp::spawn().await;
    let document = openapi_document(&app).await;
    let file = &document["paths"]["/v1/files/{path}"];
    let has = |method: &str, place: &str, name: &str| {
        documented_parameters(&file[method]).contains(&(place.to_owned(), name.to_owned()))
    };
    for method in ["get", "put", "patch"] {
        assert!(has(method, "query", MANIFEST_QUERY), "{method} ?manifest");
    }
    for header in [COPY_SOURCE_HEADER, COPY_SOURCE_IF_MATCH_HEADER] {
        assert!(has("put", "header", header), "put {header}");
    }
    for method in ["get", "head"] {
        assert!(!has(method, "query", "redirect"), "{method} ?redirect");
    }
    let schemas = &document["components"]["schemas"];
    for name in ["Manifest", "WrittenWithManifest"] {
        assert!(schemas.get(name).is_some(), "{name} is documented");
    }
    for (method, status) in [("put", "200"), ("put", "201"), ("patch", "200")] {
        let body = &file[method]["responses"][status]["content"]["application/json"]["schema"];
        let shapes = one_of_refs(&document, body);
        for name in ["EntryMeta", "WrittenWithManifest"] {
            assert!(
                shapes
                    .iter()
                    .any(|shape| shape.ends_with(&format!("/{name}"))),
                "{method} {status} answers {name}: {shapes:?}"
            );
        }
    }
}

/// The `$ref`s of the `oneOf` a schema is, following one `$ref` to a component first.
fn one_of_refs(document: &serde_json::Value, schema: &serde_json::Value) -> Vec<String> {
    let schema = match schema["$ref"].as_str() {
        Some(reference) => {
            let name = reference.trim_start_matches("#/components/schemas/");
            &document["components"]["schemas"][name]
        }
        None => schema,
    };
    let mut refs = Vec::new();
    collect_refs(&schema["oneOf"], &mut refs);
    refs
}
