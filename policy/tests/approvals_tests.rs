// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::mpsc;
use std::time::Duration;

use policy::{ApprovalBroker, ApprovalError, ApprovalKind};

fn folder_read(path: &str) -> ApprovalKind {
    ApprovalKind::FolderRead {
        path: path.to_owned(),
    }
}

#[tokio::test]
async fn allow_once_and_stale_resolve() {
    let broker = ApprovalBroker::new(None);
    let b = broker.clone();
    let handle = tokio::spawn(async move {
        b.request(
            folder_read(r"C:\work\proj"),
            "Read folder".to_owned(),
            "detail".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });

    tokio::task::yield_now().await;
    let pending = broker.pending_list();
    assert_eq!(pending.len(), 1);
    let id = pending[0].id.clone();

    assert!(broker.resolve(&id, true));
    // Re-resolving the same ID must return false.
    assert!(!broker.resolve(&id, true));
    assert!(!broker.resolve("nonexistent-id", false));

    let res = handle.await.unwrap();
    assert_eq!(res, Ok(true));
    assert!(broker.pending_list().is_empty());
}

#[tokio::test]
async fn denial_returns_false_and_clears_pending() {
    let broker = ApprovalBroker::new(None);
    let b = broker.clone();
    let handle = tokio::spawn(async move {
        b.request(
            ApprovalKind::FileDelete {
                path: r"C:\work\a.txt".to_owned(),
            },
            "Delete file".to_owned(),
            "a.txt".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });

    tokio::task::yield_now().await;
    let id = broker.pending_list()[0].id.clone();
    assert!(broker.resolve(&id, false));

    let res = handle.await.unwrap();
    assert_eq!(res, Ok(false));
    assert!(broker.pending_list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn default_60s_timeout_fails_closed() {
    let broker = ApprovalBroker::new(None);
    let b = broker.clone();
    let handle = tokio::spawn(async move {
        b.request(
            ApprovalKind::RunCommand {
                command: "cargo test".to_owned(),
                cwd: r"C:\work".to_owned(),
            },
            "Run command".to_owned(),
            "cargo test".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });

    tokio::task::yield_now().await;
    assert_eq!(broker.pending_list().len(), 1);

    // Not timed out at 59s.
    tokio::time::advance(Duration::from_secs(59)).await;
    tokio::task::yield_now().await;
    assert_eq!(broker.pending_list().len(), 1);

    // Timed out at 60s -> fail closed & removed.
    tokio::time::advance(Duration::from_secs(1)).await;
    let res = handle.await.unwrap();
    assert_eq!(res, Err(ApprovalError::Timeout));
    assert!(broker.pending_list().is_empty());
}

#[tokio::test]
async fn cancel_all_cancels_every_pending_request() {
    let broker = ApprovalBroker::new(None);
    let b1 = broker.clone();
    let b2 = broker.clone();

    let h1 = tokio::spawn(async move {
        b1.request(
            folder_read(r"C:\one"),
            "one".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });
    let h2 = tokio::spawn(async move {
        b2.request(
            ApprovalKind::GitCreateBranch {
                repo: r"C:\repo".to_owned(),
                branch: "feat/test".to_owned(),
            },
            "two".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });

    tokio::task::yield_now().await;
    assert_eq!(broker.pending_list().len(), 2);

    broker.cancel_all();
    assert!(broker.pending_list().is_empty());
    assert_eq!(h1.await.unwrap(), Err(ApprovalError::Cancelled));
    assert_eq!(h2.await.unwrap(), Err(ApprovalError::Cancelled));
}

#[tokio::test]
async fn duplicate_pending_rejected_with_normalization() {
    let broker = ApprovalBroker::new(None);
    let b1 = broker.clone();
    let h1 = tokio::spawn(async move {
        b1.request(
            ApprovalKind::RunCommand {
                command: "echo hi".to_owned(),
                cwd: r"C:\Work\Repo\".to_owned(),
            },
            "cmd".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });

    tokio::task::yield_now().await;

    // Same normalized command/cwd should be rejected while pending.
    let dup = broker
        .request(
            ApprovalKind::RunCommand {
                command: "  echo hi  ".to_owned(),
                cwd: if cfg!(windows) {
                    "c:/work/repo".to_owned()
                } else {
                    r"C:\Work\Repo\".to_owned()
                },
            },
            "cmd dup".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await;
    assert_eq!(dup, Err(ApprovalError::DuplicatePending));
    assert_eq!(broker.pending_list().len(), 1);

    // Resolve first, then identical request is allowed again.
    let id = broker.pending_list()[0].id.clone();
    assert!(broker.resolve(&id, false));
    assert_eq!(h1.await.unwrap(), Ok(false));

    let b2 = broker.clone();
    let h2 = tokio::spawn(async move {
        b2.request(
            ApprovalKind::RunCommand {
                command: "echo hi".to_owned(),
                cwd: r"C:\Work\Repo".to_owned(),
            },
            "cmd again".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await
    });
    tokio::task::yield_now().await;
    assert_eq!(broker.pending_list().len(), 1);
    broker.cancel_all();
    assert_eq!(h2.await.unwrap(), Err(ApprovalError::Cancelled));
}

#[tokio::test]
async fn fifo_order_and_channel_notification() {
    let (tx, rx) = mpsc::channel();
    let broker = ApprovalBroker::new(Some(tx));

    let mut handles = Vec::new();
    for label in ["first", "second", "third"] {
        let b = broker.clone();
        let path = format!(r"C:\queue\{label}");
        handles.push(tokio::spawn(async move {
            b.request(
                folder_read(&path),
                label.to_owned(),
                "".to_owned(),
                ApprovalBroker::DEFAULT_TIMEOUT,
            )
            .await
        }));
        tokio::task::yield_now().await;
    }

    let pending: Vec<String> = broker
        .pending_list()
        .into_iter()
        .map(|r| r.summary)
        .collect();
    assert_eq!(pending, vec!["first", "second", "third"]);

    let notified: Vec<String> = (0..3).map(|_| rx.recv().unwrap().summary).collect();
    assert_eq!(notified, vec!["first", "second", "third"]);

    broker.cancel_all();
    for h in handles {
        assert_eq!(h.await.unwrap(), Err(ApprovalError::Cancelled));
    }
}

#[tokio::test]
async fn dropped_notify_channel_fails_closed() {
    let (tx, rx) = mpsc::channel();
    drop(rx);
    let broker = ApprovalBroker::new(Some(tx));

    let res = broker
        .request(
            folder_read(r"C:\closed"),
            "closed".to_owned(),
            "".to_owned(),
            ApprovalBroker::DEFAULT_TIMEOUT,
        )
        .await;
    assert_eq!(res, Err(ApprovalError::ChannelClosed));
    assert!(broker.pending_list().is_empty());
}
