use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, Content, ErrorData, Implementation, LoggingLevel,
        LoggingMessageNotificationParam, ServerCapabilities, ServerInfo,
    },
    service::{NotificationContext, RoleServer},
    tool, tool_handler, tool_router, ServerHandler,
};

use crate::storage::SqliteStore;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
struct JobIdParams {
    /// The job_id returned by the tool that started the job.
    pub job_id: String,
}

use crate::tools::{
    adr_lineage::AdrLineageParams,
    check_consistency::CheckConsistencyParams,
    find_stale_decisions::FindStaleDecisionsParams,
    propose_links::ProposeLinksParams,
    retract::RetractParams,
    trace_symbol_history::TraceSymbolHistoryParams,
    architecture_query::ArchQueryParams,
    diff_architecture::DiffArchitectureParams,
    embed_all::EmbedAllParams,
    sync_incremental::SyncIncrementalParams,
    find_decisions::FindDecisionsForCodeParams,
    generate_adr_draft::GenerateAdrDraftParams, generate_adr_patch::GenerateAdrPatchParams,
    delete_repo::DeleteRepoParams,
    get_architecture::GetArchitectureParams, get_graph_schema::GetGraphSchemaParams,
    get_graph_snapshot::GetGraphSnapshotParams,
    decision_coverage::DecisionCoverageParams,
    
    impact_of::ImpactOfParams,
    index_status::IndexStatusParams,
    ingest_symbols::IngestSymbolsParams, inspect_change::InspectChangeParams,
    record_episode::RecordObservationParams, sync_adrs::SyncAdrsFromGitParams,
    sync_bazel_capture::SyncBazelCaptureParams, sync_build_graph::SyncBuildGraphParams, sync_commits::SyncCommitsFromGitParams,
    sync_prs::SyncPrsFromGitParams,
    trace_call_path::TraceCallPathParams,
    validate_adr::ValidateAdrParams,
    focused_file_brief::FileBriefParams,
    verify_claims::VerifyClaimsParams,
};

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// Shared handle that lets any MCP tool (or an OS signal) trigger a daemon reload.
#[derive(Clone)]
pub struct ReloadHandle {
    stop: CancellationToken,
    reload_flag: Arc<AtomicBool>,
}

impl ReloadHandle {
    pub fn new(stop: CancellationToken, reload_flag: Arc<AtomicBool>) -> Self {
        Self { stop, reload_flag }
    }

    pub fn trigger(&self) {
        self.reload_flag.store(true, Ordering::Relaxed);
        self.stop.cancel();
    }
}

/// A background job's observable state, as `job_status` returns it.
#[derive(Debug, Clone, serde::Serialize)]
struct JobState {
    kind: &'static str,
    /// `running`, `done`, `failed` or `cancelled`.
    status: &'static str,
    cancel_requested: bool,
    /// The latest progress message, while running.
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<String>,
    /// The tool's result, once `done` or `cancelled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A background job: its state and, if the job supports it, its cancel flag.
#[derive(Clone)]
struct Job {
    state: Arc<std::sync::Mutex<JobState>>,
    cancel: Option<Arc<AtomicBool>>,
}

/// Map a tool error to an MCP error: invalid input is the caller's to fix.
fn tool_error(e: crate::error::Error) -> ErrorData {
    match e {
        crate::error::Error::InvalidInput { .. } => ErrorData::invalid_params(e.to_string(), None),
        e => ErrorData::internal_error(e.to_string(), None),
    }
}

/// Every tool answers with its result serialized as compact JSON text.
fn json_result<T: serde::Serialize>(
    result: Result<T, crate::error::Error>,
) -> Result<CallToolResult, ErrorData> {
    let value = result.map_err(tool_error)?;
    let text = serde_json::to_string(&value)
        .map_err(|e| ErrorData::internal_error(format!("cannot serialize result: {e}"), None))?;
    Ok(CallToolResult::success(vec![Content::text(text)]))
}

/// Record a finished job's outcome.
fn finish_job<T: serde::Serialize>(
    state: &std::sync::Mutex<JobState>,
    result: Result<T, crate::error::Error>,
    cancelled: bool,
) {
    let mut st = state.lock().unwrap();
    st.progress = None;
    match result {
        Ok(r) => {
            st.status = if cancelled { "cancelled" } else { "done" };
            st.result = serde_json::to_value(&r).ok();
        }
        Err(e) => {
            st.status = "failed";
            st.error = Some(e.to_string());
        }
    }
}

/// What a job-starting tool returns.
fn job_started(job_id: &str, kind: &str) -> Result<CallToolResult, ErrorData> {
    json_result::<serde_json::Value>(Ok(serde_json::json!({
        "job_id": job_id,
        "kind": kind,
        "status": "running",
    })))
}

/// A job's state as tools report it.
fn job_view(job_id: &str, state: &JobState) -> serde_json::Value {
    let mut v = serde_json::to_value(state).unwrap_or_default();
    v["job_id"] = serde_json::Value::String(job_id.to_string());
    v
}

/// Which tools a server offers. An agent working on a project needs a handful of them; the rest
/// acquire data, investigate specially, author ADRs or administer the database, and are for
/// people, scripts and the manager (docs/REFACTOR.md D53).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Surface {
    /// The tools of ordinary engineering work: ask, orient on code, check a change, remember,
    /// correct, keep the index current.
    #[default]
    Agent,
    /// Every tool.
    Full,
}

impl Surface {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "agent" => Some(Surface::Agent),
            "full" | "all" => Some(Surface::Full),
            _ => None,
        }
    }
}

/// The tools of [`Surface::Agent`], in the order a session meets them.
pub const AGENT_TOOLS: &[&str] = &[
    "query",
    "find_decisions_for_code",
    "focused_file_brief",
    "inspect_change_against_decisions",
    "record_observation",
    "retract",
    "sync_incremental",
];

const AGENT_INSTRUCTIONS: &str = "Weaver remembers what this project's engineers learned and decided, tied to its code. Every tool takes `repo_path` (the absolute repository root). Ask: `query` finds decisions, constraints and recorded observations by topic. Before editing a file, `find_decisions_for_code` says what applies to it and `focused_file_brief` orients you (structure, callers, governing decisions). After a change, `inspect_change_against_decisions` lists the constraints that may bear on it; judging them is yours. Remember: `record_observation` takes plain text of what you learned, decided or measured; `retract` removes something recorded in error. `sync_incremental` brings the index up to date with the working tree. Results are JSON; read `warnings`: they say what is missing or out of date. Nothing here modifies the repository.";

const FULL_INSTRUCTIONS: &str = "Every Weaver tool. Agents should use the smaller default surface (`/mcp`, or `--surface agent`): query, find_decisions_for_code, focused_file_brief, inspect_change_against_decisions, record_observation, retract, sync_incremental. This surface adds: ACQUIRE sync_adrs_from_git, ingest_symbols (background: job_status, cancel_job), sync_commits_from_git, sync_prs_from_git, sync_build_graph (Cargo), sync_bazel_capture, embed_all. INVESTIGATE trace_call_path, trace_symbol_history, impact_of, adr_lineage, diff_architecture, get_architecture, find_stale_decisions, check_consistency, decision_coverage, propose_links, verify_claims. AUTHOR generate_adr_draft, validate_adr, generate_adr_patch. ADMINISTER list_repos, index_status, delete_repo, get_graph_schema, get_graph_snapshot, verify_index_integrity, reload_daemon. Repository tools take `repo_path`; results are JSON. Require explicit human approval before applying any patch.";

#[derive(Clone)]
pub struct ArchServer {
    store: Arc<SqliteStore>,
    surface: Surface,
    // Read by rmcp's generated tool handler.
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
    /// Set once when the MCP client sends `notifications/initialized`.
    peer: Arc<std::sync::OnceLock<rmcp::service::Peer<RoleServer>>>,
    /// Background jobs of this server process, keyed by job ID.
    jobs: Arc<std::sync::Mutex<std::collections::HashMap<String, Job>>>,
    /// Present only in daemon mode; used by the `reload_daemon` tool.
    reload: Option<ReloadHandle>,
}

impl ArchServer {
    pub fn new(store: SqliteStore, surface: Surface) -> Self {
        Self::with_reload(store, None, surface)
    }

    pub fn with_reload(store: SqliteStore, reload: Option<ReloadHandle>, surface: Surface) -> Self {
        let mut tool_router = Self::tool_router();
        if surface == Surface::Agent {
            for tool in tool_router.list_all() {
                if !AGENT_TOOLS.contains(&&*tool.name) {
                    tool_router.remove_route(&tool.name);
                }
            }
        }
        ArchServer {
            store: Arc::new(store),
            surface,
            tool_router,
            peer: Arc::new(std::sync::OnceLock::new()),
            jobs: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            reload,
        }
    }
}

impl ArchServer {
    /// What every read tool runs against: one state of the database for the
    /// whole request (docs/REFACTOR.md D44).
    async fn view(&self) -> Result<Arc<SqliteStore>, ErrorData> {
        self.store.read_view().await.map_err(tool_error)
    }

    fn find_job(&self, job_id: &str) -> Result<Job, ErrorData> {
        self.jobs
            .lock()
            .unwrap()
            .get(job_id)
            .cloned()
            .ok_or_else(|| ErrorData::invalid_params(format!("no job with id {job_id}"), None))
    }

    /// Register a new running job and return its ID and state.
    fn start_job(
        &self,
        kind: &'static str,
        cancel: Option<Arc<AtomicBool>>,
    ) -> (String, Arc<std::sync::Mutex<JobState>>) {
        let id = uuid::Uuid::new_v4().to_string();
        let state = Arc::new(std::sync::Mutex::new(JobState {
            kind,
            status: "running",
            cancel_requested: false,
            progress: None,
            result: None,
            error: None,
        }));
        self.jobs
            .lock()
            .unwrap()
            .insert(id.clone(), Job { state: state.clone(), cancel });
        (id, state)
    }
}

// ---------------------------------------------------------------------------
// Tool implementations (proc-macro dispatch)
// ---------------------------------------------------------------------------

#[tool_router]
impl ArchServer {
    /// Scan ADR markdown files from a repository path, parse structured fields
    /// (title, status, date, context, decision, consequences, supersedes), and
    /// ingest them into the architectural memory store. Creates decision records,
    /// constraint records, and decision ↔ code file links from explicit mentions.
    #[tool(
        name = "sync_adrs_from_git",
        description = "Scan ADR markdown files from a repository, parse structured fields, and ingest them into architectural memory."
    )]
    async fn sync_adrs_from_git(
        &self,
        Parameters(params): Parameters<SyncAdrsFromGitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_adrs::run(&self.store, params).await)
    }

    /// Record the packages, dependencies and targets of the repository's Cargo
    /// workspace, as `cargo metadata` reports them.
    #[tool(
        name = "sync_bazel_capture",
        description = "Record a captured Bazel query: targets, what each is made of and depends on (`bazel query ... --output=streamed_jsonproto`), and optionally the same under one configuration with its identity (`bazel cquery ... --output=jsonproto`). Weaver never runs Bazel; pass the paths of the captured outputs. Labels are kept as Bazel states them. Later inspection names the targets that contain a changed file and the test targets that depend on them."
    )]
    async fn sync_bazel_capture(
        &self,
        Parameters(params): Parameters<SyncBazelCaptureParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_bazel_capture::run(&self.store, params).await)
    }

    #[tool(
        name = "sync_build_graph",
        description = "Record the repository's Cargo workspace from `cargo metadata`: packages, the dependencies between them, their targets, and the files past builds read. Later inspection then names the packages and tests a change reaches; a symbol relationship across packages with no declared dependency is marked, and not followed once compilers were observed on both files. Runs `cargo` in the repository, offline; call it for repositories you would build."
    )]
    async fn sync_build_graph(
        &self,
        Parameters(params): Parameters<SyncBuildGraphParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_build_graph::run(&self.store, params).await)
    }

    /// Walk git commits on a branch and ingest them into architectural memory.
    /// Links commits to decisions by ADR ID reference or keyword overlap.
    #[tool(
        name = "sync_commits_from_git",
        description = "Ingest git commits from a repository into architectural memory and link them to related decisions."
    )]
    async fn sync_commits_from_git(
        &self,
        Parameters(params): Parameters<SyncCommitsFromGitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_commits::run(&self.store, params).await)
    }

    /// Derive pull requests from git merge/squash history and ingest them.
    /// Links PRs to decisions by ADR ID reference or keyword overlap, and
    /// enriches them from the GitHub API when a token is configured.
    #[tool(
        name = "sync_prs_from_git",
        description = "Ingest pull requests derived from git merge/squash history, optionally enriched from the GitHub API, and link them to related decisions."
    )]
    async fn sync_prs_from_git(
        &self,
        Parameters(params): Parameters<SyncPrsFromGitParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_prs::run(&self.store, params).await)
    }

    /// Resolve a file path to the decisions and constraints that govern it.
    /// Returns only decisions that explicitly mention the file in their ADR text
    /// (Phase 1). Symbol, module, and service resolution are available in Phase 2.
    #[tool(
        name = "find_decisions_for_code",
        description = "Find active architectural decisions and constraints that apply to a given file, symbol, module, or service."
    )]
    async fn find_decisions_for_code(
        &self,
        Parameters(params): Parameters<FindDecisionsForCodeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::find_decisions::run(&self.view().await?, params).await)
    }

    /// Ingest source-file symbols (Phase 2). Uses tree-sitter to extract symbols and stores
    /// them. Runs in the background — returns a job_id immediately. Progress notifications
    /// are sent as MCP log messages. Use `job_status` to check completion.
    /// Pass `force: true` to re-index all files regardless of whether their content changed.
    #[tool(
        name = "ingest_symbols",
        description = "Ingest source-file symbols using tree-sitter. Runs in the background and streams progress. Returns a job_id immediately."
    )]
    async fn ingest_symbols(
        &self,
        Parameters(params): Parameters<IngestSymbolsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (job_id, state) = self.start_job("ingest_symbols", Some(cancel.clone()));

        // Progress messages go to the MCP client as log notifications and
        // into the job's state.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let peer_opt = self.peer.get().cloned();
        let progress_state = state.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                progress_state.lock().unwrap().progress = Some(msg.clone());
                if let Some(ref peer) = peer_opt {
                    let _ = peer
                        .notify_logging_message(LoggingMessageNotificationParam::new(
                            LoggingLevel::Info,
                            serde_json::Value::String(msg),
                        ))
                        .await;
                }
            }
        });

        let store = self.store.clone();
        tokio::spawn(async move {
            let result =
                crate::tools::ingest_symbols::run(&store, params, Some(tx), Some(cancel)).await;
            if let Err(ref e) = result {
                tracing::error!(error = %e, "ingest_symbols failed");
            }
            let cancelled = result.as_ref().map(|r| r.cancelled).unwrap_or(false);
            finish_job(&state, result, cancelled);
        });

        job_started(&job_id, "ingest_symbols")
    }

    /// The state of a background job started by `ingest_symbols`.
    #[tool(
        name = "job_status",
        description = "State of a background job (ingest_symbols): status running|done|failed|cancelled, latest progress, and the tool's result when finished."
    )]
    async fn job_status(
        &self,
        Parameters(params): Parameters<JobIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let job = self.find_job(&params.job_id)?;
        let state = job.state.lock().unwrap().clone();
        json_result::<serde_json::Value>(Ok(job_view(&params.job_id, &state)))
    }

    /// Request cancellation of a running background job.
    #[tool(
        name = "cancel_job",
        description = "Request cancellation of a running background job. ingest_symbols stops after the current file; job_status then reports `cancelled`."
    )]
    async fn cancel_job(
        &self,
        Parameters(params): Parameters<JobIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let job = self.find_job(&params.job_id)?;
        let Some(cancel) = job.cancel.as_ref() else {
            return Err(ErrorData::invalid_params(
                format!("job {} cannot be cancelled", params.job_id),
                None,
            ));
        };
        let view = {
            let mut state = job.state.lock().unwrap();
            if state.status == "running" {
                cancel.store(true, Ordering::Relaxed);
                state.cancel_requested = true;
            }
            job_view(&params.job_id, &state)
        };
        json_result::<serde_json::Value>(Ok(view))
    }

    /// Lists constraints that may bear on a change, each with why.
    #[tool(
        name = "inspect_change_against_decisions",
        description = "Constraints of current decisions that may bear on changed files or symbols, each with its basis (names a changed file, names a caller, or only shares words) and decision status. The change itself is not analysed: judge violations yourself."
    )]
    async fn inspect_change_against_decisions(
        &self,
        Parameters(params): Parameters<InspectChangeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::inspect_change::run(&self.view().await?, params).await)
    }

    /// Record something learned, observed, decided or measured, as plain text.
    #[tool(
        name = "record_observation",
        description = "Record what you learned, observed, decided or measured as plain text, so a later session can find it with `query`. Stored as written with its source and time; nothing is extracted or interpreted. Add `decisions` only for statements that should be linked to files and verified."
    )]
    async fn record_observation(
        &self,
        Parameters(params): Parameters<RecordObservationParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::record_episode::run(&self.store, params).await)
    }

    /// Query architectural decisions and constraints by keyword or topic.
    /// Returns matching decisions with their constraints.
    #[tool(
        name = "query",
        description = "Search architectural decisions and constraints by keyword or topic. Set explain=true to also get each candidate's keyword, semantic and graph rank."
    )]
    async fn architecture_query(
        &self,
        Parameters(params): Parameters<ArchQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::architecture_query::run(&self.view().await?, params).await)
    }

    /// Generate a Markdown ADR draft with sequential ID, template sections, and
    /// links to related existing decisions.
    #[tool(
        name = "generate_adr_draft",
        description = "Generate a Markdown ADR draft with the next sequential ID, pre-filled sections, and links to related decisions."
    )]
    async fn generate_adr_draft(
        &self,
        Parameters(params): Parameters<GenerateAdrDraftParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::generate_adr_draft::run(&self.view().await?, params).await)
    }

    /// Produce a git-ready patch for a new or updated ADR.
    #[tool(
        name = "generate_adr_patch",
        description = "Produce a git-ready unified diff patch for a new or updated ADR without writing files."
    )]
    async fn generate_adr_patch(
        &self,
        Parameters(params): Parameters<GenerateAdrPatchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::generate_adr_patch::run(params).await)
    }

    /// Return the concrete SQLite graph schema exposed by the current server.
    #[tool(
        name = "get_graph_schema",
        description = "Return the concrete SQLite-backed graph schema, table roles, columns, and optional row counts."
    )]
    async fn get_graph_schema(
        &self,
        Parameters(params): Parameters<GetGraphSchemaParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::get_graph_schema::run(&self.view().await?, params).await)
    }

    /// Return all repositories currently stored in the architectural memory database.
    #[tool(
        name = "list_repos",
        description = "List all repositories stored in the architectural memory database."
    )]
    async fn list_repos(
        &self,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::list_repos::run(&self.view().await?).await)
    }

    /// Permanently delete a repository and all its associated data from the database.
    #[tool(
        name = "delete_repo",
        description = "Permanently delete everything stored for a repository. Irreversible. Indexes can be rebuilt by syncing again; recorded episodes cannot, so deleting a repository that has any requires include_episodes: true. Set it only with explicit human approval."
    )]
    async fn delete_repo(
        &self,
        Parameters(params): Parameters<DeleteRepoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::delete_repo::run(&self.store, params).await)
    }

    /// Return a node/edge snapshot for interactive graph inspection.
    #[tool(
        name = "get_graph_snapshot",
        description = "Return a node-edge graph snapshot for interactive relationship visualization."
    )]
    async fn get_graph_snapshot(
        &self,
        Parameters(params): Parameters<GetGraphSnapshotParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::get_graph_snapshot::run(&self.view().await?, params).await)
    }

    /// Return a high-level summary of currently ingested architectural memory for a repo.
    #[tool(
        name = "get_architecture",
        description = "Summarize the currently ingested architecture for a repository using decisions, constraints, symbols, and warnings."
    )]
    async fn get_architecture(
        &self,
        Parameters(params): Parameters<GetArchitectureParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::get_architecture::run(&self.view().await?, params).await)
    }

    /// Traverse the call graph (symbol_edges) to answer who calls a symbol
    /// (inbound) or what it calls (outbound), up to a configurable depth.
    #[tool(
        name = "trace_call_path",
        description = "Traverse the call graph to find callers (inbound) or callees (outbound) of a symbol up to a given depth."
    )]
    async fn trace_call_path(
        &self,
        Parameters(params): Parameters<TraceCallPathParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::trace_call_path::run(&self.view().await?, params).await)
    }

    /// BFS traversal of temporal_edges to determine what a decision impacts.
    #[tool(
        name = "impact_of",
        description = "Transitively traverse temporal edges from an ADR/decision to discover what it affects."
    )]
    async fn impact_of(
        &self,
        Parameters(params): Parameters<ImpactOfParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::impact_of::run(&self.view().await?, params).await)
    }

    /// Backfill vector embeddings for decisions and commits that do not yet have one. Requires an embedding provider to be configured via
    /// WEAVER_EMBEDDING_PROVIDER (or --embedding-provider).
    #[tool(
        name = "embed_all",
        description = "Backfill vector embeddings for decisions and commits that lack one (the vectors semantic retrieval reads)."
    )]
    async fn embed_all(
        &self,
        Parameters(params): Parameters<EmbedAllParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::embed_all::run(&self.store, params).await)
    }

    /// Show indexing freshness, entity counts, and embedding coverage for a repository.
    #[tool(
        name = "index_status",
        description = "Show indexing coverage, embedding completeness, and last sync timestamps for a repository."
    )]
    async fn index_status(
        &self,
        Parameters(params): Parameters<IndexStatusParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::index_status::run(&self.view().await?, params).await)
    }

    /// How much of the indexed code recorded decisions name.
    #[tool(
        name = "decision_coverage",
        description = "Files per directory that current decisions name, and files they do not. An unnamed file is not a defect and needs no ADR."
    )]
    async fn decision_coverage(
        &self,
        Parameters(params): Parameters<DecisionCoverageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::decision_coverage::run(&self.view().await?, params).await)
    }

    /// Validate an ADR file for structural completeness, duplicate IDs, and supersession consistency.
    #[tool(
        name = "validate_adr",
        description = "Validate an ADR markdown file for structural completeness, duplicate IDs, and supersession chain consistency."
    )]
    async fn validate_adr(
        &self,
        Parameters(params): Parameters<ValidateAdrParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::validate_adr::run(&self.view().await?, params).await)
    }

    /// Detect and explain conflicts across ADRs and decisions.
    #[tool(
        name = "check_consistency",
        description = "Cross-ADR consistency check: explicit conflicts_with edges, contradictory constraints (opposite obligation polarity over shared terms/files), and supersession inconsistencies. Returns explained conflict candidates with per-conflict confidence; read-only, never auto-resolves."
    )]
    async fn check_consistency(
        &self,
        Parameters(params): Parameters<CheckConsistencyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::check_consistency::run(&self.view().await?, params).await)
    }

    /// Query the ADR supersession chain for a given ADR ID.
    #[tool(
        name = "adr_lineage",
        description = "Query the ADR supersession chain for a given ADR ID. Returns what it superseded and what superseded it."
    )]
    async fn adr_lineage(
        &self,
        Parameters(params): Parameters<AdrLineageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::adr_lineage::run(&self.view().await?, params).await)
    }

    /// Show which decisions, constraints, and ADRs were added or removed between
    /// two points in time (ISO-8601 timestamps or git refs).
    #[tool(
        name = "diff_architecture",
        description = "Compare architectural state between two timestamps or git refs. Returns decisions, constraints, and ADRs added or removed in the window."
    )]
    async fn diff_architecture(
        &self,
        Parameters(params): Parameters<DiffArchitectureParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::diff_architecture::run(&self.view().await?, params).await)
    }

    /// Bring the ADR and symbol lanes up to date with the working tree, writing
    /// only what changed.
    #[tool(
        name = "sync_incremental",
        description = "Bring ADRs and symbols up to date with the working tree, writing only what changed (edits, reverts, checkouts). Use after changing files, in CI or post-commit hooks."
    )]
    async fn sync_incremental(
        &self,
        Parameters(params): Parameters<SyncIncrementalParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::sync_incremental::run(&self.store, params).await)
    }

    /// Soft-delete a hallucinated or incorrect LLM-extracted fact (decision,
    /// constraint, or all facts derived from an episode). Records an optional
    /// correction note as an audit episode. Idempotent: retracting an already-
    /// retracted entity adds a warning but does not error.
    #[tool(
        name = "retract",
        description = "Soft-delete a hallucinated or incorrect architectural fact (decision, constraint, or episode). Records an optional correction note."
    )]
    async fn retract(
        &self,
        Parameters(params): Parameters<RetractParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::retract::run(&self.store, params).await)
    }

    /// Suggest candidate links between a target ADR or decision and related
    /// commits, symbols, decisions, and routes. All candidates are non-authoritative
    /// and include an explicit confidence score; none are promoted automatically.
    #[tool(
        name = "propose_links",
        description = "Suggest candidate links between an ADR or decision and related commits, symbols, decisions, and routes. All candidates are non-authoritative with explicit confidence scores."
    )]
    async fn propose_links(
        &self,
        Parameters(params): Parameters<ProposeLinksParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::propose_links::run(&self.view().await?, params).await)
    }

    /// Detect accepted architectural decisions that may no longer align with
    /// implementation reality. Checks for deleted files, missing symbols, and
    /// decisions with no linked commit activity since a configurable cutoff.
    #[tool(
        name = "find_stale_decisions",
        description = "Detect accepted decisions that may no longer align with implementation. Checks deleted files, missing symbols, and no recent commit activity."
    )]
    async fn find_stale_decisions(
        &self,
        Parameters(params): Parameters<FindStaleDecisionsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::find_stale_decisions::run(&self.view().await?, params).await)
    }

    /// Trace the temporal history of a symbol, file, or route across commits,
    /// decisions, constraints, and episodes. Returns a timeline of events sorted
    /// oldest to newest.
    #[tool(
        name = "trace_symbol_history",
        description = "Trace the temporal history of a symbol across commits, ADRs, decisions, constraints, and episodes."
    )]
    async fn trace_symbol_history(
        &self,
        Parameters(params): Parameters<TraceSymbolHistoryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::trace_symbol_history::run(&self.view().await?, params).await)
    }

    /// Drain in-flight MCP sessions, re-create the server, and re-bind the port —
    /// all without dropping the listening socket, so clients see zero ECONNREFUSED.
    /// Only available when the binary is running in `--daemon` mode.
    #[tool(
        name = "reload_daemon",
        description = "Hot-reload the daemon: drain current sessions, rebuild the server, and continue serving — no port gap. Only works in --daemon mode."
    )]
    async fn reload_daemon(&self) -> Result<CallToolResult, ErrorData> {
        match &self.reload {
            None => Err(ErrorData::invalid_params(
                "reload_daemon is only available in --daemon mode",
                None,
            )),
            Some(handle) => {
                handle.trigger();
                json_result::<serde_json::Value>(Ok(serde_json::json!({
                    "status": "reloading",
                })))
            }
        }
    }

    /// Return a compact LLM-optimised brief for a file or symbol: exported symbols
    /// with line anchors, cross-file callers and callees grouped by file, governing
    /// architectural decisions, and recent commits. Much cheaper than chaining
    /// get_architecture → trace_call_path → find_decisions_for_code separately.
    #[tool(
        name = "focused_file_brief",
        description = "Return a compact brief for a file or symbol: exports (name/kind/line), cross-file callers, callees, governing ADRs, and recent commits. Provide `file` (repo-relative path) or `symbol` (name)."
    )]
    async fn focused_file_brief(
        &self,
        Parameters(params): Parameters<FileBriefParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::focused_file_brief::run(&self.view().await?, params).await)
    }

    /// Full evidence detail for the claims of an ADR, decision, or file: every
    /// anchor, its verification against the current working tree, the claim's
    /// three-state disposition (unaffected / affected / unprovable), and whether
    /// its recorded read-set is fully anchored. Debugging counterpart to the
    /// inline `freshness` manifest on retrieval responses.
    #[tool(
        name = "verify_claims",
        description = "Verify the evidence anchors behind an ADR, decision, or file. Returns per-anchor freshness, per-claim disposition (unaffected/affected/unprovable), and completeness. unaffected means the cited sources are unchanged, not that code complies with the claim. Provide one of adr_id, decision_id, file, symbol."
    )]
    async fn verify_claims(
        &self,
        Parameters(params): Parameters<VerifyClaimsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::verify_claims::run(&self.view().await?, params).await)
    }

    /// Offline integrity oracle: rebuild the ADR index lane from scratch in a
    /// throwaway store and diff its declared-fact projection against the live
    /// index. Off the hot path — for CI or manual auditing, not queries.
    #[tool(
        name = "verify_index_integrity",
        description = "Audit index integrity: rebuild the ADR and symbol lanes from scratch and diff them against the live index. Reports per-lane clean/divergent/not_audited plus the diverging projection keys. Run in CI, not on the query path."
    )]
    async fn verify_index_integrity(
        &self,
        Parameters(params): Parameters<
            crate::tools::verify_index_integrity::VerifyIndexIntegrityParams,
        >,
    ) -> Result<CallToolResult, ErrorData> {
        json_result(crate::tools::verify_index_integrity::run(&self.view().await?, params).await)
    }
}

// ---------------------------------------------------------------------------
// ServerHandler
// ---------------------------------------------------------------------------

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ArchServer {
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        // Capture the peer so tool handlers can send log notifications.
        let _ = self.peer.set(context.peer.clone());
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "weaver",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(match self.surface {
                Surface::Agent => AGENT_INSTRUCTIONS,
                Surface::Full => FULL_INSTRUCTIONS,
            })
    }
}
