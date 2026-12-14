//! Bounded, deterministic execution of directed acyclic task graphs.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    sync::Arc,
};

use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// A task identifier. Identifiers are unique within a scheduler run.
pub type TaskId = String;

/// A monotonically increasing identifier for an attempt within a scheduler run.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AttemptId(u64);

impl AttemptId {
    /// Returns the numeric attempt identifier.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Bounds applied while validating and executing a task graph.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulerLimits {
    /// Maximum number of tasks on any dependency path. Root tasks have depth one.
    pub max_depth: usize,
    /// Maximum number of direct dependents of any task.
    pub max_fan_out: usize,
    /// Maximum number of attempts executing at once.
    pub max_concurrency: usize,
}

impl Default for SchedulerLimits {
    fn default() -> Self {
        Self { max_depth: 64, max_fan_out: 64, max_concurrency: 4 }
    }
}

/// Determines whether an exhausted task failure stops the whole graph.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FailurePolicy {
    /// Cancel all running and pending work after the first exhausted failure.
    #[default]
    FailFast,
    /// Skip dependents of failed tasks while continuing independent work.
    Continue,
}

/// A validated task and its position in a graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSpec {
    id: TaskId,
    dependencies: BTreeSet<TaskId>,
    max_attempts: usize,
}

impl TaskSpec {
    /// Creates a task with no dependencies and one allowed attempt.
    #[must_use]
    pub fn new(id: impl Into<TaskId>) -> Self {
        Self { id: id.into(), dependencies: BTreeSet::new(), max_attempts: 1 }
    }

    /// Replaces the task's dependencies. Duplicate dependencies are ignored.
    #[must_use]
    pub fn with_dependencies<I, S>(mut self, dependencies: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<TaskId>,
    {
        self.dependencies = dependencies.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the total number of attempts allowed for this task.
    ///
    /// A value of zero is rejected during graph validation.
    #[must_use]
    pub fn with_max_attempts(mut self, max_attempts: usize) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Returns the task identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the task's dependencies in deterministic order.
    #[must_use]
    pub fn dependencies(&self) -> &BTreeSet<TaskId> {
        &self.dependencies
    }
}

/// Context supplied to each task attempt.
#[derive(Clone, Debug)]
pub struct TaskContext {
    /// The task being executed.
    pub task_id: TaskId,
    /// The unique identifier of this attempt.
    pub attempt_id: AttemptId,
    /// Cancelled when the caller cancels the run or fail-fast stops the graph.
    pub cancellation: CancellationToken,
}

/// An execution failure, including failures outside the task's own error type.
#[derive(Debug, Eq, PartialEq)]
pub enum TaskFailure<E> {
    /// The task returned an error.
    Execution(E),
    /// The spawned task panicked or could not be joined.
    Join(String),
}

/// The terminal state of a task.
#[derive(Debug, Eq, PartialEq)]
pub enum TaskOutcome<T, E> {
    /// The task completed successfully.
    Succeeded { attempt_id: AttemptId, output: T },
    /// The task exhausted its attempts.
    Failed { attempt_id: AttemptId, error: TaskFailure<E> },
    /// The task was cancelled before producing a terminal result.
    Cancelled { attempt_id: Option<AttemptId> },
    /// The task was not run because a dependency did not succeed.
    Skipped { dependency: TaskId },
}

/// The terminal outcomes for every task in a run.
#[derive(Debug)]
pub struct SchedulerReport<T, E> {
    /// Outcomes keyed by task identifier.
    pub outcomes: BTreeMap<TaskId, TaskOutcome<T, E>>,
    /// Whether the caller's cancellation token stopped the run.
    pub cancelled: bool,
}

impl<T, E> SchedulerReport<T, E> {
    /// Returns the outcome for a task.
    #[must_use]
    pub fn outcome(&self, task_id: &str) -> Option<&TaskOutcome<T, E>> {
        self.outcomes.get(task_id)
    }

    /// Consumes the report and returns its outcomes.
    #[must_use]
    pub fn into_outcomes(self) -> BTreeMap<TaskId, TaskOutcome<T, E>> {
        self.outcomes
    }
}

/// A graph validation error. No tasks are started when validation fails.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum GraphError {
    #[error("task identifiers cannot be empty")]
    EmptyTaskId,
    #[error("duplicate task identifier: {0}")]
    DuplicateTask(TaskId),
    #[error("task {task} has zero allowed attempts")]
    ZeroAttempts { task: TaskId },
    #[error("task {task} depends on unknown task {dependency}")]
    UnknownDependency { task: TaskId, dependency: TaskId },
    #[error("dependency cycle detected among tasks: {tasks:?}")]
    Cycle { tasks: Vec<TaskId> },
    #[error("task {task} has depth {depth}, exceeding the limit of {max_depth}")]
    DepthExceeded { task: TaskId, depth: usize, max_depth: usize },
    #[error("task {task} has fan-out {fan_out}, exceeding the limit of {max_fan_out}")]
    FanOutExceeded { task: TaskId, fan_out: usize, max_fan_out: usize },
    #[error("max_concurrency must be greater than zero")]
    ZeroConcurrency,
}

/// Executes validated task graphs with bounded concurrency.
#[derive(Clone, Copy, Debug, Default)]
pub struct TaskScheduler {
    limits: SchedulerLimits,
    failure_policy: FailurePolicy,
}

impl TaskScheduler {
    /// Creates a scheduler with the supplied limits and failure policy.
    #[must_use]
    pub fn new(limits: SchedulerLimits, failure_policy: FailurePolicy) -> Self {
        Self { limits, failure_policy }
    }

    /// Runs a graph to a terminal report or rejects it before starting any task.
    ///
    /// Ready tasks are started in lexicographic task-ID order. Retries use new attempt IDs,
    /// and completions are accepted only from the task's currently active attempt. Dropping
    /// this future cancels all spawned attempts through their cancellation tokens.
    pub async fn run<F, Fut, T, E>(
        &self,
        tasks: Vec<TaskSpec>,
        execute: F,
        cancellation: CancellationToken,
    ) -> Result<SchedulerReport<T, E>, GraphError>
    where
        F: Fn(TaskContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        let graph = Graph::validate(tasks, self.limits)?;
        let task_count = graph.nodes.len();
        let mut outcomes = BTreeMap::new();
        let mut ready: BTreeSet<TaskId> = graph
            .nodes
            .iter()
            .filter(|(_, node)| node.dependencies.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        let mut remaining: BTreeMap<TaskId, usize> =
            graph.nodes.iter().map(|(id, node)| (id.clone(), node.dependencies.len())).collect();
        let mut attempts = BTreeMap::new();
        let mut active = BTreeMap::new();
        let mut running = HashMap::new();
        let mut joins = JoinSet::new();
        let execute = Arc::new(execute);
        let run_cancellation = cancellation.child_token();
        let _cancel_on_drop = CancelOnDrop(run_cancellation.clone());
        let mut next_attempt_id = 1;
        let mut stop = cancellation.is_cancelled().then_some(Stop::External);
        if stop.is_some() {
            run_cancellation.cancel();
        }

        while outcomes.len() < task_count {
            if stop.is_none() && cancellation.is_cancelled() {
                stop = Some(Stop::External);
                run_cancellation.cancel();
            }

            while stop.is_none() && joins.len() < self.limits.max_concurrency && !ready.is_empty() {
                let task_id = ready.pop_first().expect("ready set was checked as non-empty");
                let attempt_id = AttemptId(next_attempt_id);
                next_attempt_id += 1;
                *attempts.entry(task_id.clone()).or_insert(0) += 1;
                active.insert(task_id.clone(), attempt_id);
                let context = TaskContext {
                    task_id: task_id.clone(),
                    attempt_id,
                    cancellation: run_cancellation.child_token(),
                };
                let attempt_cancellation = context.cancellation.clone();
                let execute = Arc::clone(&execute);
                let handle = joins.spawn(async move {
                    tokio::select! {
                        biased;
                        () = attempt_cancellation.cancelled() => AttemptResult::Cancelled,
                        result = execute(context) => match result {
                            Ok(output) => AttemptResult::Succeeded(output),
                            Err(error) => AttemptResult::Failed(TaskFailure::Execution(error)),
                        },
                    }
                });
                running.insert(handle.id(), Attempt { task_id, attempt_id });
            }

            if joins.is_empty() {
                if stop.is_some() {
                    for task_id in graph.nodes.keys() {
                        if !outcomes.contains_key(task_id) {
                            outcomes.insert(
                                task_id.clone(),
                                TaskOutcome::Cancelled { attempt_id: active.get(task_id).copied() },
                            );
                        }
                    }
                    break;
                }

                // Dispatch fills every available slot, and validation guarantees that a DAG
                // without running attempts still has a ready task unless it is terminal.
                unreachable!("non-terminal graph has neither running nor ready tasks");
            }

            let joined = tokio::select! {
                biased;
                () = cancellation.cancelled(), if stop.is_none() => {
                    stop = Some(Stop::External);
                    run_cancellation.cancel();
                    continue;
                }
                joined = joins.join_next_with_id() => joined,
            };
            let Some(joined) = joined else { continue };
            let (attempt, result) = match joined {
                Ok((join_id, result)) => {
                    let attempt = running.remove(&join_id).expect("join metadata must exist");
                    (attempt, result)
                }
                Err(error) => {
                    let attempt = running.remove(&error.id()).expect("join metadata must exist");
                    (attempt, AttemptResult::Failed(TaskFailure::Join(error.to_string())))
                }
            };

            if !take_current_attempt(&mut active, &attempt) {
                warn!(
                    task = %attempt.task_id,
                    attempt = attempt.attempt_id.get(),
                    "ignoring stale task attempt result"
                );
                continue;
            }

            match result {
                AttemptResult::Succeeded(output) => {
                    outcomes.insert(
                        attempt.task_id.clone(),
                        TaskOutcome::Succeeded { attempt_id: attempt.attempt_id, output },
                    );
                    for dependent in &graph.nodes[&attempt.task_id].dependents {
                        let count = remaining.get_mut(dependent).expect("dependent must exist");
                        *count -= 1;
                        if *count == 0 {
                            ready.insert(dependent.clone());
                        }
                    }
                }
                AttemptResult::Failed(error) => {
                    let attempts_made = attempts[&attempt.task_id];
                    if attempts_made < graph.nodes[&attempt.task_id].max_attempts {
                        ready.insert(attempt.task_id);
                        continue;
                    }
                    outcomes.insert(
                        attempt.task_id.clone(),
                        TaskOutcome::Failed { attempt_id: attempt.attempt_id, error },
                    );
                    match self.failure_policy {
                        FailurePolicy::FailFast => {
                            stop = Some(Stop::Failure);
                            run_cancellation.cancel();
                        }
                        FailurePolicy::Continue => {
                            skip_dependents(&graph, attempt.task_id, &mut ready, &mut outcomes)
                        }
                    }
                }
                AttemptResult::Cancelled => {
                    outcomes.insert(
                        attempt.task_id,
                        TaskOutcome::Cancelled { attempt_id: Some(attempt.attempt_id) },
                    );
                }
            }
        }

        joins.shutdown().await;
        Ok(SchedulerReport { outcomes, cancelled: stop == Some(Stop::External) })
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stop {
    External,
    Failure,
}

#[derive(Debug)]
struct Node {
    dependencies: BTreeSet<TaskId>,
    dependents: BTreeSet<TaskId>,
    max_attempts: usize,
}

#[derive(Debug)]
struct Graph {
    nodes: BTreeMap<TaskId, Node>,
}

impl Graph {
    fn validate(tasks: Vec<TaskSpec>, limits: SchedulerLimits) -> Result<Self, GraphError> {
        if limits.max_concurrency == 0 {
            return Err(GraphError::ZeroConcurrency);
        }

        let mut nodes = BTreeMap::new();
        for task in tasks {
            if task.id.is_empty() {
                return Err(GraphError::EmptyTaskId);
            }
            if task.max_attempts == 0 {
                return Err(GraphError::ZeroAttempts { task: task.id });
            }
            let node = Node {
                dependencies: task.dependencies,
                dependents: BTreeSet::new(),
                max_attempts: task.max_attempts,
            };
            if nodes.insert(task.id.clone(), node).is_some() {
                return Err(GraphError::DuplicateTask(task.id));
            }
        }

        for (task, node) in &nodes {
            for dependency in &node.dependencies {
                if !nodes.contains_key(dependency) {
                    return Err(GraphError::UnknownDependency {
                        task: task.clone(),
                        dependency: dependency.clone(),
                    });
                }
            }
        }

        let edges: Vec<(TaskId, TaskId)> = nodes
            .iter()
            .flat_map(|(task, node)| {
                node.dependencies.iter().map(|dependency| (dependency.clone(), task.clone()))
            })
            .collect();
        for (dependency, task) in edges {
            nodes
                .get_mut(&dependency)
                .expect("dependencies were validated")
                .dependents
                .insert(task);
        }
        for (task, node) in &nodes {
            if node.dependents.len() > limits.max_fan_out {
                return Err(GraphError::FanOutExceeded {
                    task: task.clone(),
                    fan_out: node.dependents.len(),
                    max_fan_out: limits.max_fan_out,
                });
            }
        }

        let mut indegree: BTreeMap<TaskId, usize> =
            nodes.iter().map(|(id, node)| (id.clone(), node.dependencies.len())).collect();
        let mut depths: BTreeMap<TaskId, usize> =
            nodes.keys().cloned().zip(std::iter::repeat_n(1, nodes.len())).collect();
        let mut ready: BTreeSet<TaskId> =
            indegree.iter().filter(|(_, count)| **count == 0).map(|(id, _)| id.clone()).collect();
        let mut visited = 0;
        while let Some(task) = ready.pop_first() {
            visited += 1;
            for dependent in &nodes[&task].dependents {
                depths.insert(dependent.clone(), depths[dependent].max(depths[&task] + 1));
                let count = indegree.get_mut(dependent).expect("dependent must exist");
                *count -= 1;
                if *count == 0 {
                    ready.insert(dependent.clone());
                }
            }
        }
        if visited != nodes.len() {
            return Err(GraphError::Cycle {
                tasks: indegree
                    .into_iter()
                    .filter(|(_, count)| *count > 0)
                    .map(|(id, _)| id)
                    .collect(),
            });
        }

        let mut deepest: Option<(&TaskId, usize)> = None;
        for (task, depth) in &depths {
            if deepest.is_none_or(|(_, current)| *depth > current) {
                deepest = Some((task, *depth));
            }
        }
        if let Some((task, depth)) = deepest
            && depth > limits.max_depth
        {
            return Err(GraphError::DepthExceeded {
                task: task.clone(),
                depth,
                max_depth: limits.max_depth,
            });
        }

        Ok(Self { nodes })
    }
}

#[derive(Debug)]
struct Attempt {
    task_id: TaskId,
    attempt_id: AttemptId,
}

#[derive(Debug)]
enum AttemptResult<T, E> {
    Succeeded(T),
    Failed(TaskFailure<E>),
    Cancelled,
}

fn take_current_attempt(active: &mut BTreeMap<TaskId, AttemptId>, attempt: &Attempt) -> bool {
    if active.get(&attempt.task_id) != Some(&attempt.attempt_id) {
        return false;
    }
    active.remove(&attempt.task_id);
    true
}

fn skip_dependents<T, E>(
    graph: &Graph,
    failed: TaskId,
    ready: &mut BTreeSet<TaskId>,
    outcomes: &mut BTreeMap<TaskId, TaskOutcome<T, E>>,
) {
    let mut blocked = BTreeSet::from([failed]);
    let mut visited = BTreeSet::new();
    while let Some(dependency) = blocked.pop_first() {
        if !visited.insert(dependency.clone()) {
            continue;
        }
        for dependent in &graph.nodes[&dependency].dependents {
            if outcomes.contains_key(dependent) {
                continue;
            }
            ready.remove(dependent);
            outcomes
                .insert(dependent.clone(), TaskOutcome::Skipped { dependency: dependency.clone() });
            blocked.insert(dependent.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tokio::sync::Notify;

    use super::*;

    fn limits(max_depth: usize, max_fan_out: usize) -> SchedulerLimits {
        SchedulerLimits { max_depth, max_fan_out, max_concurrency: 1 }
    }

    #[test]
    fn rejects_cycles_and_unknown_dependencies() {
        let cycle = Graph::validate(
            vec![
                TaskSpec::new("a").with_dependencies(["b"]),
                TaskSpec::new("b").with_dependencies(["a"]),
            ],
            SchedulerLimits::default(),
        )
        .unwrap_err();
        assert_eq!(cycle, GraphError::Cycle { tasks: vec!["a".into(), "b".into()] });

        let missing = Graph::validate(
            vec![TaskSpec::new("a").with_dependencies(["missing"])],
            SchedulerLimits::default(),
        )
        .unwrap_err();
        assert_eq!(
            missing,
            GraphError::UnknownDependency { task: "a".into(), dependency: "missing".into() }
        );
    }

    #[test]
    fn enforces_depth_and_direct_fan_out_limits() {
        let depth = Graph::validate(
            vec![
                TaskSpec::new("c").with_dependencies(["b"]),
                TaskSpec::new("a"),
                TaskSpec::new("b").with_dependencies(["a"]),
            ],
            limits(2, 10),
        )
        .unwrap_err();
        assert_eq!(depth, GraphError::DepthExceeded { task: "c".into(), depth: 3, max_depth: 2 });

        let fan_out = Graph::validate(
            vec![
                TaskSpec::new("root"),
                TaskSpec::new("b").with_dependencies(["root"]),
                TaskSpec::new("a").with_dependencies(["root"]),
            ],
            limits(10, 1),
        )
        .unwrap_err();
        assert_eq!(
            fan_out,
            GraphError::FanOutExceeded { task: "root".into(), fan_out: 2, max_fan_out: 1 }
        );
    }

    #[tokio::test]
    async fn starts_ready_tasks_in_deterministic_dependency_order() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&started);
        let scheduler = TaskScheduler::new(
            SchedulerLimits { max_concurrency: 1, ..SchedulerLimits::default() },
            FailurePolicy::FailFast,
        );
        let report = scheduler
            .run(
                vec![
                    TaskSpec::new("c"),
                    TaskSpec::new("done").with_dependencies(["c", "a", "b"]),
                    TaskSpec::new("b"),
                    TaskSpec::new("a"),
                ],
                move |context| {
                    let observed = Arc::clone(&observed);
                    async move {
                        observed.lock().unwrap().push(context.task_id.clone());
                        Ok::<_, &'static str>(context.task_id)
                    }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(*started.lock().unwrap(), ["a", "b", "c", "done"]);
        assert_eq!(report.outcomes.len(), 4);
    }

    #[tokio::test]
    async fn enforces_the_concurrency_limit() {
        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let observed_current = Arc::clone(&current);
        let observed_peak = Arc::clone(&peak);
        let scheduler = TaskScheduler::new(
            SchedulerLimits { max_concurrency: 2, ..SchedulerLimits::default() },
            FailurePolicy::FailFast,
        );
        let report = scheduler
            .run(
                ["a", "b", "c", "d"].into_iter().map(TaskSpec::new).collect(),
                move |context| {
                    let current = Arc::clone(&observed_current);
                    let peak = Arc::clone(&observed_peak);
                    async move {
                        let running = current.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(running, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        current.fetch_sub(1, Ordering::SeqCst);
                        Ok::<_, &'static str>(context.task_id)
                    }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(report.outcomes.len(), 4);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(current.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retries_with_fresh_attempt_ids() {
        let scheduler = TaskScheduler::default();
        let report = scheduler
            .run(
                vec![TaskSpec::new("retry").with_max_attempts(2)],
                |context| async move {
                    if context.attempt_id == AttemptId(1) {
                        Err("try again")
                    } else {
                        Ok(context.attempt_id)
                    }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(matches!(
            report.outcome("retry"),
            Some(TaskOutcome::Succeeded { attempt_id: AttemptId(2), output: AttemptId(2) })
        ));
    }

    #[tokio::test]
    async fn fail_fast_cancels_running_and_pending_work() {
        let scheduler = TaskScheduler::new(
            SchedulerLimits { max_concurrency: 2, ..SchedulerLimits::default() },
            FailurePolicy::FailFast,
        );
        let report = scheduler
            .run(
                vec![TaskSpec::new("a"), TaskSpec::new("b"), TaskSpec::new("c")],
                |context| async move {
                    if context.task_id == "a" {
                        Err("boom")
                    } else {
                        context.cancellation.cancelled().await;
                        Ok(context.task_id)
                    }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(matches!(
            report.outcome("a"),
            Some(TaskOutcome::Failed {
                attempt_id: AttemptId(1),
                error: TaskFailure::Execution("boom")
            })
        ));
        assert!(matches!(
            report.outcome("b"),
            Some(TaskOutcome::Cancelled { attempt_id: Some(AttemptId(2)) })
        ));
        assert!(matches!(report.outcome("c"), Some(TaskOutcome::Cancelled { attempt_id: None })));
        assert!(!report.cancelled);
    }

    #[tokio::test]
    async fn continue_skips_only_dependents_of_failed_tasks() {
        let scheduler = TaskScheduler::new(
            SchedulerLimits { max_concurrency: 1, ..SchedulerLimits::default() },
            FailurePolicy::Continue,
        );
        let report = scheduler
            .run(
                vec![
                    TaskSpec::new("a"),
                    TaskSpec::new("b").with_dependencies(["a"]),
                    TaskSpec::new("c").with_dependencies(["b"]),
                    TaskSpec::new("independent"),
                ],
                |context| async move {
                    if context.task_id == "a" { Err("boom") } else { Ok(context.task_id) }
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(matches!(report.outcome("a"), Some(TaskOutcome::Failed { .. })));
        assert!(matches!(
            report.outcome("b"),
            Some(TaskOutcome::Skipped { dependency }) if dependency == "a"
        ));
        assert!(matches!(
            report.outcome("c"),
            Some(TaskOutcome::Skipped { dependency }) if dependency == "b"
        ));
        assert!(matches!(
            report.outcome("independent"),
            Some(TaskOutcome::Succeeded { output, .. }) if output == "independent"
        ));
    }

    #[tokio::test]
    async fn external_cancellation_propagates_and_cancels_pending_tasks() {
        let started = Arc::new(Notify::new());
        let task_started = Arc::clone(&started);
        let cancellation = CancellationToken::new();
        let run_cancellation = cancellation.clone();
        let run = tokio::spawn(async move {
            TaskScheduler::default()
                .run(
                    vec![
                        TaskSpec::new("running"),
                        TaskSpec::new("pending").with_dependencies(["running"]),
                    ],
                    move |context| {
                        let task_started = Arc::clone(&task_started);
                        async move {
                            task_started.notify_one();
                            context.cancellation.cancelled().await;
                            Ok::<_, &'static str>(context.task_id)
                        }
                    },
                    run_cancellation,
                )
                .await
        });
        started.notified().await;
        cancellation.cancel();
        let report = run.await.unwrap().unwrap();

        assert!(report.cancelled);
        assert!(matches!(
            report.outcome("running"),
            Some(TaskOutcome::Cancelled { attempt_id: Some(AttemptId(1)) })
        ));
        assert!(matches!(
            report.outcome("pending"),
            Some(TaskOutcome::Cancelled { attempt_id: None })
        ));
    }

    #[tokio::test]
    async fn panic_is_an_attempt_failure_instead_of_a_scheduler_panic() {
        let report = TaskScheduler::default()
            .run(
                vec![TaskSpec::new("panic")],
                |_| async move {
                    panic!("task panic");
                    #[allow(unreachable_code)]
                    Ok::<_, &'static str>(())
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(matches!(
            report.outcome("panic"),
            Some(TaskOutcome::Failed { error: TaskFailure::Join(message), .. })
                if message.contains("task panic")
        ));
    }

    #[test]
    fn fences_results_from_non_current_attempts() {
        let current = Attempt { task_id: "task".into(), attempt_id: AttemptId(2) };
        let stale = Attempt { task_id: "task".into(), attempt_id: AttemptId(1) };
        let mut active = BTreeMap::from([(current.task_id.clone(), current.attempt_id)]);

        assert!(!take_current_attempt(&mut active, &stale));
        assert_eq!(active.get("task"), Some(&AttemptId(2)));
        assert!(take_current_attempt(&mut active, &current));
        assert!(active.is_empty());
    }
}
