use tempfile::{TempDir, tempdir};

use super::*;
use crate::Severity;

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn labels(instructions: &Instructions) -> Vec<&str> {
    instructions.files.iter().map(|file| file.label.as_str()).collect()
}

fn workspace(files: &[(&str, &str)]) -> TempDir {
    let workspace = tempdir().unwrap();
    for (relative, contents) in files {
        write(workspace.path(), relative, contents);
    }
    workspace
}

fn load(workspace: &TempDir) -> (Instructions, Vec<Diagnostic>) {
    Instructions::load(workspace.path(), workspace.path(), None)
}

#[test]
fn layers_user_then_root_then_nested_directories_in_fixed_order() {
    let user = tempdir().unwrap();
    write(user.path(), "AGENTS.md", "user agents\n");
    write(user.path(), "rules/b.md", "user rule b\n");
    write(user.path(), "rules/a.md", "user rule a\n");
    write(user.path(), "rules/ignored.txt", "x");
    let workspace = workspace(&[
        ("HARNESS.md", "root harness\n"),
        ("CLAUDE.md", "root claude\n"),
        ("AGENTS.md", "root agents\n"),
        (".harness/rules/20-style.md", "style\n"),
        (".harness/rules/10-tests.md", "tests\n"),
        ("services/AGENTS.md", "services agents\n"),
        ("services/api/CLAUDE.md", "api claude\n"),
        ("services/api/.harness/rules/api.md", "api rule\n"),
        ("services/web/AGENTS.md", "sibling, not applicable\n"),
        ("services/api/deeper/AGENTS.md", "below cwd, not applicable\n"),
    ]);
    let cwd = workspace.path().join("services/api");
    let (instructions, diagnostics) = Instructions::load(workspace.path(), &cwd, Some(user.path()));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(!instructions.truncated && !instructions.is_empty());
    assert_eq!(
        labels(&instructions),
        [
            "user: AGENTS.md",
            "user: rules/a.md",
            "user: rules/b.md",
            "project: AGENTS.md",
            "project: CLAUDE.md",
            "project: HARNESS.md",
            "project: .harness/rules/10-tests.md",
            "project: .harness/rules/20-style.md",
            "project: services/AGENTS.md",
            "project: services/api/CLAUDE.md",
            "project: services/api/.harness/rules/api.md",
        ]
    );
    assert_eq!(instructions.files[0].scope, Scope::User);
    assert_eq!(instructions.files[3].content, "root agents\n");
    let again = Instructions::load(workspace.path(), &cwd, Some(user.path())).0;
    assert_eq!(instructions, again, "loading is deterministic");
}

#[test]
fn renders_one_section_with_provenance_headers() {
    let workspace =
        workspace(&[("AGENTS.md", "Use tabs.\n\n"), ("sub/HARNESS.md", "Use spaces here.")]);
    let (instructions, _) =
        Instructions::load(workspace.path(), &workspace.path().join("sub"), None);
    let rendered = instructions.render();
    assert!(rendered.starts_with("# Instructions\n\nThe files below"));
    assert!(rendered.ends_with(
        "the later one wins.\n\n## project: AGENTS.md\n\nUse tabs.\n\n## project: \
         sub/HARNESS.md\n\nUse spaces here.\n"
    ));
    assert_eq!(Instructions::default().render(), "");
}

#[test]
fn empty_workspace_and_bad_cwd_are_tolerated() {
    let workspace = workspace(&[("AGENTS.md", "root\n")]);
    let outside = tempdir().unwrap();
    let (instructions, diagnostics) = Instructions::load(workspace.path(), outside.path(), None);
    assert_eq!(labels(&instructions), ["project: AGENTS.md"]);
    assert!(diagnostics[0].message.contains("outside the workspace"));
    let (instructions, diagnostics) =
        Instructions::load(workspace.path(), &workspace.path().join("missing"), None);
    assert_eq!(instructions.files.len(), 1);
    assert!(diagnostics[0].message.contains("does not exist"));

    let (none, diagnostics) =
        Instructions::load(&outside.path().join("gone"), outside.path(), None);
    assert!(none.is_empty());
    assert_eq!(diagnostics[0].severity, Severity::Error);
    let empty = tempdir().unwrap();
    let missing_user = empty.path().join("no-user");
    assert_eq!(
        Instructions::load(empty.path(), empty.path(), Some(&missing_user)),
        (Instructions::default(), Vec::new())
    );
}

#[test]
fn imports_are_expanded_in_place_relative_to_the_importing_file() {
    let workspace = workspace(&[
        ("AGENTS.md", "Intro\n@import docs/style.md\n  @import\tdocs/testing.md  \nOutro\n"),
        ("docs/style.md", "Style\n@import nested/naming.md\n"),
        ("docs/nested/naming.md", "Naming\n"),
        ("docs/testing.md", "Testing\n"),
    ]);
    let (instructions, diagnostics) = load(&workspace);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let file = &instructions.files[0];
    assert_eq!(
        file.content,
        "Intro\n<!-- begin import: docs/style.md -->\nStyle\n<!-- begin import: \
         nested/naming.md -->\nNaming\n<!-- end import: nested/naming.md -->\n<!-- end import: \
         docs/style.md -->\n<!-- begin import: docs/testing.md -->\nTesting\n<!-- end import: \
         docs/testing.md -->\nOutro\n"
    );
    let imported: Vec<_> =
        file.imports.iter().map(|path| path.file_name().unwrap().to_str().unwrap()).collect();
    assert_eq!(imported, ["style.md", "naming.md", "testing.md"]);
}

#[test]
fn import_directives_in_code_fences_and_prose_are_left_alone() {
    let source =
        "```\n@import docs/a.md\n```\nSee @import docs/a.md inline\n@important note\n@import\n";
    let workspace = workspace(&[("AGENTS.md", source), ("docs/a.md", "A\n")]);
    let (instructions, diagnostics) = load(&workspace);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(instructions.files[0].content, source);
    assert!(instructions.files[0].imports.is_empty());
}

#[test]
fn import_cycles_and_repeats_are_broken() {
    let workspace = workspace(&[
        ("AGENTS.md", "@import a.md\n@import a.md\n"),
        ("a.md", "A\n@import b.md\n"),
        ("b.md", "B\n@import a.md\n@import AGENTS.md\n"),
        ("CLAUDE.md", "@import AGENTS.md\nclaude\n"),
    ]);
    let (instructions, diagnostics) = load(&workspace);
    assert_eq!(labels(&instructions), ["project: AGENTS.md", "project: CLAUDE.md"]);
    let content = &instructions.files[0].content;
    assert_eq!(content.matches("\nA\n").count(), 1);
    assert_eq!(content.matches("\nB\n").count(), 1);
    assert_eq!(content.matches("<!-- import skipped: a.md (import cycle) -->").count(), 1);
    assert_eq!(content.matches("<!-- import skipped: AGENTS.md (import cycle) -->").count(), 1);
    assert_eq!(
        content.matches("<!-- import skipped: a.md (already included above) -->").count(),
        1
    );
    assert_eq!(
        instructions.files[1].content,
        "<!-- import skipped: AGENTS.md (already included above) -->\nclaude\n"
    );
    let cycles: Vec<_> =
        diagnostics.iter().filter(|d| d.message.contains("import cycle")).collect();
    assert_eq!(cycles.len(), 2);
    assert!(cycles.iter().all(|d| d.severity == Severity::Warning && d.line.is_some()));
    assert_eq!(diagnostics.iter().filter(|d| d.severity == Severity::Info).count(), 2);
}

#[test]
fn import_depth_is_limited() {
    let workspace = workspace(&[
        ("AGENTS.md", "0\n@import 1.md\n"),
        ("1.md", "1\n@import 2.md\n"),
        ("2.md", "2\n@import 3.md\n"),
        ("3.md", "3\n"),
    ]);
    let limits = InstructionLimits { max_import_depth: 2, ..InstructionLimits::default() };
    let (instructions, diagnostics) =
        Instructions::load_with_limits(workspace.path(), workspace.path(), None, limits);
    let content = &instructions.files[0].content;
    assert!(content.contains("\n2\n") && !content.contains("\n3\n"));
    assert!(content.contains("<!-- import skipped: 3.md (imports nest deeper than 2) -->"));
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].line, Some(2));
    assert!(diagnostics[0].path.as_ref().unwrap().ends_with("2.md"));

    let none = InstructionLimits { max_import_depth: 0, ..InstructionLimits::default() };
    let (instructions, _) =
        Instructions::load_with_limits(workspace.path(), workspace.path(), None, none);
    assert!(instructions.files[0].imports.is_empty());
}

#[cfg(unix)]
#[test]
fn imports_and_files_are_confined_to_their_root() {
    use std::os::unix::fs::symlink;

    let outside = tempdir().unwrap();
    write(outside.path(), "secret.md", "TOP SECRET\n");
    let user = tempdir().unwrap();
    write(user.path(), "AGENTS.md", "@import shared.md\n@import ../secret.md\n");
    write(user.path(), "shared.md", "user shared\n");
    let absolute = outside.path().join("secret.md");
    let workspace = workspace(&[(
        "AGENTS.md",
        &format!(
            "@import ../secret.md\n@import {}\n@import link.md\n@import missing.md\n@import docs\n",
            absolute.display()
        ),
    )]);
    fs::create_dir(workspace.path().join("docs")).unwrap();
    symlink(&absolute, workspace.path().join("link.md")).unwrap();
    symlink(&absolute, workspace.path().join("CLAUDE.md")).unwrap();

    let (instructions, diagnostics) =
        Instructions::load(workspace.path(), workspace.path(), Some(user.path()));
    assert_eq!(labels(&instructions), ["user: AGENTS.md", "project: AGENTS.md"]);
    assert!(!instructions.render().contains("TOP SECRET"));
    assert!(instructions.files[0].content.contains("user shared"));
    assert_eq!(
        diagnostics.iter().filter(|d| d.message.contains("is outside")).count(),
        4,
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("`missing.md`") && d.message.contains("not found"))
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("`docs`") && d.message.contains("not a regular file"))
    );
    assert!(diagnostics.iter().any(|d| {
        d.severity == Severity::Error && d.message.contains("resolves outside the workspace")
    }));
}

#[cfg(unix)]
#[test]
fn a_file_symlinked_under_two_names_is_included_once() {
    let workspace = workspace(&[("AGENTS.md", "shared\n")]);
    std::os::unix::fs::symlink("AGENTS.md", workspace.path().join("CLAUDE.md")).unwrap();
    let (instructions, diagnostics) = load(&workspace);
    assert_eq!(labels(&instructions), ["project: AGENTS.md"]);
    assert!(diagnostics.is_empty());
}

#[test]
fn per_file_and_total_budgets_are_enforced() {
    let workspace = workspace(&[
        ("AGENTS.md", &"a".repeat(100)),
        ("CLAUDE.md", &format!("{}\n@import big.md\n", "c".repeat(20))),
        ("big.md", &"b".repeat(100)),
        ("HARNESS.md", "never read\n"),
    ]);
    let limits = InstructionLimits {
        max_file_bytes: 40,
        max_total_bytes: 90,
        ..InstructionLimits::default()
    };
    let (instructions, diagnostics) =
        Instructions::load_with_limits(workspace.path(), workspace.path(), None, limits);
    assert!(instructions.truncated);
    assert_eq!(labels(&instructions), ["project: AGENTS.md", "project: CLAUDE.md"]);
    assert_eq!(instructions.files[0].content.trim_end(), "a".repeat(40));
    assert!(instructions.files[0].truncated);
    // 40 bytes used, 36 by CLAUDE.md, leaving 14 for its import.
    assert!(instructions.files[1].content.contains(&format!("\n{}\n", "b".repeat(14))));
    assert!(instructions.files[1].truncated);
    assert!(diagnostics.iter().any(|d| d.message.contains("instruction budget reached")));
    let rendered = instructions.render();
    assert!(
        rendered.contains("[truncated: this file or one of its imports exceeded a size limit]")
    );
    assert!(!rendered.contains("never read"));
}

#[test]
fn file_count_budget_is_enforced_and_noted_in_the_rendering() {
    let workspace =
        workspace(&[("AGENTS.md", "one\n"), ("CLAUDE.md", "two\n"), ("HARNESS.md", "three\n")]);
    for i in 0..5 {
        write(workspace.path(), &format!(".harness/rules/r{i}.md"), "rule\n");
    }
    let limits =
        InstructionLimits { max_files: 2, max_rules_per_dir: 3, ..InstructionLimits::default() };
    let (instructions, diagnostics) =
        Instructions::load_with_limits(workspace.path(), workspace.path(), None, limits);
    assert_eq!(instructions.files.len(), 2);
    assert!(instructions.truncated);
    assert_eq!(diagnostics.iter().filter(|d| d.message.contains("budget reached")).count(), 1);
    assert!(diagnostics.iter().any(|d| d.message.contains("only the first 3 rule files")));
    assert!(
        instructions
            .render()
            .ends_with("[more instruction files were omitted: the size limit was reached]\n")
    );
}

#[test]
fn binary_files_are_reported_not_injected() {
    let workspace = workspace(&[("AGENTS.md", "ok\n")]);
    fs::write(workspace.path().join("CLAUDE.md"), [0xff, 0xfe, 0xfd]).unwrap();
    let (instructions, diagnostics) = load(&workspace);
    assert_eq!(instructions.files.len(), 1);
    assert!(diagnostics[0].message.contains("cannot read"));
}
