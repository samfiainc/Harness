use std::{env, fs, hint::black_box, path::PathBuf, time::Duration};

use criterion::{BatchSize, Criterion, SamplingMode, Throughput, criterion_group, criterion_main};
use harness_tools::{
    ApplyPatch, EditFile, Glob, ListFiles, MultiEdit, ReadFile, RepositoryMap, SearchContent, Tool,
    ToolContext, Workspace,
};
use serde_json::json;
use tempfile::{TempDir, tempdir};
use tokio::runtime::Runtime;

const ALL_SIZES: [RepositorySize; 3] =
    [RepositorySize::Small, RepositorySize::Medium, RepositorySize::Large];
const SMOKE_SIZES: [RepositorySize; 1] = [RepositorySize::Small];

#[derive(Clone, Copy)]
enum RepositorySize {
    Small,
    Medium,
    Large,
}

impl RepositorySize {
    fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    fn file_count(self) -> usize {
        match self {
            Self::Small => 32,
            Self::Medium => 128,
            Self::Large => 512,
        }
    }
}

struct SyntheticRepository {
    _directory: TempDir,
    context: ToolContext,
    edit_path: PathBuf,
    edit_contents: String,
}

impl SyntheticRepository {
    fn new(size: RepositorySize) -> Self {
        let directory = tempdir().expect("create synthetic repository");
        let root = directory.path();
        fs::create_dir(root.join(".git")).expect("create synthetic Git directory");
        fs::create_dir(root.join("ignored")).expect("create ignored directory");
        fs::write(root.join(".gitignore"), "ignored/\n").expect("write ignore rules");
        fs::write(root.join("ignored/hidden.rs"), "pub fn hidden() {}\n")
            .expect("write ignored source");

        for index in 0..size.file_count() {
            let (extension, source) = source_file(index);
            let path =
                root.join(format!("src/module_{:04}/file_{index:04}.{extension}", index / 16));
            fs::create_dir_all(path.parent().expect("source has a parent"))
                .expect("create source directory");
            fs::write(path, source).expect("write synthetic source");
        }

        let edit_path = root.join("src/atomic_edit.rs");
        let edit_contents = edit_source(size.file_count());
        fs::write(&edit_path, &edit_contents).expect("write edit target");
        let mut context = ToolContext::new(Workspace::new(root).expect("open synthetic workspace"));
        context.max_output_bytes = 4 * 1024 * 1024;

        Self { _directory: directory, context, edit_path, edit_contents }
    }
}

fn source_file(index: usize) -> (&'static str, String) {
    let needle = if index.is_multiple_of(5) { "benchmark_needle" } else { "ordinary_text" };
    match index % 3 {
        0 => (
            "rs",
            format!(
                concat!(
                    "pub struct Component{index};\n",
                    "impl Component{index} {{\n",
                    "    pub fn run(&self) -> usize {{ {index} }}\n",
                    "}}\n",
                    "pub fn describe_{index}() -> &'static str {{ \"{needle}\" }}\n"
                ),
                index = index,
                needle = needle
            ),
        ),
        1 => (
            "py",
            format!(
                concat!(
                    "class Component{index}:\n",
                    "    def run(self):\n",
                    "        return {index}\n",
                    "def describe_{index}():\n",
                    "    return \"{needle}\"\n"
                ),
                index = index,
                needle = needle
            ),
        ),
        _ => (
            "ts",
            format!(
                concat!(
                    "export interface Component{index} {{ run(): number; }}\n",
                    "export function describe_{index}(): string {{ return \"{needle}\"; }}\n"
                ),
                index = index,
                needle = needle
            ),
        ),
    }
}

fn edit_source(file_count: usize) -> String {
    let mut source =
        String::from("pub fn benchmark_value() -> &'static str {\n    \"atomic_edit_before\"\n}\n");
    for index in 0..file_count {
        source.push_str(&format!("// deterministic padding line {index:04}\n"));
    }
    source
}

fn smoke_enabled() -> bool {
    env::var_os("HARNESS_BENCH_SMOKE").is_some_and(|value| value == "1")
}

fn benchmark_sizes() -> &'static [RepositorySize] {
    if smoke_enabled() { &SMOKE_SIZES } else { &ALL_SIZES }
}

fn runtime() -> Runtime {
    Runtime::new().expect("create benchmark Tokio runtime")
}

fn search(c: &mut Criterion) {
    let runtime = runtime();
    let mut group = c.benchmark_group("search");
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        let arguments = json!({
            "query": "benchmark_needle",
            "case_sensitive": true,
            "max_results": 1000,
        });
        group.throughput(Throughput::Elements(size.file_count() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter(|| async {
                let output = SearchContent
                    .execute(black_box(arguments.clone()), &repository.context)
                    .await
                    .expect("search synthetic repository");
                black_box(output);
            });
        });
    }
    group.finish();
}

fn repository_map(c: &mut Criterion) {
    let runtime = runtime();
    let mut group = c.benchmark_group("repository_map");
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        let arguments = json!({"max_files": 5000, "max_symbols": 5000});
        group.throughput(Throughput::Elements(size.file_count() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter(|| async {
                let output = RepositoryMap
                    .execute(black_box(arguments.clone()), &repository.context)
                    .await
                    .expect("map synthetic repository");
                black_box(output);
            });
        });
    }
    group.finish();
}

fn atomic_edit(c: &mut Criterion) {
    let runtime = runtime();
    let mut group = c.benchmark_group("atomic_edit");
    if smoke_enabled() {
        group.sampling_mode(SamplingMode::Flat);
    }
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        let arguments = json!({
            "path": "src/atomic_edit.rs",
            "old_string": "atomic_edit_before",
            "new_string": "atomic_edit_after",
        });
        group.throughput(Throughput::Bytes(repository.edit_contents.len() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter_batched(
                || {
                    fs::write(&repository.edit_path, &repository.edit_contents)
                        .expect("reset atomic edit target");
                },
                |()| async {
                    let output = EditFile
                        .execute(black_box(arguments.clone()), &repository.context)
                        .await
                        .expect("edit synthetic source atomically");
                    black_box(output);
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn listing(c: &mut Criterion) {
    let runtime = runtime();
    let mut group = c.benchmark_group("listing");
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        let arguments = json!({"limit": 5000});
        group.throughput(Throughput::Elements(size.file_count() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter(|| async {
                let output = ListFiles
                    .execute(black_box(arguments.clone()), &repository.context)
                    .await
                    .expect("list synthetic repository");
                black_box(output);
            });
        });
    }
    group.finish();
}

/// Benchmark a read-only tool call against each synthetic repository size.
fn read_only(c: &mut Criterion, group_name: &str, tool: &dyn Tool, arguments: serde_json::Value) {
    let runtime = runtime();
    let mut group = c.benchmark_group(group_name);
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        group.throughput(Throughput::Elements(size.file_count() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter(|| async {
                let output = tool
                    .execute(black_box(arguments.clone()), &repository.context)
                    .await
                    .expect("run read-only tool on synthetic repository");
                black_box(output);
            });
        });
    }
    group.finish();
}

/// Benchmark a mutating tool call, restoring the edit target before every iteration.
fn mutating(c: &mut Criterion, group_name: &str, tool: &dyn Tool, arguments: serde_json::Value) {
    let runtime = runtime();
    let mut group = c.benchmark_group(group_name);
    if smoke_enabled() {
        group.sampling_mode(SamplingMode::Flat);
    }
    for &size in benchmark_sizes() {
        let repository = SyntheticRepository::new(size);
        group.throughput(Throughput::Bytes(repository.edit_contents.len() as u64));
        group.bench_function(size.name(), |bencher| {
            bencher.to_async(&runtime).iter_batched(
                || {
                    fs::write(&repository.edit_path, &repository.edit_contents)
                        .expect("reset edit target");
                },
                |()| async {
                    let output = tool
                        .execute(black_box(arguments.clone()), &repository.context)
                        .await
                        .expect("run mutating tool on synthetic source");
                    black_box(output);
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn regex_search_with_context(c: &mut Criterion) {
    let arguments = json!({
        "query": r"fn \w+\(.*\) -> ",
        "regex": true,
        "glob": "*.rs",
        "context": 2,
        "head_limit": 1000,
    });
    read_only(c, "search_regex_context", &SearchContent, arguments);
}

fn files_with_matches(c: &mut Criterion) {
    let arguments = json!({
        "query": "benchmark_needle",
        "output_mode": "files_with_matches",
        "head_limit": 1000,
    });
    read_only(c, "search_files_with_matches", &SearchContent, arguments);
}

fn globbing(c: &mut Criterion) {
    read_only(c, "glob", &Glob, json!({"pattern": "**/*.rs", "limit": 2000}));
}

fn paged_read(c: &mut Criterion) {
    read_only(c, "read_file_page", &ReadFile, json!({"path": "src/atomic_edit.rs", "limit": 200}));
}

fn fuzzy_edit(c: &mut Criterion) {
    // Trailing whitespace forces the fallback ladder past the exact-match fast path.
    let arguments = json!({
        "path": "src/atomic_edit.rs",
        "old_string": "pub fn benchmark_value() -> &'static str {   \n    \"atomic_edit_before\"\n",
        "new_string": "pub fn benchmark_value() -> &'static str {\n    \"atomic_edit_after\"\n",
    });
    mutating(c, "fuzzy_edit", &EditFile, arguments);
}

fn multi_edit(c: &mut Criterion) {
    let arguments = json!({
        "path": "src/atomic_edit.rs",
        "edits": [
            {"old_string": "benchmark_value", "new_string": "renamed_value"},
            {"old_string": "atomic_edit_before", "new_string": "atomic_edit_after"},
            {"old_string": "renamed_value", "new_string": "final_value"},
        ],
    });
    mutating(c, "multi_edit", &MultiEdit, arguments);
}

fn apply_patch(c: &mut Criterion) {
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/atomic_edit.rs\n",
        "@@ pub fn benchmark_value() -> &'static str {\n",
        "-    \"atomic_edit_before\"\n",
        "+    \"atomic_edit_after\"\n",
        " }\n",
        "*** End Patch\n",
    );
    mutating(c, "apply_patch", &ApplyPatch, json!({"patch": patch}));
}

fn criterion_config() -> Criterion {
    if smoke_enabled() {
        Criterion::default()
            .sample_size(10)
            .warm_up_time(Duration::from_millis(100))
            .measurement_time(Duration::from_secs(1))
            .without_plots()
    } else {
        Criterion::default()
    }
}

criterion_group! {
    name = performance;
    config = criterion_config();
    targets = search, regex_search_with_context, files_with_matches, globbing, paged_read,
        repository_map, atomic_edit, fuzzy_edit, multi_edit, apply_patch, listing
}
criterion_main!(performance);
