use std::env;
use std::process::Command as ProcessCommand;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use colored::Colorize;
use log::info;

use crate::commands::Command;
use crate::config;

const DEFAULT_LOCATION: &str = "global";
const DEFAULT_DURATION: &str = "3600s";
const DEFAULT_JUSTIFICATION: &str = "Approved PAM request";

#[derive(Args)]
#[command(about = "Wait for an approved Google Cloud PAM entitlement and start a grant")]
pub struct PamCommand {
    #[arg(long, help = "Google Cloud project ID [env: KIT_PAM_PROJECT_ID]")]
    project: Option<String>,

    #[arg(
        long,
        help = "Entitlement ID to wait for; defaults to the first available [env: KIT_PAM_ENTITLEMENT_ID]"
    )]
    entitlement: Option<String>,

    #[arg(
        long,
        help = "Grant duration, e.g. 3600s; must not exceed the entitlement maximum [env: KIT_PAM_DURATION]"
    )]
    duration: Option<String>,

    #[arg(
        long,
        help = "Justification sent with the grant [env: KIT_PAM_JUSTIFICATION]"
    )]
    justification: Option<String>,

    #[arg(long, help = "PAM location [env: KIT_PAM_LOCATION] [default: global]")]
    location: Option<String>,

    #[arg(
        long,
        default_value_t = 300,
        help = "Seconds to wait for the entitlement"
    )]
    timeout: u64,

    #[arg(
        long,
        default_value_t = 10,
        help = "Seconds between entitlement checks"
    )]
    interval: u64,
}

struct PamGrantRequest {
    project: String,
    entitlement: Option<String>,
    duration: String,
    justification: String,
    location: String,
}

impl Command for PamCommand {
    fn execute(&self) -> Result<()> {
        config::load_environment()?;
        ensure_gcloud_is_installed()?;

        let request = self.resolve_grant_request()?;
        let available_entitlement = wait_for_available_entitlement(
            &request,
            Duration::from_secs(self.timeout),
            Duration::from_secs(self.interval.max(1)),
        )?;

        info!(
            "Found entitlement {}. Starting grant for {}...",
            available_entitlement.cyan().bold(),
            request.duration
        );
        start_grant(&request, &available_entitlement)?;

        info!("{} Grant started", "✓".green());
        Ok(())
    }
}

impl PamCommand {
    fn resolve_grant_request(&self) -> Result<PamGrantRequest> {
        let project = resolve_option(&self.project, "KIT_PAM_PROJECT_ID").context(
            "Missing project: pass --project or set KIT_PAM_PROJECT_ID in ~/.config/kit/brief.env",
        )?;

        Ok(PamGrantRequest {
            project,
            entitlement: resolve_option(&self.entitlement, "KIT_PAM_ENTITLEMENT_ID"),
            duration: resolve_option(&self.duration, "KIT_PAM_DURATION")
                .unwrap_or_else(|| DEFAULT_DURATION.into()),
            justification: resolve_option(&self.justification, "KIT_PAM_JUSTIFICATION")
                .unwrap_or_else(|| DEFAULT_JUSTIFICATION.into()),
            location: resolve_option(&self.location, "KIT_PAM_LOCATION")
                .unwrap_or_else(|| DEFAULT_LOCATION.into()),
        })
    }
}

fn resolve_option(flag_value: &Option<String>, environment_variable: &str) -> Option<String> {
    flag_value
        .clone()
        .or_else(|| env::var(environment_variable).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn ensure_gcloud_is_installed() -> Result<()> {
    let is_installed = ProcessCommand::new("gcloud")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);

    if !is_installed {
        bail!("gcloud is not installed or not on PATH (brew install --cask google-cloud-sdk)");
    }

    Ok(())
}

fn wait_for_available_entitlement(
    request: &PamGrantRequest,
    timeout: Duration,
    interval: Duration,
) -> Result<String> {
    info!(
        "Waiting for entitlement in project {} (timeout {}s)...",
        request.project.cyan(),
        timeout.as_secs()
    );

    let started_at = Instant::now();

    loop {
        let available_entitlements = search_requestable_entitlements(request)?;
        if let Some(entitlement) =
            pick_entitlement(&available_entitlements, request.entitlement.as_deref())
        {
            return Ok(entitlement);
        }

        if started_at.elapsed() >= timeout {
            bail!(
                "Timed out after {}s: no entitlement became available",
                timeout.as_secs()
            );
        }

        thread::sleep(interval);
        info!("Still waiting ({}s)", started_at.elapsed().as_secs());
    }
}

fn search_requestable_entitlements(request: &PamGrantRequest) -> Result<Vec<String>> {
    let output = ProcessCommand::new("gcloud")
        .args([
            "pam",
            "entitlements",
            "search",
            "--caller-access-type=grant-requester",
            &format!("--location={}", request.location),
            &format!("--project={}", request.project),
            "--format=value(name.basename())",
        ])
        .output()
        .context("Failed to run gcloud pam entitlements search")?;

    if !output.status.success() {
        bail!(
            "gcloud pam entitlements search failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(parse_entitlement_ids(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn parse_entitlement_ids(gcloud_output: &str) -> Vec<String> {
    gcloud_output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect()
}

fn pick_entitlement(available: &[String], wanted: Option<&str>) -> Option<String> {
    match wanted {
        Some(wanted) => available.iter().find(|id| id.as_str() == wanted).cloned(),
        None => available.first().cloned(),
    }
}

fn start_grant(request: &PamGrantRequest, entitlement: &str) -> Result<()> {
    let status = ProcessCommand::new("gcloud")
        .args([
            "pam",
            "grants",
            "create",
            &format!("--entitlement={entitlement}"),
            &format!("--requested-duration={}", request.duration),
            &format!("--justification={}", request.justification),
            &format!("--location={}", request.location),
            &format!("--project={}", request.project),
        ])
        .status()
        .context("Failed to run gcloud pam grants create")?;

    if !status.success() {
        bail!("gcloud pam grants create failed");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_entitlement_ids_ignoring_blank_lines() {
        let parsed = parse_entitlement_ids("uat-admin\n\n  uat-viewer  \n");

        assert_eq!(parsed, ids(&["uat-admin", "uat-viewer"]));
    }

    #[test]
    fn picks_first_entitlement_when_none_requested() {
        let available = ids(&["uat-admin", "uat-viewer"]);

        assert_eq!(pick_entitlement(&available, None), Some("uat-admin".into()));
    }

    #[test]
    fn picks_requested_entitlement_only_when_available() {
        let available = ids(&["uat-admin", "uat-viewer"]);

        assert_eq!(
            pick_entitlement(&available, Some("uat-viewer")),
            Some("uat-viewer".into())
        );
        assert_eq!(pick_entitlement(&available, Some("prod-admin")), None);
    }

    #[test]
    fn flag_value_takes_precedence_and_blank_values_are_ignored() {
        assert_eq!(
            resolve_option(&Some(" from-flag ".into()), "KIT_PAM_TEST_UNSET_VARIABLE"),
            Some("from-flag".into())
        );
        assert_eq!(
            resolve_option(&Some("  ".into()), "KIT_PAM_TEST_UNSET_VARIABLE"),
            None
        );
    }
}
