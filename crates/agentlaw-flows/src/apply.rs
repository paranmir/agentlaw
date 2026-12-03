//! Publishing retained work and recording its results.
use crate::control::{
    record_prefix_outcome, PrefixTerminalOutcome, ProjectCreation, ProjectLookup,
};
use crate::prepare::{ConnectPlanKind, NewProject, PendingExpectation, Prepared};
use crate::store::*;
use crate::*;
use agentlaw_storage::UnitState;
use rusqlite::params;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

#[cfg(test)]
mod tests;
pub enum Applied {
    Response(Value),
    Connected {
        response: ConnectResponse,
        follow_up: Option<FollowUp>,
    },
}
pub struct FollowUp {
    pub restore: bool,
    pub recall_for: Option<String>,
}

/// Applies a prepared decision while the caller owns the store mutation lane.
pub fn apply(ctx: &mut LaneCtx<'_>, prepared: Prepared) -> Result<Applied> {
    ctx.request.check()?;
    match prepared {
        Prepared::WithPrefixes(plan, prefixes) => apply_with_prefixes(ctx, *plan, prefixes),
        Prepared::Replay(value) => Ok(Applied::Response(value)),
        Prepared::Remember(plan) => apply_remember(ctx, plan, None),
        Prepared::Discard(plan) => {
            ensure_subject_idle(
                &ctx.control.connection,
                &ctx.identity.binding_id,
                &plan.reference.pending_batch_id,
            )?;
            let (retained, status, _) = crate::control::load_pending(
                &ctx.control.connection,
                &ctx.identity.binding_id,
                &plan.reference,
            )?;
            if retained.batch.reference != plan.reference {
                return Err(DomainError::new(
                    "stale_pending_ref",
                    "Pending state changed.",
                ));
            }
            if status != "pending" || retained.operation_id.is_some() {
                return Err(DomainError::new(
                    "publication_in_progress",
                    "A decided or completed publication cannot be discarded as pending.",
                ));
            }
            let changed = sql(ctx.control.connection.execute(
                "UPDATE pending SET status='discarded',discard_reason=?1 WHERE id=?2 AND version=?3 AND status='pending'",
                params![plan.reason, plan.reference.pending_batch_id, plan.reference.observed_version],
            ))?;
            if changed != 1 {
                return Err(DomainError::new(
                    "stale_pending_ref",
                    "Pending state changed.",
                ));
            }
            let mut result = json!({"status":"discarded","pending_batch_ref":plan.reference});
            attach_rule_cleanup(ctx, None, &retained.context, None, &mut result);
            Ok(Applied::Response(result))
        }
        Prepared::Authoring(plan) => apply_authoring(ctx, plan, None),
        Prepared::Procedure(plan) => {
            ensure_subject_idle(
                &ctx.control.connection,
                &ctx.identity.binding_id,
                &plan.token,
            )?;
            let tx = sql(ctx.control.connection.transaction())?;
            let changed = sql(tx.execute(
                "UPDATE authoring SET used=1 WHERE token=?1 AND binding=?2 AND used=0",
                params![plan.token, ctx.identity.binding_id],
            ))?;
            if changed != 1 {
                return Err(DomainError::new(
                    "stale_authoring_ref",
                    "Authoring context was used concurrently; prepare again.",
                ));
            }
            sql(tx.execute("INSERT INTO authoring_executions(token,binding,operation,generation,mutation,submission,status) VALUES(?1,?2,?3,?4,?5,?6,'pending')", params![plan.token, ctx.identity.binding_id, plan.operation_id.to_string(), plan.generation.to_string(), encode(&plan.mutation)?, plan.submission]))?;
            sql(tx.commit())?;
            let context = procedure_context(ctx, &plan.mutation);
            let mut result = publish_procedure(
                ctx,
                &plan.token,
                &plan.operation_id.to_string(),
                plan.generation,
                plan.mutation,
                &plan.submission,
            )?;
            attach_rule_cleanup(ctx, None, &context, None, &mut result);
            Ok(Applied::Response(result))
        }
        Prepared::Connect(plan) => {
            let response = match plan.kind {
                ConnectPlanKind::Discovered(response) => response,
                ConnectPlanKind::Select { path, project_id } => {
                    crate::context::absolute_project_path(&path)?;
                    select_project(ctx, &ProjectLookup::exact(&path), &project_id)?
                }
                ConnectPlanKind::SelectFolder { lookup, project_id } => {
                    select_project(ctx, &lookup, &project_id)?
                }
                ConnectPlanKind::Create {
                    lookup,
                    new_project,
                } => create_project(ctx, &lookup, new_project)?,
            };
            Ok(Applied::Connected {
                response,
                follow_up: plan.follow_up,
            })
        }
    }
}

fn connection_response(path: &str, project: &str) -> ConnectResponse {
    ConnectResponse {
        code: None,
        project_connection: Some(ProjectConnection {
            project_id: project.to_owned(),
            project_path: path.to_owned(),
        }),
        candidates: vec![],
        recall_result: None,
    }
}

fn select_project(
    ctx: &mut LaneCtx<'_>,
    lookup: &ProjectLookup,
    id: &str,
) -> Result<ConnectResponse> {
    validate_id(id)?;
    require_active_project(ctx.source.read_catalog(id))?;
    let binding = &ctx.identity.binding_id;
    let connection = &mut ctx.control.connection;
    lookup.recheck_spellings(connection, binding)?;
    let direct = &lookup.direct;
    let associations = direct.associations(connection, binding)?;
    if associations.is_empty() {
        let inherited = if let Some(inherited) = lookup.inherited_project(connection, binding)? {
            let catalog = source(agentlaw_storage::catalog::Catalog::new(source(
                ctx.source.list_catalog(),
            )?))?;
            existing_project(&catalog, &inherited)
        } else {
            None
        };
        if inherited.as_deref() != Some(id) {
            sql(connection.execute(
                "INSERT INTO associations(binding,path,project) VALUES(?1,?2,?3)",
                params![binding, direct.key, id],
            ))?;
        }
    } else if associations.iter().any(|(_, project)| project != id) {
        let tx = sql(connection.transaction())?;
        replace_project_associations(&tx, binding, id, &associations)?;
        sql(tx.commit())?;
    }
    Ok(connection_response(&direct.requested, id))
}

fn replace_project_associations(
    tx: &rusqlite::Transaction<'_>,
    binding: &str,
    project: &str,
    associations: &[(String, String)],
) -> Result<()> {
    for (path, _) in associations {
        sql(tx.execute(
            "UPDATE associations SET project=?3 WHERE binding=?1 AND path=?2 AND project<>?3",
            params![binding, path, project],
        ))?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ProjectCreationPayload {
    Reconnect {
        catalog: Value,
        associations: Vec<(String, String)>,
    },
    New(Value),
}

fn create_project(
    ctx: &mut LaneCtx<'_>,
    lookup: &ProjectLookup,
    new_project: Option<NewProject>,
) -> Result<ConnectResponse> {
    let binding = &ctx.identity.binding_id;
    let connection = &mut ctx.control.connection;
    lookup.recheck_spellings(connection, binding)?;
    let direct = &lookup.direct;
    if let Some(id) = lookup.project(connection, binding)? {
        let catalog = source(agentlaw_storage::catalog::Catalog::new(source(
            ctx.source.list_catalog(),
        )?))?;
        if let Some(id) = existing_project(&catalog, &id) {
            return Ok(connection_response(&direct.requested, &id));
        }
    }
    let creation = match direct.pending_creation(connection, binding)? {
        Some(creation) => creation,
        None => {
            let new_project = new_project.ok_or_else(|| {
                DomainError::new(
                    "project_connection_required",
                    "The retained project association changed. Discover the project again.",
                )
            })?;
            let project = uuid::Uuid::new_v4().to_string();
            let payload = json!({
                "project_id": project,
                "name": new_project.name,
                "description": new_project.description,
                "aliases": [],
                "repository_observations": [],
                "catalog_revision": uuid::Uuid::new_v4().to_string(),
            });
            let associations = direct.associations(connection, binding)?;
            let payload = if associations.is_empty() {
                ProjectCreationPayload::New(payload)
            } else {
                ProjectCreationPayload::Reconnect {
                    catalog: payload,
                    associations,
                }
            };
            let creation = ProjectCreation {
                path: direct.key.clone(),
                project,
                operation: uuid::Uuid::new_v4().to_string(),
                payload: encode(&payload)?,
            };
            sql(connection.execute(
                "INSERT INTO project_creations(binding,path,project,operation,payload) VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(binding,path) DO UPDATE SET project=excluded.project,operation=excluded.operation,payload=excluded.payload,done=0
                 WHERE project_creations.done=1",
                params![binding, creation.path, creation.project, creation.operation, creation.payload],
            ))?;
            creation
        }
    };
    complete_project_creation(ctx.source, connection, binding, &creation)?;
    if lookup.project(connection, binding)?.as_deref() != Some(creation.project.as_str()) {
        return Err(DomainError::new(
            crate::control::PROJECT_ASSOCIATIONS_CHANGED,
            "The folder connection changed before project creation completed.",
        )
        .with_next_action(crate::control::PROJECT_ASSOCIATIONS_CHANGED_NEXT_ACTION));
    }
    Ok(connection_response(&direct.requested, &creation.project))
}

pub(crate) fn complete_project_creation(
    store: &agentlaw_storage::Store,
    connection: &mut rusqlite::Connection,
    binding: &str,
    creation: &ProjectCreation,
) -> Result<()> {
    let payload: ProjectCreationPayload = decode(&creation.payload)?;
    let (catalog, associations) = match payload {
        ProjectCreationPayload::Reconnect {
            catalog,
            associations,
        } => (catalog, Some(associations)),
        ProjectCreationPayload::New(catalog) => (catalog, None),
    };
    source(store.publish_catalog(&creation.operation, &creation.project, catalog))?;
    let tx = sql(connection.transaction())?;
    if let Some(associations) = associations {
        // Preserve a newer explicit selection if recovery resumes after it.
        let mut unchanged = true;
        for (path, project) in &associations {
            let current: Option<String> = sql(tx
                .query_row(
                    "SELECT project FROM associations WHERE binding=?1 AND path=?2",
                    params![binding, path],
                    |row| row.get(0),
                )
                .optional())?;
            unchanged &= current.as_ref() == Some(project);
        }
        if unchanged {
            replace_project_associations(&tx, binding, &creation.project, &associations)?;
        }
    } else {
        sql(tx.execute(
            "INSERT INTO associations(binding,path,project) VALUES(?1,?2,?3) ON CONFLICT(binding,path) DO NOTHING",
            params![binding, creation.path, creation.project],
        ))?;
    }
    sql(tx.execute(
        "UPDATE project_creations SET done=1 WHERE binding=?1 AND path=?2 AND operation=?3",
        params![binding, creation.path, creation.operation],
    ))?;
    sql(tx.commit())
}

pub(crate) fn save_pending(
    ctx: &mut LaneCtx<'_>,
    retained: &Retained,
    old: Option<&str>,
) -> Result<()> {
    save_pending_parts(&ctx.control.connection, retained, old)
}
pub(crate) fn publish_retained(ctx: &mut LaneCtx<'_>, retained: Retained) -> Result<Value> {
    publish_retained_parts(ctx.source, &ctx.control.connection, ctx.request, retained)
}
pub(crate) fn publish_procedure(
    ctx: &mut LaneCtx<'_>,
    token: &str,
    operation: &str,
    generation: u64,
    mutation: agentlaw_storage::Mutation,
    submission: &str,
) -> Result<Value> {
    publish_procedure_parts(
        ctx.source,
        &ctx.control.connection,
        ctx.request,
        token,
        operation,
        generation,
        mutation,
        submission,
    )
}
pub(crate) fn save_pending_parts(
    connection: &rusqlite::Connection,
    retained: &Retained,
    old: Option<&str>,
) -> Result<()> {
    let payload = encode(retained)?;
    if let Some(old) = old {
        let n=sql(connection.execute("UPDATE pending SET version=?1,payload=?2 WHERE id=?3 AND version=?4 AND status='pending'",params![retained.batch.reference.observed_version,payload,retained.batch.reference.pending_batch_id,old]))?;
        if n != 1 {
            return Err(DomainError::new(
                "stale_pending_ref",
                "Pending proposals changed concurrently; inspect latest retained work.",
            ));
        }
    } else {
        sql(connection.execute(
            "INSERT INTO pending(id,version,binding,payload,status) VALUES(?1,?2,?3,?4,'pending')",
            params![
                retained.batch.reference.pending_batch_id,
                retained.batch.reference.observed_version,
                retained.batch.store_binding_id,
                payload
            ],
        ))?;
    }
    Ok(())
}

pub(crate) fn publish_retained_parts(
    store: &agentlaw_storage::Store,
    connection: &rusqlite::Connection,
    request: &RequestControl,
    mut retained: Retained,
) -> Result<Value> {
    let generation = retained.expected_generation.ok_or_else(|| {
        DomainError::new(
            "control_corrupt",
            "Retained execution lacks its source generation.",
        )
    })?;
    let operation = retained.operation_id.as_ref().ok_or_else(|| {
        DomainError::new("control_corrupt", "Retained execution lacks its operation.")
    })?;
    request.phase("publishing");
    let publication = if let Some(basis) = &retained.publication_basis {
        store.publish_with_readset(
            operation,
            retained.mutations.clone(),
            basis,
            Some(&request.cancel),
        )
    } else {
        store.publish_if_generation_control(
            operation,
            retained.mutations.clone(),
            generation,
            &request.cancel,
        )
    };
    match publication {
        Ok(receipt) => {
            request.phase("published");
            let result = remember_receipt(&retained, &receipt)?;
            sql(connection.execute(
                "UPDATE pending SET status='published',result=?1 WHERE id=?2",
                params![encode(&result)?, retained.batch.reference.pending_batch_id],
            ))?;
            Ok(result)
        }
        Err(agentlaw_storage::Error::DeletionBlocked(reason)) => {
            let old = retained.batch.reference.observed_version.clone();
            let error = DomainError::new("invalid_input", reason);
            transition_to_review(&mut retained, vec![to_value(&error)?]);
            save_pending_parts(connection, &retained, Some(&old))?;
            Err(error)
        }
        Err(agentlaw_storage::Error::ProjectScopeChanged) => {
            let error = project_scope_changed();
            let old = retained.batch.reference.observed_version.clone();
            transition_to_review(&mut retained, vec![to_value(&error)?]);
            save_pending_parts(connection, &retained, Some(&old))?;
            let mut response = crate::prepare::pending_response(&retained, "resolution_required");
            response["code"] = json!(error.code);
            response["next_action"] = json!(error.next_action);
            Ok(response)
        }
        Err(
            error @ (agentlaw_storage::Error::CancelledBeforeDecision
            | agentlaw_storage::Error::Stale(_)),
        ) => {
            if matches!(error, agentlaw_storage::Error::Stale(_)) {
                let issues = stale_parent_issues(store, request, &retained)?;
                if !issues.is_empty() {
                    let old = retained.batch.reference.observed_version.clone();
                    transition_to_review(&mut retained, issues);
                    save_pending_parts(connection, &retained, Some(&old))?;
                    return Ok(crate::prepare::pending_response(
                        &retained,
                        "resolution_required",
                    ));
                }
            }
            let cancelled = matches!(error, agentlaw_storage::Error::CancelledBeforeDecision);
            let old = retained.batch.reference.observed_version.clone();
            retained.operation_id = None;
            retained.expected_generation = None;
            retained.resolution_ref = Some(uuid::Uuid::new_v4().to_string());
            retained.mutations.clear();
            if !cancelled {
                retained.basis.clear();
            }
            retained.batch.reference.observed_version = uuid::Uuid::new_v4().to_string();
            retained.issues = vec![if cancelled {
                json!({"code":"cancelled","message":"Publication was cancelled before its durable decision. The proposal remains retained and will not publish automatically."})
            } else {
                json!({"code":"source_changed","message":"The source changed after review. Inspect retained proposals and continue to revalidate all heads and new dependencies."})
            }];
            save_pending_parts(connection, &retained, Some(&old))?;
            Ok(crate::prepare::pending_response(
                &retained,
                if cancelled {
                    "pending"
                } else {
                    "resolution_required"
                },
            ))
        }
        Err(error) => source(Err(error)),
    }
}

pub(crate) fn publish_procedure_parts(
    store: &agentlaw_storage::Store,
    connection: &rusqlite::Connection,
    request: &RequestControl,
    token: &str,
    operation: &str,
    generation: u64,
    mutation: agentlaw_storage::Mutation,
    submission: &str,
) -> Result<Value> {
    request.phase("publishing");
    match store.publish_if_generation_control(
        operation,
        vec![mutation],
        generation,
        &request.cancel,
    ) {
        Ok(receipt) => {
            request.phase("published");
            let result = procedure_receipt(&receipt)?;
            sql(connection.execute(
                "UPDATE authoring_executions SET status='published',result=?1 WHERE token=?2",
                params![encode(&result)?, token],
            ))?;
            Ok(result)
        }
        Err(
            error @ (agentlaw_storage::Error::CancelledBeforeDecision
            | agentlaw_storage::Error::Stale(_)
            | agentlaw_storage::Error::ProjectScopeChanged),
        ) => {
            sql(connection.execute(
                "UPDATE authoring_executions SET status='needs_review' WHERE token=?1",
                params![token],
            ))?;
            if matches!(error, agentlaw_storage::Error::ProjectScopeChanged) {
                return Err(project_scope_changed());
            }
            let cancelled = matches!(error, agentlaw_storage::Error::CancelledBeforeDecision);
            let code = if cancelled {
                "cancelled"
            } else {
                "source_changed"
            };
            let instruction = if cancelled {
                "Publication was cancelled before its durable decision. Repeat the complete retained final submission with its authoring_ref to inspect and revise the retained submission; it will not publish automatically."
            } else {
                "Source evidence changed before publication. Repeat the complete retained final submission with this authoring_ref to inspect the retained submission and fresh evidence."
            };
            let submission: Value = decode(submission)?;
            Ok(
                json!({"status":"authoring_required","code":code,"authoring_ref":token,"retained_submission":submission,"turn_instruction":instruction}),
            )
        }
        Err(error) => source(Err(error)),
    }
}
use agentlaw_storage::{Mutation, PublicationBasis, PublishReceipt};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
enum PrefixExecution {
    Remember {
        retained: Retained,
        old_version: Option<String>,
    },
    Procedure {
        token: String,
        generation: u64,
        mutation: Mutation,
        submission: String,
    },
}

#[derive(Serialize, Deserialize)]
struct PrefixIntent {
    execution: PrefixExecution,
    prefixes: Vec<SubmittedPrefix>,
}

pub(crate) fn publication_inspect_action(operation: &str) -> String {
    format!("Restore access if needed, then call remember_this with pending_action=inspect and publication_ref={operation} to inspect the original operation before resubmitting.")
}

fn publication_error(error: DomainError, operation: &str, state: PublicationState) -> DomainError {
    error
        .with_next_action(publication_inspect_action(operation))
        .with_diagnostic(PublicationDetails {
            publication_state: state,
            publication_ref: operation.to_owned(),
        })
}

fn unresolved_publication_state(
    store: &agentlaw_storage::Store,
    operation: &str,
) -> PublicationState {
    match store
        .owned_published_reader()
        .publication_evidence(operation)
    {
        Ok(agentlaw_storage::PublicationEvidence::Undecided) => PublicationState::BeforeDecision,
        _ => PublicationState::DecisionUnknown,
    }
}

fn ensure_subject_idle(
    connection: &rusqlite::Connection,
    binding: &str,
    subject: &str,
) -> Result<()> {
    let existing = sql(connection
        .query_row(
            "SELECT operation FROM prefix_executions WHERE binding=?1 AND subject=?2",
            params![binding, subject],
            |row| row.get::<_, String>(0),
        )
        .optional())?;
    if let Some(operation) = existing {
        return Err(publication_error(
            DomainError::new(
                "publication_in_progress",
                "Recover the recorded publication before changing this work.",
            ),
            &operation,
            PublicationState::DecisionUnknown,
        ));
    }
    Ok(())
}

fn stale_parent_issues(
    store: &agentlaw_storage::Store,
    request: &RequestControl,
    retained: &Retained,
) -> Result<Vec<Value>> {
    let refs = |proposal: &MemoryProposal| {
        proposal
            .parent_refs
            .as_ref()
            .or(proposal.consolidation_refs.as_ref())
            .cloned()
            .unwrap_or_default()
    };
    let ids: std::collections::BTreeSet<_> = retained
        .batch
        .proposals
        .iter()
        .flat_map(|proposal| {
            refs(proposal)
                .into_iter()
                .map(|reference| reference.memory_id)
        })
        .collect();
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let snapshot = crate::read::snapshot_selected_read(
        &store.owned_published_reader(),
        request,
        &ids.into_iter().collect::<Vec<_>>(),
        &[],
    )?;
    let mut issues = Vec::new();
    for (index, proposal) in retained.batch.proposals.iter().enumerate() {
        let references = refs(proposal);
        if references.is_empty() {
            continue;
        }
        let ids: std::collections::BTreeSet<_> = references
            .iter()
            .map(|reference| &reference.memory_id)
            .collect();
        let mut stale = false;
        let mut current_states = Vec::new();
        for id in ids {
            let state = snapshot.current(id)?;
            let current: std::collections::BTreeSet<_> = state
                .iter()
                .flat_map(|state| state.heads.iter())
                .map(|head| &head.memory_ref)
                .collect();
            stale |= current
                != references
                    .iter()
                    .filter(|reference| &reference.memory_id == id)
                    .collect();
            if let Some(state) = state {
                current_states.push(external_current(&state));
            }
        }
        if stale {
            issues.push(json!({
                "code":"source_changed",
                "message":"Copy all current head references and review their full contents.",
                "proposal_index":index,"proposal_id":proposal.proposal_id,
                "submitted_proposal":proposal,"current_states":current_states,
            }));
        }
    }
    Ok(issues)
}

pub(crate) fn interrupted_deletion(
    store: &agentlaw_storage::Store,
    operation: &str,
    retained: &Retained,
) -> Result<bool> {
    if !retained
        .mutations
        .iter()
        .any(|m| matches!(m.unit.state, UnitState::Deleted { .. }))
    {
        return Ok(false);
    }
    use agentlaw_storage::PublicationEvidence;
    match source(
        store
            .owned_published_reader()
            .publication_evidence(operation),
    )? {
        PublicationEvidence::Undecided => Ok(true),
        PublicationEvidence::Published | PublicationEvidence::Decided => Ok(false),
        PublicationEvidence::Inconclusive => Err(DomainError::new(
            "recovery_required",
            "Cannot verify the deletion publication decision.",
        )),
    }
}
pub(crate) fn retain_interrupted_deletion(retained: &mut Retained) {
    transition_to_review(
        retained,
        vec![
            json!({"code":"publication_interrupted","message":"Deletion was interrupted before its durable decision. Review the retained batch before resubmitting."}),
        ],
    );
}
fn transition_to_review(retained: &mut Retained, issues: Vec<Value>) {
    retained.operation_id = None;
    retained.expected_generation = None;
    retained.publication_basis = None;
    retained.resolution_ref = Some(uuid::Uuid::new_v4().to_string());
    retained.mutations.clear();
    retained.basis.clear();
    retained.overlap_approved = false;
    retained.batch.reference.observed_version = uuid::Uuid::new_v4().to_string();
    retained.issues = issues;
}

fn apply_remember(
    ctx: &mut LaneCtx<'_>,
    mut plan: crate::prepare::RememberPlan,
    guarded: Option<&agentlaw_storage::published::SourceReadGuard<'_>>,
) -> Result<Applied> {
    if plan.retained.batch.store_binding_id != ctx.identity.binding_id {
        return Err(DomainError::new(
            "store_binding_mismatch",
            "Retained work belongs to another binding.",
        ));
    }
    ensure_subject_idle(
        &ctx.control.connection,
        &ctx.identity.binding_id,
        &plan.retained.batch.reference.pending_batch_id,
    )?;
    let old = match &plan.expectation {
        PendingExpectation::New => None,
        PendingExpectation::Version(version) => Some(version.as_str()),
    };
    if !plan.retained.issues.is_empty() {
        if let Some(basis) = &plan.review_basis {
            let validation = if let Some(guard) = guarded {
                guard.validate_read_set(&basis.parents)
            } else {
                let reader = ctx.source.owned_published_reader();
                let guard = source(reader.read_snapshot())?;
                guard.validate_read_set(&basis.parents)
            };
            match validation {
                Ok(()) => {}
                Err(agentlaw_storage::Error::Stale(_)) => {
                    plan.retained.basis.clear();
                    plan.retained.resolution_ref = Some(uuid::Uuid::new_v4().to_string());
                    plan.retained.issues = vec![
                        json!({"code":"source_changed","message":"The source changed after review. Inspect retained proposals and continue to revalidate all heads and new dependencies."}),
                    ];
                }
                Err(error) => return source(Err(error)),
            }
        }
    }
    save_pending(ctx, &plan.retained, old)?;
    let context = plan.retained.context.clone();
    let mut response = if plan.retained.issues.is_empty() {
        publish_retained(ctx, plan.retained)?
    } else {
        crate::prepare::pending_response(&plan.retained, "resolution_required")
    };
    attach_rule_cleanup(
        ctx,
        guarded,
        &context,
        plan.review_basis.and_then(|basis| basis.rules),
        &mut response,
    );
    Ok(Applied::Response(response))
}

fn apply_authoring(
    ctx: &LaneCtx<'_>,
    plan: crate::prepare::AuthoringPlan,
    guard: Option<agentlaw_storage::published::SourceReadGuard<'_>>,
) -> Result<Applied> {
    sql(ctx.control.connection.execute(
        "INSERT INTO authoring(token,binding,basis) VALUES(?1,?2,?3)",
        params![
            plan.token.to_string(),
            ctx.identity.binding_id,
            plan.basis.fingerprint
        ],
    ))?;
    let context = ctx.identity.request_context(plan.basis.project_id);
    let mut response = plan.response;
    attach_rule_cleanup(ctx, guard.as_ref(), &context, None, &mut response);
    drop(guard);
    let delivered = plan
        .basis
        .streaming
        .finish(response, &ctx.identity.local, ctx.request)?;
    Ok(Applied::Response(delivered))
}

fn procedure_context(ctx: &LaneCtx<'_>, mutation: &agentlaw_storage::Mutation) -> RequestContext {
    let project = mutation
        .unit
        .heads()
        .first()
        .and_then(|head| head.metadata["origin"]["project_id"].as_str());
    ctx.identity.request_context(project.map(str::to_owned))
}

fn attach_rule_cleanup(
    ctx: &LaneCtx<'_>,
    guarded: Option<&agentlaw_storage::published::SourceReadGuard<'_>>,
    context: &RequestContext,
    inventory: Option<RuleInventory>,
    response: &mut Value,
) {
    match read_rule_cleanup(ctx, guarded, context, inventory) {
        Ok(Some(cleanup)) => response["rule_cleanup"] = cleanup,
        Ok(None) => {}
        Err(_) => response["rule_cleanup"] = json!({"status":"unavailable"}),
    }
}

fn read_rule_cleanup(
    ctx: &LaneCtx<'_>,
    guarded: Option<&agentlaw_storage::published::SourceReadGuard<'_>>,
    context: &RequestContext,
    inventory: Option<RuleInventory>,
) -> Result<Option<Value>> {
    ctx.request.check()?;
    let reader = ctx.source.owned_published_reader();
    let acquired;
    let guard = if let Some(guard) = guarded {
        guard
    } else {
        acquired = source(reader.read_snapshot())?;
        &acquired
    };
    let catalog = source(agentlaw_storage::catalog::Catalog::new(source(
        guard.list_catalog(),
    )?))?;
    let contexts = project_contexts(&catalog, context);
    let cleanup = current_rule_cleanup(guard, &contexts, inventory, ctx.request)?;
    ctx.request.check()?;
    Ok(cleanup)
}

fn apply_with_prefixes(
    ctx: &mut LaneCtx<'_>,
    plan: Prepared,
    prefixes: Vec<SubmittedPrefix>,
) -> Result<Applied> {
    let conditions: Vec<_> = prefixes
        .iter()
        .map(|input| input.condition.clone())
        .collect();
    let mut inventory = None;
    let (operation, subject, execution) = match plan {
        Prepared::Remember(plan) if plan.retained.issues.is_empty() => {
            inventory = plan.review_basis.and_then(|basis| basis.rules);
            let old_version = match plan.expectation {
                PendingExpectation::New => None,
                PendingExpectation::Version(version) => Some(version),
            };
            let id = plan.retained.batch.reference.pending_batch_id.clone();
            let op = plan
                .retained
                .operation_id
                .clone()
                .expect("prepared publication has an operation");
            (
                op,
                id,
                PrefixExecution::Remember {
                    retained: plan.retained,
                    old_version,
                },
            )
        }
        Prepared::Procedure(plan) => (
            plan.operation_id.to_string(),
            plan.token.clone(),
            PrefixExecution::Procedure {
                token: plan.token,
                generation: plan.generation,
                mutation: plan.mutation,
                submission: plan.submission,
            },
        ),
        other => {
            let reader = ctx.source.owned_published_reader();
            let guard = source(reader.read_snapshot())?;
            guard
                .validate_prefixes(&conditions)
                .map_err(|error| prefix_error(error, &prefixes))?;
            return match other {
                Prepared::Remember(plan) => apply_remember(ctx, plan, Some(&guard)),
                Prepared::Authoring(plan) => apply_authoring(ctx, plan, Some(guard)),
                other => apply(ctx, other),
            };
        }
    };
    let binding = &ctx.identity.binding_id;
    let connection = &ctx.control.connection;
    let tx = sql(connection.unchecked_transaction())?;
    ensure_subject_idle(&tx, binding, &subject)?;
    match &execution {
        PrefixExecution::Remember {
            retained,
            old_version,
        } => {
            if retained.batch.store_binding_id != *binding {
                return Err(DomainError::new(
                    "store_binding_mismatch",
                    "Retained work belongs to another binding.",
                ));
            }
            let current = sql(tx
                .query_row(
                    "SELECT version,status FROM pending WHERE id=?1 AND binding=?2",
                    params![subject, binding],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional())?;
            let matches = match (&current, old_version) {
                (None, None) => true,
                (Some((version, status)), Some(old)) => version == old && status == "pending",
                _ => false,
            };
            if !matches {
                return Err(DomainError::new(
                    "stale_pending_ref",
                    "Inspect the latest retained proposals before continuing.",
                ));
            }
        }
        PrefixExecution::Procedure { token, .. } => {
            let current = sql(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM authoring WHERE token=?1 AND binding=?2 AND used=0)",
                params![token, binding],
                |row| row.get::<_, bool>(0),
            ))?;
            if !current {
                return Err(DomainError::new(
                    "stale_authoring_ref",
                    "Authoring context was used concurrently; prepare again.",
                ));
            }
        }
    }
    let context = match &execution {
        PrefixExecution::Remember { retained, .. } => retained.context.clone(),
        PrefixExecution::Procedure { mutation, .. } => procedure_context(ctx, mutation),
    };
    let intent = PrefixIntent {
        execution,
        prefixes,
    };
    sql(tx.execute(
        "INSERT INTO prefix_executions(binding,operation,subject,payload) VALUES(?1,?2,?3,?4)",
        params![binding, operation, subject, encode(&intent)?],
    ))?;
    sql(tx.commit())?;
    let mut response = finish_prefix_execution(
        ctx.source,
        connection,
        binding,
        ctx.request,
        &operation,
        intent,
    )
    .map_err(PrefixRunError::into_domain)?;
    attach_rule_cleanup(ctx, None, &context, inventory, &mut response);
    Ok(Applied::Response(response))
}

fn delete_prefix_execution(
    tx: &rusqlite::Transaction<'_>,
    binding: &str,
    operation: &str,
) -> Result<()> {
    sql(tx.execute(
        "DELETE FROM prefix_executions WHERE binding=?1 AND operation=?2",
        params![binding, operation],
    ))?;
    Ok(())
}

fn reject_prefix_execution(
    connection: &rusqlite::Connection,
    binding: &str,
    operation: &str,
    error: DomainError,
) -> PrefixRunError {
    let settle = || {
        let tx = sql(connection.unchecked_transaction())?;
        record_prefix_outcome(
            &tx,
            binding,
            operation,
            PrefixTerminalOutcome::Rejected(&error.code),
        )?;
        delete_prefix_execution(&tx, binding, operation)?;
        sql(tx.commit())
    };
    match settle() {
        Ok(()) => PrefixRunError::Rejected(error),
        Err(error) => PrefixRunError::Incomplete(publication_error(
            error,
            operation,
            PublicationState::BeforeDecision,
        )),
    }
}

fn prefix_publication_cancelled() -> DomainError {
    DomainError::new(
        "cancelled",
        "Publication was cancelled before the decision.",
    )
}

fn save_prefix_review(
    connection: &rusqlite::Connection,
    binding: &str,
    operation: &str,
    retained: &Retained,
    old_version: Option<&str>,
) -> Result<()> {
    let tx = sql(connection.unchecked_transaction())?;
    save_pending_parts(&tx, retained, old_version)?;
    record_prefix_outcome(
        &tx,
        binding,
        operation,
        PrefixTerminalOutcome::ReviewRequired(&retained.batch.reference),
    )?;
    delete_prefix_execution(&tx, binding, operation)?;
    sql(tx.commit())
}

enum PrefixRunError {
    Rejected(DomainError),
    ParentRereadFailed(DomainError),
    Incomplete(DomainError),
}
impl From<DomainError> for PrefixRunError {
    fn from(error: DomainError) -> Self {
        Self::Incomplete(error)
    }
}
impl PrefixRunError {
    fn into_domain(self) -> DomainError {
        match self {
            Self::Rejected(error) | Self::ParentRereadFailed(error) | Self::Incomplete(error) => {
                error
            }
        }
    }
}
fn finish_prefix_execution(
    store: &agentlaw_storage::Store,
    connection: &rusqlite::Connection,
    binding: &str,
    request: &RequestControl,
    operation: &str,
    intent: PrefixIntent,
) -> std::result::Result<Value, PrefixRunError> {
    let conditions: Vec<_> = intent
        .prefixes
        .iter()
        .map(|input| input.condition.clone())
        .collect();
    let (basis, mutations) = match &intent.execution {
        PrefixExecution::Remember { retained, .. } => (
            PublicationBasis::ReadSet(
                retained
                    .publication_basis
                    .as_ref()
                    .expect("prepared publication has a read set"),
            ),
            retained.mutations.clone(),
        ),
        PrefixExecution::Procedure {
            generation,
            mutation,
            ..
        } => (
            PublicationBasis::Generation(*generation),
            vec![mutation.clone()],
        ),
    };
    request.phase("publishing");
    let receipt = match store.publish_conditionally(
        operation,
        mutations,
        basis,
        &conditions,
        &request.cancel,
    ) {
        Ok(receipt) => receipt,
        Err(agentlaw_storage::Error::HeadsChanged(changed)) => {
            if let PrefixExecution::Remember {
                mut retained,
                old_version,
            } = intent.execution
            {
                let mut issues = Vec::new();
                if changed.iter().all(|id| {
                    retained.batch.proposals.iter().any(|proposal| {
                        proposal
                            .parent_refs
                            .iter()
                            .flatten()
                            .chain(proposal.consolidation_refs.iter().flatten())
                            .any(|reference| &reference.memory_id == id)
                    })
                }) {
                    request.phase("rereading_changed_heads");
                    if request.check().is_err() {
                        return Err(reject_prefix_execution(
                            connection,
                            binding,
                            operation,
                            prefix_publication_cancelled(),
                        ));
                    }
                    let reread = RequestControl::default();
                    issues = stale_parent_issues(store, &reread, &retained).map_err(|error| {
                        PrefixRunError::ParentRereadFailed(publication_error(
                            error,
                            operation,
                            unresolved_publication_state(store, operation),
                        ))
                    })?;
                }
                if !issues.is_empty() {
                    transition_to_review(&mut retained, issues);
                    save_prefix_review(
                        connection,
                        binding,
                        operation,
                        &retained,
                        old_version.as_deref(),
                    )
                    .map_err(|error| {
                        publication_error(error, operation, PublicationState::BeforeDecision)
                    })?;
                    return Ok(crate::prepare::pending_response(
                        &retained,
                        "resolution_required",
                    ));
                }
            }
            return Err(reject_prefix_execution(
                connection,
                binding,
                operation,
                DomainError::new(
                    "source_changed",
                    "Current source changed before publication.",
                )
                .with_next_action(
                    "Inspect current heads and review the proposed changes before resubmitting.",
                ),
            ));
        }
        Err(
            error @ (agentlaw_storage::Error::PrefixSelection { .. }
            | agentlaw_storage::Error::Stale(_)
            | agentlaw_storage::Error::CancelledBeforeDecision
            | agentlaw_storage::Error::CoverageLost
            | agentlaw_storage::Error::DeletionBlocked(_)
            | agentlaw_storage::Error::ProjectScopeChanged),
        ) => {
            let error = match error {
                agentlaw_storage::Error::Stale(_) | agentlaw_storage::Error::CoverageLost => DomainError::new("source_changed", "Source changed before publication.")
                    .with_next_action("Inspect current heads and review the proposed changes before resubmitting."),
                agentlaw_storage::Error::CancelledBeforeDecision => prefix_publication_cancelled(),
                agentlaw_storage::Error::DeletionBlocked(reason) => DomainError::new("invalid_input",reason),
                other => prefix_error(other, &intent.prefixes),
            };
            return Err(reject_prefix_execution(
                connection, binding, operation, error,
            ));
        }
        Err(error) => {
            let state = if matches!(
                error.decided_recovery_cause().unwrap_or(&error),
                agentlaw_storage::Error::Io(_)
                    | agentlaw_storage::Error::SourceRead { .. }
                    | agentlaw_storage::Error::Sql(_)
            ) {
                unresolved_publication_state(store, operation)
            } else {
                PublicationState::DecisionUnknown
            };
            return Err(PrefixRunError::Incomplete(publication_error(
                source_error(error),
                operation,
                state,
            )));
        }
    };
    request.phase("published");
    let tx = sql(connection.unchecked_transaction())?;
    let result = match intent.execution {
        PrefixExecution::Remember {
            retained,
            old_version,
        } => {
            let result = remember_receipt(&retained, &receipt)?;
            save_pending_parts(&tx, &retained, old_version.as_deref())?;
            sql(tx.execute(
                "UPDATE pending SET status='published',result=?1 WHERE id=?2",
                params![encode(&result)?, retained.batch.reference.pending_batch_id],
            ))?;
            result
        }
        PrefixExecution::Procedure {
            token,
            generation,
            mutation,
            submission,
        } => {
            let result = procedure_receipt(&receipt)?;
            let changed = sql(tx.execute(
                "UPDATE authoring SET used=1 WHERE token=?1 AND binding=?2 AND used=0",
                params![token, binding],
            ))?;
            if changed != 1 {
                return Err(DomainError::new(
                    "control_corrupt",
                    "Published procedure lacks its reserved authoring context.",
                )
                .into());
            }
            sql(tx.execute("INSERT INTO authoring_executions(token,binding,operation,generation,mutation,submission,status,result) VALUES(?1,?2,?3,?4,?5,?6,'published',?7)",
                params![token,binding,operation,generation.to_string(),encode(&mutation)?,submission,encode(&result)?]))?;
            result
        }
    };
    delete_prefix_execution(&tx, binding, operation)?;
    sql(tx.commit())?;
    Ok(result)
}

pub(crate) fn recover_prefix_executions(
    store: &agentlaw_storage::Store,
    connection: &rusqlite::Connection,
    binding: &str,
    request: &RequestControl,
) -> Result<()> {
    let pending = {
        let mut statement =
            sql(connection
                .prepare("SELECT operation,payload FROM prefix_executions WHERE binding=?1"))?;
        let rows = sql(statement.query_map([binding], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }))?;
        sql(rows.collect::<std::result::Result<Vec<_>, _>>())?
    };
    for (operation, payload) in pending {
        let mut intent: PrefixIntent = decode(&payload)?;
        if let PrefixExecution::Remember {
            retained,
            old_version,
        } = &mut intent.execution
        {
            if interrupted_deletion(store, &operation, retained)? {
                retain_interrupted_deletion(retained);
                save_prefix_review(
                    connection,
                    binding,
                    &operation,
                    retained,
                    old_version.as_deref(),
                )?;
                continue;
            }
        }
        match finish_prefix_execution(store, connection, binding, request, &operation, intent) {
            Ok(_) | Err(PrefixRunError::Rejected(_)) => {}
            Err(PrefixRunError::ParentRereadFailed(error)) => {
                use std::io::Write;

                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Publication recovery deferred for {operation} ({}): {}",
                    error.code,
                    error.message,
                );
            }
            Err(PrefixRunError::Incomplete(error)) => return Err(error),
        }
    }
    Ok(())
}

fn remember_receipt(retained: &Retained, receipt: &PublishReceipt) -> Result<Value> {
    let mut results = Vec::new();
    for mutation in &retained.mutations {
        if matches!(mutation.unit.state, UnitState::Redirect { .. }) {
            continue;
        }
        let mut entry = json!({"proposal_index": results.len()});
        if matches!(mutation.unit.state, UnitState::Live { .. }) {
            let reference=receipt.references.iter().find(|r| r.memory_id == mutation.unit.entity_id).ok_or_else(||DomainError::new("publication_receipt_incomplete","Published receipt lacks a proposal destination; preserve retained execution and inspect source."))?;
            entry["memory_ref"] = json!(reference);
        }
        results.push(entry);
    }
    let result =
        json!({"status":"remembered","results":results,"diagnostics":retained.diagnostics});
    Ok(result)
}

fn procedure_receipt(receipt: &PublishReceipt) -> Result<Value> {
    let reference = receipt.references.first().ok_or_else(|| {
        DomainError::new(
            "publication_result_invalid",
            "Procedure reference is absent.",
        )
    })?;
    let result = json!({"status":"remembered","procedure_ref":{"procedure_id":reference.memory_id,"observed_version":reference.observed_version}});
    Ok(result)
}
