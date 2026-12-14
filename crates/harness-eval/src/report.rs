//! Human-readable reports: `REPORT.md` for one run and for a comparison.
//!
//! Rendering is a pure function of the result types, so a report can always
//! be regenerated from `results.json`. The text states what the numbers do
//! and do not support; it never rounds a small sample into a claim.

use std::fmt::Write as _;

use crate::{
    Preference, ResultsComparison, Significance,
    results::{Outcome, ResultsSummary, SuiteResults, TaskResults},
    stats::{Distribution, percentile},
};

/// Longest failure detail shown in a table cell or list item.
const MAX_CELL_CHARS: usize = 160;
/// At most this many failing attempts are listed individually.
const MAX_LISTED_FAILURES: usize = 50;

/// Render the report for one run.
#[must_use]
pub fn render_report(results: &SuiteResults) -> String {
    let mut out = String::new();
    let summary = &results.summary;
    let _ = writeln!(out, "# Evaluation report: {} ({})\n", results.suite.name, results.subject);
    if let Some(note) = &results.note {
        let _ = writeln!(out, "> **Note:** {}\n", one_line(note, 1_000));
    }
    if !results.complete {
        let _ = writeln!(
            out,
            "> **Incomplete run.** It was cancelled before every attempt finished. Missing \
             attempts are absent from the numbers below, not counted as failures. Re-run into \
             the same directory to resume.\n"
        );
    }

    let _ = writeln!(out, "## Summary\n");
    let _ = writeln!(out, "| Metric | Value |\n| --- | --- |");
    let _ = writeln!(
        out,
        "| Tasks | {} ({} evaluated, {} skipped) |",
        summary.tasks, summary.tasks_evaluated, summary.tasks_skipped
    );
    let _ = writeln!(out, "| Attempts per task | {} |", results.attempts_per_task);
    let _ = writeln!(
        out,
        "| Attempts | {} ({} evaluated, {} passed) |",
        summary.attempts, summary.attempts_evaluated, summary.attempts_passed
    );
    let _ = writeln!(out, "| Pass rate | {} |", pass_rate_line(summary));
    let _ = writeln!(
        out,
        "| 95% confidence interval (Wilson) | {} |",
        summary.strict_pass_rate_interval_95.map_or_else(
            || "not available: no task was evaluated".to_owned(),
            |interval| format!("{} to {}", percent(interval.low), percent(interval.high)),
        )
    );
    if results.attempts_per_task > 1 {
        let _ = writeln!(
            out,
            "| Mean per-task pass rate | {} |",
            summary.pass_rate.map_or_else(|| "n/a".to_owned(), percent)
        );
        let _ = writeln!(
            out,
            "| Tasks passing at least once | {} of {} |",
            summary.tasks_passed_any, summary.tasks_evaluated
        );
    }
    out.push('\n');

    let _ = writeln!(out, "## Outcomes\n");
    let _ = writeln!(out, "| Outcome | Attempts | Meaning |\n| --- | ---: | --- |");
    for outcome in Outcome::ALL {
        let count = summary.outcomes.get(outcome.as_str()).copied().unwrap_or(0);
        let _ = writeln!(out, "| `{}` | {count} | {} |", outcome.as_str(), meaning(outcome));
    }
    out.push('\n');

    let _ = writeln!(out, "## Latency and cost\n");
    let _ = writeln!(
        out,
        "| Measure | n | min | p50 | p90 | p99 | max | mean | total |\n\
         | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    distribution_row(&mut out, "Agent wall time", summary.agent_latency_ms.as_ref(), seconds);
    distribution_row(&mut out, "Cost (USD)", summary.cost_usd.as_ref(), dollars);
    out.push('\n');
    let _ = writeln!(
        out,
        "Percentiles are nearest-rank: each is a value that was actually observed. Cost covers \
         the {} of {} agent runs that reported one; the rest are unknown, not free.\n",
        summary.attempts_with_cost,
        summary.agent_latency_ms.map_or(0, |distribution| distribution.count)
    );
    let _ = writeln!(
        out,
        "Tokens: {} input, {} output, {} cache read, {} cache write.\n",
        summary.tokens.input_tokens,
        summary.tokens.output_tokens,
        summary.tokens.cache_read_tokens,
        summary.tokens.cache_write_tokens
    );

    let _ = writeln!(out, "## Tasks\n");
    let _ = writeln!(
        out,
        "| Task | Category | Passed | Outcomes | Median agent time | First problem |\n\
         | --- | --- | ---: | --- | ---: | --- |"
    );
    for task in &results.tasks {
        task_row(&mut out, task);
    }
    out.push('\n');

    let failures: Vec<_> = results
        .tasks
        .iter()
        .flat_map(|task| &task.attempts)
        .filter(|attempt| !attempt.passed() && attempt.outcome != Outcome::Skipped)
        .collect();
    if !failures.is_empty() {
        let _ = writeln!(out, "## Attempts that did not pass\n");
        for attempt in failures.iter().take(MAX_LISTED_FAILURES) {
            let _ = writeln!(
                out,
                "- `{}` attempt {}: `{}`: {}",
                attempt.task_id,
                attempt.attempt,
                attempt.outcome.as_str(),
                one_line(&attempt.detail, 400)
            );
        }
        if failures.len() > MAX_LISTED_FAILURES {
            let _ = writeln!(
                out,
                "- ... and {} more; see `results.json`.",
                failures.len() - MAX_LISTED_FAILURES
            );
        }
        out.push('\n');
    }
    let skipped: Vec<_> = results
        .tasks
        .iter()
        .flat_map(|task| &task.attempts)
        .filter(|attempt| attempt.outcome == Outcome::Skipped && attempt.attempt == 1)
        .collect();
    if !skipped.is_empty() {
        let _ = writeln!(out, "## Skipped tasks\n");
        for attempt in skipped {
            let _ = writeln!(out, "- `{}`: {}", attempt.task_id, one_line(&attempt.detail, 400));
        }
        out.push('\n');
    }

    let _ = writeln!(out, "## How to read this report\n");
    let _ = writeln!(
        out,
        "- The pass rate counts a task as passed only when every one of its attempts passed. \
         The confidence interval treats tasks as the independent trials; attempts of the same \
         task are not independent and are not counted separately.\n\
         - Skipped tasks (a required program was missing) are excluded from every rate.\n\
         - `infrastructure_error` attempts count against the pass rate but say nothing about \
         the agent; fix the environment and resume the run.\n\
         - A wide interval means the suite is too small to distinguish this result from a \
         noticeably better or worse one. Do not compare two runs by their pass rates alone; \
         use the paired comparison.\n\
         - Per-attempt evidence (final diff, response, verifier output) is under \
         `tasks/<task>/attempt-<n>/`."
    );
    out
}

/// Render the report for a paired comparison of two runs.
#[must_use]
pub fn render_comparison(comparison: &ResultsComparison) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Comparison: {} (baseline) vs {} (candidate) on {}\n",
        comparison.baseline_subject, comparison.candidate_subject, comparison.suite.name
    );
    let _ = writeln!(out, "## Verdict\n");
    let _ = writeln!(out, "{}\n", comparison.conclusion);

    let _ = writeln!(out, "## Paired outcomes\n");
    let _ = writeln!(out, "| | Count |\n| --- | ---: |");
    let summary = &comparison.summary;
    let _ = writeln!(out, "| Tasks compared | {} |", summary.total);
    let _ =
        writeln!(out, "| Candidate passed, baseline failed | {} |", summary.candidate_preferred);
    let _ = writeln!(out, "| Baseline passed, candidate failed | {} |", summary.baseline_preferred);
    let _ = writeln!(out, "| Same outcome on both | {} |", summary.ties);
    let _ = writeln!(
        out,
        "| Not comparable (skipped or not evaluated on a side) | {} |",
        summary.inconclusive
    );
    let _ = writeln!(
        out,
        "| Tasks present on only one side (ignored) | {} |",
        comparison.unpaired_tasks.len()
    );
    out.push('\n');
    let _ = writeln!(
        out,
        "Pass rate over the {} comparable tasks: baseline {}, candidate {}.\n",
        comparison.comparable_tasks,
        comparison.baseline_pass_rate.map_or_else(|| "n/a".to_owned(), percent),
        comparison.candidate_pass_rate.map_or_else(|| "n/a".to_owned(), percent),
    );
    let _ = writeln!(
        out,
        "Exact McNemar test (two-sided) on the {} discordant task(s): {}.\n",
        comparison.discordant_pairs,
        match (comparison.significance, comparison.p_value) {
            (Significance::InsufficientData, _) => format!(
                "not interpreted; fewer than {} discordant pairs cannot reach p < {}",
                crate::stats::MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE,
                comparison.alpha
            ),
            (_, Some(p)) => format!("p = {p:.4}"),
            (_, None) => "no p-value".to_owned(),
        }
    );

    let changed: Vec<_> =
        comparison.cases.iter().filter(|case| case.preference != Preference::Tie).collect();
    if !changed.is_empty() {
        let _ = writeln!(out, "## Tasks that differ\n");
        let _ = writeln!(
            out,
            "| Task | Baseline passed | Candidate passed | Better side |\n| --- | ---: | ---: | --- |"
        );
        for case in changed {
            let side = |fraction: Option<f64>, attempts: usize| {
                fraction.map_or_else(
                    || "not evaluated".to_owned(),
                    |fraction| format!("{} of {attempts} attempts", percent(fraction)),
                )
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                case.task_id,
                side(case.baseline_pass_fraction, case.baseline_attempts),
                side(case.candidate_pass_fraction, case.candidate_attempts),
                match case.preference {
                    Preference::Baseline => "baseline",
                    Preference::Candidate => "candidate",
                    Preference::Tie => "tie",
                    Preference::Inconclusive => "not comparable",
                }
            );
        }
        out.push('\n');
    }

    let _ = writeln!(out, "## Cost and latency\n");
    let _ = writeln!(out, "| Measure | Baseline | Candidate |\n| --- | ---: | ---: |");
    let _ = writeln!(
        out,
        "| Median agent wall time | {} | {} |",
        comparison.baseline_median_agent_ms.map_or_else(|| "n/a".to_owned(), seconds),
        comparison.candidate_median_agent_ms.map_or_else(|| "n/a".to_owned(), seconds)
    );
    let _ = writeln!(
        out,
        "| Total reported cost (USD) | {} | {} |",
        comparison.baseline_total_cost_usd.map_or_else(|| "n/a".to_owned(), dollars),
        comparison.candidate_total_cost_usd.map_or_else(|| "n/a".to_owned(), dollars)
    );
    out.push('\n');
    let _ = writeln!(
        out,
        "Cost and latency are descriptive only: they are not tested for significance, and a \
         cost of n/a means no attempt reported one."
    );
    out
}

fn pass_rate_line(summary: &ResultsSummary) -> String {
    summary.strict_pass_rate.map_or_else(
        || "not available: no task was evaluated".to_owned(),
        |rate| {
            format!(
                "{} ({} of {} evaluated tasks passed every attempt)",
                percent(rate),
                summary.tasks_passed_all,
                summary.tasks_evaluated
            )
        },
    )
}

const fn meaning(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Passed => "the verifier passed",
        Outcome::VerifierFailed => "the agent finished; the verifier did not pass",
        Outcome::ProtectedFileViolation => "the agent changed files it must not change",
        Outcome::Timeout => "the agent did not finish before the deadline",
        Outcome::AgentError => "the agent could not run or reported an error",
        Outcome::InfrastructureError => "workspace or verifier failure; not the agent's doing",
        Outcome::Skipped => "a required program is missing; excluded from rates",
    }
}

fn distribution_row(
    out: &mut String,
    label: &str,
    distribution: Option<&Distribution>,
    format: fn(f64) -> String,
) {
    match distribution {
        Some(d) => {
            let _ = writeln!(
                out,
                "| {label} | {} | {} | {} | {} | {} | {} | {} | {} |",
                d.count,
                format(d.min),
                format(d.p50),
                format(d.p90),
                format(d.p99),
                format(d.max),
                format(d.mean),
                format(d.total)
            );
        }
        None => {
            let _ = writeln!(out, "| {label} | 0 | n/a | n/a | n/a | n/a | n/a | n/a | n/a |");
        }
    }
}

fn task_row(out: &mut String, task: &TaskResults) {
    let mut counts: Vec<(Outcome, usize)> = Vec::new();
    for attempt in &task.attempts {
        match counts.iter_mut().find(|(outcome, _)| *outcome == attempt.outcome) {
            Some((_, count)) => *count += 1,
            None => counts.push((attempt.outcome, 1)),
        }
    }
    counts.sort();
    let outcomes = counts
        .iter()
        .map(|(outcome, count)| format!("{} x{count}", outcome.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let latencies: Vec<f64> = task
        .attempts
        .iter()
        .filter(|attempt| attempt.agent.is_some())
        .map(|attempt| attempt.timings.agent_ms as f64)
        .collect();
    let problem = task
        .attempts
        .iter()
        .find(|attempt| !attempt.passed())
        .map_or_else(String::new, |attempt| one_line(&attempt.detail, MAX_CELL_CHARS));
    let _ = writeln!(
        out,
        "| `{}` | {} | {}/{} | {outcomes} | {} | {problem} |",
        task.task_id,
        one_line(&task.category, 40),
        task.passed_count(),
        task.evaluated_count(),
        percentile(&latencies, 50.0).map_or_else(|| "n/a".to_owned(), seconds),
    );
}

fn percent(fraction: f64) -> String {
    format!("{:.1}%", fraction * 100.0)
}

fn seconds(milliseconds: f64) -> String {
    format!("{:.2} s", milliseconds / 1000.0)
}

fn dollars(amount: f64) -> String {
    format!("${amount:.4}")
}

/// Collapse text to one bounded line that cannot break a Markdown table.
fn one_line(text: &str, max_chars: usize) -> String {
    let mut line = String::new();
    for (count, character) in
        text.split_whitespace().collect::<Vec<_>>().join(" ").chars().enumerate()
    {
        if count == max_chars {
            line.push('…');
            break;
        }
        match character {
            '|' => line.push_str("\\|"),
            '`' => line.push('\''),
            other => line.push(other),
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compare_results,
        results::{
            Outcome::{
                AgentError, Passed, ProtectedFileViolation, Skipped, Timeout, VerifierFailed,
            },
            tests::{results, task},
        },
    };

    #[test]
    fn report_states_rates_intervals_outcomes_and_caveats() {
        let mut results = results(
            "candidate",
            vec![
                task("alpha", &[Passed]),
                task("beta", &[VerifierFailed]),
                task("gamma", &[Skipped]),
                task("delta", &[Timeout]),
                task("epsilon", &[ProtectedFileViolation]),
            ],
        );
        results.note = Some("Passing means a patch was produced.".into());
        results.tasks[1].attempts[0].detail = "command check: exited | with\nstatus 1".into();
        let report = render_report(&results);
        assert!(report.starts_with("# Evaluation report: unit (candidate)"));
        assert!(report.contains("> **Note:** Passing means a patch was produced."));
        assert!(report.contains("| Tasks | 5 (4 evaluated, 1 skipped) |"));
        assert!(
            report.contains("| Pass rate | 25.0% (1 of 4 evaluated tasks passed every attempt) |")
        );
        assert!(report.contains("| 95% confidence interval (Wilson) | 4.6% to 69.9% |"));
        assert!(report.contains("| `protected_file_violation` | 1 |"));
        assert!(report.contains("| `timeout` | 1 |"));
        assert!(report.contains("| `skipped` | 1 |"));
        assert!(report.contains("| Agent wall time | 4 | 1.00 s |"));
        assert!(report.contains("| Cost (USD) | 4 | $0.5000 |"));
        assert!(report.contains("command check: exited \\| with status 1"), "{report}");
        assert!(report.contains("## Skipped tasks"));
        assert!(report.contains("- `beta` attempt 1: `verifier_failed`"));
        assert!(!report.contains("Incomplete run"));
        assert!(!report.contains("Mean per-task pass rate"), "only shown with several attempts");
    }

    #[test]
    fn report_handles_empty_incomplete_and_multi_attempt_runs() {
        let mut nothing = results("candidate", vec![task("alpha", &[Skipped])]);
        nothing.complete = false;
        let report = render_report(&nothing);
        assert!(report.contains("**Incomplete run.**"));
        assert!(report.contains("| Pass rate | not available: no task was evaluated |"));
        assert!(report.contains("| Agent wall time | 0 | n/a |"));
        assert!(!report.contains("## Attempts that did not pass"));

        let multi = results(
            "candidate",
            vec![task("alpha", &[Passed, Passed]), task("beta", &[Passed, AgentError])],
        );
        let report = render_report(&multi);
        assert!(report.contains("| Mean per-task pass rate | 75.0% |"));
        assert!(report.contains("| Tasks passing at least once | 2 of 2 |"));
        assert!(report.contains("| `beta` | unit | 1/2 | passed x1, agent_error x1 |"));
    }

    #[test]
    fn long_failure_lists_are_bounded() {
        let tasks = (0..60).map(|index| task(&format!("t{index:02}"), &[VerifierFailed])).collect();
        let report = render_report(&results("candidate", tasks));
        assert!(report.contains("- ... and 10 more; see `results.json`."));
    }

    #[test]
    fn comparison_report_refuses_to_conclude_from_few_tasks() {
        let baseline =
            results("baseline", vec![task("a", &[VerifierFailed]), task("b", &[Passed])]);
        let candidate = results("candidate", vec![task("a", &[Passed]), task("b", &[Passed])]);
        let comparison = compare_results(&baseline, &candidate).unwrap();
        let report = render_comparison(&comparison);
        assert!(report.starts_with("# Comparison: baseline (baseline) vs candidate (candidate)"));
        assert!(report.contains("| Candidate passed, baseline failed | 1 |"));
        assert!(report.contains("not interpreted; fewer than 6 discordant pairs"));
        assert!(report.contains("No conclusion"), "{report}");
        assert!(report.contains("| `a` | 0.0% of 1 attempts | 100.0% of 1 attempts | candidate |"));
        assert!(report.contains("baseline 50.0%, candidate 100.0%"));
    }
}
