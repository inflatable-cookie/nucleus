use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_sweep_bounds_refusals_and_still_prunes() {
    for mode in ["retention", "busy", "prune"] {
        let (home, mut service) = fixture(GitHub::new("fixture").unwrap());
        seed_prune_task(&service).await;
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel::<()>();
        let continue_rx = Arc::new(std::sync::Mutex::new(continue_rx));
        let reads = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let (read_count, write_count) = (reads.clone(), writes.clone());
        let (host, server) = native_fixture(move |request| {
            if request["tag"] == "orchestration.getArchivedShellSnapshot" {
                read_count.fetch_add(1, Ordering::SeqCst);
                seen_tx.send(()).unwrap();
                continue_rx.lock().unwrap().recv().unwrap();
                archive_snapshot_reply(request, 1, &[json!({"id":"prune-thread", "archivedAt":"2020-01-01T00:00:00Z", "deletedAt":null})])
            } else {
                assert_eq!(request["tag"], "orchestration.dispatchCommand");
                write_count.fetch_add(1, Ordering::SeqCst);
                json!({"_tag":"Exit", "requestId":request["id"], "exit":{"_tag":"Success", "value":{"sequence":2}}})
            }
        }).await;
        host.fixture_shell_delta(&json!({
            "kind": "snapshot",
            "snapshot": {"snapshotSequence": 1, "projects": [], "threads": []}
        }));
        service.host = host;
        let db =
            rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
                .unwrap();
        let service = Arc::new(service);
        service.prune_test_gate.store(true, Ordering::Relaxed);
        let attempts = if mode == "busy" { 3 } else { 1 };
        for attempt in 0..attempts {
            if attempt > 0 {
                db.execute(
                    "UPDATE housekeeping_runs SET next_batch_ms=0 WHERE name='archived_threads'",
                    [],
                )
                .unwrap();
            }
            let worker = service.clone();
            let sweep = tokio::spawn(async move { worker.prune_archived_threads().await });
            tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
                .await
                .expect("archive read")
                .unwrap();
            continue_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(30), service.prune_ready.notified())
                .await
                .expect("prune fence");
            let mut state = service.state.lock().await;
            if mode == "retention" {
                state
                    .settings
                    .dispatch
                    .get_or_insert_default()
                    .thread_retention_days = 10_000;
            }
            if mode == "busy" {
                service.prune_continue.notify_one();
                tokio::time::timeout(Duration::from_secs(30), service.prune_busy.notified())
                    .await
                    .expect("busy refusal");
                drop(state);
            } else {
                drop(state);
                service.prune_continue.notify_one();
            }
            sweep.await.unwrap().unwrap();
            let next: Option<i64> = db
                .query_row(
                    "SELECT next_batch_ms FROM housekeeping_runs WHERE name='archived_threads'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(next.is_some(), mode == "busy" && attempt < 2);
        }
        service.prune_archived_threads().await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), attempts);
        assert_eq!(writes.load(Ordering::SeqCst), usize::from(mode == "prune"));
        server.abort();
        let _ = server.await;
        drop(home);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_sweep_does_nothing_without_a_held_shell() {
    let (home, mut service) = fixture(GitHub::new("fixture").unwrap());
    seed_prune_task(&service).await;
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let (read_count, write_count) = (reads.clone(), writes.clone());
    let (host, server) = native_fixture(move |request| {
        if request["tag"] == "orchestration.getArchivedShellSnapshot" {
            read_count.fetch_add(1, Ordering::SeqCst);
            archive_snapshot_reply(
                request,
                1,
                &[json!({"id":"prune-thread", "archivedAt":"2020-01-01T00:00:00Z", "deletedAt":null})],
            )
        } else {
            assert_eq!(request["tag"], "orchestration.dispatchCommand");
            write_count.fetch_add(1, Ordering::SeqCst);
            json!({"_tag":"Exit", "requestId":request["id"], "exit":{"_tag":"Success", "value":{"sequence":2}}})
        }
    })
    .await;
    service.host = host;
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap();

    service.prune_archived_threads().await.unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let runs: i64 = db
        .query_row(
            "SELECT count(*) FROM housekeeping_runs WHERE name='archived_threads'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(runs, 0);

    service.host.fixture_shell_delta(&json!({
        "kind": "snapshot",
        "snapshot": {"snapshotSequence": 1, "projects": [], "threads": []}
    }));
    service.prune_archived_threads().await.unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    server.abort();
    let _ = server.await;
    drop(home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_sweep_pause_mid_batch_does_not_exhaust_retries() {
    let (home, mut service) = fixture(GitHub::new("fixture").unwrap());
    seed_prune_task(&service).await;
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel::<()>();
    let continue_rx = Arc::new(std::sync::Mutex::new(continue_rx));
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let (read_count, write_count) = (reads.clone(), writes.clone());
    let (host, server) = native_fixture(move |request| {
        if request["tag"] == "orchestration.getArchivedShellSnapshot" {
            read_count.fetch_add(1, Ordering::SeqCst);
            seen_tx.send(()).unwrap();
            continue_rx.lock().unwrap().recv().unwrap();
            archive_snapshot_reply(
                request,
                1,
                &[json!({"id":"prune-thread", "archivedAt":"2020-01-01T00:00:00Z", "deletedAt":null})],
            )
        } else {
            assert_eq!(request["tag"], "orchestration.dispatchCommand");
            write_count.fetch_add(1, Ordering::SeqCst);
            json!({"_tag":"Exit", "requestId":request["id"], "exit":{"_tag":"Success", "value":{"sequence":2}}})
        }
    })
    .await;
    host.fixture_shell_delta(&json!({
        "kind": "snapshot",
        "snapshot": {"snapshotSequence": 1, "projects": [], "threads": []}
    }));
    service.host = host;
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap();
    let service = Arc::new(service);
    service.prune_test_gate.store(true, Ordering::Relaxed);

    let worker = service.clone();
    let sweep = tokio::spawn(async move { worker.prune_archived_threads().await });
    tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
        .await
        .expect("archive read")
        .unwrap();
    continue_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), service.prune_ready.notified())
        .await
        .expect("prune fence");
    {
        let mut state = service.state.lock().await;
        state.settings.dispatch.get_or_insert_default().mode = DispatchMode::Paused;
    }
    service.prune_continue.notify_one();
    sweep.await.unwrap().unwrap();

    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let refusals: i64 = db
        .query_row("SELECT count(*) FROM thread_prune_refusals", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(refusals, 0);
    let attempts: i64 = db
        .query_row("SELECT count(*) FROM thread_prune_attempts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(attempts, 0);
    let next: Option<i64> = db
        .query_row(
            "SELECT next_batch_ms FROM housekeeping_runs WHERE name='archived_threads'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(next.is_some());

    // Resume dispatch and confirm the candidate is pruned on the resumed pass.
    {
        let mut state = service.state.lock().await;
        state.settings.dispatch.get_or_insert_default().mode = DispatchMode::Running;
    }
    db.execute(
        "UPDATE housekeeping_runs SET next_batch_ms=0 WHERE name='archived_threads'",
        [],
    )
    .unwrap();
    service.prune_test_gate.store(false, Ordering::Relaxed);
    continue_tx.send(()).unwrap();
    service.prune_archived_threads().await.unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    server.abort();
    let _ = server.await;
    drop(home);
}

async fn seed_prune_task(service: &Service) {
    let task = Task::new(
        Identity {
            id: "prune-task".into(),
            reference: "prune-task".into(),
            repository: REPOSITORY.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "fixture".into(),
        None,
    );
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    service
        .command(
            "prune-task",
            &Authority::Operator {
                actor: "fixture".into(),
            },
            Command::Cancel,
        )
        .await
        .unwrap();
    service
        .state
        .lock()
        .await
        .store
        .desire_title("prune-task", "prune-thread", "fixture")
        .unwrap();
}
