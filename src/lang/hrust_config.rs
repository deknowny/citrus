//! Load declarations from a root citrus.hrs without running any check commands.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use hrust::engine::{Engine, HostType, HostValue};

use super::ast::{Attr, Block, Expr, Item, ItemKind, Program, Stmt, StrPart};
use super::{Error, Sources, Span, compile, hrs, parser};
use crate::model::Project;

pub const FILE: &str = "citrus.hrs";

#[derive(Default)]
struct Registry {
    declarations: Vec<Declaration>,
    registered_bytes: usize,
    default_cache: Option<bool>,
}

struct Declaration {
    name: String,
    kind: Kind,
    description: Option<String>,
    paths: Vec<String>,
    reads: Vec<String>,
    cache: Option<bool>,
    env: Vec<(String, String)>,
    profiles: Vec<usize>,
    needs: Vec<usize>,
}

enum Entry {
    Command(String),
    Body { script: String, timeout: u64 },
}

enum Kind {
    Task {
        commands: Vec<Entry>,
    },
    Group,
    Profile,
    Service {
        start: Vec<Entry>,
        ready: Vec<Entry>,
        stop: Vec<Entry>,
        limit: Option<i64>,
        requires: Vec<String>,
    },
    Check {
        group: Option<usize>,
        touched: Option<Vec<String>>,
        commands: Vec<Entry>,
    },
}

impl Declaration {
    fn entries(&mut self, phase: &str) -> Result<&mut Vec<Entry>, String> {
        match (&mut self.kind, phase) {
            (Kind::Check { commands, .. } | Kind::Task { commands }, "command") => Ok(commands),
            (Kind::Service { start, .. }, "start") => Ok(start),
            (Kind::Service { ready, .. }, "ready") => Ok(ready),
            (Kind::Service { stop, .. }, "stop") => Ok(stop),
            (_, "command") => Err(format!("`{}` is not a check or task", self.name)),
            _ => Err(format!("`{}` is not a service", self.name)),
        }
    }
}

impl Registry {
    fn declare(&mut self, name: &str, kind: Kind) -> Result<HostValue, String> {
        if !crate::manifest::valid_name(name) || name.contains('.') {
            return Err(format!("invalid declaration name `{name}`"));
        }
        let handle = self.declarations.len() as i64;
        self.declarations.push(Declaration {
            name: name.to_owned(),
            kind,
            description: None,
            paths: Vec::new(),
            reads: Vec::new(),
            cache: None,
            env: Vec::new(),
            profiles: Vec::new(),
            needs: Vec::new(),
        });
        Ok(HostValue::Int(handle))
    }

    fn target(&mut self, handle: i64) -> Result<&mut Declaration, String> {
        let item = self.get(handle)?;
        if !matches!(item.kind, Kind::Group | Kind::Check { .. }) {
            return Err(format!("`{}` is not a check or group", item.name));
        }
        Ok(item)
    }

    fn index(&self, handle: i64) -> Result<usize, String> {
        usize::try_from(handle)
            .ok()
            .filter(|&index| index < self.declarations.len())
            .ok_or_else(|| format!("unknown declaration handle {handle}"))
    }

    fn get(&mut self, handle: i64) -> Result<&mut Declaration, String> {
        let index = self.index(handle)?;
        Ok(&mut self.declarations[index])
    }
}

/// Account for the host registry separately from the VM's memory limit.
fn register(
    engine: &mut Engine,
    registry: &Arc<Mutex<Registry>>,
    name: &str,
    params: &[HostType],
    ret: HostType,
    apply: impl Fn(&mut Registry, &[HostValue]) -> Result<HostValue, String> + Send + Sync + 'static,
) {
    let registry = registry.clone();
    engine.register_fn(name, params, ret, move |args| {
        let mut registry = registry.lock().map_err(|error| error.to_string())?;
        let bytes = 128
            + args
                .iter()
                .map(|arg| match arg {
                    HostValue::Str(text) => text.len(),
                    HostValue::Strs(list) => list.iter().map(|text| 32 + text.len()).sum(),
                    _ => 0,
                })
                .sum::<usize>();
        if registry.registered_bytes + bytes > 8 << 20 {
            return Err("configuration declaration budget exceeded".to_owned());
        }
        registry.registered_bytes += bytes;
        apply(&mut registry, args)
    });
}

fn evaluate(source: &str, read: &hrust::SourceReader) -> Result<Registry, String> {
    use HostType::{Bool, Int, Str, Strs, Unit};

    let registry = Arc::new(Mutex::new(Registry::default()));
    let mut engine = Engine::new();
    engine
        .fuel(1_000_000)
        .memory(32 << 20)
        .timeout(Duration::from_secs(2));
    for name in [
        "ci::check",
        "ci::group",
        "ci::profile",
        "ci::service",
        "ci::task",
    ] {
        register(&mut engine, &registry, name, &[Str], Int, move |r, args| {
            let [HostValue::Str(item)] = args else {
                unreachable!("host signature")
            };
            let kind = match name {
                "ci::check" => Kind::Check {
                    group: None,
                    touched: None,
                    commands: Vec::new(),
                },
                "ci::group" => Kind::Group,
                "ci::profile" => Kind::Profile,
                "ci::task" => Kind::Task {
                    commands: Vec::new(),
                },
                _ => Kind::Service {
                    start: Vec::new(),
                    ready: Vec::new(),
                    stop: Vec::new(),
                    limit: None,
                    requires: Vec::new(),
                },
            };
            r.declare(item, kind)
        });
    }
    register(
        &mut engine,
        &registry,
        "ci::in_group",
        &[Int, Int],
        Unit,
        |r, args| {
            let [HostValue::Int(check), HostValue::Int(group)] = args else {
                unreachable!("host signature")
            };
            let index = r.index(*group)?;
            if !matches!(r.declarations[index].kind, Kind::Group) {
                return Err(format!("handle {group} is not a group"));
            }
            let check = r.get(*check)?;
            let Kind::Check { group, .. } = &mut check.kind else {
                return Err(format!("`{}` is not a check", check.name));
            };
            if group.is_some() {
                return Err(format!("check `{}` already belongs to a group", check.name));
            }
            *group = Some(index);
            Ok(HostValue::Unit)
        },
    );
    register(
        &mut engine,
        &registry,
        "ci::describe",
        &[Int, Str],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Str(text)] = args else {
                unreachable!("host signature")
            };
            r.get(*handle)?.description = Some(text.clone());
            Ok(HostValue::Unit)
        },
    );
    for name in ["ci::paths", "ci::reads"] {
        register(
            &mut engine,
            &registry,
            name,
            &[Int, Strs],
            Unit,
            move |r, args| {
                let [HostValue::Int(handle), HostValue::Strs(globs)] = args else {
                    unreachable!("host signature")
                };
                let item = r.target(*handle)?;
                let paths = if name == "ci::paths" {
                    &mut item.paths
                } else {
                    &mut item.reads
                };
                paths.extend(globs.iter().cloned());
                Ok(HostValue::Unit)
            },
        );
    }
    register(
        &mut engine,
        &registry,
        "ci::cache",
        &[Int, Bool],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Bool(cache)] = args else {
                unreachable!("host signature")
            };
            r.target(*handle)?.cache = Some(*cache);
            Ok(HostValue::Unit)
        },
    );
    register(
        &mut engine,
        &registry,
        "ci::when_touched",
        &[Int, Strs],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Strs(globs)] = args else {
                unreachable!("host signature")
            };
            let check = r.get(*handle)?;
            let Kind::Check { touched, .. } = &mut check.kind else {
                return Err(format!("`{}` is not a check", check.name));
            };
            crate::manifest::GlobList::new(globs).map_err(|error| error.to_string())?;
            *touched = Some(globs.clone());
            Ok(HostValue::Unit)
        },
    );
    register(
        &mut engine,
        &registry,
        "ci::command",
        &[Int, Str],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Str(command)] = args else {
                unreachable!("host signature")
            };
            r.get(*handle)?
                .entries("command")?
                .push(Entry::Command(command.clone()));
            Ok(HostValue::Unit)
        },
    );

    register(
        &mut engine,
        &registry,
        "ci::default_cache",
        &[Bool],
        Unit,
        |r, args| {
            let [HostValue::Bool(cache)] = args else {
                unreachable!("host signature")
            };
            r.default_cache = Some(*cache);
            Ok(HostValue::Unit)
        },
    );
    for name in ["ci::in_profile", "ci::needs"] {
        register(
            &mut engine,
            &registry,
            name,
            &[Int, Int],
            Unit,
            move |r, args| {
                let [HostValue::Int(target), HostValue::Int(reference)] = args else {
                    unreachable!("host signature")
                };
                let index = r.index(*reference)?;
                let is_profile = name == "ci::in_profile";
                let item = &r.declarations[index];
                match (is_profile, &item.kind) {
                    (true, Kind::Profile) | (false, Kind::Service { .. }) => {}
                    (true, _) => return Err(format!("`{}` is not a profile", item.name)),
                    (false, _) => return Err(format!("`{}` is not a service", item.name)),
                }
                let target = r.target(*target)?;
                let references = if is_profile {
                    &mut target.profiles
                } else {
                    &mut target.needs
                };
                if !references.contains(&index) {
                    references.push(index);
                }
                Ok(HostValue::Unit)
            },
        );
    }
    register(
        &mut engine,
        &registry,
        "ci::env",
        &[Int, Str, Str],
        Unit,
        |r, args| {
            let [
                HostValue::Int(handle),
                HostValue::Str(key),
                HostValue::Str(value),
            ] = args
            else {
                unreachable!("host signature")
            };
            let item = r.get(*handle)?;
            if key.is_empty()
                || key == "@env_file"
                || key.contains(['=', '\0'])
                || value.contains('\0')
            {
                return Err(format!("invalid environment entry `{key}`"));
            }
            item.env.push((key.clone(), value.clone()));
            Ok(HostValue::Unit)
        },
    );
    for name in ["ci::start", "ci::ready", "ci::stop"] {
        register(
            &mut engine,
            &registry,
            name,
            &[Int, Str],
            Unit,
            move |r, args| {
                let [HostValue::Int(handle), HostValue::Str(command)] = args else {
                    unreachable!("host signature")
                };
                r.get(*handle)?
                    .entries(&name[4..])?
                    .push(Entry::Command(command.clone()));
                Ok(HostValue::Unit)
            },
        );
    }
    register(
        &mut engine,
        &registry,
        "ci::limit",
        &[Int, Int],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Int(value)] = args else {
                unreachable!("host signature")
            };
            let item = r.get(*handle)?;
            let Kind::Service { limit, .. } = &mut item.kind else {
                return Err(format!("`{}` is not a service", item.name));
            };
            if *value <= 0 {
                return Err("a service limit must be positive".to_owned());
            }
            *limit = Some(*value);
            Ok(HostValue::Unit)
        },
    );
    register(
        &mut engine,
        &registry,
        "ci::requires",
        &[Int, Strs],
        Unit,
        |r, args| {
            let [HostValue::Int(handle), HostValue::Strs(labels)] = args else {
                unreachable!("host signature")
            };
            let item = r.get(*handle)?;
            let Kind::Service { requires, .. } = &mut item.kind else {
                return Err(format!("`{}` is not a service", item.name));
            };
            requires.extend(labels.iter().cloned());
            Ok(HostValue::Unit)
        },
    );

    for (name, phase) in [
        ("ci::body", "command"),
        ("ci::start_body", "start"),
        ("ci::ready_body", "ready"),
        ("ci::stop_body", "stop"),
    ] {
        register(
            &mut engine,
            &registry,
            name,
            &[Int, Str, Int],
            Unit,
            move |r, args| {
                let [
                    HostValue::Int(handle),
                    HostValue::Str(script),
                    HostValue::Int(timeout),
                ] = args
                else {
                    unreachable!("host signature");
                };
                if *timeout <= 0 {
                    return Err("a body timeout must be positive".to_owned());
                }
                r.get(*handle)?.entries(phase)?.push(Entry::Body {
                    script: script.clone(),
                    timeout: *timeout as u64,
                });
                Ok(HostValue::Unit)
            },
        );
    }

    let script = engine
        .compile_with(source, FILE, read)
        .map_err(|diag| diag.render(FILE))?;
    let outcome = engine.run(&script, &[]);
    if outcome.code != 0 {
        return Err(format!(
            "error: {FILE} exited with {}\n{}",
            outcome.code, outcome.stderr
        ));
    }
    drop(script);
    drop(engine);
    Arc::try_unwrap(registry)
        .map_err(|_| "configuration registry is still in use".to_owned())?
        .into_inner()
        .map_err(|error| error.to_string())
}

fn program(
    registry: Registry,
    root: &Path,
    revision: Option<&str>,
    sources: &mut Sources,
) -> Result<Program, Error> {
    let span = Span::default();
    let mut names = BTreeSet::new();
    let mut reference_names = Vec::new();
    let mut items = Vec::new();
    let mut members = vec![Vec::new(); registry.declarations.len()];
    let attr = |name: &str, values: Vec<Expr>| Attr {
        name: name.to_owned(),
        args: values.into_iter().map(|expr| (None, expr)).collect(),
        span,
    };
    let text = |value| Expr::Str(vec![StrPart::Lit(value)], span);
    let strings = |values: Vec<String>| values.into_iter().map(text).collect();

    for declaration in &registry.declarations {
        let name = match declaration.kind {
            Kind::Check {
                group: Some(index), ..
            } => compile::member_name(&registry.declarations[index].name, &declaration.name),
            _ => compile::dash(&declaration.name),
        };
        reference_names.push(declaration.name.clone());
        if !names.insert(name.clone()) {
            return Err(Error::at(span, format!("duplicate declaration `{name}`")));
        }
    }

    let references = |handles: Vec<usize>| {
        handles
            .into_iter()
            .map(|index| Expr::Path(vec![reference_names[index].clone()], span))
            .collect()
    };
    let mut body = |entries: Vec<Entry>| lower_body(entries, root, revision, sources, span);

    for (index, declaration) in registry.declarations.into_iter().enumerate() {
        let mut attrs = vec![
            attr("paths", strings(declaration.paths)),
            attr("reads", strings(declaration.reads)),
            attr("profile", references(declaration.profiles)),
            attr("needs", references(declaration.needs)),
            Attr {
                name: "env".to_owned(),
                args: declaration
                    .env
                    .into_iter()
                    .map(|(key, value)| (Some(key), text(value)))
                    .collect(),
                span,
            },
        ];
        if let Some(cache) = declaration.cache {
            attrs.push(attr("cache", vec![Expr::Bool(cache, span)]));
        }
        let (kind, group) = match declaration.kind {
            Kind::Group => (ItemKind::Group { items: Vec::new() }, None),
            Kind::Profile => (ItemKind::Profile, None),
            Kind::Task { commands } => (
                ItemKind::Task {
                    body: body(commands)?,
                },
                None,
            ),
            Kind::Service {
                start,
                ready,
                stop,
                limit,
                requires,
            } => {
                if let Some(limit) = limit {
                    attrs.push(attr("limit", vec![Expr::Int(limit, span)]));
                }
                attrs.push(Attr {
                    name: "meta".to_owned(),
                    args: vec![(
                        Some("requires".to_owned()),
                        Expr::List(strings(requires), span),
                    )],
                    span,
                });
                let mut phase =
                    |entries: Vec<Entry>| (!entries.is_empty()).then(|| body(entries)).transpose();
                (
                    ItemKind::Service {
                        start: phase(start)?,
                        ready: phase(ready)?,
                        stop: phase(stop)?,
                    },
                    None,
                )
            }
            Kind::Check {
                group,
                touched,
                commands,
            } => {
                if let Some(globs) = touched {
                    attrs.push(attr(
                        "when",
                        vec![Expr::Call {
                            callee: Box::new(Expr::Path(vec!["touched".to_owned()], span)),
                            args: vec![Expr::List(strings(globs), span)],
                            span,
                        }],
                    ));
                }
                (
                    ItemKind::Check {
                        body: body(commands)?,
                    },
                    group,
                )
            }
        };
        let item = Item {
            name: declaration.name,
            name_span: span,
            doc: declaration.description,
            attrs,
            kind,
            span,
        };
        match group {
            Some(group) => members[group].push(item),
            None => items.push((index, item)),
        }
    }
    let items = items
        .into_iter()
        .map(|(index, mut item)| {
            if let ItemKind::Group { items } = &mut item.kind {
                *items = std::mem::take(&mut members[index]);
            }
            item
        })
        .collect();
    Ok(Program {
        items,
        inner: registry
            .default_cache
            .into_iter()
            .map(|cache| attr("cache", vec![Expr::Bool(cache, span)]))
            .collect(),
    })
}

pub fn load(root: &Path, revision: Option<&str>) -> Result<(Project, Sources), String> {
    let source = read_source(root, revision, Path::new(FILE))?;
    let checkout = root.to_path_buf();
    let rev = revision.map(str::to_owned);
    let (registry, mut sources) = std::thread::Builder::new()
        .name("hrust-config".into())
        .stack_size(256 << 20)
        .spawn(move || {
            let modules = std::cell::RefCell::new(std::collections::BTreeMap::new());
            let registry = evaluate(&source, &|path| {
                let text = read_source(&checkout, rev.as_deref(), path).ok()?;
                modules
                    .borrow_mut()
                    .insert(path.to_path_buf(), text.clone());
                Some(text)
            })?;
            let mut sources = Sources::default();
            sources.add(FILE.into(), source);
            sources.files.extend(modules.into_inner());
            Ok::<_, String>((registry, sources))
        })
        .map_err(|error| format!("cannot start the hrust configuration thread: {error}"))?
        .join()
        .map_err(|_| format!("{FILE}: the hrust configuration thread panicked"))??;
    let program =
        program(registry, root, revision, &mut sources).map_err(|error| sources.render(&error))?;
    let project = compile::compile(&program, &sources, root, revision, true)
        .map_err(|error| sources.render(&error))?;
    Ok((project, sources))
}

fn read_source(root: &Path, revision: Option<&str>, path: &Path) -> Result<String, String> {
    if path
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(format!(
            "{}: expected a checkout-relative source path",
            path.display()
        ));
    }
    let name = path.to_str().ok_or("source path is not UTF-8")?;
    if let Some(revision) = revision {
        let bytes = crate::repo::git()
            .current_dir(root)
            .args(["show", &format!("{revision}:{name}")])
            .output()
            .map_err(|error| error.to_string())?;
        if !bytes.status.success() {
            return Err(format!(
                "{name} at {revision}: {}",
                String::from_utf8_lossy(&bytes.stderr)
            ));
        }
        String::from_utf8(bytes.stdout).map_err(|error| format!("{name}: {error}"))
    } else {
        std::fs::read_to_string(hrs::inside(root, name)?)
            .map_err(|error| format!("{name}: {error}"))
    }
}

fn lower_body(
    entries: Vec<Entry>,
    root: &Path,
    revision: Option<&str>,
    sources: &mut Sources,
    span: Span,
) -> Result<Block, Error> {
    let stmts = entries
        .into_iter()
        .map(|entry| {
            let expr = match entry {
                Entry::Command(command) => parser::static_command(command, span)?,
                Entry::Body { script, timeout } => {
                    let source = read_source(root, revision, Path::new(&script))
                        .map_err(|error| Error::at(span, error))?;
                    let script_name = script.clone();
                    let root = root.to_path_buf();
                    let revision = revision.map(str::to_owned);
                    let graph = std::thread::Builder::new()
                        .stack_size(256 << 20)
                        .spawn(move || {
                            let mut engine = hrs::engine(
                                &root,
                                &[],
                                Duration::from_secs(timeout),
                                Arc::default(),
                            )?;
                            hrs::register_args(&mut engine, Vec::new());
                            let modules =
                                std::cell::RefCell::new(std::collections::BTreeMap::new());
                            engine
                                .compile_with(&source, &script_name, &|path| {
                                    let text =
                                        read_source(&root, revision.as_deref(), path).ok()?;
                                    modules
                                        .borrow_mut()
                                        .insert(path.to_path_buf(), text.clone());
                                    Some(text)
                                })
                                .map_err(|diag| diag.render(&script_name))?;
                            let mut modules = modules.into_inner();
                            modules.insert(script_name.into(), source);
                            Ok::<_, String>(modules)
                        })
                        .map_err(|error| Error::at(span, error.to_string()))?
                        .join()
                        .map_err(|_| Error::at(span, "the hrust body compiler panicked"))?
                        .map_err(|error| Error::at(span, error))?;
                    let mut digest = Sha256::new();
                    for (path, text) in graph {
                        digest.update(path.as_os_str().as_encoded_bytes());
                        digest.update([0]);
                        digest.update(Sha256::digest(&text));
                        if !sources.files.iter().any(|(known, _)| *known == path) {
                            sources.add(path, text);
                        }
                    }
                    Expr::HrustBody {
                        script,
                        timeout,
                        digest: hex::encode(digest.finalize()),
                        span,
                    }
                }
            };
            Ok(Stmt::Expr(expr))
        })
        .collect::<Result<_, Error>>()?;
    Ok(Block {
        stmts,
        tail: None,
        span,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_bodies_run_in_order_and_capture_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join(FILE),
            r#"
fn main() -> Result<(), String> {
    let task = ci::task("demo")?;
    ci::env(task, "MODE", "task")?;
    ci::command(task, "touch first")?;
    ci::body(task, "body.hrs", 5)?;
    ci::command(task, "touch last")?;
    Ok(())
}
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("body.hrs"),
            r#"
fn main() -> Result<(), String> {
    ci::read("first")?;
    assert_eq!(ci::var("MODE")?, "task");
    let argv = vec!["sh".to_string(), "-c".to_string(), "printf '%s' \"$MODE\"".to_string()];
    let output = ci::exec_env(argv, vec!["MODE=override".to_string()], 2)?;
    assert_eq!(output[0], "0");
    assert_eq!(output[1], "override");
    ci::status("fail", "intentional failure")?;
    Ok(())
}
"#,
        )
        .unwrap();
        let (project, _) = load(root, None).unwrap();
        assert!(!root.join("first").exists());
        let steps = &project.tasks[0].steps;
        assert_eq!(steps.len(), 3);
        assert_eq!(crate::model::execute(&steps[0], root, true).unwrap(), 0);
        assert_eq!(crate::model::execute(&steps[1], root, true).unwrap(), 1);
        assert!(!root.join("last").exists());
    }
}
