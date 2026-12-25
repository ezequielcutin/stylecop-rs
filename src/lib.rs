mod config;
mod declarations;
mod layout;
mod lex;
mod ordering;
mod readability;
mod shape;
mod source;
mod spacing;
mod whitespace;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use config::{FileSettings, Severity};
use declarations::parse as parse_declarations;
use layout::layout_diagnostics;
use lex::lex;
use ordering::ordering_diagnostics;
use readability::readability_diagnostics;
use shape::shape_diagnostics;
use source::Source;
use spacing::spacing_diagnostics;
use whitespace::{Diagnostic, whitespace_diagnostics};

const SPACING_CATEGORY: &str = "stylecop.csharp.spacingrules";
const LAYOUT_CATEGORY: &str = "stylecop.csharp.layoutrules";
const ORDERING_CATEGORY: &str = "stylecop.csharp.orderingrules";
const READABILITY_CATEGORY: &str = "stylecop.csharp.readabilityrules";

/// True when `text` is an `.editorconfig` body that contains a StyleCop setting.
///
/// Recognized keys are the ones StyleCop.Analyzers documents in Configuration.md:
/// `stylecop.*`, `dotnet_diagnostic.SA<digits>`, and
/// `dotnet_analyzer_diagnostic.category-StyleCop.*`.
/// Shared editorconfig keys that StyleCop also reads, such as `indent_size`,
/// are not a StyleCop section.
pub fn stylecop_section_present(text: &str) -> bool {
    text.lines().any(line_has_stylecop_key)
}

/// One hardcoded diagnostic in the `file(line,column): warning SAxxxx: message` shape.
pub fn sample_diagnostic(path: &str) -> String {
    format!("{path}(1,1): warning SA0000: Sample diagnostic. No rules are implemented.")
}

/// Section line, then one diagnostic per line. Real runs do not print SA0000.
pub fn report(path: &Path) -> String {
    let present = editorconfig_text(path).is_some_and(|text| stylecop_section_present(&text));
    let section = if present { "present" } else { "absent" };
    let mut diagnostics = Vec::new();
    collect(path, &mut diagnostics);
    diagnostics.sort_by(|(left, _), (right, _)| {
        (&left.path, left.line, left.column, left.code, &left.message).cmp(&(
            &right.path,
            right.line,
            right.column,
            right.code,
            &right.message,
        ))
    });
    let mut out = format!("stylecop-section: {section}\n");
    for (diagnostic, severity) in diagnostics {
        out.push_str(&format!(
            "{}({},{}): {} {}: {}\n",
            diagnostic.path,
            diagnostic.line,
            diagnostic.column,
            severity.as_str(),
            diagnostic.code,
            diagnostic.message
        ));
    }
    out
}

fn collect(path: &Path, diagnostics: &mut Vec<(Diagnostic, Severity)>) {
    if path.is_dir() {
        let mut files = Vec::new();
        walk_cs(path, &mut files);
        files.sort();
        diagnostics.extend(analyze_files(&files).into_iter().flatten());
        return;
    }
    if path.extension().and_then(|ext| ext.to_str()) == Some("cs") {
        diagnostics.extend(analyze_file(path));
    }
}

/// The parser recurses once per nesting level. Spawned threads default to a 2 MB
/// stack, so deeply nested files that fit on the usual 8 MB main stack would abort.
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Analyzes files on a pool of workers; results come back in `files` order.
fn analyze_files(files: &[PathBuf]) -> Vec<Vec<(Diagnostic, Severity)>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(files.len());
    if workers <= 1 {
        return files.iter().map(|file| analyze_file(file)).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results = vec![Vec::new(); files.len()];
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                std::thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, || {
                        let mut done = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(file) = files.get(index) else {
                                break;
                            };
                            done.push((index, analyze_file(file)));
                        }
                        done
                    })
                    .expect("spawn analysis worker")
            })
            .collect();
        for handle in handles {
            for (index, found) in handle.join().unwrap() {
                results[index] = found;
            }
        }
    });
    results
}

fn walk_cs(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if name == "obj" || name == "bin" || name == ".git" {
                continue;
            }
            walk_cs(&path, files);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("cs") {
            files.push(path);
        }
    }
}

fn analyze_file(path: &Path) -> Vec<(Diagnostic, Severity)> {
    let Ok(source) = Source::read(path) else {
        return Vec::new();
    };
    if is_generated(path, &source.text) {
        return Vec::new();
    }
    let tokens = lex(&source.text);
    let settings = FileSettings::for_source(path);
    let path_text = path.display().to_string();
    let spacing = whitespace_diagnostics(&source, &tokens, &path_text, &settings)
        .into_iter()
        .chain(spacing_diagnostics(&source, &tokens, &path_text));
    let layout = layout_diagnostics(&source, &tokens, &path_text, &settings);
    let parsed = parse_declarations(&source, &tokens);
    let ordering = ordering_diagnostics(&source, &tokens, &path_text, &settings.ordering, &parsed);
    let readability = readability_diagnostics(&source, &tokens, &path_text);
    let shape = shape_diagnostics(&source, &tokens, &path_text, &parsed, source.utf8_bom);
    spacing
        .map(|diagnostic| (diagnostic, SPACING_CATEGORY))
        .chain(
            layout
                .into_iter()
                .map(|diagnostic| (diagnostic, LAYOUT_CATEGORY)),
        )
        .chain(
            ordering
                .into_iter()
                .map(|diagnostic| (diagnostic, ORDERING_CATEGORY)),
        )
        .chain(
            readability
                .into_iter()
                .map(|diagnostic| (diagnostic, READABILITY_CATEGORY)),
        )
        .chain(shape)
        .filter_map(|(diagnostic, category)| {
            let severity = settings.severity(diagnostic.code, category)?;
            Some((diagnostic, severity))
        })
        .collect()
}

fn is_generated(path: &Path, text: &str) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.starts_with("temporarygeneratedfile_")
        || name.ends_with(".designer.cs")
        || name.ends_with(".generated.cs")
        || name.ends_with(".g.cs")
        || name.ends_with(".g.i.cs")
    {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("<auto-generated") || lower.contains("<autogenerated")
}

fn editorconfig_text(path: &std::path::Path) -> Option<String> {
    let file = editorconfig_path(path)?;
    std::fs::read_to_string(file).ok()
}

fn editorconfig_path(path: &std::path::Path) -> Option<std::path::PathBuf> {
    if path.is_file() {
        if path.file_name().and_then(|name| name.to_str()) == Some(".editorconfig") {
            return Some(path.to_path_buf());
        }
        let sibling = path.parent()?.join(".editorconfig");
        return sibling.is_file().then_some(sibling);
    }
    let direct = path.join(".editorconfig");
    direct.is_file().then_some(direct)
}

fn line_has_stylecop_key(raw: &str) -> bool {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
        return false;
    }
    let Some((key, _)) = line.split_once('=') else {
        return false;
    };
    is_stylecop_key(key.trim())
}

fn is_stylecop_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("stylecop.")
        || diagnostic_id(&key, "dotnet_diagnostic.sa")
        || key.starts_with("dotnet_analyzer_diagnostic.category-stylecop.")
}

fn diagnostic_id(key: &str, prefix: &str) -> bool {
    let Some(rest) = key.strip_prefix(prefix) else {
        return false;
    };
    rest.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_editorconfig_keys_are_not_a_stylecop_section() {
        let text = "[*.cs]\nindent_size = 4\nindent_style = space\ndotnet_sort_system_directives_first = true\n";
        assert!(!stylecop_section_present(text));
    }

    #[test]
    fn stylecop_ordering_key_is_a_stylecop_section() {
        let text = "[*.cs]\nstylecop.ordering.elementOrder = kind, accessibility\n";
        assert!(stylecop_section_present(text));
    }

    #[test]
    fn sa_severity_key_is_a_stylecop_section() {
        let text = "dotnet_diagnostic.SA1027.severity = none\n";
        assert!(stylecop_section_present(text));
    }

    #[test]
    fn stylecop_category_severity_is_a_stylecop_section() {
        let text =
            "dotnet_analyzer_diagnostic.category-StyleCop.CSharp.OrderingRules.severity = none\n";
        assert!(stylecop_section_present(text));
    }

    #[test]
    fn sample_diagnostic_uses_file_line_column_code_and_message() {
        let line = sample_diagnostic("src/Widget.cs");
        assert_eq!(
            line,
            "src/Widget.cs(1,1): warning SA0000: Sample diagnostic. No rules are implemented."
        );
    }

    #[test]
    fn report_reads_editorconfig_beside_a_directory() {
        let dir = std::env::temp_dir().join(format!("stylecop-rs-report-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".editorconfig"),
            "[*.cs]\nstylecop.layout.newlineAtEndOfFile = require\n",
        )
        .unwrap();
        let text = report(&dir);
        assert!(text.starts_with("stylecop-section: present\n"), "{text}");
        assert!(!text.contains("SA0000"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn report_without_editorconfig_does_not_invent_a_sample() {
        let dir = std::env::temp_dir().join(format!("stylecop-rs-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = report(&dir);
        assert_eq!(text, "stylecop-section: absent\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn report_is_stable_across_parallel_runs_and_follows_path_order() {
        let dir = std::env::temp_dir().join(format!("stylecop-rs-parallel-{}", std::process::id()));
        let names = [
            "a/One.cs",
            "a/b/Two.cs",
            "c/Three.cs",
            "Four.cs",
            "d/e/f/Five.cs",
        ];
        for name in names {
            let file = dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "class C\n{\n\tint x; \n}\n").unwrap();
        }
        let first = report(&dir);
        for _ in 0..5 {
            assert_eq!(report(&dir), first);
        }
        let mut sorted: Vec<_> = names.iter().map(|name| dir.join(name)).collect();
        sorted.sort();
        let mut at = 0;
        for file in sorted {
            let needle = format!("{}(", file.display());
            let found = first[at..].find(&needle);
            assert!(
                found.is_some(),
                "{} missing or out of order:\n{first}",
                file.display()
            );
            at += found.unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deeply_nested_files_fit_on_worker_stacks() {
        let dir = std::env::temp_dir().join(format!("stylecop-rs-nested-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let depth = 4000;
        let nested = "class C { ".repeat(depth) + &"} ".repeat(depth);
        // Two files, so the directory run uses workers.
        std::fs::write(dir.join("A.cs"), nested).unwrap();
        std::fs::write(dir.join("B.cs"), "class D { }\n").unwrap();
        let text = report(&dir);
        assert!(text.contains("B.cs("), "{}", &text[..text.len().min(200)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
