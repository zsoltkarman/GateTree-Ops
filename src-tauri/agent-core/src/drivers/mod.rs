pub(crate) mod container;
mod cx;
pub(crate) mod cx_update;
mod jira;
pub(crate) mod jira_update;
mod olam;
#[cfg(test)]
pub(crate) use olam::tests::serve_authentication as serve_olam_authentication;
mod report;
pub(crate) mod thanos;
pub(crate) mod thanos_version;

use crate::{AgentCredential, AgentJobStatus};

pub enum DriverOutcome {
    Completed(String),
    AwaitingApproval(String),
    Warning(String),
}

pub fn execute(
    process_definition: &str,
    plan_definition: &str,
    job: &AgentJobStatus,
    credentials: &[AgentCredential],
    on_started: &dyn Fn(&str, i64),
    on_output: &dyn Fn(&str),
    is_cancelled: &dyn Fn() -> bool,
) -> Result<DriverOutcome, String> {
    match (job.driver.as_str(), job.action.as_str()) {
        ("thanos", "query") => thanos::execute(
            process_definition,
            job,
            credentials,
            on_output,
            is_cancelled,
        )
        .map(DriverOutcome::Completed),
        ("jira", "validate") => {
            jira::validate(process_definition, job, credentials).map(DriverOutcome::Completed)
        }
        ("cx", "validate") => {
            cx::validate(process_definition, job, credentials).map(DriverOutcome::Completed)
        }
        ("jira" | "cx", "update") => {
            Err("Update requires Plan report context and durable checkpoints.".into())
        }
        ("container", "deploy" | "validate_deploy" | "validate_deployment") => container::execute(
            process_definition,
            plan_definition,
            job,
            credentials,
            on_started,
            on_output,
            is_cancelled,
        ),
        ("olam", "validate") => {
            olam::validate_endpoint(process_definition, credentials).map(DriverOutcome::Completed)
        }
        ("olam", "validate_deployment" | "deploy" | "validate_deploy") => olam::execute(
            process_definition,
            plan_definition,
            job,
            credentials,
            on_started,
            on_output,
        ),
        _ => Err(format!(
            "Action {}/{} is not implemented. No external operation was performed.",
            job.driver, job.action
        )),
    }
}
