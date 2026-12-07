//! Local Freerouting MCP orchestration.
//!
//! Konnect deliberately does not reimplement the router. It starts the local
//! Freerouting JAR in its documented headless stdio MCP mode, follows the
//! server's routing state machine, and returns only compact job evidence.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

#[cfg(test)]
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(test)]
static LAST_CHILD_PID: AtomicU32 = AtomicU32::new(0);

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_SES_BYTES: u64 = 512 * 1024 * 1024;

fn server_arguments() -> &'static [&'static str] {
    &[
        "--api_server.enabled=true",
        "--api_server.authentication.enabled=false",
        "--api_server-endpoints=http://127.0.0.1:37864",
        "--mcp_server.enabled=true",
        "--mcp_server.authentication.enabled=false",
        "--mcp_server-endpoints=http://127.0.0.1:37964",
        "--mcp_server.stdio=true",
        "--gui.enabled=false",
    ]
}

const REQUIRED_TOOLS: &[&str] = &[
    "create_session",
    "enqueue_job",
    "upload_job_input_from_local_file",
    "start_job",
    "get_job_details",
    "download_job_output_to_local_file",
];

/// Tools needed to stop a job early and still get its routing back.
const EARLY_STOP_TOOLS: &[&str] = &["get_job_logs", "cancel_job", "stream_job_output_file"];

/// How often the job state is polled after Konnect has cancelled it; the
/// cancel takes effect within the pass in progress, usually well under 3 s.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Pass cap used when early stopping is on and the caller set none, so the
/// stagnation rule ends the run rather than a pass limit from the user's
/// Freerouting configuration.
const EARLY_STOP_MAX_PASSES: u32 = 100;

#[derive(Debug, Clone)]
pub(crate) struct RouteSettings {
    pub max_passes: Option<u32>,
    pub optimizer_enabled: Option<bool>,
    pub job_timeout_seconds: Option<u64>,
    pub poll_interval: Duration,
    pub overall_timeout: Duration,
}

/// When Konnect stops a Freerouting job early: once the best pass score has
/// not risen by more than `min_improvement` for `stale_passes` passes in a
/// row. `stale_passes == 0` leaves stopping to Freerouting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StopRule {
    pub stale_passes: u32,
    pub min_improvement: f64,
}

impl StopRule {
    /// Early stopping off: Freerouting decides when to stop.
    #[cfg(test)]
    pub const OFF: StopRule = StopRule {
        stale_passes: 0,
        min_improvement: 0.5,
    };

    fn enabled(self) -> bool {
        self.stale_passes > 0
    }
}

/// One finished auto-routing pass, as Freerouting logs it. A higher score is
/// better.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PassResult {
    pub pass: u32,
    pub score: f64,
    pub unrouted: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub violations: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RouteEvidence {
    pub session_id: String,
    pub job_id: String,
    pub final_state: String,
    pub poll_count: u32,
    pub elapsed_seconds: f64,
    pub ses_bytes: u64,
    pub server_protocol_version: String,
    pub diagnostics_path: Option<String>,
    /// Auto-routing passes in order (empty when the server has no logs tool).
    pub passes: Vec<PassResult>,
    pub best_pass: Option<u32>,
    /// True when Konnect cancelled the job because it stopped improving.
    pub stopped_early: bool,
    pub stop_reason: String,
    /// Score and unrouted count of the board in the SES, from Freerouting's
    /// job statistics.
    pub final_score: Option<f64>,
    pub final_unrouted: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BridgeProbe {
    pub native_mcp_available: bool,
    pub bridge_available: bool,
    pub server_protocol_version: Option<String>,
    pub tool_count: usize,
    pub diagnostics: Option<String>,
    pub error: Option<String>,
}

pub(crate) async fn probe_local(jar: &Path) -> BridgeProbe {
    let mut client = match LocalMcpClient::start(jar).await {
        Ok(client) => client,
        Err(error) => {
            return BridgeProbe {
                native_mcp_available: false,
                bridge_available: false,
                server_protocol_version: None,
                tool_count: 0,
                diagnostics: None,
                error: Some(format!("{error:#}")),
            };
        }
    };
    let server_protocol_version = Some(client.server_protocol_version.clone());
    let contract = async {
        let tools = client.list_tools().await?;
        validate_tool_contracts(&tools)?;
        let missing = REQUIRED_TOOLS
            .iter()
            .filter(|name| !tools.contains_key(**name))
            .copied()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            bail!(
                "Freerouting MCP is missing required tool(s): {}",
                missing.join(", ")
            );
        }
        Ok::<usize, anyhow::Error>(tools.len())
    }
    .await;
    let diagnostics = client.close().await;
    match contract {
        Ok(tool_count) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: true,
            server_protocol_version,
            tool_count,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: None,
        },
        Err(error) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: false,
            server_protocol_version,
            tool_count: 0,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: Some(format!("{error:#}")),
        },
    }
}

/// Routes with early stopping off; kept for the tests that drive Freerouting.
#[cfg(test)]
pub(crate) async fn route_local(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<RouteEvidence> {
    route_local_with_stop(jar, dsn, ses_output, settings, StopRule::OFF).await
}

/// Routes a DSN through the local Freerouting JAR. With `stop_rule` on, it
/// stops the job once it has stopped improving (see [`StopRule`]) and keeps
/// the best board Freerouting found.
pub(crate) async fn route_local_with_stop(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
    stop_rule: StopRule,
) -> Result<RouteEvidence> {
    validate_inputs(jar, dsn, ses_output, settings)?;
    validate_stop_rule(stop_rule)?;
    if let Some(parent) = ses_output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create SES output directory {}", parent.display()))?;
    }
    let temporary = temporary_output_path(ses_output)?;
    if temporary.exists() {
        bail!(
            "temporary SES output already exists: {}",
            temporary.display()
        );
    }

    let mut client = LocalMcpClient::start(jar).await?;
    let started = Instant::now();
    let route_result = match timeout(
        settings.overall_timeout,
        run_state_machine(&mut client, dsn, &temporary, settings, stop_rule, started),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "Freerouting MCP job exceeded the overall timeout of {} seconds",
            settings.overall_timeout.as_secs()
        )),
    };
    let diagnostics = client.close().await;
    let diagnostics_path = write_diagnostics(ses_output, &diagnostics).await?;

    let result = match route_result {
        Ok(evidence) => Ok(evidence),
        Err(error) => {
            if diagnostics.is_empty() {
                Err(error)
            } else {
                Err(error).context(format!("Freerouting stderr: {diagnostics}"))
            }
        }
    };
    let evidence = match result {
        Ok(evidence) => evidence,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error);
        }
    };

    let metadata = tokio::fs::metadata(&temporary)
        .await
        .with_context(|| format!("Freerouting did not create {}", temporary.display()))?;
    if metadata.len() == 0 || metadata.len() > MAX_SES_BYTES {
        let _ = tokio::fs::remove_file(&temporary).await;
        bail!(
            "Freerouting SES size {} is outside the supported range 1..={MAX_SES_BYTES}",
            metadata.len()
        );
    }
    let ses_source = tokio::fs::read_to_string(&temporary)
        .await
        .with_context(|| format!("read Freerouting SES {}", temporary.display()))?;
    let tree = konnect_sexp::parse_sexp(&ses_source).context("parse Freerouting SES output")?;
    if tree.head() != Some("session") {
        let _ = tokio::fs::remove_file(&temporary).await;
        bail!("Freerouting output is not a Specctra SES session");
    }
    konnect_sexp::write_new_atomic(ses_output, &ses_source)
        .with_context(|| format!("create SES output {}", ses_output.display()))?;
    tokio::fs::remove_file(&temporary)
        .await
        .with_context(|| format!("remove temporary SES {}", temporary.display()))?;
    Ok(RouteEvidence {
        ses_bytes: metadata.len(),
        diagnostics_path,
        ..evidence
    })
}

async fn write_diagnostics(output: &Path, diagnostics: &str) -> Result<Option<String>> {
    if diagnostics.is_empty() {
        return Ok(None);
    }
    let path = output.with_extension("freerouting.log");
    if path.exists() {
        bail!(
            "Freerouting diagnostics output already exists: {}",
            path.display()
        );
    }
    konnect_sexp::write_new_atomic(&path, diagnostics)
        .with_context(|| format!("create Freerouting diagnostics {}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

fn validate_inputs(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<()> {
    if !jar.is_file() {
        bail!("Freerouting JAR does not exist: {}", jar.display());
    }
    if !dsn.is_file() || !extension_is(dsn, "dsn") {
        bail!("DSN input must be an existing .dsn file: {}", dsn.display());
    }
    if !extension_is(ses_output, "ses") {
        bail!("SES output must have the .ses extension");
    }
    if ses_output.exists() {
        bail!("SES output already exists: {}", ses_output.display());
    }
    if let Some(max_passes) = settings.max_passes {
        if !(1..=100).contains(&max_passes) {
            bail!("max_passes must be between 1 and 100");
        }
    }
    if settings.poll_interval < Duration::from_secs(2)
        || settings.poll_interval > Duration::from_secs(5)
    {
        bail!("poll interval must be between 2 and 5 seconds");
    }
    let minimum_overall_timeout = if cfg!(test) {
        Duration::from_millis(1)
    } else {
        Duration::from_secs(10)
    };
    if settings.overall_timeout < minimum_overall_timeout
        || settings.overall_timeout > Duration::from_secs(86_400)
    {
        bail!("overall timeout must be between 10 and 86400 seconds");
    }
    if settings
        .job_timeout_seconds
        .is_some_and(|seconds| seconds == 0 || seconds > 86_400)
    {
        bail!("job_timeout_seconds must be between 1 and 86400");
    }
    Ok(())
}

fn validate_stop_rule(rule: StopRule) -> Result<()> {
    if rule.stale_passes > 100 {
        bail!("stop_after_stale_passes must be between 0 and 100");
    }
    if !rule.min_improvement.is_finite() || !(0.0..=1000.0).contains(&rule.min_improvement) {
        bail!("min_improvement must be between 0 and 1000");
    }
    Ok(())
}

async fn run_state_machine(
    client: &mut LocalMcpClient,
    dsn: &Path,
    temporary: &Path,
    settings: &RouteSettings,
    stop_rule: StopRule,
    started: Instant,
) -> Result<RouteEvidence> {
    let tools = client.list_tools().await?;
    validate_tool_contracts(&tools)?;
    let missing = REQUIRED_TOOLS
        .iter()
        .filter(|name| !tools.contains_key(**name))
        .copied()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!(
            "Freerouting MCP is missing required tool(s): {}",
            missing.join(", ")
        );
    }

    let session = client.call_tool("create_session", json!({})).await?;
    let session_id = required_string(&session, &["sessionId", "session_id", "id"], "session id")?;
    let job = client
        .call_tool(
            "enqueue_job",
            json!({ "body": { "session_id": session_id } }),
        )
        .await?;
    let job_id = required_string(&job, &["jobId", "job_id", "id"], "job id")?;
    client
        .call_tool(
            "upload_job_input_from_local_file",
            json!({ "jobId": job_id, "filePath": absolute_utf8(dsn)? }),
        )
        .await?;

    let can_stop_early = EARLY_STOP_TOOLS
        .iter()
        .all(|name| tools.contains_key(*name));
    let stop_early = stop_rule.enabled() && can_stop_early;

    // Freerouting 2.5 advertises camelCase keys (maxPasses, jobTimeoutString)
    // in this tool's schema but silently ignores them; only the snake_case
    // names of its settings file take effect (checked against the echoed
    // router_settings).
    let mut job_settings = Map::new();
    let max_passes = settings
        .max_passes
        .or(stop_early.then_some(EARLY_STOP_MAX_PASSES));
    if let Some(max_passes) = max_passes {
        job_settings.insert("max_passes".to_string(), json!(max_passes));
    }
    if let Some(enabled) = settings.optimizer_enabled {
        job_settings.insert("optimizer".to_string(), json!({ "enabled": enabled }));
    }
    if let Some(seconds) = settings.job_timeout_seconds {
        job_settings.insert(
            "job_timeout".to_string(),
            Value::String(duration_string(seconds)),
        );
    }
    if !job_settings.is_empty() {
        if !tools.contains_key("update_job_settings") {
            bail!("Freerouting MCP does not expose update_job_settings");
        }
        client
            .call_tool(
                "update_job_settings",
                json!({ "path": { "jobId": job_id }, "body": job_settings }),
            )
            .await?;
    }
    client
        .call_tool("start_job", json!({ "path": { "jobId": job_id } }))
        .await?;

    let job_path = json!({ "path": { "jobId": job_id } });
    let mut progress = PassProgress::default();
    let mut cancelled_by_konnect = false;
    let mut cancel_failure: Option<String> = None;
    let mut poll_count = 0u32;
    let (final_state, final_details) = loop {
        let details = client
            .call_tool("get_job_details", job_path.clone())
            .await?;
        poll_count = poll_count.saturating_add(1);
        let state = required_string(&details, &["state", "status"], "job state")?;
        match state.to_ascii_uppercase().as_str() {
            "COMPLETED" => break ("COMPLETED".to_string(), details),
            "CANCELLED" | "CANCELED" if cancelled_by_konnect => {
                break ("CANCELLED".to_string(), details)
            }
            "FAILED" | "CANCELLED" | "CANCELED" => {
                bail!("Freerouting job {job_id} ended in state {state}")
            }
            _ => {}
        }
        let watching = stop_early && !cancelled_by_konnect && cancel_failure.is_none();
        if watching && state.eq_ignore_ascii_case("RUNNING") {
            let logs = client.call_tool("get_job_logs", job_path.clone()).await?;
            progress.record_all(passes_from_logs(&logs), stop_rule);
            // Only the routing stage is cut short. The optimizer runs only on
            // a fully routed board, and a cancel there would discard its work.
            let routing = find_string(&details, &["stage"])
                .is_some_and(|stage| stage.eq_ignore_ascii_case("ROUTING"));
            if routing && progress.should_stop(stop_rule) {
                // On cancel Freerouting finishes the pass in progress early
                // and restores the best-scoring board it has seen.
                match client.call_tool("cancel_job", job_path.clone()).await {
                    Ok(_) => cancelled_by_konnect = true,
                    // The job may have finished between poll and cancel; the
                    // next poll says which, and routing carries on regardless.
                    Err(error) => cancel_failure = Some(format!("{error:#}")),
                }
                continue;
            }
        }
        let wait = if cancelled_by_konnect {
            CANCEL_POLL_INTERVAL
        } else {
            settings.poll_interval
        };
        tokio::time::sleep(wait).await;
    };

    // Passes logged after the cancel are the interrupted pass, which is not a
    // full pass; the final statistics below describe the board actually kept.
    if !cancelled_by_konnect && tools.contains_key("get_job_logs") {
        let logs = client.call_tool("get_job_logs", job_path.clone()).await?;
        progress.record_all(passes_from_logs(&logs), stop_rule);
    }

    if cancelled_by_konnect {
        // After a cancel the download tools refuse ("has no valid output"),
        // but the output stream still serves the restored best board.
        let stream = client
            .call_tool("stream_job_output_file", job_path.clone())
            .await?;
        let sse = stream
            .get("parsedTextContent")
            .and_then(|content| find_string(content, &["text"]))
            .context("Freerouting output stream returned no event text")?;
        let ses = ses_from_output_stream(&sse)?;
        tokio::fs::write(temporary, ses)
            .await
            .with_context(|| format!("write Freerouting SES {}", temporary.display()))?;
    } else {
        client
            .call_tool(
                "download_job_output_to_local_file",
                json!({ "jobId": job_id, "filePath": absolute_utf8(temporary)? }),
            )
            .await?;
    }

    let stop_reason = stop_reason(
        stop_rule,
        can_stop_early,
        cancelled_by_konnect,
        cancel_failure.as_deref(),
        &progress,
    );
    Ok(RouteEvidence {
        session_id,
        job_id,
        final_state,
        poll_count,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        ses_bytes: 0,
        server_protocol_version: client.server_protocol_version.clone(),
        diagnostics_path: None,
        best_pass: progress.best().map(|best| best.pass),
        passes: progress.passes,
        stopped_early: cancelled_by_konnect,
        stop_reason,
        final_score: find_number(&final_details, "normalized_score"),
        final_unrouted: find_number(&final_details, "unrouted_connections")
            .map(|count| count as u64),
    })
}

/// Pass history and stagnation count for a running job.
#[derive(Debug, Default)]
struct PassProgress {
    passes: Vec<PassResult>,
    /// Score of the last pass that counted as an improvement.
    reference_score: Option<f64>,
    /// Passes since the last improvement.
    stale_passes: u32,
}

impl PassProgress {
    /// Adds the passes not seen yet; the logs come back whole on every poll.
    fn record_all(&mut self, passes: Vec<PassResult>, rule: StopRule) {
        for pass in passes {
            self.record(pass, rule);
        }
    }

    fn record(&mut self, pass: PassResult, rule: StopRule) {
        if self
            .passes
            .last()
            .is_some_and(|last| pass.pass <= last.pass)
        {
            return;
        }
        let improved = self
            .reference_score
            .is_none_or(|reference| pass.score > reference + rule.min_improvement);
        if improved {
            self.reference_score = Some(pass.score);
            self.stale_passes = 0;
        } else {
            self.stale_passes = self.stale_passes.saturating_add(1);
        }
        self.passes.push(pass);
    }

    fn should_stop(&self, rule: StopRule) -> bool {
        rule.enabled() && self.stale_passes >= rule.stale_passes
    }

    /// Highest-scoring pass; the earliest one on a tie.
    fn best(&self) -> Option<&PassResult> {
        self.passes
            .iter()
            .fold(None, |best: Option<&PassResult>, pass| match best {
                Some(best) if best.score >= pass.score => Some(best),
                _ => Some(pass),
            })
    }
}

fn stop_reason(
    rule: StopRule,
    can_stop_early: bool,
    cancelled_by_konnect: bool,
    cancel_failure: Option<&str>,
    progress: &PassProgress,
) -> String {
    if !rule.enabled() {
        return "early stopping is off; Freerouting ran until its pass limit or its own \
                stop rule"
            .to_string();
    }
    if !can_stop_early {
        return format!(
            "early stopping unavailable: this Freerouting MCP server lacks one of {}; \
             it ran to its own end",
            EARLY_STOP_TOOLS.join(", ")
        );
    }
    if let Some(error) = cancel_failure {
        return format!("cancel_job failed, so Freerouting ran to its own end: {error}");
    }
    if cancelled_by_konnect {
        let best = progress
            .best()
            .map(|best| format!("score {:.2} at pass {}", best.score, best.pass))
            .unwrap_or_else(|| "no score".to_string());
        return format!(
            "best {best} did not improve by more than {} for {} passes; Konnect cancelled \
             the job and Freerouting kept its best board",
            rule.min_improvement, rule.stale_passes
        );
    }
    "Freerouting finished before the stop rule triggered".to_string()
}

/// Auto-routing pass results from a `get_job_logs` response, in log order.
fn passes_from_logs(logs: &Value) -> Vec<PassResult> {
    let mut messages = Vec::new();
    collect_strings(logs, "message", &mut messages);
    messages
        .into_iter()
        .filter_map(|message| parse_pass_line(&message))
        .collect()
}

fn collect_strings(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (name, child) in object {
                match child {
                    Value::String(text) if name == key => out.push(text.clone()),
                    _ => collect_strings(child, key, out),
                }
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|child| collect_strings(child, key, out)),
        _ => {}
    }
}

/// Parses a line like "Auto-routing pass #22 on board '…' was completed in
/// 1.18 seconds with score 964.26 (6 unrouted and 2 violations), …".
fn parse_pass_line(message: &str) -> Option<PassResult> {
    let (_, after_marker) = message.split_once("Auto-routing pass #")?;
    let digits: String = after_marker
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let pass = digits.parse().ok()?;
    // Search from the end so text in the board name cannot match.
    let (_, after_score) = after_marker.rsplit_once(" with score ")?;
    let (score, rest) = after_score.split_once(" (")?;
    let score: f64 = score.trim().parse().ok()?;
    let (unrouted, rest) = rest.split_once(" unrouted")?;
    let unrouted = unrouted.trim().parse().ok()?;
    let violations = rest
        .trim_start()
        .strip_prefix("and ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok());
    score.is_finite().then_some(PassResult {
        pass,
        score,
        unrouted,
        violations,
    })
}

/// Decodes the SES from a `stream_job_output_file` server-sent event stream.
/// Each event's `data:` lines join into a JSON object whose `data` field is
/// the base64 file; the last such event wins.
fn ses_from_output_stream(stream: &str) -> Result<String> {
    use base64::Engine as _;
    let normalized = stream.replace("\r\n", "\n");
    let mut output = None;
    for event in normalized.split("\n\n") {
        let payload = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
            .collect::<Vec<_>>()
            .join("\n");
        let Ok(object) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if let Some(encoded) = object.get("data").and_then(Value::as_str) {
            output = Some((encoded.to_string(), object));
        }
    }
    let (encoded, object) = output.context("Freerouting output stream carried no file data")?;
    if let Some(format) = object.get("format").and_then(Value::as_str) {
        if !format.eq_ignore_ascii_case("SES") {
            bail!("Freerouting output stream carried a {format} file, not SES");
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .context("decode Freerouting output stream")?;
    if let Some(size) = object.get("size").and_then(Value::as_u64) {
        if size != bytes.len() as u64 {
            bail!(
                "Freerouting output stream size mismatch: announced {size}, got {}",
                bytes.len()
            );
        }
    }
    String::from_utf8(bytes).context("Freerouting SES is not UTF-8")
}

fn validate_tool_contracts(tools: &BTreeMap<String, Value>) -> Result<()> {
    for (tool, paths) in [
        ("enqueue_job", &[(&["body", "session_id"][..], false)][..]),
        (
            "upload_job_input_from_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
        ("start_job", &[(&["path", "jobId"][..], true)][..]),
        ("get_job_details", &[(&["path", "jobId"][..], true)][..]),
        (
            "download_job_output_to_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
    ] {
        let schema = tools
            .get(tool)
            .with_context(|| format!("Freerouting MCP is missing required tool '{tool}'"))?;
        for (path, leaf_must_be_required) in paths {
            require_schema_path(tool, schema, path, *leaf_must_be_required)?;
        }
    }
    Ok(())
}

fn require_schema_path(
    tool: &str,
    schema: &Value,
    path: &[&str],
    leaf_must_be_required: bool,
) -> Result<()> {
    let mut current = schema;
    for (index, key) in path.iter().enumerate() {
        if current.get("type").and_then(Value::as_str) != Some("object") {
            bail!(
                "Freerouting MCP tool '{tool}' has an incompatible input schema at '{}'",
                path.join(".")
            );
        }
        let required = current
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(key)));
        if !required && (index + 1 < path.len() || leaf_must_be_required) {
            bail!(
                "Freerouting MCP tool '{tool}' does not require argument '{}'",
                path.join(".")
            );
        }
        current = current
            .get("properties")
            .and_then(|properties| properties.get(*key))
            .with_context(|| {
                format!(
                    "Freerouting MCP tool '{tool}' has no argument '{}'",
                    path.join(".")
                )
            })?;
    }
    Ok(())
}

struct LocalMcpClient {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_task: Option<JoinHandle<String>>,
    next_id: u64,
    server_protocol_version: String,
}

impl LocalMcpClient {
    async fn start(jar: &Path) -> Result<Self> {
        let mut client = Self::spawn(jar)?;
        if let Err(error) = client.initialize().await {
            let diagnostics = client.close().await;
            return if diagnostics.is_empty() {
                Err(error)
            } else {
                Err(error).context(format!("Freerouting stderr: {diagnostics}"))
            };
        }
        Ok(client)
    }

    fn spawn(jar: &Path) -> Result<Self> {
        let mut command = Command::new("java");
        command
            .arg("-jar")
            .arg(jar)
            .args(server_arguments())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .context("start local Freerouting MCP server")?;
        #[cfg(test)]
        if let Some(pid) = child.id() {
            LAST_CHILD_PID.store(pid, Ordering::SeqCst);
        }
        let stdin = child.stdin.take().context("Freerouting MCP has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("Freerouting MCP has no stdout")?;
        let stderr = child
            .stderr
            .take()
            .context("Freerouting MCP has no stderr")?;
        let stderr_task = tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            let _ = reader
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut bytes)
                .await;
            String::from_utf8_lossy(&bytes).trim().to_string()
        });
        Ok(Self {
            child: Some(child),
            stdin,
            stdout: BufReader::new(stdout).lines(),
            stderr_task: Some(stderr_task),
            next_id: 1,
            server_protocol_version: String::new(),
        })
    }

    async fn initialize(&mut self) -> Result<()> {
        let initialize = timeout(
            STARTUP_TIMEOUT,
            self.request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "Konnect", "version": env!("CARGO_PKG_VERSION") }
                }),
                STARTUP_TIMEOUT,
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Freerouting MCP initialization timed out"))??;
        self.server_protocol_version = find_string(&initialize, &["protocolVersion"])
            .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string());
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn list_tools(&mut self) -> Result<BTreeMap<String, Value>> {
        let result = self
            .request("tools/list", json!({}), REQUEST_TIMEOUT)
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .context("Freerouting tools/list returned no tools array")?;
        tools
            .iter()
            .map(|tool| {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .context("Freerouting tools/list contains an unnamed tool")?;
                let schema = tool
                    .get("inputSchema")
                    .cloned()
                    .context("Freerouting tools/list contains a tool without inputSchema")?;
                Ok((name, schema))
            })
            .collect()
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                REQUEST_TIMEOUT,
            )
            .await
            .with_context(|| format!("call Freerouting MCP tool '{name}'"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!(
                "Freerouting MCP tool '{name}' returned an error: {}",
                compact(&result)
            );
        }
        Ok(expand_text_content(result))
    }

    async fn request(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        let deadline = Instant::now() + limit;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("Freerouting MCP request '{method}' timed out");
            }
            let line = timeout(remaining, self.stdout.next_line())
                .await
                .map_err(|_| anyhow::anyhow!("Freerouting MCP request '{method}' timed out"))??
                .context("Freerouting MCP closed stdout before responding")?;
            if line.trim().is_empty() {
                continue;
            }
            let response: Value = serde_json::from_str(&line)
                .with_context(|| format!("Freerouting MCP emitted non-JSON stdout: {line}"))?;
            if response.get("id") != Some(&json!(id)) {
                if response.get("method").is_some() {
                    continue;
                }
                bail!("Freerouting MCP returned an unexpected response id");
            }
            if let Some(error) = response.get("error") {
                bail!(
                    "Freerouting MCP request '{method}' failed: {}",
                    compact(error)
                );
            }
            return response
                .get("result")
                .cloned()
                .context("Freerouting MCP response has no result");
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write_json(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn write_json(&mut self, value: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .context("write Freerouting MCP stdin")?;
        self.stdin
            .flush()
            .await
            .context("flush Freerouting MCP stdin")
    }

    async fn close(mut self) -> String {
        let _ = self.stdin.shutdown().await;
        if let Some(mut child) = self.child.take() {
            if timeout(SHUTDOWN_TIMEOUT, child.wait()).await.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        }
    }
}

impl Drop for LocalMcpClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

fn expand_text_content(mut result: Value) -> Value {
    let parsed = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .collect::<Vec<_>>();
    if let Some(object) = result.as_object_mut() {
        object.insert("parsedTextContent".to_string(), Value::Array(parsed));
    }
    result
}

fn required_string(value: &Value, keys: &[&str], label: &str) -> Result<String> {
    find_string(value, keys).with_context(|| {
        format!(
            "Freerouting MCP response has no {label}: {}",
            compact(value)
        )
    })
}

fn find_string(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if keys
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                {
                    if let Some(value) = value.as_str() {
                        return Some(value.to_string());
                    }
                }
            }
            object.values().find_map(|value| find_string(value, keys))
        }
        Value::Array(values) => values.iter().find_map(|value| find_string(value, keys)),
        _ => None,
    }
}

/// First number stored under `key` anywhere in `value`.
fn find_number(value: &Value, key: &str) -> Option<f64> {
    match value {
        Value::Object(object) => object
            .get(key)
            .and_then(Value::as_f64)
            .or_else(|| object.values().find_map(|child| find_number(child, key))),
        Value::Array(values) => values.iter().find_map(|child| find_number(child, key)),
        _ => None,
    }
}

fn absolute_utf8(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    absolute
        .to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not UTF-8: {}", absolute.display()))
}

fn temporary_output_path(output: &Path) -> Result<PathBuf> {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .context("SES output has no UTF-8 filename")?;
    Ok(parent.join(format!(".{name}.konnect-{}.tmp.ses", uuid::Uuid::new_v4())))
}

fn duration_string(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

fn extension_is(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 2_000 {
        let truncated: String = text.chars().take(2_000).collect();
        format!("{truncated}...")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::{IpcEffectiveRoutingRules, IpcRoutingRules};

    #[cfg(windows)]
    fn process_is_running(pid: u32) -> bool {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }

    #[cfg(not(windows))]
    fn process_is_running(pid: u32) -> bool {
        std::process::Command::new("sh")
            .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
            .status()
            .expect("probe process")
            .success()
    }

    async fn wait_for_process_exit(pid: u32) -> bool {
        for _ in 0..50 {
            if !process_is_running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    fn routing_rules() -> IpcEffectiveRoutingRules {
        ["GND", "VCC"]
            .into_iter()
            .map(|net| {
                (
                    net.to_string(),
                    IpcRoutingRules {
                        class_name: "Default".to_string(),
                        constituents: vec!["Default".to_string()],
                        track_width_mm: Some(0.25),
                        clearance_mm: Some(0.2),
                        via_diameter_mm: Some(0.6),
                        via_drill_mm: Some(0.3),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn nested_and_text_wrapped_identifiers_are_found() {
        let value = expand_text_content(json!({
            "content": [{ "type": "text", "text": "{\"data\":{\"sessionId\":\"abc\"}}" }]
        }));
        assert_eq!(find_string(&value, &["sessionId"]), Some("abc".to_string()));
    }

    #[test]
    fn duration_settings_use_documented_shape() {
        assert_eq!(duration_string(5 * 60), "00:05:00");
        assert_eq!(duration_string(25 * 60 * 60), "25:00:00");
    }

    #[test]
    fn output_path_is_unique_and_stays_beside_destination() {
        let output = Path::new("build/board.ses");
        let first = temporary_output_path(output).unwrap();
        let second = temporary_output_path(output).unwrap();
        assert_eq!(first.parent(), output.parent());
        assert_ne!(first, second);
        assert!(extension_is(&first, "ses"));
    }

    #[test]
    fn unauthenticated_servers_are_forced_to_loopback() {
        let arguments = server_arguments();
        assert!(arguments.contains(&"--api_server.authentication.enabled=false"));
        assert!(arguments.contains(&"--api_server-endpoints=http://127.0.0.1:37864"));
        assert!(arguments.contains(&"--mcp_server.authentication.enabled=false"));
        assert!(arguments.contains(&"--mcp_server-endpoints=http://127.0.0.1:37964"));
        assert!(!arguments
            .iter()
            .any(|argument| argument.contains("0.0.0.0")));
    }

    #[test]
    fn required_tool_schema_drift_is_refused_before_routing() {
        let object = |properties: Value, required: Value| json!({ "type": "object", "properties": properties, "required": required });
        let mut tools = BTreeMap::new();
        tools.insert("enqueue_job".into(), object(json!({"body": object(json!({"session_id": {"type":"string"}}), json!(["session_id"]))}), json!(["body"])));
        tools.insert(
            "upload_job_input_from_local_file".into(),
            object(
                json!({"jobId":{"type":"string"},"filePath":{"type":"string"}}),
                json!(["jobId", "filePath"]),
            ),
        );
        tools.insert(
            "start_job".into(),
            object(
                json!({"path": object(json!({"jobId":{"type":"string"}}), json!(["jobId"]))}),
                json!(["path"]),
            ),
        );
        tools.insert("get_job_details".into(), tools["start_job"].clone());
        tools.insert(
            "download_job_output_to_local_file".into(),
            tools["upload_job_input_from_local_file"].clone(),
        );
        validate_tool_contracts(&tools).unwrap();

        tools.get_mut("start_job").unwrap()["properties"]["path"]["required"] = json!([]);
        let error = validate_tool_contracts(&tools).unwrap_err().to_string();
        assert!(
            error.contains("start_job") && error.contains("path.jobId"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn stderr_diagnostics_are_preserved_beside_the_requested_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("board.ses");
        let path = write_diagnostics(&output, "router failed at pass 3")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "router failed at pass 3"
        );
    }

    fn pass_line(pass: u32, score: f64, unrouted: u32) -> String {
        format!(
            "[6A0D19] Auto-routing pass #{pass} on board 'd4572730' was completed in 1.18 \
             seconds with score {score:.2} ({unrouted} unrouted and 2 violations), using 29.86 \
             CPU seconds and the job allocated 40.37 GB of memory so far."
        )
    }

    fn passes(scores: &[f64]) -> Vec<PassResult> {
        scores
            .iter()
            .enumerate()
            .map(|(index, &score)| PassResult {
                pass: index as u32 + 1,
                score,
                unrouted: 0,
                violations: None,
            })
            .collect()
    }

    /// Pass number at which `rule` stops a run with these scores, if any.
    fn stop_pass(scores: &[f64], rule: StopRule) -> Option<u32> {
        let mut progress = PassProgress::default();
        for pass in passes(scores) {
            let number = pass.pass;
            progress.record(pass, rule);
            if progress.should_stop(rule) {
                return Some(number);
            }
        }
        None
    }

    /// Pass scores Freerouting 2.5 logged on a dense 4-layer board (snowCrash,
    /// no planes, max_passes 100); it stopped itself after pass 24.
    const DENSE_BOARD_SCORES: [f64; 24] = [
        827.36, 898.79, 928.55, 904.74, 940.45, 952.36, 958.31, 958.31, 952.36, 952.36, 952.36,
        958.31, 952.36, 964.26, 952.36, 964.26, 958.31, 964.26, 946.41, 964.26, 958.31, 964.26,
        946.41, 964.26,
    ];

    #[test]
    fn pass_lines_are_parsed_and_other_lines_ignored() {
        assert_eq!(
            parse_pass_line(&pass_line(22, 964.26, 6)),
            Some(PassResult {
                pass: 22,
                score: 964.26,
                unrouted: 6,
                violations: Some(2)
            })
        );
        for other in [
            "[6A0D19] Fanout pass #3 on board 'b4ec' completed in 0.97 seconds with 64 SMD pins fanouted",
            "[6A0D19] Auto-routing stage completed: started with 222 unrouted nets, completed in \
             26.78 seconds, final score: 898.79 (17 unrouted and 2 violations)",
            "Auto-routing pass #x on board 'b' was completed with score 1.0 (1 unrouted)",
        ] {
            assert_eq!(parse_pass_line(other), None, "{other}");
        }
        // A board name that mimics the score text does not confuse the parser.
        let tricky = "Auto-routing pass #4 on board 'with score 1 (9 unrouted' was completed \
                      in 1 seconds with score 10.50 (3 unrouted and 1 violation), done";
        let parsed = parse_pass_line(tricky).unwrap();
        assert_eq!((parsed.pass, parsed.score, parsed.unrouted), (4, 10.5, 3));
        assert_eq!(parsed.violations, Some(1));
    }

    #[test]
    fn passes_are_read_from_a_get_job_logs_response() {
        let body = json!([
            { "type": "Info", "message": "[A] Loading board file 'J-A.dsn'..." },
            { "type": "Info", "message": pass_line(1, 827.36, 29) },
            { "type": "Info", "message": pass_line(2, 898.79, 17) }
        ]);
        let response = expand_text_content(json!({
            "content": [{ "type": "text", "text": json!({ "status": 200, "body": body }).to_string() }]
        }));
        let found = passes_from_logs(&response);
        assert_eq!(
            found
                .iter()
                .map(|pass| (pass.pass, pass.unrouted))
                .collect::<Vec<_>>(),
            [(1, 29), (2, 17)]
        );
    }

    #[test]
    fn stagnation_stops_after_the_set_number_of_flat_passes() {
        let rule = |stale_passes| StopRule {
            stale_passes,
            min_improvement: 0.5,
        };
        // Best rises until pass 7, then not again until pass 14.
        assert_eq!(stop_pass(&DENSE_BOARD_SCORES, rule(3)), Some(10));
        assert_eq!(stop_pass(&DENSE_BOARD_SCORES, rule(5)), Some(12));
        assert_eq!(stop_pass(&DENSE_BOARD_SCORES, rule(7)), Some(21));
        // Freerouting's own rule (10 flat passes) would also have ended at 24.
        assert_eq!(stop_pass(&DENSE_BOARD_SCORES, rule(10)), Some(24));
        assert_eq!(stop_pass(&DENSE_BOARD_SCORES, StopRule::OFF), None);
    }

    #[test]
    fn small_gains_do_not_reset_the_stale_count() {
        let rule = StopRule {
            stale_passes: 3,
            min_improvement: 0.5,
        };
        // A +0.4 rise is not more than 0.5, so it does not count.
        assert_eq!(stop_pass(&[100.0, 100.4, 100.4, 100.2], rule), Some(4));
        // Creeping gains add up: 100.0 -> 100.6 counts once it passes 0.5.
        assert_eq!(
            stop_pass(&[100.0, 100.3, 100.6, 100.9, 101.0, 101.0], rule),
            Some(6)
        );
        // With no threshold any rise counts.
        let strict = StopRule {
            min_improvement: 0.0,
            ..rule
        };
        assert_eq!(
            stop_pass(&[100.0, 100.1, 100.2, 100.3, 100.3], strict),
            None
        );
    }

    #[test]
    fn best_pass_is_the_earliest_highest_score_and_repeats_are_ignored() {
        let mut progress = PassProgress::default();
        progress.record_all(passes(&DENSE_BOARD_SCORES[..16]), StopRule::OFF);
        // The whole log arrives again on the next poll.
        progress.record_all(passes(&DENSE_BOARD_SCORES[..18]), StopRule::OFF);
        assert_eq!(progress.passes.len(), 18);
        assert_eq!(progress.best().map(|best| best.pass), Some(14));
        assert_eq!(PassProgress::default().best(), None);
    }

    #[test]
    fn stop_rule_bounds_are_enforced() {
        assert!(validate_stop_rule(StopRule::OFF).is_ok());
        for bad in [
            StopRule {
                stale_passes: 101,
                min_improvement: 0.5,
            },
            StopRule {
                stale_passes: 3,
                min_improvement: -1.0,
            },
            StopRule {
                stale_passes: 3,
                min_improvement: f64::NAN,
            },
        ] {
            assert!(validate_stop_rule(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn output_stream_event_decodes_to_the_ses() {
        use base64::Engine as _;
        let ses = "(session \"J-1\"\n  (base_design \"J-1\"))\n";
        let encoded = base64::engine::general_purpose::STANDARD.encode(ses);
        // Freerouting pretty-prints the JSON, one `data:` line per JSON line.
        let event = format!(
            "id: 1796606376172\ndata: {{\ndata:   \"job_id\": \"j\",\ndata:   \"data\": \
             \"{encoded}\",\ndata:   \"size\": {},\ndata:   \"format\": \"SES\"\ndata: }}\n\n",
            ses.len()
        );
        assert_eq!(ses_from_output_stream(&event).unwrap(), ses);

        let wrong_size = event.replace(&format!("\"size\": {}", ses.len()), "\"size\": 1");
        assert!(ses_from_output_stream(&wrong_size).is_err());
        let wrong_format = event.replace("\"SES\"", "\"DSN\"");
        assert!(ses_from_output_stream(&wrong_format).is_err());
        assert!(ses_from_output_stream("id: 1\ndata: {}\n\n").is_err());
    }

    #[test]
    fn job_statistics_are_found_in_wrapped_details() {
        let details = expand_text_content(json!({
            "content": [{ "type": "text", "text": json!({
                "status": 200,
                "body": { "state": "CANCELLED", "statistics": {
                    "unrouted_connections": 12, "normalized_score": 928.5492
                } }
            }).to_string() }]
        }));
        assert_eq!(find_number(&details, "unrouted_connections"), Some(12.0));
        assert_eq!(find_number(&details, "normalized_score"), Some(928.5492));
    }

    /// Measures early stopping on a real board. Set FREEROUTING_JAR,
    /// FREEROUTING_DSN and STALE_PASSES (0 = off); prints one summary line.
    #[tokio::test]
    #[ignore = "requires Java, FREEROUTING_JAR and FREEROUTING_DSN"]
    async fn measure_early_stop_on_a_real_board() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let dsn = PathBuf::from(std::env::var_os("FREEROUTING_DSN").expect("set FREEROUTING_DSN"));
        let stale_passes = std::env::var("STALE_PASSES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        let temp = tempfile::tempdir().unwrap();
        let ses = temp.path().join("board.ses");
        let evidence = route_local_with_stop(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(100),
                optimizer_enabled: None,
                job_timeout_seconds: None,
                poll_interval: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(900),
            },
            StopRule {
                stale_passes,
                min_improvement: 0.5,
            },
        )
        .await
        .unwrap();
        let source = std::fs::read_to_string(&ses).unwrap();
        let routes = crate::specctra_session::parse_session(&source).unwrap();
        let wires = routes.tracks.iter().filter(|track| !track.fixed).count();
        assert!(wires > 0, "SES carries no new wires");
        let passes = evidence
            .passes
            .iter()
            .map(|pass| format!("{}:{:.2}/{}", pass.pass, pass.score, pass.unrouted))
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "MEASURE stale={stale_passes} state={} elapsed={:.1}s passes_run={} best_pass={:?} \
             final_score={:?} final_unrouted={:?} stopped_early={} wires={wires} vias={} \
             reason=\"{}\" passes=[{passes}]",
            evidence.final_state,
            evidence.elapsed_seconds,
            evidence.passes.len(),
            evidence.best_pass,
            evidence.final_score,
            evidence.final_unrouted,
            evidence.stopped_early,
            routes.vias.len(),
            evidence.stop_reason,
        );
    }

    /// Optional local parity check for Freerouting's actual stdio MCP state
    /// machine. CI does not install Java or Freerouting.
    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn native_mcp_routes_the_export_fixture() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        let evidence = route_local(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(2),
                optimizer_enabled: Some(false),
                job_timeout_seconds: Some(300),
                poll_interval: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(300),
            },
        )
        .await
        .unwrap();
        assert_eq!(evidence.final_state, "COMPLETED");
        assert!(evidence.ses_bytes > 0);
        assert!(ses.is_file());
    }

    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn overall_timeout_closes_child_and_removes_partial_output() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        let error = format!(
            "{:#}",
            route_local(
                &jar,
                &dsn,
                &ses,
                &RouteSettings {
                    max_passes: Some(100),
                    optimizer_enabled: Some(true),
                    job_timeout_seconds: Some(300),
                    poll_interval: Duration::from_secs(5),
                    overall_timeout: Duration::from_millis(100),
                },
            )
            .await
            .unwrap_err()
        );
        assert!(error.contains("overall timeout"), "{error}");
        let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
        assert!(
            wait_for_process_exit(pid).await,
            "Freerouting child {pid} survived timeout"
        );
        assert!(!ses.exists());
        assert!(
            std::fs::read_dir(temp.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp.ses")),
            "timeout left a temporary SES"
        );
    }

    #[tokio::test]
    #[ignore = "requires Java and FREEROUTING_JAR"]
    async fn cancelling_route_reaps_the_owned_child() {
        let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
        let source = include_str!("../tests/fixtures/specctra_two_resistors.kicad_pcb");
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();

        LAST_CHILD_PID.store(0, Ordering::SeqCst);
        let task = tokio::spawn(async move {
            route_local(
                &jar,
                &dsn,
                &ses,
                &RouteSettings {
                    max_passes: Some(100),
                    optimizer_enabled: Some(true),
                    job_timeout_seconds: Some(300),
                    poll_interval: Duration::from_secs(5),
                    overall_timeout: Duration::from_secs(300),
                },
            )
            .await
        });
        let pid = loop {
            let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
            if pid != 0 {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        task.abort();
        let _ = task.await;
        assert!(
            wait_for_process_exit(pid).await,
            "Freerouting child {pid} survived cancellation"
        );
    }
}
