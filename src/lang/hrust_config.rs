//! Load declarations from a root citrus.hrs without running any check commands.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hrust::engine::{Engine, HostType, HostValue};

use super::ast::{Attr, Block, Expr, Item, ItemKind, Program, Stmt, StrPart};
use super::{Error, Sources, Span, compile, hrs, parser};
use crate::model::Project;

pub const FILE: &str = "citrus.hrs";

#[derive(Default)]
struct Registry {
    declarations: Vec<Declaration>,
    registered_bytes: usize,
}

struct Declaration {
    name: String,
    kind: Kind,
    description: Option<String>,
    paths: Vec<String>,
    reads: Vec<String>,
    cache: Option<bool>,
}

enum Kind {
    Group,
    Check {
        group: Option<usize>,
        touched: Option<Vec<String>>,
        commands: Vec<String>,
    },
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
        });
        Ok(HostValue::Int(handle))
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

fn evaluate(source: &str) -> Result<Registry, String> {
    use HostType::{Bool, Int, Str, Strs, Unit};

    let registry = Arc::new(Mutex::new(Registry::default()));
    let mut engine = Engine::new();
    engine
        .fuel(1_000_000)
        .memory(32 << 20)
        .timeout(Duration::from_secs(2));
    register(
        &mut engine,
        &registry,
        "ci::check",
        &[Str],
        Int,
        |r, args| {
            let [HostValue::Str(name)] = args else {
                unreachable!("host signature")
            };
            r.declare(
                name,
                Kind::Check {
                    group: None,
                    touched: None,
                    commands: Vec::new(),
                },
            )
        },
    );
    register(
        &mut engine,
        &registry,
        "ci::group",
        &[Str],
        Int,
        |r, args| {
            let [HostValue::Str(name)] = args else {
                unreachable!("host signature")
            };
            r.declare(name, Kind::Group)
        },
    );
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
                let item = r.get(*handle)?;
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
            r.get(*handle)?.cache = Some(*cache);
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
            let check = r.get(*handle)?;
            let Kind::Check { commands, .. } = &mut check.kind else {
                return Err(format!("`{}` is not a check", check.name));
            };
            commands.push(command.clone());
            Ok(HostValue::Unit)
        },
    );

    let script = engine
        .compile(source, FILE)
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

fn program(registry: Registry) -> Result<Program, Error> {
    let span = Span::default();
    let mut names = BTreeSet::new();
    let mut items = Vec::new();
    let mut members = vec![Vec::new(); registry.declarations.len()];
    let attr = |name: &str, values: Vec<Expr>| Attr {
        name: name.to_owned(),
        args: values.into_iter().map(|expr| (None, expr)).collect(),
        span,
    };
    let strings = |values: Vec<String>| {
        values
            .into_iter()
            .map(|text| Expr::Str(vec![StrPart::Lit(text)], span))
            .collect()
    };

    for declaration in &registry.declarations {
        let name = match declaration.kind {
            Kind::Check {
                group: Some(index), ..
            } => compile::member_name(&registry.declarations[index].name, &declaration.name),
            _ => compile::dash(&declaration.name),
        };
        if !names.insert(name.clone()) {
            return Err(Error::at(span, format!("duplicate declaration `{name}`")));
        }
    }

    for (index, declaration) in registry.declarations.into_iter().enumerate() {
        let mut attrs = vec![
            attr("paths", strings(declaration.paths)),
            attr("reads", strings(declaration.reads)),
        ];
        if let Some(cache) = declaration.cache {
            attrs.push(attr("cache", vec![Expr::Bool(cache, span)]));
        }
        let (kind, group) = match declaration.kind {
            Kind::Group => (ItemKind::Group { items: Vec::new() }, None),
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
                let stmts = commands
                    .into_iter()
                    .map(|command| parser::static_command(command, span).map(Stmt::Expr))
                    .collect::<Result<_, _>>()?;
                (
                    ItemKind::Check {
                        body: Block {
                            stmts,
                            tail: None,
                            span,
                        },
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
        ..Program::default()
    })
}

pub fn load(root: &Path, revision: Option<&str>) -> Result<(Project, Sources), String> {
    let source = match revision {
        Some(revision) => {
            let output = crate::repo::git()
                .arg("-C")
                .arg(root)
                .args(["show", &format!("{revision}:{FILE}")])
                .output()
                .map_err(|error| format!("{FILE} at {revision}: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "{FILE} at {revision}: {}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
            String::from_utf8(output.stdout).map_err(|error| format!("{FILE}: {error}"))?
        }
        None => std::fs::read_to_string(hrs::inside(root, FILE)?)
            .map_err(|error| format!("{FILE}: {error}"))?,
    };
    // Compile and run on the same large VM stack used by hrust check bodies.
    let (registry, source) = std::thread::Builder::new()
        .name("hrust-config".into())
        .stack_size(256 << 20)
        .spawn(move || evaluate(&source).map(|registry| (registry, source)))
        .map_err(|error| format!("cannot start the hrust configuration thread: {error}"))?
        .join()
        .map_err(|_| format!("{FILE}: the hrust configuration thread panicked"))??;
    let mut sources = Sources::default();
    sources.add(FILE.into(), source);
    let program = program(registry).map_err(|error| sources.render(&error))?;
    let project = compile::compile(&program, &sources, root, revision, true)
        .map_err(|error| sources.render(&error))?;
    Ok((project, sources))
}
