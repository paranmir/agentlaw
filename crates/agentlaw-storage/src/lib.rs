//! Canonical per-unit Markdown and journal-independent, redo-only publication.
//! Readers and writers sharing a local root cooperate through an OS file lock.
//! Power-loss durability is deliberately NOT asserted by this implementation.
pub mod acquire;
mod binding;
pub use binding::{binding_identity, BindingKey};
pub mod catalog {
    //! Project catalog state and redirect graph validation.
    use super::{validate_id, Error, Mutation, Result, Store, Value};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum State<'a> {
        Active,
        Archived,
        Redirect(&'a str),
    }

    impl State<'_> {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Active => "active",
                Self::Archived => "archived",
                Self::Redirect(_) => "redirect",
            }
        }
    }

    pub fn state(record: &Value) -> Result<State<'_>> {
        let target = record.get("redirect_to");
        match (record.get("state").and_then(Value::as_str), target) {
            (None, None) if record.get("state").is_none() => Ok(State::Active),
            (Some("active"), None) => Ok(State::Active),
            (Some("archived"), None) => Ok(State::Archived),
            (Some("redirect"), Some(target)) => {
                let target = target
                    .as_str()
                    .ok_or_else(|| Error::Corrupt("project redirect target".into()))?;
                validate_id(target)?;
                Ok(State::Redirect(target))
            }
            _ => Err(Error::Corrupt("invalid project catalog state".into())),
        }
    }

    pub struct Catalog {
        records: BTreeMap<String, Value>,
        terminals: BTreeMap<String, String>,
    }

    impl Catalog {
        pub fn new(records: Vec<Value>) -> Result<Self> {
            let mut by_id = BTreeMap::new();
            for record in records {
                let id = record["project_id"]
                    .as_str()
                    .ok_or_else(|| Error::Corrupt("catalog identity".into()))?;
                validate_id(id)?;
                state(&record)?;
                if by_id.insert(id.to_owned(), record).is_some() {
                    return Err(Error::Corrupt("duplicate catalog identity".into()));
                }
            }
            let mut terminals = BTreeMap::<String, String>::new();
            for start in by_id.keys() {
                let mut visited = BTreeSet::new();
                let mut cursor = start.as_str();
                let terminal = loop {
                    if let Some(terminal) = terminals.get(cursor) {
                        break terminal.clone();
                    }
                    if !visited.insert(cursor) {
                        return Err(Error::Corrupt("project redirect cycle".into()));
                    }
                    let record = by_id
                        .get(cursor)
                        .ok_or_else(|| Error::Corrupt("missing project redirect target".into()))?;
                    match state(record)? {
                        State::Redirect(target) => cursor = target,
                        _ => break cursor.to_owned(),
                    }
                };
                for id in visited {
                    terminals.insert(id.to_owned(), terminal.clone());
                }
            }
            Ok(Self {
                records: by_id,
                terminals,
            })
        }

        pub fn records(&self) -> &BTreeMap<String, Value> {
            &self.records
        }

        pub fn terminal(&self, id: &str) -> Option<&str> {
            self.terminals.get(id).map(String::as_str)
        }

        pub fn active_terminal<'a>(&'a self, id: &str) -> Option<&'a str> {
            let terminal = self.terminal(id)?;
            (state(&self.records[terminal]).ok()? == State::Active).then_some(terminal)
        }

        pub fn members<'a>(&'a self, terminal: &'a str) -> impl Iterator<Item = &'a str> {
            self.terminals
                .iter()
                .filter(move |(_, resolved)| resolved.as_str() == terminal)
                .map(|(id, _)| id.as_str())
        }
    }

    impl Store {
        pub(super) fn validate_mutation_projects_locked(
            &self,
            mutations: &[Mutation],
        ) -> Result<()> {
            let projects: BTreeSet<_> = mutations
                .iter()
                .flat_map(|mutation| mutation.unit.heads())
                .flat_map(|head| {
                    [
                        head.metadata["applicability"]["project_id"].as_str(),
                        head.metadata["origin"]["project_id"].as_str(),
                    ]
                })
                .flatten()
                .collect();
            for project in projects {
                match self.read_catalog_locked(project) {
                    Ok(record) if state(&record)? != State::Active => {
                        return Err(Error::ProjectScopeChanged)
                    }
                    Ok(_) => {}
                    // Legacy project metadata can exist without a portable record.
                    Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }
}
pub mod codec;
mod current;
mod delta_stream;
pub mod domain;
mod history;
pub mod history_spool;
mod import;
pub mod import_conflict;
mod journal;
pub use journal::JournalWriter;
pub mod journal_repair;
pub mod maintenance;
pub mod persistence;
mod publication;
mod read_set;
pub use published::{EntityKind, PrefixCondition, PrefixMatch, PublicationEvidence};
pub use read_set::{PublicationBasis, ReadSet};
pub mod published;
mod recovery;
pub mod resource;
pub mod sync;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("prepared project scope changed")]
    ProjectScopeChanged,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot read canonical source {path}: {source}")]
    SourceRead {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot delete memory: {0}")]
    DeletionBlocked(&'static str),
    #[error("publication invariant failed: {0}")]
    PublicationInvariant(&'static str),
    #[error("cannot confirm the publication decision: {0}")]
    PublicationDecisionIo(Box<Error>),
    #[error(transparent)]
    DecidedPublicationRecovery(Box<Error>),
    #[error("current heads changed: {0:?}")]
    HeadsChanged(Vec<String>),
    #[error("external operation: {0}")]
    ExternalOperation(String),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("journal: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("corrupt/unsupported canonical data: {0}")]
    Corrupt(String),
    #[error("local recall spool: {0}")]
    LocalRecallSpool(Box<Error>),
    #[error("local recall epoch: {0}")]
    LocalRecallEpoch(Box<Error>),
    #[error("source recovery required: {0}")]
    RecoveryRequired(String),
    #[error("all current heads changed: {0}")]
    Stale(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("prefix selection changed at condition {index}: {actual:?}")]
    PrefixSelection { index: usize, actual: PrefixMatch },
    #[error("bounded in-memory operation exceeded; spool adapter required")]
    Capacity,
    #[error("insufficient_resource: {resource} needs {required} bytes; {available} available")]
    InsufficientResource {
        resource: String,
        required: u64,
        available: u64,
    },
    #[error("resource capacity could not be measured: {0}")]
    ResourceUnknown(String),
    #[error("this canonical root is already pinned to another machine-local control directory; explicit recovery/rebinding is required")]
    LocalBindingMismatch,
    #[error("published-change coverage is unavailable or belongs to a different source epoch; rebuild is required")]
    CoverageLost,
    #[error("cancelled before canonical decision; source unchanged")]
    CancelledBeforeDecision,
    #[error("injected publication interruption at {0:?}")]
    Interrupted(FaultPoint),
}
impl Error {
    /// The original cause of a failure while completing a durable publication decision.
    pub fn decided_recovery_cause(&self) -> Option<&Self> {
        match self {
            Self::DecidedPublicationRecovery(cause) => Some(cause),
            _ => None,
        }
    }

    fn local_recall_spool(error: impl Into<Error>) -> Self {
        Self::LocalRecallSpool(Box::new(error.into()))
    }

    fn without_recall_origin(self) -> Self {
        match self {
            Self::LocalRecallSpool(error) | Self::LocalRecallEpoch(error) => *error,
            error => error,
        }
    }
}
fn check_catalog_cancellation(cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Acquire)) {
        return Err(Error::CancelledBeforeDecision);
    }
    Ok(())
}

pub fn validate_id(id: &str) -> Result<()> {
    let u = uuid::Uuid::parse_str(id).map_err(|_| Error::Corrupt("UUID".into()))?;
    if u.get_version_num() != 4 || u.get_variant() != uuid::Variant::RFC4122 || u.to_string() != id
    {
        return Err(Error::Corrupt("noncanonical UUIDv4".into()));
    }
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Head {
    pub metadata: Value,
    pub body: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CurrentUnit {
    pub entity_id: String,
    pub entity_type: String,
    pub state: UnitState,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum UnitState {
    Deleted {
        deletion_change_id: String,
    },
    Live {
        heads: Vec<Head>,
    },
    Redirect {
        redirect_to: String,
        consolidation_change_id: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mutation {
    pub unit: CurrentUnit,
    pub expected_versions: Vec<String>,
    pub evidence: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionRef {
    pub memory_id: String,
    pub observed_version: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedCurrent {
    pub requested_id: String,
    pub redirect_path: Vec<String>,
    pub current: CurrentUnit,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Durability {
    FileSyncedProcessCrashProtocolPowerLossUnverified,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublishReceipt {
    pub operation_id: String,
    pub generation: u64,
    pub references: Vec<VersionRef>,
    pub durability: Durability,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultPoint {
    Prepared,
    DirtyFence,
    Decision,
    Installed(usize),
    Published,
    Journal,
    Clean,
}
impl CurrentUnit {
    pub fn heads(&self) -> &[Head] {
        match &self.state {
            UnitState::Live { heads } => heads,
            _ => &[],
        }
    }
    pub fn references(&self) -> Result<Vec<VersionRef>> {
        self.heads()
            .iter()
            .map(|h| {
                Ok(VersionRef {
                    memory_id: self.entity_id.clone(),
                    observed_version: version(self, h)?,
                })
            })
            .collect()
    }
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.entity_id)?;
        if !matches!(self.entity_type.as_str(), "memory" | "learned_procedure") {
            return Err(Error::Corrupt("entity type".into()));
        }
        let mut ids = BTreeSet::new();
        match &self.state {
            UnitState::Deleted { deletion_change_id } => {
                if self.entity_type != "memory" {
                    return Err(Error::Corrupt("only memories can be deleted".into()));
                }
                validate_id(deletion_change_id)?;
            }
            UnitState::Live { heads } => {
                domain::NonEmptyHeads::new(heads.clone())?;
                if heads.is_empty() {
                    return Err(Error::Corrupt("empty heads".into()));
                }
                for h in heads {
                    let id = change_id(h)?;
                    validate_id(id)?;
                    if !ids.insert(id) {
                        return Err(Error::Corrupt("duplicate head".into()));
                    }
                    for key in ["applicability", "origin"] {
                        if !h.metadata[key].is_object() {
                            return Err(Error::Corrupt(format!("missing {key}")));
                        }
                    }
                    if !h.metadata["recorded_at_ms"].is_i64() {
                        return Err(Error::Corrupt("timestamp".into()));
                    }
                    validate_id(
                        h.metadata["origin"]["machine_id"]
                            .as_str()
                            .ok_or_else(|| Error::Corrupt("origin machine identity".into()))?,
                    )?;
                    if self.entity_type == "memory" {
                        domain::validate_memory_metadata(&h.metadata)?;
                    }
                }
            }
            UnitState::Redirect {
                redirect_to,
                consolidation_change_id,
            } => {
                validate_id(redirect_to)?;
                validate_id(consolidation_change_id)?;
                if redirect_to == &self.entity_id {
                    return Err(Error::Corrupt("self redirect".into()));
                }
            }
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let id_key = if self.entity_type == "memory" {
            "memory_id"
        } else {
            "procedure_id"
        };
        let mut state = json!({"entity_type":self.entity_type,id_key:self.entity_id});
        let mut frames = Vec::new();
        match &self.state {
            UnitState::Deleted { deletion_change_id } => {
                state["state"] = json!("deleted");
                state["deletion_change_id"] = json!(deletion_change_id);
            }
            UnitState::Live { heads } => {
                state["state"] = json!("live");
                state["current_heads"] =
                    json!(heads.iter().map(|h| &h.metadata).collect::<Vec<_>>());
                for h in heads {
                    frames.push(codec::Frame {
                        kind: if self.entity_type == "memory" {
                            "body"
                        } else {
                            "instructions"
                        }
                        .into(),
                        key: change_id(h)?.into(),
                        payload: h.body.as_bytes().to_vec(),
                    });
                }
            }
            UnitState::Redirect {
                redirect_to,
                consolidation_change_id,
            } => {
                state["state"] = json!("redirect");
                state["redirect_to"] = json!(redirect_to);
                state["consolidation_change_id"] = json!(consolidation_change_id);
            }
        }
        frames.insert(
            0,
            codec::Frame {
                kind: "state".into(),
                key: self.entity_id.clone(),
                payload: serde_json::to_vec(&state)?,
            },
        );
        let mut out = Vec::new();
        codec::write("current", &frames, &mut out)?;
        Ok(out)
    }
    pub fn decode(r: &mut impl std::io::BufRead) -> Result<Self> {
        codec::assemble_current(codec::read("current", r)?)
    }
}
fn change_id(h: &Head) -> Result<&str> {
    h.metadata["change_id"]
        .as_str()
        .ok_or_else(|| Error::Corrupt("change id".into()))
}
pub fn version(unit: &CurrentUnit, head: &Head) -> Result<String> {
    version_stream(
        unit,
        head,
        head.body.len() as u64,
        &mut std::io::Cursor::new(head.body.as_bytes()),
    )
}
fn version_stream(
    unit: &CurrentUnit,
    head: &Head,
    body_bytes: u64,
    body: &mut impl Read,
) -> Result<String> {
    let mut metadata = head.metadata.clone();
    for key in ["relations", "work_targets", "evidence_memory_ids"] {
        if let Some(items) = metadata.get_mut(key).and_then(Value::as_array_mut) {
            let mut keyed = items
                .iter()
                .map(|v| Ok((codec::canonical_json(v)?, v.clone())))
                .collect::<Result<Vec<_>>>()?;
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            *items = keyed.into_iter().map(|(_, v)| v).collect();
        }
    }
    let meta = codec::canonical_json(
        &json!({"entity_id":unit.entity_id,"entity_type":unit.entity_type,"head":metadata}),
    )?;
    let mut hash = Sha256::new();
    for bytes in [b"agentlaw-state-v1".as_slice(), meta.as_slice()] {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    hash.update(body_bytes.to_be_bytes());
    let copied = std::io::copy(body, &mut hash)?;
    if copied != body_bytes {
        return Err(Error::Corrupt(
            "body length changed during version calculation".into(),
        ));
    }
    let mut bytes = uuid::Uuid::parse_str(change_id(head)?)
        .map_err(|_| Error::Corrupt("change UUID".into()))?
        .as_bytes()
        .to_vec();
    bytes.extend_from_slice(&hash.finalize());
    Ok(format!("av1.{}", URL_SAFE_NO_PAD.encode(bytes)))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Target {
    path: String,
    expected: Option<String>,
    image: String,
    digest: String,
    append: Option<AppendPlan>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AppendPlan {
    offset: u64,
    prefix_digest: String,
    old_trailer: Vec<u8>,
    target_length: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    imported: bool,
    root: String,
    operation_id: String,
    request_digest: String,
    prior_generation: u64,
    receipt: PublishReceipt,
    targets: Vec<Target>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Fence {
    generation: u64,
    operation_id: Option<String>,
    manifest_digest: Option<String>,
}
fn load_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let envelope = codec::parse_json(&fs::read(path)?)?;
    let bytes = envelope["payload"]
        .as_str()
        .ok_or_else(|| Error::Corrupt("record payload".into()))?
        .as_bytes();
    if envelope["digest"] != codec::digest(bytes) {
        return Err(Error::Corrupt("record digest".into()));
    }
    Ok(serde_json::from_value(codec::parse_json(bytes)?)?)
}

pub struct Store {
    root: PathBuf,
    local: PathBuf,
    coordination: PathBuf,
}
fn local_coordination(local: &Path) -> PathBuf {
    local.parent().unwrap_or(local).join("source-coordination")
}
impl Store {
    /// Keep this binding's journal writer open until the returned guard is dropped.
    pub fn hold_journal_writer(&self) -> Result<JournalWriter> {
        let _gate = self.lock_shared()?;
        journal::hold(&self.local)
    }
    /// Retry a failed journal keeper under the source write gate.
    pub fn retry_journal_writer(&self, writer: &JournalWriter) -> Result<()> {
        let _gate = self.lock_unchecked()?;
        writer.retry(&self.local)
    }
    /// Existing source/control state only: never bootstrap, migrate, recover, or publish.
    /// Diagnostic audits may create disposable local streaming spools.
    pub fn open_read_only(root: impl AsRef<Path>, local: impl AsRef<Path>) -> Result<Self> {
        let coordination = local_coordination(local.as_ref());
        Self::open_read_only_with_coordination(root, local, coordination)
    }
    pub fn open_read_only_with_coordination(
        root: impl AsRef<Path>,
        local: impl AsRef<Path>,
        coordination: impl AsRef<Path>,
    ) -> Result<Self> {
        let s = Self {
            root: fs::canonicalize(root)?,
            local: fs::canonicalize(local)?,
            coordination: coordination.as_ref().to_path_buf(),
        };
        s.check_local_binding(false)?;
        let _gate = s.lock()?;
        s.validate_format()?;
        s.ensure_clean()?;
        let epoch: String = s.load(&s.local.join("source-epoch"))?;
        validate_id(&epoch)?;
        Ok(s)
    }
    /// Read an existing binding's epoch without opening or changing source state.
    pub fn read_source_epoch(local: impl AsRef<Path>) -> Result<String> {
        let epoch: String = load_record(&local.as_ref().join("source-epoch"))?;
        validate_id(&epoch)?;
        Ok(epoch)
    }
    pub fn local_root(&self) -> &Path {
        &self.local
    }
    pub fn coordination_root(&self) -> &Path {
        &self.coordination
    }
    pub fn open(root: impl AsRef<Path>, local: impl AsRef<Path>) -> Result<Self> {
        let coordination = local_coordination(local.as_ref());
        Self::open_with_coordination(root, local, coordination)
    }
    pub fn open_with_coordination(
        root: impl AsRef<Path>,
        local: impl AsRef<Path>,
        coordination: impl AsRef<Path>,
    ) -> Result<Self> {
        fs::create_dir_all(root.as_ref())?;
        fs::create_dir_all(local.as_ref())?;
        let s = Self {
            root: fs::canonicalize(root)?,
            local: fs::canonicalize(local)?,
            coordination: coordination.as_ref().to_path_buf(),
        };
        s.register_local_binding()?;
        let _lock = s.lock()?;
        if !s.local.join("source-fence").exists() {
            if s.root.join("current").exists() || s.root.join("history").exists() {
                return Err(Error::RecoveryRequired(
                    "existing source without fence; explicit validation/import needed".into(),
                ));
            }
            if !s.root.join("format.md").exists() {
                let mut bytes = Vec::new();
                codec::write(
                    "format",
                    &[codec::Frame {
                        kind: "format".into(),
                        key: "root".into(),
                        payload: br#"{"format_version":1}"#.to_vec(),
                    }],
                    &mut bytes,
                )?;
                install(&s.root.join("format.md"), &bytes)?;
            }
            if !s.root.join(".gitattributes").exists() {
                install(
                    &s.root.join(".gitattributes"),
                    b"/format.md -text\n/current/** -text\n/history/** -text\n/catalog/** -text\n",
                )?;
            }
            s.record(
                &s.local.join("source-fence"),
                &Fence {
                    generation: 0,
                    operation_id: None,
                    manifest_digest: None,
                },
            )?;
        }
        s.validate_format()?;
        s.ensure_epoch()?;
        s.resume_journal_repair_locked()?;
        // Current reads do not depend on a surviving ledger database. The
        // read-only port reports CoverageLost if the ledger cannot be opened.
        if s.local.join("journal.sqlite").exists() {
            let _ = journal::open(&s.local.join("journal.sqlite"));
        }
        s.recover_locked()?;
        drop(_lock);
        s.automatic_maintenance();
        Ok(s)
    }
    /// Explicitly attach portable source after scanning its framing and current state.
    /// This is not a clone-identity decision and does not transfer pending local state.
    pub fn attach_existing(root: impl AsRef<Path>, local: impl AsRef<Path>) -> Result<Self> {
        let coordination = local_coordination(local.as_ref());
        Self::attach_existing_with_coordination(root, local, coordination)
    }
    pub fn attach_existing_with_coordination(
        root: impl AsRef<Path>,
        local: impl AsRef<Path>,
        coordination: impl AsRef<Path>,
    ) -> Result<Self> {
        fs::create_dir_all(local.as_ref())?;
        let s = Self {
            root: fs::canonicalize(root)?,
            local: fs::canonicalize(local)?,
            coordination: coordination.as_ref().to_path_buf(),
        };
        s.register_local_binding()?;
        let gate = s.lock()?;
        s.validate_format()?;
        s.ensure_epoch()?;
        if s.local.join("source-fence").exists() && !s.local.join("validation-required").exists() {
            s.recover_locked()?;
            return Ok(s);
        }
        s.record(&s.local.join("validation-required"), &true)?;
        if !s.local.join("source-fence").exists() {
            s.record(
                &s.local.join("source-fence"),
                &Fence {
                    generation: 0,
                    operation_id: None,
                    manifest_digest: None,
                },
            )?;
        }
        drop(gate);
        let report = s.audit_source()?;
        let _gate = s.lock()?;
        if s.generation_for_audit()? != report.source_position.sequence {
            return Err(Error::Stale(
                "source changed during attachment audit".into(),
            ));
        }
        fs::remove_file(s.local.join("validation-required"))?;
        use persistence::Persistence;
        persistence::PlatformPersistence.sync_namespace(&s.local)?;
        Ok(s)
    }
    fn ensure_epoch(&self) -> Result<()> {
        let path = self.local.join("source-epoch");
        if path.exists() {
            let id: String = self.load(&path)?;
            validate_id(&id)
        } else {
            self.record(&path, &uuid::Uuid::new_v4().to_string())
        }
    }
    pub fn published_reader(&self) -> published::PublishedReader<'_> {
        published::PublishedReader { store: self }
    }
    pub fn owned_published_reader(&self) -> published::OwnedPublishedReader {
        published::OwnedPublishedReader {
            store: Store {
                root: self.root.clone(),
                local: self.local.clone(),
                coordination: self.coordination.clone(),
            },
        }
    }
    fn validate_format(&self) -> Result<()> {
        Self::validate_existing_format(&self.root)
    }
    pub fn validate_existing_format(root: &Path) -> Result<()> {
        let file = File::open(root.join("format.md"))
            .map_err(|_| Error::Corrupt("not an Agentlaw source: format.md required".into()))?;
        let frames = codec::read("format", &mut BufReader::new(file))?;
        if frames.len() != 1
            || frames[0].kind != "format"
            || frames[0].key != "root"
            || codec::parse_json(&frames[0].payload)? != json!({"format_version":1})
        {
            return Err(Error::Corrupt("unsupported source format".into()));
        }
        Ok(())
    }
    fn register_local_binding(&self) -> Result<()> {
        self.check_local_binding(true)
    }
    fn check_local_binding(&self, create: bool) -> Result<()> {
        if !self.coordination.is_absolute() {
            return Err(Error::RecoveryRequired(
                "source coordination directory must be absolute".into(),
            ));
        }
        let identity = binding::path_identity(&self.root);
        let source_key = codec::digest(identity.as_bytes());
        let dir = self.coordination.join(&source_key);
        if create {
            fs::create_dir_all(&dir)?;
        }
        let guard = OpenOptions::new()
            .create(create)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("binding.lock"))?;
        guard.lock_exclusive()?;
        let record = dir.join("binding.json");
        let binding = binding::path_identity(&self.local);
        if record.exists() {
            let old: String = self.load(&record)?;
            if old != binding {
                return Err(Error::LocalBindingMismatch);
            }
        } else if create {
            self.record(&record, &binding)?;
        } else {
            return Err(Error::RecoveryRequired("local binding missing".into()));
        }
        Ok(())
    }
    pub fn publish_catalog(
        &self,
        operation_id: &str,
        project_id: &str,
        payload: Value,
    ) -> Result<PublishReceipt> {
        self.publish_catalog_revision(operation_id, project_id, payload, None, None)
    }
    pub fn publish_catalog_update(
        &self,
        operation_id: &str,
        project_id: &str,
        payload: Value,
        expected_generation: u64,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<PublishReceipt> {
        self.publish_catalog_revision(
            operation_id,
            project_id,
            payload,
            Some(expected_generation),
            Some(cancel),
        )
    }
    fn publish_catalog_revision(
        &self,
        operation_id: &str,
        project_id: &str,
        payload: Value,
        expected_generation: Option<u64>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<PublishReceipt> {
        validate_id(operation_id)?;
        validate_id(project_id)?;
        if payload["project_id"] != project_id {
            return Err(Error::Corrupt("catalog identity".into()));
        }
        let dir = self.local.join("recovery").join(operation_id);
        fs::create_dir_all(&dir)?;
        let operation = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("execution.lock"))?;
        operation.lock_exclusive()?;
        let _admission = self.admission_lock()?;
        let _l = self.lock()?;
        self.recover_locked()?;
        let prior = self.ensure_clean()?;
        let request_digest = codec::digest(&codec::canonical_json(&payload)?);
        let dir = self.local.join("recovery").join(operation_id);
        if dir.join("manifest").exists() {
            let m: Manifest = self.load(&dir.join("manifest"))?;
            if m.request_digest != request_digest {
                return Err(Error::Corrupt("catalog operation reused".into()));
            }
            if dir.join("published").exists() {
                return Ok(m.receipt);
            }
            if m.prior_generation != prior {
                return Err(Error::Stale("catalog prepared source changed".into()));
            }
            for target in &m.targets {
                if hash_file(&self.safe_path(&target.path)?)? != target.expected {
                    return Err(Error::Stale(target.path.clone()));
                }
            }
            let digest = codec::digest(&fs::read(dir.join("manifest"))?);
            self.check_decision_capacity(&dir, &m.targets, None)?;
            check_catalog_cancellation(cancel)?;
            self.record(
                &self.local.join("source-fence"),
                &Fence {
                    generation: prior,
                    operation_id: Some(operation_id.into()),
                    manifest_digest: Some(digest.clone()),
                },
            )?;
            self.check_cancel_before_decision(cancel, prior)?;
            self.record(&dir.join("decision"), &digest)?;
            self.redo(&dir, &m, None)?;
            return Ok(m.receipt);
        }
        self.admit_bytes(operation_id, resource::serialized_bytes(&payload)?, None)?;
        let path = format!("catalog/projects/{}/{}.md", &project_id[..2], project_id);
        if expected_generation.is_some_and(|generation| generation != prior) {
            return Err(Error::Stale("catalog source changed".into()));
        }
        let mut records = self.list_catalog_locked()?;
        if let Some(current) = records
            .iter_mut()
            .find(|record| record["project_id"] == project_id)
        {
            if expected_generation.is_none() {
                return Err(Error::Stale(
                    "catalog exists; explicit update required".into(),
                ));
            }
            *current = payload.clone();
        } else if expected_generation.is_some() {
            return Err(Error::NotFound(project_id.to_owned()));
        } else {
            records.push(payload.clone());
        }
        catalog::Catalog::new(records)?;
        check_catalog_cancellation(cancel)?;
        fs::create_dir_all(&dir)?;
        let mut bytes = Vec::new();
        codec::write(
            "catalog",
            &[codec::Frame {
                kind: "project".into(),
                key: project_id.into(),
                payload: serde_json::to_vec(&payload)?,
            }],
            &mut bytes,
        )?;
        let mut targets = Vec::new();
        self.prepare_target(&dir, &mut targets, path, bytes)?;
        let receipt = PublishReceipt {
            operation_id: operation_id.into(),
            generation: prior.checked_add(1).ok_or(Error::Capacity)?,
            references: vec![],
            durability: Durability::FileSyncedProcessCrashProtocolPowerLossUnverified,
        };
        let m = Manifest {
            imported: false,
            root: self.root.to_string_lossy().into(),
            operation_id: operation_id.into(),
            request_digest,
            prior_generation: prior,
            receipt: receipt.clone(),
            targets,
        };
        self.record(&dir.join("manifest"), &m)?;
        self.check_decision_capacity(&dir, &m.targets, None)?;
        let md = codec::digest(&fs::read(dir.join("manifest"))?);
        check_catalog_cancellation(cancel)?;
        self.record(
            &self.local.join("source-fence"),
            &Fence {
                generation: prior,
                operation_id: Some(operation_id.into()),
                manifest_digest: Some(md.clone()),
            },
        )?;
        self.check_cancel_before_decision(cancel, prior)?;
        self.record(&dir.join("decision"), &md)?;
        self.redo(&dir, &m, None)?;
        Ok(receipt)
    }
    pub fn read_catalog(&self, project_id: &str) -> Result<Value> {
        validate_id(project_id)?;
        let _l = self.lock()?;
        self.ensure_clean()?;
        self.read_catalog_locked(project_id)
    }
    fn read_catalog_locked(&self, project_id: &str) -> Result<Value> {
        validate_id(project_id)?;
        let p = self.safe_path(&format!(
            "catalog/projects/{}/{}.md",
            &project_id[..2],
            project_id
        ))?;
        let frames = codec::read("catalog", &mut BufReader::new(File::open(p)?))?;
        if frames.len() != 1 || frames[0].key != project_id {
            return Err(Error::Corrupt("catalog cardinality/identity".into()));
        }
        let value = codec::parse_json(&frames[0].payload)?;
        if value["project_id"] != project_id {
            return Err(Error::Corrupt("catalog identity".into()));
        }
        catalog::state(&value)?;
        Ok(value)
    }
    pub fn list_catalog(&self) -> Result<Vec<Value>> {
        let _l = self.lock()?;
        self.ensure_clean()?;
        self.list_catalog_locked()
    }
    fn list_catalog_locked(&self) -> Result<Vec<Value>> {
        let shards = match fs::read_dir(self.safe_path("catalog/projects")?) {
            Ok(shards) => shards,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut result = Vec::new();
        for shard in shards {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                return Err(Error::Corrupt("catalog shard".into()));
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                if entry.path().extension().is_some_and(|e| e == "tmp") {
                    continue;
                }
                let path = entry.path();
                let id = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .ok_or_else(|| Error::Corrupt("catalog filename".into()))?;
                validate_id(id)?;
                if self.safe_path(&format!("catalog/projects/{}/{}.md", &id[..2], id))? != path {
                    return Err(Error::Corrupt("catalog path identity".into()));
                }
                result.push(self.read_catalog_locked(id)?);
                if result.len() > 100_000 {
                    return Err(Error::Capacity);
                }
            }
        }
        Ok(result)
    }
    fn lock(&self) -> Result<File> {
        journal::ensure_ready(&self.local)?;
        let f = self.lock_unchecked()?;
        journal::ensure_ready(&self.local)?;
        Ok(f)
    }
    fn lock_unchecked(&self) -> Result<File> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.local.join("source.lock"))?;
        f.lock_exclusive()?;
        Ok(f)
    }
    fn lock_shared(&self) -> Result<File> {
        journal::ensure_ready(&self.local)?;
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.local.join("source.lock"))?;
        FileExt::lock_shared(&f)?;
        journal::ensure_ready(&self.local)?;
        Ok(f)
    }
    fn writer_id(&self) -> Result<String> {
        let path = self.local.join("writer-id");
        if path.exists() {
            let id: String = self.load(&path)?;
            validate_id(&id)?;
            Ok(id)
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            self.record(&path, &id)?;
            Ok(id)
        }
    }
    fn record(&self, path: &Path, value: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        let envelope =
            json!({"digest":codec::digest(&bytes),"payload":String::from_utf8(bytes).unwrap()});
        install(path, &serde_json::to_vec(&envelope)?)
    }
    fn load<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Result<T> {
        load_record(path)
    }
    fn fence(&self) -> Result<Fence> {
        let path = self.local.join("source-fence");
        self.load(&path).map_err(|error| match error {
            Error::Json(_) | Error::Corrupt(_) => Error::Corrupt(format!(
                "source fence is corrupt: {}: {error}",
                path.display()
            )),
            other => other,
        })
    }
    fn ensure_clean(&self) -> Result<u64> {
        if self.local.join("validation-required").exists() {
            return Err(Error::RecoveryRequired(
                "initial source integrity audit has not completed".into(),
            ));
        }
        self.generation_for_audit()
    }
    fn generation_for_audit(&self) -> Result<u64> {
        let f = self.fence()?;
        if f.operation_id.is_some() {
            return Err(Error::RecoveryRequired("unfinished publication".into()));
        }
        Ok(f.generation)
    }
    fn relative(unit: &CurrentUnit) -> String {
        format!(
            "current/{}/{}/{}.md",
            if unit.entity_type == "memory" {
                "memory"
            } else {
                "procedure"
            },
            &unit.entity_id[..2],
            unit.entity_id
        )
    }
    pub fn recover(&self) -> Result<()> {
        let _l = self.lock()?;
        self.recover_locked()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoricalState {
    pub metadata: Value,
    pub body: String,
    pub evidence: String,
    pub delta: Value,
}
fn change_frames(
    entity: &str,
    id: &str,
    metadata: &Value,
    evidence: &str,
    delta: Option<Vec<u8>>,
) -> Result<Vec<codec::Frame>> {
    let mut components = vec![
        (
            "metadata",
            "change_metadata_chunk",
            serde_json::to_vec(metadata)?,
        ),
        ("evidence", "evidence_chunk", evidence.as_bytes().to_vec()),
    ];
    if let Some(bytes) = delta {
        components.insert(1, ("delta", "delta_chunk", bytes));
    }
    let mut desc = json!({"change_id":id,"entity_id":entity});
    let mut frames = Vec::new();
    for (name, ty, bytes) in components {
        let chunks = chunks(&bytes)?;
        desc[name] = component(&bytes, chunks.len())?;
        for (i, payload) in chunks.into_iter().enumerate() {
            frames.push(codec::Frame {
                kind: ty.into(),
                key: format!("{id}.{i}"),
                payload,
            });
        }
    }
    frames.insert(
        0,
        codec::Frame {
            kind: "change_descriptor".into(),
            key: id.into(),
            payload: serde_json::to_vec(&desc)?,
        },
    );
    Ok(frames)
}
fn deletion_digest(entity: &str, change: &str) -> Result<String> {
    validate_id(entity)?;
    validate_id(change)?;
    let memory = uuid::Uuid::parse_str(entity).unwrap();
    let change = uuid::Uuid::parse_str(change).unwrap();
    let mut hash = Sha256::new();
    for bytes in [
        b"agentlaw-memory-deleted-v1".as_slice(),
        memory.as_bytes(),
        change.as_bytes(),
    ] {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn deleted_state(entity: &str, id: &str) -> Value {
    json!({"entity_type":"memory","memory_id":entity,"state":"deleted","deletion_change_id":id})
}
fn validate_deletion(entity: &str, id: &str, m: &Value) -> Result<()> {
    if m["operation_kind"] != "delete_memory"
        || m["entity_type"] != "memory"
        || m["entity_id"] != entity
        || m["change_id"] != id
        || m["metadata_after"] != deleted_state(entity, id)
        || m["result_state_digest"] != deletion_digest(entity, id)?
        || m["parent_change_ids"].as_array().is_none_or(Vec::is_empty)
        || [
            "delta",
            "delta_base_id",
            "result_body_sha256",
            "result_body_bytes",
            "observed_version",
        ]
        .iter()
        .any(|key| m.get(key).is_some())
    {
        return Err(Error::Corrupt("invalid deletion history".into()));
    }
    Ok(())
}
fn parent_owners(old: &[&CurrentUnit]) -> Result<Vec<Value>> {
    let mut owners = Vec::new();
    for unit in old {
        if let UnitState::Deleted { deletion_change_id } = &unit.state {
            owners.push(json!({"entity_id":unit.entity_id,"change_id":deletion_change_id}));
        }
        for head in unit.heads() {
            owners.push(json!({"entity_id":unit.entity_id,"change_id":change_id(head)?}));
        }
    }
    Ok(owners)
}
fn deletion_frames(
    entity: &str,
    id: &str,
    old: &[&CurrentUnit],
    evidence: &str,
    writer: &str,
) -> Result<Vec<codec::Frame>> {
    let owners = parent_owners(old)?;
    let metadata = json!({"operation_kind":"delete_memory","entity_type":"memory","entity_id":entity,"change_id":id,"parent_change_ids":owners.iter().map(|owner| &owner["change_id"]).collect::<Vec<_>>(),"parent_owners":owners,"metadata_after":deleted_state(entity,id),"result_state_digest":deletion_digest(entity,id)?,"recorded_at_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|_|Error::Corrupt("system clock".into()))?.as_millis() as i64,"origin":{"writer_id":writer}});
    validate_deletion(entity, id, &metadata)?;
    change_frames(entity, id, &metadata, evidence, None)
}
fn history_frames(
    unit: &CurrentUnit,
    head: &Head,
    old: &[&CurrentUnit],
    evidence: &str,
) -> Result<Vec<codec::Frame>> {
    let id = change_id(head)?;
    let parents: Vec<_> = old
        .iter()
        .flat_map(|u| u.heads().iter().map(move |h| (*u, h)))
        .collect();
    let mut candidates = parents
        .iter()
        .map(|(_, p)| {
            Ok((
                serde_json::to_vec(&splice(&p.body, &head.body))?,
                change_id(p)?.to_owned(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    candidates.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then(a.1.cmp(&b.1)));
    let delta = candidates
        .first()
        .map(|c| c.0.clone())
        .unwrap_or(serde_json::to_vec(&splice("", &head.body))?);
    let owners = parent_owners(old)?;
    let sources: BTreeSet<_> = old.iter().map(|unit| &unit.entity_id).collect();
    let operation = if sources.len() > 1 {
        "consolidate"
    } else if sources.is_empty() {
        "create"
    } else {
        "evolve"
    };
    let mut metadata = json!({
        "entity_id":unit.entity_id, "entity_type":unit.entity_type, "change_id":id,
        "operation_kind":operation, "parent_owners":owners,
        "parent_change_ids":owners.iter().map(|owner| &owner["change_id"]).collect::<Vec<_>>(),
        "metadata_after":head.metadata, "result_body_bytes":head.body.len().to_string(),
        "result_body_sha256":codec::digest(head.body.as_bytes()), "observed_version":version(unit,head)?
    });
    if owners.len() > 1 {
        let base = candidates
            .first()
            .ok_or_else(|| Error::Corrupt("live result requires a live delta base".into()))?;
        metadata["delta_base_id"] = json!(base.1);
    }
    if sources.len() > 1 {
        metadata["source_identity_ids"] = json!(sources);
    }
    let mut frames = change_frames(&unit.entity_id, id, &metadata, evidence, Some(delta))?;
    let cb = head.body.as_bytes();
    let cm = serde_json::to_vec(&head.metadata)?;
    let bc = chunks(cb)?;
    let mc = chunks(&cm)?;
    frames.push(codec::Frame{kind:"checkpoint_descriptor".into(),key:id.into(),payload:serde_json::to_vec(&json!({"change_id":id,"observed_version":version(unit,head)?,"metadata":component(&cm,mc.len())?,"body":component(cb,bc.len())?}))?});
    for (ty, parts) in [
        ("checkpoint_metadata_chunk", mc),
        ("checkpoint_body_chunk", bc),
    ] {
        for (i, payload) in parts.into_iter().enumerate() {
            frames.push(codec::Frame {
                kind: ty.into(),
                key: format!("{id}.{i}"),
                payload,
            });
        }
    }
    Ok(frames)
}
fn component(bytes: &[u8], count: usize) -> Result<Value> {
    Ok(
        json!({"bytes":bytes.len().to_string(),"sha256":codec::digest(bytes),"chunks":u32::try_from(count).map_err(|_|Error::Capacity)?}),
    )
}
fn chunks(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Corrupt("chunk UTF8".into()))?;
    if bytes.is_empty() {
        return Ok(vec![vec![]]);
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let mut end = (start + 1024 * 1024).min(bytes.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(bytes[start..end].to_vec());
        start = end;
    }
    Ok(chunks)
}
/// Deterministic single-splice encoder: maximal unchanged UTF-8 prefix/suffix.
fn splice(base: &str, result: &str) -> Value {
    if base == result {
        return json!({"codec":"utf8-splice-v1","edits":[]});
    }
    let mut prefix = base
        .bytes()
        .zip(result.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !base.is_char_boundary(prefix) || !result.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let mut suffix = base.as_bytes()[prefix..]
        .iter()
        .rev()
        .zip(result.as_bytes()[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while !base.is_char_boundary(base.len() - suffix)
        || !result.is_char_boundary(result.len() - suffix)
    {
        suffix -= 1;
    }
    json!({"codec":"utf8-splice-v1","edits":[{"start_byte":prefix.to_string(),"delete_bytes":(base.len()-prefix-suffix).to_string(),"insert_utf8":&result[prefix..result.len()-suffix]}]})
}
pub fn apply_splice(base: &str, delta: &Value) -> Result<String> {
    if delta["codec"] != "utf8-splice-v1" {
        return Err(Error::Corrupt("delta codec".into()));
    }
    let edits = delta["edits"]
        .as_array()
        .ok_or_else(|| Error::Corrupt("delta edits".into()))?;
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut previous = None;
    for edit in edits {
        let parse = |key: &str| -> Result<usize> {
            let s = edit[key]
                .as_str()
                .ok_or_else(|| Error::Corrupt("delta offset".into()))?;
            if s.len() > 1 && s.starts_with('0') {
                return Err(Error::Corrupt("noncanonical offset".into()));
            }
            let n: u64 = s
                .parse()
                .map_err(|_| Error::Corrupt("offset overflow".into()))?;
            usize::try_from(n).map_err(|_| Error::Capacity)
        };
        let start = parse("start_byte")?;
        let end = start
            .checked_add(parse("delete_bytes")?)
            .ok_or(Error::Capacity)?;
        if start < cursor
            || previous == Some(start)
            || end > base.len()
            || !base.is_char_boundary(start)
            || !base.is_char_boundary(end)
        {
            return Err(Error::Corrupt(
                "overlapping/out-of-range/non-UTF8 splice".into(),
            ));
        }
        out.push_str(&base[cursor..start]);
        out.push_str(
            edit["insert_utf8"]
                .as_str()
                .ok_or_else(|| Error::Corrupt("splice insertion".into()))?,
        );
        cursor = end;
        previous = Some(start);
    }
    out.push_str(&base[cursor..]);
    Ok(out)
}
fn hit(f: Option<FaultPoint>, at: FaultPoint) -> Result<()> {
    if f == Some(at) {
        Err(Error::Interrupted(at))
    } else {
        Ok(())
    }
}
fn hash_file(p: &Path) -> Result<Option<String>> {
    match File::open(p) {
        Ok(mut f) => {
            let mut h = Sha256::new();
            std::io::copy(&mut f, &mut h)?;
            Ok(Some(format!("{:x}", h.finalize())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn install(path: &Path, bytes: &[u8]) -> Result<()> {
    install_reader(path, &mut std::io::Cursor::new(bytes))
}
fn install_reader(path: &Path, input: &mut impl Read) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Corrupt("parent".into()))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".agentlaw-{}.tmp", uuid::Uuid::new_v4()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    std::io::copy(input, &mut f)?;
    f.sync_all()?;
    drop(f);
    // On Windows, std::fs::rename replaces the target even while other
    // handles with delete sharing keep it open.
    use persistence::Persistence;
    persistence::PlatformPersistence.install_replace(&temp, path)?;
    persistence::PlatformPersistence.sync_namespace(parent)?;
    Ok(())
}
