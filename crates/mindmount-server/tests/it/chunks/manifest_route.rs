//! A file's manifest over the API (spec §3 and §4): `GET ?manifest`, pinned with `If-Match`
//! and `at` as a read is, and `?manifest` on a `PUT` or a `PATCH`, which answers the written
//! file's manifest beside its entry.

use crate::common;
use crate::files_patch::{copy, encode, literal};
use crate::history::policy::history_on;
use crate::history::restore::latest;

use common::{Actor, TestApp, etag_of};
use mindmount_proto::content_hash::{BlockHashes, ContentHash};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::ETag;
use mindmount_proto::types::{Manifest, WrittenWithManifest};
use reqwest::{Method, Response};

use super::storage::{CHUNK, manifest_of, pattern};

/// `chunk_bytes` on the wire: 4 MiB.
const CHUNK_BYTES: u64 = 4_194_304;

async fn put(app: &TestApp, path: &str, body: Vec<u8>) -> ETag {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    etag_of(&response)
}

async fn get_manifest(app: &TestApp, path: &str, if_match: Option<&ETag>) -> Response {
    let mut request = app
        .root()
        .request(Method::GET, &Actor::file_url(path))
        .query(&[("manifest", "")]);
    if let Some(tag) = if_match {
        request = request.header("if-match", tag.as_str());
    }
    request.send().await.unwrap()
}

async fn manifest_json(response: Response) -> Manifest {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {}", head(&text)))
}

/// The manifest the node row at `path` holds, in its wire form.
async fn stored_manifest(app: &TestApp, path: &str, size: usize) -> Manifest {
    let (ids, packed) = manifest_of(app, path).await;
    let blocks = BlockHashes::from_packed(&packed).unwrap();
    Manifest {
        chunk_bytes: CHUNK_BYTES,
        size: size as u64,
        chunks: ids
            .iter()
            .enumerate()
            .map(|(index, id)| mindmount_proto::types::ManifestChunk {
                id: *id,
                hash: ContentHash::from(*blocks.get(index).unwrap()).to_hex(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn get_manifest_lists_chunks_in_order() {
    let app = TestApp::spawn().await;
    history_on(&app, "/m", 30).await;
    let size = 2 * CHUNK + 5;
    let first_tag = put(&app, "/m/big.bin", pattern(size)).await;
    let first = stored_manifest(&app, "/m/big.bin", size).await;
    let created = latest(&app).await;

    let response = get_manifest(&app, "/m/big.bin", Some(&first_tag)).await;
    assert_eq!(etag_of(&response), first_tag);
    let manifest = manifest_json(response).await;
    assert_eq!(manifest, first);
    assert_eq!(manifest.chunks.len(), 3);

    put(&app, "/m/big.bin", pattern(CHUNK + 1)).await;
    let stale = get_manifest(&app, "/m/big.bin", Some(&first_tag)).await;
    common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;

    let past = app
        .root()
        .request(Method::GET, &Actor::file_url("/m/big.bin"))
        .query(&[("manifest", ""), ("at", &created.to_string())])
        .send()
        .await
        .unwrap();
    assert_eq!(
        manifest_json(past).await,
        first,
        "at the create: the first manifest"
    );
}

#[tokio::test]
async fn an_inline_file_has_an_empty_manifest() {
    let app = TestApp::spawn().await;
    put(&app, "/small.txt", b"hello".to_vec()).await;
    let manifest = manifest_json(get_manifest(&app, "/small.txt", None).await).await;
    assert_eq!(
        manifest,
        Manifest {
            chunk_bytes: CHUNK_BYTES,
            size: 5,
            chunks: Vec::new(),
        }
    );
}

async fn written(response: Response, status: u16) -> WrittenWithManifest {
    let actual = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {}", head(&text)))
}

#[tokio::test]
async fn put_and_patch_with_manifest_return_it() {
    let app = TestApp::spawn().await;
    let base = pattern(2 * CHUNK + 9);
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/w.bin"))
        .query(&[("manifest", "")])
        .body(base.clone())
        .send()
        .await
        .unwrap();
    let put = written(response, 201).await;
    assert_eq!(
        put.manifest,
        stored_manifest(&app, "/w.bin", base.len()).await
    );
    let tag = put.meta.etag.clone().expect("a written file has a tag");

    let appended = vec![3u8; 100];
    let commands = [copy(0, base.len()), literal(&appended)];
    let response = app
        .root()
        .request(Method::PATCH, &Actor::file_url("/w.bin"))
        .query(&[("manifest", "")])
        .header("if-match", tag.as_str())
        .body(encode(&commands))
        .send()
        .await
        .unwrap();
    let patched = written(response, 200).await;
    let size = base.len() + appended.len();
    assert_eq!(
        patched.manifest,
        stored_manifest(&app, "/w.bin", size).await
    );
    assert_eq!(patched.meta.size_bytes, Some(i64::try_from(size).unwrap()));
    assert_eq!(
        patched.manifest.chunks[..2],
        put.manifest.chunks[..2],
        "the untouched blocks keep their chunks"
    );

    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/w.bin"))
        .query(&[("manifest", "")])
        .body("now small")
        .send()
        .await
        .unwrap();
    let small = written(response, 200).await;
    assert_eq!(small.manifest.chunks, Vec::new());
    assert_eq!(small.manifest.size, 9);

    let plain = app
        .root()
        .request(Method::PUT, &Actor::file_url("/w.bin"))
        .body("no flag")
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = plain.json().await.unwrap();
    assert!(body.get("manifest").is_none(), "{body}");
}

/// The start of a response body, for a failure message: a file body can be megabytes.
fn head(text: &str) -> String {
    text.chars().take(300).collect()
}
