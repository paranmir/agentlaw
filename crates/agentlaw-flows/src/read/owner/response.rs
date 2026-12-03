use super::*;
use std::collections::HashSet;

const PREVIEW_GOAL: usize = 32 * 1024;
const CANDIDATE_GUIDANCE: &str = "Refine the search or change the displayed candidate count with memory_candidate_limit or procedure_candidate_limit.";

#[derive(Default)]
struct MemoryLinks<'a> {
    omittable: bool,
    related: BTreeSet<&'a str>,
    targets: HashSet<(&'a str, String, &'a TargetKind)>,
}

pub(super) struct RelatedOmissions<'a> {
    required: BTreeMap<&'a str, MemoryLinks<'a>>,
    candidates: BTreeMap<&'a str, MemoryLinks<'a>>,
}

impl<'a> RelatedOmissions<'a> {
    pub(super) fn new(
        states: &'a BTreeMap<String, CurrentState>,
        context: &RequestContext,
        response: &RecallResponse,
        control: &RequestControl,
    ) -> RecallResult<Self> {
        let missing: BTreeSet<_> = response
            .undelivered_required
            .iter()
            .map(|entry| entry.memory_id.as_str())
            .collect();
        let required_ids = response
            .memories
            .iter()
            .map(|entry| entry.memory_id.as_str())
            .chain(
                response
                    .active_task_handoff
                    .iter()
                    .map(|task| task.memory_id.as_str()),
            );
        let mut required = BTreeMap::new();
        let mut candidates = BTreeMap::new();
        for (id, is_required) in required_ids.map(|id| (id, true)).chain(
            response
                .candidates
                .iter()
                .map(|entry| (entry.memory_id.as_str(), false)),
        ) {
            check_recall(control)?;
            let Some(state) = states.get(id) else {
                continue;
            };
            let mut links = MemoryLinks {
                omittable: !is_required
                    && !missing.contains(id)
                    && state
                        .heads
                        .iter()
                        .any(|head| scope_matches(&head.applicability, context)),
                ..MemoryLinks::default()
            };
            for head in &state.heads {
                links
                    .related
                    .extend(head.related_memory_ids.iter().map(|id| {
                        states
                            .get(id)
                            .map_or(id.as_str(), |state| state.resolved_id.as_str())
                    }));
                for target in &head.work_targets {
                    let path = if target.path == "." && target.kind == TargetKind::Directory {
                        target.path.clone()
                    } else {
                        relative_path(&target.path).map_err(|_| {
                            DomainError::new("source_corrupt", "Invalid stored work target path.")
                        })?
                    };
                    links
                        .targets
                        .insert((target.project_id.as_str(), path, &target.kind));
                }
            }
            if is_required {
                required.insert(state.resolved_id.as_str(), links);
            } else {
                candidates.insert(state.resolved_id.as_str(), links);
            }
        }
        Ok(Self {
            required,
            candidates,
        })
    }

    fn count(&self, shown: &[Value], control: &RequestControl) -> RecallResult<usize> {
        let mut displayed: BTreeMap<_, _> = self
            .required
            .iter()
            .map(|(&id, links)| (id, links))
            .collect();
        for id in shown.iter().filter_map(|row| row["memory_id"].as_str()) {
            if let Some((id, links)) = self.candidates.get_key_value(id) {
                displayed.insert(*id, links);
            }
        }
        let outgoing: BTreeSet<_> = displayed
            .values()
            .flat_map(|links| links.related.iter().copied())
            .collect();
        let targets: HashSet<_> = displayed
            .values()
            .flat_map(|links| links.targets.iter())
            .collect();
        let mut count = 0;
        for (&id, links) in &self.candidates {
            check_recall(control)?;
            if links.omittable
                && !displayed.contains_key(id)
                && (outgoing.contains(id)
                    || links.related.iter().any(|id| displayed.contains_key(id))
                    || links.targets.iter().any(|target| targets.contains(target)))
            {
                count += 1;
            }
        }
        Ok(count)
    }
}

fn update_candidate_diagnostics(value: &mut Value, original: &Value, required: usize) {
    let memory_ids: BTreeSet<String> = value["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["memory_id"].as_str().map(str::to_owned))
        .collect();
    let procedure_ids: BTreeSet<String> = value["learned_procedures"]
        .as_array()
        .into_iter()
        .flatten()
        .skip(required)
        .filter_map(|c| c["procedure_id"].as_str().map(str::to_owned))
        .collect();
    if let Some(originals) = original.as_array() {
        if value.get("diagnostics").is_none() {
            value["diagnostics"] = json!([]);
        }
        let diagnostics = value["diagnostics"].as_array_mut().unwrap();
        diagnostics.retain(|d| {
            d["code"] != "weak_retrieval_match"
                && d["code"] != "procedure_head_reconciliation_required"
        });
        for diagnostic in originals.iter().filter(|d| {
            d["code"] == "weak_retrieval_match"
                || d["code"] == "procedure_head_reconciliation_required"
        }) {
            let mut diagnostic = diagnostic.clone();
            if let Some(ids) = diagnostic
                .get_mut("memory_ids")
                .and_then(Value::as_array_mut)
            {
                ids.retain(|id| id.as_str().is_some_and(|id| memory_ids.contains(id)));
            }
            if let Some(ids) = diagnostic
                .get_mut("procedure_ids")
                .and_then(Value::as_array_mut)
            {
                ids.retain(|id| id.as_str().is_some_and(|id| procedure_ids.contains(id)));
            }
            if diagnostic["memory_ids"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty())
                || diagnostic["procedure_ids"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
            {
                diagnostics.push(diagnostic);
            }
        }
    }
}

fn recall_file_error(error: DomainError, delivered_tasks: &BTreeSet<String>) -> DomainError {
    let next_action = "Check that the response-artifact directory exists or can be created, is writable, and has available space. Then repeat the original recall.";
    let error = error.with_next_action(next_action);
    if delivered_tasks.is_empty() {
        return error;
    }
    let details: Vec<_> = delivered_tasks
        .iter()
        .map(|id| {
            json!({
                "memory_id": id,
                "reason": error.message,
                "next_action": next_action
            })
        })
        .collect();
    error.with_details(json!(details))
}

struct CandidateRows<'a> {
    rows: &'a [Value],
    ends: Vec<usize>,
}

impl<'a> CandidateRows<'a> {
    fn new(rows: &'a [Value], id_key: &str) -> Self {
        let mut ends = vec![0];
        for group in rows.chunk_by(|left, right| left[id_key] == right[id_key]) {
            ends.push(ends.last().unwrap() + group.len());
        }
        Self { rows, ends }
    }

    fn count(&self) -> usize {
        self.ends.len() - 1
    }

    fn prefix(&self, count: usize) -> &'a [Value] {
        &self.rows[..self.ends[count]]
    }
}

struct RecallPreviews<'a> {
    memories: CandidateRows<'a>,
    procedures: CandidateRows<'a>,
    diagnostics: &'a Value,
    required_procedures: usize,
    related: Option<&'a RelatedOmissions<'a>>,
}

impl RecallPreviews<'_> {
    fn render(
        &self,
        mut base: Value,
        memories: usize,
        procedures: usize,
        control: &RequestControl,
    ) -> RecallResult<Value> {
        let shown = self.memories.prefix(memories);
        if let Some(related) = self.related {
            base["related_not_shown_count"] = json!(related.count(shown, control)?);
            base["candidate_counts"]["memories"]["shown"] = json!(memories);
            base["candidate_counts"]["learned_procedures"]["shown"] = json!(procedures);
        }
        base["candidates"] = json!(shown);
        base["learned_procedures"]
            .as_array_mut()
            .unwrap()
            .extend_from_slice(self.procedures.prefix(procedures));
        update_candidate_diagnostics(&mut base, self.diagnostics, self.required_procedures);
        if base["diagnostics"].as_array().is_some_and(Vec::is_empty) {
            base.as_object_mut().unwrap().remove("diagnostics");
        }
        Ok(base)
    }
}

fn largest_prefix(
    requested: usize,
    mut fits: impl FnMut(usize) -> RecallResult<bool>,
) -> RecallResult<usize> {
    let mut accepted = 0;
    let mut upper = requested;
    while accepted < upper {
        let trial = accepted + (upper - accepted).div_ceil(2);
        if fits(trial)? {
            accepted = trial;
        } else {
            upper = trial - 1;
        }
    }
    Ok(accepted)
}

pub(super) fn fit_response(
    ctx: &ReadCtx<'_>,
    streaming: &streaming::StreamedSelection,
    mut base: Value,
    required_procedure_count: usize,
    outer: Option<&Value>,
    delivered_tasks: &BTreeSet<String>,
    related: Option<&RelatedOmissions<'_>>,
) -> RecallResult<Value> {
    let limit = ctx.identity.response_limit.min(256 * 1024 * 1024);
    let goal = PREVIEW_GOAL.min(limit);
    let wrap = |partial: Value| {
        if let Some(mut result) = outer.cloned() {
            let mut partial = partial;
            if let Some(cleanup) = partial
                .as_object_mut()
                .and_then(|object| object.remove("rule_cleanup"))
            {
                result["rule_cleanup"] = cleanup;
            }
            result["partial_recall"] = partial;
            result
        } else {
            partial
        }
    };
    let rows = |value: Value| match value {
        Value::Array(rows) => rows,
        _ => unreachable!("recall arrays are initialized during assembly"),
    };
    let memories = rows(base["candidates"].take());
    let mut procedures = rows(base["learned_procedures"].take());
    let optional_procedures = procedures.split_off(required_procedure_count);
    base["learned_procedures"] = json!(procedures);
    let diagnostics = base["diagnostics"].clone();
    let previews = RecallPreviews {
        memories: CandidateRows::new(&memories, "memory_id"),
        procedures: CandidateRows::new(&optional_procedures, "procedure_id"),
        diagnostics: &diagnostics,
        required_procedures: required_procedure_count,
        related,
    };
    let memory_count = previews.memories.count();
    let procedure_count = previews.procedures.count();
    let previews_requested = memory_count > 0 || procedure_count > 0;
    let mut full = previews.render(base.clone(), memory_count, procedure_count, ctx.request)?;
    if full.get("candidate_counts").is_some()
        && ["memories", "learned_procedures"].into_iter().any(|kind| {
            full["candidate_counts"][kind]["matched"] != full["candidate_counts"][kind]["shown"]
        })
    {
        full["turn_instruction"] = json!(match full["turn_instruction"].as_str() {
            Some(prior) => format!("{prior} {CANDIDATE_GUIDANCE}"),
            None => CANDIDATE_GUIDANCE.into(),
        });
    }
    let full = wrap(full);
    let full_limit = if previews_requested { goal } else { limit };
    if streaming.serialized_size(&full, ctx.request)? <= full_limit {
        return streaming.inline(&full, ctx.request);
    }

    let transport_notice = |base: &Value| {
        let config_file = ctx
            .identity
            .config_file
            .as_ref()
            .map(|path| json!(path))
            .unwrap_or_else(|| {
                json!("Use agentlaw config path to obtain the installation configuration file.")
            });
        let has_candidates = previews_requested
            || ["memories", "learned_procedures"].into_iter().any(|kind| {
                base["candidate_counts"][kind]["matched"]
                    .as_u64()
                    .unwrap_or(0)
                    > 0
            });
        let user_notice = if has_candidates {
            format!("The result exceeds the configured response size. {CANDIDATE_GUIDANCE}")
        } else {
            "The result exceeds the configured response size.".into()
        };
        json!({"applied_bytes":limit,"config_key":"response_limit_bytes",
            "config_file":config_file,"user_notice":user_notice})
    };
    let notice = if previews_requested && goal == PREVIEW_GOAL {
        json!({"applied_bytes":goal,"user_notice":format!(
            "Candidate previews were reduced to fit the fixed recall response size goal. {CANDIDATE_GUIDANCE}")})
    } else {
        transport_notice(&base)
    };
    base["response_limit"] = notice;
    let mut required = wrap(previews.render(base.clone(), 0, 0, ctx.request)?);
    let required_size = streaming.serialized_size(&required, ctx.request)?;
    if required_size > limit {
        if outer.is_some() {
            required["partial_recall"]
                .as_object_mut()
                .unwrap()
                .remove("response_limit");
        }
        required["response_limit"] = transport_notice(&base);
        return streaming
            .finish_recall(&required, &ctx.identity.local, ctx.request)
            .map_err(|failure| match failure {
                RecallFailure::DeliveryFailed(error) => {
                    RecallFailure::DeliveryFailed(recall_file_error(error, delivered_tasks))
                }
                other => other,
            });
    }
    if required_size >= goal {
        return streaming.inline(&required, ctx.request);
    }

    let fits = |memories, procedures| {
        let trial = wrap(previews.render(base.clone(), memories, procedures, ctx.request)?);
        Ok(streaming.serialized_size(&trial, ctx.request)? <= goal)
    };
    // A whole preview grows the result even when showing its ID reduces the
    // related omission count by one and removes a decimal digit.
    let shown_memories = largest_prefix(memory_count, |count| fits(count, 0))?;
    let shown_procedures = largest_prefix(procedure_count, |count| fits(shown_memories, count))?;
    let result = wrap(previews.render(base, shown_memories, shown_procedures, ctx.request)?);
    streaming.inline(&result, ctx.request)
}
