//! `harness eval`: run task suites against this binary and report results.

use std::{process::ExitCode, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use harness_eval::{
    AgentFactory, AttemptProgress, KeepWorkspaces, Outcome, ProcessAgent, RunConfig, Suite,
    compare_runs, rewrite_report, run_suite,
};

use crate::cli::EvalCommand;

pub async fn run(command: EvalCommand) -> Result<ExitCode> {
    match command {
        EvalCommand::Report { run } => {
            let report = rewrite_report(&run).await.map_err(|error| anyhow!(error))?;
            println!("{}", report.display());
            Ok(ExitCode::SUCCESS)
        }
        EvalCommand::Compare { baseline, candidate, out, alpha } => {
            let output = compare_runs(&baseline, &candidate, &out, alpha)
                .await
                .map_err(|error| anyhow!(error))?;
            println!("{}", output.report_path.display());
            Ok(ExitCode::SUCCESS)
        }
        EvalCommand::Run {
            suite,
            out,
            subject,
            attempts,
            parallel,
            tasks,
            timeout,
            keep_failed,
            reference,
            model,
            provider,
        } => {
            let suite = Suite::load(&suite)
                .map_err(|error| anyhow!(error))
                .with_context(|| format!("load suite {}", suite.display()))?;
            // Each attempt runs this same binary in its own process, so an
            // attempt cannot disturb another or the evaluator.
            let binary = std::env::current_exe().context("locate the harness binary")?;
            let binary = binary.to_string_lossy().into_owned();
            let agent = if reference {
                ProcessAgent::harness_reference(binary)
            } else {
                let mut flags = Vec::new();
                if let Some(model) = &model {
                    flags.extend(["--model", model.as_str()]);
                }
                if let Some(provider) = &provider {
                    flags.extend(["--provider", provider.as_str()]);
                }
                ProcessAgent::harness(binary, &flags)
            };
            let factory: Arc<dyn AgentFactory> = Arc::new(agent);

            let mut config = RunConfig::new(&out, subject);
            config.attempts = attempts;
            config.parallelism = parallel;
            config.tasks = (!tasks.is_empty()).then_some(tasks);
            config.timeout = timeout.map(Duration::from_secs);
            if keep_failed {
                config.keep_workspaces = KeepWorkspaces::OnFailure;
            }
            config.progress = Some(Arc::new(|progress: &AttemptProgress<'_>| {
                let result = progress.result;
                eprintln!(
                    "[{}/{}] {} #{} {}{}",
                    progress.finished,
                    progress.total,
                    result.task_id,
                    result.attempt,
                    outcome_label(result.outcome),
                    if progress.resumed { " (from an earlier run)" } else { "" },
                );
            }));
            let cancellation = config.cancellation.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    cancellation.cancel();
                }
            });

            let output =
                run_suite(&suite, factory, config).await.map_err(|error| anyhow!(error))?;
            let summary = &output.results.summary;
            eprintln!(
                "{} of {} evaluated task(s) passed every attempt ({} skipped); {} attempt(s) run, \
                 {} reused",
                summary.tasks_passed_all,
                summary.tasks_evaluated,
                summary.tasks_skipped,
                output.executed,
                output.resumed,
            );
            println!("{}", output.report_path.display());
            let all_passed = output.results.complete
                && summary.tasks_evaluated > 0
                && summary.tasks_passed_all == summary.tasks_evaluated;
            Ok(if all_passed { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
    }
}

fn outcome_label(outcome: Outcome) -> String {
    serde_json::to_value(outcome)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{outcome:?}"))
}
