use super::*;
use agentlaw_flows::{parse_request as parse_public_request, Request};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex, OnceLock, Weak},
};

fn parse_request(input: &str) -> agentlaw_flows::Result<agentlaw_flows::Request> {
    let mut fields = serde_json::from_str::<Value>(input)
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    let action = fields
        .remove("action")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    let mut grouped = serde_json::Map::new();
    grouped.insert("action".into(), Value::String(action.clone()));
    grouped.insert(action, Value::Object(fields));
    parse_public_request(&Value::Object(grouped).to_string())
}
fn call(runtime: &mut Fixture, input: Value) -> Value {
    runtime
        .call(parse_request(&input.to_string()).unwrap())
        .unwrap()
}
fn create(body: &str) -> Value {
    json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":body,"evidence":"Observed by test","applies_to":["user"]}]})
}

struct Opened {
    service: StoreService,
    indexer: SemanticIndexer,
}
impl Drop for Opened {
    fn drop(&mut self) {
        self.service.close();
        assert!(self.indexer.shutdown(Duration::from_secs(10)));
    }
}
struct Fixture(Arc<Opened>);
impl Fixture {
    fn open(root: impl AsRef<Path>, local: impl AsRef<Path>, user: &str) -> Result<Self> {
        static OWNERS: OnceLock<Mutex<std::collections::BTreeMap<PathBuf, Weak<Opened>>>> =
            OnceLock::new();
        let local = local.as_ref().to_path_buf();
        let mut owners = OWNERS.get_or_init(Default::default).lock().unwrap();
        if let Some(owner) = owners.get(&local).and_then(Weak::upgrade) {
            return Ok(Self(owner));
        }
        let store = Store::open(root.as_ref(), local.join("canonical")).unwrap();
        drop(store);
        let recorded = |key: &str| -> String {
            let path = local.join("control.sqlite");
            if path.exists() {
                rusqlite::Connection::open_with_flags(
                    path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap()
                .query_row("SELECT value FROM settings WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .optional()
                .unwrap()
                .unwrap_or_else(id)
            } else {
                id()
            }
        };
        let identity = StoreIdentity {
            root: root.as_ref().to_path_buf(),
            local: local.clone(),
            user_id: user.into(),
            machine_id: recorded("machine_id"),
            binding_id: recorded("binding_id"),
            history_limit: 8192,
            response_limit: 65536,
            memory_candidate_limit: agentlaw_flows::store::DEFAULT_MEMORY_CANDIDATE_LIMIT,
            procedure_candidate_limit: agentlaw_flows::store::DEFAULT_PROCEDURE_CANDIDATE_LIMIT,
            config_file: None,
        };
        let mut dependencies = deps(local.parent().unwrap());
        dependencies.coordination = local.join("source-coordination");
        let indexer = dependencies.indexer.clone();
        let service = StoreService::open(identity, dependencies, &RequestControl::default())
            .map_err(|error| DomainError::new("fixture_open_failed", error.to_string()))?;
        let owner = Arc::new(Opened { service, indexer });
        owners.insert(local, Arc::downgrade(&owner));
        Ok(Self(owner))
    }
    fn machine_id(&self) -> &str {
        &self.0.service.identity.machine_id
    }
    fn call(&mut self, request: Request) -> Result<Value> {
        self.call_with_control(request, RequestControl::default())
    }
    fn call_with_control(&mut self, request: Request, control: RequestControl) -> Result<Value> {
        let body = agentlaw_contracts::wire::encode_wire(&request)?;
        let validated = agentlaw_contracts::wire::decode_wire(&body)?;
        match crate::protocol::classify(validated) {
            crate::protocol::Classified::Query(request) => self.0.service.query(request, &control),
            crate::protocol::Classified::Command(request) => {
                self.0.service.command(request, &control)
            }
            crate::protocol::Classified::Setup(_) | crate::protocol::Classified::Admin(_) => {
                unreachable!("continuity fixture only dispatches store requests")
            }
        }
    }
}
#[test]
fn same_words_in_different_applicability_are_not_a_duplicate_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/scoped","project_name":"Scoped"}),
    );
    let body = "Use argument arrays when a path contains spaces.";
    let user = call(&mut runtime, create(body));
    let project = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/scoped","memories":[{"operation":"create","what_to_remember":body,"evidence":"Confirmed separately for this project.","applies_to":["project"]}]}),
    );
    assert_eq!(user["status"], "remembered");
    assert_eq!(
        project["status"], "remembered",
        "distinct applicability must not force a duplicate review: {project}"
    );
    let user_id = &user["results"][0]["memory_ref"]["memory_id"];
    let project_id = &project["results"][0]["memory_ref"]["memory_id"];
    assert_ne!(user_id, project_id);
    let result = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":[user_id,project_id]}),
    );
    assert_eq!(
        result["memories"].as_array().unwrap().len(),
        2,
        "exact ID recall is allowed across scope: {result}"
    );
}

#[test]
fn fabricated_resolution_does_not_publish_or_destroy_retained_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    call(&mut runtime, create("Verified shell command convention."));
    let pending = call(&mut runtime, create("Verified shell command convention."));
    assert_eq!(pending["status"], "resolution_required");
    let request = parse_request(&json!({"action":"remember_this","pending_action":"continue","pending_batch_ref":pending["pending_batch_ref"],"resolution_ref":uuid::Uuid::new_v4().to_string()}).to_string()).unwrap();
    assert_eq!(
        runtime.call(request).unwrap_err().code,
        "invalid_resolution_ref"
    );
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let inspect = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect","pending_batch_ref":pending["pending_batch_ref"]}),
    );
    assert_eq!(inspect["status"], "pending");
    assert_eq!(
        inspect["proposals"][0]["what_to_remember"],
        "Verified shell command convention."
    );
    let store = agentlaw_storage::Store::open(&root, local.join("canonical")).unwrap();
    assert_eq!(
        store.snapshot().unwrap().1.len(),
        1,
        "invalid approval silently published a duplicate"
    );
}
#[test]
fn unrelated_publication_does_not_invalidate_same_scope_evolution() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let first = call(&mut runtime, create("alpha subject"))["results"][0]["memory_ref"].clone();
    let second = call(&mut runtime, create("zebra unrelated"))["results"][0]["memory_ref"].clone();
    let store = agentlaw_storage::Store::open(&root, local.join("canonical")).unwrap();
    let changed = AtomicBool::new(false);
    let control =
        agentlaw_flows::RequestControl::new(Arc::new(AtomicBool::new(false)), move |phase| {
            if phase == "publishing" && !changed.swap(true, Ordering::SeqCst) {
                let mut unit = store
                    .read_current(second["memory_id"].as_str().unwrap())
                    .unwrap();
                let refs = unit.references().unwrap();
                if let agentlaw_storage::UnitState::Live { heads } = &mut unit.state {
                    heads[0].metadata["change_id"] = json!(uuid::Uuid::new_v4().to_string());
                    heads[0].body = "zebra independently revised".into();
                }
                store
                    .publish(
                        &uuid::Uuid::new_v4().to_string(),
                        vec![agentlaw_storage::Mutation {
                            unit,
                            expected_versions: refs
                                .into_iter()
                                .map(|r| r.observed_version)
                                .collect(),
                            evidence: "Independent change".into(),
                        }],
                    )
                    .unwrap();
            }
        });
    let request=parse_request(&json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[first],"what_to_remember":"alpha revised","evidence":"Requested correction"}]}).to_string()).unwrap();
    assert_eq!(
        runtime.call_with_control(request, control).unwrap()["status"],
        "remembered"
    );
}
#[test]
fn repair_rebuilds_a_private_generation_and_preserves_pending() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    call(&mut runtime, create("repair needle"));
    let pending = call(&mut runtime, create("repair needle"));
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    runtime
        .0
        .service
        .projection
        .rebuild(&RequestControl::default())
        .unwrap();
    let result = runtime
        .0
        .service
        .prepare_selection(&RequestControl::default(), false)
        .unwrap();
    assert_eq!(result["lexical_complete"], true);
    let recall = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"repair needle"}),
    );
    assert_eq!(recall["candidates"].as_array().unwrap().len(), 1);
    let inspect = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect","pending_batch_ref":pending["pending_batch_ref"]}),
    );
    assert_eq!(inspect["proposals"][0]["what_to_remember"], "repair needle");
}
#[test]
fn cancelled_publication_is_retained_but_never_autopublished() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let control = agentlaw_flows::RequestControl::new(cancel, move |phase| {
        if phase == "publishing" {
            flag.store(true, Ordering::Relaxed)
        }
    });
    let result = runtime
        .call_with_control(
            parse_request(&create("cancel before decision").to_string()).unwrap(),
            control,
        )
        .unwrap();
    assert_eq!(result["status"], "pending");
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let recall = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"cancel before decision"}),
    );
    assert!(recall["candidates"].as_array().unwrap().is_empty());
    let resumed = call(
        &mut runtime,
        json!({"action":"remember_this","pending_batch_ref":result["pending_batch_ref"],"pending_action":"continue","resolution_ref":result["resolution_ref"]}),
    );
    assert_eq!(resumed["status"], "remembered");
}
#[test]
fn interrupted_authoring_exposes_submission_and_fresh_context() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let id = call(&mut runtime, create("Evidence for safe migration"))["results"][0]["memory_ref"]
        ["memory_id"]
        .clone();
    let preparation = json!({"action":"remember_this","procedure":{"operation":"create","evidence_memory_ids":[id]}});
    let context = call(&mut runtime, preparation.clone());
    let submission = json!({"action":"remember_this","authoring_ref":context["authoring_ref"],"procedure":{"operation":"create","evidence_memory_ids":[id],"applies_to":["user"],"name":"Safe migration","use_when":"Migration","instructions":"Run every complete check.","evidence":"Observed migration checks."}});
    let flag = Arc::new(AtomicBool::new(false));
    let cancellation = flag.clone();
    let control = agentlaw_flows::RequestControl::new(flag, move |p| {
        if p == "publishing" {
            cancellation.store(true, Ordering::Relaxed)
        }
    });
    let cancelled = runtime
        .call_with_control(parse_request(&submission.to_string()).unwrap(), control)
        .unwrap();
    assert_eq!(cancelled["code"], "cancelled");
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let inspect = submission.clone();
    let fresh = call(&mut runtime, inspect);
    assert_ne!(fresh["authoring_ref"], context["authoring_ref"]);
    assert_eq!(
        fresh["retained_submission"]["procedure"]["instructions"],
        "Run every complete check."
    );
    let mut final_submission = submission;
    final_submission["authoring_ref"] = fresh["authoring_ref"].clone();
    let written = call(&mut runtime, final_submission.clone());
    assert_eq!(written["status"], "remembered");
    assert_eq!(
        call(&mut runtime, final_submission),
        written,
        "same authorized execution retry must return its receipt"
    );
}
#[test]
fn punctuation_only_body_equality_is_not_lost_by_lexical_analyzer() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    call(&mut runtime, create("!!! ..."));
    assert_eq!(
        call(&mut runtime, create("!!! ..."))["status"],
        "resolution_required"
    );
}
#[test]
fn durable_create_recall_evolve_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let machine = runtime.machine_id().to_owned();
    let written = call(&mut runtime, create("first body"));
    assert_eq!(written["status"], "remembered");
    let reference = written["results"][0]["memory_ref"].clone();
    let recall = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":[reference["memory_id"]]}),
    );
    assert_eq!(
        recall["memories"][0]["current_heads"][0]["what_to_remember"],
        "first body"
    );
    assert!(recall.get("candidate_counts").is_none());
    let evolved = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[reference],"what_to_remember":"second body","evidence":"New observation"}]}),
    );
    assert_eq!(evolved["status"], "remembered");
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    assert_eq!(runtime.machine_id(), machine);
    let recall = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":[reference["memory_id"]]}),
    );
    assert_eq!(
        recall["memories"][0]["current_heads"][0]["what_to_remember"],
        "second body"
    );
}
#[test]
fn pending_survives_restart_and_confirmation_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    call(&mut runtime, create("one"));
    let pending = call(&mut runtime, create("one"));
    assert_eq!(pending["status"], "resolution_required");
    drop(runtime);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let inspected = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect","pending_batch_ref":pending["pending_batch_ref"]}),
    );
    assert_eq!(inspected["status"], "pending");
    let result = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"continue","pending_batch_ref":inspected["pending_batch_ref"],"resolution_ref":inspected["resolution_ref"]}),
    );
    assert_eq!(result["status"], "remembered");
}
#[test]
fn first_recall_discovers_without_binding_even_one_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let created = call(
        &mut runtime,
        json!({"action":"connect_project_memory","project_path":"C:/work/original","intent":"create","project_name":"Example"}),
    );
    let first = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"Continue work","project_path":"C:/work/copy"}),
    );
    assert_eq!(first["status"], "needs_user_input");
    assert_eq!(first["code"], "project_connection_required");
    assert_eq!(
        first["candidates"][0]["project_id"],
        created["project_connection"]["project_id"]
    );
    assert!(first["turn_instruction"]
        .as_str()
        .unwrap()
        .contains("Project rules, active Tasks and work targets have not been checked"));
    assert!(first.get("partial_recall").is_some());
    let second = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"Continue work","project_path":"C:/work/copy"}),
    );
    assert_eq!(second["status"], "needs_user_input");
    let source_before = runtime
        .0
        .service
        .source
        .read_snapshot()
        .unwrap()
        .position()
        .clone();
    let discovered = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"discover","project_path":"C:/work/copy"}),
    );
    assert_eq!(
        discovered["code"], "project_connection_required",
        "{discovered}"
    );
    assert!(
        discovered
            .get("project_connection")
            .is_none_or(Value::is_null),
        "{discovered}"
    );
    assert_eq!(
        discovered["candidates"].as_array().unwrap().len(),
        1,
        "{discovered}"
    );
    assert_eq!(
        discovered["candidates"][0]["project_id"],
        created["project_connection"]["project_id"]
    );
    let next_action = discovered["next_action"]
        .as_str()
        .expect("discovery must explain the required explicit selection")
        .to_lowercase();
    assert!(
        next_action.contains("select") && next_action.contains("explicit"),
        "{discovered}"
    );
    assert!(
        ControlReader::open(&runtime.0.service.identity.local)
            .unwrap()
            .exact_association(&runtime.0.service.identity.binding_id, "C:/work/copy")
            .unwrap()
            .is_none(),
        "discovery must not connect even its sole candidate"
    );
    assert_eq!(
        *runtime.0.service.source.read_snapshot().unwrap().position(),
        source_before
    );
}

#[test]
fn fr_06_5_ordinary_contextual_recall_delivers_rules_outside_search_rank_and_id_only_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let connected = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/rules","project_name":"Rules"}),
    );
    let user = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":"Always inspect durable constraints.","evidence":"Test rule","applies_to":["user"],"is_rule":true}]}),
    );
    let machine_id = runtime.machine_id().to_owned();
    let machine = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":"Use local paths carefully.","evidence":"Test rule","applies_to":["machine"],"is_rule":true}]}),
    );
    let project = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/rules","memories":[{"operation":"create","what_to_remember":"Keep the project contract aligned.","evidence":"Test rule","applies_to":["project"],"is_rule":true}]}),
    );
    for written in [&user, &machine, &project] {
        assert_eq!(written["status"], "remembered", "{written}");
    }
    let ids: Vec<_> = [&user, &machine, &project]
        .iter()
        .map(|v| v["results"][0]["memory_ref"]["memory_id"].clone())
        .collect();
    let result = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/rules","recall_for":"completely unrelated subject","memory_candidate_limit":1}),
    );
    let machine_scope = json!({"scope":["machine"],"machine_id":machine_id});
    let project_scope =
        json!({"scope":["project"],"project_id":connected["project_connection"]["project_id"]});
    assert_eq!(result["rules"].as_array().unwrap().len(), 3);
    assert_rule_group(
        &result,
        json!({"scope":["user"]}),
        &ids[0],
        "Always inspect durable constraints.",
    );
    assert_rule_group(
        &result,
        machine_scope.clone(),
        &ids[1],
        "Use local paths carefully.",
    );
    assert_rule_group(
        &result,
        project_scope.clone(),
        &ids[2],
        "Keep the project contract aligned.",
    );
    let id_only = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":[ids[0].clone()]}),
    );
    assert_eq!(id_only["memories"].as_array().unwrap().len(), 1);
    assert_eq!(id_only["memories"][0]["memory_id"], ids[0]);
    assert!(id_only.get("rules").is_none());
    let mixed = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"unrelated","memory_ids":[ids[0].clone()],"machine_id":machine_id,"project_path":"C:/work/rules"}),
    );
    assert_eq!(mixed["memories"].as_array().unwrap().len(), 1);
    assert_eq!(mixed["memories"][0]["memory_id"], ids[0]);
    assert_eq!(mixed["rules"].as_array().unwrap().len(), 2);
    assert_rule_group(
        &mixed,
        machine_scope.clone(),
        &ids[1],
        "Use local paths carefully.",
    );
    assert_rule_group(
        &mixed,
        project_scope.clone(),
        &ids[2],
        "Keep the project contract aligned.",
    );
    let revised = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[user["results"][0]["memory_ref"]],"what_to_remember":"Inspect durable constraints before changing state.","evidence":"Updated standing instruction"}]}),
    );
    assert_eq!(revised["status"], "remembered");
    let restored = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/rules","recall_for":"Resume after compaction","restore_context":true}),
    );
    assert_rule_group(
        &restored,
        json!({"scope":["user"]}),
        &ids[0],
        "Inspect durable constraints before changing state.",
    );
    assert_rule_group(
        &restored,
        machine_scope,
        &ids[1],
        "Use local paths carefully.",
    );
    assert_rule_group(
        &restored,
        project_scope,
        &ids[2],
        "Keep the project contract aligned.",
    );
}

#[test]
fn fr_06_5_unbound_project_path_delivers_user_and_machine_rules_as_partial_recall() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let connected = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/bound","project_name":"Existing project"}),
    );
    assert!(connected["project_connection"]["project_id"].is_string());
    let user = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":"User-wide prerequisite.","evidence":"Test rule","applies_to":["user"],"is_rule":true}]}),
    );
    let machine = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":"Machine prerequisite.","evidence":"Test rule","applies_to":["machine"],"is_rule":true}]}),
    );
    let no_project = call(
        &mut runtime,
        json!({"action":"recall","recall_for":"unrelated request"}),
    );
    assert!(no_project.get("status").is_none(), "{no_project}");
    assert_eq!(no_project["rules"].as_array().unwrap().len(), 2);
    let unbound = json!({"action":"recall","project_path":"C:/work/unbound","recall_for":"unrelated request","include_active_tasks":true,"memory_candidate_limit":1});
    let result = call(&mut runtime, unbound.clone());
    assert_eq!(result["status"], "needs_user_input", "{result}");
    assert_eq!(result["code"], "project_connection_required");
    let partial = &result["partial_recall"];
    assert!(partial.is_object(), "{result}");
    assert!(partial.get("active_task_count").is_none());
    let machine_scope = json!({"scope":["machine"],"machine_id":runtime.machine_id()});
    assert_eq!(partial["rules"].as_array().unwrap().len(), 2);
    for recall in [&no_project, partial] {
        assert_rule_group(
            recall,
            json!({"scope":["user"]}),
            &user["results"][0]["memory_ref"]["memory_id"],
            "User-wide prerequisite.",
        );
        assert_rule_group(
            recall,
            machine_scope.clone(),
            &machine["results"][0]["memory_ref"]["memory_id"],
            "Machine prerequisite.",
        );
    }
    assert!(result["turn_instruction"]
        .as_str()
        .unwrap()
        .contains("Project rules, active Tasks and work targets have not been checked"));
    assert!(!result["candidates"].as_array().unwrap().is_empty());
    let check_error = |response: &Value, code: &str, retryable: bool, guidance: &str| {
        for field in [
            "status",
            "code",
            "project_path",
            "candidates",
            "turn_instruction",
        ] {
            assert_eq!(response[field], result[field], "FR-06.4: {field}");
        }
        for absent in ["partial_recall", "active_task_count", "artifact"] {
            assert!(response.get(absent).is_none(), "{response}");
        }
        let error = &response["partial_recall_error"];
        assert_eq!(error["code"], code, "FR-06.4: {response}");
        assert_eq!(error["retryable"], retryable);
        assert_eq!(error.as_object().unwrap().len(), 4);
        assert!(!error["message"].as_str().unwrap().is_empty());
        let action = error["next_action"].as_str().unwrap().to_lowercase();
        assert!(action.contains(guidance), "{response}");
    };
    let id = user["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap();
    let path = dir
        .path()
        .join("source/current/memory")
        .join(&id[..2])
        .join(format!("{id}.md"));
    let original = std::fs::read(&path).unwrap();
    let mut corrupt = original.clone();
    let marker = b"User-wide prerequisite.";
    let offset = corrupt
        .windows(marker.len())
        .position(|part| part == marker)
        .unwrap();
    corrupt[offset] = b'X';
    std::fs::write(&path, corrupt).unwrap();
    let failed = runtime.call(parse_request(&unbound.to_string()).unwrap());
    std::fs::write(&path, &original).unwrap();
    check_error(&failed.unwrap(), "source_corrupt", false, "doctor --audit");

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(std::fs::File::open(&path).is_err());
        let denied = runtime.call(parse_request(&unbound.to_string()).unwrap());
        drop(exclusive);
        check_error(
            &denied.unwrap(),
            "source_operation_failed",
            false,
            "permission",
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
        let denied_locally = std::fs::File::open(&path);
        let denied = runtime.call(parse_request(&unbound.to_string()).unwrap());
        std::fs::set_permissions(&path, mode).unwrap();
        assert_eq!(
            denied_locally.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        check_error(
            &denied.unwrap(),
            "source_operation_failed",
            false,
            "permission",
        );
    }

    use agentlaw_flows::exact::{
        DeltaBudget, ExactIndexWriter, ExactSnapshot, ProjectionGenerations,
    };
    let owner = runtime.0.clone();
    let service = &owner.service;
    let source = &service.source;
    let epoch = source.read_snapshot().unwrap().position().epoch.clone();
    let projection = dir.path().join("partial-recall-projection");
    let control = RequestControl::default();
    let shadow = ExactIndexWriter::rebuild_shadow_in(&projection, source, &control).unwrap();
    let registry = ProjectionGenerations::open_for_recovery(
        "bootstrap",
        &epoch,
        projection.join("exact-bootstrap.sqlite"),
        projection.join("lexical-bootstrap.sqlite"),
    )
    .unwrap();
    registry.commit(registry.stage(shadow).unwrap()).unwrap();
    let guard = source.read_snapshot().unwrap();
    let budget = DeltaBudget {
        max_identities: 0,
        max_resident_bytes: 0,
    };
    let mut exact =
        ExactSnapshot::build_for_recall(registry.pin().unwrap(), &guard, budget).unwrap();
    drop(guard);
    let publication = call(
        &mut runtime,
        create("A new unindexed change for partial recall"),
    );
    assert_eq!(publication["status"], "remembered", "{publication}");
    let reader = ControlReader::open(&service.identity.local).unwrap();
    let cache = agentlaw_flows::history_cache::HistoryCacheGuards::new();
    let ctx = agentlaw_flows::store::ReadCtx {
        identity: &service.identity,
        source,
        control: &reader,
        semantic: service.semantic.as_ref(),
        history_semantic: service.semantic.as_ref(),
        history_cache: &cache,
        request: &control,
    };
    let Request::Recall(request) = parse_request(&unbound.to_string()).unwrap() else {
        panic!("Expected recall request");
    };
    let prepared = agentlaw_flows::read::prepare_recall(&ctx, &request).unwrap();
    let capacity =
        agentlaw_flows::read::recall_prepared(&ctx, &mut exact, &request, None, budget, &prepared)
            .unwrap();
    check_error(&capacity, "capacity", true, "index");

    use agentlaw_flows::semantic::{
        PiecePlan, PieceVectorReuse, PrefixEmbedding, QueryVector, SemanticCandidates,
        SemanticError, SemanticPort, SemanticQuery,
    };
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

    struct PartialRecallEmbedding {
        entered: SyncSender<()>,
        resume: Mutex<Receiver<()>>,
    }

    impl SemanticPort for PartialRecallEmbedding {
        fn embed_prefix(
            &self,
            text: &str,
            control: &RequestControl,
        ) -> std::result::Result<PrefixEmbedding, SemanticError> {
            assert_eq!(text, "unrelated request");
            control
                .check()
                .expect("Cancel only after partial recall enters embedding");
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            assert_eq!(control.check().unwrap_err().code, "cancelled");
            Err(SemanticError::Cancelled)
        }

        fn plan_pieces(
            &self,
            _: &[&str],
            _: &RequestControl,
        ) -> std::result::Result<PiecePlan, SemanticError> {
            unreachable!("Partial recall embeds the query prefix")
        }

        fn embed_planned(
            &self,
            _: &PiecePlan,
            _: usize,
            _: &PieceVectorReuse,
            _: &RequestControl,
        ) -> std::result::Result<Vec<QueryVector>, SemanticError> {
            unreachable!("Partial recall embeds the query prefix")
        }

        fn search_available(
            &self,
            _: SemanticQuery<'_>,
            _: &RequestControl,
        ) -> std::result::Result<SemanticCandidates, SemanticError> {
            unreachable!("Cancellation happened during embedding")
        }
    }

    let (entered, embedding_started) = sync_channel(1);
    let (resume, resume_embedding) = sync_channel(1);
    let semantic = PartialRecallEmbedding {
        entered,
        resume: Mutex::new(resume_embedding),
    };
    let cancelled = RequestControl::default();
    let cancellation_ctx = agentlaw_flows::store::ReadCtx {
        semantic: &semantic,
        request: &cancelled,
        ..ctx
    };
    std::thread::scope(|scope| {
        let cancellation_control = &cancelled;
        scope.spawn(move || {
            embedding_started
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            cancellation_control
                .cancel
                .store(true, std::sync::atomic::Ordering::Release);
            resume.send(()).unwrap();
        });
        // This entry point resolves the unbound project and its candidates before embedding.
        let error = agentlaw_flows::read::recall_with_snapshot(
            &cancellation_ctx,
            &request,
            None,
            DeltaBudget::default(),
            || panic!("Cancellation in embedding must precede source acquisition"),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            error.code, "cancelled",
            "FR-06.4: cancellation must fail the entire recall"
        );
    });
}

#[test]
fn fr_06_5_joint_project_machine_rule_requires_both_scopes_in_runtime_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let project = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/joint","project_name":"Joint"}),
    );
    let saved = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/joint","memories":[{"operation":"create","what_to_remember":"Joint scope rule irrelevant to the query.","evidence":"Test rule","applies_to":["project","machine"],"is_rule":true}]}),
    );
    assert_eq!(saved["status"], "remembered", "{saved}");
    let id = &saved["results"][0]["memory_ref"]["memory_id"];
    let same = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/joint","recall_for":"unrelated"}),
    );
    let joint = &same["rules"][0]["applicability"];
    assert_eq!(same["rules"].as_array().unwrap().len(), 1);
    assert_eq!(
        joint["project_id"],
        project["project_connection"]["project_id"]
    );
    assert_eq!(joint["machine_id"], runtime.machine_id());
    let scope = joint["scope"].as_array().unwrap();
    assert_eq!(scope.len(), 2);
    assert!(scope.contains(&json!("project")) && scope.contains(&json!("machine")));
    assert_rule_group(
        &same,
        joint.clone(),
        id,
        "Joint scope rule irrelevant to the query.",
    );
    let other_machine = uuid::Uuid::new_v4().to_string();
    let different = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/joint","machine_id":other_machine,"recall_for":"unrelated"}),
    );
    assert!(different.get("rules").is_none(), "{different}");
    call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/other-joint","project_name":"Other joint"}),
    );
    let other_project = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/other-joint","recall_for":"unrelated"}),
    );
    assert!(other_project.get("rules").is_none(), "{other_project}");
}
#[test]
fn procedure_authoring_publishes_and_exact_recall_returns_full_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let evidence = call(&mut runtime, create("Use a fixture to verify migration."))["results"][0]
        ["memory_ref"]["memory_id"]
        .clone();
    let prepared = call(
        &mut runtime,
        json!({"action":"remember_this","procedure":{"operation":"create","evidence_memory_ids":[evidence]}}),
    );
    assert_eq!(prepared["status"], "authoring_required");
    let written = call(
        &mut runtime,
        json!({"action":"remember_this","authoring_ref":prepared["authoring_ref"],"procedure":{"operation":"create","evidence_memory_ids":[evidence],"applies_to":["user"],"name":"Verify a migration","use_when":"When changing a schema.","instructions":"Run fixture checks before applying changes.","evidence":"The recorded observation supports this procedure."}}),
    );
    assert_eq!(written["status"], "remembered");
    let recall = call(
        &mut runtime,
        json!({"action":"recall","procedure_ids":[written["procedure_ref"]["procedure_id"]]}),
    );
    assert_eq!(
        recall["learned_procedures"][0]["instructions"],
        "Run fixture checks before applying changes."
    );
    drop(runtime);
    let control = rusqlite::Connection::open(dir.path().join("local/control.sqlite")).unwrap();
    control
        .execute(
            "UPDATE authoring_executions SET status='pending',result=NULL",
            [],
        )
        .unwrap();
    drop(control);
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let history = call(
        &mut runtime,
        json!({"action":"history","procedure_id":written["procedure_ref"]["procedure_id"],"context_layers":20}),
    );
    assert_eq!(
        history["latest_changes"].as_array().unwrap().len(),
        1,
        "Restart must reuse the exact published authoring execution, not create another change."
    );
}
#[test]
fn history_exposes_causal_diff_and_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let written = call(&mut runtime, create("before"));
    let reference = written["results"][0]["memory_ref"].clone();
    call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[reference],"what_to_remember":"after","evidence":"Correction"}]}),
    );
    let history = call(
        &mut runtime,
        json!({"action":"history","memory_id":reference["memory_id"],"context_layers":1}),
    );
    assert_eq!(history["latest_changes"].as_array().unwrap().len(), 2);
    assert_eq!(history["latest_changes"][1]["evidence"], "Correction");
    assert!(history["latest_changes"][1]["markdown_diff"]
        .as_str()
        .unwrap()
        .contains("+after"));
}
#[test]
fn consolidation_redirect_preserves_exact_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let first = call(&mut runtime, create("first"))["results"][0]["memory_ref"].clone();
    let pending = call(&mut runtime, create("first"));
    let second=call(&mut runtime,json!({"action":"remember_this","pending_action":"continue","pending_batch_ref":pending["pending_batch_ref"],"resolution_ref":pending["resolution_ref"]}))["results"][0]["memory_ref"].clone();
    let merged = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"consolidate","consolidation_refs":[first,second],"what_to_remember":"combined","evidence":"Confirmed same subject"}]}),
    );
    assert_eq!(merged["status"], "remembered");
    assert_eq!(
        merged["results"].as_array().unwrap().len(),
        1,
        "one consolidate proposal has one result; redirects are not additional proposals"
    );
    let recalled = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":[first["memory_id"],second["memory_id"]]}),
    );
    assert_eq!(recalled["memories"].as_array().unwrap().len(), 1);
    assert_eq!(
        recalled["memories"][0]["current_heads"][0]["what_to_remember"],
        "combined"
    );
}

#[test]
fn dependent_review_is_durable_and_explicit() {
    fn head(runtime: &mut Fixture, id: &Value) -> Value {
        let recalled = call(runtime, json!({"action":"recall","memory_ids":[id]}));
        let memory = recalled["memories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|memory| memory["memory_id"] == *id)
            .unwrap();
        assert_eq!(memory["current_heads"].as_array().unwrap().len(), 1);
        memory["current_heads"][0].clone()
    }
    fn dependent_issue(response: &Value) -> Value {
        let issues: Vec<_> = response["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|issue| issue["code"] == "required_dependent_review")
            .collect();
        assert_eq!(issues.len(), 1, "expected one dependent review: {response}");
        issues[0].clone()
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let target = call(&mut runtime, create("target original"))["results"][0]["memory_ref"].clone();
    let dependent = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"create","what_to_remember":"dependent","evidence":"Depends on target","applies_to":["user"],"required_memory_ids":[target["memory_id"]]}]}),
    )["results"][0]["memory_ref"].clone();
    let pending = call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[target],"what_to_remember":"target corrected","evidence":"User correction"}]}),
    );
    assert_eq!(pending["status"], "resolution_required");
    let old_issue = dependent_issue(&pending);
    let review = old_issue["review_ref"].clone();
    assert_eq!(
        old_issue["current_memory"]["memory_id"],
        dependent["memory_id"]
    );
    assert_eq!(
        old_issue["current_memory"]["current_heads"][0]["memory_ref"],
        dependent
    );
    assert_eq!(
        head(&mut runtime, &target["memory_id"])["memory_ref"],
        target
    );

    // A separate frontend changes B while A's proposed correction is retained.
    let mut other = Fixture::open(&root, &local, "user").unwrap();
    let updated = call(
        &mut other,
        json!({"action":"remember_this","memories":[{
            "operation":"evolve","parent_refs":[dependent],
            "what_to_remember":"dependent revised by another runtime",
            "evidence":"New dependent constraints, still requiring the same target"
        }]}),
    );
    assert_eq!(updated["status"], "remembered");
    let updated_ref = updated["results"][0]["memory_ref"].clone();
    assert_ne!(
        updated_ref["observed_version"],
        dependent["observed_version"]
    );
    let updated_head = head(&mut other, &dependent["memory_id"]);
    assert_eq!(
        updated_head["required_memory_ids"],
        json!([target["memory_id"]])
    );
    drop(other);
    drop(runtime);

    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let inspected = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect",
        "pending_batch_ref":pending["pending_batch_ref"]}),
    );
    assert_eq!(inspected["status"], "pending");
    assert_eq!(inspected["pending_batch_ref"], pending["pending_batch_ref"]);
    assert_eq!(dependent_issue(&inspected), old_issue);
    assert_eq!(
        inspected["proposals"][0]["what_to_remember"],
        "target corrected"
    );
    assert_eq!(
        head(&mut runtime, &target["memory_id"])["memory_ref"],
        target
    );

    // The batch ref is current, but its old review applies only to the old B head.
    let refreshed = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"continue",
        "pending_batch_ref":inspected["pending_batch_ref"],
        "review_judgments":[{"review_ref":review,"decision":"unchanged"}]}),
    );
    assert_eq!(refreshed["status"], "resolution_required");
    assert_eq!(
        refreshed["pending_batch_ref"]["pending_batch_id"],
        pending["pending_batch_ref"]["pending_batch_id"]
    );
    assert_ne!(
        refreshed["pending_batch_ref"]["observed_version"],
        pending["pending_batch_ref"]["observed_version"]
    );
    let fresh_issue = dependent_issue(&refreshed);
    assert_ne!(fresh_issue["review_ref"], review);
    assert_eq!(
        fresh_issue["current_memory"]["current_heads"][0],
        updated_head
    );
    assert_eq!(refreshed["proposals"], inspected["proposals"]);
    assert_eq!(
        head(&mut runtime, &target["memory_id"])["what_to_remember"],
        "target original"
    );
    assert_eq!(
        head(&mut runtime, &target["memory_id"])["memory_ref"],
        target
    );

    let stale_batch = runtime
        .call(
            parse_request(
                &json!({"action":"remember_this","pending_action":"continue",
        "pending_batch_ref":pending["pending_batch_ref"],
        "review_judgments":[{"review_ref":fresh_issue["review_ref"],"decision":"unchanged"}]})
                .to_string(),
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(stale_batch.code, "stale_pending_ref");
    let stale_review = runtime
        .call(
            parse_request(
                &json!({"action":"remember_this","pending_action":"continue",
        "pending_batch_ref":refreshed["pending_batch_ref"],
        "review_judgments":[{"review_ref":review,"decision":"unchanged"}]})
                .to_string(),
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(stale_review.code, "invalid_review_ref");

    // Confirm the new review and unapproved proposal survived in the actual DB,
    // rather than merely being present in the returned JSON or an in-memory cache.
    drop(runtime);
    let control = rusqlite::Connection::open_with_flags(
        local.join("control.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (status, payload, result): (String, String, Option<String>) = control
        .query_row(
            "SELECT status,payload,result FROM pending WHERE id=?1",
            [refreshed["pending_batch_ref"]["pending_batch_id"]
                .as_str()
                .unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert!(result.is_none());
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["issues"], refreshed["issues"]);
    assert_eq!(
        payload["batch"]["reference"],
        refreshed["pending_batch_ref"]
    );
    assert!(payload["approved_review_refs"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(payload["operation_id"].is_null());
    drop(control);

    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let inspected = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect",
        "pending_batch_ref":refreshed["pending_batch_ref"]}),
    );
    assert_eq!(
        inspected["pending_batch_ref"],
        refreshed["pending_batch_ref"]
    );
    assert_eq!(dependent_issue(&inspected), fresh_issue);
    assert_eq!(
        head(&mut runtime, &target["memory_id"])["memory_ref"],
        target
    );
    let result = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"continue","pending_batch_ref":inspected["pending_batch_ref"],"review_judgments":[{"review_ref":fresh_issue["review_ref"],"decision":"unchanged"}]}),
    );
    assert_eq!(result["status"], "remembered");
    assert_eq!(result["results"].as_array().unwrap().len(), 1);
    let final_target = head(&mut runtime, &target["memory_id"]);
    assert_eq!(final_target["what_to_remember"], "target corrected");
    assert_eq!(
        final_target["memory_ref"],
        result["results"][0]["memory_ref"]
    );
    assert_ne!(
        final_target["memory_ref"]["observed_version"],
        target["observed_version"]
    );
    assert_eq!(head(&mut runtime, &dependent["memory_id"]), updated_head);
    let published = call(
        &mut runtime,
        json!({"action":"remember_this","pending_action":"inspect",
        "pending_batch_ref":inspected["pending_batch_ref"]}),
    );
    assert_eq!(published, result);
}

#[test]
fn restart_reuses_published_execution_after_local_ack_loss() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let written = call(&mut runtime, create("exactly once"));
    let id = written["results"][0]["memory_ref"]["memory_id"].clone();
    drop(runtime);
    let control = rusqlite::Connection::open(local.join("control.sqlite")).unwrap();
    control
        .execute("UPDATE pending SET status='pending',result=NULL", [])
        .unwrap();
    drop(control);
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let history = call(
        &mut runtime,
        json!({"action":"history","memory_id":id,"context_layers":20}),
    );
    assert_eq!(history["latest_changes"].as_array().unwrap().len(), 1);
}

#[test]
fn omitted_relation_preserves_canonical_description() {
    use agentlaw_storage::{CurrentUnit, Head, Mutation, Store, UnitState};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    let local = dir.path().join("local");
    let mut runtime = Fixture::open(&root, &local, "user").unwrap();
    let target =
        call(&mut runtime, create("target"))["results"][0]["memory_ref"]["memory_id"].clone();
    let id = uuid::Uuid::new_v4().to_string();
    let unit = CurrentUnit {
        entity_id: id.clone(),
        entity_type: "memory".into(),
        state: UnitState::Live {
            heads: vec![Head {
                metadata: json!({"change_id":uuid::Uuid::new_v4().to_string(),"applicability":{"scope":"user"},"origin":{"machine_id":runtime.machine_id()},"recorded_at_ms":0,"is_rule":false,"relations":[{"kind":"related","target_memory_id":target,"description":"Keep this relationship rationale."}],"work_targets":[]}),
                body: "parent body".into(),
            }],
        },
    };
    let store = Store::open(&root, local.join("canonical")).unwrap();
    let receipt = store
        .publish(
            &uuid::Uuid::new_v4().to_string(),
            vec![Mutation {
                unit,
                expected_versions: vec![],
                evidence: "Seed canonical optional metadata".into(),
            }],
        )
        .unwrap();
    let r = &receipt.references[0];
    call(
        &mut runtime,
        json!({"action":"remember_this","memories":[{"operation":"evolve","parent_refs":[{"memory_id":r.memory_id,"observed_version":r.observed_version}],"what_to_remember":"updated parent body","evidence":"Changed only body"}]}),
    );
    assert_eq!(
        store.read_current(&id).unwrap().heads()[0].metadata["relations"][0]["description"],
        "Keep this relationship rationale."
    );
}

#[test]
fn cross_project_lookup_does_not_rebind_current_folder() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let a = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/alpha","project_name":"Alpha"}),
    );
    let b = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/beta","project_name":"Beta"}),
    );
    let written = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/alpha","memories":[{"operation":"create","what_to_remember":"unique_alpha_needle","evidence":"Observed","applies_to":["project"]}]}),
    );
    let id = written["results"][0]["memory_ref"]["memory_id"].clone();
    let exact = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/beta","memory_ids":[id]}),
    );
    assert_eq!(
        exact["memories"][0]["current_heads"][0]["applicability"]["project_id"],
        a["project_connection"]["project_id"]
    );
    let queried = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/beta","project_hint":"Alpha","selected_project_id":a["project_connection"]["project_id"],"recall_for":"unique_alpha_needle"}),
    );
    assert_eq!(queried["candidates"][0]["memory_id"], id);
    let current = call(
        &mut runtime,
        json!({"action":"connect_project_memory","project_path":"C:/work/beta"}),
    );
    assert_eq!(current["project_connection"], b["project_connection"]);
}

#[test]
fn fr_10_4_active_task_candidates_copy_only_complete_handoff_sections() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":"C:/work/task","project_name":"Task"}),
    );
    let body = "# Objective\nComplete the migration.\n# Current position\nFixtures verified.\n# Resume point\nRun the final checks.\n# References\nPrivate full reference section.\n";
    let task = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/task","memories":[{"operation":"create","what_to_remember":body,"evidence":"Current work","applies_to":["project"],"in_working_set":true}]}),
    );
    let other = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":"C:/work/task","memories":[{"operation":"create","what_to_remember":"# Objective\nAudit a separate module.\n# Current position\nWaiting for inputs.\n# Resume point\nCheck the module.\n# References\nAudit plan.","evidence":"Separate active work","applies_to":["project"],"in_working_set":true}]}),
    );
    assert_eq!(other["status"], "remembered");
    let result = call(
        &mut runtime,
        json!({"action":"recall","project_path":"C:/work/task","recall_for":"resume","include_active_tasks":true}),
    );
    let id = &task["results"][0]["memory_ref"]["memory_id"];
    let c = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["memory_id"] == *id)
        .unwrap();
    assert_eq!(c["objective"], "Complete the migration.\n");
    assert_eq!(c["resume_point"], "Run the final checks.\n");
    assert!(c.get("excerpt").is_none());
    assert!(c.get("applicability").is_none());
    assert_eq!(result["active_task_count"], 2);
    assert!(result.get("task_instruction").is_none());
    assert!(c["retrieval_paths"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["via"].is_array()));
    let task_paths: Vec<_> = c["retrieval_paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["clue"] == "Active Task")
        .collect();
    assert_eq!(task_paths.len(), 1);
    assert_eq!(
        task_paths[0]["via"],
        json!(["active_task", "active_working_set"])
    );
}

#[test]
fn fr_05_6_task_projection_retains_search_two_link_sources_and_target_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let folder = "C:/work/grouped-paths";
    let project = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":folder,"project_name":"Grouped"}),
    );
    let project_id = &project["project_connection"]["project_id"];
    let body = "## Objective\nReview shared material.\n## Current position\nInputs checked.\n## Resume point\nInspect the result.\n## References\nFixture reference.\n";
    let task = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":folder,"memories":[{"operation":"create","what_to_remember":body,"evidence":"Fixture","applies_to":["project"],"in_working_set":true,"work_targets":[{"project_id":project_id,"path":"src/task.rs","kind":"file","reading":"related"}]}]}),
    );
    assert_eq!(task["status"], "remembered", "{task}");
    let task_id = &task["results"][0]["memory_ref"]["memory_id"];
    let mut sources = Vec::new();
    for body in ["shared material alpha", "shared material bravo"] {
        let saved = call(
            &mut runtime,
            json!({"action":"remember_this","project_path":folder,"memories":[{"operation":"create","what_to_remember":body,"evidence":"Fixture","applies_to":["project"],"related_memory_ids":[task_id]}]}),
        );
        assert_eq!(saved["status"], "remembered", "{saved}");
        sources.push(saved["results"][0]["memory_ref"]["memory_id"].clone());
    }
    let other = call(
        &mut runtime,
        json!({"action":"remember_this","project_path":folder,"memories":[{"operation":"create","what_to_remember":"# Objective\nAudit a separate module.\n# Current position\nWaiting for inputs.\n# Resume point\nCheck the module.\n# References\nAudit plan.","evidence":"Separate active work","applies_to":["project"],"in_working_set":true}]}),
    );
    assert_eq!(other["status"], "remembered");
    let result = call(
        &mut runtime,
        json!({"action":"recall","project_path":folder,"recall_for":"shared material","restore_context":true,"include_active_tasks":true,"work_targets":[{"path":"src/task.rs","kind":"file"}]}),
    );
    let c = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["memory_id"] == *task_id)
        .expect("Task remains a compact candidate");
    assert_eq!(c["objective"], "Review shared material.\n");
    assert_eq!(c["current_position"], "Inputs checked.\n");
    assert_eq!(c["resume_point"], "Inspect the result.\n");
    let paths = c["retrieval_paths"].as_array().unwrap();
    assert!(paths
        .iter()
        .all(|p| p["via"].as_array().is_some_and(|v| !v.is_empty())));
    let linked: Vec<_> = paths
        .iter()
        .filter_map(|p| p.get("source_memory_ids"))
        .collect();
    assert_eq!(linked.len(), 1, "{c}");
    let linked = linked[0].as_array().unwrap();
    assert_eq!(linked.len(), 2);
    assert!(sources.iter().all(|id| linked.contains(id)));
    assert!(paths
        .iter()
        .any(|p| p["via"].as_array().unwrap().contains(&json!("lexical"))));
    assert!(paths
        .iter()
        .any(|p| p["via"] == json!(["work_target"]) && p["clue"] == "src/task.rs"));
    let task_paths: Vec<_> = paths
        .iter()
        .filter(|p| p["clue"] == "Active Task")
        .collect();
    assert_eq!(task_paths.len(), 1);
    assert_eq!(
        task_paths[0]["via"],
        json!(["active_task", "active_working_set"])
    );
    assert_eq!(result["active_task_count"], 2);
}

fn selected_memory<'a>(result: &'a Value, memory_id: &Value) -> Option<&'a Value> {
    ["memories", "candidates"].into_iter().find_map(|field| {
        result[field]
            .as_array()?
            .iter()
            .find(|memory| memory["memory_id"] == *memory_id)
    })
}

fn assert_complete_explicit_memory(result: &Value, reference: &Value, body: &str) {
    let memory = result["memories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|memory| memory["memory_id"] == reference["memory_id"])
        .expect("every explicitly requested ID must retain its complete full memory");
    let head = &memory["current_heads"][0];
    assert_eq!(head["what_to_remember"], body);
    assert_eq!(head["memory_ref"], *reference);
}

fn semantic_notice_count(result: &Value) -> usize {
    result["turn_instruction"]
        .as_str()
        .unwrap_or_default()
        .matches("incomplete semantic search")
        .count()
}

fn assert_incomplete_semantic_notice(result: &Value) {
    assert_eq!(result["semantic_complete"], false, "{result}");
    assert!(
        result["diagnostics"].as_array().is_some_and(|items| items
            .iter()
            .any(|diagnostic| diagnostic["code"] == "semantic_channel_incomplete")),
        "{result}"
    );
    assert_eq!(semantic_notice_count(result), 1, "{result}");
}

#[test]
fn direct_restored_recall_preserves_lexical_candidates_and_adds_one_semantic_notice() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let folder = dir.path().join("project").to_string_lossy().into_owned();
    let connected = call(
        &mut runtime,
        json!({"action":"connect_project_memory","intent":"create","project_path":folder,"project_name":"Semantic notice"}),
    );
    assert!(connected["project_connection"].is_object(), "{connected}");
    let body = "Capture choices and alternatives.";
    let mut proposal = create(body);
    proposal["project_path"] = json!(folder);
    proposal["memories"][0]["applies_to"] = json!(["project"]);
    let saved = call(&mut runtime, proposal);
    assert_eq!(saved["status"], "remembered", "{saved}");
    let reference = &saved["results"][0]["memory_ref"];
    let ordinary = call(
        &mut runtime,
        json!({"action":"recall","project_path":folder,"recall_for":"quartzneedle"}),
    );
    assert!(
        selected_memory(&ordinary, &reference["memory_id"]).is_none(),
        "the original query must not already match the restore-only lexical memory: {ordinary}"
    );
    assert_incomplete_semantic_notice(&ordinary);
    // StoreService prepares the restore perspectives against its real lexical projection.
    let restored = call(
        &mut runtime,
        json!({"action":"recall","project_path":folder,"recall_for":"quartzneedle","restore_context":true}),
    );
    assert!(restored.get("code").is_none(), "{restored}");
    assert!(restored.get("project_connection").is_none());
    assert!(restored.get("recall_result").is_none());
    let selected = selected_memory(&restored, &reference["memory_id"])
        .expect("a restore perspective must find the lexical match absent from the original query");
    if selected["current_heads"].is_array() {
        assert_complete_explicit_memory(&restored, reference, body);
    } else {
        assert_eq!(selected["excerpt"], body);
        assert_eq!(
            selected["applicability"]["project_id"],
            connected["project_connection"]["project_id"]
        );
        assert!(
            selected["retrieval_paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| path["via"]
                    .as_array()
                    .is_some_and(|via| via.contains(&json!("lexical")))),
            "{selected}"
        );
    }
    assert_incomplete_semantic_notice(&restored);
}

#[test]
fn id_only_and_mixed_recall_preserve_full_body_and_semantic_notice_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime =
        Fixture::open(dir.path().join("source"), dir.path().join("local"), "user").unwrap();
    let body = format!(
        "## Exact memory\n\n{}\nFinal exact body line.\n",
        "Retain the full Markdown evidence beyond the candidate preview.\n".repeat(16)
    );
    let second_body = format!(
        "## Another exact memory\n\n{}\nAnother complete final line.\n",
        "Preserve the complete source and its published reference.\n".repeat(16)
    );
    let saved = call(&mut runtime, create(&body));
    assert_eq!(saved["status"], "remembered", "{saved}");
    let reference = &saved["results"][0]["memory_ref"];
    let second = call(&mut runtime, create(&second_body));
    assert_eq!(second["status"], "remembered", "{second}");
    let second_ref = &second["results"][0]["memory_ref"];
    let discovered_body = "quartzneedle lexical candidate.";
    let discovered = call(&mut runtime, create(discovered_body));
    assert_eq!(discovered["status"], "remembered", "{discovered}");
    let discovered_ref = &discovered["results"][0]["memory_ref"];
    let explicit_ids = json!([reference["memory_id"], second_ref["memory_id"]]);
    let id_only = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":explicit_ids}),
    );
    for (reference, body) in [
        (reference, body.as_str()),
        (second_ref, second_body.as_str()),
    ] {
        assert_complete_explicit_memory(&id_only, reference, body);
    }
    assert_eq!(semantic_notice_count(&id_only), 0, "{id_only}");
    assert!(
        !id_only["diagnostics"].as_array().is_some_and(|items| items
            .iter()
            .any(|diagnostic| diagnostic["code"] == "semantic_channel_incomplete")),
        "{id_only}"
    );
    let mixed = call(
        &mut runtime,
        json!({"action":"recall","memory_ids":explicit_ids,"recall_for":"quartzneedle"}),
    );
    for (reference, body) in [
        (reference, body.as_str()),
        (second_ref, second_body.as_str()),
    ] {
        assert_complete_explicit_memory(&mixed, reference, body);
    }
    let selected = selected_memory(&mixed, &discovered_ref["memory_id"])
        .expect("mixed recall must preserve the real lexical match");
    if selected["current_heads"].is_array() {
        assert_complete_explicit_memory(&mixed, discovered_ref, discovered_body);
    } else {
        assert!(
            selected["retrieval_paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| path["via"]
                    .as_array()
                    .is_some_and(|via| via.contains(&json!("lexical")))),
            "{selected}"
        );
    }
    assert_incomplete_semantic_notice(&mixed);
}

fn assert_rule_group(result: &Value, applicability: Value, id: &Value, body: &str) {
    let groups = result["rules"].as_array().unwrap();
    let group = groups
        .iter()
        .find(|group| group["applicability"] == applicability)
        .unwrap();
    assert_eq!(
        group["items"],
        json!([{"memory_id":id,"what_to_remember":body}])
    );
}

struct ProjectRequests {
    runtime: Fixture,
}

impl ProjectRequests {
    fn open(root: &Path, name: &str) -> Self {
        let store = root.join(name);
        std::fs::create_dir_all(&store).unwrap();
        Self {
            runtime: Fixture::open(store.join("source"), store.join("local"), "user").unwrap(),
        }
    }

    fn request(&mut self, input: Value) -> Result<Value> {
        let request = parse_request(&input.to_string())?;
        self.runtime.call(request)
    }

    fn connect(&mut self, path: &Path, intent: &str, fields: Value) -> Result<Value> {
        let mut input =
            json!({"action":"connect_project_memory","intent":intent,"project_path":path});
        input
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.request(input)
    }

    fn create(&mut self, path: &Path, name: &str) -> Value {
        let response = self
            .connect(path, "create", json!({"project_name":name}))
            .unwrap();
        let project = response["project_connection"]["project_id"].clone();
        assert!(project.is_string(), "{response}");
        assert_connection(&response, path, &project);
        project
    }

    fn discover(&mut self, path: &Path) -> Result<Value> {
        self.connect(path, "discover", json!({}))
    }

    fn recall(&mut self, path: &Path) -> Value {
        self.request(json!({"action":"recall","project_path":path,"recall_for":"Resume current work","include_active_tasks":true})).unwrap()
    }

    fn remember(&mut self, path: Option<&Path>, fields: Value) -> Result<Value> {
        let mut memory = json!({"operation":"create","evidence":"Observed while working"});
        memory
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let mut input = json!({"action":"remember_this","memories":[memory]});
        if let Some(path) = path {
            input["project_path"] = json!(path);
        }
        self.request(input)
    }

    fn rule(&mut self, path: Option<&Path>, scope: &str, body: &str) -> Value {
        let outcome = self
            .remember(
                path,
                json!({"what_to_remember":body,"applies_to":[scope],"is_rule":true}),
            )
            .unwrap();
        remembered_id(&outcome)
    }

    fn task(&mut self, path: &Path) -> Value {
        let outcome = self.remember(Some(path), json!({
            "what_to_remember":"# Objective\nComplete the migration.\n# Current position\nInputs validated.\n# Resume point\nReview the result.\n# References\nMigration checklist.\n",
            "applies_to":["project"], "in_working_set":true
        })).unwrap();
        remembered_id(&outcome)
    }

    fn database(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.runtime.0.service.identity.local.join("control.sqlite"))
            .unwrap()
    }

    fn add_legacy_association(&self, path: &Path, project: &Value) {
        let binding = &self.runtime.0.service.identity.binding_id;
        self.database()
            .execute(
                "INSERT INTO associations(binding,path,project) VALUES(?1,?2,?3)",
                (binding, path.to_str().unwrap(), project.as_str().unwrap()),
            )
            .unwrap();
    }

    fn associations(&self) -> Vec<(String, String)> {
        let db = self.database();
        let mut statement = db
            .prepare("SELECT path,project FROM associations ORDER BY binding,path")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn catalog(&self) -> Vec<Value> {
        self.runtime.0.service.source.list_catalog().unwrap()
    }

    fn state(
        &self,
    ) -> (
        Vec<(String, String)>,
        Vec<Value>,
        agentlaw_storage::published::SourcePosition,
    ) {
        let position = self
            .runtime
            .0
            .service
            .source
            .read_snapshot()
            .unwrap()
            .position()
            .clone();
        (self.associations(), self.catalog(), position)
    }
}

fn remembered_id(response: &Value) -> Value {
    assert_eq!(response["status"], "remembered", "{response}");
    let id = response["results"][0]["memory_ref"]["memory_id"].clone();
    assert!(id.is_string(), "{response}");
    id
}

fn assert_connection(response: &Value, path: &Path, id: &Value) {
    assert_eq!(
        response["project_connection"],
        json!({"project_id":id,"project_path":path}),
        "{response}"
    );
}

fn project_folder(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn fixture_git<I, S>(path: &Path, args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "user.name=Fixture",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{cmd:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn main_repository(parent: &Path, name: &str) -> PathBuf {
    let path = project_folder(parent, name);
    fixture_git(&path, ["init", "--quiet"]);
    fixture_git(
        &path,
        ["commit", "--quiet", "--allow-empty", "-m", "Initial commit"],
    );
    path
}

fn add_worktree(main: &Path, path: &Path) {
    fixture_git(
        main,
        [
            Path::new("worktree"),
            Path::new("add"),
            Path::new("--quiet"),
            Path::new("--detach"),
            path,
            Path::new("HEAD"),
        ],
    );
}

struct LinkedProject {
    dir: tempfile::TempDir,
    main: PathBuf,
    linked: PathBuf,
}

impl LinkedProject {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = main_repository(dir.path(), "main project");
        let linked = dir.path().join("linked work");
        add_worktree(&main, &linked);
        Self { dir, main, linked }
    }

    fn requests(&self) -> ProjectRequests {
        ProjectRequests::open(self.dir.path(), "memory store")
    }
}

fn assert_unconnected(requests: &mut ProjectRequests, folder: &Path) {
    let before = requests.state();
    let outcome = requests.discover(folder).unwrap();
    assert_eq!(outcome["code"], "project_connection_required", "{outcome}");
    assert!(outcome.get("project_connection").is_none(), "{outcome}");
    assert_eq!(requests.state(), before);
}

fn assert_project_rule(response: &Value, project: &Value, id: &Value, body: &str) {
    assert!(response.get("code").is_none(), "{response}");
    assert_rule_group(
        response,
        json!({"scope":["project"],"project_id":project}),
        id,
        body,
    );
    assert_eq!(response["rules"].as_array().unwrap().len(), 1, "{response}");
}

fn assert_location_error(error: &DomainError, required_guidance: &str) {
    assert_eq!(error.code, "project_location_unavailable", "{error}");
    assert!(!error.retryable, "{error:?}");
    let guidance = error
        .next_action
        .as_deref()
        .expect("Location failure must guide recovery")
        .to_lowercase();
    assert!(guidance.contains(required_guidance), "{guidance}");
}

// WT-11
#[test]
fn fr_03_7_missing_folder_with_empty_catalog_requires_connection() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let path = dir.path().join("missing");
    let result = requests.recall(&path);
    assert_eq!(result["code"], "project_connection_required", "{result}");
    assert_eq!(result["candidates"], json!([]), "{result}");
    assert!(requests.catalog().is_empty());
}

fn legacy_alias_conflict(
    requests: &mut ProjectRequests,
    folder: &Path,
    parent: &Path,
) -> (Value, Value, PathBuf) {
    let first = requests.create(folder, "First project");
    let other = project_folder(parent, "other project");
    let second = requests.create(&other, "Second project");
    // Older clients could retain the second literal spelling separately.
    let alias = folder.join(".");
    requests.add_legacy_association(&alias, &second);
    (first, second, other)
}

// WT-13
#[test]
fn fr_03_7_conflicting_legacy_spellings_block_project_memory_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let folder = project_folder(dir.path(), "project");
    legacy_alias_conflict(&mut requests, &folder, dir.path());
    let before = requests.state();
    let error = requests.remember(Some(&folder), json!({
        "what_to_remember":"This change must wait for project selection.","applies_to":["project"]
    })).unwrap_err();
    assert_eq!(error.code, "project_association_conflict");
    assert!(!error.retryable);
    let action = error.next_action.unwrap().to_lowercase();
    assert!(
        action.contains("connect") && (action.contains("select") || action.contains("choose")),
        "{action}"
    );
    assert_eq!(requests.state(), before);
}

// WT-14
#[test]
fn fr_03_7_explicit_selection_resolves_both_spellings_only_for_that_folder() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let folder = project_folder(dir.path(), "project");
    let (first, second, other) = legacy_alias_conflict(&mut requests, &folder, dir.path());
    let alias = folder.join(".");
    let result = requests
        .connect(&folder, "connect", json!({"project_id":first}))
        .unwrap();
    assert_connection(&result, &folder, &first);
    for path in [&folder, &alias] {
        assert_connection(&requests.discover(path).unwrap(), path, &first);
    }
    assert_connection(&requests.discover(&other).unwrap(), &other, &second);
}

// WT-15
#[test]
fn fr_03_7_linked_worktree_recall_restores_main_project_rules_and_task() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let body = "Review deployment inputs before proceeding.";
    let rule = requests.rule(Some(&trees.main), "project", body);
    let task = requests.task(&trees.main);
    let before = requests.associations();
    let outcome = requests.recall(&trees.linked);
    assert_project_rule(&outcome, &project, &rule, body);
    assert_eq!(outcome["active_task_count"], 1, "{outcome}");
    assert_eq!(outcome["active_task_handoff"]["memory_id"], task);
    let handoff = &outcome["active_task_handoff"]["current_heads"][0];
    assert_eq!(handoff["objective"], "Complete the migration.\n");
    assert_eq!(handoff["current_position"], "Inputs validated.\n");
    assert_eq!(handoff["resume_point"], "Review the result.\n");
    assert!(outcome.get("partial_recall").is_none(), "{outcome}");
    assert!(outcome.get("code").is_none(), "{outcome}");
    assert_eq!(requests.associations(), before);
}

// WT-16
#[test]
fn fr_03_7_linked_worktree_discovery_returns_requested_folder_and_main_project() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let before = requests.state();
    for _ in 0..2 {
        let outcome = requests.discover(&trees.linked).unwrap();
        assert_connection(&outcome, &trees.linked, &project);
        assert_eq!(
            outcome,
            json!({"project_connection":{"project_id":project,"project_path":trees.linked}})
        );
    }
    assert_eq!(requests.state(), before);
}

// WT-17
#[test]
fn fr_03_7_linked_worktree_create_reuses_main_catalog_without_writing() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let before = requests.state();
    let outcome = requests
        .connect(
            &trees.linked,
            "create",
            json!({"project_name":"Another project"}),
        )
        .unwrap();
    assert_connection(&outcome, &trees.linked, &project);
    assert_connection(
        &requests.discover(&trees.linked).unwrap(),
        &trees.linked,
        &project,
    );
    assert_eq!(requests.state(), before);
}

// WT-18
#[test]
fn fr_03_7_linked_worktree_can_select_a_different_project_without_rebinding_main() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let main_project = requests.create(&trees.main, "Main project");
    let main_body = "Review the deployment schedule.";
    let main_rule = requests.rule(Some(&trees.main), "project", main_body);
    let other = project_folder(trees.dir.path(), "other project");
    let other_project = requests.create(&other, "Other project");
    let other_body = "Record benchmark results before publishing.";
    let other_rule = requests.rule(Some(&other), "project", other_body);
    let outcome = requests
        .connect(
            &trees.linked,
            "connect",
            json!({"project_id":other_project}),
        )
        .unwrap();
    assert_connection(&outcome, &trees.linked, &other_project);
    assert_connection(
        &requests.discover(&trees.linked).unwrap(),
        &trees.linked,
        &other_project,
    );
    assert_connection(
        &requests.discover(&trees.main).unwrap(),
        &trees.main,
        &main_project,
    );
    assert_project_rule(
        &requests.recall(&trees.linked),
        &other_project,
        &other_rule,
        other_body,
    );
    assert_project_rule(
        &requests.recall(&trees.main),
        &main_project,
        &main_rule,
        main_body,
    );
}

// WT-19
#[test]
fn fr_03_7_selecting_inherited_project_does_not_write_direct_association() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let before = requests.associations();
    let outcome = requests
        .connect(&trees.linked, "connect", json!({"project_id":project}))
        .unwrap();
    assert_connection(&outcome, &trees.linked, &project);
    assert_eq!(requests.associations(), before);
}

// WT-20
#[test]
fn fr_03_7_linked_worktree_without_main_connection_does_not_inherit_sibling() {
    let trees = LinkedProject::new();
    let sibling = trees.dir.path().join("other worktree");
    add_worktree(&trees.main, &sibling);
    let mut requests = trees.requests();
    requests.create(&sibling, "Sibling project");
    requests.rule(Some(&sibling), "project", "Review the sibling release.");
    requests.task(&sibling);
    let user_body = "Use a checklist for migration.";
    let user = requests.rule(None, "user", user_body);
    let machine_body = "Use the local test service.";
    let machine = requests.rule(None, "machine", machine_body);
    let before = requests.associations();
    let result = requests.recall(&trees.linked);
    assert_eq!(result["code"], "project_connection_required", "{result}");
    let partial = &result["partial_recall"];
    assert_eq!(partial["rules"].as_array().unwrap().len(), 2, "{result}");
    assert_rule_group(partial, json!({"scope":["user"]}), &user, user_body);
    assert_rule_group(
        partial,
        json!({"scope":["machine"],"machine_id":requests.runtime.machine_id()}),
        &machine,
        machine_body,
    );
    assert!(partial.get("active_task_count").is_none(), "{result}");
    assert_eq!(requests.associations(), before);
}

// WT-21
#[test]
fn fr_03_7_separate_clone_of_same_remote_does_not_inherit() {
    let dir = tempfile::tempdir().unwrap();
    let original = main_repository(dir.path(), "origin");
    let first = dir.path().join("clone one");
    let second = dir.path().join("clone two");
    for clone in [&first, &second] {
        fixture_git(
            dir.path(),
            [Path::new("clone"), Path::new("--quiet"), &original, clone],
        );
    }
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let remote = fixture_git(&second, ["remote", "get-url", "origin"]);
    assert_eq!(fixture_git(&first, ["remote", "get-url", "origin"]), remote);
    let created = requests
        .connect(
            &first,
            "create",
            json!({
                "project_name":"Original project", "clues":{"repository_url":remote.trim()}
            }),
        )
        .unwrap();
    let project = created["project_connection"]["project_id"].clone();
    assert!(project.is_string(), "{created}");
    let before = requests.state();
    let outcome = requests
        .connect(
            &second,
            "discover",
            json!({"clues":{"repository_url":remote.trim()}}),
        )
        .unwrap();
    assert_eq!(outcome["code"], "project_connection_required", "{outcome}");
    assert!(outcome.get("project_connection").is_none(), "{outcome}");
    assert_eq!(requests.state(), before);
    assert_connection(&requests.discover(&first).unwrap(), &first, &project);
}

// WT-22
#[test]
fn fr_03_7_ordinary_subdirectory_does_not_inherit() {
    let dir = tempfile::tempdir().unwrap();
    let main = main_repository(dir.path(), "outer project");
    let child = project_folder(&main, "src");
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    requests.create(&main, "Outer project");
    assert_unconnected(&mut requests, &child);
}

// WT-23
#[test]
fn fr_03_7_nested_repository_does_not_inherit_outer_project() {
    let dir = tempfile::tempdir().unwrap();
    let main = main_repository(dir.path(), "outer project");
    let nested = main_repository(&main, "nested");
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    requests.create(&main, "Outer project");
    assert_unconnected(&mut requests, &nested);
}

// WT-24
#[test]
fn fr_03_7_checked_out_submodule_does_not_inherit_outer_project() {
    let dir = tempfile::tempdir().unwrap();
    let main = main_repository(dir.path(), "outer project");
    let origin = main_repository(dir.path(), "submodule origin");
    fixture_git(
        &main,
        [
            Path::new("-c"),
            Path::new("protocol.file.allow=always"),
            Path::new("submodule"),
            Path::new("add"),
            Path::new("--quiet"),
            &origin,
            Path::new("dependency"),
        ],
    );
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    requests.create(&main, "Outer project");
    assert_unconnected(&mut requests, &main.join("dependency"));
}

// WT-25
#[test]
fn fr_03_7_worktree_of_bare_repository_has_no_main_project_to_inherit() {
    let dir = tempfile::tempdir().unwrap();
    let origin = main_repository(dir.path(), "origin");
    let bare = dir.path().join("bare");
    fixture_git(
        dir.path(),
        [
            Path::new("clone"),
            Path::new("--quiet"),
            Path::new("--bare"),
            &origin,
            &bare,
        ],
    );
    let linked = dir.path().join("linked");
    add_worktree(&bare, &linked);
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    requests.create(&bare, "Bare folder association");
    assert_unconnected(&mut requests, &linked);
}

fn unregistered_copy(trees: &LinkedProject) -> PathBuf {
    // The source worktree has an empty checkout, so .git is its only file.
    let parent = project_folder(trees.dir.path(), "copies");
    let copy = project_folder(&parent, trees.linked.file_name().unwrap().to_str().unwrap());
    std::fs::copy(trees.linked.join(".git"), copy.join(".git")).unwrap();
    copy
}

// WT-26
#[test]
fn fr_03_7_copied_worktree_without_registration_does_not_inherit() {
    let trees = LinkedProject::new();
    let copy = unregistered_copy(&trees);
    let mut requests = trees.requests();
    requests.create(&trees.main, "Main project");
    assert_unconnected(&mut requests, &copy);
}

// WT-27
#[test]
fn fr_03_7_nested_repositories_inherit_only_their_own_main_project() {
    let dir = tempfile::tempdir().unwrap();
    let outer = main_repository(dir.path(), "outer project");
    let nested = main_repository(&outer, "nested");
    let linked = dir.path().join("nested worktree");
    add_worktree(&nested, &linked);
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let outer_project = requests.create(&outer, "Outer project");
    let nested_project = requests.create(&nested, "Nested project");
    assert_ne!(outer_project, nested_project);
    for _ in 0..2 {
        assert_connection(
            &requests.discover(&linked).unwrap(),
            &linked,
            &nested_project,
        );
    }
}

fn remember_work_target(
    requests: &mut ProjectRequests,
    folder: &Path,
    project: &Value,
    path: &str,
    kind: &str,
    body: &str,
) -> Value {
    let outcome = requests
        .remember(
            Some(folder),
            json!({
                "what_to_remember":body,"applies_to":["project"],
                "work_targets":[{"project_id":project,"path":path,"kind":kind,"reading":"required"}]
            }),
        )
        .unwrap();
    remembered_id(&outcome)
}

fn recall_work_target(requests: &mut ProjectRequests, folder: &Path, target: &str) -> Value {
    requests
        .request(
            json!({"action":"recall","project_path":folder,"recall_for":"Resume current work",
        "work_targets":[{"path":target,"kind":"file"}]}),
        )
        .unwrap()
}

fn assert_required_target(
    response: &Value,
    id: &Value,
    project: &Value,
    target: &str,
    kind: &str,
    body: &str,
) {
    assert!(response.get("code").is_none(), "{response}");
    let memories = response["memories"].as_array().unwrap();
    let matches: Vec<_> = memories
        .iter()
        .filter(|entry| entry["memory_id"] == *id)
        .collect();
    assert_eq!(matches.len(), 1, "{response}");
    let memory = matches[0];
    let head = &memory["current_heads"][0];
    assert_eq!(head["what_to_remember"], body, "{response}");
    assert_eq!(head["applicability"]["project_id"], *project, "{response}");
    assert_eq!(
        head["work_targets"],
        json!([{"project_id":project,"path":target,"kind":kind,"reading":"required"}]),
        "{response}"
    );
}

// WT-28
#[test]
fn fr_07_3_required_file_relative_path_matches_both_roots_when_only_linked_has_file() {
    let trees = LinkedProject::new();
    let source_dir = project_folder(&trees.linked, "src");
    std::fs::write(source_dir.join("pay.rs"), "// Build payment requests.\n").unwrap();
    fixture_git(&trees.linked, ["switch", "-c", "payment-source"]);
    fixture_git(&trees.linked, ["add", "src/pay.rs"]);
    fixture_git(
        &trees.linked,
        ["commit", "--quiet", "-m", "Add payment source"],
    );
    let target = "src/pay.rs";
    assert!(!trees.main.join(target).exists());
    assert!(trees.linked.join(target).is_file());
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let body = "Round amounts at the API boundary.";
    let id = remember_work_target(&mut requests, &trees.main, &project, target, "file", body);
    for root in [&trees.main, &trees.linked] {
        let response = recall_work_target(&mut requests, root, target);
        assert_required_target(&response, &id, &project, target, "file", body);
    }
}

// WT-29
#[test]
fn fr_07_3_required_directory_saved_from_linked_worktree_matches_main() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let body = "Keep reconciliation independent of payment submission.";
    let id = remember_work_target(
        &mut requests,
        &trees.linked,
        &project,
        "src/pay",
        "directory",
        body,
    );
    let response = recall_work_target(&mut requests, &trees.main, "src/pay/a.rs");
    assert_required_target(&response, &id, &project, "src/pay", "directory", body);
}

// WT-30
#[test]
fn fr_07_3_shared_project_required_target_preserves_case_and_component_boundaries() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    let project = requests.create(&trees.main, "Main project");
    let body = "Keep reconciliation independent of payment submission.";
    let id = remember_work_target(
        &mut requests,
        &trees.main,
        &project,
        "src/pay",
        "directory",
        body,
    );
    for target in ["src/payment/a.rs", "Src/pay/a.rs"] {
        let response = recall_work_target(&mut requests, &trees.linked, target);
        assert!(response.get("code").is_none(), "{response}");
        assert!(
            !response["memories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["memory_id"] == id),
            "{response}"
        );
        if let Some(candidate) = selected_memory(&response, &id) {
            assert!(
                !candidate["retrieval_paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|path| path["via"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("work_target"))),
                "{response}"
            );
        }
    }
}

fn in_project_test_process(name: &str, root: &Path, environment: &[(&str, &Path)]) {
    let module = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(root)
        .env("AGENTLAW_TEST_PROJECT_ROOT", root)
        .envs(environment.iter().copied())
        .args(["--exact", &format!("{module}::{name}"), "--nocapture"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
}

fn isolated_project_root() -> Option<PathBuf> {
    std::env::var_os("AGENTLAW_TEST_PROJECT_ROOT").map(PathBuf::from)
}

fn assert_git_unavailable() {
    let error = std::process::Command::new("git")
        .arg("--version")
        .output()
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

// WT-31
#[test]
fn fr_03_7_direct_discovery_does_not_require_git() {
    if let Some(root) = isolated_project_root() {
        assert_git_unavailable();
        let folder = project_folder(&root, "project");
        let mut requests = ProjectRequests::open(&root, "memory store");
        let project = requests.create(&folder, "Application");
        for _ in 0..2 {
            assert_connection(&requests.discover(&folder).unwrap(), &folder, &project);
        }
    } else {
        let dir = tempfile::tempdir().unwrap();
        let empty = project_folder(dir.path(), "empty path");
        in_project_test_process(
            "fr_03_7_direct_discovery_does_not_require_git",
            dir.path(),
            &[("PATH", &empty)],
        );
    }
}

// WT-32
#[test]
fn fr_03_7_missing_git_for_registered_worktree_reports_location_error_without_writing() {
    if let Some(root) = isolated_project_root() {
        assert_git_unavailable();
        let main = root.join("main project");
        let linked = root.join("linked work");
        let mut requests = ProjectRequests::open(&root, "memory store");
        requests.create(&main, "Application");
        let before = requests.state();
        let error = requests.discover(&linked).unwrap_err();
        assert_location_error(&error, "git");
        assert_eq!(requests.state(), before);
    } else {
        let trees = LinkedProject::new();
        let empty = project_folder(trees.dir.path(), "empty path");
        in_project_test_process(
            "fr_03_7_missing_git_for_registered_worktree_reports_location_error_without_writing",
            trees.dir.path(),
            &[("PATH", &empty)],
        );
    }
}

// WT-33
#[test]
fn fr_03_7_moving_main_worktree_leaves_linked_lookup_unavailable() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    requests.create(&trees.main, "Main project");
    let moved = trees.dir.path().join("moved project");
    std::fs::rename(&trees.main, &moved).unwrap();
    assert!(moved.join(".git/worktrees").is_dir());
    assert!(!trees.main.try_exists().unwrap());
    let before = requests.state();
    let error = requests.discover(&trees.linked).unwrap_err();
    assert_eq!(error.code, "project_location_unavailable");
    assert_eq!(requests.state(), before);
}

// WT-34
#[cfg(unix)]
#[test]
fn fr_03_7_cancelling_worktree_lookup_reaps_git_child_without_writing() {
    use std::os::unix::fs::PermissionsExt;

    if let Some(root) = isolated_project_root() {
        let mut requests = ProjectRequests::open(&root, "memory store");
        requests.create(&root.join("main project"), "Application");
        let before = requests.state();
        let marker = root.join("git.pid");
        let control = RequestControl::default();
        let request = parse_request(
            &json!({"action":"connect_project_memory","intent":"discover",
            "project_path":root.join("linked work")})
            .to_string(),
        )
        .unwrap();
        let mut worker_runtime = Fixture(requests.runtime.0.clone());
        let worker_control = control.clone();
        let worker =
            std::thread::spawn(move || worker_runtime.call_with_control(request, worker_control));
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Ok(contents) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = contents.trim().parse::<u32>() {
                    break Some(pid);
                }
            }
            if worker.is_finished() || std::time::Instant::now() >= until {
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        control
            .cancel
            .store(true, std::sync::atomic::Ordering::Release);
        let outcome = worker.join().unwrap();
        let pid = pid
            .expect("Git lookup must start before cancellation")
            .to_string();
        let liveness = std::process::Command::new("/bin/kill")
            .args(["-0", &pid])
            .output()
            .unwrap();
        assert!(
            !liveness.status.success(),
            "Git lookup process {pid} still exists"
        );
        assert_eq!(outcome.unwrap_err().code, "cancelled");
        assert_eq!(requests.state(), before);
    } else {
        let trees = LinkedProject::new();
        let bin = project_folder(trees.dir.path(), "fixture bin");
        let git = bin.join("git");
        std::fs::write(&git, "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$AGENTLAW_TEST_PROJECT_ROOT/git.pid\"\nexec /bin/sleep 15\n").unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        in_project_test_process(
            "fr_03_7_cancelling_worktree_lookup_reaps_git_child_without_writing",
            trees.dir.path(),
            &[("PATH", &bin)],
        );
    }
}

// WT-35
#[test]
fn fr_03_7_concurrent_create_for_two_spellings_completes_one_project_creation() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let folder = project_folder(dir.path(), "project");
    let paths = [folder.clone(), folder.join(".")];
    let barrier = std::sync::Barrier::new(2);
    let connections = std::thread::scope(|scope| {
        let start = |path: PathBuf| {
            let mut worker = ProjectRequests {
                runtime: Fixture(requests.runtime.0.clone()),
            };
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                worker.create(&path, "Application")
            })
        };
        let first = start(paths[0].clone());
        let second = start(paths[1].clone());
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(connections[0], connections[1]);
    let catalog = requests.catalog();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0]["project_id"], connections[0]);
    let db = requests.database();
    let (total, done): (i64, i64) = db
        .query_row(
            "SELECT count(*), coalesce(sum(done), 0) FROM project_creations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((total, done), (1, 1));
    assert_connection(
        &requests.discover(&folder).unwrap(),
        &folder,
        &connections[0],
    );
}

// WT-37
#[cfg(unix)]
#[test]
fn fr_03_7_access_denied_for_project_folder_reports_recovery_without_binding() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let parent = project_folder(dir.path(), "permission boundary");
    let folder = project_folder(&parent, "project");
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let before = requests.state();
    let original = std::fs::metadata(&parent).unwrap().permissions();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
    let os_result = std::fs::metadata(&folder);
    let outcome = requests.discover(&folder);
    std::fs::set_permissions(&parent, original).unwrap();
    match os_result {
        Ok(_) => {
            eprintln!("WT-37 requires an account for which mode 000 denies directory traversal");
            return;
        }
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
    }
    assert_location_error(&outcome.unwrap_err(), "access");
    assert_eq!(requests.state(), before);
}

// WT-38
#[test]
fn fr_03_7_relative_project_folder_returns_tool_domain_error_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let before = requests.state();
    let error = requests
        .remember(
            Some(Path::new("relative/project")),
            json!({
                "what_to_remember":"Review changes before publication.", "applies_to":["project"]
            }),
        )
        .unwrap_err();
    assert_eq!(error.code, "project_location_required");
    assert_eq!(requests.state(), before);
}

// WT-39
#[test]
fn fr_03_7_recovering_two_legacy_creation_operations_preserves_both_project_ids() {
    let dir = tempfile::tempdir().unwrap();
    let folder = project_folder(dir.path(), "project");
    let alias = folder.join(".");
    let requests = ProjectRequests::open(dir.path(), "memory store");
    let identity = &requests.runtime.0.service.identity;
    let root = identity.root.clone();
    let local = identity.local.clone();
    let binding = identity.binding_id.clone();
    drop(requests);

    // A previous client treated these paths as two folders. Both catalog decisions
    // were published before the client could write their local associations.
    let source = Store::open_with_coordination(
        &root,
        local.join("canonical"),
        &local.join("source-coordination"),
    )
    .unwrap();
    let db = rusqlite::Connection::open(local.join("control.sqlite")).unwrap();
    let operations: Vec<_> = [(&folder, "First project"), (&alias, "Second project")].into_iter().map(|(path, name)| {
        let project = id();
        let operation = id();
        let catalog_record = json!({"project_id":project,"name":name,"description":null,
            "aliases":[],"repository_observations":[],"catalog_revision":id()});
        db.execute("INSERT INTO project_creations(binding,path,project,operation,payload) VALUES(?1,?2,?3,?4,?5)",
            (&binding, path.to_str().unwrap(), &project, &operation, catalog_record.to_string())).unwrap();
        source.publish_catalog(&operation, &project, catalog_record).unwrap();
        (project, operation)
    }).collect();
    drop(source);
    drop(db);

    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let db = requests.database();
    let mut statement = db
        .prepare("SELECT project,operation,done FROM project_creations")
        .unwrap();
    let actual = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()
        .unwrap();
    let expected = operations
        .iter()
        .map(|(project, operation)| (project.clone(), operation.clone(), 1))
        .collect();
    assert_eq!(actual, expected);
    let catalog = requests.catalog();
    assert_eq!(catalog.len(), 2);
    for (project, _) in &operations {
        assert!(catalog.iter().any(|entry| entry["project_id"] == *project));
    }
    let error = requests.discover(&folder).unwrap_err();
    assert_eq!(error.code, "project_association_conflict");
}

// WT-40
#[test]
fn fr_03_7_existing_file_is_rejected_as_project_folder_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "A regular file").unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let before = requests.state();
    let error = requests
        .connect(&path, "create", json!({"project_name":"Application"}))
        .unwrap_err();
    assert_eq!(error.code, "project_location_required");
    assert_eq!(requests.state(), before);
}

// WT-41
#[test]
fn fr_03_7_inherited_project_connections_and_rules_are_store_specific() {
    let trees = LinkedProject::new();
    let mut a = ProjectRequests::open(trees.dir.path(), "store alpha");
    let alpha = a.create(&trees.main, "Project Alpha");
    let alpha_body = "Use the alpha release checklist.";
    let alpha_rule = a.rule(Some(&trees.main), "project", alpha_body);
    let before = a.state();
    assert_connection(&a.discover(&trees.linked).unwrap(), &trees.linked, &alpha);
    assert_project_rule(&a.recall(&trees.linked), &alpha, &alpha_rule, alpha_body);
    drop(a);

    let mut b = ProjectRequests::open(trees.dir.path(), "store beta");
    let beta = b.create(&trees.main, "Project Beta");
    let beta_body = "Run the beta deployment smoke tests.";
    let beta_rule = b.rule(Some(&trees.main), "project", beta_body);
    assert_ne!(alpha, beta);
    assert_connection(&b.discover(&trees.linked).unwrap(), &trees.linked, &beta);
    assert_project_rule(&b.recall(&trees.linked), &beta, &beta_rule, beta_body);
    drop(b);

    let mut a = ProjectRequests::open(trees.dir.path(), "store alpha");
    assert_connection(&a.discover(&trees.linked).unwrap(), &trees.linked, &alpha);
    assert_project_rule(&a.recall(&trees.linked), &alpha, &alpha_rule, alpha_body);
    assert_eq!(a.state(), before);
}

// WT-42
#[test]
fn fr_03_7_select_existing_project_for_unbound_ordinary_folder_without_git() {
    if let Some(root) = isolated_project_root() {
        assert_git_unavailable();
        let original = project_folder(&root, "original");
        let folder = project_folder(&root, "ordinary folder");
        let mut requests = ProjectRequests::open(&root, "memory store");
        let project = requests.create(&original, "Application");
        let result = requests
            .connect(&folder, "connect", json!({"project_id":project}))
            .unwrap();
        assert_connection(&result, &folder, &project);
        assert_connection(&requests.discover(&folder).unwrap(), &folder, &project);
    } else {
        let dir = tempfile::tempdir().unwrap();
        let empty = project_folder(dir.path(), "empty path");
        in_project_test_process(
            "fr_03_7_select_existing_project_for_unbound_ordinary_folder_without_git",
            dir.path(),
            &[("PATH", &empty)],
        );
    }
}

// WT-43
#[test]
fn fr_03_7_inherited_association_conflict_reports_main_worktree_path() {
    let trees = LinkedProject::new();
    let mut requests = trees.requests();
    legacy_alias_conflict(&mut requests, &trees.main, trees.dir.path());
    let before = requests.state();
    let error = requests.discover(&trees.linked).unwrap_err();
    assert_eq!(error.code, "project_association_conflict");
    assert!(!error.retryable);
    // The contract identifies the directory, regardless of its path spelling.
    let folder_name = trees.main.file_name().unwrap().to_str().unwrap();
    let end = error
        .message
        .rfind(folder_name)
        .unwrap_or_else(|| panic!("The conflict should name the main worktree: {error}"))
        + folder_name.len();
    let reported = error.message[..end]
        .char_indices()
        .map(|(start, _)| Path::new(&error.message[start..end]))
        .find(|path| path.is_absolute())
        .unwrap_or_else(|| panic!("The conflict should report an absolute path: {error}"));
    assert_eq!(
        std::fs::canonicalize(reported).unwrap_or_else(|cause| panic!("{error}: {cause}")),
        std::fs::canonicalize(&trees.main).unwrap(),
        "{error}"
    );
    assert_eq!(requests.state(), before);
}

// WT-44
#[test]
fn fr_03_7_unregistered_same_named_copy_ignores_inherited_git_environment() {
    if let Some(root) = isolated_project_root() {
        let mut requests = ProjectRequests::open(&root, "memory store");
        requests.create(&root.join("main project"), "Application");
        assert_unconnected(&mut requests, &root.join("copies").join("linked work"));
    } else {
        let trees = LinkedProject::new();
        unregistered_copy(&trees);
        let admin = fixture_git(&trees.linked, ["rev-parse", "--absolute-git-dir"]);
        let git_dir = Path::new(admin.trim_end());
        in_project_test_process(
            "fr_03_7_unregistered_same_named_copy_ignores_inherited_git_environment",
            trees.dir.path(),
            &[("GIT_DIR", git_dir), ("GIT_WORK_TREE", &trees.linked)],
        );
    }
}

#[cfg(any(unix, windows))]
struct DirectoryListingDenial<'a> {
    folder: &'a Path,
    #[cfg(unix)]
    permissions: std::fs::Permissions,
    #[cfg(windows)]
    principal: String,
}

#[cfg(any(unix, windows))]
impl<'a> DirectoryListingDenial<'a> {
    fn apply(folder: &'a Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = std::fs::metadata(folder).unwrap().permissions();
            std::fs::set_permissions(
                folder,
                std::fs::Permissions::from_mode(permissions.mode() & !0o444),
            )
            .unwrap();
            Self {
                folder,
                permissions,
            }
        }
        #[cfg(windows)]
        {
            let identity = std::process::Command::new("whoami")
                .args(["/user", "/fo", "csv", "/nh"])
                .output()
                .unwrap();
            assert!(identity.status.success(), "{identity:?}");
            let principal = String::from_utf8_lossy(&identity.stdout);
            let sid = principal
                .trim()
                .rsplit(',')
                .next()
                .unwrap()
                .trim_matches('"');
            assert!(sid.starts_with("S-1-"), "{principal}");
            let principal = format!("*{sid}");
            let change = std::process::Command::new("icacls")
                .arg(folder)
                .args(["/deny", &format!("{principal}:(RD)")])
                .output()
                .unwrap();
            assert!(change.status.success(), "{change:?}");
            Self { folder, principal }
        }
    }
}

#[cfg(any(unix, windows))]
impl Drop for DirectoryListingDenial<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        std::fs::set_permissions(self.folder, self.permissions.clone()).unwrap();
        #[cfg(windows)]
        {
            let change = std::process::Command::new("icacls")
                .arg(self.folder)
                .args(["/remove:d", &self.principal])
                .output()
                .unwrap();
            assert!(change.status.success(), "{change:?}");
        }
    }
}

// WT-45
#[cfg(any(unix, windows))]
#[test]
fn fr_03_7_access_denied_uses_exact_legacy_association() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let project = requests.create(&project_folder(dir.path(), "first"), "First project");
    let other = requests.create(&project_folder(dir.path(), "second"), "Second project");
    let folder = project_folder(dir.path(), "restricted project");
    requests.add_legacy_association(&folder, &project);
    requests.add_legacy_association(&folder.join("."), &other);
    let before = requests.state();
    let result = {
        let _denial = DirectoryListingDenial::apply(&folder);
        match std::fs::read_dir(&folder) {
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
            #[cfg(unix)]
            Ok(_) => {
                eprintln!("WT-45 requires an account that cannot bypass directory permissions");
                return;
            }
            #[cfg(windows)]
            Ok(_) => panic!("The test ACL should deny listing the project directory"),
        }
        requests.discover(&folder)
    };
    assert!(
        std::fs::read_dir(&folder).is_ok(),
        "Listing permission should be restored"
    );
    assert_connection(&result.unwrap(), &folder, &project);
    assert_eq!(requests.state(), before);
}

fn project_git_shim(root: &Path) -> (PathBuf, PathBuf) {
    let path = std::env::var_os("PATH").unwrap();
    let executable = if cfg!(windows) { "git.exe" } else { "git" };
    let real_git = std::env::split_paths(&path)
        .map(|directory| directory.join(executable))
        .find(|candidate| candidate.is_file())
        .expect("A real Git executable is required to build the worktree fixture");
    let bin = project_folder(root, "fixture bin");
    let source = bin.join("git_shim.rs");
    std::fs::write(&source, r#"
use std::{env, ffi::OsString, fs, io::Write, path::PathBuf, process::Command, thread, time::{Duration, Instant}};

fn main() {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let listing = args.windows(2).any(|args| args[0] == "worktree" && args[1] == "list");
    let root = PathBuf::from(env::var_os("AGENTLAW_TEST_PROJECT_ROOT").unwrap());
    if env::var_os("AGENTLAW_TEST_OLD_GIT").is_some() {
        if args.iter().any(|arg| arg == "--version") {
            println!("git version 2.34.1");
            return;
        }
        if listing && args.iter().any(|arg| arg == "-z") {
            eprintln!("error: unknown switch \x60z'");
            eprintln!("usage: git worktree list [-v | --porcelain]");
            std::process::exit(129);
        }
    }

    let output = Command::new(env::var_os("AGENTLAW_TEST_REAL_GIT").unwrap())
        .args(&args).output().unwrap();
    if listing && output.status.success() && env::var_os("AGENTLAW_TEST_GATE_GIT").is_some() {
        let cwd = args.windows(2).find(|pair| pair[0] == "-C")
            .map(|pair| PathBuf::from(&pair[1]))
            .unwrap_or_else(|| env::current_dir().unwrap());
        // Pause the main worktree's lookup after the request has read direct associations.
        if fs::canonicalize(cwd).unwrap() == fs::canonicalize(root.join("main project")).unwrap() {
            if let Some(attempt) = (1..=3).find(|i| !root.join(format!("ready-{i}")).exists()) {
                fs::write(root.join(format!("ready-{attempt}")), "").unwrap();
                let release = root.join(format!("continue-{attempt}"));
                let deadline = Instant::now() + Duration::from_secs(12);
                while !release.exists() {
                    assert!(Instant::now() < deadline, "Timed out waiting for the concurrent connection");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    std::io::stdout().write_all(&output.stdout).unwrap();
    std::io::stderr().write_all(&output.stderr).unwrap();
    std::process::exit(output.status.code().unwrap_or(1));
}
"#).unwrap();
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let result = std::process::Command::new(compiler)
        .args(["--crate-name", "git_shim", "--edition", "2021"])
        .arg(&source)
        .arg("-o")
        .arg(bin.join(executable))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let shim_path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
    (PathBuf::from(shim_path), real_git)
}

// WT-46
#[test]
fn fr_03_7_repeated_association_changes_return_retryable_connect_error() {
    let Some(root) = isolated_project_root() else {
        let trees = LinkedProject::new();
        let (path, real_git) = project_git_shim(trees.dir.path());
        in_project_test_process(
            "fr_03_7_repeated_association_changes_return_retryable_connect_error",
            trees.dir.path(),
            &[
                ("PATH", &path),
                ("AGENTLAW_TEST_REAL_GIT", &real_git),
                ("AGENTLAW_TEST_GATE_GIT", Path::new("1")),
            ],
        );
        return;
    };

    let mut requests = ProjectRequests::open(&root, "memory store");
    let project = requests.create(
        &project_folder(&root, "previously connected"),
        "Existing project",
    );
    let catalog = requests.catalog();
    let before = requests.associations();
    let count_creations = || {
        requests
            .database()
            .query_row("SELECT count(*) FROM project_creations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let creation_count = count_creations();
    let mut worker_requests = ProjectRequests {
        runtime: Fixture(requests.runtime.0.clone()),
    };
    let target = root.join("linked work");
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            worker_requests.connect(
                &target,
                "create",
                json!({"project_name":"Concurrent project"}),
            )
        });
        let mut concurrent = ProjectRequests {
            runtime: Fixture(requests.runtime.0.clone()),
        };
        let mut connected_folders = Vec::new();
        for attempt in 1..=3 {
            let ready = root.join(format!("ready-{attempt}"));
            let until = std::time::Instant::now() + Duration::from_secs(8);
            while !ready.exists() {
                assert!(
                    !worker.is_finished(),
                    "Create completed before concurrent connection {attempt}"
                );
                assert!(
                    std::time::Instant::now() < until,
                    "Create did not reach preparation {attempt}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let folder = project_folder(&root, &format!("parallel folder {attempt}"));
            let response = concurrent
                .connect(&folder, "connect", json!({"project_id":project}))
                .unwrap();
            assert_connection(&response, &folder, &project);
            connected_folders.push(folder);
            std::fs::write(root.join(format!("continue-{attempt}")), "").unwrap();
        }

        let error = worker.join().unwrap().unwrap_err();
        assert_eq!(error.code, "project_associations_changed", "{error}");
        assert!(error.retryable, "{error:?}");
        assert_eq!(
            error.next_action.as_deref(),
            Some("Repeat the original project connection request.")
        );
        assert_eq!(requests.catalog(), catalog);
        assert_eq!(count_creations(), creation_count);
        let after = requests.associations();
        assert_eq!(after.len(), before.len() + connected_folders.len());
        assert!(before.iter().all(|row| after.contains(row)));
        for folder in connected_folders {
            assert_connection(&concurrent.discover(&folder).unwrap(), &folder, &project);
        }
    });
}

// WT-47
#[test]
fn fr_03_7_older_git_returns_candidates_for_linked_worktree() {
    let Some(root) = isolated_project_root() else {
        let trees = LinkedProject::new();
        let (path, real_git) = project_git_shim(trees.dir.path());
        in_project_test_process(
            "fr_03_7_older_git_returns_candidates_for_linked_worktree",
            trees.dir.path(),
            &[
                ("PATH", &path),
                ("AGENTLAW_TEST_REAL_GIT", &real_git),
                ("AGENTLAW_TEST_OLD_GIT", Path::new("1")),
            ],
        );
        return;
    };
    let mut requests = ProjectRequests::open(&root, "memory store");
    let name = "Registered main project";
    let project = requests.create(&root.join("main project"), name);
    let before = requests.state();
    let outcome = requests
        .connect(
            &root.join("linked work"),
            "discover",
            json!({"clues":{"name":name}}),
        )
        .unwrap();
    assert_eq!(outcome["code"], "project_connection_required", "{outcome}");
    assert!(outcome.get("project_connection").is_none(), "{outcome}");
    let candidates = outcome["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{outcome}");
    assert_eq!(candidates[0]["project_id"], project);
    assert_eq!(requests.state(), before);
}

// WT-49
#[cfg(any(unix, windows))]
#[test]
fn fr_03_7_access_denied_uses_canonical_association_for_submitted_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let mut requests = ProjectRequests::open(dir.path(), "memory store");
    let folder = project_folder(dir.path(), "restricted project");
    let canonical = std::fs::canonicalize(&folder).unwrap();
    let mut submitted = folder.clone().into_os_string();
    submitted.push(std::path::MAIN_SEPARATOR_STR);
    let submitted = PathBuf::from(submitted);
    assert_ne!(submitted.as_os_str(), canonical.as_os_str());

    let project = requests.create(&submitted, "Application");
    let before = requests.associations();
    let [(stored_path, stored_project)] = before.as_slice() else {
        panic!("Expected a single association, got {before:?}");
    };
    let stored_key = stored_path.as_str();
    let canonical_key = canonical.to_str().unwrap();
    assert_eq!(stored_project, project.as_str().unwrap());
    assert_ne!(stored_key, submitted.to_str().unwrap());
    // Both Windows spellings can name a canonical path on the local drive.
    #[cfg(windows)]
    let (stored_key, canonical_key) = (
        stored_key.strip_prefix(r"\\?\").unwrap_or(stored_key),
        canonical_key.strip_prefix(r"\\?\").unwrap_or(canonical_key),
    );
    assert_eq!(stored_key, canonical_key);
    let other_folder = project_folder(dir.path(), "other project");
    let selected = requests.create(&other_folder, "Other project");
    assert_ne!(project, selected);
    let before_reconnect = requests.associations();
    assert_eq!(before_reconnect.len(), 2);
    assert!(before_reconnect.contains(&(stored_path.clone(), stored_project.clone())));

    {
        let _denial = DirectoryListingDenial::apply(&folder);
        match std::fs::read_dir(&folder) {
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
            Ok(_) => {
                eprintln!("WT-49 requires an account for which directory listing can be denied");
                return;
            }
        }
        match std::fs::canonicalize(&submitted) {
            Ok(path) => assert_eq!(path, canonical),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("WT-49 requires path canonicalization to succeed when listing is denied");
                return;
            }
            Err(error) => panic!("Cannot canonicalize the submitted directory: {error}"),
        }
        assert_connection(
            &requests.discover(&submitted).unwrap(),
            &submitted,
            &project,
        );
        assert_eq!(requests.associations(), before_reconnect);
        let reconnected = requests
            .connect(&submitted, "connect", json!({"project_id":selected}))
            .unwrap();
        assert_connection(&reconnected, &submitted, &selected);
    }
    assert!(
        std::fs::read_dir(&folder).is_ok(),
        "Listing permission should be restored"
    );
    for path in [&submitted, &canonical] {
        assert_connection(&requests.discover(path).unwrap(), path, &selected);
    }
    let mut expected = before_reconnect;
    expected
        .iter_mut()
        .find(|row| row.0 == *stored_path)
        .unwrap()
        .1 = selected.as_str().unwrap().to_owned();
    assert_eq!(requests.associations(), expected);
}
