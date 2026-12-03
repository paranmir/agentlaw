use super::*;

#[test]
fn removes_retired_files_and_sqlite_companions() {
    let dir = tempfile::tempdir().unwrap();
    let exact = dir.path().join("exact.sqlite");
    let lexical = dir.path().join("lexical.sqlite");
    for file in [&exact, &lexical] {
        for suffix in ["", "-wal", "-shm"] {
            let mut name = file.as_os_str().to_owned();
            name.push(suffix);
            std::fs::write(name, b"retired").unwrap();
        }
    }
    RetiredFiles
        .retire("binding", &[exact.clone(), lexical.clone()])
        .unwrap();
    RetiredFiles.retire("binding", &[exact, lexical]).unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn locked_retired_file_can_be_retried() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("exact.sqlite");
    std::fs::write(&file, b"retired").unwrap();
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    RetiredFiles
        .retire("binding", std::slice::from_ref(&file))
        .unwrap();
    assert!(file.exists());
    drop(locked);
    RetiredFiles
        .retire("binding", std::slice::from_ref(&file))
        .unwrap();
    assert!(!file.exists());
}

#[test]
fn fr_06_5_at20_y_delete_memory_recovers_across_process_termination() {
    use crate::{
        protocol::{CommandRequest, QueryRequest},
        store::service::StoreService,
        test_support::store_service::{deps, fixture},
    };
    use agentlaw_contracts::{parse_request, Request};
    use agentlaw_flows::{store::StoreIdentity, RequestControl};
    use serde_json::{json, Value};
    use std::{
        fs,
        path::Path,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    // Data specification §3.2 defines three length-prefixed byte strings.
    let expected_digest = |memory_id: &str, deletion_change_id: &str| {
        use sha2::{Digest, Sha256};
        let memory = uuid::Uuid::parse_str(memory_id).unwrap();
        let deletion = uuid::Uuid::parse_str(deletion_change_id).unwrap();
        let mut hash = Sha256::new();
        for bytes in [
            b"agentlaw-memory-deleted-v1".as_slice(),
            memory.as_bytes(),
            deletion.as_bytes(),
        ] {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        format!("{:x}", hash.finalize())
    };
    assert_eq!(
        expected_digest(
            "01234567-89ab-4cde-8123-456789abcdef",
            "fedcba98-7654-4321-8fed-cba987654321"
        ),
        "92596658ef252784b6a86a6dbac809b97ceb6ee771c19991231ed6515d2d469a"
    );

    const CHILD: &str = "AGENTLAW_DELETE_RECOVERY_TEST_ROOT";
    const APPROVAL: &str =
        "I approve deletion of the obsolete release policy.\n\nKeep its history.";
    let submit = |service: &StoreService, proposal: Value, control: &RequestControl| {
        let input = json!({"action":"remember_this","remember_this":{"memories":[proposal]}});
        let Request::RememberThis(request) = parse_request(&input.to_string()).unwrap() else {
            panic!("expected remember_this");
        };
        service.command(CommandRequest::Remember(request), control)
    };
    fn pause(root: &Path) -> ! {
        fs::write(root.join("checkpoint-reached"), b"ready").unwrap();
        loop {
            thread::park();
        }
    }
    if let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) {
        let input: Value =
            serde_json::from_slice(&fs::read(root.join("delete-input")).unwrap()).unwrap();
        use agentlaw_storage::{CurrentUnit, Error, FaultPoint, Mutation, Store, UnitState};
        let parent = &input["parent"];
        let memory_id = parent["memory_id"].as_str().unwrap();
        let store = Store::open_with_coordination(
            root.join("source"),
            root.join("local/canonical"),
            root.join("coordination"),
        )
        .unwrap();
        let checkpoint = if input["before"].as_bool().unwrap() {
            FaultPoint::DirtyFence
        } else {
            FaultPoint::Decision
        };
        let result = store.publish_with_fault(
            &uuid::Uuid::new_v4().to_string(),
            vec![Mutation {
                unit: CurrentUnit {
                    entity_id: memory_id.into(),
                    entity_type: "memory".into(),
                    state: UnitState::Deleted {
                        deletion_change_id: uuid::Uuid::new_v4().to_string(),
                    },
                },
                expected_versions: vec![parent["observed_version"].as_str().unwrap().into()],
                evidence: APPROVAL.into(),
            }],
            Some(checkpoint),
        );
        assert!(
            matches!(result, Err(Error::Interrupted(point)) if point == checkpoint),
            "{result:?}"
        );
        pause(&root);
    }

    for before in [true, false] {
        let (dir, identity) = fixture();
        let root = dir.path();
        let control = RequestControl::default();
        let open = || {
            StoreService::open(
                StoreIdentity {
                    root: identity.root.clone(),
                    local: identity.local.clone(),
                    user_id: identity.user_id.clone(),
                    machine_id: identity.machine_id.clone(),
                    binding_id: identity.binding_id.clone(),
                    config_file: identity.config_file.clone(),
                    history_limit: identity.history_limit,
                    response_limit: identity.response_limit,
                    memory_candidate_limit: identity.memory_candidate_limit,
                    procedure_candidate_limit: identity.procedure_candidate_limit,
                },
                deps(root),
                &control,
            )
            .unwrap()
        };
        let service = open();
        let body = "Retain the approved release policy.";
        let saved = submit(
            &service,
            json!({
                "operation":"create", "what_to_remember":body,"evidence":"Policy approved",
                "applies_to":["user"],"is_rule":true
            }),
            &control,
        )
        .unwrap();
        assert_eq!(saved["status"], "remembered", "{saved}");
        let parent = &saved["results"][0]["memory_ref"];
        let id = parent["memory_id"].as_str().unwrap();
        let history = |service: &StoreService| {
            service
                .query(
                    QueryRequest::History(
                        serde_json::from_value(json!({"memory_id":id,"context_layers":3})).unwrap(),
                    ),
                    &control,
                )
                .unwrap()
        };
        let original = history(&service)["latest_changes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(original.len(), 1);
        drop(service);

        let recovery = identity.local.join("canonical/recovery");
        let operations = || {
            fs::read_dir(&recovery)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let previous = operations();
        fs::write(
            root.join("delete-input"),
            json!({
                "parent":parent,"before":before
            })
            .to_string(),
        )
        .unwrap();

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::recovery::tests::fr_06_5_at20_y_delete_memory_recovers_across_process_termination", "--nocapture"])
            .env(CHILD, root)
            .spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("checkpoint-reached").is_file()
            && child.try_wait().unwrap().is_none()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        let stopped = child.kill();
        let status = child.wait().unwrap();
        assert!(
            root.join("checkpoint-reached").is_file(),
            "before={before}: {status}"
        );
        stopped.unwrap();
        assert!(!status.success(), "{status}");
        let new_operations = operations();
        let decisions: Vec<_> = new_operations
            .difference(&previous)
            .filter(|path| path.join("decision").is_file())
            .collect();
        assert_eq!(decisions.len(), usize::from(!before), "before={before}");
        if let Some(decided) = decisions.first() {
            assert!(!decided.join("published").exists());
        }

        let mut recovered = None;
        for _ in 0..2 {
            let service = open();
            let current = service.query(
                QueryRequest::Recall(serde_json::from_value(json!({"memory_ids":[id]})).unwrap()),
                &control,
            );
            let history = history(&service);
            let changes = history["latest_changes"].as_array().unwrap();
            if before {
                let current = current.unwrap();
                let head = &current["memories"][0]["current_heads"][0];
                assert_eq!(head["memory_ref"], *parent);
                assert_eq!(head["what_to_remember"], body);
                assert_eq!(changes, &original);
            } else {
                let missing = current.unwrap();
                assert_eq!(missing["code"], "exact_selection_incomplete", "{missing}");
                assert_eq!(
                    missing["missing_ids"]["memory_ids"],
                    json!([id]),
                    "{missing}"
                );
                assert_eq!(
                    missing["missing_ids"]["procedure_ids"],
                    json!([]),
                    "{missing}"
                );
                assert_eq!(changes.len(), original.len() + 1, "{history}");
                assert!(changes.contains(&original[0]), "{history}");
                let deletion = changes
                    .iter()
                    .find(|change| change["evidence"] == APPROVAL)
                    .unwrap();
                assert_eq!(
                    deletion["parent_change_ids"],
                    json!([original[0]["change_id"]])
                );

                drop(service);
                let source = agentlaw_storage::Store::open_with_coordination(
                    &identity.root,
                    identity.local.join("canonical"),
                    root.join("coordination"),
                )
                .unwrap();
                let deleted = source.read_current(id).unwrap();
                let agentlaw_storage::UnitState::Deleted { deletion_change_id } = deleted.state
                else {
                    panic!("expected deleted current: {deleted:?}");
                };
                assert_eq!(deletion["change_id"], deletion_change_id);
                let history = source.history(id).unwrap();
                let record = history
                    .iter()
                    .find(|record| record.metadata["change_id"] == deletion_change_id)
                    .unwrap();
                assert_eq!(record.evidence, APPROVAL);
                assert_eq!(record.metadata["operation_kind"], "delete_memory");
                assert_eq!(
                    record.metadata["result_state_digest"],
                    expected_digest(id, &deletion_change_id)
                );
            }
            let mut ids: Vec<_> = changes
                .iter()
                .map(|change| change["change_id"].clone())
                .collect();
            ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            if let Some(previous_ids) = &recovered {
                assert_eq!(&ids, previous_ids);
            }
            recovered = Some(ids);
        }
    }
}
