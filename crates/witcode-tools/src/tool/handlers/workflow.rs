//! Dynamic-workflow authoring, execution and introspection tools:
//! CreateWorkflow, AmendWorkflow, FillWorkflowHole, EvalWorkflowSnippet,
//! Workflow (legacy), ResumeWorkflowRun, ListWorkflowRuns, GetWorkflowRun and
//! ResolveWorkflowQuestion.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

use crate::error::{CoreError, CoreErrorType, ToolError};
use crate::paths::resolve_workspace_path;
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    AskAllowAlways, RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource,
};

use super::saved_workflow::{
    describe_workflow_script_path, list_saved_workflows, read_workflow_script_file,
    resolve_saved_workflow, validate_saved_workflow_args, ResolveSavedWorkflowError,
};
use super::support::{
    check_allowed_fields, configuration_error, handler_failure, with_timeout, PermBuilder,
};

pub const CREATE_WORKFLOW_TOOL_NAME: &str = "CreateWorkflow";
pub const AMEND_WORKFLOW_TOOL_NAME: &str = "AmendWorkflow";
pub const FILL_WORKFLOW_HOLE_TOOL_NAME: &str = "FillWorkflowHole";
pub const EVAL_WORKFLOW_SNIPPET_TOOL_NAME: &str = "EvalWorkflowSnippet";
pub const WORKFLOW_TOOL_NAME: &str = "Workflow";
pub const RESUME_WORKFLOW_RUN_TOOL_NAME: &str = "ResumeWorkflowRun";
pub const LIST_WORKFLOW_RUNS_TOOL_NAME: &str = "ListWorkflowRuns";
pub const GET_WORKFLOW_RUN_TOOL_NAME: &str = "GetWorkflowRun";
pub const RESOLVE_WORKFLOW_QUESTION_TOOL_NAME: &str = "ResolveWorkflowQuestion";

const CREATE_WORKFLOW_FAILURE_CODE: i32 = 400;
const AMEND_WORKFLOW_INPUT_FAILURE_CODE: i32 = 400;
const FILL_WORKFLOW_HOLE_INPUT_FAILURE_CODE: i32 = 400;
const EVAL_WORKFLOW_SNIPPET_FAILURE_CODE: i32 = 400;

const WORKFLOW_SOURCE_MISSING_HINT: &str = "If you did pass one, the call's arguments were not valid JSON, and a call that does not parse arrives empty. The usual cause is an unescaped backslash or double quote in the inline source: inside a JSON string a regex's `\\d` must be written `\\\\d`. Escape it, or write the source to a file and pass `path`.";
const CREATE_WORKFLOW_SOURCE_CONFLICT_ERROR: &str = "Provide exactly one workflow source: `script` for a one-off script written inline, `saved` to run a workflow saved in this project, or `path` for a script file on disk (the file a previous result named). Passing more than one is ambiguous.";
const CREATE_WORKFLOW_ARGS_WITHOUT_PATH_ERROR: &str = "`args` belongs to the `path` source: it carries values for the arguments a script file declares in its `/* witcode-workflow` block. For a saved workflow pass `saved.args`; an inline `script` declares no arguments, so it takes none.";
const AMEND_WORKFLOW_SOURCE_ERROR: &str = "Provide at most one revised script: `path` for the script file you edited (the usual form), or `script` for the whole revised script inline. Passing both is ambiguous; omit both to keep the predecessor's script unchanged.";
const FILL_WORKFLOW_HOLE_SOURCE_ERROR: &str = "Provide exactly one body source: `script` for the hole's statements written inline, or `path` for a file holding them (usually the fill file a rejected attempt was saved to). Passing both, or neither, is ambiguous.";
const EVAL_WORKFLOW_SNIPPET_SOURCE_CONFLICT_ERROR: &str = "Provide exactly one snippet source: `code` for the snippet inline, or `path` for a file holding it. Passing both is ambiguous.";
const SUBAGENT_MODEL_UNAVAILABLE: &str =
    "This host cannot choose a subagent model; omit subagent_model.";
const EVAL_UNAVAILABLE_NOTE: &str =
    "NOTE: The snippet was NOT executed — snippet evaluation is not available in this session.";

const CREATE_WORKFLOW_DESCRIPTION: &str = "Typecheck a dynamic-workflow script and start a background run. Provide exactly one source: `script` inline, `saved` (a workflow saved in this project), or `path` (a script file on disk).";
const AMEND_WORKFLOW_DESCRIPTION: &str = "Revise an existing dynamic-workflow run with a new script: stop it if it is still running, import its finished work, and start the revision in the background.";
const FILL_WORKFLOW_HOLE_DESCRIPTION: &str = "Supply the body of a hole a running dynamic-workflow run is waiting at, so the parked branch resumes.";
const EVAL_WORKFLOW_SNIPPET_DESCRIPTION: &str = "Compile and run a small dynamic-workflow TypeScript snippet synchronously, against the same compiler, sandbox and world-read execution path a real run uses. Nothing persists; the result comes back in this call.";
const WORKFLOW_DESCRIPTION: &str = "Execute a workflow script that orchestrates multiple subagents deterministically. Workflows run in the background — this tool returns immediately with a task ID, and a <task-notification> arrives when the workflow completes.\n\nA workflow structures work across many agents — to be comprehensive (decompose and cover in parallel), to be confident (independent perspectives and adversarial checks before committing), or to take on scale one context can't hold (migrations, audits, broad sweeps). The script is where you encode that structure: what fans out, what verifies, what synthesizes.\n\nONLY call this tool when the user has explicitly opted into multi-agent orchestration. Workflows can spawn dozens of agents and consume a large amount of tokens; the user must request that scale, not have it inferred. Explicit opt-in means one of:\n- The user included the keyword \"ultracode\" in their prompt (you'll see a system-reminder confirming it).\n- Ultracode is on for the session (a system-reminder confirms it) — see **Ultracode** below.\n- The user directly asked you to run a workflow or use multi-agent orchestration in their own words (\"use a workflow\", \"run a workflow\", \"fan out agents\", \"orchestrate this with subagents\"). The ask must be in the user's words — a task that would merely benefit from a workflow does not count.\n- The user invoked a skill or slash command whose instructions tell you to call Workflow.\n- The user asked you to run a specific named or saved workflow.\n\nFor any other task — even one that would clearly benefit from parallelism — do NOT call this tool. Use the Agent tool for individual subagents, or briefly describe what a multi-agent workflow could do and how much it would roughly cost, and ask the user whether to run it. Mention they can ask for one with \"use a workflow\" in a future message to skip the ask.\n\nWhen you do call it, the right move is often **hybrid**: scout inline first (list the files, find the channels, scope the diff) to discover the work-list, then call Workflow to pipeline over it. You don't need to know the shape before the *task* — only before the *orchestration step*.\n\nCommon single-phase workflows you can chain across turns:\n- **Understand** — parallel readers over relevant subsystems → structured map\n- **Design** — judge panel of N independent approaches → scored synthesis\n- **Review** — dimensions → find → adversarially verify (example below)\n- **Research** — multi-modal sweep → deep-read → synthesize\n- **Migrate** — discover sites → transform each (worktree isolation) → verify\n\nFor larger work, run several in sequence — read each result before deciding the next phase. You stay in the loop; each workflow is one well-scoped fan-out.\n\n**Ultracode.** When a system-reminder confirms ultracode is on, that opt-in is standing: author and run a workflow for every substantive task by default. The goal is the most exhaustive, correct answer you can produce — token cost is not a constraint. For multi-phase work (understand → design → implement → review), that often means several workflows in sequence — one per phase — so you stay in the loop between them. The quality patterns below (adversarial verify, multi-modal sweep, completeness critic, loop-until-dry) are the tools; pick what fits the task. Lean toward orchestrating with workflows and adversarially verifying your findings — unless the work is trivial or already verified. Solo only on conversational turns or trivial mechanical edits. When a reminder says ultracode is off, revert to the opt-in rule above.\n\nPass the script inline via `script` — do not Write it to a file first. Every invocation automatically persists its script to a file under the session directory and returns the path in the tool result. To iterate on a workflow, edit that file with Write/Edit and re-invoke Workflow with `{scriptPath: \"<path>\"}` instead of resending the full script.\n\nEvery script must begin with `export const meta = {...}`:\n  export const meta = {\n    name: 'find-flaky-tests',\n    description: 'Find flaky tests and propose fixes',   // one-line, shown in permission dialog\n    phases: [                                            // one entry per phase() call\n      { title: 'Scan', detail: 'grep test logs for retries' },\n      { title: 'Fix', detail: 'one agent per flaky test' },\n    ],\n  }\n  // script body starts here — use agent()/parallel()/pipeline()/phase()/log()\n  phase('Scan')\n  const flaky = await agent('grep CI logs for retry markers', {schema: FLAKY_SCHEMA})\n  ...\n\nThe `meta` object must be a PURE LITERAL — no variables, function calls, spreads, or template interpolation. Required fields: `name`, `description`. Optional: `whenToUse` (shown in the workflow list), `phases`. Use the SAME phase titles in meta.phases as in phase() calls — titles are matched exactly; a phase() call with no matching meta entry just gets its own progress group. Add `model` to a phase entry when that phase uses a specific model override.\n\nScript body hooks:\n- agent(prompt: string, opts?: {label?: string, phase?: string, schema?: object, model?: string, isolation?: 'worktree', agentType?: string}): Promise<any> — spawn a subagent. Without schema, returns its final text as a string. With schema (a JSON Schema), the subagent is forced to call a StructuredOutput tool and agent() returns the validated object — no parsing needed. Returns null if the user skips the agent mid-run or the subagent dies on a terminal API error after retries (filter with .filter(Boolean)). opts.label overrides the display label. opts.phase explicitly assigns this agent to a progress group (use this inside pipeline()/parallel() stages to avoid races on the global phase() state — same phase string → same group box). opts.model overrides the model for this agent call. Default to omitting it — the agent inherits the main-loop model (the resolved session model), which is almost always correct. Only set it when you're highly confident a different tier fits the task; when unsure, omit. opts.isolation: 'worktree' runs the agent in a fresh git worktree — EXPENSIVE (~200-500ms setup + disk per agent), use ONLY when agents mutate files in parallel and would otherwise conflict; the worktree is auto-removed if unchanged. opts.agentType uses a custom subagent type (e.g. 'Explore', 'code-reviewer') instead of the default workflow subagent — resolved from the same registry as the Agent tool; composes with schema (the custom agent's system prompt gets a StructuredOutput instruction appended).\n- pipeline(items, stage1, stage2, ...): Promise<any[]> — run each item through all stages independently, NO barrier between stages. Item A can be in stage 3 while item B is still in stage 1. This is the DEFAULT for multi-stage work. Wall-clock = slowest single-item chain, not sum-of-slowest-per-stage. Every stage callback receives (prevResult, originalItem, index) — use originalItem/index in later stages to label work without threading context through stage 1's return value. A stage that throws drops that item to `null` and skips its remaining stages.\n- parallel(thunks: Array<() => Promise<any>>): Promise<any[]> — run tasks concurrently. This is a BARRIER: awaits all thunks before returning. A thunk that throws (or whose agent errors) resolves to `null` in the result array — the call itself never rejects, so `.filter(Boolean)` before using the results. Use ONLY when you genuinely need all results together.\n- log(message: string): void — emit a progress message to the user (shown as a narrator line above the progress tree)\n- phase(title: string): void — start a new phase; subsequent agent() calls are grouped under this title in the progress display\n- args: any — the value passed as Workflow's `args` input, verbatim (undefined if not provided). Pass arrays/objects as actual JSON values in the tool call, NOT as a JSON-encoded string — `args: [\"a.ts\", \"b.ts\"]`, not `args: \"[\\\"a.ts\\\", ...]\"` (a stringified list reaches the script as one string, so `args.filter`/`args.map` throw). Use this to parameterize named workflows — e.g. pass a research question, target path, or config object directly instead of via a side-channel file.\n- budget: {total: number|null, spent(): number, remaining(): number} — the turn's token target from the user's \"+500k\"-style directive. `budget.total` is null if no target was set. `budget.spent()` returns output tokens spent this turn across the main loop and all workflows — the pool is shared, not per-workflow. `budget.remaining()` returns `max(0, total - spent())`, or `Infinity` if no target. The target is a HARD ceiling, not advisory: once `spent()` reaches `total`, further `agent()` calls throw. Use for dynamic loops: `while (budget.total && budget.remaining() > 50_000) { ... }`, or static scaling: `const FLEET = budget.total ? Math.floor(budget.total / 100_000) : 5`.\n- workflow(nameOrRef: string | {scriptPath: string}, args?: any): Promise<any> — run another workflow inline as a sub-step and return whatever it returns. Pass a name to invoke a saved workflow (same registry as {name: \"...\"}), or {scriptPath} to run a script file you Wrote earlier. The child shares this run's concurrency cap, agent counter, abort signal, and token budget — its agents appear under a \"▸ name\" group in the workflow progress display and its tokens count toward budget.spent(). The args param becomes the child's `args` global. Nesting is one level only: workflow() inside a child throws. Throws on unknown name / unreadable scriptPath / child syntax error; catch to handle gracefully.\n\nSubagents are told their final text IS the return value (not a human-facing message), so they return raw data. For structured output, use the schema option — validation happens at the tool-call layer so the model retries on mismatch.\n\nWorkflow agents can reach all session-connected MCP tools via ToolSearch — schemas load on demand per agent. Caveat: interactively-authenticated MCP servers may be absent in headless/cron runs.\n\nScripts are plain JavaScript, NOT TypeScript — type annotations (`: string[]`), interfaces, and generics fail to parse. The script body runs in an async context — use await directly. Standard JS built-ins (JSON, Math, Array, etc.) are available — EXCEPT `Date.now()`/`Math.random()`/argless `new Date()`, which throw (they would break resume); pass timestamps in via `args`, stamp results after the workflow returns, and for randomness vary the agent prompt/label by index. No filesystem or Node.js API access.\n\nDEFAULT TO pipeline(). Only reach for a barrier (parallel between stages) when you genuinely need ALL prior-stage results together.\n\nA barrier is correct ONLY when stage N needs cross-item context from all of stage N-1:\n- Dedup/merge across the full result set before expensive downstream work\n- Early-exit if the total count is zero (\"0 bugs found → skip verification entirely\")\n- Stage N's prompt references \"the other findings\" for comparison\n\nA barrier is NOT justified by:\n- \"I need to flatten/map/filter first\" — do it inside a pipeline stage: pipeline(items, stageA, r => transform([r]).flat(), stageB)\n- \"The stages are conceptually separate\" — that's what pipeline() models. Separate stages ≠ synchronized stages.\n- \"It's cleaner code\" — barrier latency is real. If 5 finders run and the slowest takes 3× the fastest, a barrier wastes 2/3 of the fast finders' idle time.\n\nSmell test: if you wrote\n  const a = await parallel(...)\n  const b = transform(a)        // flatten, map, filter — no cross-item dependency\n  const c = await parallel(b.map(...))\nthat middle transform doesn't need the barrier. Rewrite as a pipeline with the transform inside a stage. When in doubt: pipeline.\n\nConcurrent agent() calls are capped at max(4, min(16, cpu cores - 2)) per workflow — excess calls queue and run as slots free up. You can still pass 100 items to parallel()/pipeline() and they all complete; only ~10 run at any moment. Total agent count across a workflow's lifetime is capped at 1000 — a runaway-loop backstop set far above any real workflow. A single parallel()/pipeline() call accepts at most 4096 items; passing more is an explicit error, not a silent truncation.\n\nThe canonical multi-stage pattern — pipeline by default, each dimension verifies as soon as its review completes:\n  export const meta = {\n    name: 'review-changes',\n    description: 'Review changed files across dimensions, verify each finding',\n    phases: [{ title: 'Review' }, { title: 'Verify' }],\n  }\n  const DIMENSIONS = [{key: 'bugs', prompt: '...'}, {key: 'perf', prompt: '...'}]\n  const results = await pipeline(\n    DIMENSIONS,\n    d => agent(d.prompt, {label: `review:${d.key}`, phase: 'Review', schema: FINDINGS_SCHEMA}),\n    review => parallel(review.findings.map(f => () =>\n      agent(`Adversarially verify: ${f.title}`, {label: `verify:${f.file}`, phase: 'Verify', schema: VERDICT_SCHEMA})\n        .then(v => ({...f, verdict: v}))\n    ))\n  )\n  const confirmed = results.flat().filter(Boolean).filter(f => f.verdict?.isReal)\n  return { confirmed }\n  // Dimension 'bugs' findings verify while dimension 'perf' is still reviewing. No wasted wall-clock.\n\nWhen a barrier IS correct — dedup across all findings before expensive verification:\n  const all = await parallel(DIMENSIONS.map(d => () => agent(d.prompt, {schema: FINDINGS_SCHEMA})))\n  const deduped = dedupeByFileAndLine(all.filter(Boolean).flatMap(r => r.findings))  // <-- genuinely needs ALL at once\n  const verified = await parallel(deduped.map(f => () => agent(verifyPrompt(f), {schema: VERDICT_SCHEMA})))\n\nLoop-until-count pattern — accumulate to a target:\n  const bugs = []\n  while (bugs.length < 10) {\n    const result = await agent(\"Find bugs in this codebase.\", {schema: BUGS_SCHEMA})\n    bugs.push(...result.bugs)\n    log(`${bugs.length}/10 found`)\n  }\n\nLoop-until-budget pattern — scale depth to the user's \"+500k\" directive. Guard on budget.total: with no target set, remaining() is Infinity and the loop would run straight to the 1000-agent cap.\n  const bugs = []\n  while (budget.total && budget.remaining() > 50_000) {\n    const result = await agent(\"Find bugs in this codebase.\", {schema: BUGS_SCHEMA})\n    bugs.push(...result.bugs)\n    log(`${bugs.length} found, ${Math.round(budget.remaining()/1000)}k remaining`)\n  }\n\nComposing patterns — exhaustive review (find → dedup vs seen → diverse-lens panel → loop-until-dry):\n  const seen = new Set(), confirmed = []\n  let dry = 0\n  while (dry < 2) {                                              // loop-until-dry\n    const found = (await parallel(FINDERS.map(f => () =>          // barrier: collect all finders this round\n      agent(f.prompt, {phase: 'Find', schema: BUGS})))).filter(Boolean).flatMap(r => r.bugs)\n    const fresh = found.filter(b => !seen.has(key(b)))           // dedup vs ALL seen — plain code, not an agent\n    if (!fresh.length) { dry++; continue }\n    dry = 0; fresh.forEach(b => seen.add(key(b)))\n    const judged = await parallel(fresh.map(b => () =>           // every fresh bug judged concurrently...\n      parallel(['correctness','security','repro'].map(lens => () =>   // ...each by 3 distinct lenses\n        agent(`Judge \"${b.desc}\" via the ${lens} lens — real?`, {phase: 'Verify', schema: VERDICT})))\n        .then(vs => ({ b, real: vs.filter(Boolean).filter(v => v.real).length >= 2 }))))\n    confirmed.push(...judged.filter(v => v.real).map(v => v.b))\n  }\n  return confirmed\n  // dedup vs `seen`, NOT `confirmed` — else judge-rejected findings reappear every round and it never converges.\n\nQuality patterns — common shapes; pick by task and compose freely:\n- Adversarial verify: spawn N independent skeptics per finding, each prompted to REFUTE. Kill if ≥majority refute. Prevents plausible-but-wrong findings from surviving.\n    const votes = await parallel(Array.from({length: 3}, () => () =>\n      agent(`Try to refute: ${claim}. Default to refuted=true if uncertain.`, {schema: VERDICT})))\n    const survives = votes.filter(Boolean).filter(v => !v.refuted).length >= 2\n- Perspective-diverse verify: when a finding can fail in more than one way, give each verifier a distinct lens (correctness, security, perf, does-it-reproduce) instead of N identical refuters — diversity catches failure modes redundancy can't.\n- Judge panel: generate N independent attempts from different angles (e.g. MVP-first, risk-first, user-first), score with parallel judges, synthesize from the winner while grafting the best ideas from runners-up. Beats one-attempt-iterated when the solution space is wide.\n- Loop-until-dry: for unknown-size discovery (bugs, issues, edge cases), keep spawning finders until K consecutive rounds return nothing new. Simple counters (while count < N) miss the tail.\n- Multi-modal sweep: parallel agents each searching a different way (by-container, by-content, by-entity, by-time). Each is blind to what the others surface; useful when one search angle won't find everything.\n- Completeness critic: a final agent that asks \"what's missing — modality not run, claim unverified, source unread?\" What it finds becomes the next round of work.\n- No silent caps: if a workflow bounds coverage (top-N, no-retry, sampling), `log()` what was dropped — silent truncation reads as \"covered everything\" when it didn't.\n\nScale to what the user asked for. \"find any bugs\" → a few finders, single-vote verify. \"thoroughly audit this\" or \"be comprehensive\" → larger finder pool, 3–5 vote adversarial pass, synthesis stage. When unsure, lean toward thoroughness for research/review/audit requests and toward brevity for quick checks.\n\nThese patterns aren't exhaustive — compose novel harnesses when the task calls for it (tournament brackets, self-repair loops, staged escalation, whatever fits).\n\nUse this tool for multi-step orchestration where control flow should be deterministic (loops, conditionals, fan-out) rather than model-driven.\n\n## Resume\n\nThe tool result includes a runId. To resume after a pause, kill, or script edit, relaunch with Workflow({scriptPath, resumeFromRunId}) — the longest unchanged prefix of agent() calls returns cached results instantly; the first edited/new call and everything after it runs live. Same script + same args → 100% cache hit. Date.now()/Math.random()/new Date() are unavailable in scripts (they would break this) — stamp results after the workflow returns, or pass timestamps via args. Fallback when no journal is available: Read agent-<id>.jsonl files in the transcript directory and hand-author a continuation script.";
const RESUME_WORKFLOW_RUN_DESCRIPTION: &str = "Resumes a dynamic-workflow run whose status is `stopped` — the user cancelled it, you stopped it with TaskStop, a provider-side error stopped it (expired sign-in, model not in the plan, quota cap), or the process that owned it exited (`interrupted`). The run continues under the same run ID: finished steps are replayed from the journal without spending tokens, unfinished steps are dispatched again. The one stopped run that is NOT resumable is a `superseded` one: an AmendWorkflow replaced it, and its successor is the live run.\n\n- Takes run_id — from CreateWorkflow's or AmendWorkflow's result, from a completion notification, or from GetWorkflowRun / ListWorkflowRuns.\n- The resumed run is backgrounded: you will be notified with the final output when it completes. Do not poll it; continue with other work, or end your turn if the user asked you to wait.\n- An `errored` run (the script itself failed) is NOT resumable — replaying it would fail the same way. Fix the script and submit it with AmendWorkflow instead. A completed run is not resumable either; a `superseded` run is refused with the successor's ID.\n- Stop reason `user` means the user stopped it on purpose: resume it only when the user asks you to; never resume a run the user just cancelled on your own initiative. Reason `model` is your own TaskStop. Reason `provider` means a provider-side error stopped it: resolve the cause with the user first (the stop notification names it), then resume. The exception is a usage cap with a known reset time: WitCode resumes that run by itself after the reset, so do not resume it before then. Reason `interrupted` (the process died) is different: continuing it is usually what the user wants.";
const LIST_WORKFLOW_RUNS_DESCRIPTION: &str = "Lists this project's dynamic-workflow runs (the session's working directory is the project key), most recently updated first. Includes runs started by other sessions. Pass a run ID to GetWorkflowRun for progress detail, the log tail, the final result, or the failure.";
const GET_WORKFLOW_RUN_DESCRIPTION: &str = "Returns the current state of one dynamic-workflow run: progress, token usage and the tail of its log() narration while it runs; the final result once it completed; the structured failure if it errored or was stopped. This is an instant snapshot and never waits.";
const RESOLVE_WORKFLOW_QUESTION_DESCRIPTION: &str = "Answers a blocking question that a subagent escalated from inside a RUNNING dynamic-workflow run.\n\n- Takes question_id — the ID from the escalation notification (it looks like `dwfq-...`). If that notification was lost, GetWorkflowRun lists the questions a run still owes an answer to.\n- The run keeps running the whole time: only the subagent that asked is parked on its call, while every other subagent and the script's control flow keep going. Your answer becomes that call's result verbatim and the subagent continues from there.\n- Answer directly and actionably. If you are not sure, look at the run first with GetWorkflowRun, or ask the user with AskUserQuestion, then come back and answer — nothing answers on your behalf, and the subagent waits indefinitely.\n- If the question reveals the SCRIPT is structurally broken (a broken gate, wrong control flow), a sentence cannot fix that: cancel the run and continue with a revised script via CreateWorkflow's `resume_from`.";

// -----------------------------------------------
// Shared helpers
// -----------------------------------------------

fn workflow_source_missing_error(what: &str) -> String {
    if what == "snippet" {
        format!(
            "No snippet source arrived. Pass `code` for the snippet inline, or `path` for a file holding it. {WORKFLOW_SOURCE_MISSING_HINT}"
        )
    } else {
        format!(
            "No workflow source arrived. Pass `script` for a one-off script written inline, `saved` to run a workflow saved in this project, or `path` for a script file on disk. {WORKFLOW_SOURCE_MISSING_HINT}"
        )
    }
}

fn optional_string_field(
    object: &Map<String, Value>,
    key: &str,
    min_chars: usize,
    max_chars: Option<usize>,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => {
            let count = text.chars().count();
            if count < min_chars {
                return Err(format!(
                    "`{key}` must contain at least {min_chars} character(s)"
                ));
            }
            if let Some(max) = max_chars {
                if count > max {
                    return Err(format!("`{key}` must contain at most {max} character(s)"));
                }
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn required_string_field(
    object: &Map<String, Value>,
    key: &str,
    min_chars: usize,
) -> Result<String, String> {
    optional_string_field(object, key, min_chars, None)?
        .ok_or_else(|| format!("`{key}` is required"))
}

fn run_not_found_failure(run_id: &str) -> ToolError {
    handler_failure(
        2,
        format!(
            "run_not_found: no workflow run with ID {run_id} exists for this project. Use ListWorkflowRuns to see the runs that do."
        ),
    )
}

fn introspection_unavailable_failure() -> ToolError {
    handler_failure(
        1,
        "workflow_introspection_unavailable: this session cannot read workflow runs — workflow execution is not available here, so no run history is reachable. This is a capability gap, not an empty project.",
    )
}

fn format_create_workflow_like_output(tool_name: &str, output: &Value) -> String {
    let valid = output.get("ok").is_some_and(Value::is_boolean)
        && output.get("diagnostics").is_some_and(Value::is_array)
        && output.get("response").is_some_and(Value::is_string);
    if !valid {
        return format!("{tool_name} returned an invalid result.");
    }
    output
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// -----------------------------------------------
// Model reference resolution
// -----------------------------------------------

fn split_model_reasoning_level(text: &str) -> (&str, Option<&str>) {
    let slash = text.find('/');
    let search_from = slash.map(|index| index + 1).unwrap_or(0);
    if let Some(relative) = text[search_from..].find('$') {
        let index = search_from + relative;
        if index > search_from && index + 1 < text.len() {
            return (&text[..index], Some(&text[index + 1..]));
        }
    }
    (text, None)
}

fn same_model_token(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

fn catalog_entry_is_current(
    catalog: &crate::tool::ports::ModelCatalog,
    entry: &crate::tool::ports::ModelEntry,
) -> bool {
    catalog.current.as_deref().is_some_and(|current| {
        let base = current.split('$').next().unwrap_or(current);
        same_model_token(base, &entry.id())
    })
}

async fn resolve_subagent_model(
    context: &ToolContext,
    requested: &str,
) -> Result<String, ToolError> {
    let Some(port) = context.ports.model_catalog.clone() else {
        return Err(handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            SUBAGENT_MODEL_UNAVAILABLE,
        ));
    };
    let catalog = port.list_models().await.map_err(ToolError::Core)?;
    let text = requested.trim();
    let (reference, level) = split_model_reasoning_level(text);
    let qualified = reference.find('/').is_some_and(|index| index > 0);
    let matches: Vec<&crate::tool::ports::ModelEntry> = catalog
        .models
        .iter()
        .filter(|entry| {
            if qualified {
                let slash = reference.find('/').unwrap_or(0);
                let provider = &reference[..slash];
                let model = &reference[slash + 1..];
                same_model_token(&entry.provider, provider) && same_model_token(&entry.model, model)
            } else {
                same_model_token(&entry.model, reference)
            }
        })
        .collect();
    if matches.is_empty() {
        let candidates: Vec<&crate::tool::ports::ModelEntry> = catalog
            .models
            .iter()
            .filter(|entry| entry.disabled_reason.is_none())
            .collect();
        let shown: Vec<String> = candidates
            .iter()
            .take(40)
            .map(|entry| {
                format!(
                    "{}{}",
                    entry.id(),
                    if catalog_entry_is_current(&catalog, entry) {
                        " [current]"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let mut lines = shown;
        if candidates.len() > 40 {
            lines.push(format!("… and {} more.", candidates.len() - 40));
        }
        let body = if candidates.is_empty() {
            "No models are configured on this host.".to_string()
        } else {
            format!("Available models:\n{}", lines.join("\n"))
        };
        return Err(handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!(
                "No configured model matches `{text}`. {body}\n\nPass one of these ids, or call ListModels."
            ),
        ));
    }
    let enabled: Vec<&crate::tool::ports::ModelEntry> = matches
        .iter()
        .copied()
        .filter(|entry| entry.disabled_reason.is_none())
        .collect();
    if enabled.is_empty() {
        let reasons = matches
            .iter()
            .map(|entry| {
                format!(
                    "{}: {}",
                    entry.id(),
                    entry.disabled_reason.as_deref().unwrap_or("disabled")
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!("The configured model `{text}` is disabled on this host ({reasons})."),
        ));
    }
    let current_entry = catalog
        .models
        .iter()
        .find(|entry| catalog_entry_is_current(&catalog, entry));
    let guarded = !qualified && current_entry.is_some();
    let home: Vec<&crate::tool::ports::ModelEntry> = if guarded {
        let current = current_entry.expect("checked");
        enabled
            .iter()
            .copied()
            .filter(|entry| same_model_token(&entry.provider, &current.provider))
            .collect()
    } else {
        enabled.clone()
    };
    if guarded && home.is_empty() {
        let current = current_entry.expect("checked");
        let lines = enabled
            .iter()
            .map(|entry| entry.id())
            .collect::<Vec<_>>()
            .join("\n");
        let provider_label = current.display_name.as_deref().unwrap_or(&current.provider);
        return Err(handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!(
                "`{text}` is not configured under the session's provider ({provider_label}), only under:\n{lines}\n\nA bare model name never moves the subagents to another provider. Do not pick one on your own: if you think it would help, ask the user first; once they asked for that model, pass its full `providerId/modelId`."
            ),
        ));
    }
    let selected = if home.len() == 1 {
        Some(home[0])
    } else {
        home.iter()
            .copied()
            .find(|entry| catalog_entry_is_current(&catalog, entry))
    };
    let Some(entry) = selected else {
        let lines = home
            .iter()
            .map(|entry| entry.id())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!(
                "Multiple configured models match `{text}`:\n{lines}\n\nPass the full `providerId/modelId`."
            ),
        ));
    };
    let chosen_level = match level {
        Some(level_text) => {
            let matched = entry
                .reasoning_levels
                .iter()
                .find(|candidate| same_model_token(candidate, level_text));
            match matched {
                Some(level_value) => Some(level_value.clone()),
                None => {
                    return Err(handler_failure(
                        CREATE_WORKFLOW_FAILURE_CODE,
                        format!(
                            "Unknown reasoning level `{level_text}` for {}. Available levels: {}.",
                            entry.id(),
                            entry.reasoning_levels.join(", ")
                        ),
                    ))
                }
            }
        }
        None => {
            if entry.reasoning_levels.is_empty() {
                None
            } else {
                entry.default_reasoning_level.clone()
            }
        }
    };
    Ok(match chosen_level {
        Some(level_value) => format!("{}${level_value}", entry.id()),
        None => entry.id(),
    })
}

// -----------------------------------------------
// Saved args declaration description
// -----------------------------------------------

fn describe_saved_args_declaration(label: &str, args: Option<&Value>) -> String {
    let declared = args.and_then(Value::as_object);
    let count = declared.map(Map::len).unwrap_or(0);
    if count == 0 {
        return format!("{label} declares no arguments.");
    }
    let mut lines = vec![format!("{label} declares:")];
    if let Some(args_map) = declared {
        for (key, spec) in args_map {
            let mut notes = Vec::new();
            if let Some(arg_type) = spec.get("type").and_then(Value::as_str) {
                notes.push(arg_type.to_string());
            }
            notes.push(
                if spec.get("required").and_then(Value::as_bool) == Some(true) {
                    "required".to_string()
                } else {
                    "optional".to_string()
                },
            );
            if let Some(default) = spec.get("default") {
                notes.push(format!(
                    "default {}",
                    serde_json::to_string(default).unwrap_or_else(|_| "null".to_string())
                ));
            }
            let description = spec
                .get("description")
                .and_then(Value::as_str)
                .map(|text| format!(": {text}"))
                .unwrap_or_default();
            lines.push(format!("- {key} ({}){description}", notes.join(", ")));
        }
    }
    lines.join("\n")
}

// -----------------------------------------------
// CreateWorkflow
// -----------------------------------------------

#[derive(Debug, Clone)]
struct CreateWorkflowSavedSource {
    name: String,
    args: Option<Value>,
    scope: Option<String>,
    path: Option<String>,
}

#[derive(Debug, Clone)]
struct CreateWorkflowInput {
    name: Option<String>,
    script: Option<String>,
    saved: Option<CreateWorkflowSavedSource>,
    path: Option<String>,
    args: Option<Value>,
    max_concurrency: Option<u64>,
    subagent_model: Option<String>,
}

fn parse_create_workflow_input(input: &Value) -> Result<CreateWorkflowInput, String> {
    check_allowed_fields(
        input,
        &[
            "name",
            "script",
            "saved",
            "path",
            "args",
            "max_concurrency",
            "subagent_model",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    let name = optional_string_field(object, "name", 1, None)?;
    let script = match object.get("script") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err("`script` must be a string".to_string()),
    };
    let saved = match object.get("saved") {
        None => None,
        Some(value) => {
            let Some(saved_obj) = value.as_object() else {
                return Err("`saved` must be an object".to_string());
            };
            for key in saved_obj.keys() {
                if !matches!(key.as_str(), "name" | "args" | "scope" | "path") {
                    return Err(format!("Unknown saved source field: {key}"));
                }
            }
            let saved_name = required_string_field(saved_obj, "name", 1)?;
            if saved_name.chars().count() > 64 {
                return Err("`saved.name` must contain at most 64 character(s)".to_string());
            }
            let saved_args = match saved_obj.get("args") {
                None => None,
                Some(Value::Object(map)) => Some(Value::Object(map.clone())),
                Some(_) => return Err("`saved.args` must be an object".to_string()),
            };
            let saved_scope = match saved_obj.get("scope") {
                None => None,
                Some(Value::String(scope)) if scope == "project" || scope == "global" => {
                    Some(scope.clone())
                }
                Some(_) => {
                    return Err("`saved.scope` must be either \"project\" or \"global\"".to_string())
                }
            };
            let saved_path = optional_string_field(saved_obj, "path", 1, None)?;
            Some(CreateWorkflowSavedSource {
                name: saved_name,
                args: saved_args,
                scope: saved_scope,
                path: saved_path,
            })
        }
    };
    let path = optional_string_field(object, "path", 1, None)?;
    let args = match object.get("args") {
        None => None,
        Some(Value::Object(map)) => Some(Value::Object(map.clone())),
        Some(_) => return Err("`args` must be an object".to_string()),
    };
    let max_concurrency = match object.get("max_concurrency") {
        None => None,
        Some(Value::Number(number)) => {
            let value = number.as_u64().or_else(|| {
                number
                    .as_i64()
                    .filter(|value| *value > 0)
                    .map(|value| value as u64)
            });
            match value {
                Some(value) if value >= 1 => Some(value),
                _ => return Err("`max_concurrency` must be a positive integer".to_string()),
            }
        }
        Some(_) => return Err("`max_concurrency` must be a positive integer".to_string()),
    };
    let subagent_model = match object.get("subagent_model") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err("`subagent_model` must contain at least 1 character(s)".to_string());
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err("`subagent_model` must be a string".to_string()),
    };
    Ok(CreateWorkflowInput {
        name,
        script,
        saved,
        path,
        args,
        max_concurrency,
        subagent_model,
    })
}

fn validate_create_workflow_source(input: &CreateWorkflowInput) -> Result<(), String> {
    let source_count = [
        input.script.is_some(),
        input.saved.is_some(),
        input.path.is_some(),
    ]
    .iter()
    .filter(|present| **present)
    .count();
    if source_count == 0 {
        return Err(workflow_source_missing_error("workflow"));
    }
    if source_count > 1 {
        return Err(CREATE_WORKFLOW_SOURCE_CONFLICT_ERROR.to_string());
    }
    if input.args.is_some() && input.path.is_none() {
        return Err(CREATE_WORKFLOW_ARGS_WITHOUT_PATH_ERROR.to_string());
    }
    Ok(())
}

fn normalize_max_concurrency(value: u64) -> u64 {
    value.max(1)
}

fn saved_resolve_error(
    context: &ToolContext,
    name: &str,
    scope: Option<&str>,
    error: ResolveSavedWorkflowError,
) -> ToolError {
    match error {
        ResolveSavedWorkflowError::InvalidName { detail } => handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!("'{name}' is not a usable workflow name: {detail}"),
        ),
        ResolveSavedWorkflowError::ParseError { path, detail } => handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!(
                "The saved workflow '{name}' at {} could not be read: {detail}\n\nIts metadata block is malformed — most likely hand-edited. Fix the file, or save the workflow again.",
                path.to_string_lossy()
            ),
        ),
        ResolveSavedWorkflowError::ReadError { path, detail } => handler_failure(
            CREATE_WORKFLOW_FAILURE_CODE,
            format!(
                "The saved workflow '{name}' at {} could not be read: {detail}",
                path.to_string_lossy()
            ),
        ),
        ResolveSavedWorkflowError::NotFound => {
            let (entries, _) = list_saved_workflows(context);
            let tagged: Vec<String> = entries
                .iter()
                .filter_map(|entry| {
                    let entry_name = entry.get("name").and_then(Value::as_str)?;
                    let entry_scope = entry.get("scope").and_then(Value::as_str)?;
                    Some(format!("{entry_name} ({entry_scope})"))
                })
                .collect();
            let available = if tagged.is_empty() {
                "There are no saved workflows yet, in this project or globally. Use SaveWorkflow to create one, or pass an inline `script` instead.".to_string()
            } else {
                format!(
                    "Available saved workflows: {}. Use ListSavedWorkflows for their descriptions.",
                    tagged.join(", ")
                )
            };
            let headline = match scope {
                Some(scope) => format!("No {scope} workflow named '{name}'."),
                None => format!("No saved workflow named '{name}' in this project or globally."),
            };
            handler_failure(
                CREATE_WORKFLOW_FAILURE_CODE,
                format!("{headline}\n\n{available}"),
            )
        }
    }
}

async fn resolve_create_workflow_input(
    parsed: CreateWorkflowInput,
    context: &ToolContext,
) -> Result<Value, ToolError> {
    validate_create_workflow_source(&parsed)
        .map_err(|message| handler_failure(CREATE_WORKFLOW_FAILURE_CODE, message))?;
    let resolved_model = match &parsed.subagent_model {
        Some(requested) => Some(resolve_subagent_model(context, requested).await?),
        None => None,
    };
    let normalized_concurrency = parsed.max_concurrency.map(normalize_max_concurrency);
    let mut resolved = Map::new();
    if let Some(script) = &parsed.script {
        if let Some(name) = &parsed.name {
            resolved.insert("name".to_string(), Value::String(name.clone()));
        }
        resolved.insert("script".to_string(), Value::String(script.clone()));
    } else if let Some(path) = &parsed.path {
        let file = read_workflow_script_file(context, path, true)
            .map_err(|message| handler_failure(CREATE_WORKFLOW_FAILURE_CODE, message))?;
        if file.meta.is_none() && parsed.args.is_some() {
            return Err(handler_failure(
                CREATE_WORKFLOW_FAILURE_CODE,
                format!(
                    "The workflow script file {} declares no arguments (it has no `/* witcode-workflow` metadata block), so it takes none. Drop `args`, or add a block declaring them.",
                    file.described
                ),
            ));
        }
        let declaration = file.meta.as_ref().and_then(|meta| meta.get("args"));
        let validated_args = validate_saved_workflow_args(declaration, parsed.args.as_ref())
            .map_err(|errors| {
                let mut lines = vec![format!(
                    "The arguments for the workflow script file {} are not valid:",
                    file.described
                )];
                lines.extend(errors.iter().map(|error| format!("- {error}")));
                lines.push(String::new());
                lines.push(describe_saved_args_declaration(
                    &file.described,
                    declaration,
                ));
                handler_failure(CREATE_WORKFLOW_FAILURE_CODE, lines.join("\n"))
            })?;
        if let Some(name) = &parsed.name {
            resolved.insert("name".to_string(), Value::String(name.clone()));
        }
        resolved.insert("script".to_string(), Value::String(file.script));
        resolved.insert(
            "path".to_string(),
            Value::String(file.path.to_string_lossy().to_string()),
        );
        if let Some(args_object) = validated_args.as_object() {
            if !args_object.is_empty() {
                resolved.insert("args".to_string(), validated_args);
            }
        }
        if file.body_line_offset > 0 {
            resolved.insert(
                "script_line_offset".to_string(),
                json!(file.body_line_offset),
            );
        }
    } else if let Some(saved) = &parsed.saved {
        let found = resolve_saved_workflow(context, &saved.name, saved.scope.as_deref()).map_err(
            |error| saved_resolve_error(context, &saved.name, saved.scope.as_deref(), error),
        )?;
        let declaration = found.meta.get("args");
        let validated_args = validate_saved_workflow_args(declaration, saved.args.as_ref())
            .map_err(|errors| {
                let mut lines = vec![format!(
                    "The arguments for saved workflow '{}' are not valid:",
                    saved.name
                )];
                lines.extend(errors.iter().map(|error| format!("- {error}")));
                lines.push(String::new());
                lines.push(describe_saved_args_declaration(
                    &format!("'{}'", found.name),
                    declaration,
                ));
                handler_failure(CREATE_WORKFLOW_FAILURE_CODE, lines.join("\n"))
            })?;
        let run_name = parsed.name.clone().unwrap_or_else(|| found.name.clone());
        let saved_block = json!({
            "name": found.name,
            "args": validated_args,
            "path": found.path.to_string_lossy(),
            "scope": found.scope
        });
        resolved.insert("name".to_string(), Value::String(run_name));
        resolved.insert("script".to_string(), Value::String(found.script));
        resolved.insert("saved".to_string(), saved_block);
        if found.body_line_offset > 0 {
            resolved.insert(
                "script_line_offset".to_string(),
                json!(found.body_line_offset),
            );
        }
        let _ = saved.path;
    }
    if let Some(concurrency) = normalized_concurrency {
        resolved.insert("max_concurrency".to_string(), json!(concurrency));
    }
    if let Some(model) = resolved_model {
        resolved.insert("subagent_model".to_string(), Value::String(model));
    }
    Ok(Value::Object(resolved))
}

pub struct CreateWorkflowHandler;

#[async_trait]
impl ToolHandler for CreateWorkflowHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_create_workflow_input(&input)
            .map_err(|message| handler_failure(CREATE_WORKFLOW_FAILURE_CODE, message))?;
        let resolved = resolve_create_workflow_input(parsed, context).await?;
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(configuration_error(
                "workflow_execution_unavailable: this session cannot execute workflows — workflow execution is not available here. This is a capability gap, not an invalid script.",
            ));
        };
        port.create_workflow(&resolved, context)
            .await
            .map_err(ToolError::Core)
    }
}

pub fn create_create_workflow_tool_spec() -> ToolSpec {
    let saved_schema = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": 64},
            "args": {"type": "object"},
            "scope": {"type": "string", "enum": ["project", "global"]},
            "path": {"type": "string", "minLength": 1}
        },
        "required": ["name"],
        "additionalProperties": false
    });
    let schema = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "minLength": 1},
            "script": {"type": "string"},
            "saved": saved_schema,
            "path": {"type": "string", "minLength": 1},
            "args": {"type": "object"},
            "max_concurrency": {"type": "integer", "minimum": 1},
            "subagent_model": {"type": "string", "minLength": 1}
        },
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        CREATE_WORKFLOW_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        true,
    )
    .description(CREATE_WORKFLOW_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "createWorkflow",
        "createWorkflow.runConfirmation: user must confirm running the analyzed script",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .always_ask(true)
    .ask_allow_always(AskAllowAlways::Session)
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Typecheck a dynamic-workflow script and start a background run",
            permission,
            Arc::new(CreateWorkflowHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        match parse_create_workflow_input(input) {
            Ok(parsed) => validate_create_workflow_source(&parsed).map_err(|message| {
                crate::error::ToolHandlerFailure::new(
                    i64::from(CREATE_WORKFLOW_FAILURE_CODE),
                    message,
                )
            }),
            Err(_) => Ok(()),
        }
    }));
    spec.format_model_content = Some(Arc::new(|output| {
        format_create_workflow_like_output(CREATE_WORKFLOW_TOOL_NAME, output)
    }));
    spec
}

// -----------------------------------------------
// AmendWorkflow
// -----------------------------------------------

#[derive(Debug, Clone)]
struct AmendWorkflowInput {
    run_id: String,
    script: Option<String>,
    path: Option<String>,
    name: Option<String>,
    max_concurrency: Option<Value>,
    subagent_model: Option<Value>,
}

fn parse_amend_workflow_input(input: &Value) -> Result<AmendWorkflowInput, String> {
    check_allowed_fields(
        input,
        &[
            "run_id",
            "script",
            "path",
            "name",
            "max_concurrency",
            "subagent_model",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    let run_id = required_string_field(object, "run_id", 1)?;
    let script = optional_string_field(object, "script", 1, None)?;
    let path = optional_string_field(object, "path", 1, None)?;
    let name = optional_string_field(object, "name", 1, None)?;
    let max_concurrency = match object.get("max_concurrency") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(Value::Number(number)) => {
            let positive = number.as_u64().filter(|value| *value > 0).or_else(|| {
                number
                    .as_i64()
                    .filter(|value| *value > 0)
                    .map(|value| value as u64)
            });
            match positive {
                Some(value) => Some(json!(normalize_max_concurrency(value))),
                None => return Err("`max_concurrency` must be a positive integer".to_string()),
            }
        }
        Some(_) => return Err("`max_concurrency` must be a positive integer or null".to_string()),
    };
    let subagent_model = match object.get("subagent_model") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err("`subagent_model` must contain at least 1 character(s)".to_string());
            }
            Some(Value::String(trimmed.to_string()))
        }
        Some(_) => return Err("`subagent_model` must be a string or null".to_string()),
    };
    Ok(AmendWorkflowInput {
        run_id,
        script,
        path,
        name,
        max_concurrency,
        subagent_model,
    })
}

fn validate_amend_workflow_source(input: &AmendWorkflowInput) -> Result<(), String> {
    if input.script.is_some() && input.path.is_some() {
        return Err(AMEND_WORKFLOW_SOURCE_ERROR.to_string());
    }
    Ok(())
}

pub struct AmendWorkflowHandler;

#[async_trait]
impl ToolHandler for AmendWorkflowHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed =
            parse_amend_workflow_input(&input).map_err(|message| handler_failure(1, message))?;
        validate_amend_workflow_source(&parsed)
            .map_err(|message| handler_failure(AMEND_WORKFLOW_INPUT_FAILURE_CODE, message))?;
        let mut resolved = Map::new();
        resolved.insert("run_id".to_string(), Value::String(parsed.run_id.clone()));
        if let Some(name) = &parsed.name {
            resolved.insert("name".to_string(), Value::String(name.clone()));
        }
        if let Some(path) = &parsed.path {
            let file = read_workflow_script_file(context, path, true).map_err(|message| {
                handler_failure(
                    25,
                    format!(
                        "workflow_script_file_unreadable: {message} Nothing was stopped or created."
                    ),
                )
            })?;
            resolved.insert("script".to_string(), Value::String(file.script));
            resolved.insert(
                "path".to_string(),
                Value::String(file.path.to_string_lossy().to_string()),
            );
            if file.body_line_offset > 0 {
                resolved.insert(
                    "script_line_offset".to_string(),
                    json!(file.body_line_offset),
                );
            }
        } else if let Some(script) = &parsed.script {
            resolved.insert("script".to_string(), Value::String(script.clone()));
        } else {
            return Err(handler_failure(
                26,
                format!(
                    "workflow_amend_script_unavailable: this host cannot read run {}'s stored script, so the script cannot be omitted here — pass the whole script as `script`, or its file as `path`. Nothing was stopped or created.",
                    parsed.run_id
                ),
            ));
        }
        if let Some(Value::String(text)) = &parsed.subagent_model {
            let canonical = resolve_subagent_model(context, text).await?;
            resolved.insert("subagent_model".to_string(), Value::String(canonical));
        }
        if let Some(Value::Number(number)) = &parsed.max_concurrency {
            if let Some(value) = number.as_u64() {
                resolved.insert("max_concurrency".to_string(), json!(value));
            }
        }
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(handler_failure(
                21,
                "workflow_amend_unavailable: this session cannot amend workflow runs — workflow execution is not available here. This is a capability gap, not a status problem.",
            ));
        };
        let resolved_value = Value::Object(resolved);
        match port.amend_workflow(&resolved_value, context).await {
            Ok(output) => Ok(output),
            Err(error) => {
                let Some(reason) = error.code.clone() else {
                    return Err(ToolError::Core(error));
                };
                let run_id = parsed.run_id.as_str();
                match reason.as_str() {
                    "run_not_found" | "not_found" => Err(run_not_found_failure(run_id)),
                    "missing_boundaries" => Err(handler_failure(
                        22,
                        format!(
                            "workflow_amend_missing_boundaries: run {run_id}'s journal predates transcript-boundary bookkeeping (or its boundaries were never recorded), so its finished asks cannot seed an amended run — there is no fallback. Submit this script as a fresh CreateWorkflow instead. Nothing was stopped or created."
                        ),
                    )),
                    _ => Err(handler_failure(
                        22,
                        format!(
                            "workflow_amend_refused: the workflow runtime refused to amend run {run_id} (reason: {reason}). Nothing was stopped or created."
                        ),
                    )),
                }
            }
        }
    }
}

pub fn create_amend_workflow_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "run_id": {"type": "string", "minLength": 1},
            "script": {"type": "string", "minLength": 1},
            "path": {"type": "string", "minLength": 1},
            "name": {"type": "string", "minLength": 1},
            "max_concurrency": {"type": ["integer", "null"], "minimum": 1},
            "subagent_model": {"type": ["string", "null"], "minLength": 1}
        },
        "required": ["run_id"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        AMEND_WORKFLOW_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        true,
    )
    .description(AMEND_WORKFLOW_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "createWorkflow",
        "amendWorkflow.runConfirmation: user must confirm running the revised script",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .always_ask(true)
    .ask_allow_always(AskAllowAlways::Session)
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Revise an existing dynamic-workflow run with a new script",
            permission,
            Arc::new(AmendWorkflowHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        match parse_amend_workflow_input(input) {
            Ok(parsed) => validate_amend_workflow_source(&parsed).map_err(|message| {
                crate::error::ToolHandlerFailure::new(
                    i64::from(AMEND_WORKFLOW_INPUT_FAILURE_CODE),
                    message,
                )
            }),
            Err(_) => Ok(()),
        }
    }));
    spec.format_model_content = Some(Arc::new(|output| {
        format_create_workflow_like_output(AMEND_WORKFLOW_TOOL_NAME, output)
    }));
    spec
}

// -----------------------------------------------
// FillWorkflowHole
// -----------------------------------------------

#[derive(Debug, Clone)]
struct FillWorkflowHoleInput {
    run_id: String,
    hole_id: String,
    script: Option<String>,
    path: Option<String>,
}

fn parse_fill_workflow_hole_input(input: &Value) -> Result<FillWorkflowHoleInput, String> {
    check_allowed_fields(input, &["run_id", "hole_id", "script", "path"])?;
    let object = input.as_object().expect("checked object");
    let run_id = required_string_field(object, "run_id", 1)?;
    let hole_id = required_string_field(object, "hole_id", 1)?;
    let script = optional_string_field(object, "script", 1, None)?;
    let path = optional_string_field(object, "path", 1, None)?;
    Ok(FillWorkflowHoleInput {
        run_id,
        hole_id,
        script,
        path,
    })
}

fn validate_fill_workflow_hole_source(input: &FillWorkflowHoleInput) -> Result<(), String> {
    let count = [input.script.is_some(), input.path.is_some()]
        .iter()
        .filter(|present| **present)
        .count();
    if count != 1 {
        return Err(FILL_WORKFLOW_HOLE_SOURCE_ERROR.to_string());
    }
    Ok(())
}

fn read_fill_file(
    context: &ToolContext,
    input_path: &str,
) -> Result<(PathBuf, String, String), ToolError> {
    let cwd_string = context.working_directory.to_string_lossy().to_string();
    let workspace_string = context.workspace_root.to_string_lossy().to_string();
    let absolute = resolve_workspace_path(input_path, &cwd_string, &workspace_string, "read")
        .map_err(|error| {
            handler_failure(
                34,
                format!(
                    "workflow_fill_file_unreadable: {input_path} could not be read: {}. Pass `path` for the fill file a previous result named, or submit the body inline as `script`. Nothing was filled.",
                    error.message
                ),
            )
        })?;
    let described = describe_workflow_script_path(&absolute, &context.working_directory);
    let source = fs::read_to_string(&absolute).map_err(|error| {
        handler_failure(
            34,
            format!(
                "workflow_fill_file_unreadable: {described} could not be read: {error}. Pass `path` for the fill file a previous result named, or submit the body inline as `script`. Nothing was filled."
            ),
        )
    })?;
    if source.is_empty() {
        return Err(handler_failure(
            34,
            format!(
                "workflow_fill_file_unreadable: {described} is empty. Pass `path` for the fill file a previous result named, or submit the body inline as `script`. Nothing was filled."
            ),
        ));
    }
    Ok((absolute, described, source))
}

pub struct FillWorkflowHoleHandler;

#[async_trait]
impl ToolHandler for FillWorkflowHoleHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_fill_workflow_hole_input(&input)
            .map_err(|message| handler_failure(1, message))?;
        validate_fill_workflow_hole_source(&parsed)
            .map_err(|message| handler_failure(FILL_WORKFLOW_HOLE_INPUT_FAILURE_CODE, message))?;
        let mut resolved = Map::new();
        resolved.insert("run_id".to_string(), Value::String(parsed.run_id.clone()));
        resolved.insert("hole_id".to_string(), Value::String(parsed.hole_id.clone()));
        if let Some(path) = &parsed.path {
            let (absolute, described, source) = read_fill_file(context, path)?;
            let _ = described;
            resolved.insert("script".to_string(), Value::String(source));
            resolved.insert(
                "path".to_string(),
                Value::String(absolute.to_string_lossy().to_string()),
            );
        } else if let Some(script) = &parsed.script {
            resolved.insert("script".to_string(), Value::String(script.clone()));
        }
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(handler_failure(
                31,
                "workflow_fill_unavailable: this session cannot fill workflow holes — workflow execution is not available here. This is a capability gap, not a bad hole id.",
            ));
        };
        let resolved_value = Value::Object(resolved);
        match port.fill_workflow_hole(&resolved_value, context).await {
            Ok(output) => Ok(output),
            Err(error) => {
                let Some(reason) = error.code.clone() else {
                    return Err(ToolError::Core(error));
                };
                let message = error.message;
                match reason.as_str() {
                    "run_not_found" | "not_found" => Err(handler_failure(
                        2,
                        format!(
                            "run_not_found: no workflow run with ID {} exists for this project. Use ListWorkflowRuns to see the runs that do. Nothing was filled: `run_id` pointed at a run that does not exist — take it from the hole notification or from ListWorkflowRuns.",
                            parsed.run_id
                        ),
                    )),
                    "hole_not_waiting" => Err(handler_failure(
                        32,
                        format!("hole_not_waiting: {message} Nothing was filled."),
                    )),
                    "fill_ids_unstable" => Err(handler_failure(
                        35,
                        format!(
                            "fill_ids_unstable: {message} This is a host fault, not a problem with your body: the hole is still waiting. Report it to the user rather than rewriting the body."
                        ),
                    )),
                    _ => Err(handler_failure(
                        32,
                        format!("workflow_fill_refused: {message} (reason: {reason})"),
                    )),
                }
            }
        }
    }
}

pub fn create_fill_workflow_hole_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "run_id": {"type": "string", "minLength": 1},
            "hole_id": {"type": "string", "minLength": 1},
            "script": {"type": "string", "minLength": 1},
            "path": {"type": "string", "minLength": 1}
        },
        "required": ["run_id", "hole_id"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        FILL_WORKFLOW_HOLE_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        true,
    )
    .description(FILL_WORKFLOW_HOLE_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "createWorkflow",
        "fillWorkflowHole.runConfirmation: user must confirm the body that joins the running script",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .always_ask(true)
    .ask_allow_always(AskAllowAlways::Session)
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Supply the body of a hole a running dynamic-workflow run is waiting at",
            permission,
            Arc::new(FillWorkflowHoleHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.validate_input = Some(Arc::new(
        |input, _ctx| match parse_fill_workflow_hole_input(input) {
            Ok(parsed) => validate_fill_workflow_hole_source(&parsed).map_err(|message| {
                crate::error::ToolHandlerFailure::new(
                    i64::from(FILL_WORKFLOW_HOLE_INPUT_FAILURE_CODE),
                    message,
                )
            }),
            Err(_) => Ok(()),
        },
    ));
    spec.format_model_content = Some(Arc::new(|output| {
        format_create_workflow_like_output(FILL_WORKFLOW_HOLE_TOOL_NAME, output)
    }));
    spec
}

// -----------------------------------------------
// EvalWorkflowSnippet
// -----------------------------------------------

#[derive(Debug, Clone)]
struct EvalWorkflowSnippetInput {
    code: Option<String>,
    path: Option<String>,
    timeout_ms: Option<u64>,
}

fn parse_eval_workflow_snippet_input(input: &Value) -> Result<EvalWorkflowSnippetInput, String> {
    check_allowed_fields(input, &["code", "path", "timeoutMs"])?;
    let object = input.as_object().expect("checked object");
    let code = optional_string_field(object, "code", 1, None)?;
    let path = optional_string_field(object, "path", 1, None)?;
    let timeout_ms = match object.get("timeoutMs") {
        None => None,
        Some(Value::Number(number)) => {
            let value = number.as_u64();
            match value {
                Some(value) if (1_000..=600_000).contains(&value) => Some(value),
                _ => {
                    return Err("`timeoutMs` must be an integer between 1000 and 600000".to_string())
                }
            }
        }
        Some(_) => return Err("`timeoutMs` must be an integer".to_string()),
    };
    Ok(EvalWorkflowSnippetInput {
        code,
        path,
        timeout_ms,
    })
}

fn validate_eval_workflow_snippet_source(input: &EvalWorkflowSnippetInput) -> Result<(), String> {
    let has_code = input.code.is_some();
    let has_path = input.path.is_some();
    if has_code == has_path {
        return Err(if has_code {
            EVAL_WORKFLOW_SNIPPET_SOURCE_CONFLICT_ERROR.to_string()
        } else {
            workflow_source_missing_error("snippet")
        });
    }
    Ok(())
}

pub struct EvalWorkflowSnippetHandler;

#[async_trait]
impl ToolHandler for EvalWorkflowSnippetHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_eval_workflow_snippet_input(&input)
            .map_err(|message| handler_failure(EVAL_WORKFLOW_SNIPPET_FAILURE_CODE, message))?;
        validate_eval_workflow_snippet_source(&parsed)
            .map_err(|message| handler_failure(EVAL_WORKFLOW_SNIPPET_FAILURE_CODE, message))?;
        let mut resolved = Map::new();
        if let Some(path) = &parsed.path {
            let file = read_workflow_script_file(context, path, false)
                .map_err(|message| handler_failure(EVAL_WORKFLOW_SNIPPET_FAILURE_CODE, message))?;
            if file.source.is_empty() {
                return Err(handler_failure(
                    EVAL_WORKFLOW_SNIPPET_FAILURE_CODE,
                    format!("The workflow script file {} is empty.", file.described),
                ));
            }
            resolved.insert("code".to_string(), Value::String(file.source.clone()));
            resolved.insert("script".to_string(), Value::String(file.source));
            resolved.insert(
                "path".to_string(),
                Value::String(file.path.to_string_lossy().to_string()),
            );
        } else if let Some(code) = &parsed.code {
            resolved.insert("code".to_string(), Value::String(code.clone()));
            resolved.insert("script".to_string(), Value::String(code.clone()));
        }
        if let Some(timeout_ms) = parsed.timeout_ms {
            resolved.insert("timeoutMs".to_string(), json!(timeout_ms));
        }
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Ok(json!({
                "ok": false,
                "diagnostics": [],
                "logs": [],
                "response": EVAL_UNAVAILABLE_NOTE,
                "durationMs": 0
            }));
        };
        port.eval_snippet(&Value::Object(resolved), context)
            .await
            .map_err(ToolError::Core)
    }
}

pub fn create_eval_workflow_snippet_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "code": {"type": "string", "minLength": 1},
            "path": {"type": "string", "minLength": 1},
            "timeoutMs": {"type": "integer", "minimum": 1000, "maximum": 600000}
        },
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        EVAL_WORKFLOW_SNIPPET_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::Workspace,
        RiskLevel::Low,
        true,
    )
    .description(EVAL_WORKFLOW_SNIPPET_DESCRIPTION)
    .timeout_ms(660_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "evalWorkflowSnippet",
        "evalWorkflowSnippet.runConfirmation: snippets carrying world.run commands must be confirmed",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Compile and synchronously run a small dynamic-workflow TypeScript snippet",
            permission,
            Arc::new(EvalWorkflowSnippetHandler),
            schema,
        ),
        660_000,
        Some(660_000),
    );
    spec.validate_input = Some(Arc::new(
        |input, _ctx| match parse_eval_workflow_snippet_input(input) {
            Ok(parsed) => validate_eval_workflow_snippet_source(&parsed).map_err(|message| {
                crate::error::ToolHandlerFailure::new(
                    i64::from(EVAL_WORKFLOW_SNIPPET_FAILURE_CODE),
                    message,
                )
            }),
            Err(_) => Ok(()),
        },
    ));
    spec.format_model_content = Some(Arc::new(format_eval_workflow_snippet_model_content));
    spec
}

pub fn format_eval_workflow_snippet_model_content(output: &Value) -> String {
    let valid = output.get("ok").is_some_and(Value::is_boolean)
        && output.get("diagnostics").is_some_and(Value::is_array)
        && output.get("logs").is_some_and(Value::is_array)
        && output.get("response").is_some_and(Value::is_string)
        && output.get("durationMs").and_then(Value::as_f64).is_some();
    if !valid {
        return "EvalWorkflowSnippet returned an invalid result.".to_string();
    }
    output
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// -----------------------------------------------
// Workflow (legacy)
// -----------------------------------------------

#[derive(Debug, Clone)]
struct LegacyWorkflowInput {
    name: Option<String>,
    resume_from_run_id: Option<String>,
    script: Option<String>,
    script_path: Option<String>,
}

fn parse_legacy_workflow_input(input: &Value) -> Result<LegacyWorkflowInput, String> {
    check_allowed_fields(
        input,
        &[
            "args",
            "description",
            "name",
            "resumeFromRunId",
            "script",
            "scriptPath",
            "title",
        ],
    )?;
    let object = input.as_object().expect("checked object");
    match object.get("description") {
        None => {}
        Some(Value::String(_)) => {}
        Some(_) => return Err("`description` must be a string".to_string()),
    }
    match object.get("title") {
        None => {}
        Some(Value::String(_)) => {}
        Some(_) => return Err("`title` must be a string".to_string()),
    }
    let name = optional_string_field(object, "name", 1, None)?;
    let resume_from_run_id = optional_string_field(object, "resumeFromRunId", 1, None)?;
    if let Some(run_id) = &resume_from_run_id {
        let valid = run_id.starts_with("wf_")
            && run_id.len() >= 9
            && run_id[3..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            return Err("`resumeFromRunId` must match pattern ^wf_[a-z0-9-]{6,}$".to_string());
        }
    }
    let script = match object.get("script") {
        None => None,
        Some(Value::String(text)) => {
            if text.chars().count() > 524_288 {
                return Err("`script` must contain at most 524288 character(s)".to_string());
            }
            Some(text.clone())
        }
        Some(_) => return Err("`script` must be a string".to_string()),
    };
    let script_path = optional_string_field(object, "scriptPath", 1, None)?;
    Ok(LegacyWorkflowInput {
        name,
        resume_from_run_id,
        script,
        script_path,
    })
}

fn validate_legacy_workflow_requirement(input: &LegacyWorkflowInput) -> Result<(), String> {
    let has_source = input
        .script_path
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        || input
            .script
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || input.name.as_deref().is_some_and(|value| !value.is_empty())
        || input
            .resume_from_run_id
            .as_deref()
            .is_some_and(|value| !value.is_empty());
    if !has_source {
        return Err("Workflow requires scriptPath, script, name, or resumeFromRunId.".to_string());
    }
    Ok(())
}

pub struct WorkflowHandler;

#[async_trait]
impl ToolHandler for WorkflowHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed =
            parse_legacy_workflow_input(&input).map_err(|message| handler_failure(1, message))?;
        validate_legacy_workflow_requirement(&parsed)
            .map_err(|message| handler_failure(1, message))?;
        if context.off_peak_turn {
            return Err(ToolError::Core(
                CoreError::new(
                    CoreErrorType::PermissionDenied,
                    "Workflow is not allowed while running an idle-time task. Run the child work with foreground Agent calls instead.",
                )
                .recoverable(true)
                .retryable(false),
            ));
        }
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(configuration_error(
                "WorkflowPort is not configured for Workflow tool",
            ));
        };
        port.start_workflow(&input, context)
            .await
            .map_err(ToolError::Core)
    }
}

pub fn create_workflow_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "args": {},
            "description": {"type": "string"},
            "name": {"type": "string", "minLength": 1},
            "resumeFromRunId": {"type": "string", "pattern": "^wf_[a-z0-9-]{6,}$"},
            "script": {"type": "string", "maxLength": 524288},
            "scriptPath": {"type": "string", "minLength": 1},
            "title": {"type": "string"}
        },
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        WORKFLOW_TOOL_NAME,
        false,
        true,
        false,
        SideEffectScope::Workspace,
        RiskLevel::High,
        true,
    )
    .description(WORKFLOW_DESCRIPTION)
    .timeout_ms(30_000)
    .max_output_bytes(24_000);
    let permission = PermBuilder::new(
        "workflow",
        "Workflow launches background child agents that may perform workspace-mutating work in yolo mode",
    )
    .risk(RiskLevel::High)
    .scope(SideEffectScope::Workspace)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Start or resume a deterministic script workflow that orchestrates multiple child agent sessions",
            permission,
            Arc::new(WorkflowHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| {
        match parse_legacy_workflow_input(input) {
            Ok(parsed) => validate_legacy_workflow_requirement(&parsed)
                .map_err(|message| crate::error::ToolHandlerFailure::new(1, message)),
            Err(_) => Ok(()),
        }
    }));
    spec.format_model_content = Some(Arc::new(format_workflow_launch_model_content));
    spec
}

pub fn format_workflow_launch_model_content(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return "Workflow launch returned an invalid result.".to_string();
    };
    let Some(status) = object.get("status").and_then(Value::as_str) else {
        return "Workflow launch returned an invalid result.".to_string();
    };
    if !matches!(status, "backgrounded" | "completed" | "failed") {
        return "Workflow launch returned an invalid result.".to_string();
    }
    let Some(run_id) = object
        .get("runId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return "Workflow launch returned an invalid result.".to_string();
    };
    let Some(response) = object.get("response").and_then(Value::as_str) else {
        return "Workflow launch returned an invalid result.".to_string();
    };
    let mut lines = vec![format!("Workflow {status}: {run_id}")];
    if let Some(script_path) = object.get("scriptPath").and_then(Value::as_str) {
        if !script_path.is_empty() {
            lines.push(format!("scriptPath: {script_path}"));
        }
    }
    lines.push(response.to_string());
    lines.join("\n")
}

// -----------------------------------------------
// ResumeWorkflowRun
// -----------------------------------------------

pub struct ResumeWorkflowRunHandler;

#[async_trait]
impl ToolHandler for ResumeWorkflowRunHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        check_allowed_fields(&input, &["run_id"]).map_err(|message| handler_failure(1, message))?;
        let run_id = required_string_field(object, "run_id", 1)
            .map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(handler_failure(
                11,
                "workflow_resume_unavailable: this session cannot resume workflow runs — workflow execution is not available here. This is a capability gap, not a status problem.",
            ));
        };
        match port.resume_workflow(&run_id, context).await {
            Ok(value) => {
                let resumed_id = value
                    .get("runId")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(run_id.as_str())
                    .to_string();
                let response = format!(
                    "The workflow run {resumed_id} has been resumed and is running in the background. It is still running — you will be notified with the final output when it completes. Do not poll it; continue with other work, or end your turn if the user asked you to wait."
                );
                Ok(json!({
                    "ok": true,
                    "runId": resumed_id,
                    "response": response,
                    "status": "backgrounded",
                    "backgroundTaskId": resumed_id
                }))
            }
            Err(error) => {
                let Some(reason) = error.code.clone() else {
                    return Err(ToolError::Core(error));
                };
                match reason.as_str() {
                    "not_found" | "run_not_found" => Err(run_not_found_failure(&run_id)),
                    "compile_failed" => {
                        let detail = if error.message.is_empty() {
                            String::new()
                        } else {
                            format!("\n{}", error.message)
                        };
                        Err(handler_failure(
                            17,
                            format!(
                                "workflow_run_compile_failed: the stored script of run {run_id} no longer compiles against the current workflow facade, so it cannot be replayed as-is. Rewrite it for the current facade and submit it with AmendWorkflow, which keeps the finished work of this run.{detail}"
                            ),
                        ))
                    }
                    "not_resumable" => Err(handler_failure(
                        12,
                        "workflow_run_not_resumable: this run is not in the resumable set — only a `stopped` run can be resumed (any stop reason except `superseded`). An `errored` run needs a corrected script submitted with AmendWorkflow; a completed run has nothing to resume. Check the status with GetWorkflowRun.",
                    )),
                    "superseded" => Err(handler_failure(
                        16,
                        format!(
                            "workflow_run_superseded: run {run_id} was stopped by an AmendWorkflow and superseded; its unfinished work belongs to the successor run (see GetWorkflowRun's <superseded_by>). Read or amend the successor instead of resuming this run."
                        ),
                    )),
                    "already_running" => Err(handler_failure(
                        13,
                        "workflow_run_already_running: this run is already in flight in this session's workflow runtime. Wait for its completion notification instead of resuming it again.",
                    )),
                    "script_missing" => Err(handler_failure(
                        14,
                        "workflow_run_script_missing: this run's journal record has no stored script text (it predates script persistence), so there is nothing to re-run. Start a fresh run with CreateWorkflow instead.",
                    )),
                    "script_mismatch" => Err(handler_failure(
                        15,
                        format!(
                            "workflow_run_script_mismatch: the stored script hash for run {run_id} no longer matches the stored script text — the journal record was modified by an outside force. Start a fresh run with CreateWorkflow instead."
                        ),
                    )),
                    _ => Err(handler_failure(
                        12,
                        format!(
                            "workflow_run_not_resumable: the workflow runtime refused to resume run {run_id} (reason: {reason})."
                        ),
                    )),
                }
            }
        }
    }
}

pub fn create_resume_workflow_run_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "run_id": {"type": "string", "minLength": 1}
        },
        "required": ["run_id"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        RESUME_WORKFLOW_RUN_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(RESUME_WORKFLOW_RUN_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "resumeWorkflowRun",
        "resumeWorkflowRun.runConfirmation: resuming continues executing a stopped workflow run",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Resume a stopped dynamic-workflow run under the same run ID",
            permission,
            Arc::new(ResumeWorkflowRunHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.format_model_content = Some(Arc::new(format_resume_workflow_run_model_content));
    spec
}

pub fn format_resume_workflow_run_model_content(output: &Value) -> String {
    let valid = output.get("ok") == Some(&Value::Bool(true))
        && output
            .get("runId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        && output.get("response").is_some_and(Value::is_string)
        && output.get("status").and_then(Value::as_str) == Some("backgrounded")
        && output
            .get("backgroundTaskId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());
    if !valid {
        return "ResumeWorkflowRun returned an invalid result.".to_string();
    }
    output
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// -----------------------------------------------
// ListWorkflowRuns
// -----------------------------------------------

const WORKFLOW_RUN_STATUSES: &[&str] = &["completed", "errored", "pending", "running", "stopped"];

fn parse_list_workflow_runs_input(input: &Value) -> Result<(u32, Option<Vec<String>>), String> {
    check_allowed_fields(input, &["limit", "statuses"])?;
    let object = input.as_object().expect("checked object");
    let limit = match object.get("limit") {
        None => 20,
        Some(Value::Number(number)) => {
            let raw = number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| "`limit` must be a finite number".to_string())?;
            let truncated = raw.trunc();
            let clamped = truncated.clamp(1.0, 50.0);
            clamped as u32
        }
        Some(_) => return Err("`limit` must be a number".to_string()),
    };
    let statuses = match object.get("statuses") {
        None => None,
        Some(Value::Array(items)) => {
            let mut statuses = Vec::with_capacity(items.len());
            for item in items {
                let Some(status) = item.as_str() else {
                    return Err("`statuses` must be an array of strings".to_string());
                };
                if !WORKFLOW_RUN_STATUSES.contains(&status) {
                    return Err(format!("Unknown workflow run status: {status}"));
                }
                statuses.push(status.to_string());
            }
            Some(statuses)
        }
        Some(_) => return Err("`statuses` must be an array".to_string()),
    };
    Ok((limit, statuses))
}

pub struct ListWorkflowRunsHandler;

#[async_trait]
impl ToolHandler for ListWorkflowRunsHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (limit, statuses) = parse_list_workflow_runs_input(&input)
            .map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(introspection_unavailable_failure());
        };
        let value = port
            .list_runs(limit, statuses.as_deref(), context)
            .await
            .map_err(ToolError::Core)?;
        match value {
            Value::Array(runs) => Ok(json!({ "runs": runs })),
            Value::Object(map) => {
                if !map.get("runs").is_some_and(Value::is_array) {
                    return Err(ToolError::Core(CoreError::tool_execution(
                        "Workflow runtime returned an invalid run list: missing `runs` array.",
                    )));
                }
                Ok(Value::Object(map))
            }
            _ => Err(ToolError::Core(CoreError::tool_execution(
                "Workflow runtime returned an invalid run list.",
            ))),
        }
    }
}

pub fn create_list_workflow_runs_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "limit": {"type": "number", "default": 20},
            "statuses": {
                "type": "array",
                "items": {"type": "string", "enum": WORKFLOW_RUN_STATUSES}
            }
        },
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        LIST_WORKFLOW_RUNS_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(LIST_WORKFLOW_RUNS_DESCRIPTION)
    .timeout_ms(10_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "listWorkflowRuns",
        "ListWorkflowRuns reads the run journal for the current project",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "List this project's dynamic-workflow runs, including runs from other sessions",
            permission,
            Arc::new(ListWorkflowRunsHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.format_model_content = Some(Arc::new(format_list_workflow_runs_model_content));
    spec
}

fn escape_xml_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn workflow_run_attribute(name: &str, value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    format!("{name}=\"{}\"", escape_xml_text(&text))
}

fn format_run_timestamp(value: &Value) -> String {
    let Some(ms) = value.as_f64() else {
        return value.to_string();
    };
    if !ms.is_finite() {
        return value.to_string();
    }
    let rounded = ms.trunc();
    if rounded < i64::MIN as f64 || rounded > i64::MAX as f64 {
        return value.to_string();
    }
    match DateTime::<Utc>::from_timestamp_millis(rounded as i64) {
        Some(timestamp) => timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => value.to_string(),
    }
}

pub fn format_list_workflow_runs_model_content(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return "ListWorkflowRuns returned an invalid result.".to_string();
    };
    let Some(runs) = object.get("runs").and_then(Value::as_array) else {
        return "ListWorkflowRuns returned an invalid result.".to_string();
    };
    let truncated = object.get("truncated").and_then(Value::as_bool) == Some(true);
    let mut header = vec![format!("count=\"{}\"", runs.len())];
    if truncated {
        header.push("truncated=\"true\"".to_string());
    }
    let header = header.join(" ");
    if runs.is_empty() {
        return format!(
            "<workflow_runs {header}>\nNo workflow runs recorded for this project.\n</workflow_runs>"
        );
    }
    let mut rows = Vec::with_capacity(runs.len());
    for run in runs {
        let Some(run_obj) = run.as_object() else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(run_id) = run_obj.get("runId").and_then(Value::as_str) else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(status) = run_obj.get("status").and_then(Value::as_str) else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(label) = run_obj.get("label").and_then(Value::as_str) else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(label_source) = run_obj.get("labelSource").and_then(Value::as_str) else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(owned) = run_obj.get("ownedByThisSession").and_then(Value::as_bool) else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(spent_tokens) = run_obj.get("spentTokens") else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(created_at) = run_obj.get("createdAt") else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let Some(updated_at) = run_obj.get("updatedAt") else {
            return "ListWorkflowRuns returned an invalid result.".to_string();
        };
        let mut parts = vec![
            "<run".to_string(),
            workflow_run_attribute("id", &Value::String(run_id.to_string())),
            workflow_run_attribute("status", &Value::String(status.to_string())),
        ];
        if let Some(stop_reason) = run_obj.get("stopReason") {
            parts.push(workflow_run_attribute("stop_reason", stop_reason));
        }
        if let Some(resumed_from) = run_obj.get("resumedFrom") {
            parts.push(workflow_run_attribute("resumed_from", resumed_from));
        }
        if let Some(superseded_by) = run_obj.get("supersededBy") {
            parts.push(workflow_run_attribute("superseded_by", superseded_by));
        }
        parts.push(workflow_run_attribute(
            "label",
            &Value::String(label.to_string()),
        ));
        parts.push(workflow_run_attribute(
            "label_source",
            &Value::String(label_source.to_string()),
        ));
        parts.push(workflow_run_attribute(
            "owned_by_this_session",
            &Value::Bool(owned),
        ));
        if run_obj.get("possiblyInterrupted").and_then(Value::as_bool) == Some(true) {
            parts.push("possibly_interrupted=\"true\"".to_string());
        }
        parts.push(workflow_run_attribute("spent_tokens", spent_tokens));
        parts.push(format!(
            "created_at=\"{}\"",
            format_run_timestamp(created_at)
        ));
        parts.push(format!(
            "updated_at=\"{}\"",
            format_run_timestamp(updated_at)
        ));
        parts.push("/>".to_string());
        rows.push(parts.join(" "));
    }
    let mut lines = vec![format!("<workflow_runs {header}>")];
    lines.extend(rows);
    lines.push("</workflow_runs>".to_string());
    lines.join("\n")
}

// -----------------------------------------------
// GetWorkflowRun
// -----------------------------------------------

pub struct GetWorkflowRunHandler;

#[async_trait]
impl ToolHandler for GetWorkflowRunHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        check_allowed_fields(&input, &["run_id"]).map_err(|message| handler_failure(1, message))?;
        let run_id = required_string_field(object, "run_id", 1)
            .map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(introspection_unavailable_failure());
        };
        let detail = port
            .get_run(&run_id, context)
            .await
            .map_err(ToolError::Core)?;
        match detail {
            Some(value) => Ok(value),
            None => Err(run_not_found_failure(&run_id)),
        }
    }
}

pub fn create_get_workflow_run_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "run_id": {"type": "string", "minLength": 1}
        },
        "required": ["run_id"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        GET_WORKFLOW_RUN_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(GET_WORKFLOW_RUN_DESCRIPTION)
    .timeout_ms(10_000)
    .max_output_bytes(400_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "getWorkflowRun",
        "GetWorkflowRun reads one run's record from the project's run journal",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Read one dynamic-workflow run's record from the project's run journal",
            permission,
            Arc::new(GetWorkflowRunHandler),
            schema,
        ),
        10_000,
        Some(10_000),
    );
    spec.format_model_content = Some(Arc::new(format_get_workflow_run_model_content));
    spec
}

pub fn format_get_workflow_run_model_content(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return "GetWorkflowRun returned an invalid result.".to_string();
    };
    let Some(run_id) = object.get("runId").and_then(Value::as_str) else {
        return "GetWorkflowRun returned an invalid result.".to_string();
    };
    let Some(status) = object.get("status").and_then(Value::as_str) else {
        return "GetWorkflowRun returned an invalid result.".to_string();
    };
    let generated_at = object
        .get("generatedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let summary = object
        .get("summary")
        .and_then(Value::as_str)
        .map(|text| text.to_string())
        .unwrap_or_else(|| format!("Workflow run {run_id} is {status}."));
    let mut blocks = vec![format!("<summary>{}</summary>", escape_xml_text(&summary))];
    blocks.push(format!("<run_id>{}</run_id>", escape_xml_text(run_id)));
    if let Some(label) = object.get("label").and_then(Value::as_str) {
        let source = object
            .get("labelSource")
            .and_then(Value::as_str)
            .unwrap_or("name");
        blocks.push(format!(
            "<label source=\"{}\">{}</label>",
            escape_xml_text(source),
            escape_xml_text(label)
        ));
    }
    blocks.push(format!("<status>{}</status>", escape_xml_text(status)));
    if let Some(stop_reason) = object.get("stopReason").and_then(Value::as_str) {
        blocks.push(format!(
            "<stop_reason>{}</stop_reason>",
            escape_xml_text(stop_reason)
        ));
    }
    if let Some(resumed_from) = object.get("resumedFrom").and_then(Value::as_str) {
        blocks.push(format!(
            "<resumed_from>{}</resumed_from>",
            escape_xml_text(resumed_from)
        ));
    }
    if let Some(superseded_by) = object.get("supersededBy").and_then(Value::as_str) {
        blocks.push(format!(
            "<superseded_by>{}</superseded_by>",
            escape_xml_text(superseded_by)
        ));
    }
    if let Some(max_concurrency) = object.get("maxConcurrency") {
        if max_concurrency.is_number() {
            blocks.push(format!(
                "<max_concurrency>{max_concurrency}</max_concurrency>"
            ));
        }
    }
    if let Some(subagent_model) = object.get("subagentModel").and_then(Value::as_str) {
        blocks.push(format!(
            "<subagent_model>{}</subagent_model>",
            escape_xml_text(subagent_model)
        ));
    }
    if let Some(owned) = object.get("ownedByThisSession").and_then(Value::as_bool) {
        blocks.push(format!(
            "<owned_by_this_session>{owned}</owned_by_this_session>"
        ));
    }
    if let Some(created_at) = object.get("createdAt") {
        blocks.push(format!(
            "<created_at>{}</created_at>",
            format_run_timestamp(created_at)
        ));
    }
    if let Some(updated_at) = object.get("updatedAt") {
        blocks.push(format!(
            "<updated_at>{}</updated_at>",
            format_run_timestamp(updated_at)
        ));
    }
    if let Some(questions) = object.get("pendingQuestions").and_then(Value::as_array) {
        if !questions.is_empty() {
            let mut lines = Vec::new();
            for question in questions {
                let qid = question.get("qid").and_then(Value::as_str).unwrap_or("");
                let who = question
                    .get("actorName")
                    .and_then(Value::as_str)
                    .or_else(|| question.get("actor").and_then(Value::as_str))
                    .unwrap_or("unknown");
                let text = question
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                lines.push(format!(
                    "[{}] {}: {}",
                    escape_xml_text(qid),
                    escape_xml_text(who),
                    escape_xml_text(text)
                ));
            }
            blocks.push(format!(
                "<pending_questions>\n{}\n</pending_questions>",
                lines.join("\n")
            ));
        }
    }
    if let Some(holes) = object.get("holes").and_then(Value::as_array) {
        if !holes.is_empty() {
            let lines = holes
                .iter()
                .filter_map(|hole| {
                    let site_id = hole.get("siteId").and_then(Value::as_str)?;
                    let name = hole.get("name").and_then(Value::as_str).unwrap_or("");
                    let hole_type = hole.get("type").and_then(Value::as_str).unwrap_or("");
                    let state = hole.get("state").and_then(Value::as_str).unwrap_or("");
                    Some(format!(
                        "[{}] \"{}\": {} — {}",
                        escape_xml_text(site_id),
                        escape_xml_text(name),
                        escape_xml_text(hole_type),
                        escape_xml_text(state)
                    ))
                })
                .collect::<Vec<_>>();
            blocks.push(format!("<holes>\n{}\n</holes>", lines.join("\n")));
        }
    }
    if let Some(log_tail) = object.get("logTail").and_then(Value::as_array) {
        if !log_tail.is_empty() {
            let lines = log_tail
                .iter()
                .filter_map(|entry| entry.get("message").and_then(Value::as_str))
                .map(escape_xml_text)
                .collect::<Vec<_>>();
            blocks.push(format!("<log_tail>\n{}\n</log_tail>", lines.join("\n")));
        }
    }
    if let Some(usage) = object.get("usage").and_then(Value::as_object) {
        let fields = [
            ("spent_tokens", "spentTokens"),
            ("nodes_observed", "nodesObserved"),
            ("nodes_running", "nodesRunning"),
            ("nodes_completed", "nodesCompleted"),
            ("nodes_failed", "nodesFailed"),
        ];
        let mut parts = Vec::new();
        for (label, key) in fields {
            if let Some(value) = usage.get(key) {
                parts.push(format!("{label}={value}"));
            }
        }
        if !parts.is_empty() {
            blocks.push(format!("<usage>{}</usage>", parts.join(" ")));
        }
    }
    if let Some(result) = object.get("result").and_then(Value::as_str) {
        blocks.push(format!("<result>\n{result}\n</result>"));
    }
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let code = error.get("code").and_then(Value::as_str).unwrap_or("");
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        blocks.push(format!(
            "<error code=\"{}\">{}</error>",
            escape_xml_text(code),
            escape_xml_text(message)
        ));
    }
    let _ = generated_at;
    blocks.join("\n\n")
}

// -----------------------------------------------
// ResolveWorkflowQuestion
// -----------------------------------------------

pub struct ResolveWorkflowQuestionHandler;

#[async_trait]
impl ToolHandler for ResolveWorkflowQuestionHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        check_allowed_fields(&input, &["question_id", "answer"])
            .map_err(|message| handler_failure(1, message))?;
        let Some(object) = input.as_object() else {
            return Err(handler_failure(1, "Tool input must be an object"));
        };
        let question_id = required_string_field(object, "question_id", 1)
            .map_err(|message| handler_failure(1, message))?;
        let answer = required_string_field(object, "answer", 1)
            .map_err(|message| handler_failure(1, message))?;
        let Some(port) = context.ports.workflow_runtime.clone() else {
            return Err(handler_failure(
                21,
                "workflow_question_answering_unavailable: this session cannot answer workflow escalations — workflow execution is not available here. This is a capability gap, not a bad question ID.",
            ));
        };
        match port.resolve_question(&question_id, &answer, context).await {
            Ok(crate::tool::ports::ResolveQuestionOutcome::Resolved) => Ok(json!({
                "ok": true,
                "qid": question_id,
                "response": format!(
                    "Answer delivered for question {question_id}. The subagent that asked has resumed its turn with your answer; the run keeps going as before."
                )
            })),
            Ok(crate::tool::ports::ResolveQuestionOutcome::Failed { reason, message }) => {
                let code = match reason.as_str() {
                    "unknown_question" => 22,
                    "already_resolved" => 23,
                    "run_not_in_flight" => 24,
                    _ => 22,
                };
                let final_message = match reason.as_str() {
                    "unknown_question" | "already_resolved" | "run_not_in_flight" => message,
                    _ => format!("{message} (reason: {reason})"),
                };
                Err(handler_failure(code, final_message))
            }
            Err(error) => Err(ToolError::Core(error)),
        }
    }
}

pub fn create_resolve_workflow_question_tool_spec() -> ToolSpec {
    let schema = json!({
        "type": "object",
        "properties": {
            "question_id": {"type": "string", "minLength": 1},
            "answer": {"type": "string", "minLength": 1}
        },
        "required": ["question_id", "answer"],
        "additionalProperties": false
    });
    let metadata = ToolMetadata::new(
        RESOLVE_WORKFLOW_QUESTION_TOOL_NAME,
        false,
        false,
        true,
        SideEffectScope::None,
        RiskLevel::Low,
        false,
    )
    .description(RESOLVE_WORKFLOW_QUESTION_DESCRIPTION)
    .timeout_ms(15_000)
    .max_output_bytes(24_000)
    .should_defer(true);
    let permission = PermBuilder::new(
        "resolveWorkflowQuestion",
        "resolveWorkflowQuestion answers a blocked subagent inside a running workflow run",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::None)
    .needs_approval(false)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Answer a blocking question escalated by a subagent inside a running workflow run",
            permission,
            Arc::new(ResolveWorkflowQuestionHandler),
            schema,
        ),
        15_000,
        Some(15_000),
    );
    spec.format_model_content = Some(Arc::new(format_resolve_workflow_question_model_content));
    spec
}

pub fn format_resolve_workflow_question_model_content(output: &Value) -> String {
    let valid = output.get("ok") == Some(&Value::Bool(true))
        && output
            .get("qid")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        && output.get("response").is_some_and(Value::is_string);
    if !valid {
        return "ResolveWorkflowQuestion returned an invalid result.".to_string();
    }
    output
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// -----------------------------------------------
// Test support helpers
// -----------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ports::ToolPorts;
    use crate::tool::ports::{
        ModelCatalog, ModelCatalogPort, ModelEntry, ResolveQuestionOutcome, WorkflowRuntimePort,
    };
    use std::path::Path;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct FakeModelCatalog {
        catalog: ModelCatalog,
    }

    #[async_trait]
    impl ModelCatalogPort for FakeModelCatalog {
        async fn list_models(&self) -> Result<ModelCatalog, CoreError> {
            Ok(self.catalog.clone())
        }
    }

    #[derive(Default)]
    struct FakeWorkflowPort {
        created: Mutex<Vec<Value>>,
        amended: Mutex<Vec<Value>>,
        filled: Mutex<Vec<Value>>,
        evaluated: Mutex<Vec<Value>>,
        resumed: Mutex<Vec<String>>,
        listed: Mutex<Vec<(u32, Option<Vec<String>>)>>,
        started: Mutex<Vec<Value>>,
        resolved_questions: Mutex<Vec<(String, String)>>,
        runs: Mutex<Vec<Value>>,
        detail: Mutex<Option<Value>>,
        amend_error: Mutex<Option<CoreError>>,
        resume_result: Mutex<Option<Result<Value, CoreError>>>,
        fill_result: Mutex<Option<Result<Value, CoreError>>>,
        resolve_result: Mutex<Option<ResolveQuestionOutcome>>,
    }

    #[async_trait]
    impl WorkflowRuntimePort for FakeWorkflowPort {
        async fn create_workflow(
            &self,
            input: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.created
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.clone());
            Ok(json!({
                "ok": true,
                "diagnostics": [],
                "response": "The workflow script compiled cleanly and the run started in the background with ID: wf_abc123.",
                "status": "backgrounded",
                "backgroundTaskId": "wf_abc123"
            }))
        }

        async fn amend_workflow(
            &self,
            input: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.amended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.clone());
            if let Some(error) = self
                .amend_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return Err(error);
            }
            Ok(json!({
                "ok": true,
                "diagnostics": [],
                "response": "The workflow script compiled cleanly and the run started in the background with ID: wf_abc124.",
                "status": "backgrounded",
                "backgroundTaskId": "wf_abc124"
            }))
        }

        async fn fill_workflow_hole(
            &self,
            input: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.filled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.clone());
            if let Some(result) = self
                .fill_result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return result;
            }
            Ok(json!({
                "ok": true,
                "diagnostics": [],
                "response": "The fill joined run wf_abc123 at hole \"h\" (hole#1); the branch parked there has resumed and the run keeps going in the background."
            }))
        }

        async fn eval_snippet(
            &self,
            input: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.evaluated
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.clone());
            Ok(json!({
                "ok": true,
                "diagnostics": [],
                "logs": ["hello"],
                "response": "The snippet completed in 3ms.",
                "durationMs": 3
            }))
        }

        async fn resume_workflow(
            &self,
            run_id: &str,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.resumed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(run_id.to_string());
            if let Some(result) = self
                .resume_result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return result;
            }
            Ok(json!({"runId": run_id}))
        }

        async fn list_runs(
            &self,
            limit: u32,
            statuses: Option<&[String]>,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.listed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((limit, statuses.map(|values| values.to_vec())));
            Ok(json!({ "runs": self.runs.lock().unwrap_or_else(|e| e.into_inner()).clone() }))
        }

        async fn get_run(
            &self,
            _run_id: &str,
            _context: &ToolContext,
        ) -> Result<Option<Value>, CoreError> {
            Ok(self
                .detail
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone())
        }

        async fn start_workflow(
            &self,
            input: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            self.started
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input.clone());
            Ok(json!({
                "backgroundTaskId": "wf_abc123",
                "runId": "wf_abc123",
                "status": "backgrounded",
                "response": "Workflow launched.",
                "scriptPath": "workflow.ts",
                "traceId": "trace-1"
            }))
        }

        async fn resolve_question(
            &self,
            question_id: &str,
            answer: &str,
            _context: &ToolContext,
        ) -> Result<ResolveQuestionOutcome, CoreError> {
            self.resolved_questions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((question_id.to_string(), answer.to_string()));
            if let Some(outcome) = self
                .resolve_result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return Ok(outcome);
            }
            Ok(ResolveQuestionOutcome::Resolved)
        }
    }

    fn test_context(dir: &Path, home: &Path) -> ToolContext {
        ToolContext::new(dir, dir, "session-wf").with_home_directory(home)
    }

    fn ports_with_runtime(port: Arc<FakeWorkflowPort>) -> ToolPorts {
        ToolPorts {
            workflow_runtime: Some(port),
            ..ToolPorts::default()
        }
    }

    fn create_saved_file(dir: &Path, name: &str, script: &str) {
        let root = dir.join(".witcode/workflows");
        fs::create_dir_all(&root).unwrap();
        let meta = json!({
            "description": "Saved test workflow",
            "args": {
                "target": {"type": "string", "required": true},
                "verbose": {"type": "boolean", "default": false}
            }
        });
        let content = super::super::saved_workflow::serialize_saved_workflow(&meta, script);
        fs::write(root.join(format!("{name}.dwf.ts")), content).unwrap();
    }

    #[tokio::test]
    async fn create_workflow_validates_sources_and_resolves_inline_script() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let context = test_context(dir.path(), home.path());
        let handler = CreateWorkflowHandler;
        let missing = handler.handle(json!({}), &context).await.unwrap_err();
        let ToolError::HandlerFailure(failure) = missing else {
            panic!("expected handler failure");
        };
        assert!(failure.message.starts_with("No workflow source arrived."));
        assert!(failure.message.contains("arguments were not valid JSON"));

        let conflict = handler
            .handle(json!({"script": "body();", "path": "a.ts"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = conflict else {
            panic!("expected handler failure");
        };
        assert_eq!(failure.message, CREATE_WORKFLOW_SOURCE_CONFLICT_ERROR);

        let args_without_path = handler
            .handle(json!({"script": "body();", "args": {"x": 1}}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = args_without_path else {
            panic!("expected handler failure");
        };
        assert_eq!(failure.message, CREATE_WORKFLOW_ARGS_WITHOUT_PATH_ERROR);

        // No runtime port: no fake success.
        let unavailable = handler
            .handle(json!({"script": "body();"}), &context)
            .await
            .unwrap_err();
        match unavailable {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert!(core.message.starts_with("workflow_execution_unavailable"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn create_workflow_resolves_saved_and_path_sources_with_port() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let port = Arc::new(FakeWorkflowPort::default());
        let context =
            test_context(dir.path(), home.path()).with_ports(ports_with_runtime(port.clone()));
        create_saved_file(dir.path(), "review", "export default 1;");

        let output = CreateWorkflowHandler
            .handle(
                json!({
                    "saved": {"name": "review", "args": {"target": "src"}},
                    "name": "My run",
                    "max_concurrency": 4
                }),
                &context,
            )
            .await
            .expect("saved create");
        assert_eq!(output["status"], "backgrounded");
        let created = port.created.lock().unwrap().clone();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["name"], "My run");
        assert_eq!(created[0]["script"], "export default 1;");
        assert_eq!(created[0]["saved"]["name"], "review");
        assert_eq!(created[0]["saved"]["args"]["target"], "src");
        assert_eq!(created[0]["saved"]["args"]["verbose"], false);
        assert_eq!(created[0]["max_concurrency"], 4);
        assert!(create_create_workflow_tool_spec()
            .format_model_content
            .as_ref()
            .unwrap()(&output)
        .contains("compiled cleanly"));

        // Saved args validation collects errors.
        let bad_args = CreateWorkflowHandler
            .handle(
                json!({"saved": {"name": "review", "args": {"verbose": "yes"}}}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = bad_args else {
            panic!("expected failure");
        };
        assert!(failure
            .message
            .contains("The arguments for saved workflow 'review' are not valid:"));
        assert!(failure
            .message
            .contains("missing required argument 'target'"));

        // Unknown saved workflow lists available names.
        let missing = CreateWorkflowHandler
            .handle(json!({"saved": {"name": "nope"}}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = missing else {
            panic!("expected failure");
        };
        assert!(failure.message.contains("No saved workflow named 'nope'"));
        assert!(failure.message.contains("review (project)"));

        // Path source with a metadata block validates args and strips the block.
        let script_path = dir.path().join("draft.dwf.ts");
        fs::write(
            &script_path,
            "/* witcode-workflow\ndescription: Draft\nargs:\n  target:\n    type: string\n    required: true\n*/\nreturn args.target;",
        )
        .unwrap();
        CreateWorkflowHandler
            .handle(
                json!({"path": script_path.to_string_lossy(), "args": {"target": "ok"}}),
                &context,
            )
            .await
            .expect("path create");
        let created = port.created.lock().unwrap().clone();
        assert_eq!(created.len(), 2);
        assert_eq!(created[1]["script"], "return args.target;");
        assert_eq!(created[1]["args"]["target"], "ok");
        assert_eq!(created[1]["script_line_offset"], 7);

        // A path file without metadata rejects args.
        let plain_path = dir.path().join("plain.ts");
        fs::write(&plain_path, "return 1;").unwrap();
        let err = CreateWorkflowHandler
            .handle(
                json!({"path": plain_path.to_string_lossy(), "args": {"x": 1}}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = err else {
            panic!("expected failure");
        };
        assert!(failure.message.contains("declares no arguments"));
    }

    #[tokio::test]
    async fn create_workflow_resolves_subagent_model_against_catalog() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let port = Arc::new(FakeWorkflowPort::default());
        let mut ports = ports_with_runtime(port.clone());
        ports.model_catalog = Some(Arc::new(FakeModelCatalog {
            catalog: ModelCatalog {
                current: Some("acme/current-model".to_string()),
                models: vec![
                    ModelEntry {
                        provider: "acme".to_string(),
                        model: "current-model".to_string(),
                        display_name: None,
                        reasoning_levels: vec!["low".into(), "high".into()],
                        vision: false,
                        default_reasoning_level: Some("low".into()),
                        context_window: None,
                        disabled_reason: None,
                    },
                    ModelEntry {
                        provider: "other".to_string(),
                        model: "cheap".to_string(),
                        display_name: None,
                        reasoning_levels: vec![],
                        vision: false,
                        default_reasoning_level: None,
                        context_window: None,
                        disabled_reason: None,
                    },
                ],
            },
        }));
        let context = test_context(dir.path(), home.path()).with_ports(ports);
        CreateWorkflowHandler
            .handle(
                json!({"script": "body();", "subagent_model": "CHEAP"}),
                &context,
            )
            .await
            .unwrap_err();
        CreateWorkflowHandler
            .handle(
                json!({"script": "body();", "subagent_model": "other/cheap"}),
                &context,
            )
            .await
            .expect("qualified model");
        let created = port.created.lock().unwrap().clone();
        assert_eq!(created[0]["subagent_model"], "other/cheap");
        CreateWorkflowHandler
            .handle(
                json!({"script": "body();", "subagent_model": "current-model$HIGH"}),
                &context,
            )
            .await
            .expect("reasoning model");
        let created = port.created.lock().unwrap().clone();
        assert_eq!(created[1]["subagent_model"], "acme/current-model$high");
    }

    #[tokio::test]
    async fn amend_fill_and_eval_handlers_work_with_runtime_port() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let port = Arc::new(FakeWorkflowPort::default());
        let context =
            test_context(dir.path(), home.path()).with_ports(ports_with_runtime(port.clone()));

        let conflict = AmendWorkflowHandler
            .handle(
                json!({"run_id": "wf_abc123", "script": "a();", "path": "b.ts"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = conflict else {
            panic!("expected failure");
        };
        assert_eq!(failure.message, AMEND_WORKFLOW_SOURCE_ERROR);

        let script_path = dir.path().join("amend.ts");
        fs::write(&script_path, "return 2;").unwrap();
        AmendWorkflowHandler
            .handle(
                json!({"run_id": "wf_abc123", "path": script_path.to_string_lossy(), "max_concurrency": 2}),
                &context,
            )
            .await
            .expect("amend");
        let amended = port.amended.lock().unwrap().clone();
        assert_eq!(amended[0]["script"], "return 2;");
        assert_eq!(amended[0]["max_concurrency"], 2);
        assert!(amended[0]["path"].as_str().unwrap().ends_with("amend.ts"));

        *port.amend_error.lock().unwrap() =
            Some(CoreError::tool_execution("missing").code("run_not_found"));
        let missing = AmendWorkflowHandler
            .handle(
                json!({"run_id": "wf_missing", "script": "return 1;"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = missing else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 2);
        assert!(failure.message.starts_with("run_not_found:"));

        let fill_conflict = FillWorkflowHoleHandler
            .handle(
                json!({"run_id": "wf_abc123", "hole_id": "hole#1"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = fill_conflict else {
            panic!("expected failure");
        };
        assert_eq!(failure.message, FILL_WORKFLOW_HOLE_SOURCE_ERROR);

        let fill_path = dir.path().join("fill.ts");
        fs::write(&fill_path, "return 42;").unwrap();
        let filled = FillWorkflowHoleHandler
            .handle(
                json!({"run_id": "wf_abc123", "hole_id": "hole#1", "path": fill_path.to_string_lossy()}),
                &context,
            )
            .await
            .expect("fill");
        assert!(filled["response"].as_str().unwrap().contains("fill joined"));
        let filled_inputs = port.filled.lock().unwrap().clone();
        assert_eq!(filled_inputs[0]["script"], "return 42;");

        let eval_conflict = EvalWorkflowSnippetHandler
            .handle(json!({"code": "x;", "path": "y.ts"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = eval_conflict else {
            panic!("expected failure");
        };
        assert_eq!(failure.message, EVAL_WORKFLOW_SNIPPET_SOURCE_CONFLICT_ERROR);
        let eval_missing = EvalWorkflowSnippetHandler
            .handle(json!({}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = eval_missing else {
            panic!("expected failure");
        };
        assert!(failure.message.starts_with("No snippet source arrived."));

        let evaluated = EvalWorkflowSnippetHandler
            .handle(json!({"code": "return 1;", "timeoutMs": 5000}), &context)
            .await
            .expect("eval");
        assert_eq!(evaluated["ok"], true);
        let eval_inputs = port.evaluated.lock().unwrap().clone();
        assert_eq!(eval_inputs[0]["script"], "return 1;");
        assert_eq!(eval_inputs[0]["timeoutMs"], 5000);
    }

    #[tokio::test]
    async fn workflow_tools_report_unavailable_when_ports_are_missing() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let context = test_context(dir.path(), home.path());

        let amend = AmendWorkflowHandler
            .handle(json!({"run_id": "wf_abc123", "script": "x();"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = amend else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 21);
        assert!(failure.message.starts_with("workflow_amend_unavailable:"));

        let fill = FillWorkflowHoleHandler
            .handle(
                json!({"run_id": "wf_abc123", "hole_id": "hole#1", "script": "x();"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = fill else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 31);
        assert!(failure.message.starts_with("workflow_fill_unavailable:"));

        let eval = EvalWorkflowSnippetHandler
            .handle(json!({"code": "return 1;"}), &context)
            .await
            .expect("honest unavailable output");
        assert_eq!(eval["ok"], false);
        assert_eq!(eval["response"], EVAL_UNAVAILABLE_NOTE);

        let workflow = WorkflowHandler
            .handle(json!({"script": "export default 1;"}), &context)
            .await
            .unwrap_err();
        match workflow {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
                assert_eq!(
                    core.message,
                    "WorkflowPort is not configured for Workflow tool"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let resume = ResumeWorkflowRunHandler
            .handle(json!({"run_id": "wf_abc123"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = resume else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 11);
        assert!(failure.message.starts_with("workflow_resume_unavailable:"));

        let list = ListWorkflowRunsHandler
            .handle(json!({}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = list else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 1);
        assert!(failure
            .message
            .starts_with("workflow_introspection_unavailable:"));

        let get = GetWorkflowRunHandler
            .handle(json!({"run_id": "wf_abc123"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = get else {
            panic!("expected failure");
        };
        assert!(failure
            .message
            .starts_with("workflow_introspection_unavailable:"));

        let resolve = ResolveWorkflowQuestionHandler
            .handle(json!({"question_id": "dwfq-1", "answer": "yes"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = resolve else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 21);
        assert!(failure
            .message
            .starts_with("workflow_question_answering_unavailable:"));
    }

    #[tokio::test]
    async fn legacy_workflow_respects_off_peak_guard_and_port() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let port = Arc::new(FakeWorkflowPort::default());
        let context =
            test_context(dir.path(), home.path()).with_ports(ports_with_runtime(port.clone()));
        let missing_source = WorkflowHandler
            .handle(json!({}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = missing_source else {
            panic!("expected failure");
        };
        assert_eq!(
            failure.message,
            "Workflow requires scriptPath, script, name, or resumeFromRunId."
        );
        let bad_resume = WorkflowHandler
            .handle(json!({"resumeFromRunId": "bad"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = bad_resume else {
            panic!("expected failure");
        };
        assert!(failure.message.contains("resumeFromRunId"));

        let output = WorkflowHandler
            .handle(
                json!({"script": "export default 1;", "name": "demo"}),
                &context,
            )
            .await
            .expect("launch");
        let formatted = format_workflow_launch_model_content(&output);
        assert!(formatted.starts_with("Workflow backgrounded: wf_abc123"));
        assert!(formatted.contains("scriptPath: workflow.ts"));
        assert_eq!(port.started.lock().unwrap().len(), 1);

        let mut off_peak =
            test_context(dir.path(), home.path()).with_ports(ports_with_runtime(port.clone()));
        off_peak.off_peak_turn = true;
        let denied = WorkflowHandler
            .handle(json!({"script": "export default 1;"}), &off_peak)
            .await
            .unwrap_err();
        match denied {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::PermissionDenied);
                assert!(core.recoverable);
                assert!(!core.retryable);
                assert!(core.message.contains("idle-time task"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn introspection_resume_and_resolve_question_roundtrip() {
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let port = Arc::new(FakeWorkflowPort::default());
        let context =
            test_context(dir.path(), home.path()).with_ports(ports_with_runtime(port.clone()));

        *port.runs.lock().unwrap() = vec![json!({
            "runId": "wf_abc123",
            "label": "demo",
            "labelSource": "name",
            "status": "stopped",
            "stopReason": "user",
            "ownedByThisSession": true,
            "createdAt": 1_700_000_000_000i64,
            "updatedAt": 1_700_000_060_000i64,
            "spentTokens": 1200
        })];
        let listed = ListWorkflowRunsHandler
            .handle(json!({"limit": 100, "statuses": ["stopped"]}), &context)
            .await
            .expect("list runs");
        let format = format_list_workflow_runs_model_content(&listed);
        assert!(format.starts_with("<workflow_runs count=\"1\">"));
        assert!(format.contains("id=\"wf_abc123\""));
        assert!(format.contains("stop_reason=\"user\""));
        assert!(format.contains("spent_tokens=\"1200\""));
        assert!(format.contains("2023-11-14T22:13:20.000Z"));
        assert_eq!(port.listed.lock().unwrap()[0].0, 50);
        assert_eq!(
            port.listed.lock().unwrap()[0].1.as_deref(),
            Some(["stopped".to_string()].as_slice())
        );

        let empty_format = format_list_workflow_runs_model_content(&json!({"runs": []}));
        assert!(empty_format.contains("No workflow runs recorded for this project."));

        *port.detail.lock().unwrap() = Some(json!({
            "runId": "wf_abc123",
            "status": "completed",
            "summary": "Completed just now.",
            "label": "demo",
            "labelSource": "name",
            "ownedByThisSession": true,
            "createdAt": 1_700_000_000_000i64,
            "updatedAt": 1_700_000_060_000i64,
            "usage": {
                "spentTokens": 1200,
                "nodesObserved": 3,
                "nodesRunning": 0,
                "nodesCompleted": 3,
                "nodesFailed": 0
            },
            "result": "{\"answer\":42}"
        }));
        let detail = GetWorkflowRunHandler
            .handle(json!({"run_id": "wf_abc123"}), &context)
            .await
            .expect("detail");
        let formatted = format_get_workflow_run_model_content(&detail);
        assert!(formatted.contains("<summary>Completed just now.</summary>"));
        assert!(formatted.contains("spent_tokens=1200"));
        assert!(formatted.contains("<result>\n{\"answer\":42}\n</result>"));
        *port.detail.lock().unwrap() = None;
        let not_found = GetWorkflowRunHandler
            .handle(json!({"run_id": "wf_none"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = not_found else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 2);
        assert!(failure.message.contains("run_not_found"));

        let resumed = ResumeWorkflowRunHandler
            .handle(json!({"run_id": "wf_abc123"}), &context)
            .await
            .expect("resume");
        assert_eq!(resumed["ok"], true);
        assert_eq!(resumed["status"], "backgrounded");
        assert_eq!(resumed["backgroundTaskId"], "wf_abc123");
        assert!(format_resume_workflow_run_model_content(&resumed).contains("has been resumed"));
        *port.resume_result.lock().unwrap() =
            Some(Err(CoreError::tool_execution("x").code("superseded")));
        let superseded = ResumeWorkflowRunHandler
            .handle(json!({"run_id": "wf_abc123"}), &context)
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = superseded else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 16);
        assert!(failure.message.starts_with("workflow_run_superseded:"));

        let resolved = ResolveWorkflowQuestionHandler
            .handle(
                json!({"question_id": "dwfq-1", "answer": "use A"}),
                &context,
            )
            .await
            .expect("resolve");
        assert_eq!(resolved["ok"], true);
        assert_eq!(resolved["qid"], "dwfq-1");
        assert!(format_resolve_workflow_question_model_content(&resolved)
            .contains("Answer delivered for question dwfq-1"));
        *port.resolve_result.lock().unwrap() = Some(ResolveQuestionOutcome::Failed {
            reason: "already_resolved".to_string(),
            message: "That question was already answered.".to_string(),
        });
        let already = ResolveWorkflowQuestionHandler
            .handle(
                json!({"question_id": "dwfq-1", "answer": "again"}),
                &context,
            )
            .await
            .unwrap_err();
        let ToolError::HandlerFailure(failure) = already else {
            panic!("expected failure");
        };
        assert_eq!(failure.error_code, 23);
        assert_eq!(failure.message, "That question was already answered.");
    }

    #[test]
    fn workflow_tool_specs_match_metadata_contract() {
        let create = create_create_workflow_tool_spec();
        assert_eq!(create.metadata.name, "CreateWorkflow");
        assert!(create.metadata.needs_approval);
        assert_eq!(create.metadata.side_effect_scope, SideEffectScope::None);
        let permission = create.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "createWorkflow");
        assert_eq!(permission.always_ask, Some(true));
        assert_eq!(
            permission
                .ask_options
                .as_ref()
                .map(|opts| opts.allow_always),
            Some(AskAllowAlways::Session)
        );

        let amend = create_amend_workflow_tool_spec();
        assert_eq!(amend.metadata.name, "AmendWorkflow");
        assert_eq!(
            amend.permission.as_ref().unwrap().permission,
            "createWorkflow"
        );
        assert_eq!(amend.permission.as_ref().unwrap().always_ask, Some(true));

        let fill = create_fill_workflow_hole_tool_spec();
        assert_eq!(fill.metadata.name, "FillWorkflowHole");
        assert_eq!(
            fill.permission.as_ref().unwrap().permission,
            "createWorkflow"
        );

        let eval = create_eval_workflow_snippet_tool_spec();
        assert_eq!(eval.metadata.name, "EvalWorkflowSnippet");
        assert_eq!(eval.metadata.side_effect_scope, SideEffectScope::Workspace);
        assert_eq!(eval.metadata.timeout_ms, Some(660_000));
        assert_eq!(
            eval.permission.as_ref().unwrap().permission,
            "evalWorkflowSnippet"
        );
        assert_eq!(eval.permission.as_ref().unwrap().always_ask, None);

        let workflow = create_workflow_tool_spec();
        assert_eq!(workflow.metadata.name, "Workflow");
        assert!(workflow.metadata.destructive);
        assert_eq!(workflow.metadata.risk_level, RiskLevel::High);
        let permission = workflow.permission.as_ref().unwrap();
        assert_eq!(permission.permission, "workflow");
        assert!(permission
            .pattern_sources
            .contains(&ToolPermissionPatternSource::Input));
        assert!(permission.always_allow_pattern_sources.is_empty());

        let resume = create_resume_workflow_run_tool_spec();
        assert_eq!(resume.metadata.name, "ResumeWorkflowRun");
        assert!(!resume.metadata.needs_approval);
        assert_eq!(
            resume.permission.as_ref().unwrap().permission,
            "resumeWorkflowRun"
        );

        let list = create_list_workflow_runs_tool_spec();
        assert_eq!(list.metadata.name, "ListWorkflowRuns");
        assert!(list.metadata.read_only);
        assert_eq!(
            list.permission.as_ref().unwrap().permission,
            "listWorkflowRuns"
        );

        let get = create_get_workflow_run_tool_spec();
        assert_eq!(get.metadata.name, "GetWorkflowRun");
        assert_eq!(get.metadata.max_output_bytes, Some(400_000));
        assert_eq!(
            get.permission.as_ref().unwrap().permission,
            "getWorkflowRun"
        );

        let resolve = create_resolve_workflow_question_tool_spec();
        assert_eq!(resolve.metadata.name, "ResolveWorkflowQuestion");
        assert!(!resolve.metadata.needs_approval);
        assert_eq!(
            resolve.permission.as_ref().unwrap().permission,
            "resolveWorkflowQuestion"
        );
    }
}
