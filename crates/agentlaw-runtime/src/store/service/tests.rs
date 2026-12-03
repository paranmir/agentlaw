use super::*;
use crate::{
    store::lane::SyncOperationRow,
    test_support::store_service::{deps, fixture, id, stored_project_for_folder},
};
use std::{sync::mpsc, thread, time::Instant};

fn wait_for(mut predicate: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(Instant::now() < until, "condition timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

fn prepare_remember(service: &StoreService, body: &str) -> Result<Prepared> {
    let reader = ControlReader::open(&service.identity.local)?;
    let control = RequestControl::default();
    let ctx = ReadCtx {
        identity: &service.identity,
        source: &service.source,
        control: &reader,
        semantic: service.semantic.as_ref(),
        history_semantic: service.semantic.as_ref(),
        history_cache: &service.history_cache,
        request: &control,
    };
    let request = serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":body,"evidence":"Observed","applies_to":["user"]}]})).unwrap();
    service.reads.run_prepare(&ctx, request)
}

#[test]
fn busy_apply_allows_query_and_another_preparation_before_lane_entry() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let service = Arc::new(
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap(),
    );
    let first = prepare_remember(&service, "first distinct observation").unwrap();
    let lock = rusqlite::Connection::open(local.join("control.sqlite")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let first_service = service.clone();
    let worker = thread::spawn(move || {
        started_tx.send(()).unwrap();
        done_tx
            .send(first_service.apply_prepared(first, &RequestControl::default()))
            .unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(done_rx.recv_timeout(Duration::from_millis(150)).is_err());
    let (query_tx, query_rx) = mpsc::channel();
    let other = service.clone();
    let query = thread::spawn(move || {
        query_tx
            .send(other.query(
                QueryRequest::Recall(RecallRequest::default()),
                &RequestControl::default(),
            ))
            .unwrap()
    });
    assert!(query_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .is_ok());
    let (invalid_tx, invalid_rx) = mpsc::channel();
    let other = service.clone();
    let invalid = thread::spawn(move || {
        let request = serde_json::from_value(json!({})).unwrap();
        invalid_tx
            .send(other.command(
                crate::protocol::CommandRequest::Remember(request),
                &RequestControl::default(),
            ))
            .unwrap();
    });
    assert!(
        matches!(invalid_rx.recv_timeout(Duration::from_secs(2)).unwrap(), Err(error) if error.code == "invalid_input")
    );
    let (prepare_tx, prepare_rx) = mpsc::channel();
    let other = service.clone();
    let preparing = thread::spawn(move || {
        prepare_tx
            .send(prepare_remember(&other, "second distinct observation"))
            .unwrap()
    });
    let _second = prepare_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    let cancellation = RequestControl::default();
    let queued_control = cancellation.clone();
    let queued_service = service.clone();
    let (queued_tx, queued_rx) = mpsc::channel();
    let queued = thread::spawn(move || {
        let request = serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"second distinct observation","evidence":"Observed","applies_to":["user"]}]})).unwrap();
        queued_tx
            .send(queued_service.command(
                crate::protocol::CommandRequest::Remember(request),
                &queued_control,
            ))
            .unwrap()
    });
    assert!(queued_rx.recv_timeout(Duration::from_millis(150)).is_err());
    cancellation.cancel.store(true, Ordering::Release);
    assert!(
        matches!(queued_rx.recv_timeout(Duration::from_secs(2)).unwrap(), Err(error) if error.code == "cancelled")
    );
    lock.execute_batch("COMMIT").unwrap();
    assert!(done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .is_ok());
    worker.join().unwrap();
    query.join().unwrap();
    preparing.join().unwrap();
    invalid.join().unwrap();
    queued.join().unwrap();
}

#[test]
fn command_remember_then_recall_returns_published_memory() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let request = serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"A unique remembered rule.","evidence":"Observed","applies_to":["user"],"is_rule":true}]})).unwrap();
    let result = service
        .command(
            crate::protocol::CommandRequest::Remember(request),
            &RequestControl::default(),
        )
        .unwrap();
    assert_eq!(result["status"], "remembered");
    let id = result["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap();
    let recall = serde_json::from_value(json!({"memory_ids":[id]})).unwrap();
    let result = service
        .query(QueryRequest::Recall(recall), &RequestControl::default())
        .unwrap();
    assert!(result["memories"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |memory| memory["current_heads"][0]["what_to_remember"] == "A unique remembered rule."
        ));
}

#[test]
fn cancelled_command_does_not_publish_memory() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let before = service.source.read_snapshot().unwrap().position().clone();
    let control = RequestControl::default();
    control.cancel.store(true, Ordering::Release);
    let request = serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"Cancelled observation","evidence":"Observed","applies_to":["user"]}]})).unwrap();
    let result = service.command(crate::protocol::CommandRequest::Remember(request), &control);
    assert!(matches!(result, Err(error) if error.code == "cancelled"));
    assert_eq!(*service.source.read_snapshot().unwrap().position(), before);
}

#[test]
fn command_connect_create_returns_association_and_restore() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let binding = identity.binding_id.clone();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    let request = serde_json::from_value(json!({"intent":"create","project_path":path,"project_name":"Example","restore_context":true,"recall_for":"Restore the connected project context"})).unwrap();
    let result = service
        .command(
            crate::protocol::CommandRequest::Connect(request),
            &RequestControl::default(),
        )
        .unwrap();
    let id = result["project_connection"]["project_id"].as_str().unwrap();
    assert!(result["recall_result"].is_object());
    assert_eq!(
        stored_project_for_folder(&local, &binding, std::path::Path::new(&path)).unwrap(),
        id
    );
}

#[test]
fn command_snapshot_response_limit_applies_to_connected_restore() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let body = "mandatory rule text ".repeat(600);
    let request = serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":body,"evidence":"Observed","applies_to":["user"],"is_rule":true}]})).unwrap();
    let saved = service
        .command(
            crate::protocol::CommandRequest::Remember(request),
            &RequestControl::default(),
        )
        .unwrap();
    assert_eq!(saved["status"], "remembered");
    let key = agentlaw_storage::binding_identity(&service.identity.root, &service.identity.local)
        .unwrap();
    let snapshot = ConfigSnapshot {
        reference: service.reference,
        key,
        config: crate::installation::config::Config {
            memory_store_path: service.identity.root.clone(),
            user_id: service.identity.user_id.clone(),
            history_response_limit_bytes: 512,
            runtime_path: Some(service.identity.local.clone()),
            response_limit_bytes: 4096,
            memory_candidate_limit: service.identity.memory_candidate_limit,
            procedure_candidate_limit: service.identity.procedure_candidate_limit,
        },
    };
    let request = serde_json::from_value(json!({"intent":"create","project_path":dir.path().to_string_lossy(),"project_name":"Limited restore","restore_context":true,"recall_for":"Restore the connected project context"})).unwrap();
    let result = service
        .command_with_snapshot(
            crate::protocol::CommandRequest::Connect(request),
            &snapshot,
            &RequestControl::default(),
        )
        .unwrap();
    assert_eq!(result["recall_result"]["code"], "complete_content_in_file");
    assert!(result["recall_result"]["artifact"]["path"].is_string());
}

#[test]
fn fr_06_5_command_restore_stays_pinned_when_path_is_reconnected() {
    let (dir, identity) = fixture();
    let service = Arc::new(
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap(),
    );
    let path_a = dir.path().join("a").to_string_lossy().into_owned();
    let path_b = dir.path().join("b").to_string_lossy().into_owned();
    let connect = |path: &str, name: &str| {
        let request = serde_json::from_value(
            json!({"intent":"create","project_path":path,"project_name":name}),
        )
        .unwrap();
        service
            .command(
                crate::protocol::CommandRequest::Connect(request),
                &RequestControl::default(),
            )
            .unwrap()["project_connection"]["project_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let a = connect(&path_a, "Project A");
    let b = connect(&path_b, "Project B");
    for (path, body) in [(&path_a, "Project A rule"), (&path_b, "Project B rule")] {
        let request = serde_json::from_value(json!({"project_path":path,"memories":[{"operation":"create","what_to_remember":body,"evidence":"Observed","applies_to":["project"],"is_rule":true}]})).unwrap();
        assert_eq!(
            service
                .command(
                    crate::protocol::CommandRequest::Remember(request),
                    &RequestControl::default()
                )
                .unwrap()["status"],
            "remembered"
        );
    }
    let (reached_tx, reached_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume = std::sync::Mutex::new(resume_rx);
    let control = RequestControl::new(Arc::new(AtomicBool::new(false)), move |phase| {
        if phase == "waiting_exact" {
            reached_tx.send(()).unwrap();
            resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    });
    let restoring = service.clone();
    let restore_path = path_a.clone();
    let restore_id = a.clone();
    let worker = thread::spawn(move || {
        let request = serde_json::from_value(json!({"intent":"connect","project_path":restore_path,"project_id":restore_id,"restore_context":true,"recall_for":"Restore the connected project context"})).unwrap();
        restoring.command(crate::protocol::CommandRequest::Connect(request), &control)
    });
    reached_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let request =
        serde_json::from_value(json!({"intent":"connect","project_path":path_a,"project_id":b}))
            .unwrap();
    let changed = service
        .command(
            crate::protocol::CommandRequest::Connect(request),
            &RequestControl::default(),
        )
        .unwrap();
    assert_eq!(changed["project_connection"]["project_id"], b);
    resume_tx.send(()).unwrap();
    let result = worker.join().unwrap().unwrap();
    assert_eq!(result["project_connection"]["project_id"], a);
    let groups = result["recall_result"]["rules"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0]["applicability"],
        json!({"scope":["project"],"project_id":a})
    );
    let items = groups[0]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["what_to_remember"], "Project A rule");
    let reader = ControlReader::open(&service.identity.local).unwrap();
    assert_eq!(
        reader
            .exact_association(&service.identity.binding_id, &path_a)
            .unwrap()
            .unwrap()
            .project_id,
        b
    );
}

#[test]
fn blocked_mutation_does_not_block_query_and_queued_cancellation() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let service = Arc::new(
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap(),
    );
    let lock = rusqlite::Connection::open(local.join("control.sqlite")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let sender = service.lane_sender();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = sender.call(
            LaneCommand::SyncPersist(SyncOperationRow {
                id: "first".into(),
                source: "one".into(),
                state_json: "{}".into(),
                active: false,
            }),
            &RequestControl::default(),
        );
        done_tx.send(result.is_ok()).unwrap();
    });
    assert!(done_rx.recv_timeout(Duration::from_millis(150)).is_err());
    let (query_tx, query_rx) = mpsc::channel();
    let query_service = service.clone();
    let query = thread::spawn(move || {
        let result = query_service.query(
            QueryRequest::Recall(RecallRequest::default()),
            &RequestControl::default(),
        );
        query_tx.send(result).unwrap();
    });
    assert!(query_rx.recv_timeout(Duration::from_secs(2)).is_ok());
    let cancel = RequestControl::default();
    let queued_control = cancel.clone();
    let sender = service.lane_sender();
    let queued = thread::spawn(move || {
        sender.call(
            LaneCommand::SyncPersist(SyncOperationRow {
                id: "cancelled".into(),
                source: "two".into(),
                state_json: "{}".into(),
                active: false,
            }),
            &queued_control,
        )
    });
    thread::sleep(Duration::from_millis(100));
    cancel.cancel.store(true, Ordering::Release);
    assert!(matches!(queued.join().unwrap(),Err(error) if error.code=="cancelled"));
    lock.execute_batch("COMMIT").unwrap();
    assert!(done_rx.recv_timeout(Duration::from_secs(4)).unwrap());
    worker.join().unwrap();
    query.join().unwrap();
    let count: i64 = lock
        .query_row(
            "SELECT count(*) FROM sync_operations WHERE operation_id='cancelled'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn busy_pointer_write_preserves_generation_then_retries() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    wait_for(|| {
        service.projection.status().state == crate::projection::ProjectionState::Running
            && service.projection.generations().pin().is_ok()
    });
    let before = ControlReader::open(&local)
        .unwrap()
        .active_projection()
        .unwrap()
        .unwrap();
    let exact_bytes = std::fs::read(&before.2).unwrap();
    let lexical_bytes = std::fs::read(&before.3).unwrap();
    let generations = service.projection.generations();
    let shadow = ExactIndexWriter::rebuild_shadow_in(
        &local.join("projection"),
        &service.source,
        &RequestControl::default(),
    )
    .unwrap();
    let staged = generations.stage(shadow).unwrap();
    let generation = ActiveGeneration {
        id: staged.generation_id().into(),
        epoch: staged.epoch().into(),
        exact_file: staged.exact_file().to_owned(),
        lexical_file: staged.lexical_file().to_owned(),
    };
    let pin = generations.pin().unwrap();
    let lock = rusqlite::Connection::open(local.join("control.sqlite")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let pointer = PointerSink(service.lane_sender());
    let result = pointer.persist_active(&service.identity.binding_id, &generation);
    assert!(result.is_err());
    assert_eq!(
        ControlReader::open(&local)
            .unwrap()
            .active_projection()
            .unwrap()
            .unwrap(),
        before
    );
    assert!(generations.pin().is_ok());
    assert!(generations.take_retired().is_empty());
    assert!(before.2.is_file() && before.3.is_file());
    assert_eq!(std::fs::read(&before.2).unwrap(), exact_bytes);
    assert_eq!(std::fs::read(&before.3).unwrap(), lexical_bytes);
    lock.execute_batch("COMMIT").unwrap();
    pointer
        .persist_active(&service.identity.binding_id, &generation)
        .unwrap();
    generations.commit(staged).unwrap();
    assert_eq!(
        ControlReader::open(&local)
            .unwrap()
            .active_projection()
            .unwrap()
            .unwrap()
            .0,
        generation.id
    );
    drop(pin);
    assert!(generations
        .take_retired()
        .iter()
        .any(|(exact, _)| exact == &before.2));
}

#[test]
fn follow_up_failure_keeps_connection_response_and_diagnostics() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let project = id();
    let response = agentlaw_flows::ConnectResponse {
        code: None,
        project_connection: Some(agentlaw_flows::ProjectConnection {
            project_id: project.clone(),
            project_path: dir.path().to_string_lossy().into_owned(),
        }),
        candidates: vec![],
        recall_result: None,
    };
    let control = RequestControl::default();
    control.cancel.store(true, Ordering::Release);
    let result = service
        .finish_connect(
            response,
            Some(agentlaw_flows::apply::FollowUp {
                restore: true,
                recall_for: Some("context".into()),
            }),
            &control,
            &service.identity,
        )
        .unwrap();
    assert_eq!(result["project_connection"]["project_id"], project);
    assert!(result["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "exact_preparation_incomplete"));
    assert!(result["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "restore_recall_failed"));
}

#[test]
fn restore_request_pins_the_project_not_its_mutable_path() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let project_a = id();
    let project_b = id();
    let path = dir.path().to_string_lossy().into_owned();
    let db = rusqlite::Connection::open(service.identity.local.join("control.sqlite")).unwrap();
    db.execute(
        "INSERT INTO associations(binding,path,project) VALUES(?1,?2,?3)",
        rusqlite::params![service.identity.binding_id, path, project_a],
    )
    .unwrap();
    // A's connection result was already produced; the same path is now rebound to B.
    db.execute(
        "UPDATE associations SET project=?1 WHERE binding=?2 AND path=?3",
        rusqlite::params![project_b, service.identity.binding_id, path],
    )
    .unwrap();
    let result = restore_connected(Some(&project_a), Some("restore".into()), |request, id| {
        assert!(request.selected_project_id.is_none());
        assert!(request.project_path.is_none());
        let reader = ControlReader::open(&service.identity.local).unwrap();
        assert_eq!(
            reader
                .exact_association(&service.identity.binding_id, &path)
                .unwrap()
                .unwrap()
                .project_id,
            project_b
        );
        assert_ne!(id, project_b);
        Ok(json!({"project_id":id}))
    })
    .unwrap();
    assert_eq!(result["project_id"], project_a);
}

#[test]
fn interrupted_initialization_can_retry_before_marker_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    let identity = StoreIdentity {
        root: root.clone(),
        local: local.clone(),
        user_id: id(),
        machine_id: id(),
        binding_id: id(),
        history_limit: 8192,
        response_limit: 65536,
        memory_candidate_limit: agentlaw_flows::store::DEFAULT_MEMORY_CANDIDATE_LIMIT,
        procedure_candidate_limit: agentlaw_flows::store::DEFAULT_PROCEDURE_CANDIDATE_LIMIT,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    let invalid = dir.path().join("not-a-directory");
    std::fs::write(&invalid, b"file").unwrap();
    let mut invalid_deps = deps(dir.path());
    invalid_deps.coordination = invalid;
    let retry = StoreIdentity {
        root,
        local: local.clone(),
        user_id: identity.user_id.clone(),
        machine_id: identity.machine_id.clone(),
        binding_id: identity.binding_id.clone(),
        history_limit: identity.history_limit,
        response_limit: identity.response_limit,
        memory_candidate_limit: identity.memory_candidate_limit,
        procedure_candidate_limit: identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    assert!(StoreService::open(identity, invalid_deps, &RequestControl::default()).is_err());
    assert!(!local.join("control-initialized.json").exists());
    assert!(!local.join("canonical/source-fence").exists());
    let service = StoreService::open(retry, deps(dir.path()), &RequestControl::default()).unwrap();
    assert!(local.join("canonical/source-fence").is_file());
    assert!(local.join("control-initialized.json").is_file());
    service.close();
}

#[test]
fn established_binding_with_missing_fence_is_not_reinitialized() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let retry = StoreIdentity {
        root: service.identity.root.clone(),
        local: service.identity.local.clone(),
        user_id: service.identity.user_id.clone(),
        machine_id: service.identity.machine_id.clone(),
        binding_id: service.identity.binding_id.clone(),
        history_limit: service.identity.history_limit,
        response_limit: service.identity.response_limit,
        memory_candidate_limit: service.identity.memory_candidate_limit,
        procedure_candidate_limit: service.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    let fence = retry.local.join("canonical/source-fence");
    let saved = retry.local.join("canonical/saved-fence");
    service.close();
    drop(service);
    std::fs::rename(&fence, &saved).unwrap();
    assert!(StoreService::open(retry, deps(dir.path()), &RequestControl::default()).is_err());
    assert!(!fence.exists());
    assert!(saved.is_file());
}

#[test]
fn startup_rediscovers_and_removes_retired_files() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let old = service
        .identity
        .local
        .join("projection")
        .join("exact-retired.sqlite");
    let lexical = old.with_file_name("lexical-retired.sqlite");
    std::fs::write(&old, b"old").unwrap();
    std::fs::write(&lexical, b"old").unwrap();
    let mut wal = old.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    std::fs::write(&wal, b"old").unwrap();
    service.projection.wake();
    // Rediscovery occurs on startup, not merely on a wake.
    let identity = StoreIdentity {
        root: service.identity.root.clone(),
        local: service.identity.local.clone(),
        user_id: service.identity.user_id.clone(),
        machine_id: service.identity.machine_id.clone(),
        binding_id: service.identity.binding_id.clone(),
        history_limit: service.identity.history_limit,
        response_limit: service.identity.response_limit,
        memory_candidate_limit: service.identity.memory_candidate_limit,
        procedure_candidate_limit: service.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    service.close();
    drop(service);
    let reopened =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    wait_for(|| !old.exists() && !lexical.exists() && !wal.exists());
    reopened.close();
}

#[test]
fn corrupt_control_bytes_are_preserved_and_open_fails() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let identity = StoreIdentity {
        root: service.identity.root.clone(),
        local: local.clone(),
        user_id: service.identity.user_id.clone(),
        machine_id: service.identity.machine_id.clone(),
        binding_id: service.identity.binding_id.clone(),
        history_limit: service.identity.history_limit,
        response_limit: service.identity.response_limit,
        memory_candidate_limit: service.identity.memory_candidate_limit,
        procedure_candidate_limit: service.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    service.close();
    drop(service);
    let file = local.join("control.sqlite");
    let damaged = b"damaged control bytes";
    std::fs::write(&file, damaged).unwrap();
    assert!(StoreService::open(identity, deps(dir.path()), &RequestControl::default()).is_err());
    assert_eq!(std::fs::read(file).unwrap(), damaged);
}

#[test]
fn corrupt_source_fence_is_preserved_and_open_fails() {
    let (dir, identity) = fixture();
    let local = identity.local.clone();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let identity = StoreIdentity {
        root: service.identity.root.clone(),
        local: local.clone(),
        user_id: service.identity.user_id.clone(),
        machine_id: service.identity.machine_id.clone(),
        binding_id: service.identity.binding_id.clone(),
        history_limit: service.identity.history_limit,
        response_limit: service.identity.response_limit,
        memory_candidate_limit: service.identity.memory_candidate_limit,
        procedure_candidate_limit: service.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    service.close();
    drop(service);
    let file = local.join("canonical/source-fence");
    let damaged = b"damaged source fence";
    std::fs::write(&file, damaged).unwrap();
    assert!(StoreService::open(identity, deps(dir.path()), &RequestControl::default()).is_err());
    assert_eq!(std::fs::read(file).unwrap(), damaged);
}

#[cfg(windows)]
#[test]
fn locked_retired_file_is_retried_on_next_start() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let old = service
        .identity
        .local
        .join("projection")
        .join("exact-retired.sqlite");
    std::fs::write(&old, b"old").unwrap();
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&old)
        .unwrap();
    let identity = StoreIdentity {
        root: service.identity.root.clone(),
        local: service.identity.local.clone(),
        user_id: service.identity.user_id.clone(),
        machine_id: service.identity.machine_id.clone(),
        binding_id: service.identity.binding_id.clone(),
        history_limit: service.identity.history_limit,
        response_limit: service.identity.response_limit,
        memory_candidate_limit: service.identity.memory_candidate_limit,
        procedure_candidate_limit: service.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    service.close();
    drop(service);
    let reopened =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    thread::sleep(Duration::from_millis(300));
    assert!(old.exists());
    let identity = StoreIdentity {
        root: reopened.identity.root.clone(),
        local: reopened.identity.local.clone(),
        user_id: reopened.identity.user_id.clone(),
        machine_id: reopened.identity.machine_id.clone(),
        binding_id: reopened.identity.binding_id.clone(),
        history_limit: reopened.identity.history_limit,
        response_limit: reopened.identity.response_limit,
        memory_candidate_limit: reopened.identity.memory_candidate_limit,
        procedure_candidate_limit: reopened.identity.procedure_candidate_limit,
        config_file: Some(std::path::PathBuf::from("test-config.json")),
    };
    reopened.close();
    drop(reopened);
    drop(locked);
    let reopened =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    wait_for(|| !old.exists());
    reopened.close();
}

#[test]
fn sync_command_runs_git_work_through_the_store_handle() {
    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let request = serde_json::from_value(
        json!({"command":"status","operation_id":"00000000-0000-4000-8000-000000000000"}),
    )
    .unwrap();
    let result = service.command(CommandRequest::Sync(request), &RequestControl::default());
    assert!(
        matches!(&result, Err(error) if error.code == "sync_operation_not_found"),
        "{result:?}"
    );
}

fn configured_store_model(
    dir: &std::path::Path,
    missing_assets: bool,
) -> (
    StoreDeps,
    crate::model::ModelHandle,
    crate::host::supervision::Supervisor,
) {
    use crate::{
        host::supervision::Supervisor,
        model::{run_model_component, ModelHandle},
        ports::{ComponentId, ComponentKind, HealthSink},
        projection::ProjectionConfig,
        semantic::{SemanticConfig, SemanticIndexer, SemanticSearch},
        test_support::{model_assets, model_child_executable},
    };
    let ids = agentlaw_worker::supervisor::ModelRequestIds::new();
    let health = HealthSink::default();
    let indexer = SemanticIndexer::start(
        SemanticConfig::new(dir.join("semantic"), "test".into()),
        ids.clone(),
        health.clone(),
    )
    .unwrap();
    let handle = ModelHandle::new();
    handle.set_warm(true);
    let waker = handle.clone();
    indexer.set_model_waker(Arc::new(move || waker.wake()));
    let mut assets = model_assets(&dir.join("assets"));
    if missing_assets {
        assets.onnx_model = dir.join("assets/missing.onnx");
    }
    std::fs::create_dir_all(dir.join("worker")).unwrap();
    let config = agentlaw_worker::RuntimeConfig {
        state_dir: dir.join("worker"),
        executable: model_child_executable(),
        model: Some(assets),
    };
    let supervisor = Supervisor::new(health.clone());
    let work = indexer.clone();
    let sink = health.clone();
    let worker_handle = handle.clone();
    supervisor
        .spawn(
            ComponentId {
                binding: None,
                kind: ComponentKind::Model,
            },
            move |stop| {
                run_model_component(
                    config.clone(),
                    Arc::new(work.clone()),
                    ids.clone(),
                    sink.clone(),
                    worker_handle.clone(),
                    stop,
                )
            },
        )
        .unwrap();
    let dependencies = StoreDeps {
        health,
        semantic: Arc::new(SemanticSearch::new(indexer.clone(), handle.clone())),
        indexer,
        projection: ProjectionConfig::new(),
        coordination: dir.join("coordination"),
        state: dir.join("state"),
    };
    (dependencies, handle, supervisor)
}

#[test]
fn failing_configured_model_keeps_store_operations_available_and_cancellation_unpublished() {
    use crate::ports::ComponentKind;
    let (dir, identity) = fixture();
    let (dependencies, handle, supervisor) = configured_store_model(dir.path(), true);
    let indexer = dependencies.indexer.clone();
    let health = dependencies.health.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    wait_for(|| {
        health.snapshot().iter().any(|(id, status)| {
            id.kind == ComponentKind::Model
                && status
                    .reason
                    .as_deref()
                    .is_some_and(|r| r.contains("fixture model assets missing"))
        })
    });
    let before = service.source.read_snapshot().unwrap().position().clone();
    let remembered = service.command(CommandRequest::Remember(serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"Lexical persistence survives model failure.","evidence":"Observed","applies_to":["user"]}]})).unwrap()), &RequestControl::default()).unwrap();
    assert_eq!(remembered["status"], "remembered");
    assert!(service.source.read_snapshot().unwrap().position().sequence > before.sequence);
    let memory_id = remembered["results"][0]["memory_ref"]["memory_id"].clone();
    assert_ne!(handle.snapshot().state, agentlaw_worker::WorkerState::Ready);
    let query_control = RequestControl::default();
    let recalled = thread::scope(|scope| {
        let (done_tx, done_rx) = mpsc::channel();
        let service = &service;
        let control = query_control.clone();
        let memory_id = memory_id.clone();
        scope.spawn(move || {
            let result = service.query(
                QueryRequest::Recall(serde_json::from_value(json!({"recall_for":"Lexical persistence survives","memory_ids":[memory_id]})).unwrap()),
                &control,
            );
            let _ = done_tx.send(result);
        });
        match done_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(result) => result.unwrap(),
            Err(error) => {
                query_control.cancel.store(true, Ordering::Release);
                panic!(
                    "recall did not complete while the configured model remained unavailable: {error}"
                );
            }
        }
    });
    assert_ne!(handle.snapshot().state, agentlaw_worker::WorkerState::Ready);
    assert_eq!(recalled["semantic_complete"], false, "{recalled}");
    assert_eq!(
        recalled["memories"][0]["current_heads"][0]["what_to_remember"],
        "Lexical persistence survives model failure."
    );
    let lexical = service
        .query(
            QueryRequest::Recall(
                serde_json::from_value(json!({"recall_for":"Lexical persistence survives"}))
                    .unwrap(),
            ),
            &RequestControl::default(),
        )
        .unwrap();
    assert_eq!(lexical["semantic_complete"], false, "{lexical}");
    assert!(
        lexical["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["memory_id"] == memory_id)
            || lexical["memories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["memory_id"] == memory_id),
        "{lexical}"
    );
    assert!(
        recalled["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"]
                .as_str()
                .is_some_and(|c| c.starts_with("semantic_channel_"))),
        "{recalled}"
    );
    let before_cancel = service.source.read_snapshot().unwrap().position().clone();
    let control = RequestControl::default();
    control.cancel.store(true, Ordering::Release);
    let cancelled = service.command(CommandRequest::Remember(serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"This cancelled observation must never publish.","evidence":"Observed","applies_to":["user"]}]})).unwrap()), &control);
    assert!(matches!(cancelled, Err(error) if error.code == "cancelled"));
    assert_eq!(
        service.source.read_snapshot().unwrap().position(),
        &before_cancel
    );
    let path = dir.path().join("project");
    std::fs::create_dir(&path).unwrap();
    let connected = service.command(CommandRequest::Connect(serde_json::from_value(json!({"project_path":path,"intent":"create","project_name":"Failing model project","restore_context":true,"recall_for":"Restore project context"})).unwrap()), &RequestControl::default()).unwrap();
    assert_eq!(
        stored_project_for_folder(&service.identity.local, &service.identity.binding_id, &path)
            .unwrap(),
        connected["project_connection"]["project_id"]
            .as_str()
            .unwrap()
    );
    service.close();
    supervisor.shutdown();
    assert!(indexer.shutdown(Duration::from_secs(10)));
    assert_eq!(
        connected["code"], "restore_preparation_incomplete",
        "{connected}"
    );
    assert!(
        connected["turn_instruction"]
            .as_str()
            .is_some_and(|s| s.contains("Repeat") || s.contains("resume")),
        "{connected}"
    );
}

#[test]
fn fr_06_5_restore_after_model_crash_keeps_incomplete_guidance_with_mandatory_content_in_a_file() {
    let (dir, mut identity) = fixture();
    identity.response_limit = 4096;
    let (dependencies, handle, supervisor) = configured_store_model(dir.path(), false);
    let indexer = dependencies.indexer.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    let body = "A mandatory rule must be read in full before resuming project work.\n".repeat(600);
    let saved = service.command(
        CommandRequest::Remember(serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":body,"evidence":"Observed mandatory context","applies_to":["user"],"is_rule":true}]})).unwrap()),
        &RequestControl::default(),
    ).unwrap();
    assert_eq!(saved["status"], "remembered");
    let memory_id = saved["results"][0]["memory_ref"]["memory_id"].clone();
    wait_for(|| {
        handle.snapshot().state == agentlaw_worker::WorkerState::Ready
            && indexer
                .progress(&service.identity.binding_id)
                .is_some_and(|p| p.complete)
    });
    let target = service.source.read_snapshot().unwrap().position().clone();
    let prepared = service.ensure_target(target, &RequestControl::default());
    assert!(matches!(prepared.exact, ExactPreparation::Complete { .. }));
    assert!(matches!(
        prepared.semantic,
        Ok(SemanticCoverage::CompleteAt(_))
    ));
    // Only the subsequent restore query crashes the child; source indexing can finish first.
    let crash_query = "restore query crashes the ready child";
    std::fs::write(dir.path().join("assets/crash-query"), crash_query).unwrap();
    let path = dir.path().join("file-restore-project");
    std::fs::create_dir(&path).unwrap();
    let result = service.command(
        CommandRequest::Connect(serde_json::from_value(json!({"project_path":path,"intent":"create","project_name":"File restore project","restore_context":true,"recall_for":crash_query})).unwrap()),
        &RequestControl::default(),
    ).unwrap();
    assert!(
        dir.path().join("assets/crashed").is_file(),
        "restore query did not reach the ready child"
    );
    assert_eq!(
        result["recall_result"]["code"], "complete_content_in_file",
        "{result}"
    );
    assert_eq!(result["recall_result"]["content_read"], false, "{result}");
    let artifact = result["recall_result"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let delivered: Value = serde_json::from_slice(&std::fs::read(artifact).unwrap()).unwrap();
    assert_eq!(delivered["semantic_complete"], false, "{delivered}");
    assert!(delivered["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "semantic_channel_incomplete"));
    let rule = delivered["rules"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["memory_id"] == memory_id)
        .unwrap();
    assert_eq!(rule["what_to_remember"], body);
    let project_id =
        stored_project_for_folder(&service.identity.local, &service.identity.binding_id, &path)
            .unwrap();
    assert_eq!(result["project_connection"]["project_id"], project_id);
    assert!(
        !result["diagnostics"].as_array().is_some_and(|items| items
            .iter()
            .any(|d| d["code"] == "semantic_preparation_incomplete")),
        "the child must crash after successful preparation, not during it: {result}"
    );
    service.close();
    supervisor.shutdown();
    assert!(indexer.shutdown(Duration::from_secs(10)));
    assert_eq!(result["code"], "restore_preparation_incomplete", "{result}");
    assert!(
        result["turn_instruction"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{result}"
    );
    assert!(result["project_connection"].is_object());
    assert!(result["recall_result"].is_object());
}

fn retained_storage_image(root: &std::path::Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    fn visit(
        base: &std::path::Path,
        path: &std::path::Path,
        files: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
    ) {
        if !path.exists() {
            return;
        }
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(base, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(base).unwrap().to_owned(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, &root.join("source"), &mut files);
    visit(root, &root.join("local/canonical"), &mut files);
    for name in ["control.sqlite", "control.sqlite-wal"] {
        let path = root.join("local").join(name);
        if path.exists() {
            files.insert(
                path.strip_prefix(root).unwrap().to_owned(),
                std::fs::read(path).unwrap(),
            );
        }
    }
    files
}

#[test]
fn corruption_at_open_preserves_retained_proposals_and_decided_recovery_material() {
    use agentlaw_storage::{CurrentUnit, FaultPoint, Head, Mutation, UnitState};
    for damaged_file in ["control.sqlite", "canonical/source-fence"] {
        let (dir, identity) = fixture();
        let dependencies = deps(dir.path());
        let indexer = dependencies.indexer.clone();
        let service =
            StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
        let first = service.command(CommandRequest::Remember(serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"An exact duplicate requires explicit review.","evidence":"Observed","applies_to":["user"]}]})).unwrap()), &RequestControl::default()).unwrap();
        assert_eq!(first["status"], "remembered");
        let pending = service.command(CommandRequest::Remember(serde_json::from_value(json!({"memories":[{"operation":"create","what_to_remember":"An exact duplicate requires explicit review.","evidence":"Observed","applies_to":["user"]}]})).unwrap()), &RequestControl::default()).unwrap();
        assert_eq!(pending["status"], "resolution_required");
        let reference = serde_json::from_value(pending["pending_batch_ref"].clone()).unwrap();
        let retained = ControlReader::open(&service.identity.local)
            .unwrap()
            .pending_inspect(&service.identity.binding_id, &reference)
            .unwrap();
        assert_eq!(retained["status"], "pending");
        let identity = StoreIdentity {
            root: service.identity.root.clone(),
            local: service.identity.local.clone(),
            user_id: service.identity.user_id.clone(),
            machine_id: service.identity.machine_id.clone(),
            binding_id: service.identity.binding_id.clone(),
            history_limit: service.identity.history_limit,
            response_limit: service.identity.response_limit,
            memory_candidate_limit: service.identity.memory_candidate_limit,
            procedure_candidate_limit: service.identity.procedure_candidate_limit,
            config_file: service.identity.config_file.clone(),
        };
        service.close();
        drop(service);
        assert!(indexer.shutdown(Duration::from_secs(10)));
        let store = Store::open_with_coordination(
            &identity.root,
            identity.local.join("canonical"),
            dir.path().join("coordination"),
        )
        .unwrap();
        let result = store.publish_with_fault(&id(), vec![Mutation { unit: CurrentUnit { entity_id: id(), entity_type:"memory".into(), state:UnitState::Live { heads:vec![Head { metadata:json!({"change_id":id(),"applicability":{"scope":"user"},"origin":{"machine_id":identity.machine_id,"user_id":identity.user_id},"recorded_at_ms":0,"is_rule":false,"relations":[],"work_targets":[]}), body:"Decided recovery data must remain available.".into() }] } }, expected_versions:vec![], evidence:"Interrupted publication".into() }], Some(FaultPoint::Decision));
        assert!(matches!(
            result,
            Err(agentlaw_storage::Error::Interrupted(FaultPoint::Decision))
        ));
        drop(store);
        let before_damage = retained_storage_image(dir.path());
        assert!(
            before_damage
                .values()
                .any(|bytes| String::from_utf8_lossy(bytes)
                    .contains("Decided recovery data must remain available.")),
            "recovery material must exist before corruption"
        );
        let file = identity.local.join(damaged_file);
        if damaged_file == "control.sqlite" {
            use std::io::{Seek, SeekFrom, Write};
            let mut file = std::fs::OpenOptions::new().write(true).open(file).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.write_all(b"damaged control!").unwrap();
            file.sync_all().unwrap();
        } else {
            std::fs::write(file, b"damaged source fence").unwrap();
        }
        let baseline = retained_storage_image(dir.path());
        let reopened = StoreService::open(identity, deps(dir.path()), &RequestControl::default());
        let error = match reopened {
            Err(error) => error,
            Ok(service) => {
                service.close();
                panic!("corrupt binding opened successfully")
            }
        };
        assert_eq!(
            retained_storage_image(dir.path()),
            baseline,
            "opening {damaged_file} changed retained or recovery bytes"
        );
        assert!(
            error.to_string().to_lowercase().contains("corrupt")
                || error.to_string().contains("database")
                || error.to_string().contains("fence"),
            "{error:?}"
        );
    }
}

mod continuity;

#[test]
fn binding_rejects_a_different_machine_identity() {
    let (dir, identity) = fixture();
    let machine = identity.machine_id.clone();
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    assert_eq!(service.identity.machine_id, machine);
    let identity = StoreIdentity {
        machine_id: id(),
        ..service.identity_for_test()
    };
    service.close();
    assert!(indexer.shutdown(Duration::from_secs(10)));
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    assert!(StoreService::open(identity, dependencies, &RequestControl::default()).is_err());
    assert!(indexer.shutdown(Duration::from_secs(10)));
    let (other, mut identity) = fixture();
    identity.machine_id = machine.clone();
    let dependencies = deps(other.path());
    let indexer = dependencies.indexer.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    assert_eq!(service.identity.machine_id, machine);
    service.close();
    assert!(indexer.shutdown(Duration::from_secs(10)));
}
#[test]
fn failed_store_switch_does_not_initialize_target() {
    let (dir, identity) = fixture();
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    let original = service.identity_for_test();
    let b = dir.path().join("other-source");
    let switched = StoreIdentity {
        root: b.clone(),
        ..service.identity_for_test()
    };
    service.close();
    assert!(indexer.shutdown(Duration::from_secs(10)));
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    assert!(StoreService::open(switched, dependencies, &RequestControl::default()).is_err());
    assert!(!b.exists());
    assert!(indexer.shutdown(Duration::from_secs(10)));
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    let reopened = StoreService::open(original, dependencies, &RequestControl::default());
    assert!(reopened.is_ok());
    reopened.unwrap().close();
    assert!(indexer.shutdown(Duration::from_secs(10)));
}
impl StoreService {
    fn identity_for_test(&self) -> StoreIdentity {
        StoreIdentity {
            root: self.identity.root.clone(),
            local: self.identity.local.clone(),
            user_id: self.identity.user_id.clone(),
            machine_id: self.identity.machine_id.clone(),
            binding_id: self.identity.binding_id.clone(),
            history_limit: self.identity.history_limit,
            response_limit: self.identity.response_limit,
            memory_candidate_limit: self.identity.memory_candidate_limit,
            procedure_candidate_limit: self.identity.procedure_candidate_limit,
            config_file: self.identity.config_file.clone(),
        }
    }
}
#[test]
fn pending_notices_are_scoped_sorted_and_exclude_decided_work() {
    let (dir, identity) = fixture();
    let dependencies = deps(dir.path());
    let indexer = dependencies.indexer.clone();
    let service = StoreService::open(identity, dependencies, &RequestControl::default()).unwrap();
    let connect = |name: &str| {
        let path = dir.path().join(name);
        service
            .command(
                CommandRequest::Connect(
                    serde_json::from_value(
                        json!({"project_path":path,"intent":"create","project_name":name}),
                    )
                    .unwrap(),
                ),
                &RequestControl::default(),
            )
            .unwrap()
    };
    let a = connect("Project A");
    let b = connect("Project B");
    let project_a = a["project_connection"]["project_id"].as_str().unwrap();
    let project_b = b["project_connection"]["project_id"].as_str().unwrap();
    let control =
        rusqlite::Connection::open(service.identity.local.join("control.sqlite")).unwrap();
    for (id, binding, project, status) in [
        (
            "b",
            service.identity.binding_id.as_str(),
            Some(project_a),
            "pending",
        ),
        ("a", service.identity.binding_id.as_str(), None, "pending"),
        (
            "c",
            service.identity.binding_id.as_str(),
            Some(project_b),
            "pending",
        ),
        ("d", service.identity.binding_id.as_str(), None, "discarded"),
        ("e", "other-binding", None, "pending"),
    ] {
        control.execute("INSERT INTO pending(id,version,binding,payload,status) VALUES(?1,'version',?2,?3,?4)",
            rusqlite::params![id, binding, json!({"context":{"project_id":project}}).to_string(), status]).unwrap();
    }
    for (project, expected_ids) in [
        (None, vec!["a"]),
        (Some(project_a), vec!["a", "b"]),
        (Some(project_b), vec!["a", "c"]),
    ] {
        let reader = ControlReader::open(&service.identity.local).unwrap();
        let actual = reader
            .pending_notices(&service.identity.binding_id, project)
            .unwrap();
        let response = match project {
            None => service.query(
                QueryRequest::Recall(RecallRequest::default()),
                &RequestControl::default(),
            ),
            Some(project) => {
                service.with_read_ctx(&service.identity, &RequestControl::default(), |ctx| {
                    service
                        .reads
                        .run_recall_for_project(ctx, RecallRequest::default(), project)
                })
            }
        }
        .unwrap();
        assert_eq!(json!(actual), response["pending_batches"]);
        let ids: Vec<_> = actual
            .iter()
            .map(|v| v["pending_batch_ref"]["pending_batch_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected_ids);
    }
    service.close();
    assert!(indexer.shutdown(Duration::from_secs(10)));
}

#[test]
fn fr_06_5_at20_t_delete_memory_protects_required_references_and_preserves_history() {
    use agentlaw_contracts::{parse_request, Request};

    let (dir, identity) = fixture();
    let service =
        StoreService::open(identity, deps(dir.path()), &RequestControl::default()).unwrap();
    let control = RequestControl::default();
    let submit_batch = |service: &StoreService, memories| {
        let input = json!({"action":"remember_this","remember_this":{"memories":memories}});
        let Request::RememberThis(request) = parse_request(&input.to_string())? else {
            panic!("Expected a remember request");
        };
        service.command(CommandRequest::Remember(request), &control)
    };
    let submit = |proposal| submit_batch(&service, json!([proposal]));
    let save = |proposal| {
        let result = submit(proposal).unwrap();
        assert_eq!(result["status"], "remembered", "{result}");
        result["results"][0]["memory_ref"].clone()
    };
    let rule_body = "Retain release approval records.";
    let rule = save(
        json!({"operation":"create","what_to_remember":rule_body,"evidence":"Approved policy","applies_to":["user"],"is_rule":true}),
    );
    let memory_body = "The audit record is in the release archive.";
    let dependent = save(json!({
        "operation":"create","what_to_remember":memory_body,"evidence":"Observed archive",
        "applies_to":["user"],"required_memory_ids":[rule["memory_id"]]
    }));
    let recall = |reference: &Value| {
        service.query(
            QueryRequest::Recall(
                serde_json::from_value(json!({"memory_ids":[reference["memory_id"]]})).unwrap(),
            ),
            &control,
        )
    };
    let delete = |reference: &Value| {
        submit(
            json!({"operation":"delete_memory","parent_refs":[reference],"evidence":"User approved deletion"}),
        )
    };
    let blocked = delete(&rule).unwrap_err();
    assert_eq!(blocked.code, "invalid_input", "{blocked:?}");
    let still_current = recall(&rule).unwrap();
    assert_eq!(
        still_current["memories"][0]["current_heads"][0]["memory_ref"],
        rule
    );
    assert_eq!(
        still_current["memories"][0]["current_heads"][0]["what_to_remember"],
        rule_body
    );

    let detached = save(
        json!({"operation":"evolve","parent_refs":[dependent],"required_memory_ids":[],"evidence":"User removed the required reference"}),
    );
    let read_history = |fields| {
        service
            .query(
                QueryRequest::History(serde_json::from_value(fields).unwrap()),
                &control,
            )
            .unwrap()
    };
    for (reference, body) in [(&rule, rule_body), (&detached, memory_body)] {
        let history = read_history(json!({"memory_id":reference["memory_id"],"context_layers":3}));
        let original = history["latest_changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|change| {
                change["markdown_diff"]
                    .as_str()
                    .is_some_and(|diff| diff.contains(body))
            })
            .unwrap_or_else(|| panic!("{history}"));
        delete(reference).unwrap();
        let missing = recall(reference).unwrap();
        assert_eq!(missing["code"], "exact_selection_incomplete", "{missing}");
        assert_eq!(
            missing["missing_ids"]["memory_ids"],
            json!([reference["memory_id"]]),
            "{missing}"
        );
        assert_eq!(
            missing["missing_ids"]["procedure_ids"],
            json!([]),
            "{missing}"
        );
        let retained = read_history(json!({
            "memory_id":reference["memory_id"],
            "start_change_id":original["change_id"],"end_change_id":original["change_id"]
        }));
        assert_eq!(retained["changes"], json!([original]), "{retained}");
    }

    let (batch_dir, identity) = fixture();
    let batch_store = StoreService::open(identity, deps(batch_dir.path()), &control).unwrap();
    let submit = |memories| submit_batch(&batch_store, memories);
    let save = |proposal| {
        let saved = submit(json!([proposal])).unwrap();
        assert_eq!(saved["status"], "remembered", "{saved}");
        saved["results"][0]["memory_ref"].clone()
    };
    let rule = save(
        json!({"operation":"create","what_to_remember":rule_body,"evidence":"Approved policy","applies_to":["user"],"is_rule":true}),
    );
    let dependent = |body| {
        save(
            json!({"operation":"create","what_to_remember":body,"evidence":"Observed dependency","applies_to":["user"],"required_memory_ids":[rule["memory_id"]]}),
        )
    };
    let first = dependent("The published audit requires the release policy.");
    let second = dependent("The incident worksheet also requires the release policy.");
    let snapshot = |reference: &Value| {
        let fields = json!({"memory_ids":[reference["memory_id"]]});
        let current = batch_store
            .query(
                QueryRequest::Recall(serde_json::from_value(fields).unwrap()),
                &control,
            )
            .unwrap();
        let fields = json!({"memory_id":reference["memory_id"],"context_layers":3});
        let history = batch_store
            .query(
                QueryRequest::History(serde_json::from_value(fields).unwrap()),
                &control,
            )
            .unwrap();
        (
            current["memories"].clone(),
            history["latest_changes"].clone(),
        )
    };
    let before = [&rule, &first, &second].map(&snapshot);
    let detach = |reference: &Value| json!({"operation":"evolve","parent_refs":[reference],"required_memory_ids":[],"evidence":"User approved removal of the required reference"});
    let deletion = json!({"operation":"delete_memory","parent_refs":[rule],"evidence":"User approved deleting the release policy"});
    let blocked = submit(json!([detach(&first), deletion])).unwrap_err();
    assert_eq!(blocked.code, "invalid_input", "{blocked:?}");
    assert_eq!([&rule, &first, &second].map(&snapshot), before);
    let saved = submit(json!([detach(&first), detach(&second), deletion])).unwrap();
    assert_eq!(saved["status"], "remembered", "{saved}");
    let missing = batch_store
        .query(
            QueryRequest::Recall(
                serde_json::from_value(json!({"memory_ids":[rule["memory_id"]]})).unwrap(),
            ),
            &control,
        )
        .unwrap();
    assert_eq!(missing["code"], "exact_selection_incomplete", "{missing}");
    assert_eq!(
        missing["missing_ids"]["memory_ids"],
        json!([rule["memory_id"]])
    );
    for reference in [&first, &second] {
        let current = snapshot(reference).0;
        let head = &current[0]["current_heads"][0];
        assert_eq!(head["memory_ref"]["memory_id"], reference["memory_id"]);
        let version = head["memory_ref"]["observed_version"].as_str().unwrap();
        assert_ne!(Some(version), reference["observed_version"].as_str());
        assert!(
            head["required_memory_ids"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "{current}"
        );
    }
}

#[test]
fn fr_06_5_at20_u_active_task_requires_close_before_deletion() {
    use agentlaw_contracts::{parse_request, Request};

    let (dir, identity) = fixture();
    let control = RequestControl::default();
    let service = StoreService::open(identity, deps(dir.path()), &control).unwrap();
    let project = dir.path().join("release");
    std::fs::create_dir(&project).unwrap();
    service
        .command(
            CommandRequest::Connect(
                serde_json::from_value(json!({
                    "project_path":project,"intent":"create","project_name":"Release"
                }))
                .unwrap(),
            ),
            &control,
        )
        .unwrap();

    let submit = |proposal| {
        let request = json!({"action":"remember_this","remember_this":{"project_path":project,"memories":[proposal]}});
        let Request::RememberThis(request) = parse_request(&request.to_string()).unwrap() else {
            panic!("expected remember_this");
        };
        service.command(CommandRequest::Remember(request), &control)
    };
    let body = "# Objective\nVerify the release.\n# Current position\nReview complete.\n# Resume point\nPublish notes.\n# References\nApproval record.\n";
    let saved = submit(json!({"operation":"create","what_to_remember":body,"evidence":"Current release work","applies_to":["project"],"in_working_set":true})).unwrap();
    assert_eq!(saved["status"], "remembered", "{saved}");
    let task = &saved["results"][0]["memory_ref"];
    let recall = |request| {
        service
            .query(
                QueryRequest::Recall(serde_json::from_value(request).unwrap()),
                &control,
            )
            .unwrap()
    };
    let current = || recall(json!({"project_path":project,"memory_ids":[task["memory_id"]]}));
    let active_count = || {
        recall(
            json!({"project_path":project,"recall_for":"Release work","include_active_tasks":true}),
        )["active_task_count"]
            .as_u64()
            .unwrap_or(0)
    };
    let history = || {
        service
            .query(
                QueryRequest::History(
                    serde_json::from_value(
                        json!({"memory_id":task["memory_id"],"context_layers":3}),
                    )
                    .unwrap(),
                ),
                &control,
            )
            .unwrap()
    };

    let before = history();
    let rejected = submit(json!({"operation":"delete_memory","parent_refs":[task],"evidence":"User asked to delete the active task"})).unwrap_err();
    assert_eq!(rejected.code, "invalid_input", "{rejected:?}");
    assert_eq!(active_count(), 1);
    let head = current()["memories"][0]["current_heads"][0].clone();
    assert_eq!(head["memory_ref"], *task);
    assert_eq!(head["what_to_remember"], body);
    assert_eq!(history()["latest_changes"], before["latest_changes"]);

    let closed = submit(json!({"operation":"evolve","parent_refs":[task],"in_working_set":false,"evidence":"User closed the completed task"})).unwrap();
    assert_eq!(closed["status"], "remembered", "{closed}");
    let closed_ref = &closed["results"][0]["memory_ref"];
    assert_ne!(closed_ref["observed_version"], task["observed_version"]);
    assert_eq!(active_count(), 0);
    let head = current()["memories"][0]["current_heads"][0].clone();
    assert_eq!(head["memory_ref"], *closed_ref);
    assert_eq!(head["what_to_remember"], body);
    assert_eq!(head["in_working_set"], false);
    let before_delete = history();

    let approval = "User separately approved deletion of the closed task";
    submit(json!({"operation":"delete_memory","parent_refs":[closed_ref],"evidence":approval}))
        .unwrap();
    let missing = current();
    assert_eq!(missing["code"], "exact_selection_incomplete", "{missing}");
    assert_eq!(
        missing["missing_ids"]["memory_ids"],
        json!([task["memory_id"]])
    );
    assert_eq!(active_count(), 0);
    let retained = history();
    let changes = retained["latest_changes"].as_array().unwrap();
    let previous = before_delete["latest_changes"].as_array().unwrap();
    assert_eq!(changes.len(), previous.len() + 1, "{retained}");
    assert!(
        previous.iter().all(|change| changes.contains(change)),
        "{retained}"
    );
    assert!(
        changes.iter().any(|change| change["evidence"] == approval),
        "{retained}"
    );
}

#[test]
fn fr_06_5_cleanup_unavailable_preserves_completed_result() {
    use agentlaw_contracts::{parse_request, Request};
    use std::fs;

    let (dir, identity) = fixture();
    let source = Store::open_with_coordination(
        &identity.root,
        identity.local.join("canonical"),
        dir.path().join("coordination"),
    )
    .unwrap();
    let control = RequestControl::default();
    let service = StoreService::open(identity, deps(dir.path()), &control).unwrap();
    let project = dir.path().join("unrelated-project");
    fs::create_dir(&project).unwrap();
    let connected = service
        .command(
            CommandRequest::Connect(
                serde_json::from_value(json!({
                    "project_path":project,"intent":"create","project_name":"Unrelated audit"
                }))
                .unwrap(),
            ),
            &control,
        )
        .unwrap();
    let project_id = connected["project_connection"]["project_id"]
        .as_str()
        .unwrap();
    let catalog = service.identity.root.join(format!(
        "catalog/projects/{}/{project_id}.md",
        &project_id[..2]
    ));
    let catalog_bytes = fs::read(&catalog).unwrap();
    // A truncated canonical record models a damaged disk write in an unrelated project.
    let damaged = catalog_bytes[..catalog_bytes.len() / 2].to_vec();

    let remember = |fields: Value| {
        let input = json!({"action":"remember_this","remember_this":fields});
        let Request::RememberThis(request) = parse_request(&input.to_string()).unwrap() else {
            panic!("expected remember_this");
        };
        request
    };
    let call = |fields| {
        service
            .command(CommandRequest::Remember(remember(fields)), &control)
            .unwrap()
    };
    let create = |body| {
        json!({"memories":[{
            "operation":"create","what_to_remember":body,"evidence":"Verified release evidence",
            "applies_to":["user"]
        }]})
    };
    let evidence_body = "The release checklist records approval.\n".repeat(240);
    let saved = call(create(evidence_body.as_str()));
    let evidence = &saved["results"][0]["memory_ref"];
    call(json!({"memories":[{
        "operation":"create","what_to_remember":"The audit depends on the release checklist.",
        "evidence":"Observed required reference","applies_to":["user"],
        "required_memory_ids":[evidence["memory_id"]]
    }]}));
    let draft_body = "The draft checklist adds an approval step.";
    let pending = call(json!({"memories":[{
        "operation":"evolve","parent_refs":[evidence],"what_to_remember":draft_body,"evidence":"Draft revision"
    }]}));
    assert_eq!(pending["status"], "resolution_required", "{pending}");
    let pending_ref = &pending["pending_batch_ref"];
    let inspect = || call(json!({"pending_action":"inspect","pending_batch_ref":pending_ref}));
    assert_eq!(inspect()["status"], "pending");

    // Prepare on a healthy source. Discard changes the retained review in the
    // control store; only the subsequent cleanup calculation reads the catalog.
    let discard = service
        .with_read_ctx(&service.identity, &control, |ctx| {
            service.reads.run_prepare(
                ctx,
                remember(json!({
                    "pending_action":"discard","pending_batch_ref":pending_ref,
                    "user_confirmed":true,"discard_reason":"The user abandoned the revision."
                })),
            )
        })
        .unwrap();
    fs::write(&catalog, &damaged).unwrap();
    let discarded = service.apply_identity(discard, &control, &service.identity);
    fs::write(&catalog, &catalog_bytes).unwrap();
    let retained = inspect();
    assert_eq!(retained["status"], "discarded", "{retained}");
    assert_eq!(retained["pending_batch_ref"], *pending_ref);
    let unchanged = source
        .read_current(evidence["memory_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(json!(unchanged.references().unwrap()[0]), *evidence);
    assert_eq!(source.history(&unchanged.entity_id).unwrap().len(), 1);

    let mut narrow = service.identity_for_test();
    narrow.response_limit = 4096;
    assert!(evidence_body.len() > narrow.response_limit);
    let authoring = service
        .with_read_ctx(&narrow, &control, |ctx| {
            service.reads.run_prepare(
                ctx,
                remember(json!({"procedure":{
                    "operation":"create","evidence_memory_ids":[evidence["memory_id"]]
                }})),
            )
        })
        .unwrap();
    // The evidence is already captured. Only cleanup reads the unrelated
    // catalog after the authoring reference has been stored.
    fs::write(&catalog, &damaged).unwrap();
    let prepared = service.apply_identity(authoring, &control, &narrow);
    fs::write(&catalog, &catalog_bytes).unwrap();
    let envelope = crate::installation::delivery::adapt_for_operation(
        prepared.unwrap(),
        &service.state,
        narrow.response_limit,
        crate::installation::delivery::Operation::StateChanging,
    )
    .unwrap();
    assert_eq!(envelope["code"], "complete_content_in_file", "{envelope}");
    assert_eq!(
        envelope["operation_status"], "authoring_required",
        "{envelope}"
    );
    assert_eq!(envelope["content_read"], false, "{envelope}");
    let file = fs::File::open(envelope["artifact"]["path"].as_str().unwrap()).unwrap();
    let prepared: Value = serde_json::from_reader(file).unwrap();
    let unavailable = json!({"status":"unavailable"});
    assert_eq!(envelope["rule_cleanup"], unavailable, "{envelope}");
    assert_eq!(prepared["rule_cleanup"], unavailable);
    assert_eq!(prepared["status"], "authoring_required");
    let head = &prepared["evidence_memories"][0]["current_heads"][0];
    assert_eq!(head["memory_ref"], *evidence);
    assert_eq!(head["what_to_remember"], evidence_body);

    let remember_with_damage = |fields| {
        let path = catalog.clone();
        let bytes = damaged.clone();
        let damaged_after_publish = Arc::new(AtomicBool::new(false));
        let reached = damaged_after_publish.clone();
        let after_publish = RequestControl::new(Arc::new(AtomicBool::new(false)), move |phase| {
            if phase == "published" {
                fs::write(&path, &bytes).unwrap();
                reached.store(true, Ordering::Release);
            }
        });
        let result = service.command(CommandRequest::Remember(remember(fields)), &after_publish);
        assert!(damaged_after_publish.load(Ordering::Acquire), "{result:?}");
        assert_eq!(fs::read(&catalog).unwrap(), damaged);
        fs::write(&catalog, &catalog_bytes).unwrap();
        result
    };

    let memory_body = "The audit receipt is in the approved release archive.";
    let memory = remember_with_damage(create(memory_body));
    let instructions = "Verify each approval against the published checklist.";
    let procedure = remember_with_damage(
        json!({"authoring_ref":prepared["authoring_ref"],"procedure":{
            "operation":"create","evidence_memory_ids":[evidence["memory_id"]],"applies_to":["user"],
            "name":"Verify publication approvals","use_when":"Before recording a release audit",
            "instructions":instructions,"evidence":"Verified release checklist"
        }}),
    );

    let published_ref = |body: &str| {
        let mut found = Vec::new();
        source
            .visit_current(|unit| {
                if unit.heads().iter().any(|head| head.body == body) {
                    found.extend(unit.references()?);
                }
                Ok(())
            })
            .unwrap();
        let [reference] = found.as_slice() else {
            panic!("expected one published head for {body}: {found:?}");
        };
        let history = source.history(&reference.memory_id).unwrap();
        assert_eq!(history.len(), 1, "one immutable change for {body}");
        assert_eq!(history[0].body, body);
        assert_eq!(
            history[0].metadata["observed_version"],
            reference.observed_version
        );
        reference.clone()
    };
    let memory_ref = published_ref(memory_body);
    let procedure_ref = published_ref(instructions);

    // Check durable effects for all three calls before asserting response success.
    let outcomes = [&discarded, &memory, &procedure];
    assert!(outcomes.iter().all(|result| result.is_ok()), "{outcomes:?}");
    let discarded = discarded.unwrap();
    let memory = memory.unwrap();
    let procedure = procedure.unwrap();
    assert_eq!(discarded["status"], "discarded", "{discarded}");
    assert_eq!(discarded["pending_batch_ref"], *pending_ref);
    assert_eq!(memory["status"], "remembered", "{memory}");
    assert_eq!(memory["results"][0]["memory_ref"], json!(memory_ref));
    assert_eq!(procedure["status"], "remembered", "{procedure}");
    assert_eq!(
        procedure["procedure_ref"],
        json!({
            "procedure_id":procedure_ref.memory_id,"observed_version":procedure_ref.observed_version
        })
    );
    for response in [&discarded, &memory, &procedure] {
        assert_eq!(response["rule_cleanup"], unavailable, "{response}");
    }
}
