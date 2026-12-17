//! The Citrus language (docs/design/language.md): Rust-like items with typed
//! bodies. Files are parsed and checked (names, types, phases) before
//! anything runs; they compile into the project model (src/model.rs), and a
//! check's body runs through `Work::Script` in the check's worker.

pub mod ast;
pub mod cargo;
pub mod check;
pub mod compile;
pub mod hrs;
pub mod hrust_config;
pub mod interp;
pub mod layout;
pub mod lexer;
pub mod make;
pub mod parser;
pub mod tools;
pub mod web;

use std::fmt;
use std::path::PathBuf;

/// A byte range in one of the loaded files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Span {
    pub file: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Error {
    pub message: String,
    pub span: Span,
    pub help: Option<String>,
}

impl Error {
    pub fn at(span: Span, message: impl Into<String>) -> Error {
        Error {
            message: message.into(),
            span,
            help: None,
        }
    }

    pub fn help(mut self, help: impl Into<String>) -> Error {
        self.help = Some(help.into());
        self
    }
}

/// Loaded source files, for spans → `file:line:column` and excerpts.
#[derive(Debug, Default, Clone)]
pub struct Sources {
    pub files: Vec<(PathBuf, String)>,
}

impl Sources {
    pub fn add(&mut self, path: PathBuf, text: String) -> usize {
        self.files.push((path, text));
        self.files.len() - 1
    }

    /// (path, 1-based line, 1-based column)
    pub fn locate(&self, span: Span) -> (String, usize, usize) {
        let Some((path, text)) = self.files.get(span.file) else {
            return ("?".into(), 0, 0);
        };
        let before = &text[..span.start.min(text.len())];
        let line = before.matches('\n').count() + 1;
        let column = before
            .rsplit('\n')
            .next()
            .map_or(0, |tail| tail.chars().count())
            + 1;
        (path.display().to_string(), line, column)
    }

    /// `error: …` with the source line and a caret under the span.
    pub fn render(&self, error: &Error) -> String {
        let (path, line, column) = self.locate(error.span);
        let mut out = format!("error: {}\n  --> {path}:{line}:{column}\n", error.message);
        if let Some((_, text)) = self.files.get(error.span.file)
            && let Some(source_line) = text.lines().nth(line.saturating_sub(1))
        {
            let width = line.to_string().len();
            let length = text[error.span.start.min(text.len())..error.span.end.min(text.len())]
                .chars()
                .count()
                .max(1);
            let length = length.min(
                source_line
                    .chars()
                    .count()
                    .saturating_sub(column - 1)
                    .max(1),
            );
            out.push_str(&format!(
                "{:width$} |\n{line} | {source_line}\n{:width$} | {}{}\n",
                "",
                "",
                " ".repeat(column - 1),
                "^".repeat(length)
            ));
        }
        if let Some(help) = &error.help {
            out.push_str(&format!("help: {help}\n"));
        }
        out
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

/// Closest known name, for "did you mean" hints.
pub fn suggest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<String> {
    let distance = |a: &str, b: &str| {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for i in 1..=a.len() {
            let mut previous = row[0];
            row[0] = i;
            for j in 1..=b.len() {
                let current = row[j];
                row[j] = (row[j] + 1)
                    .min(row[j - 1] + 1)
                    .min(previous + usize::from(a[i - 1] != b[j - 1]));
                previous = current;
            }
        }
        row[b.len()]
    };
    known
        .map(|candidate| (distance(name, candidate), candidate))
        .filter(|(score, _)| *score <= 2.max(name.len() / 3))
        .min()
        .map(|(_, candidate)| candidate.to_owned())
}

use std::path::Path;

#[cfg(test)]
use crate::model::Project;
use ast::{ItemKind, Program};

/// `#![citrus(2)]` is the first line that is not blank or a comment.
pub fn is_v2(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("//"))
        .is_some_and(|line| line.replace(' ', "") == "#![citrus(2)]")
}

fn read(root: &Path, relative: &str, revision: Option<&str>) -> Option<String> {
    match revision {
        // A path outside the sparse checkout is listed but absent on disk:
        // its index copy is the source (17.12: a release from a fresh sparse
        // worktree missed crates/clyer).
        None => std::fs::read_to_string(root.join(relative)).ok().or_else(|| {
            if root.join(relative).exists() {
                return None;
            }
            // Only a skip-worktree entry (`S`): a file deleted in the
            // worktree stays absent.
            let flags = crate::repo::git()
                .arg("-C")
                .arg(root)
                .args(["ls-files", "-v", "--", relative])
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            if !flags.stdout.starts_with(b"S ") {
                return None;
            }
            crate::repo::git()
                .arg("-C")
                .arg(root)
                .args(["show", &format!(":{relative}")])
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        }),
        Some(revision) => crate::repo::git()
            .arg("-C")
            .arg(root)
            .args(["show", &format!("{revision}:{relative}")])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned()),
    }
}

/// The configuration files: `citrus.ci`, or `.citrus/*.ci` (project.ci first).
/// The configuration files of the project at `root`, in load order.
pub fn config_files(root: &Path) -> Vec<String> {
    let entry = if root.join("citrus.ci").exists() {
        "citrus.ci"
    } else {
        ".citrus"
    };
    files(root, entry, None)
        .into_iter()
        .filter(|file| root.join(file).is_file())
        .collect()
}

pub(super) fn files(root: &Path, entry: &str, revision: Option<&str>) -> Vec<String> {
    if entry != ".citrus" {
        return vec![entry.to_owned()];
    }
    let listed = match revision {
        None => std::fs::read_dir(root.join(".citrus"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| format!(".citrus/{}", entry.file_name().to_string_lossy()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        Some(revision) => crate::repo::git()
            .arg("-C")
            .arg(root)
            .args(["ls-tree", "--name-only", &format!("{revision}:.citrus")])
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(|name| format!(".citrus/{name}"))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let mut files: Vec<String> = listed
        .into_iter()
        .filter(|path| path.ends_with(".ci"))
        .collect();
    files.sort_by_key(|path| (path != ".citrus/project.ci", path.clone()));
    files
}

/// Parse and check every file.
pub fn parse(
    root: &Path,
    entry: &str,
    revision: Option<&str>,
) -> Result<(Program, Sources), (Error, Sources)> {
    let mut sources = Sources::default();
    let mut program = Program::default();
    for relative in files(root, entry, revision) {
        let Some(text) = read(root, &relative, revision) else {
            continue;
        };
        let file = sources.add(relative.clone().into(), text.clone());
        if !is_v2(&text) {
            let error = Error::at(Span { file, start: 0, end: text.find('\n').unwrap_or(text.len()) }, "a .ci file starts with `#![citrus(2)]`")
                .help(if text.trim_start().starts_with("citrus 1") {
                    "this is the old configuration language; rewrite it in the current one (docs/design/language.md)"
                } else {
                    "add `#![citrus(2)]` as its first line"
                });
            return Err((error, sources));
        }
        if let Err(error) = parser::parse_file(file, &text, &mut program) {
            return Err((error, sources));
        }
    }
    if let Err(error) = check::check(&program) {
        return Err((error, sources));
    }
    Ok((program, sources))
}

/// The project model of a v2 configuration.
#[cfg(test)]
pub fn load(
    root: &Path,
    entry: &str,
    revision: Option<&str>,
) -> Result<(Project, Sources), String> {
    let (program, sources) =
        parse(root, entry, revision).map_err(|(error, sources)| sources.render(&error))?;
    compile::compile(&program, &sources, root, revision, false)
        .map(|project| (project, sources.clone()))
        .map_err(|error| sources.render(&error))
}

/// One `#[test]` function's outcome: its name and the rendered failure.
pub struct TestOutcome {
    pub name: String,
    pub failure: Option<String>,
}

pub(crate) fn find_body<'a>(
    program: &'a Program,
    kind: &str,
    name: &str,
) -> Option<(&'a ast::Block, Option<String>)> {
    for item in &program.items {
        match (&item.kind, kind) {
            (ItemKind::Check { body }, "check") | (ItemKind::Task { body }, "task")
                if compile::dash(&item.name) == name =>
            {
                return Some((body, None));
            }
            (ItemKind::Group { items }, "check") => {
                for inner in items {
                    if let ItemKind::Check { body } = &inner.kind
                        && compile::member_name(&item.name, &inner.name) == name
                    {
                        return Some((body, None));
                    }
                }
            }
            (
                ItemKind::Service { start, ready, stop },
                "service-start" | "service-ready" | "service-stop",
            ) if compile::dash(&item.name) == name => {
                let body = match kind {
                    "service-start" => start,
                    "service-ready" => ready,
                    _ => stop,
                };
                if let Some(body) = body {
                    return Some((body, None));
                }
            }
            (ItemKind::Release { steps, rollback }, "step" | "rollback") => {
                let (release, step) = name.split_once(':').unwrap_or((name, "rollback"));
                if compile::dash(&item.name) != release {
                    continue;
                }
                let decl = if kind == "rollback" {
                    rollback.as_ref()
                } else {
                    steps.iter().find(|decl| compile::dash(&decl.name) == step)
                };
                if let Some(decl) = decl {
                    return Some((
                        &decl.body,
                        decl.param.as_ref().map(|param| param.name.clone()),
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod sparse_tests {
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn read_takes_the_index_copy_outside_the_sparse_checkout() {
        let dir = std::env::temp_dir().join(format!("citrus-sparse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("crates/a")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(dir.join("docs/x.md"), "x\n").unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        git(&dir, &["sparse-checkout", "set", "--no-cone", "/*", "!/*/", "/docs/"]);
        assert!(!dir.join("crates/a/Cargo.toml").exists());
        let text = super::read(&dir, "crates/a/Cargo.toml", None).unwrap();
        assert!(text.contains("name = \"a\""));
        // A file deleted in a full checkout stays absent.
        std::fs::remove_file(dir.join("docs/x.md")).unwrap();
        assert_eq!(super::read(&dir, "docs/x.md", None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
