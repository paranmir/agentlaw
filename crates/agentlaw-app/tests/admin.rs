#[path = "../../../tests/support/owned_process.rs"]
mod owned_process;
#[path = "../../../tests/support/runtime_cleanup.rs"]
mod runtime_cleanup;

use owned_process::OwnedProcess;
use runtime_cleanup::RuntimeCleanup;
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

struct Mcp {
    _child: OwnedProcess,
    input: std::process::ChildStdin,
    replies: std::sync::mpsc::Receiver<serde_json::Value>,
}
impl Mcp {
    fn start(state: &Path) -> Self {
        use std::io::BufRead;
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentlaw"))
            .env("AGENTLAW_HOME", state)
            .args(["mcp", "serve", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let child = OwnedProcess::frontend(child);
        let (tx, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str(&line) {
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut result = Self {
            _child: child,
            input,
            replies,
        };
        result.send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
        assert!(result.reply().get("result").is_some());
        result.send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        result
    }
    fn send(&mut self, value: serde_json::Value) {
        use std::io::Write;
        writeln!(self.input, "{value}").unwrap();
        self.input.flush().unwrap();
    }
    fn reply(&self) -> serde_json::Value {
        self.replies
            .recv_timeout(Duration::from_secs(60))
            .expect("MCP reply")
    }
    fn call(&mut self, id: u64, args: serde_json::Value) -> serde_json::Value {
        self.send(serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"agentlaw","arguments":args}}));
        self.reply()
    }
}

fn command(state: &Path, args: &[&str]) -> (std::process::ExitStatus, Vec<u8>, Vec<u8>) {
    command_with_input(state, args, None)
}

fn command_with_input(
    state: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> (std::process::ExitStatus, Vec<u8>, Vec<u8>) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentlaw"))
        .env("AGENTLAW_HOME", state)
        .env_remove("AGENTLAW_ONNX_MODEL")
        .env_remove("AGENTLAW_TOKENIZER")
        .env_remove("AGENTLAW_ORT_LIBRARY")
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).unwrap();
    }
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut child = OwnedProcess::frontend(child);
    let stdout = std::thread::spawn(move || {
        let mut b = Vec::new();
        out.read_to_end(&mut b).unwrap();
        b
    });
    let stderr = std::thread::spawn(move || {
        let mut b = Vec::new();
        err.read_to_end(&mut b).unwrap();
        b
    });
    let deadline = Instant::now() + Duration::from_secs(180);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "CLI timed out");
        std::thread::sleep(Duration::from_millis(5));
    };
    (status, stdout.join().unwrap(), stderr.join().unwrap())
}

#[test]
fn disconnect_after_admin_body_helper() {
    use agentlaw_runtime::{protocol::*, transport};
    use std::net::TcpListener;
    let Some(state) = std::env::var_os("AGENTLAW_ADMIN_FIXTURE_STATE") else {
        return;
    };
    let state = std::path::PathBuf::from(state);
    let _lock = agentlaw_runtime::installation::owner::OwnerLock::try_acquire(&state)
        .unwrap()
        .unwrap();
    let control = TcpListener::bind("127.0.0.1:0").unwrap();
    let data = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = agentlaw_app::config::load(&state).unwrap().unwrap();
    let key =
        agentlaw_storage::binding_identity(&config.memory_store_path, &config.runtime_root(&state))
            .unwrap();
    let binding = BindingRef::new(&key, &config.user_id);
    let build =
        agentlaw_runtime::installation::build_identity(Path::new(env!("CARGO_BIN_EXE_agentlaw")))
            .unwrap();
    transport::write_endpoint(
        &state,
        &transport::Endpoint {
            protocol: PROTOCOL_VERSION,
            installation_build: build,
            control: control.local_addr().unwrap(),
            data: data.local_addr().unwrap(),
            secret: "a".repeat(64),
            pid: std::process::id(),
        },
    )
    .unwrap();
    std::thread::spawn(move || {
        for stream in control.incoming() {
            let Ok(mut stream) = stream else { break };
            if transport::receive::<Hello>(&mut stream, MAX_CONTROL_FRAME_BYTES).is_err() {
                continue;
            }
            if transport::send(&mut stream, &HelloReply::Accepted, MAX_CONTROL_REPLY_BYTES).is_err()
            {
                continue;
            }
            let reply =
                match transport::receive::<ControlRequest>(&mut stream, MAX_CONTROL_FRAME_BYTES) {
                    Ok(ControlRequest::Lease { .. }) => ControlReply::LeaseRenewed,
                    Ok(ControlRequest::ResolveBinding) => ControlReply::Binding(binding),
                    _ => continue,
                };
            let _ = transport::send(&mut stream, &reply, MAX_CONTROL_REPLY_BYTES);
        }
    });
    data.set_nonblocking(true).unwrap();
    std::fs::write(state.join("helper-ready"), b"ready").unwrap();
    let archive_project = std::env::var("AGENTLAW_ADMIN_FIXTURE_ARCHIVE_PROJECT").ok();
    let mut count = 0;
    while !state.join("helper-stop").exists() {
        let (mut stream, _) = match data.accept() {
            Ok(value) => value,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) => panic!("accept: {e}"),
        };
        // Accepted sockets inherit the listener's non-blocking mode on Windows.
        stream.set_nonblocking(false).unwrap();
        let _: Hello = transport::receive(&mut stream, MAX_CONTROL_FRAME_BYTES).unwrap();
        transport::send(&mut stream, &HelloReply::Accepted, MAX_CONTROL_REPLY_BYTES).unwrap();
        let header: CallHeader = transport::receive(&mut stream, MAX_CONTROL_FRAME_BYTES).unwrap();
        assert_eq!(header.kind, RequestKind::Admin);
        assert_eq!(header.target, CallTarget::Store(binding));
        transport::send(
            &mut stream,
            &DataFrame::Proceed { id: header.id },
            MAX_CONTROL_REPLY_BYTES,
        )
        .unwrap();
        let mut body = vec![0; header.body_len as usize];
        stream.read_exact(&mut body).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if let Some(project_id) = &archive_project {
            assert!(
                body.to_string().contains(&format!("\"{project_id}\"")),
                "{body}"
            );
        } else {
            assert_eq!(body, serde_json::json!({"admin_command":{"repair":{}}}));
        }
        count += 1;
        std::fs::write(state.join("received-bodies"), count.to_string()).unwrap();
        drop(stream);
    }
}

#[test]
fn repair_does_not_resend_after_admin_body_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let cleanup = RuntimeCleanup(state.clone());
    let source = dir.path().join("source");
    let (status, out, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    cleanup.shutdown();
    let helper = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "disconnect_after_admin_body_helper",
            "--nocapture",
        ])
        .env("AGENTLAW_ADMIN_FIXTURE_STATE", &state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut helper = OwnedProcess::new(helper);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !state.join("helper-ready").exists() {
        assert!(helper.is_running(), "helper exited");
        assert!(Instant::now() < deadline, "helper did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (status, out, err) = command(&state, &["repair"]);
    assert!(!status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&out).unwrap_or_else(|_| serde_json::from_slice(&err).unwrap());
    assert_eq!(value["code"], "execution_outcome_unknown", "{value}");
    assert_eq!(
        std::fs::read_to_string(state.join("received-bodies")).unwrap(),
        "1"
    );
    std::fs::write(state.join("helper-stop"), b"stop").unwrap();
    assert!(helper.wait().unwrap().success());
}

#[test]
fn procedure_list_writes_new_output_and_preserves_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let _cleanup = RuntimeCleanup(state.clone());
    let source = dir.path().join("source");
    let (status, out, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let output = dir.path().join("inventory.jsonl");
    let (status, out, err) = command(
        &state,
        &[
            "learned-procedure",
            "list",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result["complete"], true);
    assert_eq!(result["procedure_count"], 0);
    assert_eq!(Path::new(result["output"].as_str().unwrap()), output);
    let original = std::fs::read(&output).unwrap();
    let (status, _, _) = command(
        &state,
        &[
            "learned-procedure",
            "list",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(!status.success());
    assert_eq!(std::fs::read(&output).unwrap(), original);
    let inside = source.join("inventory.jsonl");
    let (status, _, _) = command(
        &state,
        &[
            "learned-procedure",
            "list",
            "--output",
            inside.to_str().unwrap(),
        ],
    );
    assert!(!status.success());
    assert!(!inside.exists());
    let missing = dir.path().join("missing").join("inventory.jsonl");
    let (status, _, _) = command(
        &state,
        &[
            "learned-procedure",
            "list",
            "--output",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!status.success());
    assert!(!missing.exists());
    let blocked_parent = dir.path().join("not-a-directory");
    std::fs::write(&blocked_parent, b"preserve").unwrap();
    let blocked = blocked_parent.join("output.jsonl");
    let before: std::collections::BTreeSet<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    for args in [
        vec![
            "learned-procedure",
            "list",
            "--output",
            blocked.to_str().unwrap(),
        ],
        vec![
            "learned-procedure",
            "search",
            "--query",
            "fixture",
            "--output",
            blocked.to_str().unwrap(),
        ],
    ] {
        let (status, _, _) = command(&state, &args);
        assert!(!status.success());
        assert_eq!(std::fs::read(&blocked_parent).unwrap(), b"preserve");
    }
    let after: std::collections::BTreeSet<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
}

fn call(state: &Path, input: serde_json::Value) -> serde_json::Value {
    let input = input.to_string();
    let (status, out, err) =
        command_with_input(state, &["call", "--json", "-"], Some(input.as_bytes()));
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn runtime_authored_procedure_is_found_by_management_search() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let _cleanup = RuntimeCleanup(state.clone());
    let source = dir.path().join("source");
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let memory = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":"Migration fixture requires verification.","evidence":"Observed migration.","applies_to":["user"]}]}}),
    );
    let evidence = memory["results"][0]["memory_ref"]["memory_id"].clone();
    assert!(evidence.is_string(), "{memory}");
    let prepared = call(
        &state,
        json!({"action":"remember_this","remember_this":{"procedure":{"operation":"create","evidence_memory_ids":[evidence]}}}),
    );
    let authored = call(
        &state,
        json!({"action":"remember_this","remember_this":{"authoring_ref":prepared["authoring_ref"],"procedure":{"operation":"create","evidence_memory_ids":[evidence],"applies_to":["user"],"name":"Verify migration fixture","use_when":"Before migration","instructions":"Run checks.","evidence":"Observed migration."}}}),
    );
    let id = authored["procedure_ref"]["procedure_id"].as_str().unwrap();
    let (status, list_out, list_err) = command(&state, &["learned-procedure", "list"]);
    assert!(status.success(), "{}", String::from_utf8_lossy(&list_err));
    let list_text = String::from_utf8(list_out).unwrap();
    assert!(list_text
        .lines()
        .any(|line| serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|row| row["procedure_id"] == id)));
    for format in ["jsonl", "table"] {
        let (status, out, err) = command(
            &state,
            &[
                "learned-procedure",
                "search",
                "--query",
                "migration fixture",
                "--scope",
                "user",
                "--format",
                format,
            ],
        );
        assert!(status.success(), "{}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8_lossy(&err).contains("matched procedure IDs"));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(id), "{text}");
        assert!(text.contains("Verify migration fixture"), "{text}");
        if format == "table" {
            assert!(text.contains("PROCEDURE ID"), "{text}");
        }
    }
    let output = dir.path().join("search.jsonl");
    let (status, out, err) = command(
        &state,
        &[
            "learned-procedure",
            "search",
            "--query",
            "migration fixture",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(Path::new(result["output"].as_str().unwrap()), output);
    assert!(result["matched"].as_u64().unwrap() >= 1);
    assert!(result["shown"].as_u64().unwrap() >= 1);
    assert_eq!(result["complete"], true);
    assert!(std::fs::read_to_string(output).unwrap().contains(id));
}

#[test]
fn competing_procedure_heads_are_listed_and_searched() {
    use agentlaw_storage::{CurrentUnit, Head, Mutation, Store, UnitState};
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    cleanup.shutdown();
    assert!(!agentlaw_runtime::installation::owner::owner_alive(&state).unwrap());
    let config = agentlaw_app::config::load(&state).unwrap().unwrap();
    let local = config.runtime_root(&state);
    let id = uuid::Uuid::new_v4().to_string();
    let heads = ["Competing glacier alpha", "Competing glacier beta"].into_iter().map(|name| Head {
        metadata: json!({"change_id":uuid::Uuid::new_v4().to_string(),"applicability":{"scope":"user"},"origin":{"machine_id":uuid::Uuid::new_v4().to_string()},"recorded_at_ms":0,"name":name,"use_when":"glacier fixture","evidence_memory_ids":[]}),
        body: "Review the relevant procedure.".into(),
    }).collect();
    {
        let store = Store::open_with_coordination(
            &source,
            local.join("canonical"),
            agentlaw_runtime::installation::config::coordination_root(&state),
        )
        .unwrap();
        store
            .publish(
                &uuid::Uuid::new_v4().to_string(),
                vec![Mutation {
                    unit: CurrentUnit {
                        entity_type: "learned_procedure".into(),
                        entity_id: id.clone(),
                        state: UnitState::Live { heads },
                    },
                    expected_versions: vec![],
                    evidence: "Imported concurrent procedure revisions".into(),
                }],
            )
            .unwrap();
    }
    let (status, out, err) = command(&state, &["learned-procedure", "list"]);
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let out = String::from_utf8(out).unwrap();
    let err = String::from_utf8(err).unwrap();
    assert!(out.contains(&id));
    assert!(out.contains("Competing glacier alpha"));
    assert!(out.contains("Competing glacier beta"));
    assert!(err.contains("competing current heads"), "{err}");
    let (status, out, err) = command(
        &state,
        &["learned-procedure", "search", "--query", "glacier"],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains(&id));
    assert!(out.contains("Competing glacier alpha"));
    assert!(out.contains("Competing glacier beta"));
}

#[test]
fn procedure_search_filters_project_and_machine_scopes() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let _cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let project_path = dir.path().join("project");
    std::fs::create_dir(&project_path).unwrap();
    let project = call(
        &state,
        json!({"action":"connect_project_memory","connect_project_memory":{"intent":"create","project_path":project_path,"project_name":"Filter fixture"}}),
    );
    let project_id = project["project_connection"]["project_id"]
        .as_str()
        .unwrap();
    let (status, machine_out, _) = command(&state, &["machine", "inspect"]);
    assert!(status.success());
    let machine: serde_json::Value = serde_json::from_slice(&machine_out).unwrap();
    let machine_id = machine["machine_id"].as_str().unwrap();
    let evidence_result = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":"Orchid filter evidence.","evidence":"Observed fixture.","applies_to":["user"]}]}}),
    );
    let evidence = evidence_result["results"][0]["memory_ref"]["memory_id"].clone();
    for (scope, name) in [
        ("project", "Orchid project procedure"),
        ("machine", "Orchid machine procedure"),
    ] {
        let prepared = call(
            &state,
            json!({"action":"remember_this","remember_this":{"project_path":project_path,"procedure":{"operation":"create","evidence_memory_ids":[evidence]}}}),
        );
        let written = call(
            &state,
            json!({"action":"remember_this","remember_this":{"project_path":project_path,"authoring_ref":prepared["authoring_ref"],"procedure":{"operation":"create","evidence_memory_ids":[evidence],"applies_to":[scope],"name":name,"use_when":"Orchid filtering","instructions":"Verify selected scope.","evidence":"Observed fixture."}}}),
        );
        assert_eq!(written["status"], "remembered", "{written}");
    }
    let (status, out, err) = command(
        &state,
        &[
            "learned-procedure",
            "search",
            "--query",
            "orchid",
            "--scope",
            "project",
            "--project",
            project_id,
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Orchid project procedure"));
    assert!(!text.contains("Orchid machine procedure"));
    let (status, out, err) = command(
        &state,
        &[
            "learned-procedure",
            "search",
            "--query",
            "orchid",
            "--scope",
            "machine",
            "--machine",
            machine_id,
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Orchid machine procedure"));
    assert!(!text.contains("Orchid project procedure"));
}

fn source_bytes(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut result = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                result.insert(
                    entry.path().strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    result
}

#[test]
fn history_export_preserves_output_and_source_on_rejected_paths() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let _cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let memory = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":"History export fixture.","evidence":"Observed fixture.","applies_to":["user"]}]}}),
    );
    let id = memory["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap();
    let output = dir.path().join("history.jsonl");
    let (status, out, err) = command(
        &state,
        &[
            "history",
            "export",
            "--memory-id",
            id,
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let receipt: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(Path::new(receipt["output"].as_str().unwrap()), output);
    assert_eq!(receipt["change_count"], 1);
    assert_eq!(receipt["complete"], true);
    assert_eq!(receipt["schema_version"], 1);
    let bytes = std::fs::read(&output).unwrap();
    let rows: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows[0].as_object().unwrap().len(), 7);
    assert_eq!(rows[0]["record_type"], "manifest");
    assert_eq!(rows[1]["record_type"], "change");
    assert!(rows[1].get("delta_base_id").is_none());
    let original = source_bytes(&source);
    let entries_before: std::collections::BTreeSet<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let (status, _, _) = command(
        &state,
        &[
            "history",
            "export",
            "--memory-id",
            id,
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(!status.success());
    assert_eq!(std::fs::read(&output).unwrap(), bytes);
    let inside = source.join("history.jsonl");
    let (status, _, _) = command(
        &state,
        &[
            "history",
            "export",
            "--memory-id",
            id,
            "--output",
            inside.to_str().unwrap(),
        ],
    );
    assert!(!status.success());
    assert!(!inside.exists());
    assert_eq!(source_bytes(&source), original);
    let entries_after: std::collections::BTreeSet<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries_before, entries_after);
    #[cfg(any(unix, windows))]
    {
        let alias = dir.path().join("source-alias");
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(&source, &alias);
        #[cfg(windows)]
        let link = std::os::windows::fs::symlink_dir(&source, &alias);
        match link {
            Ok(()) => {
                let path = alias.join("history.jsonl");
                let (status, _, _) = command(
                    &state,
                    &[
                        "history",
                        "export",
                        "--memory-id",
                        id,
                        "--output",
                        path.to_str().unwrap(),
                    ],
                );
                assert!(!status.success());
                assert!(!path.exists());
                assert_eq!(source_bytes(&source), original);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(1314) =>
            {
                eprintln!("Skipping link test: {e}")
            }
            Err(e) => panic!("cannot create alias: {e}"),
        }
    }
}

#[test]
fn continuity_includes_mcp_save_and_reuses_unchanged_commit() {
    use serde_json::json;
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let _cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    // continuity save commits into the memory repository; the user owns its
    // initialization and author identity, as in the git_ops fixtures.
    for args in [
        vec!["init", "--initial-branch=main"],
        vec!["config", "user.name", "Agentlaw Test"],
        vec!["config", "user.email", "test@example.invalid"],
    ] {
        let git = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            git.status.success(),
            "{}",
            String::from_utf8_lossy(&git.stderr)
        );
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentlaw"))
        .env("AGENTLAW_HOME", &state)
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    let _mcp = OwnedProcess::frontend(child);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        while output.read_line(&mut line).unwrap() != 0 {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                if tx.send(value).is_err() {
                    break;
                }
            }
            line.clear();
        }
    });
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).unwrap();
    assert!(rx
        .recv_timeout(Duration::from_secs(30))
        .unwrap()
        .get("result")
        .is_some());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    let text = "Continuity saves this MCP observation.";
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agentlaw","arguments":{"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Observed fixture.","applies_to":["user"]}]}}}})).unwrap();
    input.flush().unwrap();
    let saved = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(saved["result"]["isError"], false, "{saved}");
    let (status, out, err) = command(&state, &["continuity", "save"]);
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let commit = receipt["commit_oid"].as_str().unwrap();
    let git = Command::new("git")
        .args(["-C", source.to_str().unwrap(), "grep", "-F", text, commit])
        .output()
        .unwrap();
    assert!(
        git.status.success(),
        "{}",
        String::from_utf8_lossy(&git.stderr)
    );
    let (status, out, err) = command(&state, &["continuity", "save"]);
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let next: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(next["commit_oid"], commit);
}

#[test]
fn repair_starts_runtime_for_corrupted_source_and_preserves_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    cleanup.shutdown();
    assert!(!agentlaw_runtime::installation::owner::owner_alive(&state).unwrap());
    let format = source.join("format.md");
    std::fs::write(&format, b"corrupted source bytes").unwrap();
    let before = source_bytes(&source);
    let (status, out, err) = command(&state, &["repair"]);
    assert!(!status.success());
    let result: serde_json::Value =
        serde_json::from_slice(&out).unwrap_or_else(|_| serde_json::from_slice(&err).unwrap());
    assert_eq!(result["code"], "source_corrupt", "{result}");
    assert!(agentlaw_runtime::installation::owner::owner_alive(&state).unwrap());
    let endpoint = agentlaw_runtime::transport::read_endpoint(&state).unwrap();
    assert_ne!(endpoint.pid, std::process::id());
    assert_eq!(source_bytes(&source), before);
}

#[test]
fn repair_replaces_damaged_active_projection_and_preserves_source_and_pending() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let text = "Index repair fixture retains this unique memory.";
    let saved = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Observed fixture.","applies_to":["user"]}]}}),
    );
    let id = saved["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap();
    let pending = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Unresolved duplicate fixture.","applies_to":["user"]}]}}),
    );
    assert_eq!(pending["status"], "resolution_required", "{pending}");
    let pending_ref = pending["pending_batch_ref"].clone();
    let inspect = || {
        call(
            &state,
            json!({"action":"remember_this","remember_this":{"pending_action":"inspect","pending_batch_ref":pending_ref}}),
        )
    };
    let pending_before = inspect();
    let history = |name: &str| {
        let path = dir.path().join(name);
        let (status, out, err) = command(
            &state,
            &[
                "history",
                "export",
                "--memory-id",
                id,
                "--output",
                path.to_str().unwrap(),
            ],
        );
        assert!(
            status.success(),
            "{} {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        let mut rows: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        rows[0].as_object_mut().unwrap().remove("exported_at");
        rows
    };
    let history_before = history("before-history.jsonl");
    let source_before = source_bytes(&source);
    cleanup.shutdown();
    assert!(!agentlaw_runtime::installation::owner::owner_alive(&state).unwrap());
    let config = agentlaw_app::config::load(&state).unwrap().unwrap();
    let local = config.runtime_root(&state);
    let projection = || -> serde_json::Value {
        let db = rusqlite::Connection::open_with_flags(
            local.join("control.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let value: String = db
            .query_row(
                "SELECT value FROM settings WHERE key='active_projection'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&value).unwrap()
    };
    let old = projection();
    let old_path = std::path::PathBuf::from(old["exact_file"].as_str().unwrap());
    std::fs::write(&old_path, b"corrupt exact projection").unwrap();
    let (status, out, err) = command(&state, &["repair"]);
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result["original_memory_preserved"], true);
    assert_eq!(result["derived"]["lexical_complete"], true);
    assert_eq!(result["derived"]["semantic_complete"], false);
    let new = projection();
    assert_ne!(new["id"], old["id"]);
    let db = rusqlite::Connection::open_with_flags(
        new["exact_file"].as_str().unwrap(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM exact_units WHERE id=?1)",
            [id],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    let recalled = call(
        &state,
        json!({"action":"recall","recall":{"memory_ids":[id]}}),
    );
    assert_eq!(
        recalled["memories"][0]["current_heads"][0]["what_to_remember"],
        text
    );
    assert_eq!(source_bytes(&source), source_before);
    assert_eq!(inspect()["proposals"], pending_before["proposals"]);
    assert_eq!(history("after-history.jsonl"), history_before);
}

#[test]
fn repair_recovers_damaged_journal_in_running_runtime() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let text = "Journal recovery preserves this decision.";
    let saved = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Observed fixture.","applies_to":["user"]}]}}),
    );
    let id = saved["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap();
    let pending = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Pending duplicate fixture.","applies_to":["user"]}]}}),
    );
    assert_eq!(pending["status"], "resolution_required", "{pending}");
    let pending_ref = pending["pending_batch_ref"].clone();
    let pending_before = call(
        &state,
        json!({"action":"remember_this","remember_this":{"pending_action":"inspect","pending_batch_ref":pending_ref}}),
    );
    let original = source_bytes(&source);
    cleanup.shutdown();
    assert!(!agentlaw_runtime::installation::owner::owner_alive(&state).unwrap());
    let config = agentlaw_app::config::load(&state).unwrap().unwrap();
    let canonical = config.runtime_root(&state).join("canonical");
    {
        let journal = rusqlite::Connection::open_with_flags(
            canonical.join("journal.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut statement = journal
            .prepare("SELECT operation_id, sequence FROM publications ORDER BY sequence")
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .unwrap();
        let records: Vec<_> = rows.map(Result::unwrap).collect();
        assert!(!records.is_empty(), "missing publication receipts");
        for (index, (operation, sequence)) in records.iter().enumerate() {
            let bytes: [u8; 8] = sequence.as_slice().try_into().unwrap();
            assert_eq!(
                u64::from_be_bytes(bytes),
                index as u64 + 1,
                "nonconsecutive publications"
            );
            assert!(
                canonical
                    .join("recovery")
                    .join(operation)
                    .join("published")
                    .is_file(),
                "missing durable receipt"
            );
        }
    }
    std::fs::write(
        canonical.join("journal.sqlite"),
        b"damaged original sqlite bytes",
    )
    .unwrap();
    let mut mcp = Mcp::start(&state);
    let failed = mcp.call(2, json!({"action":"recall","recall":{"memory_ids":[id]}}));
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let endpoint = agentlaw_runtime::transport::read_endpoint(&state).unwrap();
    let (status, out, err) = command(&state, &["repair"]);
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let repaired: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(repaired["original_memory_preserved"], true);
    assert_eq!(
        agentlaw_runtime::transport::read_endpoint(&state)
            .unwrap()
            .pid,
        endpoint.pid
    );
    let recalled = mcp.call(3, json!({"action":"recall","recall":{"memory_ids":[id]}}));
    assert_eq!(recalled["result"]["isError"], false, "{recalled}");
    assert_eq!(
        recalled["result"]["structuredContent"]["memories"][0]["current_heads"][0]
            ["what_to_remember"],
        text
    );
    let inspected = mcp.call(4, json!({"action":"remember_this","remember_this":{"pending_action":"inspect","pending_batch_ref":pending_ref}}));
    assert_eq!(
        inspected["result"]["structuredContent"]["proposals"],
        pending_before["proposals"]
    );
    assert_eq!(source_bytes(&source), original);
}

#[test]
fn repair_completes_while_mcp_recalls_preserve_memory_and_pending() {
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let source = dir.path().join("source");
    let _cleanup = RuntimeCleanup(state.clone());
    let (status, _, err) = command(
        &state,
        &[
            "store",
            "create",
            "--path",
            source.to_str().unwrap(),
            "--confirm-create",
        ],
    );
    assert!(status.success(), "{}", String::from_utf8_lossy(&err));
    let text = "Concurrent recall preserves this observation.";
    let saved = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Observed fixture.","applies_to":["user"]}]}}),
    );
    let id = saved["results"][0]["memory_ref"]["memory_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pending = call(
        &state,
        json!({"action":"remember_this","remember_this":{"memories":[{"operation":"create","what_to_remember":text,"evidence":"Pending duplicate fixture.","applies_to":["user"]}]}}),
    );
    assert_eq!(pending["status"], "resolution_required", "{pending}");
    let pending_ref = pending["pending_batch_ref"].clone();
    let pending_before = call(
        &state,
        json!({"action":"remember_this","remember_this":{"pending_action":"inspect","pending_batch_ref":pending_ref}}),
    );
    let source_before = source_bytes(&source);
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let stop = stop.clone();
        let id = id.clone();
        let state = state.clone();
        std::thread::spawn(move || {
            let mut mcp = Mcp::start(&state);
            let mut sequence = 2;
            while !stop.load(Ordering::Acquire) {
                let response = mcp.call(
                    sequence,
                    json!({"action":"recall","recall":{"memory_ids":[id]}}),
                );
                if tx.send(response).is_err() {
                    break;
                }
                sequence += 1;
            }
        })
    };
    let check = |response: serde_json::Value| {
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["memories"][0]["current_heads"][0]
                ["what_to_remember"],
            text,
            "{response}"
        );
    };
    check(
        rx.recv_timeout(Duration::from_secs(60))
            .expect("first recall"),
    );
    let (repair_tx, repair_rx) = mpsc::channel();
    let repair = {
        let state = state.clone();
        std::thread::spawn(move || {
            repair_tx.send(command(&state, &["repair"])).unwrap();
        })
    };
    let mut observed = 0;
    let deadline = Instant::now() + Duration::from_secs(180);
    let (status, out, err) = loop {
        while let Ok(response) = rx.try_recv() {
            check(response);
            observed += 1;
        }
        if let Ok(result) = repair_rx.try_recv() {
            break result;
        }
        assert!(Instant::now() < deadline, "repair timed out");
        std::thread::sleep(Duration::from_millis(5));
    };
    stop.store(true, Ordering::Release);
    worker.join().unwrap();
    for response in rx.try_iter() {
        check(response);
        observed += 1;
    }
    repair.join().unwrap();
    assert!(observed > 0, "no recall was observed during repair");
    assert!(
        status.success(),
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result["status"], "repaired");
    assert_eq!(result["original_memory_preserved"], true);
    assert_eq!(result["retained_proposals_preserved"], true);
    assert_eq!(source_bytes(&source), source_before);
    let pending_after = call(
        &state,
        json!({"action":"remember_this","remember_this":{"pending_action":"inspect","pending_batch_ref":pending_ref}}),
    );
    assert_eq!(pending_after["proposals"], pending_before["proposals"]);
}

mod project_management {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf, process::ExitStatus};

    struct Installation {
        runtime: RuntimeCleanup,
        root: tempfile::TempDir,
        state: PathBuf,
        store: PathBuf,
    }

    impl Installation {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let state = root.path().join("state");
            let store = root.path().join("store");
            let runtime = RuntimeCleanup(state.clone());
            let installation = Self {
                runtime,
                root,
                state,
                store,
            };
            installation.cli(&[
                "store",
                "create",
                "--path",
                store_path(&installation.store),
                "--confirm-create",
            ]);
            installation
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.root.path().join(name);
            fs::create_dir(&folder).unwrap();
            folder
        }

        fn cli(&self, args: &[&str]) -> Value {
            let (status, out, err) = project_result(&self.state, args);
            assert!(status.success(), "{args:?}: {out}, {err}");
            out
        }

        fn create(&self, path: &Path, name: &str, description: &str) -> String {
            let connection = self.create_connection(path, name, description);
            connection["project_id"].as_str().unwrap().to_owned()
        }

        fn create_connection(&self, path: &Path, name: &str, description: &str) -> Value {
            let result = call(
                &self.state,
                json!({
                    "action":"connect_project_memory",
                    "connect_project_memory":{
                        "intent":"create", "project_path":path, "project_name":name,
                        "project_description":description
                    }
                }),
            );
            let connection = &result["project_connection"];
            assert!(
                connection["project_id"].is_string(),
                "project was not created: {result}"
            );
            connection.clone()
        }

        fn discover(&self, path: &Path) -> Value {
            call(
                &self.state,
                json!({
                    "action":"connect_project_memory",
                    "connect_project_memory":{"intent":"discover", "project_path":path}
                }),
            )
        }

        fn recall(&self, path: &Path, query: &str) -> Value {
            call(
                &self.state,
                json!({
                    "action":"recall",
                    "recall":{"project_path":path,"recall_for":query}
                }),
            )
        }

        fn remember(&self, path: &Path, mut proposal: Value) -> Value {
            proposal["operation"] = json!("create");
            proposal["evidence"] = json!("Observed in the project fixture.");
            proposal["applies_to"] = json!(["project"]);
            call(
                &self.state,
                json!({
                    "action":"remember_this",
                    "remember_this":{"project_path":path,"memories":[proposal]}
                }),
            )
        }

        fn save(&self, path: &Path, proposal: Value) -> String {
            let result = self.remember(path, proposal);
            assert_eq!(result["status"], "remembered", "{result}");
            result["results"][0]["memory_ref"]["memory_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        fn exact_head(&self, id: &str) -> Value {
            let result = call(
                &self.state,
                json!({"action":"recall","recall":{"memory_ids":[id]}}),
            );
            let head = &result["memories"][0]["current_heads"][0];
            assert_eq!(head["memory_ref"]["memory_id"], id, "{result}");
            head.clone()
        }

        fn projects(&self) -> Value {
            let result = self.cli(&["project", "list"]);
            assert!(result["projects"].is_array(), "{result}");
            let mut rows = result["projects"].as_array().unwrap().clone();
            rows.sort_by(|left, right| {
                left["project_id"]
                    .as_str()
                    .cmp(&right["project_id"].as_str())
            });
            json!(rows)
        }

        fn catalog_path(&self, id: &str) -> PathBuf {
            self.store
                .join("catalog/projects")
                .join(&id[..2])
                .join(format!("{id}.md"))
        }

        fn catalog(&self, id: &str) -> Value {
            let framed = fs::read_to_string(self.catalog_path(id)).unwrap();
            let mut lines = framed.splitn(3, '\n');
            assert_eq!(lines.next(), Some("<!-- agentlaw-file-v1 kind=catalog -->"));
            let header = lines.next().unwrap();
            let length: usize = header
                .split_whitespace()
                .find_map(|field| field.strip_prefix("bytes="))
                .unwrap()
                .parse()
                .unwrap();
            serde_json::from_slice(&lines.next().unwrap().as_bytes()[..length]).unwrap()
        }

        fn history(&self, id: &str) -> Vec<Value> {
            let output = tempfile::tempdir_in(self.root.path()).unwrap();
            let path = output.path().join("history.jsonl");
            self.cli(&[
                "history",
                "export",
                "--memory-id",
                id,
                "--output",
                store_path(&path),
            ]);
            let mut records: Vec<Value> = fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            records[0].as_object_mut().unwrap().remove("exported_at");
            records
        }

        fn assert_needs_project(&self, path: &Path, excluded: &[&str]) {
            let result = self.recall(path, "Resume the deployment project");
            assert_eq!(result["code"], "project_connection_required", "{result}");
            assert_eq!(result["status"], "needs_user_input", "{result}");
            let candidates = result["candidates"].as_array().unwrap();
            for id in excluded {
                assert!(
                    candidates
                        .iter()
                        .all(|candidate| candidate["project_id"] != *id),
                    "{result}"
                );
            }
        }
    }

    fn store_path(path: &Path) -> &str {
        path.to_str().expect("UTF-8 fixture path")
    }

    fn project_result(state: &Path, args: &[&str]) -> (ExitStatus, Value, String) {
        let (status, out, err) = command(state, args);
        let stderr = String::from_utf8_lossy(&err).into_owned();
        let value = serde_json::from_slice(&out).unwrap_or_else(|_| {
            panic!(
                "{args:?}: {status}, stdout {}, stderr {stderr}",
                String::from_utf8_lossy(&out)
            )
        });
        (status, value, stderr)
    }

    fn row<'a>(rows: &'a Value, id: &str) -> &'a Value {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["project_id"] == id)
            .unwrap_or_else(|| panic!("missing project {id}: {rows}"))
    }

    fn candidate<'a>(discovered: &'a Value, id: &str) -> &'a Value {
        discovered["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["project_id"] == id)
            .unwrap_or_else(|| panic!("missing discovery candidate {id}: {discovered}"))
    }

    fn write_legacy_catalog(path: &Path, id: &str, mut record: Value) {
        record.as_object_mut().unwrap().remove("state");
        let payload = record.to_string();
        let digest = Sha256::digest(payload.as_bytes());
        fs::write(
            path,
            format!(
                "<!-- agentlaw-file-v1 kind=catalog -->\n\
             <!-- agentlaw-record-v1 type=project key={id} bytes={} sha256={digest:x} -->\n\
             {payload}\n<!-- /agentlaw-record-v1 -->\n<!-- /agentlaw-file-v1 records=1 -->\n",
                payload.len()
            ),
        )
        .unwrap();
    }

    // Git operates only on temporary, test-owned repositories.
    fn fixture_git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git(path: &Path) {
        fixture_git(path, &["init", "--initial-branch=main"]);
        fixture_git(path, &["config", "user.name", "Project Test"]);
        fixture_git(path, &["config", "user.email", "test@example.invalid"]);
    }

    fn worktrees(fixture: &Installation) -> (PathBuf, PathBuf) {
        let main = fixture.folder("main-checkout");
        let linked = fixture.root.path().join("linked-checkout");
        init_git(&main);
        fixture_git(
            &main,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "Create checkout",
            ],
        );
        fixture_git(&main, &["worktree", "add", "--detach", store_path(&linked)]);
        (main, linked)
    }

    #[test]
    fn fr_03_8_pm_01_lists_legacy_same_name_projects_by_id() {
        let fixture = Installation::new();
        assert_eq!(fixture.projects(), json!([]));
        let folder = fixture.folder("checkout");
        let bound = fixture.create(&folder, "Deployment", "Deployment automation");
        let upstream = Installation::new();
        let unbound = upstream.create(
            &upstream.folder("upstream-checkout"),
            "Deployment",
            "Release documentation",
        );
        fixture.save(
            &folder,
            json!({"what_to_remember":"The deployment scheduler uses UTC."}),
        );
        fixture.runtime.shutdown();
        fs::create_dir_all(fixture.catalog_path(&unbound).parent().unwrap()).unwrap();
        write_legacy_catalog(
            &fixture.catalog_path(&unbound),
            &unbound,
            upstream.catalog(&unbound),
        );
        write_legacy_catalog(
            &fixture.catalog_path(&bound),
            &bound,
            fixture.catalog(&bound),
        );
        let before = source_bytes(&fixture.store.join("catalog"));
        let rows = fixture.projects();
        assert_eq!(rows.as_array().unwrap().len(), 2, "{rows}");
        let bound = row(&rows, &bound);
        let unbound = row(&rows, &unbound);
        for project in [bound, unbound] {
            assert_eq!(project["name"], "Deployment");
            assert_eq!(project["state"], "active");
        }
        assert_eq!(bound["description"], "Deployment automation");
        assert_eq!(bound["memory_count"], 1);
        let paths = bound["paths"].as_array().unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(
            fs::canonicalize(paths[0].as_str().unwrap()).unwrap(),
            fs::canonicalize(folder).unwrap()
        );
        assert_eq!(unbound["description"], "Release documentation");
        assert_eq!(unbound["paths"], json!([]));
        assert_eq!(unbound["memory_count"], 0);
        assert_eq!(source_bytes(&fixture.store.join("catalog")), before);
    }

    #[test]
    fn fr_03_9_pm_02_updates_only_supplied_fields_and_reuses_unchanged_revision() {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let unbound = fixture.folder("unbound");
        let id = fixture.create(&folder, "Warehouse", "Stock group");
        let memory = fixture.save(
            &folder,
            json!({"what_to_remember":"Record pallets before dispatch."}),
        );
        let head = fixture.exact_head(&memory);
        let paths = row(&fixture.projects(), &id)["paths"].clone();
        let mut revision = fixture.catalog(&id)["catalog_revision"].clone();
        assert!(revision.is_string());
        for (option, value, name, description) in [
            (
                "--name",
                "Distribution",
                "Distribution",
                json!("Stock group"),
            ),
            (
                "--description",
                "Dispatch group",
                "Distribution",
                json!("Dispatch group"),
            ),
            ("--description", "", "Distribution", Value::Null),
        ] {
            let args = ["project", "update", &id, option, value];
            let updated = fixture.cli(&args);
            assert_eq!(updated["status"], "updated");
            assert_eq!(updated["project_id"], id);
            let rows = fixture.projects();
            let project = row(&rows, &id);
            assert_eq!(project["name"], name);
            assert_eq!(project["description"], description);
            assert_eq!(project["paths"], paths);
            assert_eq!(project["memory_count"], 1);
            let discovery = fixture.discover(&unbound);
            let found = candidate(&discovery, &id);
            assert_eq!(found["name"], name);
            assert_eq!(found["description"], description);
            let next = fixture.catalog(&id)["catalog_revision"].clone();
            assert!(next.is_string());
            assert_ne!(next, revision);
            revision = next;
            let repeated = fixture.cli(&args);
            assert_eq!(repeated["status"], "updated");
            assert_eq!(repeated["project_id"], id);
            assert_eq!(fixture.catalog(&id)["catalog_revision"], revision);
        }
        assert_eq!(fixture.exact_head(&memory), head);
    }

    #[test]
    fn fr_03_10_pm_03_previews_archival_without_changing_catalog_or_memory() {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let id = fixture.create(&folder, "Garden", "Inventory");
        let memory = fixture.save(
            &folder,
            json!({"what_to_remember":"Count the cedar planter inventory."}),
        );
        let head = fixture.exact_head(&memory);
        let catalog = fs::read(fixture.catalog_path(&id)).unwrap();
        let before = fixture.projects();
        let preview = fixture.cli(&["project", "archive", &id]);
        assert_eq!(preview["status"], "confirmation_required");
        assert_eq!(preview["project_id"], id);
        assert_eq!(preview["memory_ids"], json!([memory]));
        assert_eq!(fixture.projects(), before);
        assert_eq!(fs::read(fixture.catalog_path(&id)).unwrap(), catalog);
        assert_eq!(fixture.exact_head(&memory), head);
        assert_eq!(
            candidate(&fixture.discover(&fixture.folder("unbound")), &id)["name"],
            "Garden"
        );
    }

    #[test]
    fn fr_03_10_pm_04_archives_direct_and_inherited_connections_idempotently() {
        let fixture = Installation::new();
        let (main, linked) = worktrees(&fixture);
        let id = fixture.create(&main, "Garden", "Inventory");
        let memory = fixture.save(
            &main,
            json!({"what_to_remember":"Count the cedar planter inventory."}),
        );
        let head = fixture.exact_head(&memory);
        let history = fixture.history(&memory);
        let paths = row(&fixture.projects(), &id)["paths"].clone();
        assert_eq!(paths.as_array().unwrap().len(), 1);
        assert_eq!(
            fixture.discover(&linked)["project_connection"]["project_id"],
            id
        );
        let args = ["project", "archive", &id, "--confirm"];
        let first = fixture.cli(&args);
        assert_eq!(first["status"], "archived");
        assert_eq!(first["project_id"], id);
        let revision = fixture.catalog(&id)["catalog_revision"].clone();
        let repeated = fixture.cli(&args);
        assert_eq!(repeated["status"], "archived");
        assert_eq!(repeated["project_id"], id);
        assert_eq!(fixture.catalog(&id)["catalog_revision"], revision);
        let after = fixture.projects();
        let archived = row(&after, &id);
        assert_eq!(archived["state"], "archived");
        assert_eq!(archived["paths"], paths);
        assert_eq!(archived["memory_count"], 1);
        for path in [&main, &linked] {
            fixture.assert_needs_project(path, &[&id]);
        }
        assert_eq!(fixture.exact_head(&memory), head);
        assert_eq!(fixture.history(&memory), history);
    }

    const RULE: &str = "Use a signed manifest for the heliotrope release.";
    const TASK: &str = "## Objective\nClose the cobalt deployment checklist.\n\n## Current position\nThe checklist passed.\n\n## Resume point\nNo further action.\n\n## References\nDeployment log.";

    fn save_rule_and_task(fixture: &Installation, path: &Path) -> (String, String) {
        let rule = fixture.save(path, json!({"what_to_remember":RULE,"is_rule":true}));
        let task = fixture.save(
            path,
            json!({"what_to_remember":TASK,"in_working_set":false}),
        );
        (rule, task)
    }

    fn assert_rule(result: &Value, rule: &str, expected: bool) {
        let found = result["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["items"].as_array().unwrap())
            .any(|item| item["memory_id"] == rule && item["what_to_remember"] == RULE);
        assert_eq!(found, expected, "{result}");
    }

    #[test]
    fn fr_03_11_pm_05_previews_source_rule_and_closed_task_without_merging() {
        let fixture = Installation::new();
        let source_path = fixture.folder("original");
        let target_path = fixture.folder("destination");
        let source = fixture.create(&source_path, "Source", "Original checkout");
        let target = fixture.create(&target_path, "Target", "Destination checkout");
        let (rule, task) = save_rule_and_task(&fixture, &source_path);
        fixture.save(
            &target_path,
            json!({"what_to_remember":"Maintain two printed dispatch labels."}),
        );
        let before = fixture.projects();
        let preview = fixture.cli(&["project", "merge", &source, &target]);
        assert_eq!(preview["status"], "confirmation_required");
        assert_eq!(preview["source"], source);
        assert_eq!(preview["target"], target);
        let mut actual = preview["memory_ids"].as_array().unwrap().clone();
        actual.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        let mut expected = vec![json!(rule), json!(task)];
        expected.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        assert_eq!(actual, expected, "{preview}");
        assert_eq!(fixture.projects(), before);
        assert_eq!(
            fixture.discover(&source_path)["project_connection"]["project_id"],
            source
        );
        assert_eq!(
            fixture.discover(&target_path)["project_connection"]["project_id"],
            target
        );
        assert_rule(
            &fixture.recall(&source_path, "Inspect package weights"),
            &rule,
            true,
        );
        assert_rule(
            &fixture.recall(&target_path, "Inspect package weights"),
            &rule,
            false,
        );
    }

    fn merge(fixture: &Installation, source: &str, target: &str) {
        let receipt = fixture.cli(&["project", "merge", source, target, "--confirm"]);
        assert_eq!(receipt["status"], "merged", "{receipt}");
        assert_eq!(receipt["source"], source);
        assert_eq!(receipt["target"], target);
    }

    #[test]
    fn fr_03_11_pm_06_resolves_merge_chains_for_recall_and_save() {
        let fixture = Installation::new();
        let (original, linked) = worktrees(&fixture);
        let source = fixture.create(&original, "Source", "Original metadata");
        let intermediate = fixture.create(
            &fixture.folder("intermediate"),
            "Intermediate",
            "Second metadata",
        );
        let final_id = fixture.create(&fixture.folder("final"), "Final", "Third metadata");
        let relative = "src/linked-only.rs";
        fs::create_dir(linked.join("src")).unwrap();
        fs::write(linked.join(relative), b"// Linked checkout file\n").unwrap();
        let rule = fixture.save(&original, json!({"what_to_remember":RULE,"is_rule":true}));
        let task = fixture.save(&linked, json!({
            "what_to_remember":TASK, "in_working_set":false,
            "work_targets":[{"project_id":source,"path":relative,"kind":"file","reading":"related"}]
        }));
        let task_before = fixture.exact_head(&task);
        let task_history = fixture.history(&task);
        let rule_history = fixture.history(&rule);
        let source_paths = row(&fixture.projects(), &source)["paths"].clone();
        let intermediate_before = fixture.catalog(&intermediate);
        let final_before = fixture.catalog(&final_id);

        merge(&fixture, &source, &intermediate);
        let revision = fixture.catalog(&source)["catalog_revision"].clone();
        assert_eq!(fixture.catalog(&intermediate), intermediate_before);
        merge(&fixture, &source, &intermediate);
        assert_eq!(fixture.catalog(&source)["catalog_revision"], revision);
        let rows = fixture.projects();
        assert_eq!(row(&rows, &source)["redirect_to"], intermediate);
        assert_eq!(row(&rows, &intermediate)["memory_count"], 2);
        assert_eq!(
            fixture.discover(&linked)["project_connection"]["project_id"],
            intermediate
        );
        assert_rule(
            &fixture.recall(&linked, "Review application flags"),
            &rule,
            true,
        );

        merge(&fixture, &intermediate, &final_id);
        let rows = fixture.projects();
        let source_row = row(&rows, &source);
        assert_eq!(source_row["state"], "redirect");
        assert_eq!(source_row["redirect_to"], intermediate);
        assert_eq!(source_row["paths"], source_paths);
        assert_eq!(source_row["memory_count"], 0);
        let intermediate_row = row(&rows, &intermediate);
        assert_eq!(intermediate_row["state"], "redirect");
        assert_eq!(intermediate_row["redirect_to"], final_id);
        assert_eq!(intermediate_row["memory_count"], 0);
        let final_row = row(&rows, &final_id);
        assert_eq!(final_row["name"], "Final");
        assert_eq!(final_row["description"], "Third metadata");
        assert_eq!(final_row["memory_count"], 2);
        assert_eq!(fixture.catalog(&final_id), final_before);
        let discovery = fixture.discover(&fixture.folder("unbound"));
        assert_eq!(
            discovery["candidates"].as_array().unwrap().len(),
            1,
            "{discovery}"
        );
        assert_eq!(candidate(&discovery, &final_id)["name"], "Final");

        for path in [&original, &linked] {
            let discovery = fixture.discover(path);
            assert_eq!(discovery["project_connection"]["project_id"], final_id);
            assert_eq!(
                Path::new(
                    discovery["project_connection"]["project_path"]
                        .as_str()
                        .unwrap()
                ),
                path
            );
            assert_rule(
                &fixture.recall(path, "Review application flags"),
                &rule,
                true,
            );
            let result = fixture.recall(path, "cobalt deployment checklist");
            let found = ["memories", "candidates"].iter().any(|key| {
                result[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| entry["memory_id"] == task)
            });
            assert!(found, "closed Task should be discoverable: {result}");
        }
        assert_eq!(task_before["in_working_set"], false);
        assert_eq!(fixture.exact_head(&task), task_before);
        assert_eq!(fixture.history(&task), task_history);
        assert_eq!(fixture.history(&rule), rule_history);

        let direct_write = fixture.save(
            &original,
            json!({
                "what_to_remember":"The original checkout uses port 8281 for the console."
            }),
        );
        assert_eq!(
            fixture.exact_head(&direct_write)["applicability"]["project_id"],
            final_id
        );
        let written = fixture.save(&linked, json!({
            "what_to_remember":"Keep an audit of the checkout-specific manifest.",
            "work_targets":[{"project_id":final_id,"path":relative,"kind":"file","reading":"required"}]
        }));
        let head = fixture.exact_head(&written);
        assert_eq!(head["applicability"]["project_id"], final_id);
        assert_eq!(head["work_targets"][0]["path"], relative);
        let recalled = call(
            &fixture.state,
            json!({
                "action":"recall",
                "recall":{"project_path":linked,"recall_for":"Check the source file",
                          "work_targets":[{"path":relative,"kind":"file"}]}
            }),
        );
        assert!(
            recalled["memories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["memory_id"] == written),
            "{recalled}"
        );
        assert_eq!(row(&fixture.projects(), &final_id)["memory_count"], 4);
    }

    #[test]
    fn fr_03_11_pm_07_only_one_concurrent_merge_wins() {
        let fixture = Installation::new();
        let path = fixture.folder("checkout");
        let source = fixture.create(&path, "Source", "Original");
        let first = fixture.create(&fixture.folder("first"), "First", "First destination");
        let second = fixture.create(&fixture.folder("second"), "Second", "Second destination");
        let barrier = std::sync::Barrier::new(2);
        let join = |target: &str| {
            barrier.wait();
            project_result(
                &fixture.state,
                &["project", "merge", &source, target, "--confirm"],
            )
        };
        let (left, right) = std::thread::scope(|scope| {
            let first = scope.spawn(|| join(&first));
            let second = scope.spawn(|| join(&second));
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_ne!(left.0.success(), right.0.success(), "{left:?}, {right:?}");
        let (winner, loser, target) = if left.0.success() {
            (left, right, &first)
        } else {
            (right, left, &second)
        };
        assert_eq!(winner.1["status"], "merged");
        assert_eq!(winner.1["source"], source);
        assert_eq!(winner.1["target"], *target);
        assert_eq!(loser.1["code"], "project_state_conflict");
        assert_eq!(row(&fixture.projects(), &source)["redirect_to"], *target);
        assert_eq!(
            fixture.discover(&path)["project_connection"]["project_id"],
            *target
        );
    }

    #[test]
    fn fr_03_11_pm_08_rejects_invalid_targets_without_changing_project_or_association() {
        let fixture = Installation::new();
        let main = fixture.folder("original");
        let active = fixture.create(&main, "Active", "Original");
        let archived = fixture.create(&fixture.folder("archived"), "Archived", "Inactive");
        let redirected = fixture.create(&fixture.folder("redirected"), "Redirected", "Merged");
        let unbound = fixture.folder("unbound");
        let missing = uuid::Uuid::new_v4().to_string();
        fixture.cli(&["project", "archive", &archived, "--confirm"]);
        merge(&fixture, &redirected, &active);
        let before = fixture.projects();
        let catalog = source_bytes(&fixture.store.join("catalog"));
        for (args, code) in [
            (
                vec!["project", "merge", &active, &active, "--confirm"],
                "project_state_conflict",
            ),
            (
                vec!["project", "merge", &active, &missing, "--confirm"],
                "project_not_found",
            ),
            (
                vec!["project", "merge", &active, &archived, "--confirm"],
                "project_state_conflict",
            ),
            (
                vec!["project", "update", &archived, "--name", "Reactivated"],
                "project_state_conflict",
            ),
            (
                vec!["project", "update", &redirected, "--name", "Reactivated"],
                "project_state_conflict",
            ),
        ] {
            let (status, result, _) = project_result(&fixture.state, &args);
            assert!(!status.success(), "{args:?}: {result}");
            assert_eq!(result["code"], code, "{args:?}: {result}");
            assert_eq!(fixture.projects(), before);
        }
        for id in [&archived, &redirected] {
            let input = json!({
                "action":"connect_project_memory",
                "connect_project_memory":{"intent":"connect","project_path":unbound,"project_id":id}
            })
            .to_string();
            let (status, out, err) = command_with_input(
                &fixture.state,
                &["call", "--json", "-"],
                Some(input.as_bytes()),
            );
            let result: Value = serde_json::from_slice(&out)
                .unwrap_or_else(|_| panic!("{status}: {out:?}, {err:?}"));
            assert!(!status.success(), "{result}");
            fixture.assert_needs_project(&unbound, &[&archived, &redirected]);
            assert_eq!(fixture.projects(), before);
        }
        assert_eq!(source_bytes(&fixture.store.join("catalog")), catalog);
    }

    #[test]
    fn fr_03_10_pm_10a_archive_preserves_active_revision_on_persistence_failure() {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let id = fixture.create(&folder, "Garden", "Inventory");
        let memory = fixture.save(
            &folder,
            json!({"what_to_remember":"Reserve the cedar planter."}),
        );
        let history = fixture.history(&memory);
        let catalog = fs::read(fixture.catalog_path(&id)).unwrap();
        let active = fixture.projects();
        let config = agentlaw_app::config::load(&fixture.state).unwrap().unwrap();
        let recovery = config
            .runtime_root(&fixture.state)
            .join("canonical/recovery");
        let retained = recovery.with_file_name("retained-recovery");
        // A file occupying the recovery directory's name blocks creation of the
        // next operation's recovery data before a decision can be persisted.
        fs::rename(&recovery, &retained).unwrap();
        fs::write(&recovery, b"Recovery path occupied by a file.").unwrap();
        let (status, result, _) =
            project_result(&fixture.state, &["project", "archive", &id, "--confirm"]);
        fs::remove_file(&recovery).unwrap();
        fs::rename(&retained, &recovery).unwrap();
        assert!(!status.success(), "{result}");
        let code = result["code"]
            .as_str()
            .filter(|code| !code.is_empty())
            .unwrap_or_else(|| panic!("missing source storage error code: {result}"));
        assert!(
            !matches!(
                code,
                "invalid_arguments"
                    | "project_not_found"
                    | "project_state_conflict"
                    | "project_connection_required"
                    | "execution_outcome_unknown"
            ),
            "expected a source storage error: {result}"
        );
        assert!(
            result["next_action"]
                .as_str()
                .is_some_and(|action| !action.is_empty()),
            "{result}"
        );
        fixture.runtime.shutdown();
        assert_eq!(fixture.projects(), active);
        assert_eq!(fs::read(fixture.catalog_path(&id)).unwrap(), catalog);
        assert_eq!(fixture.history(&memory), history);
        assert_eq!(
            fixture.discover(&folder)["project_connection"]["project_id"],
            id
        );
    }

    #[test]
    fn fr_03_10_pm_10b_archive_disconnect_reports_unknown_without_resending() {
        let fixture = Installation::new();
        let id = fixture.create(&fixture.folder("checkout"), "Garden", "Inventory");
        fixture.runtime.shutdown();
        let helper = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "disconnect_after_admin_body_helper",
                "--nocapture",
            ])
            .env("AGENTLAW_ADMIN_FIXTURE_STATE", &fixture.state)
            .env("AGENTLAW_ADMIN_FIXTURE_ARCHIVE_PROJECT", &id)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut helper = OwnedProcess::new(helper);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !fixture.state.join("helper-ready").exists() {
            assert!(helper.is_running(), "helper exited");
            assert!(Instant::now() < deadline, "helper did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (status, out, err) = command(&fixture.state, &["project", "archive", &id, "--confirm"]);
        fs::write(fixture.state.join("helper-stop"), b"stop").unwrap();
        assert!(helper.wait().unwrap().success());
        assert!(!status.success());
        let result: Value = serde_json::from_slice(&out)
            .or_else(|_| serde_json::from_slice(&err))
            .unwrap_or_else(|_| panic!("{status}: {out:?}, {err:?}"));
        assert_eq!(result["code"], "execution_outcome_unknown", "{result}");
        assert_eq!(
            fs::read_to_string(fixture.state.join("received-bodies")).unwrap(),
            "1"
        );
    }

    #[test]
    fn fr_03_10_pm_10d_archive_remains_published_after_output_pipe_closes() {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let id = fixture.create(&folder, "Garden", "Inventory");
        let memory = fixture.save(
            &folder,
            json!({"what_to_remember":"Reserve the cedar planter."}),
        );
        let history = fixture.history(&memory);
        let revision = fixture.catalog(&id)["catalog_revision"].clone();
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let child = Command::new(env!("CARGO_BIN_EXE_agentlaw"))
            .env("AGENTLAW_HOME", &fixture.state)
            .args(["project", "archive", &id, "--confirm"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut child = OwnedProcess::frontend(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "archive did not finish with closed stdout"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        fixture.runtime.shutdown();
        let rows = fixture.projects();
        assert_eq!(row(&rows, &id)["state"], "archived");
        assert_eq!(row(&rows, &id)["memory_count"], 1);
        assert_ne!(fixture.catalog(&id)["catalog_revision"], revision);
        fixture.assert_needs_project(&folder, &[&id]);
        assert_eq!(fixture.history(&memory), history);
    }

    fn commit(fixture: &Installation) -> String {
        let receipt = fixture.cli(&["continuity", "save"]);
        receipt["commit_oid"].as_str().unwrap().to_owned()
    }

    fn prepare_import(receiver: &Installation, sender: &Installation, commit: &str) -> Value {
        fixture_git(
            &receiver.store,
            &["remote", "add", "fixture", store_path(&sender.store)],
        );
        receiver.cli(&["share", "fetch", "--remote", "fixture"]);
        let prepared = receiver.cli(&["share", "import", "prepare", "--commit", commit]);
        assert_eq!(prepared["status"], "review_required");
        prepared
    }

    fn publish_import(fixture: &Installation, prepared: &Value) {
        let reference = prepared["import_ref"].as_str().unwrap();
        let resolution = fixture.cli(&["share", "import", "resolve", "--ref", reference]);
        assert_eq!(
            resolution["ready_for_user_confirmation"], true,
            "{resolution}"
        );
        let token = resolution["resolution_token"].as_str().unwrap();
        let published = fixture.cli(&[
            "share",
            "import",
            "publish",
            "--ref",
            reference,
            "--resolution",
            token,
            "--user-confirmed",
        ]);
        assert_eq!(
            published["status"], "published_and_committed",
            "{published}"
        );
    }

    #[test]
    fn fr_03_11_pm_11_import_preserves_archived_merge_chain_without_local_paths() {
        let sender = Installation::new();
        let receiver = Installation::new();
        init_git(&sender.store);
        init_git(&receiver.store);
        let source_path = sender.folder("original");
        let source = sender.create(&source_path, "Source", "Original");
        let target = sender.create(&sender.folder("destination"), "Target", "Destination");
        let selectable = sender.create(&sender.folder("active"), "Active", "Still selectable");
        sender.save(
            &source_path,
            json!({"what_to_remember":"Keep the olive harvest record."}),
        );
        merge(&sender, &source, &target);
        sender.cli(&["project", "archive", &target, "--confirm"]);
        let prepared = prepare_import(&receiver, &sender, &commit(&sender));
        publish_import(&receiver, &prepared);

        for installation in [&sender, &receiver] {
            let rows = installation.projects();
            let source_row = row(&rows, &source);
            assert_eq!(source_row["state"], "redirect");
            assert_eq!(source_row["redirect_to"], target);
            assert_eq!(source_row["memory_count"], 0);
            assert_eq!(row(&rows, &target)["state"], "archived");
            assert_eq!(row(&rows, &target)["memory_count"], 1);
            let discovery = installation.discover(&installation.folder("unbound"));
            assert_eq!(
                discovery["candidates"].as_array().unwrap().len(),
                1,
                "{discovery}"
            );
            assert_eq!(candidate(&discovery, &selectable)["name"], "Active");
        }
        sender.assert_needs_project(&source_path, &[&source, &target]);
        let receiver_rows = receiver.projects();
        for id in [&source, &target, &selectable] {
            assert_eq!(row(&receiver_rows, id)["paths"], json!([]));
        }
    }

    #[test]
    fn fr_03_10_pm_12_rejects_prepared_write_when_project_is_archived() {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let id = fixture.create(&folder, "Garden", "Inventory");
        let body = "Check the inventory of the cedar planter.";
        let prior = fixture.save(&folder, json!({"what_to_remember":body}));
        let head = fixture.exact_head(&prior);
        let pending = fixture.remember(&folder, json!({"what_to_remember":body}));
        assert_eq!(pending["status"], "resolution_required", "{pending}");
        assert!(pending["pending_batch_ref"].is_object(), "{pending}");
        assert!(pending["resolution_ref"].is_string(), "{pending}");
        fixture.cli(&["project", "archive", &id, "--confirm"]);
        let before = source_bytes(&fixture.store.join("current"));
        let input = json!({
            "action":"remember_this",
            "remember_this":{
                "project_path":folder,"pending_action":"continue",
                "pending_batch_ref":pending["pending_batch_ref"],
                "resolution_ref":pending["resolution_ref"]
            }
        })
        .to_string();
        let (_, out, err) = command_with_input(
            &fixture.state,
            &["call", "--json", "-"],
            Some(input.as_bytes()),
        );
        let result: Value =
            serde_json::from_slice(&out).unwrap_or_else(|_| panic!("{out:?}, {err:?}"));
        assert_ne!(result["status"], "remembered", "{result}");
        let guidance = result["next_action"].as_str().unwrap_or("").to_lowercase();
        assert!(
            (guidance.contains("prepare") || guidance.contains("start"))
                && (guidance.contains("folder")
                    || guidance.contains("path")
                    || guidance.contains("project")),
            "{result}"
        );
        assert_eq!(row(&fixture.projects(), &id)["memory_count"], 1);
        assert_eq!(fixture.exact_head(&prior), head);
        assert_eq!(source_bytes(&fixture.store.join("current")), before);
    }

    #[test]
    fn fr_03_11_pm_13_import_rejects_choices_that_create_a_project_cycle() {
        let local = Installation::new();
        let incoming = Installation::new();
        init_git(&local.store);
        init_git(&incoming.store);
        let first = local.create(&local.folder("first"), "First", "First checkout");
        let second = local.create(&local.folder("second"), "Second", "Second checkout");
        let prepared = prepare_import(&incoming, &local, &commit(&local));
        publish_import(&incoming, &prepared);
        merge(&local, &first, &second);
        commit(&local);
        merge(&incoming, &second, &first);
        let prepared = prepare_import(&local, &incoming, &commit(&incoming));
        let reference = prepared["import_ref"].as_str().unwrap();
        let mut choices = serde_json::Map::new();
        for (id, choice) in [(&first, "local"), (&second, "incoming")] {
            let filename = format!("{id}.md");
            let conflict = prepared["structural_conflicts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|conflict| {
                    conflict["canonical_path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with(&filename))
                })
                .unwrap_or_else(|| panic!("missing catalog conflict for {id}: {prepared}"));
            let key = conflict["conflict_id"].as_str().unwrap();
            choices.insert(key.to_owned(), json!(choice));
        }
        let before = local.projects();
        let catalog = source_bytes(&local.store.join("catalog"));
        let input = Value::Object(choices).to_string();
        let (status, out, err) = command_with_input(
            &local.state,
            &[
                "share",
                "import",
                "resolve",
                "--ref",
                reference,
                "--choices",
                "-",
                "--user-confirmed",
            ],
            Some(input.as_bytes()),
        );
        let result: Value =
            serde_json::from_slice(&out).unwrap_or_else(|_| panic!("{status}: {out:?}, {err:?}"));
        assert!(!status.success(), "{result}");
        let diagnostic = result.to_string().to_lowercase();
        assert!(
            diagnostic.contains("cycle") || diagnostic.contains("cyclic"),
            "{result}"
        );
        assert_eq!(local.projects(), before);
        assert_eq!(row(&before, &second)["state"], "active");
        assert_eq!(source_bytes(&local.store.join("catalog")), catalog);
    }

    fn archive_connection(fixture: &Installation, project: &str, through_merge: bool) -> String {
        let archived = if through_merge {
            let target = fixture.create(
                &fixture.folder("merge-target"),
                "Shared inventory",
                "Merge destination",
            );
            merge(fixture, project, &target);
            target
        } else {
            project.to_owned()
        };
        fixture.cli(&["project", "archive", &archived, "--confirm"]);
        archived
    }

    fn assert_discovery_requires_selection(fixture: &Installation, folder: &Path) {
        let result = fixture.discover(folder);
        assert_eq!(result["code"], "project_connection_required", "{result}");
    }

    fn assert_only_direct_path(project: &Value, folder: &Path) {
        let paths = project["paths"].as_array().unwrap();
        assert_eq!(paths.len(), 1, "{project}");
        assert_eq!(
            fs::canonicalize(paths[0].as_str().unwrap()).unwrap(),
            fs::canonicalize(folder).unwrap()
        );
    }

    fn assert_new_connection(fixture: &Installation, folder: &Path, before: &Value) -> Value {
        assert_discovery_requires_selection(fixture, folder);
        let created = fixture.create_connection(folder, "New inventory", "New project");
        let id = created["project_id"].as_str().unwrap();
        assert_eq!(created["project_path"], json!(folder));
        let before = before.as_array().unwrap();
        assert!(
            before.iter().all(|project| project["project_id"] != id),
            "{created}"
        );

        let after = fixture.projects();
        assert_eq!(after.as_array().unwrap().len(), before.len() + 1, "{after}");
        let new_project = row(&after, id);
        assert_eq!(new_project["state"], "active", "{after}");
        assert_only_direct_path(new_project, folder);
        assert_eq!(
            fixture.discover(folder)["project_connection"]["project_id"],
            id
        );
        after
    }

    fn assert_create_from_archived_direct_connection(through_merge: bool) {
        let fixture = Installation::new();
        let folder = fixture.folder("checkout");
        let original = fixture.create(&folder, "Inventory", "Original project");
        let archived = archive_connection(&fixture, &original, through_merge);
        let before = fixture.projects();
        assert_only_direct_path(row(&before, &original), &folder);
        assert_eq!(row(&before, &archived)["state"], "archived");

        let after = assert_new_connection(&fixture, &folder, &before);
        for project in before.as_array().unwrap() {
            let id = project["project_id"].as_str().unwrap();
            let mut expected = project.clone();
            if id == original {
                expected["paths"] = json!([]);
            }
            assert_eq!(row(&after, id), &expected);
        }
    }

    #[test]
    fn fr_03_3_fr_03_10_pm_14_creates_in_folder_connected_to_archived_project() {
        assert_create_from_archived_direct_connection(false);
    }

    #[test]
    fn fr_03_3_fr_03_10_pm_14_creates_in_folder_connected_to_archived_merge_target() {
        assert_create_from_archived_direct_connection(true);
    }

    fn assert_create_from_archived_inherited_connection(through_merge: bool) {
        let fixture = Installation::new();
        let (primary, linked) = worktrees(&fixture);
        let original = fixture.create(&primary, "Inventory", "Original project");
        assert_eq!(
            fixture.discover(&linked)["project_connection"]["project_id"],
            original
        );

        let archived = archive_connection(&fixture, &original, through_merge);
        let before = fixture.projects();
        assert_only_direct_path(row(&before, &original), &primary);
        assert_eq!(row(&before, &archived)["state"], "archived");

        let after = assert_new_connection(&fixture, &linked, &before);
        for project in before.as_array().unwrap() {
            let id = project["project_id"].as_str().unwrap();
            assert_eq!(row(&after, id), project);
        }
        assert_discovery_requires_selection(&fixture, &primary);
    }

    #[test]
    fn fr_03_3_fr_03_7_fr_03_10_pm_15_creates_in_worktree_inheriting_archived_project() {
        assert_create_from_archived_inherited_connection(false);
    }

    #[test]
    fn fr_03_3_fr_03_7_fr_03_10_pm_15_creates_in_worktree_inheriting_archived_merge_target() {
        assert_create_from_archived_inherited_connection(true);
    }
}
