use super::*;

#[test]
fn delivery_ranges_are_checked_before_opening_setup_coordination() {
    assert_eq!(
        validate_limit("history.response_limit_bytes", "1").unwrap(),
        1
    );
    assert_eq!(
        validate_limit("response_limit_bytes", "4096").unwrap(),
        4096
    );
    let directory = tempfile::tempdir().unwrap();
    let absent_state = directory.path().join("absent-state");
    for (key, value) in [
        ("history.response_limit_bytes", "0"),
        ("response_limit_bytes", "4095"),
        ("response_limit_bytes", "not-a-number"),
        ("unknown", "8192"),
    ] {
        assert_eq!(
            set_limit(&absent_state, key, value).unwrap_err().code,
            "invalid_configuration"
        );
    }
    assert!(!absent_state.exists());
    assert!(!directory.path().join("setup.lock").exists());
}

fn legacy_candidate_config(root: &Path) -> serde_json::Value {
    serde_json::json!({"memory_store_path": root.join("store"), "user_id": "user"})
}

#[test]
fn fr_05_4_config_candidate_limits_reload_defaults_and_preserve_valid_values() {
    use crate::installation::{
        registry::{ConfigRegistry, ConfigSnapshot, ConfigState},
        setup,
    };
    use crate::protocol::{BindingRef, SetupCommand};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("config.json");
    let mut initial = legacy_candidate_config(root);
    initial["memory_candidate_limit"] = serde_json::json!(7);
    fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
    let config = load(root).unwrap().unwrap();
    let key = agentlaw_storage::binding_identity(root, root).unwrap();
    let registry = ConfigRegistry::new();
    registry.publish(ConfigState::Ready(Arc::new(ConfigSnapshot {
        reference: BindingRef::new(&key, &config.user_id),
        key,
        config,
    })));
    let set = |key: &str, value: &str| {
        setup::command(
            root,
            &registry,
            SetupCommand::ConfigSet {
                key: key.into(),
                value: value.into(),
            },
        )
    };
    let limits = |selected: &Config| {
        ["memory_candidate_limit", "procedure_candidate_limit"]
            .map(|key| get_value(root, Some(selected), key).unwrap()["value"].clone())
    };
    assert_eq!(
        limits(&load(root).unwrap().unwrap()),
        [7, 5].map(serde_json::Value::from)
    );
    for (key, value, expected) in [
        ("memory_candidate_limit", "1", [1_u64, 5]),
        (
            "procedure_candidate_limit",
            "4294967295",
            [1, u32::MAX.into()],
        ),
    ] {
        assert_eq!(
            set(key, value).unwrap()["value"],
            value.parse::<u64>().unwrap()
        );
        assert_eq!(
            limits(&load(root).unwrap().unwrap()),
            expected.map(serde_json::Value::from)
        );
    }

    let saved = fs::read(&path).unwrap();
    for key in ["memory_candidate_limit", "procedure_candidate_limit"] {
        for value in ["0", "-1", "1.5", "4294967296"] {
            assert_eq!(set(key, value).unwrap_err().code, "invalid_configuration");
            assert_eq!(fs::read(&path).unwrap(), saved);
            let ConfigState::Ready(current) = registry.current() else {
                panic!("valid configuration must remain published");
            };
            assert_eq!(
                limits(&current.config),
                [1_u64, u32::MAX.into()].map(serde_json::Value::from)
            );
        }
    }
}

#[test]
fn fr_05_4_candidate_config_reports_invalid_content_and_read_failures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut wrong_type = legacy_candidate_config(dir.path());
    wrong_type["memory_candidate_limit"] = serde_json::json!("2");
    for bytes in [
        serde_json::to_vec(&wrong_type).unwrap(),
        br#"{"procedure_candidate_limit":"#.to_vec(),
    ] {
        fs::write(&path, &bytes).unwrap();
        assert_eq!(load(dir.path()).unwrap_err().code, "invalid_configuration");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    let unreadable = dir.path().join("unreadable");
    fs::create_dir_all(unreadable.join("config.json")).unwrap();
    assert_eq!(load(&unreadable).unwrap_err().code, "configuration_io");
    assert!(unreadable.join("config.json").is_dir());
}
