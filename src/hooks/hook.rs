use std::{io::BufWriter, time::Instant};

use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use serde_json::Value;

use super::event::{Event, mentions_tool};
use crate::{
    cloud::query::CloudQuery,
    common::PROJECT_NAME,
    config::{Config, blocks_unchecked_tools},
    providers::{
        HookAnswer, LLmProviderTrait, Providers, claudecode::ClaudeCode, codex::Codex,
        copilot::Copilot, cursor::Cursor, gemini::Gemini, log_payload_structure,
        openclaw::OpenClaw, opencode::OpenCode,
    },
};

/// Main hook handler for providers that read from stdin.
///
/// Parameters:
///   - provider: The provider type (`ClaudeCode`, `Cursor`, etc.)
///
/// Returns: Result indicating success or failure
pub fn hook(provider: Providers) -> Result<()> {
    info!("{PROJECT_NAME} hook starting for provider: {provider}");

    let handler = handler(provider)?;

    debug!("Hook waiting for input on stdin");
    let event = Event::read(std::io::stdin().lock());

    let (is_tool_use, ret) = match event.value {
        Ok(None) => {
            // that's still successful, our input just got closed
            warn!("EOF received, exiting hook");
            return Ok(());
        }
        Ok(Some(value)) => (
            handler.is_tool_use(&value),
            handle(provider, handler.as_ref(), value),
        ),
        // What it is only matters when it may have to be blocked
        Err(e) => (
            blocks_unchecked_tools() && mentions_tool(event.raw, std::io::stdin().lock()),
            Err(e),
        ),
    };

    let Err(e) = ret else {
        return Ok(());
    };
    error!("Unable to handle the event: {e:#}");

    // Only tool uses are blocked. For other events a block can mean something
    // else, such as "keep going" when the agent is about to stop.
    if is_tool_use && blocks_unchecked_tools() {
        return handler.write_answer(
            &mut BufWriter::new(std::io::stdout()),
            HookAnswer::block(format!(
                "{PROJECT_NAME} could not check this tool use ({e}), and is configured to block \
                 it in that case. Run `{PROJECT_NAME}` in a terminal to fix its setup."
            )),
        );
    }

    handler.report_failure(e)
}

/// The provider that handles an event.
///
/// Where the binary is installed only matters to install hooks. It is not looked
/// up here, as a failure to find it would leave the tool use unchecked.
fn handler(provider: Providers) -> Result<Box<dyn LLmProviderTrait>> {
    Ok(match provider {
        Providers::ClaudeCode => Box::new(ClaudeCode::with_custom_path(PROJECT_NAME)?),
        Providers::Cursor => Box::new(Cursor::with_custom_path(PROJECT_NAME)?),
        Providers::GeminiCli => Box::new(Gemini::with_custom_path(PROJECT_NAME)?),
        Providers::OpenCode => Box::new(OpenCode::with_custom_path(PROJECT_NAME)?),
        Providers::OpenClaw => Box::new(OpenClaw::with_custom_path(PROJECT_NAME)),
        Providers::Copilot => Box::new(Copilot::with_custom_path(PROJECT_NAME)?),
        Providers::Codex => Box::new(Codex::with_custom_path(PROJECT_NAME)?),
    })
}

fn handle(provider: Providers, handler: &dyn LLmProviderTrait, value: Value) -> Result<()> {
    let config = Config::load()?;
    debug!(
        "Config loaded: audit_tool_use={}, audit_prompts={}, fail_open={}, debug={}",
        config.user.audit_tool_use,
        config.user.audit_prompts,
        config.user.fail_open,
        config.user.debug
    );

    if !config.org.authorized() {
        debug!("Organization not authorized (oid={})", config.org.oid);
        bail!("not authorized");
    }
    debug!("Organization authorized: oid={}", config.org.oid);

    // This'll fail if we're not authorized
    let ret = CloudQuery::new(&config, provider).context("Unable to initialize Cloud API");

    // Let the user decide to fail open if not properly configured
    let cloud = match ret {
        Ok(v) => {
            debug!("Cloud API initialized successfully");
            v
        }
        Err(e) => {
            if config.user.fail_open {
                error!("Unable to init cloud {e:#}");
                debug!("fail_open=true, allowing despite cloud init failure");
                return Ok(());
            }
            return Err(e);
        }
    };

    debug!("Delegating to provider-specific IO handler");
    handler.io(&cloud, &config, value)
}

/// Handles an event of Codex, whose hooks write it on stdin.
///
/// Earlier versions were installed as the `notify` program instead, which has the
/// event as an argument, is not asked for an answer, and may still be in use.
///
/// Parameters:
///   - payload: JSON string passed as command line argument from Codex
///
/// Returns: Result indicating success or failure
pub fn codex_hook(payload: Option<&str>) -> Result<()> {
    let Some(payload) = payload else {
        return hook(Providers::Codex);
    };

    info!("{PROJECT_NAME} codex hook starting");

    let config = Config::load()?;
    debug!(
        "Config loaded: audit_prompts={}, fail_open={}",
        config.user.audit_prompts, config.user.fail_open
    );

    if !config.org.authorized() {
        debug!("Organization not authorized, failing");
        bail!("not authorized");
    }

    let ret = CloudQuery::new(&config, Providers::Codex).context("Unable to initialize Cloud API");

    let cloud = match ret {
        Ok(v) => {
            debug!("Cloud API initialized successfully");
            v
        }
        Err(e) => {
            error!("Unable to init cloud {e}");
            if config.user.fail_open {
                debug!("fail_open=true, allowing despite cloud init failure");
                return Ok(());
            }
            return Err(e);
        }
    };

    info!("Received JSON payload (length={})", payload.len());

    let value: serde_json::Value =
        serde_json::from_str(payload).context("Unable to deserialize JSON payload")?;

    // Log the raw payload structure for debugging and format discovery
    log_payload_structure(&value);

    let start = Instant::now();

    // Codex notify is for notifications only (e.g., agent-turn-complete)
    // It doesn't require a response, so we just send to cloud if audit_prompts is enabled
    if config.user.audit_prompts {
        debug!("Sending Codex notification to cloud");
        if let Err(e) = cloud.notify(value) {
            error!("Unable to notify cloud ({e})");
        } else {
            debug!("Cloud notification sent successfully");
        }
    } else {
        info!("audit_prompts disabled, skipping cloud notification");
    }

    let duration = start.elapsed().as_millis();
    info!("Codex hook completed in {duration}ms");

    Ok(())
}
