# Quality pass, theme 1: R-tests-02 site tables

Reference tables for tasks 15–17 (S15–S17) of `docs/plans/2026-11-07-quality-pass-theme-1-tests.md`. Each site lists the expected error code and the server line that produces it. Line numbers are at commit `ec1aacb`; each edit quotes the code it changes.

# Appendix S-A: R-tests-02 sites — history, isolation, idempotency, concurrency, health, settings

(Line numbers at `ec1aacb`. Used by Task S15. Rows for lines that Tasks S7/S10 removed are already
marked "Skipped".)

Ground rules used below (checked in the server code):

- `AppError::status` (`src/error.rs`, `fn status`) maps 401/403/404/412/413 to one code each, so for
  those the code follows from the status. Only 400 and 409 need a producing line; they are cited.
- No handler except `put_settings` maps an axum rejection to `AppError`: `grep -rn ejection src/`
  finds only `src/api/admin.rs:8,55,58-59` (plus the `type Rejection = AppError` of the custom
  extractors in `src/app.rs:52` and `src/api/extract.rs`). Every other `Json<T>`/`Query<T>`
  rejection is axum's plain-text body.
- All routes used by these modules are registered (`src/api/mod.rs:46-104`), so no 404 here is
  axum's unmatched-route 404.
- A `HEAD` response has no body (hyper drops it), so a `HEAD` 404 has no `ApiError` to parse.
- `OUTSIDE_PATHS` (`"path is outside the token's allowed paths"`) is
  `pub const` in `src/store/access.rs:27` and reachable from tests as
  `mindmount_server::store::access::OUTSIDE_PATHS`. The scope checks answer
  `"token lacks fs:read|write|admin"` (`src/auth/mod.rs:81,89,97`). Asserting `message` therefore
  tells a paths refusal from a scope refusal.

Each module that gains `assert_refused` calls needs `use mindmount_proto::error::ErrorCode;`.
Where a status assertion carried a context string (`"GET {path}"`, `"{invalid:?}"`), the
replacement keeps it as a trailing `//` comment; `assert_refused` prints the body, whose `path` or
`message` identifies the case.

---

## history.rs

Skipped per brief: 699-704 (`reader` 403), 798-808 (anchor setup; no 4xx there).

### Sites

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 319 | `assert_eq!(hidden.status(), 404);` | NotFound: link carrier `/kb/sec` unreadable to alice, `check_route` `src/store/access.rs:200` (called from `src/store/history.rs:111`) | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 393 | `assert_eq!(outside.status(), 403);` | Forbidden, **paths** check on the requested path: `src/store/history.rs:98` -> `src/store/access.rs:84` (`OUTSIDE_PATHS`) | `let refused = common::assert_refused(outside, 403, ErrorCode::Forbidden).await;`<br>`assert_eq!(refused.message, OUTSIDE_PATHS);` |
| 395 | `assert_eq!(through_link.status(), 403);` | Forbidden, **paths** check on the physical path `/private`: `check_route` `src/store/access.rs:203-204` | `let refused = common::assert_refused(through_link, 403, ErrorCode::Forbidden).await;`<br>`assert_eq!(refused.message, OUTSIDE_PATHS);` |
| 625 | `assert_eq!(response.status(), 404);` | NotFound: snapshot of another node, `snapshot_source` `src/api/files.rs:380-383` | `common::assert_refused(response, 404, ErrorCode::NotFound).await;` |
| 659 | `assert_eq!(no_path.status(), 400);` | InvalidRequest: deleted file has no current path, `current_location` `src/store/history.rs:502-503` | `common::assert_refused(no_path, 400, ErrorCode::InvalidRequest).await;` |
| 698 | `assert_eq!(stale.status(), 412);` | VersionConflict: in-place `IfMatch` version 1 vs 2, `src/store/preconditions.rs:41,53-58` | `common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;` |
| 708 | `assert_eq!(hidden.status(), 404);` | NotFound: snapshot's recorded carrier unreadable, `load_snapshot` `src/store/history.rs:339` (`change_not_found`, :290-291; body has no `path`) | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 762 | `assert_eq!(folder.status(), 409);` | IsADirectory: `check_existing_file` on a visible folder, `src/store/access.rs:330` (via `list_versions` `src/store/history.rs:376-378`) | `common::assert_refused(folder, 409, ErrorCode::IsADirectory).await;` |
| 776 | `assert_eq!(listed.status(), 404);` | NotFound: hidden link, `src/store/access.rs:200` | `common::assert_refused(listed, 404, ErrorCode::NotFound).await;` |
| 782 | `assert_eq!(snapshot.status(), 404);` | NotFound: hidden link, `read_file` -> `check_existing_file` -> `src/store/access.rs:200` | `common::assert_refused(snapshot, 404, ErrorCode::NotFound).await;` |
| 788 | `assert_eq!(restore(alice(), &body).await.status(), 404);` | NotFound: destination behind hidden link, `check_file_write` (`src/store/write.rs:141`) -> `src/store/access.rs:200` | `common::assert_refused(restore(alice(), &body).await, 404, ErrorCode::NotFound).await;` |
| 849 | `assert_eq!(versions_of(&fenced, node).await.unwrap().status(), 404);` | NotFound: every row outside `paths`, `src/store/history.rs:411-412` | `common::assert_refused(versions_of(&fenced, node).await.unwrap(), 404, ErrorCode::NotFound).await;` |
| 861 | `assert_eq!(restored.status(), 404);` | NotFound: recorded path outside `paths`, `visible_snapshot` -> `src/store/history.rs:339` | `common::assert_refused(restored, 404, ErrorCode::NotFound).await;` |
| 872 | `assert_eq!(outside_read.status(), 403);` | Forbidden, **paths** check in the `FsPathParam` extractor: `src/api/extract.rs:141` -> `src/store/access.rs:84` | `let refused = common::assert_refused(outside_read, 403, ErrorCode::Forbidden).await;`<br>`assert_eq!(refused.message, OUTSIDE_PATHS);` |
| 976 | `assert_eq!(answers[0].0, 400);` (code captured at 973, compared only between the two answers at 975) | InvalidRequest: moved -> `src/store/history.rs:505-506`; deleted -> `src/store/history.rs:503` | keep 975-976 and add after 976:<br>`assert_eq!(answers[0].1, "invalid_request");` |
| 1033 | `assert_eq!(versions_status_by_node(app.user("alice"), node).await, 404);` | NotFound: `src/store/history.rs:411-412` | see helper rewrite |
| 1060 | `assert_eq!(versions_status_by_node(app.user("alice"), node).await, 404);` | NotFound: `src/store/history.rs:411-412` (recorded carrier gone, non-admin) | see helper rewrite |

The three `OUTSIDE_PATHS` checks need `use mindmount_server::store::access::OUTSIDE_PATHS;`. If the
plan prefers a plain conversion, drop the `message` lines; the code stays `Forbidden`.

### Helper rewrite: `versions_status_by_node` (998-1003)

Replace with:

```rust
async fn versions_by_node(actor: Actor<'_>, node_id: uuid::Uuid) -> reqwest::Response {
    versions(actor, &[("node_id", node_id.to_string())]).await
}
```

Call sites:

```rust
// 1032-1034
for node in [moved_in, live, deleted, uuid::Uuid::new_v4()] {
    common::assert_refused(
        versions_by_node(app.user("alice"), node).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}
// 1035-1036
assert_eq!(versions_by_node(app.user("bob"), live).await.status(), 200);
assert_eq!(versions_by_node(app.user("bob"), deleted).await.status(), 200);
// 1050
assert_eq!(versions_by_node(app.user("alice"), node).await.status(), 200);
// 1060-1061
common::assert_refused(versions_by_node(app.user("alice"), node).await, 404, ErrorCode::NotFound)
    .await;
assert_eq!(versions_by_node(app.root(), node).await.status(), 200);
```

### Exceptions

- 112 `assert_eq!(response.status(), 400);` stays status-only: axum rejection. `changes_handler`
  takes `Query(query): Query<ChangesQuery>` (`src/api/history.rs:28`), and `op: Option<ChangeOp>`
  (`mindmount-proto` wire `ChangesQuery`) fails to deserialize `"teleport"`; axum answers 400
  plain text, nothing maps it.
- 527 is a 503 (`Unavailable`), not a 4xx; it already checks `message`. Out of scope.

### R-tests-01

None. Discarded `put_text` at 53, 54, 98, 99, 118, 308, 331, 512, 583, 584, 615, 618, 683, 684,
726, 727, 760, 769, 1080-1082, 1083-1085 are all root (or unrestricted) writes in an empty or
fully readable tenant and must succeed.

---

## isolation.rs

### Helper

`status_of` (61-63) stays for the success checks only (97, 142, 503, 509, 529, 535, 545, 600, 691,
762 via `jwt_put`; `jwt_put` is replaced by `app.with_token(token).put_text(..)` per the addendum,
so 779 becomes `assert_eq!(app.with_token(&a).put_text("/x.md", "a").await.status(), 201);`).
Add beside it:

```rust
async fn sent(request: RequestBuilder) -> Response {
    request.send().await.unwrap()
}
```

(Alternative: delete `status_of` and write `sent(x).await.status()` at the success sites. Default
chosen: keep it, fewer edits.)

Every 404 below is tenant B asking about A's data in its own, empty tenant (or, at 676, a change
id that is not a snapshot of B's file); 404 can only be `NotFound`.

### Sites

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 198-202 | `assert_eq!(status_of(b.file(Method::GET, path)).await, 404, "GET {path}");` | NotFound, `src/store/access.rs:331` | `common::assert_refused(sent(b.file(Method::GET, path)).await, 404, ErrorCode::NotFound).await; // GET {path}` |
| 208-212 | `assert_eq!(status_of(b.file(Method::GET, path).header("if-match", "*")).await, 404, "GET {path} with If-Match");` | NotFound, `src/store/access.rs:331` (existence is checked before the precondition) | `common::assert_refused(sent(b.file(Method::GET, path).header("if-match", "*")).await, 404, ErrorCode::NotFound).await; // GET {path} with If-Match` |
| 219 | `assert_eq!(status_of(snapshot).await, 404, "a snapshot of A's change");` | NotFound, `src/store/access.rs:331` | `common::assert_refused(sent(snapshot).await, 404, ErrorCode::NotFound).await; // a snapshot of A's change` |
| 226-227 | `assert_eq!(presigned.status(), 404, "no presigned URL for A's blob");`<br>`assert!(presigned.headers().get("location").is_none());` | NotFound, `src/store/access.rs:331` | swap the order (the helper consumes the response):<br>`assert!(presigned.headers().get("location").is_none());`<br>`common::assert_refused(presigned, 404, ErrorCode::NotFound).await; // no presigned URL for A's blob` |
| 228 | `assert_eq!(status_of(b.file(Method::DELETE, SECRET_PATH)).await, 404);` | NotFound | `common::assert_refused(sent(b.file(Method::DELETE, SECRET_PATH)).await, 404, ErrorCode::NotFound).await;` |
| 237 | `assert_eq!(status_of(append).await, 404, "append to A's file");` | NotFound | `common::assert_refused(sent(append).await, 404, ErrorCode::NotFound).await; // append to A's file` |
| 242 | `assert_eq!(status_of(stat).await, 404);` | NotFound | `common::assert_refused(sent(stat).await, 404, ErrorCode::NotFound).await;` |
| 252 | `assert_eq!(status_of(kept).await, 404);` | NotFound | `common::assert_refused(sent(kept).await, 404, ErrorCode::NotFound).await;` |
| 381 | `assert_eq!(status_of(versions_by_path).await, 404);` | NotFound, `src/store/access.rs:331` | `common::assert_refused(sent(versions_by_path).await, 404, ErrorCode::NotFound).await;` |
| 385 | `assert_eq!(status_of(versions_by_node).await, 404);` | NotFound, `src/store/history.rs:411-412` | `common::assert_refused(sent(versions_by_node).await, 404, ErrorCode::NotFound).await;` |
| 395 | `assert_eq!(status_of(restored).await, 404);` | NotFound, `src/store/history.rs:339` (A's change id is no snapshot in B) | `common::assert_refused(sent(restored).await, 404, ErrorCode::NotFound).await;` |
| 405-408 | `assert_eq!(status_of(b.request(Method::POST, "/v1/edit", "/v1/edit").json(&edit)).await, 404);` | NotFound | `common::assert_refused(sent(b.request(Method::POST, "/v1/edit", "/v1/edit").json(&edit)).await, 404, ErrorCode::NotFound).await;` |
| 417 | `assert_eq!(status_of(patched).await, 404);` | NotFound | `common::assert_refused(sent(patched).await, 404, ErrorCode::NotFound).await;` |
| 424-427 | `assert_eq!(status_of(b.request(Method::POST, "/v1/move", "/v1/move").json(&moved)).await, 404);` | NotFound | `common::assert_refused(sent(b.request(Method::POST, "/v1/move", "/v1/move").json(&moved)).await, 404, ErrorCode::NotFound).await;` |
| 439-447 | `assert_eq!(status_of(b.request(Method::POST, "/v1/move", "/v1/move").json(&conditional)).await, 404, "a conditional replace of A's file");` | NotFound | `common::assert_refused(sent(b.request(Method::POST, "/v1/move", "/v1/move").json(&conditional)).await, 404, ErrorCode::NotFound).await; // a conditional replace of A's file` |
| 452 | `assert_eq!(status_of(deleted).await, 404);` | NotFound | `common::assert_refused(sent(deleted).await, 404, ErrorCode::NotFound).await;` |
| 462-466 | `assert_eq!(status_of(linked).await, 404, "a link target never resolves in another tenant");` | NotFound | `common::assert_refused(sent(linked).await, 404, ErrorCode::NotFound).await; // a link target never resolves in another tenant` |
| 470 | `assert_eq!(status_of(unlinked).await, 404);` | NotFound | `common::assert_refused(sent(unlinked).await, 404, ErrorCode::NotFound).await;` |
| 675-679 | `assert_eq!(status_of(stolen).await, 404, "A's change id is no snapshot of B's file");` | NotFound, `snapshot_source` `src/api/files.rs:380-383` | `common::assert_refused(sent(stolen).await, 404, ErrorCode::NotFound).await; // A's change id is no snapshot of B's file` |
| 787 | `assert_eq!(sneaky.status(), 404);` | NotFound (B's token; the tenant header is ignored in JWT mode), `src/store/access.rs:331` | `common::assert_refused(sneaky, 404, ErrorCode::NotFound).await;` |
| 795 | `assert_eq!(unauthenticated.status(), 401);` | Unauthenticated, `"missing bearer token"` `src/auth/jwt.rs:385` | `common::assert_refused(unauthenticated, 401, ErrorCode::Unauthenticated).await;` |

### Status comparison 471-481 (not a literal 4xx, but cheap and exact to tighten)

Both routes answer 400 `invalid_request` for a path with no carrier/anchor in B:
`DELETE /v1/acl` -> `src/store/acl.rs:329` (`"path is not an ACL carrier"`), `DELETE /v1/anchors`
-> `src/store/anchors.rs:210` (`"path is not an anchor"`). The body's `path` differs (it names the
requested path), so compare `message`, not the whole body. New code:

```rust
for route in ["/v1/anchors", "/v1/acl"] {
    let removed = |path: &str| {
        b.request(Method::DELETE, route, route)
            .query(&[("path", path)])
    };
    let kept = common::assert_refused(sent(removed("/kept")).await, 400, ErrorCode::InvalidRequest)
        .await;
    let never =
        common::assert_refused(sent(removed(NEVER_EXISTED)).await, 400, ErrorCode::InvalidRequest)
            .await;
    assert_eq!(
        kept.message, never.message,
        "DELETE {route} answers as for a path B never had"
    );
}
```

### Exceptions

- 203-207 `assert_eq!(status_of(b.file(Method::HEAD, path)).await, 404, "HEAD {path}");` stays
  status-only: a HEAD response carries no body, so there is no `ApiError` to parse.

### R-tests-01

None. isolation.rs has no `put_text` call (writes go through `Probe`/`bearer`).

---

## idempotency.rs

Skipped per brief: 238-252 (no 4xx in it anyway).

### Sites

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 129 | `assert_eq!(other_delete.status(), 412);` | VersionConflict: key reused for another path, `src/store/idempotency.rs:142` | `common::assert_refused(other_delete, 412, ErrorCode::VersionConflict).await;` |
| 133 | `assert_eq!(put.status(), 412);` | VersionConflict, `src/store/idempotency.rs:142` | `common::assert_refused(put, 412, ErrorCode::VersionConflict).await;` |
| 134 | `assert_eq!(app.root().get_file("/a.md").await.status(), 404);` | NotFound, `src/store/access.rs:331` | `common::assert_refused(app.root().get_file("/a.md").await, 404, ErrorCode::NotFound).await;` |
| 204 | `assert_eq!(without_key.status(), 404);` | NotFound, `src/store/access.rs:331` | `common::assert_refused(without_key, 404, ErrorCode::NotFound).await;` |
| 299 | `assert_eq!(elsewhere.status(), 412);` | VersionConflict, `src/store/idempotency.rs:142` | `common::assert_refused(elsewhere, 412, ErrorCode::VersionConflict).await;` |
| 300 | `assert_eq!(app.root().get_file("/open.md").await.status(), 404);` | NotFound, `src/store/access.rs:331` | `common::assert_refused(app.root().get_file("/open.md").await, 404, ErrorCode::NotFound).await;` |
| 303 | `assert_eq!(moved.status(), 404);` | NotFound (`/open.md` was never written) | `common::assert_refused(moved, 404, ErrorCode::NotFound).await;` |
| 317-322 | `assert_eq!(put_if_match(&app.user("bob"), "/k.md", &base, "v2", key).await.status(), 412);` | VersionConflict: bob's write is not replayed, his `If-Match` is stale, `src/store/preconditions.rs:41` | `common::assert_refused(put_if_match(&app.user("bob"), "/k.md", &base, "v2", key).await, 412, ErrorCode::VersionConflict).await;` |
| 326-331 | `assert_eq!(put_if_match(&other.root(), "/k.md", &base, "v2", key).await.status(), 412);` | VersionConflict, `src/store/preconditions.rs:41` | `common::assert_refused(put_if_match(&other.root(), "/k.md", &base, "v2", key).await, 412, ErrorCode::VersionConflict).await;` |
| 348-349 | `assert_eq!(retry.status(), 404);`<br>`assert!(retry.headers().get("etag").is_none());` | NotFound (carrier now bob-only), `src/store/access.rs:229` | swap the order:<br>`assert!(retry.headers().get("etag").is_none());`<br>`common::assert_refused(retry, 404, ErrorCode::NotFound).await;` |
| 366-371 | `assert_eq!(delete_if_match(&alice, "/private/d.md", &etag, key).await.status(), 404);` | NotFound | `common::assert_refused(delete_if_match(&alice, "/private/d.md", &etag, key).await, 404, ErrorCode::NotFound).await;` |
| 387-392 | `assert_eq!(move_keyed(&alice, "/private/a.md", "/private/b.md", key).await.status(), 404);` | NotFound | `common::assert_refused(move_keyed(&alice, "/private/a.md", "/private/b.md", key).await, 404, ErrorCode::NotFound).await;` |
| 405-410 | `assert_eq!(put_if_match(&app.root(), "/k.md", &base, "v2", key).await.status(), 412);` | VersionConflict: expired key, stale `If-Match`, `src/store/preconditions.rs:41` | `common::assert_refused(put_if_match(&app.root(), "/k.md", &base, "v2", key).await, 412, ErrorCode::VersionConflict).await;` |
| 424 | `assert_eq!(response.status(), 400);` | InvalidRequest: `"Idempotency-Key must be a UUID"`, `src/api/idempotency.rs:41` (extractor `IdempotencyKey`, `src/api/extract.rs:122-126`) | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;` |

(412 at 129/133/299 could come from either `idempotency.rs:142` or a precondition; both are
`VersionConflict`, so the code check is exact either way.)

### Exceptions

None.

### R-tests-01

None. Discarded `put_text` at 101, 102, 210, 211, 241, 325, 357, 378 are first writes at fresh
paths by root or by alice before any restriction; all must succeed. (400 discards a
`put_if_match` result, not a `put_text`; it must succeed too, so it is not a tolerated failure.)

---

## concurrency.rs

### Helper rewrite: `restore_in_place` (524-538)

```rust
async fn restore_in_place(app: &TestApp, change_id: i64) -> reqwest::Response {
    let body = RestoreRequest {
        change_id,
        path: None,
        if_version: None,
    };
    app.root()
        .request(Method::POST, "/v1/restore")
        .json(&body)
        .send()
        .await
        .unwrap()
}
```

Call sites:

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 566 | `assert_eq!(restored, 200);` | success | `assert_eq!(restored.status(), 200);` |
| 654 | `assert_eq!(restored, 404, "the snapshot was pruned under the restore");` | NotFound: the swept blob row is gone, `touch_snapshot_blob` `src/store/history.rs:531` (`change_not_found`, :290-291) | `common::assert_refused(restored, 404, ErrorCode::NotFound).await; // the snapshot was pruned under the restore` |
| 692 | `assert_eq!(restored, 412);` | VersionConflict: another node took the path, `IfMatch` node mismatch, `src/store/preconditions.rs:41,53-58` | `common::assert_refused(restored, 412, ErrorCode::VersionConflict).await;` |

### Other site

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 423-427 | `assert_eq!(app.user("alice").get_file(&path).await.status(), 404, "{path}");` | NotFound: carrier `/team` is bob-only, `check_carrier` `src/store/access.rs:229` | `common::assert_refused(app.user("alice").get_file(&path).await, 404, ErrorCode::NotFound).await; // {path}` |

### Race outcome 181-200 (cheap and exact; proposed)

The loser's code depends on its role, and both are root (no concealment):
- the file `PUT /race-n` loses to an existing `/race-n/child.md` -> IsADirectory
  (`src/store/write.rs:144` in `check_file_write`, or `src/store/write.rs:228` `reject_nodes_below`);
- the folder `PUT /race-n/child.md` loses to a file `/race-n` -> NotADirectory
  (`src/store/resolver.rs:130`).

Add a helper and rewrite the test body:

```rust
/// The status and, for a refusal, the error body's `code`.
async fn status_and_code(response: reqwest::Response) -> (u16, Option<String>) {
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap();
    (status, body["code"].as_str().map(str::to_owned))
}

#[tokio::test]
async fn file_and_folder_creation_race_has_one_winner() {
    let app = TestApp::spawn().await;
    let pairs = (0..RACE_ROUNDS).map(|round| {
        let (file, folder) = (app.root(), app.root());
        async move {
            let parent = format!("/race-{round}");
            let child = format!("{parent}/child.md");
            let (as_file, as_folder) =
                tokio::join!(file.put_text(&parent, "x"), folder.put_text(&child, "x"));
            (status_and_code(as_file).await, status_and_code(as_folder).await)
        }
    });
    for (as_file, as_folder) in join_all(pairs).await {
        match (&as_file, &as_folder) {
            ((201, _), (409, Some(code))) => assert_eq!(code, "not_a_directory"),
            ((409, Some(code)), (201, _)) => assert_eq!(code, "is_a_directory"),
            _ => panic!("file {as_file:?}, folder {as_folder:?}"),
        }
    }
    assert_no_file_ancestors(&app).await;
}
```

The closure at 454-464 (external-key race) can then reuse `status_and_code` (optional; it
already checks the code at 472).

### Exceptions (stay status-only)

- 225-234 (`count` of 412 among `WRITERS` If-Match PUTs), 265-274 (412 count among versioned
  edits), 731-739 (`412 => {}` arm of racing If-Match reads), 821-823 (`[200, 412]` sorted pair of
  conditional move vs write), 850-855 (412 count among appends): not single refusals but tallies
  of race outcomes, with helpers (`edit`, `conditional_replace`, `write_if_match`, inline closures)
  returning `u16`. 412 has exactly one code (`VersionConflict`, `src/error.rs` `fn status`), so a
  code check would add parsing to every contender for no information. They stay.
- 472 already checks `external_key_conflict`.

### R-tests-01

None that may legitimately fail. Discarded `put_text` statements at 258, 281, 302, 345, 391, 673,
801 are seeds before any contender runs and must succeed. Note 729-730: `writer.put_text("/m.md",
"new content")` is joined with the racing reads and its response is dropped via `(answers, _)`;
it is not a `put_text(..).await;` statement, it is unconditional and should succeed, so it can
stay as is (not a tolerated failure).

---

## health.rs

### Sites

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 25-29 | `assert_eq!(rejected.status(), 401, "the expired token is rejected elsewhere");` | Unauthenticated: `"invalid or expired token"`, `src/auth/jwt.rs:392-395` (from the `AdminScope` extractor on `/v1/tenant/settings`) | `common::assert_refused(rejected, 401, ErrorCode::Unauthenticated).await; // the expired token is rejected elsewhere` |

### Exceptions

None. (52 asserts the absence of an error body on `/metrics`; not a refusal.)

### R-tests-01

None (no `put_text`).

---

## settings.rs

Skipped per brief: 55-69 (`forbidden`, `forbidden_read`), 154-162 (`reader` 403).

### Sites

| Line | Current | Code + evidence | Replacement |
|---|---|---|---|
| 86 | `assert_eq!(response.status(), 400, "{invalid:?}");` | InvalidRequest: `inline_text_max_bytes` over the max `src/store/settings.rs:25`; `snapshot_keep_last` 0 `src/store/settings.rs:34` (via `put` `src/store/settings.rs:53`) | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await; // {invalid:?}` |
| 96-98 (optional tidy; already checks code) | `assert_eq!(typo.status(), 400, "a PUT replaces every setting");`<br>`let body: serde_json::Value = typo.json().await.unwrap();`<br>`assert_eq!(body["code"], "invalid_request");` | InvalidRequest: JSON rejection mapped at `src/api/admin.rs:58-59` | `common::assert_refused(typo, 400, ErrorCode::InvalidRequest).await; // a PUT replaces every setting` |
| 139 | `assert_eq!(put(limited.clone()).await.unwrap().status(), 403);` | Forbidden from the **paths** check, not the scope check: the token holds `fs:admin`, so `AdminScope` (`src/api/extract.rs:60-66`, `Caller::require_admin` `src/auth/mod.rs:93-99`) passes; then `check_whole_tenant` (`src/api/admin.rs:29-31`, called at :57) -> `check_requested_path(caller, "/")` -> `src/store/access.rs:84` `OUTSIDE_PATHS` | see test rewrite |
| 147 | `assert_eq!(get.status(), 403);` | Forbidden from the **paths** check: `AdminScope` passes, `check_whole_tenant` at `src/api/admin.rs:42` -> `src/store/access.rs:84` `OUTSIDE_PATHS` | see test rewrite |

### Test rewrite: `tenant_settings_need_a_token_whose_paths_cover_the_root` (PR #3 item 1), lines 128-152

Written with `app.with_token(..)` per the addendum. Lines 154-163 are left to the other task.
Needs `use mindmount_proto::error::ErrorCode;` and
`use mindmount_server::store::access::OUTSIDE_PATHS;`.

```rust
#[tokio::test]
async fn tenant_settings_need_a_token_whose_paths_cover_the_root() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let limited = issuer.token(&app.tenant, "admin", "fs:admin", Some(&["/a"]));
    let put = |token: &str| {
        app.with_token(token)
            .request(Method::PUT, "/v1/tenant/settings")
            .json(&inline_limit(10))
            .send()
    };
    // The token holds fs:admin, so the scope check passes: the paths check refuses.
    let refused = common::assert_refused(
        put(&limited).await.unwrap(),
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, OUTSIDE_PATHS);
    let get = app
        .with_token(&limited)
        .request(Method::GET, "/v1/tenant/settings")
        .send()
        .await
        .unwrap();
    let refused = common::assert_refused(get, 403, ErrorCode::Forbidden).await;
    assert_eq!(refused.message, OUTSIDE_PATHS);

    let whole_tenant = issuer.token(&app.tenant, "admin", "fs:admin", Some(&["/"]));
    assert_eq!(put(&whole_tenant).await.unwrap().status(), 200);
    let unrestricted = issuer.token(&app.tenant, "admin", "fs:admin", None);
    assert_eq!(put(&unrestricted).await.unwrap().status(), 200);
    // 154-162 unchanged here (other task)
}
```

(`Actor::request` returns an owned `RequestBuilder` and `send()` an owned future, so the closure's
result does not borrow `token`. If the plan's `with_token` keeps the `&str` borrowed in the Actor,
the closure still compiles because the future is awaited within the same statement.)

### Exceptions

None. settings is the only handler whose JSON rejection is an `ApiError`
(`src/api/admin.rs:55-59`).

### R-tests-01

None. 41 `app.root().put_text("/long.md", "more than ten bytes").await;` is a root write that must
succeed (the test then checks it became a blob).

---

## Counts

| Module | Sites converted | Exceptions (stay status-only) |
|---|---|---|
| history.rs | 17 (319, 393, 395, 625, 659, 698, 708, 762, 776, 782, 788, 849, 861, 872, 976, 1033, 1060) | 1 (112, axum `Query` rejection) |
| isolation.rs | 21 + the 471-481 comparison (2 calls) | 1 (204, HEAD has no body) |
| idempotency.rs | 14 | 0 |
| concurrency.rs | 3 (424, 654, 692) + the 197 race-outcome code check | 5 tally sites (231, 271, 737, 823, 855) |
| health.rs | 1 (26) | 0 |
| settings.rs | 3 (86, 139, 147) + optional tidy of 96-98 | 0 |

R-tests-01: none in any of the six modules.

---

# Appendix S-B: R-tests-02 sites — moves, links, acl, anchors, folders, files_delete, append

(Line numbers at `ec1aacb`. Used by Task S16, with the overrides listed in S16 for the acl, anchors and links token tests and links 380-389.)

All paths below are relative to `crates/mindmount-server/`. Test lines are current line numbers in
`tests/it/<module>.rs`. "R:" is the replacement. Every replacement uses
`common::assert_refused(response, status, ErrorCode::X).await;` (each module already has
`use crate::common;`).

General findings for these modules:

- **No axum-rejection exceptions.** Every refused request here is built from typed wire structs
  (`p(..)` / `FsPath::parse(..).unwrap()` paths, `MoveRequest`, `CreateLinkRequest`,
  `SetAclRequest`, `PutAnchorRequest`, `DeleteFolderRequest`), every `?path=` query is present,
  and no handler in these routes uses a body-limit layer that the requests could hit
  (`DefaultBodyLimit` is only on edit/write-batch/read-batch/lookup, `src/api/mod.rs:84-101`; the
  append route takes a raw `Body`, which `DefaultBodyLimit` does not cap). Only
  `src/api/admin.rs:55-59` (settings) maps a `JsonRejection`; no other handler does
  (`grep JsonRejection src/` finds only admin.rs). So every 4xx below carries an `ApiError` body.
- **Status→code is fixed for 403/404/412/413**: every 403 here comes from `AppError::forbidden`
  (`src/auth/mod.rs:97` require_admin, `:89` require_write, `src/store/access.rs:84/204/232`,
  `src/store/subtree.rs:52`, `src/store/moves.rs:171`), every 404 from `AppError::not_found` or
  `Obstruction::concealed`.
- **Failure-message labels are lost.** `assert_refused` takes no message, so loops lose their
  `"{case}"` / `"{method} {path}"` labels (moves 291/299/451, links 278/285, acl 277/442,
  anchors 252, folders 217/273). The body's `path` identifies most cases, but not the
  method-varying loops (acl 442, anchors 252: same path, different method). Default proposed here:
  keep the signature and turn single-site labels into a `//` comment above the call; for the
  method loops the panic line plus the body's `message` (e.g. "token lacks fs:admin" vs
  "outside the token's paths") still tells PUT/DELETE apart only partly. If the plan wants
  exact labels, add an optional `context: &str` to the helper (the plan's call, not done here).
- Imports to add: `use mindmount_proto::error::ErrorCode;` in moves.rs, acl.rs, anchors.rs,
  folders.rs, files_delete.rs, append.rs. links.rs already imports `ApiError, ErrorCode`.

---

## moves.rs

Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 48 | `assert_eq!(app.root().get_file("/a.md").await.status(), 404);` | NotFound (read of a moved-away path: `check_existing_file`, `src/store/access.rs:331`) | `common::assert_refused(app.root().get_file("/a.md").await, 404, ErrorCode::NotFound).await;` |
| 2 | 82-89 | `assert_eq!(\n        app.user("carol")\n            .get_file("/dst/moved/locked/c.md")\n            .await\n            .status(),\n        404,\n        "inner carrier kept"\n    );` | NotFound (`src/store/access.rs:229`, no read on the inner carrier) | `// inner carrier kept`<br>`common::assert_refused(app.user("carol").get_file("/dst/moved/locked/c.md").await, 404, ErrorCode::NotFound).await;` |
| 3 | 115 | `assert_eq!(mv(&app, "/a", "/a/inside", false).await.status(), 400);` | InvalidRequest, `src/store/moves.rs:341` ("cannot move a path into itself") | `common::assert_refused(mv(&app, "/a", "/a/inside", false).await, 400, ErrorCode::InvalidRequest).await;` |
| 4 | 116 | `assert_eq!(mv(&app, "/b.md", "/b.md", true).await.status(), 400);` | InvalidRequest, `src/store/moves.rs:341` (destination is same-or-descendant of source; checked before the overwrite branch) | `common::assert_refused(mv(&app, "/b.md", "/b.md", true).await, 400, ErrorCode::InvalidRequest).await;` |
| 5 | 117 | `assert_eq!(mv(&app, "/", "/z", false).await.status(), 400);` | InvalidRequest, `src/store/moves.rs:314` ("the root cannot be moved or replaced") | `common::assert_refused(mv(&app, "/", "/z", false).await, 400, ErrorCode::InvalidRequest).await;` |
| 6 | 118 | `assert_eq!(mv(&app, "/b.md", "/c.md", false).await.status(), 409);` | AlreadyExists, `src/store/moves.rs:370` (`Destination::File` without overwrite) | `common::assert_refused(mv(&app, "/b.md", "/c.md", false).await, 409, ErrorCode::AlreadyExists).await;` |
| 7 | 119-123 | `assert_eq!(\n        mv(&app, "/a", "/c.md", true).await.status(),\n        409,\n        "overwrite is file onto file only"\n    );` | AlreadyExists, `src/store/moves.rs:370` (source is a folder, so the overwrite arm does not match) | `// overwrite is file onto file only`<br>`common::assert_refused(mv(&app, "/a", "/c.md", true).await, 409, ErrorCode::AlreadyExists).await;` |
| 8 | 124-128 | `assert_eq!(\n        mv(&app, "/c.md", "/a", true).await.status(),\n        409,\n        "a folder is never overwritten"\n    );` | AlreadyExists, `src/store/moves.rs:370` (`Destination::Occupied`, from `check_destination` :144) | `// a folder is never overwritten`<br>`common::assert_refused(mv(&app, "/c.md", "/a", true).await, 409, ErrorCode::AlreadyExists).await;` |
| 9 | 129 | `assert_eq!(mv(&app, "/missing", "/z", false).await.status(), 404);` | NotFound, `src/store/moves.rs:109` (`Target::Hidden` source) | `common::assert_refused(mv(&app, "/missing", "/z", false).await, 404, ErrorCode::NotFound).await;` |
| 10 | 132 | `assert_eq!(app.root().get_file("/b.md").await.status(), 404);` | NotFound (`src/store/access.rs:331`) | `common::assert_refused(app.root().get_file("/b.md").await, 404, ErrorCode::NotFound).await;` |
| 11 | 144 | `assert_eq!(response.status(), 403);` | Forbidden (`src/store/subtree.rs:52`, "part of the subtree is not writable") | `common::assert_refused(response, 403, ErrorCode::Forbidden).await;` |
| 12 | 164-170 | `assert_eq!(\n        mv(&app, "/team-root", "/archive/p-1/team-root", false)\n            .await\n            .status(),\n        400,\n        "link would sit inside its target"\n    );` | InvalidRequest, `src/store/moves.rs:250` (`reject_link_inside_its_target`; obstructed, but root reads the obstruction so it is not concealed) | `// link would sit inside its target`<br>`common::assert_refused(mv(&app, "/team-root", "/archive/p-1/team-root", false).await, 400, ErrorCode::InvalidRequest).await;` |
| 13 | 198-202 | `assert_eq!(\n        app.user("bob").get_file("/dst/f.md").await.status(),\n        404,\n        "the replaced file's entries are gone"\n    );` | NotFound (`src/store/access.rs:229`) | `// the replaced file's entries are gone`<br>`common::assert_refused(app.user("bob").get_file("/dst/f.md").await, 404, ErrorCode::NotFound).await;` |
| 14 | 221 | `assert_eq!(response.status(), 400);` | InvalidPath, `src/store/moves.rs:187` (`check_rebased_lengths`: 3772 − 2 + 502 > 4096) | `common::assert_refused(response, 400, ErrorCode::InvalidPath).await;` |
| 15 | 289-297 | `for (from, to, case) in cases {\n        for overwrite in [false, true] {\n            assert_eq!(\n                move_as(&alice, from, to, overwrite).await.status(),\n                404,\n                "{case} (overwrite: {overwrite})"\n            );\n        }\n    }` | NotFound (`src/store/moves.rs:109`, `:148`, `src/store/access.rs:200/229`, or concealment `src/app.rs:146-151`) | `for (from, to, _case) in cases {\n        for overwrite in [false, true] {\n            common::assert_refused(move_as(&alice, from, to, overwrite).await, 404, ErrorCode::NotFound).await;\n        }\n    }` (drop the third tuple field from `cases` instead of `_case` if the label is not kept as data) |
| 16 | 298-304 | `for to in ["/implicit", "/anchored", "/secret.md"] {\n        assert_eq!(\n            mv(&app, "/mine.md", to, false).await.status(),\n            409,\n            "{to} exists for a caller who can see it"\n        );\n    }` | AlreadyExists, `src/store/moves.rs:370` | `for to in ["/implicit", "/anchored", "/secret.md"] {\n        // exists for a caller who can see it\n        common::assert_refused(mv(&app, "/mine.md", to, false).await, 409, ErrorCode::AlreadyExists).await;\n    }` |
| 17 | 323-329 | `assert_eq!(\n        move_as(&alice, "/team-root", "/projects/p-1/open/x", false)\n            .await\n            .status(),\n        404,\n        "the link's target is hidden from alice"\n    );` | NotFound (the `:250` error is concealed by `obstruction_answer`, `src/store/access.rs:313` → `src/app.rs:150`) | `// the link's target is hidden from alice`<br>`common::assert_refused(move_as(&alice, "/team-root", "/projects/p-1/open/x", false).await, 404, ErrorCode::NotFound).await;` |
| 18 | 330-335 | `assert_eq!(\n        mv(&app, "/team-root", "/projects/p-1/open/x", false)\n            .await\n            .status(),\n        400\n    );` | InvalidRequest, `src/store/moves.rs:250` | `common::assert_refused(mv(&app, "/team-root", "/projects/p-1/open/x", false).await, 400, ErrorCode::InvalidRequest).await;` |
| 19 | 355-361 | `assert_eq!(\n        move_as(&app.user("alice"), "/a.md", "/dst/f.md", true)\n            .await\n            .status(),\n        403,\n        "the moved file would inherit /dst, which alice cannot write"\n    );` | Forbidden (`src/store/moves.rs:171`) | `// the moved file would inherit /dst, which alice cannot write`<br>`common::assert_refused(move_as(&app.user("alice"), "/a.md", "/dst/f.md", true).await, 403, ErrorCode::Forbidden).await;` |
| 20 | 383-387 | `assert_eq!(\n        move_as(&alice, "/src", "/ro/src", false).await.status(),\n        403,\n        "a writable subtree into a read-only folder"\n    );` | Forbidden (`src/store/access.rs:232` via `check_destination` :156) | `// a writable subtree into a read-only folder`<br>`common::assert_refused(move_as(&alice, "/src", "/ro/src", false).await, 403, ErrorCode::Forbidden).await;` |
| 21 | 388-392 | `assert_eq!(\n        move_as(&alice, "/mine.md", "/ro/f.md", true).await.status(),\n        403,\n        "overwriting a readable file alice cannot write"\n    );` | Forbidden (`src/store/access.rs:232` via `src/store/moves.rs:356`) | `// overwriting a readable file alice cannot write`<br>`common::assert_refused(move_as(&alice, "/mine.md", "/ro/f.md", true).await, 403, ErrorCode::Forbidden).await;` |
| 22 | 449-455 | see token test below | Forbidden (`src/store/access.rs:84` / `:204`) | see below |
| 23 | 505 | `assert_eq!(moved.status(), 412);` | VersionConflict (`src/store/preconditions.rs:41`, "destination changed since it was read") | `common::assert_refused(moved, 412, ErrorCode::VersionConflict).await;` |
| 24 | 516 | `assert_eq!(moved.status(), 412);` | VersionConflict (`src/store/preconditions.rs:50`, "destination does not exist") | `common::assert_refused(moved, 412, ErrorCode::VersionConflict).await;` |
| 25 | 526 | `assert_eq!(without_overwrite.status(), 400);` | InvalidRequest, `src/api/tree_ops.rs:29` ("target_if_match needs overwrite: true") | `common::assert_refused(without_overwrite, 400, ErrorCode::InvalidRequest).await;` |
| 26 | 528 | `assert_eq!(malformed.status(), 400);` | InvalidRequest, `src/api/tree_ops.rs:35` ("malformed target_if_match") | `common::assert_refused(malformed, 400, ErrorCode::InvalidRequest).await;` |
| 27 | 553 | `assert_eq!(plain.status(), 404);` | NotFound (`src/store/access.rs:229` via `classify_target`) | `common::assert_refused(plain, 404, ErrorCode::NotFound).await;` |
| 28 | 554 | `assert_eq!(conditional.status(), 404);` | NotFound (same; the condition is never reached) | `common::assert_refused(conditional, 404, ErrorCode::NotFound).await;` |

### Token test (lines 449-463), written against the actor form

Per the addendum, `move_with_token` is replaced before this task by the actor form;
`move_as` already takes an actor, so the call is `move_as(&app.with_token(&scoped), from, to, false)`.
(`mv` takes `&TestApp`, so it is not the actor form here.)

Lines 449-455 (after the earlier task), R:

```rust
    let scoped_actor = app.with_token(&scoped);
    for (from, to, _case) in refused {
        common::assert_refused(
            move_as(&scoped_actor, from, to, false).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
```

Lines 460-463 stay a success check: `assert_eq!(move_as(&scoped_actor, "/a/f.md", "/a/moved.md", false).await.status(), 200);`

Exceptions: none.

R-tests-01 (discarded `put_text` that may not succeed): none. All discarded `put_text` in
moves.rs (38, 64, 112-114, 139-140, 154, 190-191, 218, 232-233, 249-250, 252, 254, 258, 315,
349-350, 377-379, 491, 501, 503, 513, 522, 534) are setup writes the test relies on; 218 (a
3,772-byte path) is under `MAX_PATH_BYTES` and the test asserts the file reads 200 at 223.

---

## links.rs

Skipped per brief: 134-145 (incl. 141), 181, 431-479 (incl. 462, 472). Imports already present.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 120-124 | `assert_eq!(\n        link(&app, "/a/sub/l", "/a", false).await.status(),\n        400,\n        "target is an ancestor"\n    );` | InvalidRequest, `src/store/links.rs:102` | `// target is an ancestor`<br>`common::assert_refused(link(&app, "/a/sub/l", "/a", false).await, 400, ErrorCode::InvalidRequest).await;` |
| 2 | 125 | `assert_eq!(link(&app, "/l", "/missing", false).await.status(), 404);` | NotFound, `src/store/links.rs:134` | `common::assert_refused(link(&app, "/l", "/missing", false).await, 404, ErrorCode::NotFound).await;` |
| 3 | 127 | `assert_eq!(link(&app, "/taken.md", "/a", false).await.status(), 409);` | AlreadyExists, `src/store/links.rs:99` | `common::assert_refused(link(&app, "/taken.md", "/a", false).await, 409, ErrorCode::AlreadyExists).await;` |
| 4 | 128-132 | `assert_eq!(\n        link(&app, "/a", "/a/f.md", false).await.status(),\n        409,\n        "path has descendants"\n    );` | AlreadyExists, `src/store/links.rs:99` (`has_descendants`) | `// path has descendants`<br>`common::assert_refused(link(&app, "/a", "/a/f.md", false).await, 409, ErrorCode::AlreadyExists).await;` |
| 5 | 177 | `assert_eq!(app.root().get_file("/alias.md").await.status(), 404);` | NotFound (`src/store/access.rs:331`) | `common::assert_refused(app.root().get_file("/alias.md").await, 404, ErrorCode::NotFound).await;` |
| 6 | 179 | `assert_eq!(unlink(&app.root(), "/real.md").await.status(), 400);` | InvalidRequest, `src/store/links.rs:194` ("path is not a link") | `common::assert_refused(unlink(&app.root(), "/real.md").await, 400, ErrorCode::InvalidRequest).await;` |
| 7 | 180 | `assert_eq!(unlink(&app.root(), "/missing").await.status(), 404);` | NotFound, `src/store/links.rs:195` | `common::assert_refused(unlink(&app.root(), "/missing").await, 404, ErrorCode::NotFound).await;` |
| 8 | 208 | `assert_eq!(denied.status(), 403);` | Forbidden (`src/auth/mod.rs:97`, AdminMutation) | `common::assert_refused(denied, 403, ErrorCode::Forbidden).await;` |
| 9 | 209 | `assert_eq!(unlink(&app.user("alice"), "/hidden/l").await.status(), 403);` | Forbidden (`src/auth/mod.rs:97`) | `common::assert_refused(unlink(&app.user("alice"), "/hidden/l").await, 403, ErrorCode::Forbidden).await;` |
| 10 | 276-282 | see token test | Forbidden (`src/store/access.rs:84` / `:204`) | see below |
| 11 | 283-289 | see token test | Forbidden | see below |
| 12 | 348-351 | `let hidden = stat(&alice, "/hidden/l").await;\n    assert_eq!(hidden.status(), 404, "the link itself is unreadable");\n    let body: serde_json::Value = hidden.json().await.unwrap();\n    assert_eq!(body["path"], "/hidden/l");` | NotFound (`src/store/listing.rs:311`) | `let hidden = stat(&alice, "/hidden/l").await;\n    // the link itself is unreadable\n    let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;\n    assert_eq!(error.path.as_deref(), Some("/hidden/l"));` |
| 13 | 352-356 | `assert_eq!(\n        stat(&alice, "/to-vault").await.status(),\n        404,\n        "the target is unreadable"\n    );` | NotFound | `// the target is unreadable`<br>`common::assert_refused(stat(&alice, "/to-vault").await, 404, ErrorCode::NotFound).await;` |
| 14 | 388 | `assert_eq!(stat_status("/a/out").await.unwrap().status(), 404);` | NotFound | see "Token test" below (actor form `scoped_actor.stat(..)`) |
| 15 | 389 | `assert_eq!(stat_status("/a/out/f.md").await.unwrap().status(), 403);` | Forbidden (`src/store/access.rs:204`, physical path outside `paths`) | see "Token test" below |

Optional (already checks the code, not counted): 499-501
`assert_eq!(written.status(), 400);\n    let error: ApiError = written.json().await.unwrap();\n    assert_eq!(error.code, ErrorCode::InvalidPath);`
→ `common::assert_refused(written, 400, ErrorCode::InvalidPath).await;` (then `ApiError` import is
unused in links.rs unless kept elsewhere: it is used only at 500, so drop it from the `use` line).

### Token test (lines 276-303), written against the actor form

Per the addendum, `status_with_token` is replaced before this task by actor calls. DELETE has an
actor helper already (`unlink(actor, path)`). POST has none in links.rs (`link` takes
`&TestApp` and always sends as root), so the earlier task must add one; assumed here as
`link_as(actor: &Actor<'_>, path, target, traverse) -> reqwest::Response` (with `link` becoming
`link_as(&app.root(), ..)`). If the earlier task names it differently, only the call changes.

R:

```rust
    let scoped_actor = app.with_token(&scoped);
    for (path, target, _case) in refused {
        common::assert_refused(
            link_as(&scoped_actor, path, target, false).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    for path in ["/secret/l", "/a/out/l"] {
        common::assert_refused(unlink(&scoped_actor, path).await, 403, ErrorCode::Forbidden)
            .await;
    }
```

Success checks 296-303 stay status checks:
`link_as(&scoped_actor, "/a/in", "/a/t.md", false).await.status() == 201` and
`unlink(&scoped_actor, "/a/in").await.status() == 204`.

Also 388/389 (`stat_status` closure over a bearer token): with `app.with_token` and
`Actor::stat`, R:

```rust
    let scoped_actor = app.with_token(&scoped);
    common::assert_refused(scoped_actor.stat("/a/out").await, 404, ErrorCode::NotFound).await;
    common::assert_refused(scoped_actor.stat("/a/out/f.md").await, 403, ErrorCode::Forbidden).await;
    let inside: EntryMeta = scoped_actor.stat("/a/in").await.json().await.unwrap();
```

(and delete the `stat_status` closure, 380-386).

Exceptions: none.

R-tests-01: none. Discarded `put_text` at 62, 110, 119, 126, 151, 174, 195, 309, 337, 338, 432,
433 are all setup writes that must succeed. (497 is captured and asserted 400.) Note, outside
R-tests-01's scope: discarded `link(..)` responses at 111, 175, 310, 311, 343-345 are also setup
that must succeed; and 367-375 discards a bearer-token PUT whose success the test needs.

---

## acl.rs

Skipped per brief: 240-256 (241, 246, 252), 316-323 (323). Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 69 | `assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);` | NotFound (`src/store/access.rs:229`) | `common::assert_refused(app.user("alice").get_file("/team/x.md").await, 404, ErrorCode::NotFound).await;` |
| 2 | 86-89 | `assert_eq!(\n        app.user("carol").get_file("/team/sub/y.md").await.status(),\n        404\n    );` | NotFound | `common::assert_refused(app.user("carol").get_file("/team/sub/y.md").await, 404, ErrorCode::NotFound).await;` |
| 3 | 100-104 | `assert_eq!(\n        app.user("dave").get_file("/team/sub/y.md").await.status(),\n        404,\n        "nested carrier kept"\n    );` | NotFound | `// nested carrier kept`<br>`common::assert_refused(app.user("dave").get_file("/team/sub/y.md").await, 404, ErrorCode::NotFound).await;` |
| 4 | 152 | `assert_eq!(app.user("alice").get_file("/secret.md").await.status(), 404);` | NotFound | `common::assert_refused(app.user("alice").get_file("/secret.md").await, 404, ErrorCode::NotFound).await;` |
| 5 | 153-156 | `assert_eq!(\n        app.user("bob").put_text("/secret.md", "y").await.status(),\n        403\n    );` | Forbidden (`src/store/access.rs:232`, "no write access") | `common::assert_refused(app.user("bob").put_text("/secret.md", "y").await, 403, ErrorCode::Forbidden).await;` |
| 6 | 159-163 | `assert_eq!(\n        app.user("alice").get_file("/secret.md").await.status(),\n        404,\n        "overwriting a file that is its own carrier keeps its ACL"\n    );` | NotFound | `// overwriting a file that is its own carrier keeps its ACL`<br>`common::assert_refused(app.user("alice").get_file("/secret.md").await, 404, ErrorCode::NotFound).await;` |
| 7 | 180-181 | `let root = acl_query(&app.root(), Method::DELETE, "/").await;\n    assert_eq!(root.status(), 400);` | InvalidRequest, `src/store/acl.rs:322` ("the root is always a carrier") | `let root = acl_query(&app.root(), Method::DELETE, "/").await;\n    common::assert_refused(root, 400, ErrorCode::InvalidRequest).await;` |
| 8 | 182-185 | `let not_a_carrier = acl_query(&app.root(), Method::DELETE, "/nothing").await;\n    assert_eq!(not_a_carrier.status(), 400);\n    let error: serde_json::Value = not_a_carrier.json().await.unwrap();\n    assert_eq!(error["path"], "/nothing", "errors name the requested path");` | InvalidRequest, `src/store/acl.rs:329` ("path is not an ACL carrier") | `let not_a_carrier = acl_query(&app.root(), Method::DELETE, "/nothing").await;\n    let error = common::assert_refused(not_a_carrier, 400, ErrorCode::InvalidRequest).await;\n    assert_eq!(\n        error.path.as_deref(),\n        Some("/nothing"),\n        "errors name the requested path"\n    );` |
| 9 | 221-222 | `let too_many = set_acl(&app, "/x", entries(1_001)).await;\n    assert_eq!(too_many.status(), 413);` | TooLarge, `src/store/acl.rs:28` (`validate_entries`; the ~80 KB body is well under axum's 2 MB default `Json` limit, so not a body-limit rejection) | `let too_many = set_acl(&app, "/x", entries(1_001)).await;\n    common::assert_refused(too_many, 413, ErrorCode::TooLarge).await;` |
| 10 | 275-281 | `for entries in invalid {\n        assert_eq!(\n            set_acl(&app, "/x", entries.clone()).await.status(),\n            400,\n            "{entries:?}"\n        );\n    }` | InvalidRequest for all six (`src/store/acl.rs`: write_without_read :48, tenant_not_star :53, empty id :35, 513-byte id :38, NUL :43, duplicate :58) | `for entries in invalid {\n        common::assert_refused(set_acl(&app, "/x", entries).await, 400, ErrorCode::InvalidRequest).await;\n    }` (the `.clone()` existed only for the label; with no label it can go). No table column needed: one code for all rows. |
| 11 | 341 | `assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);` | NotFound | `common::assert_refused(app.user("alice").get_file("/team/x.md").await, 404, ErrorCode::NotFound).await;` |
| 12 | 360 | `assert_eq!(through_link.status(), 403);` | Forbidden (`src/auth/mod.rs:97`, AdminScope / AdminMutation) | `common::assert_refused(through_link, 403, ErrorCode::Forbidden).await;` |
| 13 | 361 | `assert_eq!(missing.status(), 403);` | Forbidden (`src/auth/mod.rs:97`) | `common::assert_refused(missing, 403, ErrorCode::Forbidden).await;` |
| 14 | 364 | `assert_eq!(through_link.status(), 403);` | Forbidden (`src/auth/mod.rs:97`) | `common::assert_refused(through_link, 403, ErrorCode::Forbidden).await;` |
| 15 | 439-447 | see token test | Forbidden (`src/store/access.rs:84` / `:204`, or obstruction answer `:298`) | see below |

Note on 357-362: `through_link` and `missing` are both bound before the asserts; with
`assert_refused` consuming the response, keep the binding order (both requests first, then
the two `assert_refused` calls) — the point of the test is that the two answers are the same.
A stronger, cheap check: compare the two bodies' `code` and `message`:
`let a = common::assert_refused(through_link, 403, ErrorCode::Forbidden).await; let b = common::assert_refused(missing, 403, ErrorCode::Forbidden).await; assert_eq!(a.message, b.message);` (optional).

### Token test (lines 439-468), written against the actor form

Per the addendum, `status_with_token` is replaced before this task by `set_acl_as` (PUT) and
`acl_query` (GET, DELETE) on `app.with_token(&scoped)`. R for the refusal loop:

```rust
    let scoped_actor = app.with_token(&scoped);
    for path in outside {
        common::assert_refused(
            set_acl_as(&scoped_actor, path, vec![user("bob", true)]).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        for method in [Method::GET, Method::DELETE] {
            common::assert_refused(
                acl_query(&scoped_actor, method, path).await,
                403,
                ErrorCode::Forbidden,
            )
            .await;
        }
    }
```

If the earlier task kept a single `for method in [PUT, GET, DELETE]` loop with a `match` that
yields the response, the change is only `assert_eq!(<call>.status(), 403, ..)` →
`common::assert_refused(<call>, 403, ErrorCode::Forbidden).await`. The success table 458-468
(200/200/204) stays status-only.

Exceptions: none.

R-tests-01: none. Discarded `put_text` at 59, 77, 78, 150, 158, 329, 350 are setup writes that
must succeed (158 is root overwriting; the test then checks the ACL survived). 154 is asserted
(row 5). Outside R-tests-01's scope: discarded `set_acl(..)` at 79-81, 151, 191, 291 are setup
that must succeed.

---

## anchors.rs

Skipped per brief: 149-156 (156). Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 74 | `assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);` | NotFound (`src/store/access.rs:229`) | `common::assert_refused(app.user("alice").get_file("/team/x.md").await, 404, ErrorCode::NotFound).await;` |
| 2 | 145 | `assert_eq!(put_anchor(&app, "/f.md", None).await.status(), 400);` | InvalidRequest, `src/store/anchors.rs:129` ("path is not a folder") | `common::assert_refused(put_anchor(&app, "/f.md", None).await, 400, ErrorCode::InvalidRequest).await;` |
| 3 | 146 | `assert_eq!(delete_anchor(&app, "/").await.status(), 400);` | InvalidRequest, `src/store/anchors.rs:203` ("the root anchor cannot be removed") | `common::assert_refused(delete_anchor(&app, "/").await, 400, ErrorCode::InvalidRequest).await;` |
| 4 | 147 | `assert_eq!(delete_anchor(&app, "/f.md").await.status(), 400);` | InvalidRequest, `src/store/anchors.rs:210` ("path is not an anchor") | `common::assert_refused(delete_anchor(&app, "/f.md").await, 400, ErrorCode::InvalidRequest).await;` |
| 5 | 148 | `assert_eq!(delete_anchor(&app, "/missing").await.status(), 400);` | InvalidRequest, `src/store/anchors.rs:210` | `common::assert_refused(delete_anchor(&app, "/missing").await, 400, ErrorCode::InvalidRequest).await;` |
| 6 | 164 | `assert_eq!(delete_anchor(&app, "/team").await.status(), 400);` | InvalidRequest, `src/store/anchors.rs:212` ("links point at this anchor; delete them first") | `common::assert_refused(delete_anchor(&app, "/team").await, 400, ErrorCode::InvalidRequest).await;` |
| 7 | 187 | `assert_eq!(denied.status(), 403);` | Forbidden (`src/auth/mod.rs:97`) | `common::assert_refused(denied, 403, ErrorCode::Forbidden).await;` |
| 8 | 249-257 | see token test | Forbidden (`src/store/access.rs:84` / `:204` / `:298`) | see below |

### Token test (lines 249-279), written against the actor form

Per the addendum, `anchor_status_with_token` is replaced before this task by the module's
actor-taking helper. anchors.rs has none today (`put_anchor` / `delete_anchor` take `&TestApp`
and send as root), so the earlier task must make them take an actor; assumed here as
`put_anchor(actor: &Actor<'_>, path, snapshots)` and `delete_anchor(actor: &Actor<'_>, path)`
(rows 2-6 above then read `put_anchor(&app.root(), ..)` / `delete_anchor(&app.root(), ..)`).
Note the old helper sent `Some(false)` on PUT; keep that.

R:

```rust
    let scoped_actor = app.with_token(&scoped);
    for path in ["/secret", "/secret/f.md/x", "/a/out", "/b"] {
        common::assert_refused(
            put_anchor(&scoped_actor, path, Some(false)).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        common::assert_refused(
            delete_anchor(&scoped_actor, path).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
```

Success checks 272-279 stay status checks (200 / 204) on the same actor calls.

Exceptions: none.

R-tests-01: none (48, 49, 50, 58, 174, 210 are setup writes that must succeed; 210 feeds the
snapshot count at 211). Outside scope: 46 discards a `put_anchor` and 68-73 discards a
`PUT /v1/acl`, both setup that must succeed (74 depends on the ACL).

---

## folders.rs

Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 141 | `assert_eq!(delete_folder(app.user("alice"), "/e").await.status(), 403);` | Forbidden (`src/store/subtree.rs:52`) | `common::assert_refused(delete_folder(app.user("alice"), "/e").await, 403, ErrorCode::Forbidden).await;` |
| 2 | 183 | `assert_eq!(delete_folder(app.root(), "/").await.status(), 400);` | InvalidRequest, `src/store/folders.rs:54` ("the root cannot be deleted") | `common::assert_refused(delete_folder(app.root(), "/").await, 400, ErrorCode::InvalidRequest).await;` |
| 3 | 184 | `assert_eq!(delete_folder(app.root(), "/f.md").await.status(), 400);` | InvalidRequest, `src/store/folders.rs:44` ("path is a file; use DELETE /v1/files") | `common::assert_refused(delete_folder(app.root(), "/f.md").await, 400, ErrorCode::InvalidRequest).await;` |
| 4 | 185 | `assert_eq!(delete_folder(app.root(), "/ref").await.status(), 400);` | InvalidRequest, `src/store/folders.rs:44` ("path is a link; use DELETE /v1/links") | `common::assert_refused(delete_folder(app.root(), "/ref").await, 400, ErrorCode::InvalidRequest).await;` |
| 5 | 186 | `assert_eq!(delete_folder(app.root(), "/missing").await.status(), 404);` | NotFound, `src/store/folders.rs:50` | `common::assert_refused(delete_folder(app.root(), "/missing").await, 404, ErrorCode::NotFound).await;` |
| 6 | 216-218 | `for (path, case) in cases {\n        assert_eq!(delete_folder(alice(), path).await.status(), 404, "{case}");\n    }` | NotFound (`src/store/folders.rs:50`, `src/store/access.rs:200/229`) | `for (path, _case) in cases {\n        common::assert_refused(delete_folder(alice(), path).await, 404, ErrorCode::NotFound).await;\n    }` |
| 7 | 227 | `assert_eq!(delete_folder(app.root(), "/secret.md").await.status(), 400);` | InvalidRequest, `src/store/folders.rs:44` (file) | `common::assert_refused(delete_folder(app.root(), "/secret.md").await, 400, ErrorCode::InvalidRequest).await;` |
| 8 | 228-231 | `assert_eq!(\n        delete_folder(app.root(), "/hidden-dir/ref").await.status(),\n        400\n    );` | InvalidRequest, `src/store/folders.rs:44` (link) | `common::assert_refused(delete_folder(app.root(), "/hidden-dir/ref").await, 400, ErrorCode::InvalidRequest).await;` |
| 9 | 271-277 | see token test | Forbidden (`src/store/access.rs:84` / `:204`) | see below |

### Token test (lines 271-282), written against the actor form

Per the addendum, `delete_folder_with_token` is replaced before this task by
`delete_folder(app.with_token(&scoped), path)` (`delete_folder` takes `Actor<'_>` by value).
After that, `StatusCode` in `use reqwest::{Method, StatusCode};` (line 8) is unused; the earlier
task or this one drops it.

R:

```rust
    for (path, _case) in refused {
        common::assert_refused(
            delete_folder(app.with_token(&scoped), path).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
```

Line 282 stays a success check:
`assert_eq!(delete_folder(app.with_token(&scoped), "/a/in").await.status(), 200);`

Exceptions: none.

R-tests-01: none (36, 75, 76, 122, 123, 152, 180, 181, 197, 199, 201, 203 are setup writes that
must succeed). Outside scope: `app.link(..)` at 89, 153-155, 182 is a helper, not `put_text`.

---

## files_delete.rs

Skipped per brief: 47-54. Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 11 | `assert_eq!(app.root().get_file("/a.md").await.status(), 404);` | NotFound (`src/store/access.rs:331`) | `common::assert_refused(app.root().get_file("/a.md").await, 404, ErrorCode::NotFound).await;` |
| 2 | 33 | `assert_eq!(response.status(), 412);` | VersionConflict (`src/store/files.rs:104` → `src/store/preconditions.rs:41`) | `common::assert_refused(response, 412, ErrorCode::VersionConflict).await;` |
| 3 | 41 | `assert_eq!(app.root().delete_file("/dir").await.status(), 409);` | IsADirectory, `src/store/access.rs:330` (`check_existing_file`, root sees the anchor) | `common::assert_refused(app.root().delete_file("/dir").await, 409, ErrorCode::IsADirectory).await;` |
| 4 | 45 | `assert_eq!(app.root().delete_file("/alias.md").await.status(), 400);` | InvalidRequest, `src/store/files.rs:96` ("path is a link; use DELETE /v1/links") | `common::assert_refused(app.root().delete_file("/alias.md").await, 400, ErrorCode::InvalidRequest).await;` |
| 5 | 91 | `assert_eq!(app.root().delete_file("/nope.md").await.status(), 404);` | NotFound (`src/store/access.rs:331`) | `common::assert_refused(app.root().delete_file("/nope.md").await, 404, ErrorCode::NotFound).await;` |
| 6 | 96-99 | `assert_eq!(\n        app.user("alice").delete_file("/secret/x.md").await.status(),\n        404\n    );` | NotFound (`src/store/access.rs:229`) | `common::assert_refused(app.user("alice").delete_file("/secret/x.md").await, 404, ErrorCode::NotFound).await;` |
| 7 | 100 | `assert_eq!(app.user("alice").delete_file("/secret").await.status(), 404);` | NotFound (`src/store/access.rs:331`: unreadable anchor, nothing readable below) | `common::assert_refused(app.user("alice").delete_file("/secret").await, 404, ErrorCode::NotFound).await;` |
| 8 | 104 | `assert_eq!(app.root().delete_file("/folder").await.status(), 409);` | IsADirectory, `src/store/access.rs:330` (implicit folder) | `common::assert_refused(app.root().delete_file("/folder").await, 409, ErrorCode::IsADirectory).await;` |

No status-only helpers. Exceptions: none.

R-tests-01: none (9, 25, 43, 73, 93, 103 are setup writes that must succeed).

---

## append.rs

Add `use mindmount_proto::error::ErrorCode;`.

| # | Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|---|
| 1 | 135 | `assert_eq!(append(&app.root(), "/f.md", None, "b").await.status(), 400);` | InvalidRequest, `src/api/files.rs:735` ("append needs If-Match") | `common::assert_refused(append(&app.root(), "/f.md", None, "b").await, 400, ErrorCode::InvalidRequest).await;` |
| 2 | 144 | `assert_eq!(create_only.status(), 400);` | InvalidRequest, `src/api/files.rs:735` (`If-None-Match: *` parses to `CreateOnly`, not `IfMatch`) | `common::assert_refused(create_only, 400, ErrorCode::InvalidRequest).await;` |
| 3 | 146-151 | `assert_eq!(\n        append(&app.root(), "/f.md", Some(&etag), "b")\n            .await\n            .status(),\n        412\n    );` | VersionConflict (`src/api/files.rs:639`, `changed_since_read`) | `common::assert_refused(append(&app.root(), "/f.md", Some(&etag), "b").await, 412, ErrorCode::VersionConflict).await;` |
| 4 | 158-163 | `assert_eq!(\n        append(&app.root(), "/nope.md", Some(tag), "b")\n            .await\n            .status(),\n        404\n    );` | NotFound (`src/store/access.rs:331`) | `common::assert_refused(append(&app.root(), "/nope.md", Some(tag), "b").await, 404, ErrorCode::NotFound).await;` |
| 5 | 165-168 | `assert_eq!(\n        append(&app.root(), "/dir", Some(tag), "b").await.status(),\n        409\n    );` | IsADirectory, `src/store/access.rs:330` (`load_for_append` → `check_existing_file` runs before the ETag compare) | `common::assert_refused(append(&app.root(), "/dir", Some(tag), "b").await, 409, ErrorCode::IsADirectory).await;` |
| 6 | 172-177 | `assert_eq!(\n        append(&app.user("alice"), "/private/s.md", Some(&etag), "b")\n            .await\n            .status(),\n        404\n    );` | NotFound (`src/store/access.rs:229`) | `common::assert_refused(append(&app.user("alice"), "/private/s.md", Some(&etag), "b").await, 404, ErrorCode::NotFound).await;` |
| 7 | 186 | `assert_eq!(plain_post.status(), 400);` | InvalidRequest, `src/api/files.rs:732` ("POST on a file needs ?append"; `Query<AppendQuery>` accepts an empty query since its one field is `Option`) | `common::assert_refused(plain_post, 400, ErrorCode::InvalidRequest).await;` |
| 8 | 194 | `assert_eq!(response.status(), 413);` | TooLarge, `src/api/files.rs:67` (`reject_oversize`, 90 + 20 > 100; the route takes a raw `Body`, so no axum body limit) | `common::assert_refused(response, 413, ErrorCode::TooLarge).await;` |
| 9 | 245 | `assert_eq!(put.status(), 412);` | VersionConflict (either the stale `If-Match`, `src/store/preconditions.rs:41`, or the reused key, `src/store/idempotency.rs:142`; both are `version_conflict`) | `common::assert_refused(put, 412, ErrorCode::VersionConflict).await;` |

Not a 4xx, left alone: 128 `assert_eq!(response.status(), 500);` (out of R-tests-02's scope; could
become `assert_refused(response, 500, ErrorCode::Internal)` if the helper is not restricted to 4xx).

Exceptions: none.

R-tests-01: none. Discarded `put_text` at 145 (overwrite that makes the ETag stale; the 412 at
146-151 depends on it succeeding) and 164 (setup) must succeed.

---

## Counts

| Module | Sites converted | Helpers needed | Exceptions | R-tests-01 keep-`put_text` |
|---|---|---|---|---|
| moves.rs | 28 | none (token loop uses `move_as(&app.with_token(..))`) | 0 | none |
| links.rs | 15 (+1 optional at 499-501) | needs `link_as(actor, ..)` from the earlier task | 0 | none |
| acl.rs | 15 | none (`set_acl_as` / `acl_query` on `with_token`) | 0 | none |
| anchors.rs | 8 | needs actor-taking `put_anchor` / `delete_anchor` from the earlier task | 0 | none |
| folders.rs | 9 | none (`delete_folder(app.with_token(..))`) | 0 | none |
| files_delete.rs | 8 | none | 0 | none |
| append.rs | 9 | none | 0 (one 500 noted, out of scope) | none |

A "site" counts one assertion line, a loop counts once.

---

# Appendix S-C: R-tests-02 sites — files_read, files_write, edit, batch, browse, concealment, search, tree

(Line numbers at `ec1aacb`. Used by Task S17 with the adjustments listed there.)

All paths are relative to `crates/mindmount-server/`. Line numbers are those of the current tree
(branch `docs/quality-pass-spec`). The addendum helpers (`app.with_token`, `Actor::{stat, list,
edit, move_path, seed_text}`) are used where a rewritten line touches them anyway.

Evidence used throughout (server):

| Ref | Produces |
|---|---|
| `src/store/access.rs:84` | `check_requested_path`: `forbidden(OUTSIDE_PATHS)` (requested path outside the token's `paths`) |
| `src/store/access.rs:200` | `check_route`: `not_found(requested)` (a link on the way is unreadable) |
| `src/store/access.rs:204` | `check_route`: `forbidden(OUTSIDE_PATHS)` (physical path outside `paths`) |
| `src/store/access.rs:229` | `check_carrier`: `not_found(requested)` (carrier unreadable) |
| `src/store/access.rs:232` | `check_carrier`: `forbidden("no write access")` |
| `src/store/access.rs:298` / `:304` / `:313` | `obstruction_answer`: `forbidden` / concealed `not_found` (link carrier) / concealed `not_found` (obstructing node) |
| `src/store/access.rs:330` / `:331` | `check_existing_file`: `is_a_directory` (visible folder) / `not_found` |
| `src/store/write.rs:137` / `:138` / `:144` / `:232` | `check_file_write`: `is_a_directory` / `not_found` / `is_a_directory` (readable node below); `reject_nodes_below`: `is_a_directory` obstructed (concealed to `not_found` for a caller who cannot see the node) |
| `src/store/resolver.rs:130` | `not_a_directory` obstructed by a file ancestor |
| `src/store/resolver.rs:212` | `link_loop` obstructed by the first link |
| `src/app.rs:146`, `:151` | concealment middleware: `Obstruction::concealed()` = `not_found` at the requested path |
| `src/store/preconditions.rs:41` / `:47` / `:50` | `version_conflict` (changed / already exists / does not exist) |
| `src/api/headers.rs:81` | read `If-Match` mismatch: `changed_since_read()` = `version_conflict` |
| `src/store/edit.rs:36` / `:39` / `:45` / `:54` / `:57` | edit: `invalid_request` old not found / ambiguous; `too_large`; `invalid_request` empty old / NUL in new |
| `src/store/edit.rs:139` / `:142` | `validate_metadata`: `invalid_request` not an object / `too_large` |
| `src/store/files.rs:64` | `read_text`: `invalid_request("file is not UTF-8 text")` |
| `src/store/external_key.rs:16` / `:19` | `invalid_request` empty / too long external key |
| `src/store/listing.rs:311` | `list`: `not_found(path)` (folder not visible) |
| `src/store/node.rs:235` | `stat`: `not_found(path)` (`Target::Hidden`) |
| `src/store/search.rs:121` / `:127` / `:134` | `open_search_root` (glob, grep, tree): `check_requested_path` / `not_found` / `not_a_directory` obstructed |
| `src/store/search.rs:544` | `invalid_request("invalid regex")` |
| `src/store/batch/write.rs:44` / `:49` / `:79` / `:90` / `:158` / `:243` / `:275` | batch: `too_large` content / `invalid_request` NUL / duplicate path / `is_a_directory` nesting / `invalid_request` same physical file / `external_key_conflict` / `is_a_directory` physical nesting |
| `src/store/batch/read.rs:71` / `:73` / `:82` / `:409` / `:411` | read-batch: `invalid_request` ambiguous target / cursor in paths mode; `too_large` too many paths; `invalid_path` cursor; `invalid_request` cursor not under prefix |
| `src/store/batch/lookup.rs:25` | lookup: `too_large` |
| `src/store/external_key.rs:50`, `:59` | `external_key_conflict` (precheck / unique-index violation) |

**No axum rejections in these modules.** Every 4xx below comes from an `AppError`. The only
non-`AppError` cases are HEAD answers: hyper sends no body on HEAD, so `assert_refused` (which
parses the body) cannot be used. Evidence: `concealment.rs:145` already skips the body for
`Route::Head`. Only `src/api/admin.rs:55-59` maps a `JsonRejection`; no handler in these
modules does, but no site here sends a malformed body either.

**Imports.** Each module that gains `ErrorCode` needs `use mindmount_proto::error::ErrorCode;`
(files_read.rs and batch.rs have it already; concealment.rs also needs `ApiError`).

**Lost loop labels.** `assert_refused` takes no label, so loop sites lose their `"{route}"` /
`"{path}"` text. The body it prints names the path for every `not_found`; for `forbidden` (no
path) the default here is to accept it.

---

## files_read.rs

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 121 | `assert_eq!(app.root().get_file("/missing.md").await.status(), 404);` | NotFound, access.rs:331 | `common::assert_refused(app.root().get_file("/missing.md").await, 404, ErrorCode::NotFound).await;` |
| 125 | `assert_eq!(folder.status(), 409);` | IsADirectory, access.rs:330 (anchor `/dir`, root sees it) | `common::assert_refused(folder, 409, ErrorCode::IsADirectory).await;` |
| 127 | `assert_eq!(app.user("alice").get_file("/dir/x.md").await.status(), 404);` | NotFound, access.rs:229 | `common::assert_refused(app.user("alice").get_file("/dir/x.md").await, 404, ErrorCode::NotFound).await;` |
| 141 | `assert_eq!(visible.status(), 409);` | IsADirectory, access.rs:330 | `common::assert_refused(visible, 409, ErrorCode::IsADirectory).await;` |
| 143 | `assert_eq!(hidden.status(), 404);` | NotFound, access.rs:331 | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 215-217 | `assert_eq!(hidden.status(), 404);` + `let body: serde_json::Value = hidden.json().await.unwrap();` + `assert_eq!(body["path"], "/hid/l/sub");` | NotFound, access.rs:200 (link `/hid/l` unreadable, via `folder_visibility`) | see block A |
| 220-222 | `assert_eq!(visible.status(), 409);` + `let body: serde_json::Value = visible.json().await.unwrap();` + `assert_eq!(body["path"], "/pub/l/sub");` | IsADirectory, access.rs:330 | see block A |
| 242 | `assert_eq!(get(narrow, "/hid/l/sub").await.status(), 404);` | NotFound, access.rs:200 (link checked before the physical path) | `common::assert_refused(get(narrow, "/hid/l/sub").await, 404, ErrorCode::NotFound).await;` |
| 244 | `assert_eq!(get(wide, "/pub/l/sub").await.status(), 409);` | IsADirectory, access.rs:330 | `common::assert_refused(get(wide, "/pub/l/sub").await, 409, ErrorCode::IsADirectory).await;` |
| 298 | `assert_eq!(missing.status(), 404);` | NotFound, access.rs:331 (access runs before If-Match) | `common::assert_refused(missing, 404, ErrorCode::NotFound).await;` |
| 309 | `assert_eq!(hidden.status(), 404);` | NotFound, access.rs:229 | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |

Block A (215-222):

```rust
    let hidden = app.user("alice").get_file("/hid/l/sub").await;
    let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    assert_eq!(error.path.as_deref(), Some("/hid/l/sub"));

    let visible = app.user("alice").get_file("/pub/l/sub").await;
    let error = common::assert_refused(visible, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.path.as_deref(), Some("/pub/l/sub"));
```

Optional (already checks the code): 285-287 can become
`common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;` (headers.rs:81); it
loses the `"{headers:?}"` label. Optional: the local `get` closure at 235-239 can become
`app.with_token(&narrow).get_file(..)`.

Exceptions:
- 150 `assert_eq!(head.status(), 409);` stays status-only: HEAD has no body (would be IsADirectory).
- 290 `assert_eq!(stale_head.status(), 412);` stays status-only: HEAD has no body (would be VersionConflict).

R-tests-01: none (35, 79, 106, 126, 137, 138, 172, 279, 300 all expect success).

---

## files_write.rs

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 60 | `assert_eq!(create_only.status(), 412);` | VersionConflict, preconditions.rs:47 | `common::assert_refused(create_only, 412, ErrorCode::VersionConflict).await;` |
| 69 | `assert_eq!(stale.status(), 412);` | VersionConflict, preconditions.rs:41 | `common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;` |
| 98-102 | `assert_eq!(hidden.status(), 404, "alice must not learn that /secret.md is a file");` (multi-line) | NotFound: resolver.rs:130 concealed by app.rs:146/151 (access.rs:313) | `// Alice must not learn that /secret.md is a file.` + `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 117-121 | `assert_eq!(hidden.status(), 404, "alice must not learn that /d has contents");` | NotFound: write.rs:232 (obstructed `is_a_directory`) concealed by app.rs | `// Alice must not learn that /d has contents.` + `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 168-174 | `assert_eq!(app.user("alice").put_text("/private/x.md", "x").await.status(), 404);` | NotFound, access.rs:229 (via write.rs `check_file_write` -> `check_carrier`) | `common::assert_refused(app.user("alice").put_text("/private/x.md", "x").await, 404, ErrorCode::NotFound).await;` |
| 199-205 | `assert_eq!(app.user("alice").put_text("/secret.md", "v3").await.status(), 404);` | NotFound, access.rs:229 | `common::assert_refused(app.user("alice").put_text("/secret.md", "v3").await, 404, ErrorCode::NotFound).await;` |
| 420-425 | `assert_eq!(hidden.status(), 404, "alice can read /shared/f.md but not the link that leads to it");` | NotFound: resolver.rs:130 concealed, access.rs:304 (link carrier) | `// Alice can read /shared/f.md but not the link that leads to it.` + `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |

Already checking the code (not converted, optional tightening): 77-81 (`not_a_directory`, could
be `common::assert_refused(under_file, 409, ErrorCode::NotADirectory).await;`), 156-160, 296-301,
336-340, 472-476. 84-88, 103-107, 122-126, 278-281, 427-430 check the code but not the status;
each could become `common::assert_refused(<resp>, 409, ErrorCode::<code>).await;`.

Exceptions: none.

R-tests-01: none (51, 75, 83, 94, 113, 184, 241, 242, 365 all expect success).

---

## edit.rs

Imports: add `use mindmount_proto::error::ErrorCode;`.

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 54-59 | `assert_eq!(send(app.root(), &edit("/a.md", "x", "z", false, None)).await.status(), 400);` | InvalidRequest, store/edit.rs:39 (ambiguous) | `common::assert_refused(send(app.root(), &edit("/a.md", "x", "z", false, None)).await, 400, ErrorCode::InvalidRequest).await;` |
| 60-65 | `... edit("/a.md", "nope", "z", false, None) ... 400` | InvalidRequest, store/edit.rs:36 | `common::assert_refused(send(app.root(), &edit("/a.md", "nope", "z", false, None)).await, 400, ErrorCode::InvalidRequest).await;` |
| 66-71 | `... edit("/a.md", "", "z", false, None) ... 400` | InvalidRequest, store/edit.rs:54 | `common::assert_refused(send(app.root(), &edit("/a.md", "", "z", false, None)).await, 400, ErrorCode::InvalidRequest).await;` |
| 72-77 | `... edit("/a.md", "y", "z", false, Some(99)) ... 412` | VersionConflict, preconditions.rs:41 | `common::assert_refused(send(app.root(), &edit("/a.md", "y", "z", false, Some(99))).await, 412, ErrorCode::VersionConflict).await;` |
| 95 | `assert_eq!(response.status(), 400);` | InvalidRequest, store/edit.rs:57 | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;` |
| 163-168 | `assert_eq!(send(app.root(), &edit("/b.bin", "x", "y", false, None)).await.status(), 400);` | InvalidRequest, store/files.rs:64 (non-UTF-8 content is a blob) | `common::assert_refused(send(app.root(), &edit("/b.bin", "x", "y", false, None)).await, 400, ErrorCode::InvalidRequest).await;` |
| 182 | `assert_eq!(response.status(), 409, "{folder} is a visible folder");` | IsADirectory, access.rs:330 (store/edit.rs:85) | `common::assert_refused(response, 409, ErrorCode::IsADirectory).await;` |
| 186 | `assert_eq!(hidden.status(), 404);` | NotFound, access.rs:331 | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 187 | `assert_eq!(missing.status(), 404);` | NotFound, access.rs:331 | `common::assert_refused(missing, 404, ErrorCode::NotFound).await;` |
| 195 | `assert_eq!(response.status(), 413);` | TooLarge, store/edit.rs:45 | `common::assert_refused(response, 413, ErrorCode::TooLarge).await;` |
| 236 | `assert_eq!(response.status(), 404, "{path}");` | NotFound, access.rs:200 | `common::assert_refused(response, 404, ErrorCode::NotFound).await;` |
| 277 | `assert_eq!(response.status(), 403, "{refused}");` | Forbidden: access.rs:84 for `/b.md`, `/b.md/x` (tree_ops `edit_handler` `check_requested_path`); access.rs:204 for `/a/out/t.md` | `common::assert_refused(response, 403, ErrorCode::Forbidden).await;` |
| 339 | `assert_eq!(patch_metadata(app.root(), &body).await.status(), 412);` | VersionConflict, preconditions.rs:41 | `common::assert_refused(patch_metadata(app.root(), &body).await, 412, ErrorCode::VersionConflict).await;` |
| 352 | `assert_eq!(patch_metadata(app.root(), &body).await.status(), 400);` | InvalidRequest, store/edit.rs:139 | `common::assert_refused(patch_metadata(app.root(), &body).await, 400, ErrorCode::InvalidRequest).await;` |
| 359 | `assert_eq!(patch_metadata(app.root(), &huge).await.status(), 413);` | TooLarge, store/edit.rs:142 (100 kB > `metadata_max_bytes` 64 KiB; the route has axum's default 2 MB body limit, not hit) | `common::assert_refused(patch_metadata(app.root(), &huge).await, 413, ErrorCode::TooLarge).await;` |
| 389 | `assert_eq!(response.status(), 409, "{folder}");` | IsADirectory, access.rs:330 (store/edit.rs:171) | `common::assert_refused(response, 409, ErrorCode::IsADirectory).await;` |
| 394 | `assert_eq!(response.status(), 404, "{path}");` | NotFound, access.rs:331 | `common::assert_refused(response, 404, ErrorCode::NotFound).await;` |
| 411 | `assert_eq!(response.status(), 404, "{path}");` | NotFound, access.rs:200 | `common::assert_refused(response, 404, ErrorCode::NotFound).await;` |
| 444 | `assert_eq!(response.status(), 403, "{refused}");` | Forbidden, access.rs:84 / :204 as at 277 | `common::assert_refused(response, 403, ErrorCode::Forbidden).await;` |

With the addendum helpers, `send(actor, body)` (27-34) is `actor.edit(body)`; the replacements
above work with either.

Exceptions: none.

R-tests-01: none (39, 53, 93, 125-127, 174, 175, 193, 213, 226, 326, 345, 370, 380, 381, 401 all
expect success).

---

## batch.rs

### The `error_of` rewrite

`error_of` (39-47) returns `(u16, String, Option<u64>)`. Every call site becomes
`common::assert_refused(response, status, code)` and, where an index is checked, an assertion
on the returned `ApiError::item_index` (`Option<usize>`, so the literal stays `Some(n)`).
Delete `error_of` once 1376 is rewritten too; 1376 is inside the skipped range 1364-1377 (the
other task must not use `error_of` either, or the deletion waits for it).

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 110-115 | `let (status, code, index) = error_of(batch(&app, vec![item("/new.md", "n"), stale]).await).await;` + `assert_eq!((status, code.as_str(), index), (412, "version_conflict", Some(1)));` | VersionConflict, preconditions.rs:41 | B1 |
| 125-127 | `let (_, code, index) = error_of(...item("/a.md", "x"), item("/a.md/b.md", "y")...)` + `assert_eq!((code.as_str(), index), ("is_a_directory", Some(0)));` | IsADirectory 409, batch/write.rs:90 | B2 |
| 128-130 | `... item("/d.md", "x"), item("/d.md", "y") ...` + `("invalid_request", Some(1))` | InvalidRequest 400, batch/write.rs:79 | B2 |
| 132-133 | `let (status, _, index) = error_of(batch(&app, vec![item("/big.md", &huge)]).await).await;` + `assert_eq!((status, index), (413, Some(0)));` | TooLarge, batch/write.rs:44 | B2 |
| 134-139 | `... item("/ok.md", "x"), item("/nul.md", "a\0b") ...` + `(400, "invalid_request", Some(1))` | InvalidRequest, batch/write.rs:49 | B2 |
| 156-161 | in the loop: `error_of(batch(&app, vec![item("/ok.md", "x"), invalid]).await)` + `(400, "invalid_request", Some(1))` | InvalidRequest: external_key.rs:16, :19, store/edit.rs:139 | B3 |
| 165-166 | `let (status, _, index) = error_of(batch(&app, vec![big_metadata]).await).await;` + `assert_eq!((status, index), (413, Some(0)));` | TooLarge, store/edit.rs:142 (8 KiB > `metadata_header_max_bytes` 4 KiB) | B3 |
| 173-178 | `error_of(... item("/ok.md", "x"), item("/f.md/x.md", "y") ...)` + `(409, "not_a_directory", Some(1))` | NotADirectory, resolver.rs:130 (root sees the file) | B4 |
| 187-195 | `error_of(batch_as(app.user("alice"), ...item("/p/f.md/x", "y")...))` + `(404, "not_found", Some(1))` | NotFound, resolver.rs:130 concealed (app.rs, index kept by `replaced_by`) | B5 |
| 204-212 | `error_of(batch_as(app.user("alice"), ...item("/d.md", "y")...))` + `(404, "not_found", Some(1))` | NotFound, write.rs:232 concealed | B6 |
| 213-215 | `let (status, code, _) = error_of(batch_as(app.user("bob"), vec![item("/d.md", "y")]).await).await;` + `assert_eq!((status, code.as_str()), (409, "is_a_directory"));` | IsADirectory, write.rs:144 | B6 |
| 225-232 | table `(folder, actor, expected)` + `let (status, _, index) = error_of(...)` + `assert_eq!((status, index), (expected, Some(0)), "{folder}");` | `/anchored` root: IsADirectory write.rs:137; `/vault` bob: IsADirectory write.rs:137; `/vault` alice: NotFound write.rs:138 | B7 |
| 254-265 | `error_of(batch(&app, vec![item("/alias/new", "a"), item("/target/new/child", "b")]))` + `(409, "is_a_directory", Some(0))` | IsADirectory, batch/write.rs:275 | B8 |
| 275-286 | `error_of(batch(&app, vec![item("/alias/same.md", "a"), item("/target/same.md", "b")]))` + `(400, "invalid_request", Some(1))` | InvalidRequest, batch/write.rs:158 | B8 |
| 317-321 | `let (status, code, index) = error_of(response).await;` + `(409, "external_key_conflict", Some(1))` | ExternalKeyConflict, batch/write.rs:243 / external_key.rs:59 | B9 |
| 338-342 | `let (status, code, index) = error_of(batch(&app, vec![moved]).await).await;` + `(409, "external_key_conflict", Some(0))` | ExternalKeyConflict, external_key.rs:50 / batch/write.rs:243 | B9 |
| 414-426 | `error_of(batch_as(app.user("alice"), vec![item("/ok.md", "x"), item(path, "overwritten")]))` + `(404, "not_found", Some(1)), "{path}"` | NotFound, access.rs:200 (via write.rs `check_file_write`) | B10 |
| 464-469 | `let (status, code, index) = error_of(attempt(refused).await.unwrap()).await;` + `(403, "forbidden", Some(1)), "{refused}"` | Forbidden: api/batch.rs:31 (`check_requested_path`, access.rs:84) for `/b.md`, `/b.md/x`; access.rs:204 for `/a/out/t.md` | B11 |
| 520-521 | `let (status, code, _) = error_of(response).await;` + `assert_eq!((status, code.as_str()), (400, "invalid_request"));` | InvalidRequest, store/edit.rs:36 | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;` |
| 1099-1100 | `let (status, code, _) = error_of(response).await;` + `assert_eq!((status, code.as_str()), (400, "invalid_request"));` | InvalidRequest, external_key.rs:16 / :19 (lookup.rs:30) | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;` |

B1 (110-115):

```rust
    let response = batch(&app, vec![item("/new.md", "n"), stale]).await;
    let error = common::assert_refused(response, 412, ErrorCode::VersionConflict).await;
    assert_eq!(error.item_index, Some(1));
```

B2 (125-139):

```rust
    let response = batch(&app, vec![item("/a.md", "x"), item("/a.md/b.md", "y")]).await;
    let error = common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.item_index, Some(0));
    let response = batch(&app, vec![item("/d.md", "x"), item("/d.md", "y")]).await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
    let huge = "x".repeat(300 * 1024);
    let response = batch(&app, vec![item("/big.md", &huge)]).await;
    let error = common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.item_index, Some(0));
    let response = batch(&app, vec![item("/ok.md", "x"), item("/nul.md", "a\0b")]).await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
```

B3 (155-166):

```rust
    for invalid in [empty_key, long_key, array_metadata] {
        let response = batch(&app, vec![item("/ok.md", "x"), invalid]).await;
        let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
        assert_eq!(error.item_index, Some(1));
    }
    let mut big_metadata = item("/k.md", "x");
    big_metadata.metadata = Some(serde_json::json!({"k": "v".repeat(8 * 1024)}));
    let response = batch(&app, vec![big_metadata]).await;
    let error = common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.item_index, Some(0));
```

B4 (173-178):

```rust
    let response = batch(&app, vec![item("/ok.md", "x"), item("/f.md/x.md", "y")]).await;
    let error = common::assert_refused(response, 409, ErrorCode::NotADirectory).await;
    assert_eq!(error.item_index, Some(1));
```

B5 (187-195):

```rust
    let response = batch_as(
        app.user("alice"),
        vec![item("/ok.md", "x"), item("/p/f.md/x", "y")],
    )
    .await;
    let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
    assert_eq!(error.item_index, Some(1));
```

B6 (204-215):

```rust
    let response = batch_as(
        app.user("alice"),
        vec![item("/ok.md", "x"), item("/d.md", "y")],
    )
    .await;
    let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
    assert_eq!(error.item_index, Some(1));
    let response = batch_as(app.user("bob"), vec![item("/d.md", "y")]).await;
    common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
```

B7 (225-232):

```rust
    for (folder, actor, status, code) in [
        ("/anchored", app.root(), 409, ErrorCode::IsADirectory),
        ("/vault", app.user("bob"), 409, ErrorCode::IsADirectory),
        ("/vault", app.user("alice"), 404, ErrorCode::NotFound),
    ] {
        let response = batch_as(actor, vec![item(folder, "x")]).await;
        let error = common::assert_refused(response, status, code).await;
        assert_eq!(error.item_index, Some(0), "{folder}");
    }
```

B8 (254-286):

```rust
    let response = batch(
        &app,
        vec![item("/alias/new", "a"), item("/target/new/child", "b")],
    )
    .await;
    let error = common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.item_index, Some(0));
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/target/new%'"
        )
        .await,
        0
    );

    let response = batch(
        &app,
        vec![item("/alias/same.md", "a"), item("/target/same.md", "b")],
    )
    .await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
```

B9 (317-321 and 338-342):

```rust
    let error = common::assert_refused(response, 409, ErrorCode::ExternalKeyConflict).await;
    assert_eq!(error.item_index, Some(1));
```

```rust
    let response = batch(&app, vec![moved]).await;
    let error = common::assert_refused(response, 409, ErrorCode::ExternalKeyConflict).await;
    assert_eq!(error.item_index, Some(0));
```

B10 (413-427):

```rust
    for path in ["/private/alias/f.md", "/private/file-alias.md"] {
        let response = batch_as(
            app.user("alice"),
            vec![item("/ok.md", "x"), item(path, "overwritten")],
        )
        .await;
        let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
        assert_eq!(error.item_index, Some(1), "{path}");
    }
```

B11 (463-470):

```rust
    for refused in ["/b.md", "/a/out/t.md", "/b.md/x"] {
        let response = attempt(refused).await.unwrap();
        let error = common::assert_refused(response, 403, ErrorCode::Forbidden).await;
        assert_eq!(error.item_index, Some(1), "{refused}");
    }
```

### Other status-only sites

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 756-769 | table `(request, expected)` with `(both, 400)`, `(neither, 400)`, `(paths_request(&["/a", "/b", "/c"]), 413)` + `assert_eq!(response.status(), expected);` | InvalidRequest batch/read.rs:71 (both, neither); TooLarge batch/read.rs:82 | B12 |
| 790-794 | `assert_eq!(response.status(), 404, "alice can read /shared but not the link that leads there");` | NotFound, access.rs:200 (batch/read.rs:441 `check_route`) | `// Alice can read /shared but not the link that leads there.` + `common::assert_refused(response, 404, ErrorCode::NotFound).await;` |
| 928-931 | `for (prefix, expected) in [("/b.md", 403), ("/a/out", 403), ("/private/hidden", 404)]` + `assert_eq!(response.status(), expected, "{prefix}");` | `/b.md` Forbidden access.rs:84 (batch/read.rs:430); `/a/out` Forbidden access.rs:204; `/private/hidden` NotFound access.rs:200 | B13 |
| 1085 | `assert_eq!(response.status(), 413);` | TooLarge, batch/lookup.rs:25 | `common::assert_refused(response, 413, ErrorCode::TooLarge).await;` |
| 1307-1316 | `for cursor in ["/b/f.md", "/a", "not a path"]` + `assert_eq!(response.status(), 400, "{cursor}");` | `/b/f.md`, `/a` InvalidRequest batch/read.rs:411; `not a path` InvalidPath batch/read.rs:409 | B14 |
| 1329 | `assert_eq!(response.status(), 400);` | InvalidRequest, batch/read.rs:73 | `common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;` |

B12 (756-769):

```rust
    for (request, status, code) in [
        (both, 400, ErrorCode::InvalidRequest),
        (neither, 400, ErrorCode::InvalidRequest),
        (paths_request(&["/a", "/b", "/c"]), 413, ErrorCode::TooLarge),
    ] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&request)
            .send()
            .await
            .unwrap();
        common::assert_refused(response, status, code).await;
    }
```

B13 (928-931):

```rust
    for (prefix, status, code) in [
        ("/b.md", 403, ErrorCode::Forbidden),
        ("/a/out", 403, ErrorCode::Forbidden),
        ("/private/hidden", 404, ErrorCode::NotFound),
    ] {
        let response = post(prefix_request(prefix, None)).await.unwrap();
        common::assert_refused(response, status, code).await;
    }
```

B14 (1307-1316):

```rust
    for (cursor, code) in [
        ("/b/f.md", ErrorCode::InvalidRequest),
        ("/a", ErrorCode::InvalidRequest),
        ("not a path", ErrorCode::InvalidPath),
    ] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&subtree_request("/a", Some(cursor), None))
            .send()
            .await
            .unwrap();
        common::assert_refused(response, 400, code).await;
    }
```

Skipped per brief: 398-399, 1364-1377.

Exceptions: none.

R-tests-01: the discarded `put_text` calls all expect success. One needs care:
- 1439 and 1441, `0 => actor.put_text(..., "changed").await,` and `_ => actor.put_text(..., "y").await,`:
  they must succeed (the writer is the only writer; the reader only reads), but they are arms
  of a `match` whose third arm is `actor.delete_file(..).await` (`reqwest::Response`), so
  `seed_text` (`EntryMeta`) does not type-check there. Rewrite with unit arms:

```rust
            match i % 3 {
                0 => {
                    actor.seed_text(&format!("/live/{i:03}.md"), "changed").await;
                }
                1 => {
                    actor.delete_file(&format!("/live/{i:03}.md")).await;
                }
                _ => {
                    actor.seed_text(&format!("/live/{i:03}-new.md"), "y").await;
                }
            }
```

  (or keep `put_text` there; the match is already discarded by its `;`).
- 1366 is inside the skipped range 1364-1377.

---

## browse.rs

Imports: add `use mindmount_proto::error::ErrorCode;`.

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 143 | `assert_eq!(browse(&alice, "/v1/stat", "/private").await.status(), 404);` | NotFound, node.rs:235 | `common::assert_refused(browse(&alice, "/v1/stat", "/private").await, 404, ErrorCode::NotFound).await;` |
| 144 | `assert_eq!(browse(&alice, "/v1/list", "/private").await.status(), 404);` | NotFound, listing.rs:311 | `common::assert_refused(browse(&alice, "/v1/list", "/private").await, 404, ErrorCode::NotFound).await;` |
| 286-290 | `assert_eq!(hidden.status(), 404, "a link alice cannot read must not work, even to readable content");` | NotFound, access.rs:200 (`folder_visibility` runs `check_route`) | `// A link alice cannot read must not work, even to readable content.` + `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` |
| 338 | `assert_eq!(browse(&root, "/v1/stat", "/nope").await.status(), 404);` | NotFound, node.rs:235 | `common::assert_refused(browse(&root, "/v1/stat", "/nope").await, 404, ErrorCode::NotFound).await;` |
| 339 | `assert_eq!(browse(&root, "/v1/list", "/nope").await.status(), 404);` | NotFound, listing.rs:311 | `common::assert_refused(browse(&root, "/v1/list", "/nope").await, 404, ErrorCode::NotFound).await;` |
| 370-372 | `assert_eq!(hidden.status(), 404, "{route}");` + `let body: serde_json::Value = hidden.json().await.unwrap();` + `assert_eq!(body["path"], "/hid/l", "{route}");` | NotFound: list access.rs:200; stat (final link not followed) access.rs:229 | `let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` + `assert_eq!(error.path.as_deref(), Some("/hid/l"), "{route}");` |
| 404-406 | same three lines as 370-372 | NotFound: list access.rs:200 (link before the physical `paths` check); stat access.rs:229 | `let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` + `assert_eq!(error.path.as_deref(), Some("/hid/l"), "{route}");` |

Skipped per brief: 293-322. Per the addendum, `browse_with_token` (380-393) becomes
`browse(&app.with_token(&token), route, path)`; the 404 replacement is the same.

Exceptions: none.

R-tests-01: none (51, 67, 68, 80, 82, 102, 103, 150, 151, 202, 221, 236, 249, 275, 327 expect
success; `/s/a%`, `/s/a#` succeed, the test lists them; 296-297 are in the skipped range).

---

## concealment.rs

Every route loop here includes `Route::Head` somewhere, and PUT creates a missing path, so the
rewrite adds three helpers. Imports: `use mindmount_proto::error::{ApiError, ErrorCode};`.

```rust
/// Nothing is stored at or above it, so every route except PUT refuses it as missing.
const MISSING: &str = "/nothing/x";
/// Stands for the requested path when refusals of two different paths are compared.
const REQUESTED: &str = "<requested path>";

/// A refusal reduced to what may not depend on what is stored: the request id differs per
/// request, and a `path` naming the requested path is replaced by a marker.
fn comparable(error: ApiError, requested: &str) -> (ErrorCode, String, Option<String>, Option<usize>) {
    let path = error
        .path
        .map(|path| if path == requested { REQUESTED.to_owned() } else { path });
    (error.code, error.message, path, error.item_index)
}

/// `common::assert_refused`, except that a HEAD answer has no body, so only its status is
/// checked.
async fn assert_refused_on(route: Route, response: reqwest::Response, status: u16, code: ErrorCode) {
    if matches!(route, Route::Head) {
        assert_eq!(response.status(), status, "{route:?}");
        return;
    }
    common::assert_refused(response, status, code).await;
}

/// Asserts that `route` refuses `hidden` exactly as it refuses `missing`: the same status and
/// body but for the request id and the requested path. A HEAD answer has no body, so only its
/// statuses are compared.
async fn assert_refused_like(
    route: Route,
    (hidden, hidden_path): (reqwest::Response, &str),
    (missing, missing_path): (reqwest::Response, &str),
    status: u16,
    code: ErrorCode,
) {
    if matches!(route, Route::Head) {
        assert_eq!(hidden.status(), status, "{route:?} {hidden_path}");
        assert_eq!(missing.status(), status, "{route:?} {missing_path}");
        return;
    }
    let hidden = common::assert_refused(hidden, status, code).await;
    let missing = common::assert_refused(missing, status, code).await;
    assert_eq!(
        comparable(hidden, hidden_path),
        comparable(missing, missing_path),
        "{route:?}"
    );
}

/// Asserts that `actor` gets, at `hidden_path`, the answer for a path where nothing is
/// stored. PUT creates a missing path, so there the refusal is checked on its own.
async fn assert_hidden(actor: &Actor<'_>, route: Route, hidden_path: &str) {
    let hidden = status_as(actor, route, hidden_path).await;
    if matches!(route, Route::Put) {
        let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
        assert_eq!(error.path.as_deref(), Some(hidden_path), "{route:?}");
        return;
    }
    let missing = status_as(actor, route, MISSING).await;
    assert_refused_like(
        route,
        (hidden, hidden_path),
        (missing, MISSING),
        404,
        ErrorCode::NotFound,
    )
    .await;
}
```

Why the comparison holds: a concealed error is `AppError::not_found(&requested)` (error.rs
`Obstruction::concealed`), and every other 404 here is `not_found(requested path)`
(access.rs:200, :229, :331, listing.rs:311, node.rs:235): code `not_found`, message `"not
found"`, path = the requested path, no `item_index`. The 403s are `forbidden(OUTSIDE_PATHS)`
with no path, from access.rs:84 / :204 / :298 alike, so `comparable` gives equal tuples.

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 51-59 | `async fn status_with_token(..) -> u16` | — | deleted (per the addendum: `status_as(&app.with_token(&token), route, path)`) |
| 99-104 | `let blocked_by_file = status_with_token(..., "/b/x")` + `let missing = status_with_token(..., "/c/x")` + `assert_eq!(blocked_by_file, missing, "{route:?}");` + `assert_eq!(missing, 403, "{route:?}");` | Forbidden, access.rs:84 (`FsPathParam` / stat / list `check_requested_path`), both paths | C1 |
| 115-120 | same shape with `"/me/l/f.md/x"` and `"/me/l/g.md/x"` | Forbidden: blocked access.rs:298 (obstruction, physical outside `paths`); missing access.rs:204 | C1 (ST-T03 also rewrites this test) |
| 151-152 | `let hidden = status_as(&alice, route, "/vault").await;` + `assert_eq!(hidden.status(), 404, "{route:?}");` (routes Get, Head, Put, Delete) | NotFound: Get/Head/Delete access.rs:331; Put write.rs:138 | `assert_hidden(&alice, route, "/vault").await;` |
| 159 | `assert_eq!(status_as(&alice, route, "/vault").await.status(), 404);` (Stat, List) | NotFound: Stat node.rs:235; List listing.rs:311 | `assert_hidden(&alice, route, "/vault").await;` |
| 213-214 | `let hidden = status_as(&app.user("alice"), route, "/private/loop/x").await;` + `assert_eq!(hidden.status(), 404, "{route:?}");` (ALL_ROUTES) | NotFound: resolver.rs:212 concealed (access.rs:304, link carrier unreadable) | `assert_hidden(&app.user("alice"), route, "/private/loop/x").await;` |
| 215-216 | `let visible = status_as(&app.user("bob"), route, "/private/loop/x").await;` + `assert_eq!(visible.status(), 409, "{route:?}");` | LinkLoop, resolver.rs:212 | `let visible = status_as(&app.user("bob"), route, "/private/loop/x").await;` + `assert_refused_on(route, visible, 409, ErrorCode::LinkLoop).await;` |
| 231-232 | `let hidden = status_as(&alice, route, "/private/alias/f.md").await;` + `assert_eq!(hidden.status(), 404, "{route:?}");` (Get, Head, Delete) | NotFound, access.rs:200 | `assert_hidden(&alice, route, "/private/alias/f.md").await;` |
| 248-249 | `let hidden = status_as(&app.user("alice"), route, "/vault/s.md/x").await;` + `assert_eq!(hidden.status(), 404, "{route:?}");` (Get, Delete, Stat) | NotFound: resolver.rs:130 concealed (access.rs:313) | `assert_hidden(&app.user("alice"), route, "/vault/s.md/x").await;` (ST-T03 also rewrites this test) |
| 307 | `assert_eq!(hidden.status(), 404);` | NotFound, resolver.rs:130 concealed by app.rs:146/151 | `common::assert_refused(hidden, 404, ErrorCode::NotFound).await;` (no missing-path comparison: a second request would break `calls == 1`) |

C1 (99-104; 115-120 the same with its two paths). `actor` is the
`let actor = app.with_token(&token);` that Task S6 Step 5 put before the loop; C1 does not bind it
again:

```rust
    for route in ALL_ROUTES {
        let blocked_by_file = status_as(&actor, route, "/b/x").await;
        let missing = status_as(&actor, route, "/c/x").await;
        assert_refused_like(
            route,
            (blocked_by_file, "/b/x"),
            (missing, "/c/x"),
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
```

The 213-216 loop after the rewrite:

```rust
    for route in ALL_ROUTES {
        assert_hidden(&app.user("alice"), route, "/private/loop/x").await;
        let visible = status_as(&app.user("bob"), route, "/private/loop/x").await;
        assert_refused_on(route, visible, 409, ErrorCode::LinkLoop).await;
    }
```

Optional (already check the code): 143-149 could become
`assert_refused_on(route, response, 409, ErrorCode::IsADirectory)` plus the path check (it
already skips HEAD); 250-253 could become
`common::assert_refused(visible, 409, ErrorCode::NotADirectory).await;`.

Exceptions:
- Every `Route::Head` iteration stays status-only (no body on HEAD); the helpers above encode
  that. Affected loops: 99-104, 115-120, 141-153, 212-217, 230-233.
- PUT is left out of the missing-path comparison (a PUT to a missing path creates it); its
  hidden refusal is still checked for `not_found` and its path (`assert_hidden`).

R-tests-01: none (127, 128, 167, 243, 300 expect success).

---

## search.rs

Imports: add `use mindmount_proto::error::ErrorCode;`.

Helper rewrites (`glob_status` 11-24, `grep_status` 392-400 return `u16`):

```rust
async fn glob_response(actor: Actor<'_>, path: &str, pattern: &str) -> reqwest::Response {
    let body = GlobRequest {
        path: p(path),
        pattern: pattern.into(),
        limit: None,
    };
    actor
        .request(Method::POST, "/v1/glob")
        .json(&body)
        .send()
        .await
        .unwrap()
}
```

```rust
async fn grep_response(actor: Actor<'_>, request: &GrepRequest) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/grep")
        .json(request)
        .send()
        .await
        .unwrap()
}

async fn grep(actor: Actor<'_>, request: &GrepRequest) -> Vec<GrepLine> {
    let response = grep_response(actor, request).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/x-ndjson",
        "grep answers in NDJSON"
    );
    parse_ndjson(&response.text().await.unwrap())
}
```

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 126-129 | `assert_eq!(glob_status(app.user("alice"), "/private/alias", "**/*.md").await, 404);` | NotFound, access.rs:200 (`open_search_root` -> `folder_visibility`) | `common::assert_refused(glob_response(app.user("alice"), "/private/alias", "**/*.md").await, 404, ErrorCode::NotFound).await;` |
| 167-169 | three `assert_eq!(glob_status(alice(), <path>, "*").await, <status>);` | `/vault/secret.md` NotFound search.rs:127; `/kb/mine.md` NotADirectory search.rs:134 (alice reads it, not concealed); `/private/to-file` NotFound access.rs:200 | S1 |
| 366 | `assert_eq!(glob_with_token(&app, &narrow, "/a").await.status(), 403);` | Forbidden, access.rs:84 (search.rs:121) | S2 |
| 367-370 | `assert_eq!(glob_with_token(&app, &narrow, "/me/out").await.status(), 403);` | Forbidden, access.rs:204 | S2 |
| 576-579 | `assert_eq!(grep_status(app.root(), &grep_request("/kb", "(unclosed")).await, 400);` | InvalidRequest, search.rs:544 | `common::assert_refused(grep_response(app.root(), &grep_request("/kb", "(unclosed")).await, 400, ErrorCode::InvalidRequest).await;` |
| 653-655 | three `assert_eq!(grep_status(alice(), &at(<path>)).await, <status>);` | as 167-169 | S3 |
| 699 | `assert_eq!(grep_with_token("/a").await.unwrap().status(), 403);` | Forbidden, access.rs:84 | S4 |
| 700 | `assert_eq!(grep_with_token("/me/out").await.unwrap().status(), 403);` | Forbidden, access.rs:204 | S4 |

S1 (167-169):

```rust
    for (path, status, code) in [
        ("/vault/secret.md", 404, ErrorCode::NotFound),
        ("/kb/mine.md", 409, ErrorCode::NotADirectory),
        ("/private/to-file", 404, ErrorCode::NotFound),
    ] {
        common::assert_refused(glob_response(alice(), path, "*").await, status, code).await;
    }
```

S2 (366-370):

```rust
    for outside in ["/a", "/me/out"] {
        let response = glob_with_token(&app, &narrow, outside).await;
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    }
```

S3 (653-655):

```rust
    for (path, status, code) in [
        ("/vault/secret.md", 404, ErrorCode::NotFound),
        ("/kb/mine.md", 409, ErrorCode::NotADirectory),
        ("/private/to-file", 404, ErrorCode::NotFound),
    ] {
        common::assert_refused(grep_response(alice(), &at(path)).await, status, code).await;
    }
```

S4 (699-700):

```rust
    for outside in ["/a", "/me/out"] {
        let response = grep_with_token(outside).await.unwrap();
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    }
```

Exceptions: none.

R-tests-01: none (56, 79-81, 94, 95, 106, 108, 122, 123, 143-145, 160-162, 177, 179, 185, 202,
204, 209, 254, 255, 274, 462-464, 465, 484-486, 487, 528-530, 531-533, 563-565, 585, 598, 613,
636, 645-647, 661-663, 706 expect success).

---

## tree.rs

Imports: add `use mindmount_proto::error::ErrorCode;`.

Helper rewrite (`tree_status` 17-26 returns `u16`):

```rust
async fn tree_response(actor: Actor<'_>, path: &str) -> reqwest::Response {
    actor
        .request(Method::GET, "/v1/tree")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}
```

| Line | Current | Expected code + evidence | Replacement |
|---|---|---|---|
| 157-159 | `assert_eq!(tree_status(alice(), "/vault/secret.md").await, 404);` / `"/kb/mine.md" ... 409` / `"/private/to-file" ... 404` | NotFound search.rs:127 (store/tree.rs:49 `open_search_root`); NotADirectory search.rs:134; NotFound access.rs:200 | T1 |
| 271 | `assert_eq!(outside.status(), 403);` | Forbidden, access.rs:84 (search.rs:121) | `common::assert_refused(outside, 403, ErrorCode::Forbidden).await;` |

T1 (157-159):

```rust
    for (path, status, code) in [
        ("/vault/secret.md", 404, ErrorCode::NotFound),
        ("/kb/mine.md", 409, ErrorCode::NotADirectory),
        ("/private/to-file", 404, ErrorCode::NotFound),
    ] {
        common::assert_refused(tree_response(alice(), path).await, status, code).await;
    }
```

Skipped per brief: 162-208 (holds the 404 at 189). Optional: 265-270 can use
`app.with_token(&fenced)`.

Exceptions: none.

R-tests-01: none (53, 78-80, 97, 98, 111, 126-128, 150-152, 216 expect success; 167-168 are in
the skipped range).

---

## Counts

| Module | Sites converted | Exceptions (status-only) |
|---|---|---|
| files_read.rs | 11 | 2 (HEAD at 150, 290) |
| files_write.rs | 7 | 0 |
| edit.rs | 19 | 0 |
| batch.rs | 26 (20 `error_of` sites + 6 status-only) | 0 (1376 left to the skipped range) |
| browse.rs | 7 | 0 |
| concealment.rs | 9 (incl. the visible LinkLoop at 216; `status_with_token` deleted) | HEAD iterations in 5 loops; PUT kept out of the missing-path comparison |
| search.rs | 12 | 0 |
| tree.rs | 4 | 0 |
