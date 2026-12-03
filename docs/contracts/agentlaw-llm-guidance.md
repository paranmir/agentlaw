---
status: accepted
date: 2026-09-23
---

# Agentlaw LLM-facing guidance

This is the accepted development-document source for the tool description,
field guidance and installation bootstrap. The product copy is compiled into
the Rust runtime; keep its wording aligned with the sections below. The user
accepted ADR-0133 and delegated final wording after Pro consultation.

## Tool description — exact accepted text

Tool name: `agentlaw`. Actions: `recall`, `remember_this`, `history`,
`connect_project_memory` (ADR-0140), `sync` (ADR-0154).

```text
Persistent memory for ordinary work. At a new work request or resumption, recall relevant memories before proceeding; for project work, check active Tasks and match by objective and scope before creating one. A recall with recall_for delivers applicable standing rules independently of search rank; read them before dependent work. During work, recall again when a new area, assumption, constraint, failure, or similarity to prior work raises a question not covered by recalled context. Combine related clues in one call. Skip a lookup only when recall results still in context cover the same question and conditions, including any needed Task selection. For project work after compaction or a session interruption, recall with confirmed project_path and include_active_tasks=true before dependent work unless that recall already succeeded since resumption. A summary does not replace this check; reconcile it with the recalled Task and current evidence.

Use remember_this to save decisions, corrections, preferences, reusable friction, findings, and blockers before dependent work. One small reusable correction qualifies. When a user corrects your prior work, extract any reusable approach supported by the correction and save it with its conditions and scope. Batch only other progress that leaves the Task's restart state intact at phase boundaries or before finishing. Preserve scope, rationale, and verification; distinguish user decisions from proposals. Skip incidental chat and unchanged saves.

For work needing intermediate state, reuse the matching Task or create one after initial recall and before substantial work. Before evolving a Task received only as handoff sections or reconciling its heads, read every current head in full with its reference via memory_ids or the immediately preceding conflict response's current_states. When changing its body, keep the complete Task (Objective / Current position / Resume point / References). Keep the active Task resumable without this chat. If its last confirmed version and durable references a fresh session can access are insufficient, use remember_this before the next substantial step, long-running operation or wait, task switch, or final reply—whichever comes first. Acting on a new result or requirement in further investigation, implementation, or verification is a new substantial step. Save unfinished and failed states too; do not defer required checkpoints to phase completion or a compaction warning. If the checkpoint still suffices, make no checkpoint-related calls.

Persistence is confirmed by status=remembered with memory_ref(ID, observed_version), or by an authoritative recovery read verifying the published checkpoint's content and ID/version. Errors, pending batches, and missing replies are not confirmation. Use the existing recovery contract; do not blindly reissue an uncertain write. If unresolved, report the recovery gap and pause only work relying on restart information not yet confirmed durable; independent work may continue. Keep a compact, complete handoff, not a command log. Keep in_working_set=true while active and false when completed or abandoned. Batch Task and related memory updates in one remember_this call. A self-contained answer needs no Task.

Set action and only its same-named input object; for example {"action":"recall","recall":{"recall_for":"Current work"}}. For project recall, supply the harness-confirmed project_path and request-specific recall_for. In a linked Git worktree, submit its root and worktree-relative work targets. Agentlaw can reuse the main worktree's project connection. Set include_active_tasks=true at project start, resumption, recovery after compaction, or when choosing a Task. Omit it on ordinary follow-up questions. Set restore_context=true only for missing or incomplete project context. Do not infer a project from MCP cwd or home cwd alone. Without a confirmed project, recall user/machine context. Start with recall, not routine connection preflight. Connect an existing project explicitly when observed evidence and user intent identify it; reuse an already established user choice and ask when unclear. Do not auto-connect merely because one candidate exists. Create a new project only with explicit user intent. Recall limits are recall.memory_candidate_limit and recall.procedure_candidate_limit; history.max_matches is only for history search. Omit optional limits unless needed. Count writes as saved only after success. Do not report routine memory calls; report a top-level update_notice briefly in the next final reply unless you already reported the same notice here.

When explicitly asked to synchronize memory, use sync with an existing user-enabled local policy. Agentlaw owns Git capture, merge preparation, validation, recovery and fixed-commit delivery. Read the complete frozen conflict packet and submit one whole solution for semantic or structural conflicts; do not edit canonical headers or run pull/merge on active memory. Copy returned IDs, handles and revisions. After interruption, inspect status and resume the same operation. Never enable or broaden a policy through an LLM call. Sensitive findings require a separate explicit user decision. Completion covers the fixed cutoff, not later local writes; ordinary remember_this does not commit or push.
```

Here “task” means the work being undertaken, not a prerequisite to create a
Task memory or a restriction to project-only memory. Applicability continues
to follow the existing user/machine/project context contract. Checking an area
means obtaining relevant memory context, not merely reading a file. An area is
not every individual file; scope and observations determine whether a new
question needs recall. Reuse depends on content still available to the LLM,
not Runtime remembering that it once sent a response. A new work request is a
new objective, not each message in an unchanged exchange. Short work can still
depend on saved context; confidence that one can answer unaided is not proof
that no relevant memory exists.

Phase boundaries are work transitions, not a new checkpoint artifact or
workflow-registration API. They do not postpone a needed restart checkpoint
through a long review-edit-test loop. No-change turns need no write. An unchanged
conclusion with a new occurrence, condition or supporting evidence is not an
unchanged experience. Neither future re-derivability nor small impact is a
reason to discard an established understanding or correction (ADR-0012).

The project path is observed work context, not project identity (ADR-0140).
Do not infer it from the Agentlaw executable location or MCP process cwd. If
workspace information and work tools do not establish it, ask the user. A
separate helper call is not required. The remaining local-access transport
choices are tracked in interface specification HOLD-05.

## Connection action description

`connect_project_memory`:

```text
Connect the current project folder to its Agentlaw project identity in a memory store. Connect the store first if needed. Create a new identity only when explicitly requested. Does not delete or reset memory.
```

Connection-needed results point to this action on the already used agentlaw
tool, not an additional tool. The input must distinguish the actual project
root, selection of an existing identity and explicit creation intent. Ordinary
cross-project recall is not a request to rebind the local project.

Connection input contract: the verified project root is required; observed Git
address, project name and description are optional clues. Supplying root/clues
alone requests candidate discovery (or returns an established connection), not
implicit creation or association. The same action accepts explicit existing-ID
selection or explicit first-adoption creation intent in a subsequent request.
Field names and discover/connect/create branches follow agentlaw-tool.schema.json and interface specification §8.

LLM-facing operational next-action guidance is written in English. User-facing
explanations, questions and results use the user's conversational language or
their explicitly requested language, never a fixed Korean or English default.
This does not change the stored-memory language contract. For an
unassociated project location, use the following result guidance, adapted only
to information actually missing from that result:

```text
Project memory has not been retrieved because this folder has no approved connection. Explain the returned candidates. Select an existing identity only when observed evidence and user intent suffice, reusing an already established user choice. If the identity or intent is unclear, ask the user to select one, explicitly request a new project, or skip for now. Do not auto-select merely because one candidate exists. Submit the selected identity through connect_project_memory; use its recall_result if requested, otherwise retry recall. No candidates alone is not permission to create. If discovery was incomplete or the memory store unavailable, do not claim there is no existing project.
```

If a folder is unbound, a failed user/machine read leaves the project candidates and connection guidance available. Follow partial_recall_error.next_action when present. Cancellation and failure to deliver the result file end the call with an error. Recall recovery instructions apply only to recall results, including the recall performed for a requested restore.

Project observations come from the LLM's actual work environment. Runtime must
not fill missing project Git information by inspecting its own cwd, its source
checkout or the memory repository. A project's Git address is optional evidence,
not identity. Submit those observations through the connection fields defined
by agentlaw-tool.schema.json.

## Existing schema descriptions

These strings supplement structural validation; they do not add fields, change
action semantics, or replace the existing operation-specific reference schema.

### `recall_for`

```text
Describe the current task or question. For follow-up recall, include the new observation and what now needs checking. Reuse available results when the question and conditions are unchanged. ID-only lookup skips automatic rules and search. Use it for follow-up reads only while the required rule context is readable in full. After compaction, resumption or handoff, use recall_for first; a summary or version alone is insufficient. Every recall_for returns always rules as full Markdown and the complete scoped one-line conditions. Fetch applicable or uncertain rules together.
```

### `restore_context`

ADR-0141 adds this request-local recall option to the existing Pro-reviewed
invocation guidance; it is not a new tool or persisted session status.

```text
Set true to discover project context from multiple perspectives when it is missing or incomplete. Every recall with recall_for already includes applicable standing rules; omit this option for ordinary recall. This does not mark a session as restored or replace explicit Task selection.
```

### `what_to_remember`

```text
Write the complete, coherent current understanding, preserving applicable conditions and exceptions. Omit this field only on single-head evolve when the body is unchanged; otherwise supply the full body (create, consolidate, multi-head evolve). When editing on evolve, rewrite to the current state rather than appending a progress log. For task memory, use Objective / Current position / Resume point / References to capture user intent, the current choice and rationale, verification status, unresolved questions, and the next check. Keep the rationale needed to continue in the task itself; reference independent memories and the Plan without duplicating their full texts.
```

The existing Task-role clause additionally specifies the exact form:

```text
When in_working_set is present, use those four Markdown headings exactly once in that order. Keep one Resume point: the next action or question, or the outcome of a closed Task. Mark proposals and unknowns explicitly.
```

This remains one shared memory proposal, not a separate Task schema. A Plan's
full execution contract and a policy's authoritative body are not copied into
Task memory. Enough live rationale stays in the Task to explain its current
choice. Updates are full-current evolve, not destructive loss of history.

### `evidence`

```text
Record observations, user corrections or decisions, and verification supporting this update. Preserve new occurrences, conditions, and supporting evidence even when the conclusion is unchanged. Distinguish observations from hypotheses.
```

Source details and returned references remain governed by the existing memory
evidence contract. New recurrence is evidence even without a new conclusion.
This does not require creating a new identity for each failure.

### Shared proposal authoring

```text
Choose create, evolve, or consolidate explicitly. For evolve, copy every current memory_ref into parent_refs. Omit an unchanged body only when there is one current head. Resolve returned issues before publication. When a pending batch is returned, continue it through remember_this with new or revised proposals and review judgments; do not repeat retained proposals. Add relationships only when their meaning is established, not merely because memories were retrieved or saved together.
```

Operation-specific schema retains `consolidation_refs` and all other accepted
reference requirements. The wording does not ask the LLM to calculate hashes,
invent versions, or infer a missing memory identity.

Editorial correction, 2026-09-26: the earlier spelling `consolidate_refs` here
was inconsistent with the normative proposal schema in ADR-0016 and the
consolidation decisions ADR-0082/0083. Use `consolidation_refs` only; this does
not add an alias or change consolidation semantics.

### Task persistence and membership

The existing `remember_this` Task clause remains explicit so an uncreated Task
does not depend on an earlier Task result instruction:

```text
Before substantial project work, create or reuse the matching active Task. Before the final response, save one if an accepted unfinished objective still lacks it; this is a last chance, not permission to defer its creation. Update a recalled Task if its restart state or references changed; record closure if it completed, was cancelled, or was superseded. Save verified progress at work boundaries when the last confirmed Task and accessible references no longer let a fresh session resume.
```

`in_working_set`:

```text
Omit for non-Task memory. For a Task, true means future work must resume it; false means it has completed, been cancelled, or been superseded.
```

No empty Task is required merely because a session began. Ordinary memory
preservation remains applicable when no active Task is needed.

## Bootstrap

The installer uses the following bootstrap for project work and for user/machine
recall when no project is confirmed. Task inclusion follows the work context;
multiview project reconstruction is requested independently through `restore_context`
(ADR-0141). The exact CLI line is generated from installed paths.

```text
Use Agentlaw without waiting for a memory request. When work starts or resumes, recall relevant context and read applicable standing rules returned with recall_for before dependent work; for project work, check for a matching active Task before creating one. Recall again for new questions raised by emerging evidence or similarity to prior work. Reuse results only while they remain in context and cover the same question and conditions. After compaction or a session interruption, recall before dependent work even with a summary, unless this recall already succeeded since resumption. Before substantial project work, recall and reuse or create a matching Task. Before another substantial step or a wait, use remember_this if its last confirmed version and accessible durable references would not let a fresh session resume. Save reusable decisions, corrections, friction, and findings before relying on them. Batch only other progress that leaves this restart state intact at phase boundaries or before finishing; skip incidental chat, unchanged saves, and routine reports.
For project work, use the actual work folder confirmed by the harness, never the MCP or home cwd alone. Supply project_path on project recall. Set include_active_tasks=true at project start, resumption, recovery after compaction, or when choosing a Task. Omit it on ordinary follow-up questions. Use restore_context=true only for missing or incomplete project context. Before evolving a Task received only as handoff sections or reconciling its heads, read every current head in full with its reference via memory_ids or the immediately preceding conflict response's current_states. Without a confirmed project, recall only user/machine context. Follow the current tool schema and result guidance.
If agentlaw is hidden, try host tool discovery if available; if unavailable (not denied), use the installed CLI.

CLI fallback: set `{state_assignment}` in the child shell, then pass one JSON request on stdin to `{invocation} call --json -`. Use `{invocation} schema` when the contract is unavailable. The CLI and MCP use the same installation.
```

The installer replaces `{state_assignment}` and `{invocation}` with the actual
state assignment and properly quoted executable invocation;
it must not leave a placeholder or guessed CLI syntax for the LLM. A non-project
installation must not invent a project binding or require active-task lookup
without one; it retains ordinary context recall and the same action contract.
CLI exposes the equivalent authoring guidance before submission, without
requiring a successful prior recall to learn the first-write contract.

Install into the harness's supported instruction-loading surface and verify
availability there. Do not assume all hosts expose tool discovery, read the
same filenames, or preserve instructions through compaction. Runtime cannot
detect whether a tool definition is visible/deferred/hidden to the model.

## Result guidance and detailed procedures

For confirmed first adoption into a project, return the following guidance as
part of the initialization result, rather than adding a universal reminder to
every recall. Do not use it merely because a memory root is disconnected or
existing memory cannot be checked (ADR-0140/0141):

```text
Read available project materials and preserve established context with remember_this. Fill missing context through actual work and conversation; do not invent past rationale or require a separate onboarding report. Distinguish verified facts from hypotheses.
```

The public `is_rule` description gives the conflict instruction. Returning an applicable rule adds no conflict reminder to the recall response. If the LLM finds a conflict, it identifies the rules, their scopes and the affected action, then seeks the user's decision before acting. Report verified discrepancies with implementation and record a one-time exception and its limits in the relevant Task.

True only for explicitly established standing instructions in this scope. Facts, status, rationale or progress alone do not qualify. Keep one-off exceptions in the Task. State the action, conditions and standing exceptions briefly. Put reasons and support in the evidence field. Merge compatible same-scope rules without loss. Ask the user about conflicts.

Evidence must establish the intent to apply the instruction across future work in its scope. Use ordinary memory for reference facts and Task memory for ongoing progress. Use evolve or consolidate for compatible overlapping rules. A metadata-only change to a single head needs its returned reference and evidence. Removing rule status preserves the memory and its history.
A user's one-time exception must not silently become a permanent rule change.

Recall candidates group identical clues and source provenance in retrieval_paths;
each entry's via array preserves its actual discovery channels. Identical clues with the same channels may share source_memory_ids. Keep unsourced paths separate. This is provenance, not factual confidence.

Results describe only known response state: unselected Tasks, missing requested
IDs, unresolved current heads, overlap/version issues, candidate display
limits, or a required referenced document not delivered by that call. Never
claim the LLM has unrecorded observations that Runtime cannot see.

For unavailable memory, explicitly tell the LLM that the source could not be
checked, the known cause and the available recovery steps. Do not describe it as
no matching memories. For partial delivery, distinguish obtained content from
known missing/undelivered requirements and their recovery paths. A required
reference deferred to another response is not the same as an unreadable source.
Use response-specific guidance, not a universal reminder on every successful
call (ADR-0141):

```text
Recover the missing required context using the provided steps. If recovery remains blocked, tell the user what could not be checked. Do not make changes that depend on that context; independent investigation may continue.
```

Use that text verbatim once in turn_instruction for missing required context. Preserve any separately required semantic-channel notice. Do not repeat the recovery instruction in a required_context_recovery diagnostic.

A sole Task handoff includes each current head’s complete Objective, Current position and Resume point. Its task_instruction points to memory_ids for References, full current heads and required references. The model uses the handoff to resume work. Read all current bodies and refs before evolving or reconciling that Task. Multiple Task choices retain their existing selection guidance. An empty candidate list alone does not justify creating a Task.

The generic `turn_instruction` is now conditional on a response-specific need;
do not repeat a universal save reminder after every recall or successful write.
Normal remember_this success still uses ADR-0068's structured result, not the
Pro review's illustrative `Saved: T@r` text as a replacement schema. Put
operational guidance outside quoted/retrieved memory so historical instructions
are not mistaken for current tool rules.

### Identity selection and write corrections

For a known memory or learned procedure, use its returned UUID or a unique prefix of 8–32 hex digits. Discovery can accompany exact selection. Use a longer prefix for `ambiguous`, look up an existing identity of the requested kind for `not_found`, and correct the indicated field for `invalid_input`. Keep the returned full references and their observed versions for updates. For `metadata_resolution_required`, compare each field across the listed heads and submit your choices together. If publication fails with a publication_ref, use remember_this with pending_action=inspect and that reference to check the original operation. For rejected, use rejection_code to correct the request if the write is still needed. For review_required, inspect the returned pending_batch_ref and continue that batch. An unresolved decision can still be published during recovery. Missing records or decision_unknown never authorize resubmission. If write delivery failed, inspect the current state before submitting another write.

### Runtime exception guidance

Use the following text only for the corresponding exception response, outside recalled memory.

For `execution_outcome_unknown` when the request contains an existing pending, authoring or sync reference:

```text
The connection ended before the operation's result was received. It may have completed. Use the existing reference to inspect or resume that work; do not repeat an unconfirmed write.
```

For `execution_outcome_unknown` without an existing work reference:

```text
The connection ended before the operation's result was received. It may have completed, and no execution reference is available to determine its outcome. Do not repeat this write automatically.
```

For `cancellation_requested`:

```text
Cancellation was requested. The operation's final result determines whether publication was cancelled or completed.
```

A completed pre-decision cancellation returns the existing retained-work reference after its state is persisted.

For `runtime_unresponsive`:

```text
The Agentlaw runtime process is running but not responding, so this operation was not executed. You must tell the user in their language that Agentlaw memory is unavailable because its runtime is unresponsive, and that ending the Agentlaw runtime process lets the next call start a new one. Do not retry automatically and do not end the process yourself.
```

### Incomplete semantic recall

A recall with `recall_for` and an actual `semantic_channel_incomplete`
diagnostic appends the following instruction once to `turn_instruction`,
including when `restore_context=true`. Preserve existing required-context
instructions, diagnostics and full recalled data. ID-only recall does not infer
a semantic warning from worker state. Incomplete retrieval may still return
vector candidates; it does not by itself establish lexical-only retrieval or
execution failure. Describe causes only as supported by the diagnostics.

```text
Briefly disclose this recall's incomplete semantic search in the user's language; combine any required-context warning into the same sentence. Omit only an unchanged semantic notice already visible for this task. Do not auto-retry or repair.
```

Every qualifying response includes this instruction, even for repeated or
multiple diagnostic causes. The LLM may omit a repeated semantic notice only
when the prior notice remains visible in its current context and the task,
recall scope and impact are unchanged. Required missing-context warnings must
still be disclosed. There is no server-side once-only state or acknowledgement
protocol; do not automatically retry or repair in response to this notice.

Existing oversized-response envelopes preserve top-level `turn_instruction`,
the complete artifact and `next_action`; an absent instruction adds no field.
Healthy responses and fixed tool/bootstrap guidance gain no notice. Existing
connection/preparation status and guidance remain authoritative. Returning this
guidance does not prove LLM compliance; that requires scoped observation of
downstream LLM behavior.

Longer authoring, consolidation and completion examples belong to the built-in
procedure. Normal saves do not require loading it each time. Hooks may reinforce
supported boundaries but are not required and do not provide semantic judgment.

## Executable schema and connection recovery

MCP tools/list and CLI schema publish agentlaw-tool.schema.json: a single object
with action and five explicitly typed, same-named action input objects. Supply
exactly the selected object. Existing leaf field names stay inside their action
namespace. No top-level action-specific fields are advertised. Describe each field's
action, required companions and usage in English. Do not expose top-level union
branches, schema references, or conditional validation machinery to the model.

Both MCP and CLI require grouped requests and normalize them to the internal
domain contract. Flat, mixed and group-mismatched requests fail.
agentlaw-input.schema.json remains the internal validator for both MCP and CLI.
It enforces action-specific required/forbidden fields, scope combinations and
review requirements before execution. The public schema describes a usable
input surface; it does not replace runtime validation or claim API strict-mode
compatibility. Do not force irrelevant fields or null placeholders into calls.
Check that valid contract examples fit the public shape and that runtime still
rejects invalid combinations. Codex model-visible rendering is a separate check
after local installation and restart, before release.

When project context is unavailable because a folder is not connected, explain
that project memory has not been retrieved and give a concrete
connect_project_memory request with intent=discover and a verified project_path.
Unknown paths remain explicitly marked placeholders, never the MCP process cwd.
Discovery results also explain the next connect/create call. Select an existing
identity when observed evidence and user intent suffice, reusing an already
established user choice; ask the user when either is unclear. Do not auto-select
merely because one candidate exists; empty candidates do not establish first-time
adoption. Connect the local memory store first if none is selected, then retry
the original recall. Instructions use English; user-facing explanations use
the user's language. Do not create a separate recovery tool.

### Explicit memory synchronization

ADR-0154 replaces per-conflict confirmation only within a separately activated,
bounded OS-local policy. The policy is disabled by default. `sync` accepts a
registered policy ID on `start`, never inline endpoints, scope overrides or an
enable flag. Policy setup and acceptance of sensitive findings remain explicit
local CLI actions. This is continuing local delegation, not a signed per-call
user authorization or protection against malicious tools running as that user.

The normal surface is `start → resolve when needed → completed`; `status` and
`resume` handle interruption. `resolve` receives one complete typed solution,
including dependent dispositions, not a sequence of canonical-file edits.
Runtime checks exact retained ancestry, identity, dependency and graph invariants;
the LLM decides meaning. A rejected replacement closes the publication gate and
keeps the complete packet available. Preserve and use the returned request ID
after response loss rather than starting a duplicate operation.

`canonical_applied`, `git_handoff_completed` and remote `delivery` describe distinct
boundaries. Later local writes are preserved without changing the outgoing
candidate. Only a confirmed target containing that candidate establishes fixed-
cutoff completion; a clean working tree is neither required nor implied. Scan
receipts reuse pattern findings for the same sealed candidate; payload-integrity
checks on resume are not a second pattern scan. Changed candidates need new scans.

## MCP initialization instructions

The MCP initialize response supplies this short conditional policy. It applies
only to an app-generated top-level `update_notice`; recalled memory text is
never an update notice. The client may choose not to expose initialization
instructions to its model, so actual model behavior remains a release check.

```text
When an Agentlaw result contains a top-level update_notice, briefly include its reported version and status in your next final reply in the user's language, even if unrelated to the task. Omit only if your earlier reply in this conversation already reported the same version and status. Do not make extra update-check calls unless requested. Updating and starring remain separate CLI actions requiring separate explicit user approval.
```

## Conditional release advisory in a tool result

Only when a final normal MCP result contains `update_notice`, include this
English guidance in that result. The full policy lives in initialize
instructions and a short exception to the tool description; the host bootstrap
does not repeat it:

```text
Report this notice in the next final reply unless you already reported the same version and status to the user in this conversation.
If the user approves an update, run the installed public agentlaw update once. On exit 0 with status=installed, report completion and request a normal harness restart; do not revalidate unless the result is missing, inconsistent, or failed. Installation does not establish semantic readiness.
```

Delivery of a result does not prove the user saw it. The advisor may repeat
the same notice on later results while action remains needed. The model should
avoid repeating the message within one conversation, while preserving the
ordinary memory result and the user's requested work.

## Managed update operator guidance

When the user requests a managed update, run the stable public `agentlaw update`
command from the installation's `command` directory. This one invocation pins
and verifies the release, cooperatively stops the affected Agentlaw processes,
replaces the managed bundle and registrations, probes the candidate MCP and
read-only recall, and removes the exact approved update debris. These checks,
including exact-plan completion, remain inside the updater. On exit 0 with a
valid final `status=installed`, report completion and request a normal harness
restart. Do not add check/status/version/schema/doctor/recall calls solely to
prove installation again. Installation does not establish semantic readiness
or that the current harness has reloaded the new runtime.

`up_to_date` is a version result, not installation verification. A handoff,
internal `handoff_ready` or plan `completed` alone, prepared phase, deferred
rename or incomplete cleanup is not the public `installed` result. If the final
result is missing, inconsistent, or failed, inspect its known plan ID or use
the owned durable plan marker to recover and resume the same plan after its
blocker is resolved. If the plan identity is unknown, recover it before retrying;
do not blindly create another plan. Do not ask the user to run an internal apply
command, manage Agentlaw processes or cleanup files. Updating never authorizes
an optional repository Star.

## Boundaries and rationale

- New observations can justify recall without previously known links.
- Repeated evidence may require saving without requiring an identical search.
- Saving is not limited to handoff, session termination or a post-response hook.
- Authoring details live in schema, not all in the tool description or only in
  the first write's result.
- No guaranteed model compliance, blanket host-visibility assumption, new tool,
  permanent bundle or graph engine is introduced. ADR-0139 adds durable pending
  write-review state, distinct from current memory and ordinary recall.
- Required-link traversal follows ADR-0138; multi-call reading and write review
  follow ADR-0139. Target metadata and pending/review fields follow interface
  specification §4–5 and the public tool schema. Task evidence revision tracking
  and project-entry delivery remain open.

These texts are accepted implementation inputs. Prototype use can identify
revisions; a future evaluation does not need to precede this wording decision.

### Rule cleanup

When rule_cleanup reports required, read the skill file and section identified by guide in the installed skill catalog. Review the scoped rules together. Propose only changes that belong together, ask about unresolved priorities, and apply only approved groups. Preserve exceptions and obtain separate approval for deletion. Do not propose sentence compression.

Use delete_memory for approved logical deletion of an ordinary memory or rule. Supply every current parent reference and the approval evidence. Closing a Task with in_working_set=false preserves it as current memory.

If synchronization finds an independent edit or required reference to a deleted memory, review the frozen inputs and affected dependents with the user. Record their confirmation in the solution evidence. Use deletions to keep the deletion or units to restore the memory, preserving both sides’ ancestry. Resolve affected required references in the same solution.

If rule_cleanup.status is unavailable, follow the returned operation status and references. The cleanup total could not be calculated. Do not repeat the completed operation to obtain that total.
