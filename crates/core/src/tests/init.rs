use serde_json::Value;

use super::*;
use crate::messages::INIT_TIMEOUT_MS;
use crate::types::{InitStatus, MessageStatus};
use crate::ErrorKind;

async fn setup(init: Option<&str>) -> (Core, ManualClock) {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let mut n = ns("n");
    n.init = init.map(String::from);
    let core = core_with(&clock, vec![n], None);
    core.workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    (core, clock)
}

async fn status(core: &Core) -> Option<InitStatus> {
    let w = core.workspaces.get(&ctx(), "n", "w").await.unwrap();
    w.init.map(|i| i.status)
}

async fn session_types(core: &Core) -> Vec<String> {
    let page = core.messages.session(&ctx(), "n", "w", 0.0).await.unwrap();
    page.lines
        .iter()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            v["type"].as_str().unwrap().to_string()
        })
        .collect()
}

#[tokio::test]
async fn without_init_messages_run_right_away() {
    let (core, _) = setup(None).await;
    assert_eq!(status(&core).await, None);
    assert!(core
        .messages
        .init_claim(&ctx(), "n", "w")
        .await
        .unwrap()
        .is_none());
    core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert!(core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn messages_wait_for_init_then_run() {
    let (core, _) = setup(Some("git clone x .")).await;
    assert_eq!(status(&core).await, Some(InitStatus::Pending));
    core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert!(core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .is_none());

    let claim = core
        .messages
        .init_claim(&ctx(), "n", "w")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (claim.status, claim.command.as_deref()),
        (InitStatus::Running, Some("git clone x ."))
    );
    // A second claim (a restarted host) sees it running and doesn't restart it.
    let again = core
        .messages
        .init_claim(&ctx(), "n", "w")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((again.status, again.command), (InitStatus::Running, None));
    assert!(core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .is_none());
    // Hibernating mid-init would cut the command off.
    let e = core
        .lifecycle
        .hibernate(&ctx(), "n", "w")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);

    core.messages
        .init_output(&ctx(), "n", "w", "Cloning into '.'...\n")
        .await
        .unwrap();
    let w = core
        .messages
        .init_result(&ctx(), "n", "w", None, Some("ignored on success".into()))
        .await
        .unwrap();
    let init = w.init.unwrap();
    assert_eq!(init.status, InitStatus::Done);
    assert_eq!(init.log_tail, None);
    // Reposting the same result is fine; a different one is not.
    core.messages
        .init_result(&ctx(), "n", "w", None, None)
        .await
        .unwrap();
    let e = core
        .messages
        .init_result(&ctx(), "n", "w", Some("x".into()), None)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);
    // Done is never claimed again.
    let done = core
        .messages
        .init_claim(&ctx(), "n", "w")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, InitStatus::Done);
    let e = core
        .messages
        .init_output(&ctx(), "n", "w", "late")
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);

    assert!(core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        session_types(&core).await,
        [
            "workspaces.init",
            "workspaces.init.output",
            "workspaces.turn"
        ]
    );
}

#[tokio::test]
async fn failed_init_fails_queued_and_later_messages() {
    let (core, _) = setup(Some("exit 1")).await;
    let queued = core.messages.send(&ctx(), "n", "w", "a").await.unwrap();
    core.messages.init_claim(&ctx(), "n", "w").await.unwrap();
    let w = core
        .messages
        .init_result(
            &ctx(),
            "n",
            "w",
            Some("exit 1".into()),
            Some("fatal: token ghp_abcdefghijklmnopqrstuvwxyz0123456789 bad".into()),
        )
        .await
        .unwrap();
    let init = w.init.unwrap();
    assert_eq!(init.status, InitStatus::Failed);
    let tail = init.log_tail.unwrap();
    assert!(
        tail.starts_with("fatal: token ") && !tail.contains("ghp_abc"),
        "{tail}"
    );

    let later = core.messages.send(&ctx(), "n", "w", "b").await.unwrap();
    assert_eq!(later.status, MessageStatus::Failed);
    assert_eq!(later.error.as_deref(), Some("init failed: exit 1"));
    let all = core.messages.list(&ctx(), "n", "w").await.unwrap().items;
    let first = all.iter().find(|m| m.id == queued.id).unwrap();
    assert_eq!(
        (first.status, first.error.as_deref()),
        (MessageStatus::Failed, Some("init failed: exit 1"))
    );
    assert!(core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn boxes_cannot_forge_init_lines() {
    let (core, _) = setup(Some("true")).await;
    core.messages
        .append_events(
            &ctx(),
            "n",
            "w",
            &[
                r#"{"type":"workspaces.init.output","data":{"text":"x"}}"#.into(),
                r#"{"type":"workspaces\u002einit","data":{}}"#.into(),
                r#"{"type":"user.message","data":{"content":"workspaces.init"}}"#.into(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(session_types(&core).await, ["user.message"]);
}

#[tokio::test]
async fn reaper_fails_an_init_that_never_finishes() {
    let (core, clock) = setup(Some("sleep 1d")).await;
    core.messages.send(&ctx(), "n", "w", "a").await.unwrap();
    core.messages.init_claim(&ctx(), "n", "w").await.unwrap();
    let names = vec!["n".to_string()];
    clock.advance(INIT_TIMEOUT_MS);
    assert_eq!(core.messages.sweep_lost(&ctx(), &names).await.unwrap(), 0);
    clock.advance(10 * 60_000);
    assert_eq!(core.messages.sweep_lost(&ctx(), &names).await.unwrap(), 1);
    let w = core.workspaces.get(&ctx(), "n", "w").await.unwrap();
    let init = w.init.unwrap();
    assert_eq!(init.status, InitStatus::Failed);
    assert_eq!(
        init.error.as_deref(),
        Some("lost: the init command did not finish")
    );
    let all = core.messages.list(&ctx(), "n", "w").await.unwrap().items;
    assert_eq!(all[0].status, MessageStatus::Failed);
    // A late result from the box is refused.
    let e = core
        .messages
        .init_result(&ctx(), "n", "w", None, None)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);
}
