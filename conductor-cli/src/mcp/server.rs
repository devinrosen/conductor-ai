use anyhow::Result;
use conductor_core::workflow::WorkflowRunStatus;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, Implementation, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ProgressNotificationParam, ReadResourceRequestParams,
    ReadResourceResult, ResourceContents, ResourcesCapability, ServerCapabilities, ServerInfo,
    SubscribeRequestParams, ToolsCapability, UnsubscribeRequestParams,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use std::time::Duration;

use super::subscriptions::SubscriptionHub;

const RUN_URI_PREFIX: &str = "conductor://run/";

/// Upper bound for read-only DB tools: two `busy_timeout` waits (5s each).
const READ_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout for DB-only read tools (classified in `tools::READ_ONLY_TOOLS`). A call with `server`
/// waits for another machine instead, and has a limit and an error of its own (#4809).
fn read_only_timeout(
    name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Option<Duration> {
    let local = crate::mcp::helpers::get_arg(args, "server").is_none();
    (local && super::tools::is_read_only(name)).then_some(READ_TOOL_TIMEOUT)
}

/// Await a blocking tool task, returning a clear tool error if it exceeds `limit`.
/// On expiry the blocking task keeps running and is dropped when it finishes;
/// read-only tools hold only a read connection, so leaving it is harmless.
async fn run_with_timeout(
    name: &str,
    limit: Option<Duration>,
    handle: tokio::task::JoinHandle<CallToolResult>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let joined = match limit {
        Some(limit) => match tokio::time::timeout(limit, handle).await {
            Ok(joined) => joined,
            Err(_) => {
                return Ok(crate::mcp::helpers::tool_err(format!(
                    "{name} did not finish within {}s. The conductor database may be locked \
                     by another process (a running workflow, the TUI, or another MCP server). \
                     Retry, or check with `conductor workflow run-show <id>`.",
                    limit.as_secs()
                )))
            }
        },
        None => handle.await,
    };
    joined.map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))
}

/// Strip the `conductor://run/` prefix from a resource URI, returning the run id.
fn parse_run_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix(RUN_URI_PREFIX)
}

/// Whether a raw DB status string represents a terminal workflow state.
/// Defers to `WorkflowRunStatus::is_terminal()` so we don't drift from the
/// canonical status enum if new variants are added.
pub(super) fn is_terminal(status: Option<&str>) -> bool {
    status
        .and_then(|s| s.parse::<WorkflowRunStatus>().ok())
        .is_some_and(|s| s.is_terminal())
}

/// Look up a workflow run's status off-thread. `Ok(None)` means the run does
/// not exist; `Err` means a join failure or DB error (both fatal to the caller's
/// intent — the caller decides whether that means "fail the request" or "drain
/// the subscriber to avoid an orphan").
async fn lookup_run_status(run_id: String) -> Result<Option<String>, anyhow::Error> {
    tokio::task::spawn_blocking(move || {
        let conductor = conductor_core::Conductor::open().map_err(anyhow::Error::from)?;
        conductor_core::workflow::get_workflow_run_status(&conductor.conn, &run_id)
            .map_err(anyhow::Error::from)
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// The conductor MCP server. Each request opens its own `Conductor` inside
/// `spawn_blocking` to avoid the `!Send` issue with `rusqlite::Connection`.
pub struct ConductorMcpServer {
    hub: SubscriptionHub,
    poller_handle: tokio::task::JoinHandle<()>,
}

impl ConductorMcpServer {
    pub fn new() -> Self {
        let (hub, handle) = SubscriptionHub::new();
        Self {
            hub,
            poller_handle: handle,
        }
    }

    /// The hub of run subscriptions, which a switch to a new build hands over.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn hub(&self) -> SubscriptionHub {
        self.hub.clone()
    }
}

impl Drop for ConductorMcpServer {
    fn drop(&mut self) {
        self.poller_handle.abort();
    }
}

impl ServerHandler for ConductorMcpServer {
    fn get_info(&self) -> ServerInfo {
        let mut caps = ServerCapabilities::default();
        caps.resources = Some(ResourcesCapability {
            subscribe: Some(true),
            // Sent when this server goes on as a newly installed build (#4699).
            list_changed: Some(true),
        });
        caps.tools = Some(ToolsCapability {
            list_changed: Some(true),
        });
        ServerInfo::new(caps)
            .with_server_info(Implementation::new(
                "conductor",
                conductor_core::semver_with_build!(),
            ))
            .with_instructions(
                "Conductor MCP server: access repos, tickets, worktrees, and workflow runs.",
            )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        let resources = tokio::task::spawn_blocking(move || {
            let conductor = conductor_core::Conductor::open().map_err(anyhow::Error::from)?;
            super::resources::enumerate_resources(&conductor)
        })
        .await
        .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?
        .map_err(|e: anyhow::Error| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, rmcp::ErrorData> {
        let uri = request.uri.clone();
        let text = tokio::task::spawn_blocking(move || {
            let conductor = conductor_core::Conductor::open().map_err(anyhow::Error::from)?;
            super::resources::read_resource_by_uri(&conductor, &uri)
        })
        .await
        .map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?
        .map_err(|e: anyhow::Error| rmcp::ErrorData::internal_error(e.to_string(), None))?;

        Ok(ReadResourceResult::new(vec![
            ResourceContents::TextResourceContents {
                uri: request.uri,
                mime_type: Some("text/plain".into()),
                text,
                meta: None,
            },
        ]))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(ListToolsResult::with_all_items(
            super::tools::conductor_tools(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        let limit = read_only_timeout(&name, &args);
        let tool_name = name.clone();

        // Only the wait tools report progress. Clients abort a call that stays silent
        // for 30 minutes, so forward it as `notifications/progress`. The blocking
        // thread sends over an unbounded channel so a slow stdout write never stalls polling.
        let mut forwarder = None;
        let mut progress_tx = None;
        if super::tools::reports_progress(&name) {
            if let Some(token) = context.meta.get_progress_token() {
                tracing::debug!("{name} request carries a progress token");
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                let peer = context.peer.clone();
                forwarder = Some(tokio::spawn(async move {
                    let mut n: f64 = 0.0;
                    while let Some(msg) = rx.recv().await {
                        n += 1.0;
                        if let Err(e) = peer
                            .notify_progress(
                                ProgressNotificationParam::new(token.clone(), n).with_message(msg),
                            )
                            .await
                        {
                            tracing::warn!("failed to send wait progress notification: {e}");
                        }
                    }
                }));
                progress_tx = Some(tx);
            }
        }

        let handle = tokio::task::spawn_blocking(move || {
            let conductor = conductor_core::Conductor::open().map_err(anyhow::Error::from);
            // The sender drops when this closure ends, which stops the forwarder.
            let sink = progress_tx.map(|tx| {
                move |m: String| {
                    let _ = tx.send(m);
                }
            });
            match conductor {
                Ok(c) => super::tools::dispatch_tool(
                    &c,
                    &name,
                    &args,
                    sink.as_ref().map(|f| f as &dyn Fn(String)),
                ),
                Err(e) => crate::mcp::helpers::tool_err(e),
            }
        });
        let result = run_with_timeout(&tool_name, limit, handle).await;
        // Flush pending progress before the response goes out.
        if let Some(f) = forwarder {
            if let Err(e) = f.await {
                tracing::warn!("progress forwarder task failed: {e}");
            }
        }
        result
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let uri = request.uri.clone();

        let run_id = parse_run_uri(&uri)
            .ok_or_else(|| {
                rmcp::ErrorData::invalid_params(
                    format!("URI must be {RUN_URI_PREFIX}{{run_id}}"),
                    None,
                )
            })?
            .to_string();

        let status = lookup_run_status(run_id.clone()).await.map_err(|e| {
            rmcp::ErrorData::internal_error(format!("failed to look up run {run_id}: {e}"), None)
        })?;

        if status.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                format!("unknown run_id: {run_id}"),
                None,
            ));
        }

        if is_terminal(status.as_deref()) {
            // Run is already terminal — fire one notification immediately (option a from the ticket).
            // Don't insert into the registry; client will re-read the resource.
            let _ = context
                .peer
                .notify_resource_updated(rmcp::model::ResourceUpdatedNotificationParam::new(uri))
                .await;
        } else {
            self.hub
                .subscribe(run_id.clone(), context.peer.clone(), uri);
            // Close TOCTOU: re-check status after insert to catch terminal transition in the gap.
            // Both join failures and DB errors are non-fatal to the subscribe request itself —
            // we drain the just-inserted subscriber so it isn't orphaned, and let the client retry.
            match lookup_run_status(run_id.clone()).await {
                Err(e) => {
                    tracing::warn!(
                        "TOCTOU recheck failed for run {run_id}: {e}; \
                         draining subscriber to avoid orphan"
                    );
                    self.hub.notify_and_drain(&run_id).await;
                }
                Ok(status) if is_terminal(status.as_deref()) => {
                    self.hub.notify_and_drain(&run_id).await;
                }
                Ok(_) => {}
            }
        }

        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let uri = request.uri;
        if let Some(run_id) = parse_run_uri(&uri) {
            self.hub.unsubscribe(run_id, &uri);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_text(r: &CallToolResult) -> String {
        serde_json::to_string(r).unwrap()
    }

    #[tokio::test]
    async fn test_run_with_timeout_errors_when_task_is_too_slow() {
        let handle = tokio::task::spawn_blocking(|| {
            std::thread::sleep(Duration::from_millis(500));
            crate::mcp::helpers::tool_ok("late")
        });
        let r = run_with_timeout("conductor_get_run", Some(Duration::from_millis(50)), handle)
            .await
            .unwrap();
        assert_eq!(r.is_error, Some(true));
        let text = result_text(&r);
        assert!(text.contains("conductor_get_run"), "{text}");
        assert!(text.contains("did not finish within"), "{text}");
    }

    #[tokio::test]
    async fn test_run_with_timeout_passes_through_fast_result() {
        let handle = tokio::task::spawn_blocking(|| crate::mcp::helpers::tool_ok("fast"));
        let r = run_with_timeout("conductor_get_run", Some(Duration::from_secs(5)), handle)
            .await
            .unwrap();
        assert_ne!(r.is_error, Some(true));
        assert!(result_text(&r).contains("fast"));
    }

    #[test]
    fn test_read_only_timeout_classification() {
        let local = |name: &str| read_only_timeout(name, &serde_json::Map::new());
        assert_eq!(local("conductor_list_runs"), Some(READ_TOOL_TIMEOUT));
        assert_eq!(local("conductor_needs_you"), Some(READ_TOOL_TIMEOUT));
        let mut of_server = serde_json::Map::new();
        of_server.insert("server".into(), "studio".into());
        assert_eq!(read_only_timeout("conductor_needs_you", &of_server), None);
        assert_eq!(local("conductor_get_run"), None);
        // It runs git in a parked merge item's worktree (#4766), which isn't a database wait.
        assert_eq!(local("conductor_queue_show"), None);
        assert_eq!(local("conductor_queue_wait"), None);
        assert_eq!(local("conductor_run_workflow"), None);
        assert_eq!(local("conductor_create_worktree"), None);
        assert_eq!(local("conductor_list_prs"), None);
    }

    #[test]
    fn test_is_terminal_recognises_all_terminal_states() {
        assert!(is_terminal(Some("completed")));
        assert!(is_terminal(Some("failed")));
        assert!(is_terminal(Some("cancelled")));
        assert!(is_terminal(Some("stopped")));
    }

    #[test]
    fn test_is_terminal_rejects_nonterminal_and_none() {
        assert!(!is_terminal(Some("running")));
        assert!(!is_terminal(Some("pending")));
        assert!(!is_terminal(Some("waiting")));
        assert!(!is_terminal(Some("needs_resume")));
        assert!(!is_terminal(Some("cancelling")));
        assert!(!is_terminal(None));
    }

    #[test]
    fn test_is_terminal_rejects_unparseable_status() {
        // Unknown strings (e.g., DB corruption, schema drift) are treated as
        // non-terminal — the safer default for subscribe TOCTOU logic.
        assert!(!is_terminal(Some("queued")));
        assert!(!is_terminal(Some("")));
        assert!(!is_terminal(Some("garbage")));
    }

    #[test]
    fn test_parse_run_uri_strips_prefix() {
        assert_eq!(
            parse_run_uri("conductor://run/01HXYZ"),
            Some("01HXYZ"),
            "should strip the conductor://run/ prefix"
        );
    }

    #[test]
    fn test_parse_run_uri_rejects_other_schemes() {
        assert_eq!(parse_run_uri("conductor://ticket/abc"), None);
        assert_eq!(parse_run_uri("https://example.com/run/abc"), None);
        assert_eq!(parse_run_uri("run/abc"), None);
        assert_eq!(parse_run_uri(""), None);
    }

    #[test]
    fn test_parse_run_uri_accepts_empty_run_id() {
        // Empty run_id passes the prefix check; the run-lookup step is what
        // actually validates the id, and an empty/unknown id will be rejected
        // there with `unknown run_id`.
        assert_eq!(parse_run_uri("conductor://run/"), Some(""));
    }
}
