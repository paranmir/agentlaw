use super::*;

#[test]
fn reader_is_read_only_and_does_not_create_database() {
    let dir = tempfile::tempdir().unwrap();
    assert!(ControlReader::open(dir.path()).is_err());
    assert!(!dir.path().join("control.sqlite").exists());
    let writer = ControlWriter::open(dir.path()).unwrap();
    writer
        .connection
        .execute(
            "INSERT INTO associations VALUES('binding','path','project')",
            [],
        )
        .unwrap();
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let names_before = files();
    let db_path = dir.path().join("control.sqlite");
    let wal_path = dir.path().join("control.sqlite-wal");
    let db_before = std::fs::read(&db_path).unwrap();
    let wal_before = std::fs::read(&wal_path).unwrap();
    {
        let reader = ControlReader::open(dir.path()).unwrap();
        assert_eq!(
            reader
                .exact_association("binding", "path")
                .unwrap()
                .unwrap()
                .project_id,
            "project"
        );
        assert!(reader
            .connection
            .execute("INSERT INTO settings VALUES('test','value')", [])
            .is_err());
        assert_eq!(names_before, files());
        assert_eq!(db_before, std::fs::read(&db_path).unwrap());
        assert_eq!(wal_before, std::fs::read(&wal_path).unwrap());
        // SQLite read marks in -shm are excluded from the write test.
    }
    assert_eq!(names_before, files());
    assert_eq!(db_before, std::fs::read(db_path).unwrap());
    assert_eq!(wal_before, std::fs::read(wal_path).unwrap());
}

#[test]
fn reader_snapshot_is_stable_while_writer_commits() {
    let dir = tempfile::tempdir().unwrap();
    let writer = ControlWriter::open(dir.path()).unwrap();
    writer
        .connection
        .execute(
            "INSERT INTO associations VALUES('binding','path','old')",
            [],
        )
        .unwrap();
    let reader = ControlReader::open(dir.path()).unwrap();
    assert_eq!(
        reader
            .exact_association("binding", "path")
            .unwrap()
            .unwrap()
            .project_id,
        "old"
    );
    writer
        .connection
        .execute("UPDATE associations SET project='new'", [])
        .unwrap();
    assert_eq!(
        reader
            .exact_association("binding", "path")
            .unwrap()
            .unwrap()
            .project_id,
        "old"
    );
    let fresh = ControlReader::open(dir.path()).unwrap();
    assert_eq!(
        fresh
            .exact_association("binding", "path")
            .unwrap()
            .unwrap()
            .project_id,
        "new"
    );
}

#[test]
fn writer_is_send_and_not_sync() {
    fn send<T: Send>() {}
    send::<ControlWriter>();
    trait AmbiguousIfSync<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for T {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}
    let _ = <ControlWriter as AmbiguousIfSync<_>>::check;
}

use crate::{history_cache::HistoryCacheGuards, semantic::*};
use agentlaw_storage::Store;

struct DiscoveryOnly;

impl SemanticPort for DiscoveryOnly {
    fn embed_prefix(
        &self,
        _: &str,
        _: &RequestControl,
    ) -> std::result::Result<PrefixEmbedding, SemanticError> {
        unreachable!("Project discovery does not search memories")
    }

    fn plan_pieces(
        &self,
        _: &[&str],
        _: &RequestControl,
    ) -> std::result::Result<PiecePlan, SemanticError> {
        unreachable!()
    }

    fn embed_planned(
        &self,
        _: &PiecePlan,
        _: usize,
        _: &PieceVectorReuse,
        _: &RequestControl,
    ) -> std::result::Result<Vec<QueryVector>, SemanticError> {
        unreachable!()
    }

    fn search_available(
        &self,
        _: SemanticQuery<'_>,
        _: &RequestControl,
    ) -> std::result::Result<SemanticCandidates, SemanticError> {
        unreachable!()
    }
}

impl HistorySemanticPort for DiscoveryOnly {
    fn offer(&self, _: HistoryIngestHint) -> OfferResult {
        unreachable!()
    }

    fn search_available(
        &self,
        _: &str,
        _: &str,
        _: &QueryVector,
        _: &[String],
        _: usize,
        _: &RequestControl,
    ) -> std::result::Result<SemanticCandidates, SemanticError> {
        unreachable!()
    }
}

struct FolderDiscovery {
    identity: StoreIdentity,
    store: Store,
    writer: ControlWriter,
    dir: tempfile::TempDir,
}

impl FolderDiscovery {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        let local = dir.path().join("local");
        let store = Store::open(&root, local.join("canonical")).unwrap();
        let writer = ControlWriter::open(&local).unwrap();
        let identity = StoreIdentity {
            root,
            local,
            user_id: uuid::Uuid::new_v4().to_string(),
            machine_id: uuid::Uuid::new_v4().to_string(),
            binding_id: uuid::Uuid::new_v4().to_string(),
            history_limit: 8192,
            response_limit: 65536,
            memory_candidate_limit: crate::store::DEFAULT_MEMORY_CANDIDATE_LIMIT,
            procedure_candidate_limit: crate::store::DEFAULT_PROCEDURE_CANDIDATE_LIMIT,
            config_file: None,
        };
        Self {
            dir,
            identity,
            store,
            writer,
        }
    }

    fn folder(&self, name: &str) -> std::path::PathBuf {
        let folder = self.dir.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn read<T>(&self, action: impl FnOnce(&ReadCtx<'_>) -> T) -> T {
        let reader = ControlReader::open(&self.identity.local).unwrap();
        action(&ReadCtx {
            identity: &self.identity,
            source: &self.store.owned_published_reader(),
            control: &reader,
            semantic: &DiscoveryOnly,
            history_semantic: &DiscoveryOnly,
            history_cache: &HistoryCacheGuards::new(),
            request: &RequestControl::default(),
        })
    }

    fn create(&mut self, path: &str, name: &str) -> String {
        let request = serde_json::from_value(json!({
            "intent": "create", "project_path": path, "project_name": name
        }))
        .unwrap();
        let prepared = self
            .read(|ctx| crate::prepare::prepare_connect(ctx, request))
            .unwrap();
        let mut lane = LaneCtx {
            identity: &self.identity,
            source: &self.store,
            control: &mut self.writer,
            request: &RequestControl::default(),
        };
        let crate::apply::Applied::Connected { response, .. } =
            crate::apply::apply(&mut lane, prepared).unwrap()
        else {
            panic!("Project creation must return a connection");
        };
        response.project_connection.unwrap().project_id
    }

    fn add_legacy_association(&self, path: &str, id: &str) {
        self.writer
            .connection
            .execute(
                "INSERT INTO associations VALUES(?1,?2,?3)",
                params![self.identity.binding_id, path, id],
            )
            .unwrap();
    }

    fn associations(&self) -> Vec<(String, String)> {
        let mut statement = self
            .writer
            .connection
            .prepare("SELECT path,project FROM associations WHERE binding=?1 ORDER BY path")
            .unwrap();
        statement
            .query_map([&self.identity.binding_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn assert_discovery(&self, path: &str, id: &str) {
        let request = serde_json::from_value(json!({"project_path": path})).unwrap();
        let outcome = self
            .read(|ctx| crate::read::discover(ctx, &request))
            .unwrap();
        assert_eq!(
            outcome["project_connection"],
            json!({"project_id": id, "project_path": path}),
            "{outcome}"
        );
    }

    fn assert_alias(&mut self, registered: &str, requested: &str) {
        let id = self.create(registered, "Application");
        let before = self.associations();
        assert_eq!(before.len(), 1);
        self.assert_discovery(requested, &id);
        assert_eq!(self.associations(), before);
    }
}

// WT-01
#[cfg(windows)]
#[test]
fn fr_03_7_windows_drive_case_and_separators_reuse_connection() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("application");
    let path = folder.to_str().unwrap();
    let drive = path.get(..1).unwrap();
    assert_eq!(path.as_bytes()[1], b':', "{path}");
    let registered = format!("{}/", path.replace('\\', "/"));
    let requested = format!("{}{}", drive.to_ascii_lowercase(), &path[1..]);
    fixture.assert_alias(&registered, &requested);
}

// WT-02
#[cfg(windows)]
#[test]
fn fr_03_7_windows_extended_path_reuses_connection() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("application");
    let extended = std::fs::canonicalize(&folder).unwrap();
    assert!(extended.to_str().unwrap().starts_with(r"\\?\"));
    fixture.assert_alias(folder.to_str().unwrap(), extended.to_str().unwrap());
}

// WT-04
#[test]
fn fr_03_7_case_insensitive_filesystem_reuses_connection() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("App");
    let lower = folder.with_file_name("app");
    if !lower.try_exists().unwrap() {
        eprintln!("WT-04 requires a case-insensitive filesystem");
        return;
    }
    fixture.assert_alias(folder.to_str().unwrap(), lower.to_str().unwrap());
}

#[cfg(any(unix, windows))]
fn link_folder(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(target, link);
    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        eprintln!("WT-05/WT-08 require Windows permission to create directory symlinks");
        return false;
    }
    result.unwrap();
    true
}

// WT-05
#[cfg(any(unix, windows))]
#[test]
fn fr_03_7_directory_symlink_reuses_connection() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("application");
    let link = folder.with_file_name("alias");
    if link_folder(&folder, &link) {
        fixture.assert_alias(folder.to_str().unwrap(), link.to_str().unwrap());
    }
}

// WT-06
#[cfg(windows)]
#[test]
fn fr_03_7_windows_junction_reuses_connection() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("application");
    let junction = folder.with_file_name("junction");
    let output = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction)
        .arg(&folder)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    fixture.assert_alias(folder.to_str().unwrap(), junction.to_str().unwrap());
}

// WT-08
#[cfg(any(unix, windows))]
#[test]
fn fr_03_7_parent_component_after_symlink_follows_os_resolution() {
    let mut fixture = FolderDiscovery::new();
    let inner = fixture.folder("actual/child");
    let links = fixture.folder("links");
    let link = links.join("alias");
    if link_folder(&inner, &link) {
        let submitted = link.join("..");
        let resolved = std::fs::canonicalize(&submitted).unwrap();
        fixture.assert_alias(submitted.to_str().unwrap(), resolved.to_str().unwrap());
        #[cfg(unix)]
        assert_eq!(
            resolved,
            std::fs::canonicalize(inner.parent().unwrap()).unwrap()
        );
    }
}

// WT-09
#[test]
fn fr_03_7_case_sensitive_filesystem_keeps_connections_distinct() {
    let mut fixture = FolderDiscovery::new();
    let upper = fixture.folder("App");
    let lower = upper.with_file_name("app");
    if lower.try_exists().unwrap() {
        eprintln!("WT-09 requires a case-sensitive filesystem");
        return;
    }
    std::fs::create_dir(&lower).unwrap();
    let upper = upper.to_str().unwrap();
    let lower = lower.to_str().unwrap();
    let first = fixture.create(upper, "Upper application");
    let second = fixture.create(lower, "Lower application");
    assert_ne!(first, second);
    fixture.assert_discovery(upper, &first);
    fixture.assert_discovery(lower, &second);
}

// WT-10
#[test]
fn fr_03_7_missing_folder_keeps_its_exact_legacy_connection() {
    let mut fixture = FolderDiscovery::new();
    let existing = fixture.folder("application");
    let id = fixture.create(existing.to_str().unwrap(), "Application");
    let missing = existing.with_file_name("removed");
    assert!(!missing.try_exists().unwrap());
    fixture.add_legacy_association(missing.to_str().unwrap(), &id);
    fixture.assert_discovery(missing.to_str().unwrap(), &id);
}

// WT-12
#[test]
fn fr_03_7_duplicate_legacy_spellings_discover_without_merging_rows() {
    let mut fixture = FolderDiscovery::new();
    let folder = fixture.folder("application");
    let other = fixture.folder("original");
    let id = fixture.create(other.to_str().unwrap(), "Application");
    let spelling = folder.join(".");
    assert_ne!(folder.as_os_str(), spelling.as_os_str());
    for path in [&folder, &spelling] {
        fixture.add_legacy_association(path.to_str().unwrap(), &id);
    }
    let before = fixture.associations();
    for path in [&folder, &spelling] {
        fixture.assert_discovery(path.to_str().unwrap(), &id);
    }
    assert_eq!(fixture.associations(), before);
}

// WT-48
#[cfg(windows)]
#[test]
fn fr_03_7_lookup_skips_stored_paths_on_other_windows_roots() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
    }

    // Pick an unassigned drive letter for the stored association.
    let attached = unsafe { GetLogicalDrives() };
    assert_ne!(attached, 0, "{}", std::io::Error::last_os_error());
    let detached = (3..26)
        .rev()
        .find(|index| attached & (1 << index) == 0)
        .expect("The fixture needs an unassigned drive letter");
    let drive = char::from(b'A' + detached as u8);

    let mut fixture = FolderDiscovery::new();
    let local = fixture.folder("application");
    let path = local.to_str().unwrap();
    let project = fixture.create(path, "Application");
    fixture.add_legacy_association(&format!(r"{drive}:\project"), &project);
    // A unique absent share on the loopback interface keeps the fixture local.
    let offline = format!(r"\\127.0.0.1\agentlaw-{}\project", uuid::Uuid::new_v4());
    let pending_project = uuid::Uuid::new_v4().to_string();
    let operation = uuid::Uuid::new_v4().to_string();
    let payload = json!({"project_id":pending_project,"name":"Offline project","description":null,
        "aliases":[],"repository_observations":[],"catalog_revision":uuid::Uuid::new_v4().to_string()});
    fixture.writer.connection.execute(
        "INSERT INTO project_creations(binding,path,project,operation,payload) VALUES(?1,?2,?3,?4,?5)",
        params![fixture.identity.binding_id, offline, pending_project, operation, payload.to_string()],
    ).unwrap();

    let creations = || {
        let mut statement = fixture.writer.connection.prepare(
            "SELECT path,project,operation,payload,done FROM project_creations WHERE binding=?1 ORDER BY path"
        ).unwrap();
        statement
            .query_map([&fixture.identity.binding_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let stored_connections = fixture.associations();
    let stored_creations = creations();
    fixture.assert_discovery(path, &project);
    assert_eq!(fixture.associations(), stored_connections);
    assert_eq!(creations(), stored_creations);
}
