use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fmt,
    path::{Component, Path, PathBuf},
    process::{Command, Output},
};

use thiserror::Error;

/// A fully resolved Git commit used as the common starting point for isolated writers.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BaseRevision(String);

impl BaseRevision {
    pub fn new(revision: impl Into<String>) -> Result<Self, IsolationError> {
        let revision = revision.into();
        if !matches!(revision.len(), 40 | 64)
            || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(IsolationError::InvalidBaseRevision(revision));
        }
        Ok(Self(revision.to_ascii_lowercase()))
    }

    /// Resolves a revision to a commit without invoking a shell.
    pub fn resolve(repository: &Path, revision: &str) -> Result<Self, IsolationError> {
        let commit = format!("{revision}^{{commit}}");
        let output = run_git(
            repository,
            "rev-parse",
            &[
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::new("--end-of-options"),
                OsStr::new(&commit),
            ],
        )?;
        Self::new(String::from_utf8_lossy(&output.stdout).trim())
    }

    /// Records the repository's current `HEAD` commit.
    pub fn head(repository: &Path) -> Result<Self, IsolationError> {
        Self::resolve(repository, "HEAD")
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BaseRevision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A normalized, repository-relative path tree exclusively owned by one writer.
///
/// Ownership covers the path itself and everything below it. `"."` therefore owns the
/// entire repository. Parent components and absolute paths are never accepted.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OwnedPath(PathBuf);

impl OwnedPath {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, IsolationError> {
        let original = path.into();
        if original.as_os_str().is_empty() {
            return Err(IsolationError::EmptyOwnedPath);
        }

        let mut normalized = PathBuf::new();
        for component in original.components() {
            match component {
                Component::Normal(component) => normalized.push(component),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(IsolationError::InvalidOwnedPath(original));
                }
            }
        }
        if normalized.as_os_str().is_empty() {
            normalized.push(".");
        }
        Ok(Self(normalized))
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.0 == Path::new(".")
            || other.0 == Path::new(".")
            || self.0.starts_with(&other.0)
            || other.0.starts_with(&self.0)
    }
}

impl fmt::Display for OwnedPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(formatter)
    }
}

/// The durable description of one isolated writer and its integration dependencies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WriterSpec {
    id: String,
    worktree_path: PathBuf,
    owned_paths: Vec<OwnedPath>,
    dependencies: BTreeSet<String>,
}

impl WriterSpec {
    pub fn new(
        id: impl Into<String>,
        worktree_path: impl Into<PathBuf>,
        owned_paths: impl IntoIterator<Item = impl Into<PathBuf>>,
    ) -> Result<Self, IsolationError> {
        let id = id.into();
        if !valid_writer_id(&id) {
            return Err(IsolationError::InvalidWriterId(id));
        }

        let worktree_path = worktree_path.into();
        if worktree_path.as_os_str().is_empty() {
            return Err(IsolationError::EmptyWorktreePath { writer: id });
        }

        let owned_paths =
            owned_paths.into_iter().map(OwnedPath::new).collect::<Result<BTreeSet<_>, _>>()?;
        if owned_paths.is_empty() {
            return Err(IsolationError::MissingOwnership { writer: id });
        }

        Ok(Self {
            id,
            worktree_path,
            owned_paths: owned_paths.into_iter().collect(),
            dependencies: BTreeSet::new(),
        })
    }

    /// Requires this writer to be integrated after the named writer.
    #[must_use]
    pub fn depends_on(mut self, writer_id: impl Into<String>) -> Self {
        self.dependencies.insert(writer_id.into());
        self
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn branch_name(&self) -> String {
        format!("harness/isolated/{}", self.id)
    }

    #[must_use]
    pub fn worktree_path(&self) -> &Path {
        &self.worktree_path
    }

    #[must_use]
    pub fn owned_paths(&self) -> &[OwnedPath] {
        &self.owned_paths
    }

    #[must_use]
    pub fn dependencies(&self) -> &BTreeSet<String> {
        &self.dependencies
    }
}

/// A validated set of writers that all start at the same recorded base revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreePlan {
    base_revision: BaseRevision,
    writers: Vec<WriterSpec>,
    integration_order: Vec<String>,
}

impl WorktreePlan {
    pub fn new(
        base_revision: BaseRevision,
        writers: Vec<WriterSpec>,
    ) -> Result<Self, IsolationError> {
        validate_writers(&writers)?;
        let integration_order = integration_order(&writers)?;
        Ok(Self { base_revision, writers, integration_order })
    }

    #[must_use]
    pub fn base_revision(&self) -> &BaseRevision {
        &self.base_revision
    }

    #[must_use]
    pub fn writers(&self) -> &[WriterSpec] {
        &self.writers
    }

    #[must_use]
    pub fn writer(&self, writer_id: &str) -> Option<&WriterSpec> {
        self.writers.iter().find(|writer| writer.id == writer_id)
    }

    /// Dependency order with declaration order as the deterministic tie-breaker.
    #[must_use]
    pub fn integration_order(&self) -> &[String] {
        &self.integration_order
    }

    /// Freezes an integration plan if the target has not advanced since writer creation.
    ///
    /// This check belongs immediately before integration. It intentionally rejects every
    /// writer when the target differs, rather than silently rebasing or merging stale work.
    pub fn integration_at(
        &self,
        target_revision: BaseRevision,
    ) -> Result<IntegrationPlan, IsolationError> {
        if target_revision != self.base_revision {
            if let Some(writer) = self.writers.first() {
                return Err(IsolationError::StaleWriter {
                    writer: writer.id.clone(),
                    base_revision: self.base_revision.clone(),
                    target_revision,
                });
            }
        }
        Ok(IntegrationPlan {
            base_revision: self.base_revision.clone(),
            target_revision,
            writer_ids: self.integration_order.clone(),
        })
    }
}

/// An ordered integration operation tied to exact base and target commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IntegrationPlan {
    base_revision: BaseRevision,
    target_revision: BaseRevision,
    writer_ids: Vec<String>,
}

impl IntegrationPlan {
    #[must_use]
    pub fn base_revision(&self) -> &BaseRevision {
        &self.base_revision
    }

    #[must_use]
    pub fn target_revision(&self) -> &BaseRevision {
        &self.target_revision
    }

    #[must_use]
    pub fn writer_ids(&self) -> &[String] {
        &self.writer_ids
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum IsolationError {
    #[error("base revision must be a full 40- or 64-character hexadecimal commit ID, got `{0}`")]
    InvalidBaseRevision(String),
    #[error(
        "writer ID must start with an ASCII alphanumeric and contain only ASCII alphanumerics, `-`, or `_`, got `{0}`"
    )]
    InvalidWriterId(String),
    #[error("owned path cannot be empty")]
    EmptyOwnedPath,
    #[error("owned path must be repository-relative and cannot contain parent components: `{0}`")]
    InvalidOwnedPath(PathBuf),
    #[error("writer `{writer}` has an empty worktree path")]
    EmptyWorktreePath { writer: String },
    #[error("writer `{writer}` must explicitly own at least one path")]
    MissingOwnership { writer: String },
    #[error("duplicate writer `{0}`")]
    DuplicateWriter(String),
    #[error("unknown writer `{0}`")]
    UnknownWriter(String),
    #[error("writers `{first}` and `{second}` cannot share worktree `{path}`")]
    DuplicateWorktree { first: String, second: String, path: PathBuf },
    #[error(
        "writer `{first}` owns `{first_path}`, which overlaps writer `{second}` owning `{second_path}`"
    )]
    OwnershipOverlap { first: String, second: String, first_path: PathBuf, second_path: PathBuf },
    #[error("writer `{writer}` depends on unknown writer `{dependency}`")]
    UnknownDependency { writer: String, dependency: String },
    #[error("writer dependency cycle involves: {writers:?}")]
    DependencyCycle { writers: Vec<String> },
    #[error(
        "writer `{writer}` is stale: based on {base_revision}, but integration target is {target_revision}"
    )]
    StaleWriter { writer: String, base_revision: BaseRevision, target_revision: BaseRevision },
    #[error("git {operation} failed for `{repository}`: {message}")]
    Git { operation: &'static str, repository: PathBuf, message: String },
}

/// Creates one writer branch and worktree at the plan's recorded base commit.
///
/// The writer ID determines the branch name. Git rejects an existing branch or worktree
/// path, so this operation never reuses or resets an existing writer checkout.
pub fn create_writer_worktree(
    repository: &Path,
    plan: &WorktreePlan,
    writer_id: &str,
) -> Result<PathBuf, IsolationError> {
    let writer =
        plan.writer(writer_id).ok_or_else(|| IsolationError::UnknownWriter(writer_id.into()))?;
    let branch = writer.branch_name();
    run_git(
        repository,
        "worktree add",
        &[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("-b"),
            OsStr::new(&branch),
            OsStr::new("--"),
            writer.worktree_path.as_os_str(),
            OsStr::new(plan.base_revision.as_str()),
        ],
    )?;
    Ok(writer.worktree_path.clone())
}

/// Reads the integration target and rejects the plan if any writer is stale.
pub fn plan_git_integration(
    repository: &Path,
    plan: &WorktreePlan,
) -> Result<IntegrationPlan, IsolationError> {
    plan.integration_at(BaseRevision::head(repository)?)
}

fn run_git(
    repository: &Path,
    operation: &'static str,
    args: &[&OsStr],
) -> Result<Output, IsolationError> {
    let output =
        Command::new("git").arg("-C").arg(repository).args(args).output().map_err(|error| {
            IsolationError::Git {
                operation,
                repository: repository.to_path_buf(),
                message: error.to_string(),
            }
        })?;
    if output.status.success() {
        return Ok(output);
    }

    let details = if output.stderr.is_empty() { &output.stdout } else { &output.stderr };
    let message = String::from_utf8_lossy(details).trim().to_owned();
    Err(IsolationError::Git {
        operation,
        repository: repository.to_path_buf(),
        message: if message.is_empty() { output.status.to_string() } else { message },
    })
}

fn valid_writer_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_writers(writers: &[WriterSpec]) -> Result<(), IsolationError> {
    let ids = writers.iter().map(|writer| writer.id.as_str()).collect::<BTreeSet<_>>();
    if ids.len() != writers.len() {
        for (index, writer) in writers.iter().enumerate() {
            if writers[..index].iter().any(|previous| previous.id == writer.id) {
                return Err(IsolationError::DuplicateWriter(writer.id.clone()));
            }
        }
    }

    for (index, writer) in writers.iter().enumerate() {
        for dependency in &writer.dependencies {
            if !ids.contains(dependency.as_str()) {
                return Err(IsolationError::UnknownDependency {
                    writer: writer.id.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
        for previous in &writers[..index] {
            if previous.worktree_path == writer.worktree_path {
                return Err(IsolationError::DuplicateWorktree {
                    first: previous.id.clone(),
                    second: writer.id.clone(),
                    path: writer.worktree_path.clone(),
                });
            }
            for previous_path in &previous.owned_paths {
                for path in &writer.owned_paths {
                    if previous_path.overlaps(path) {
                        return Err(IsolationError::OwnershipOverlap {
                            first: previous.id.clone(),
                            second: writer.id.clone(),
                            first_path: previous_path.0.clone(),
                            second_path: path.0.clone(),
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

fn integration_order(writers: &[WriterSpec]) -> Result<Vec<String>, IsolationError> {
    let mut integrated = BTreeSet::new();
    let mut order = Vec::with_capacity(writers.len());
    while order.len() < writers.len() {
        let Some(writer) = writers.iter().find(|writer| {
            !integrated.contains(&writer.id)
                && writer.dependencies.iter().all(|dependency| integrated.contains(dependency))
        }) else {
            let mut writers = writers
                .iter()
                .filter(|writer| !integrated.contains(&writer.id))
                .map(|writer| writer.id.clone())
                .collect::<Vec<_>>();
            writers.sort();
            return Err(IsolationError::DependencyCycle { writers });
        };
        integrated.insert(writer.id.clone());
        order.push(writer.id.clone());
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::{TempDir, tempdir};

    use super::*;

    fn revision(byte: char) -> BaseRevision {
        BaseRevision::new(byte.to_string().repeat(40)).unwrap()
    }

    fn writer(id: &str, path: &str) -> WriterSpec {
        WriterSpec::new(id, format!("/worktrees/{id}"), [path]).unwrap()
    }

    fn git(repository: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(repository).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit_file(repository: &Path, name: &str, contents: &str, message: &str) {
        let path = repository.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
        git(repository, &["add", "--", name]);
        git(repository, &["commit", "--quiet", "-m", message]);
    }

    fn repository() -> (TempDir, PathBuf, BaseRevision) {
        let temp = tempdir().unwrap();
        let repository = temp.path().join("repo");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "--quiet"]);
        git(&repository, &["config", "user.name", "Harness Tests"]);
        git(&repository, &["config", "user.email", "harness@example.invalid"]);
        commit_file(&repository, "README.md", "base\n", "base");
        let base = BaseRevision::head(&repository).unwrap();
        (temp, repository, base)
    }

    #[test]
    fn owned_paths_are_normalized_and_overlap_by_component() {
        let source = OwnedPath::new("src/./runtime").unwrap();
        assert_eq!(source.as_path(), Path::new("src/runtime"));
        assert!(source.overlaps(&OwnedPath::new("src").unwrap()));
        assert!(source.overlaps(&OwnedPath::new("src/runtime/file.rs").unwrap()));
        assert!(!source.overlaps(&OwnedPath::new("src/runtime-other").unwrap()));
        let root = OwnedPath::new(".").unwrap();
        assert_eq!(root.as_path(), Path::new("."));
        assert!(root.overlaps(&source));
    }

    #[test]
    fn owned_paths_reject_absolute_empty_and_escaping_values() {
        assert_eq!(OwnedPath::new(""), Err(IsolationError::EmptyOwnedPath));
        for path in ["/absolute", "../escape", "src/../../escape"] {
            assert!(matches!(OwnedPath::new(path), Err(IsolationError::InvalidOwnedPath(_))));
        }
    }

    #[test]
    fn writer_ids_and_explicit_ownership_are_required() {
        for id in ["", "-writer", "writer/name", "writer name", "writer.name"] {
            assert!(matches!(
                WriterSpec::new(id, "/worktree", ["src"]),
                Err(IsolationError::InvalidWriterId(_))
            ));
        }
        assert!(matches!(
            WriterSpec::new("writer", "/worktree", Vec::<PathBuf>::new()),
            Err(IsolationError::MissingOwnership { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_writers_and_worktrees() {
        let duplicate =
            WorktreePlan::new(revision('a'), vec![writer("one", "a"), writer("one", "b")]);
        assert!(matches!(duplicate, Err(IsolationError::DuplicateWriter(id)) if id == "one"));

        let second = WriterSpec::new("two", "/worktrees/one", ["b"]).unwrap();
        let duplicate = WorktreePlan::new(revision('a'), vec![writer("one", "a"), second]);
        assert!(matches!(
            duplicate,
            Err(IsolationError::DuplicateWorktree { first, second, .. })
                if first == "one" && second == "two"
        ));
    }

    #[test]
    fn rejects_exact_parent_and_child_ownership_overlaps() {
        for (first, second) in [("src/lib.rs", "src/lib.rs"), ("src", "src/lib.rs")] {
            let error =
                WorktreePlan::new(revision('a'), vec![writer("one", first), writer("two", second)])
                    .unwrap_err();
            assert!(matches!(
                error,
                IsolationError::OwnershipOverlap { first, second, .. }
                    if first == "one" && second == "two"
            ));
        }
    }

    #[test]
    fn permits_non_overlapping_paths_with_shared_string_prefixes() {
        WorktreePlan::new(
            revision('a'),
            vec![writer("one", "src/runtime"), writer("two", "src/runtime-other")],
        )
        .unwrap();
    }

    #[test]
    fn rejects_unknown_dependencies_and_cycles() {
        let unknown =
            WorktreePlan::new(revision('a'), vec![writer("one", "a").depends_on("missing")]);
        assert!(matches!(
            unknown,
            Err(IsolationError::UnknownDependency { writer, dependency })
                if writer == "one" && dependency == "missing"
        ));

        let cycle = WorktreePlan::new(
            revision('a'),
            vec![writer("one", "a").depends_on("two"), writer("two", "b").depends_on("one")],
        );
        assert_eq!(
            cycle,
            Err(IsolationError::DependencyCycle { writers: vec!["one".into(), "two".into()] })
        );
    }

    #[test]
    fn integration_order_is_dependency_sorted_and_deterministic() {
        let plan = WorktreePlan::new(
            revision('a'),
            vec![
                writer("first", "a").depends_on("third"),
                writer("second", "b"),
                writer("third", "c").depends_on("second"),
                writer("fourth", "d"),
            ],
        )
        .unwrap();
        assert_eq!(plan.integration_order(), ["second", "third", "first", "fourth"]);
    }

    #[test]
    fn integration_records_exact_revisions_and_rejects_stale_writers() {
        let base = revision('a');
        let target = revision('b');
        let plan = WorktreePlan::new(base.clone(), vec![writer("one", "a")]).unwrap();
        let integration = plan.integration_at(base.clone()).unwrap();
        assert_eq!(integration.base_revision(), &base);
        assert_eq!(integration.target_revision(), &base);
        assert_eq!(integration.writer_ids(), ["one"]);

        assert_eq!(
            plan.integration_at(target.clone()),
            Err(IsolationError::StaleWriter {
                writer: "one".into(),
                base_revision: base,
                target_revision: target,
            })
        );
    }

    #[test]
    fn base_revisions_require_full_commit_ids() {
        for invalid in ["", "HEAD", "abc123", &"g".repeat(40), &"a".repeat(39)] {
            assert!(matches!(
                BaseRevision::new(invalid),
                Err(IsolationError::InvalidBaseRevision(_))
            ));
        }
        assert_eq!(BaseRevision::new("A".repeat(40)).unwrap().as_str(), "a".repeat(40));
        BaseRevision::new("0123456789abcdef".repeat(4)).unwrap();
    }

    #[test]
    fn git_resolves_commits_and_creates_writer_worktrees_at_the_base() {
        let (temp, repository, base) = repository();
        assert_eq!(BaseRevision::resolve(&repository, "HEAD").unwrap(), base);
        assert_eq!(BaseRevision::resolve(&repository, base.as_str()).unwrap(), base);

        let worktree = temp.path().join("writer checkout");
        let writer = WriterSpec::new("writer-1", &worktree, ["src/lib.rs"]).unwrap();
        let plan = WorktreePlan::new(base.clone(), vec![writer]).unwrap();
        assert_eq!(create_writer_worktree(&repository, &plan, "writer-1").unwrap(), worktree);
        assert_eq!(BaseRevision::head(&worktree).unwrap(), base);
        assert_eq!(git(&worktree, &["branch", "--show-current"]), "harness/isolated/writer-1");
        assert!(worktree.join("README.md").is_file());

        assert!(matches!(
            create_writer_worktree(&repository, &plan, "writer-1"),
            Err(IsolationError::Git { operation: "worktree add", .. })
        ));
        assert_eq!(
            create_writer_worktree(&repository, &plan, "missing"),
            Err(IsolationError::UnknownWriter("missing".into()))
        );
    }

    #[test]
    fn git_integration_planning_rejects_an_advanced_target() {
        let (temp, repository, base) = repository();
        let writer = WriterSpec::new("writer", temp.path().join("writer"), ["src/lib.rs"]).unwrap();
        let plan = WorktreePlan::new(base.clone(), vec![writer]).unwrap();
        assert_eq!(plan_git_integration(&repository, &plan).unwrap().writer_ids(), ["writer"]);

        commit_file(&repository, "README.md", "advanced\n", "advance target");
        let target = BaseRevision::head(&repository).unwrap();
        assert_ne!(target, base);
        assert_eq!(
            plan_git_integration(&repository, &plan),
            Err(IsolationError::StaleWriter {
                writer: "writer".into(),
                base_revision: base,
                target_revision: target,
            })
        );
    }

    #[test]
    fn git_failures_include_the_failed_operation() {
        let (_temp, repository, _base) = repository();
        for result in [
            BaseRevision::resolve(&repository, "--help"),
            BaseRevision::head(&repository.join("missing")),
        ] {
            assert!(matches!(
                result,
                Err(IsolationError::Git { operation: "rev-parse", message, .. })
                    if !message.is_empty()
            ));
        }
    }
}
