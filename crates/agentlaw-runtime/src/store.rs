//! Per-binding store service, read coordination and mutation lane.

pub mod export;
pub mod identity;
pub mod import_stage;
pub mod lane;
pub mod maintenance;
mod projects {
    //! Project management against a pinned store.
    use crate::protocol::AdminCommand;
    use agentlaw_flows::{
        control::ControlReader, store::LaneCtx, DomainError, RequestControl, Result,
    };
    use agentlaw_storage::{
        catalog::{self, Catalog, State},
        published::{OwnedPublishedReader, SourceReadGuard},
    };
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, BTreeSet};

    fn source(error: agentlaw_storage::Error) -> DomainError {
        use agentlaw_storage::Error;
        let code = match &error {
            Error::Corrupt(_) => "source_corrupt",
            Error::RecoveryRequired(_) | Error::DecidedPublicationRecovery(_) => {
                "recovery_required"
            }
            Error::CancelledBeforeDecision => "cancelled",
            Error::Capacity => "capacity",
            Error::InsufficientResource { .. } => "insufficient_resource",
            Error::ResourceUnknown(_) => "resource_status_unknown",
            Error::Stale(_) => "source_changed",
            _ => "source_operation_failed",
        };
        DomainError::new(code, error.to_string()).with_next_action(
            "Resolve the source storage issue or complete recovery, then run agentlaw project list before retrying.",
        )
    }

    fn project<'a>(catalog: &'a Catalog, id: &str) -> Result<&'a Value> {
        agentlaw_flows::validate_id(id)
            .map_err(|error| DomainError::new("invalid_arguments", error.message))?;
        catalog.records().get(id).ok_or_else(|| {
            DomainError::new(
                "project_not_found",
                "The project ID does not exist in this store.",
            )
        })
    }

    fn state(record: &Value) -> Result<State<'_>> {
        catalog::state(record).map_err(source)
    }

    fn conflict() -> DomainError {
        DomainError::new(
            "project_state_conflict",
            "The requested change requires active project IDs and a distinct merge target.",
        )
        .with_next_action("Run agentlaw project list and choose an applicable project ID.")
    }

    fn impact(
        guard: &SourceReadGuard<'_>,
        catalog: &Catalog,
        filter: Option<&str>,
        control: &RequestControl,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut memory_ids = BTreeMap::<String, BTreeSet<String>>::new();
        let mut cancelled = None;
        let result = guard.visit_current(|unit| {
            if let Err(error) = control.check() {
                cancelled = Some(error);
                return Err(agentlaw_storage::Error::CancelledBeforeDecision);
            }
            if unit.entity_type == "memory" {
                for head in unit.heads() {
                    let scope = &head.metadata["applicability"];
                    if !matches!(scope["scope"].as_str(), Some("project" | "project_machine")) {
                        continue;
                    }
                    if let Some(project) = scope["project_id"]
                        .as_str()
                        .and_then(|id| catalog.terminal(id))
                    {
                        if filter.is_none_or(|id| id == project) {
                            memory_ids
                                .entry(project.to_owned())
                                .or_default()
                                .insert(unit.entity_id.clone());
                        }
                    }
                }
            }
            Ok(())
        });
        if let Some(error) = cancelled {
            return Err(error);
        }
        result.map_err(source)?;
        Ok(memory_ids)
    }

    fn read_catalog(guard: &SourceReadGuard<'_>) -> Result<Catalog> {
        Catalog::new(guard.list_catalog().map_err(source)?).map_err(source)
    }

    pub(super) fn inspect(
        reader: &OwnedPublishedReader,
        control_reader: &ControlReader,
        binding: &str,
        command: AdminCommand,
        control: &RequestControl,
    ) -> Result<Value> {
        control.check()?;
        let guard = reader.read_snapshot().map_err(source)?;
        let catalog = read_catalog(&guard)?;
        match command {
            AdminCommand::ProjectList => {
                let mut paths = BTreeMap::<String, Vec<String>>::new();
                for (path, project) in control_reader.project_associations(binding)? {
                    paths.entry(project).or_default().push(path);
                }
                let memory_ids = impact(&guard, &catalog, None, control)?;
                let mut projects = Vec::new();
                for (id, record) in catalog.records() {
                    let project_state = state(record)?;
                    let mut local_paths = paths.remove(id).unwrap_or_default();
                    local_paths.sort();
                    let name = record["name"].as_str().ok_or_else(|| {
                        source(agentlaw_storage::Error::Corrupt(
                            "project name is missing".into(),
                        ))
                    })?;
                    let mut row = json!({
                        "project_id": id,
                        "name": name,
                        "description": record["description"],
                        "state": project_state.as_str(),
                        "paths": local_paths,
                        "memory_count": memory_ids.get(id).map_or(0, BTreeSet::len),
                    });
                    if let State::Redirect(target) = project_state {
                        row["redirect_to"] = json!(target);
                    }
                    projects.push(row);
                }
                Ok(json!({"projects": projects}))
            }
            AdminCommand::ProjectArchive { project_id, .. } => {
                if state(project(&catalog, &project_id)?)? != State::Active {
                    return Err(conflict());
                }
                let ids = impact(&guard, &catalog, Some(&project_id), control)?
                    .remove(&project_id)
                    .unwrap_or_default();
                Ok(
                    json!({"status":"confirmation_required", "project_id":project_id, "memory_ids":ids}),
                )
            }
            AdminCommand::ProjectMerge { source, target, .. } => {
                let original = project(&catalog, &source)?;
                let target_record = project(&catalog, &target)?;
                if source == target
                    || state(original)? != State::Active
                    || state(target_record)? != State::Active
                {
                    return Err(conflict());
                }
                let ids = impact(&guard, &catalog, Some(&source), control)?
                    .remove(&source)
                    .unwrap_or_default();
                Ok(
                    json!({"status":"confirmation_required", "source":source, "target":target, "memory_ids":ids}),
                )
            }
            _ => unreachable!("project inspection requires a list or preview"),
        }
    }

    pub(super) fn change(ctx: &LaneCtx<'_>, command: AdminCommand) -> Result<Value> {
        ctx.request.check()?;
        let reader = ctx.source.owned_published_reader();
        let guard = reader.read_snapshot().map_err(source)?;
        let catalog = read_catalog(&guard)?;
        let generation = guard.position().sequence;
        let (id, record, mut revised, result) = match command {
            AdminCommand::ProjectUpdate {
                project_id,
                name,
                description,
            } => {
                if (name.is_none() && description.is_none())
                    || name.as_ref().is_some_and(|name| name.trim().is_empty())
                {
                    return Err(DomainError::new(
                        "invalid_arguments",
                        "Supply a nonblank name or a description to update.",
                    ));
                }
                let record = project(&catalog, &project_id)?;
                if state(record)? != State::Active {
                    return Err(conflict());
                }
                let mut revised = record.clone();
                if let Some(name) = name {
                    revised["name"] = json!(name);
                }
                if let Some(description) = description {
                    revised["description"] =
                        json!(Some(description).filter(|text| !text.is_empty()));
                }
                let result = json!({"status":"updated", "project_id":project_id});
                (project_id, record, revised, result)
            }
            AdminCommand::ProjectArchive {
                project_id,
                confirm: true,
            } => {
                let record = project(&catalog, &project_id)?;
                let result = json!({"status":"archived", "project_id":project_id});
                match state(record)? {
                    State::Archived => return Ok(result),
                    State::Active => {}
                    _ => return Err(conflict()),
                }
                let mut revised = record.clone();
                revised["state"] = json!("archived");
                (project_id, record, revised, result)
            }
            AdminCommand::ProjectMerge {
                source,
                target,
                confirm: true,
            } => {
                let record = project(&catalog, &source)?;
                let target_record = project(&catalog, &target)?;
                let result = json!({"status":"merged", "source":source, "target":target});
                if state(record)? == State::Redirect(&target) {
                    return Ok(result);
                }
                if source == target
                    || state(record)? != State::Active
                    || state(target_record)? != State::Active
                {
                    return Err(conflict());
                }
                let mut revised = record.clone();
                revised["state"] = json!("redirect");
                revised["redirect_to"] = json!(target);
                (source, record, revised, result)
            }
            _ => unreachable!("project change requires an update or a confirmed transition"),
        };
        if *record != revised {
            revised["catalog_revision"] = json!(uuid::Uuid::new_v4());
            drop(guard);
            ctx.source
                .publish_catalog_update(
                    &uuid::Uuid::new_v4().to_string(),
                    &id,
                    revised,
                    generation,
                    &ctx.request.cancel,
                )
                .map_err(source)?;
        }
        Ok(result)
    }
}
pub mod read;
pub mod recovery;
pub mod service;
