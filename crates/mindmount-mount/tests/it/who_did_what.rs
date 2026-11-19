//! Spec "who did what", use case: two mounts over one server, one with Alice's plain token
//! and one with her `act` token. History records her as the principal in both, and the
//! actor tells the saves apart.

use crate::common::{Harness, p};
use mindmount_client::ChangesFilter;
use mindmount_proto::api::{ChangeEntry, HistorySetting};

const WORK: &str = "/work";

fn rows_of<'a>(changes: &'a [ChangeEntry], path: &str) -> Vec<&'a ChangeEntry> {
    changes
        .iter()
        .filter(|entry| {
            entry
                .path
                .as_ref()
                .is_some_and(|found| found.as_str() == path)
        })
        .collect()
}

#[tokio::test]
async fn two_tokens_of_one_principal_show_both_names() {
    let alice = Harness::as_user("alice").await;
    alice.server.anchor(WORK, Some(HistorySetting::On)).await;
    let agent = alice.second_mount_with(alice.server.client_acting("alice", "claude-code"));

    alice.write_file("/work/a.md", b"a").await.unwrap();
    alice.settle().await;
    agent.write_file("/work/b.md", b"b").await.unwrap();
    agent.settle().await;

    let root = alice.server.client();
    let all = root
        .changes(&p(WORK), true, None, &ChangesFilter::default())
        .await
        .unwrap();
    let plain_rows = rows_of(&all.changes, "/work/a.md");
    let agent_rows = rows_of(&all.changes, "/work/b.md");
    assert!(!plain_rows.is_empty(), "a.md has change rows");
    assert!(!agent_rows.is_empty(), "b.md has change rows");
    for row in plain_rows {
        assert_eq!(
            (row.principal.as_str(), row.actor.as_str()),
            ("alice", "alice")
        );
    }
    for row in agent_rows {
        assert_eq!(
            (row.principal.as_str(), row.actor.as_str()),
            ("alice", "claude-code")
        );
    }

    let by_agent = root
        .changes(
            &p(WORK),
            true,
            None,
            &ChangesFilter {
                actor: Some("claude-code"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!by_agent.changes.is_empty());
    for row in &by_agent.changes {
        assert_eq!(row.actor, "claude-code");
        assert_eq!(
            row.path.as_ref().map(|path| path.as_str()),
            Some("/work/b.md")
        );
    }
}
