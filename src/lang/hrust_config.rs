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

enum Kind {
    Group,
    Profile,
    Service {
        start: Vec<String>,
        ready: Vec<String>,
        stop: Vec<String>,
        limit: Option<i64>,
        requires: Vec<String>,
    },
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

fn evaluate(source: &str) -> Result<Registry, String> {
    use HostType::{Bool, Int, Str, Strs, Unit};

    let registry = Arc::new(Mutex::new(Registry::default()));
    let mut engine = Engine::new();
    engine
        .fuel(1_000_000)
        .memory(32 << 20)
        .timeout(Duration::from_secs(2));
    for name in ["ci::check", "ci::group", "ci::profile", "ci::service"] {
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
            let check = r.get(*handle)?;
            let Kind::Check { commands, .. } = &mut check.kind else {
                return Err(format!("`{}` is not a check", check.name));
            };
            commands.push(command.clone());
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
            if matches!(item.kind, Kind::Service { .. }) {
                return Err(format!("`{}` is not a check, group, or profile", item.name));
            }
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
                let item = r.get(*handle)?;
                let Kind::Service {
                    start, ready, stop, ..
                } = &mut item.kind
                else {
                    return Err(format!("`{}` is not a service", item.name));
                };
                let phase = match name {
                    "ci::start" => start,
                    "ci::ready" => ready,
                    _ => stop,
                };
                phase.push(command.clone());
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
    let body = |commands: Vec<String>| -> Result<Block, Error> {
        let stmts = commands
            .into_iter()
            .map(|command| parser::static_command(command, span).map(Stmt::Expr))
            .collect::<Result<_, _>>()?;
        Ok(Block {
            stmts,
            tail: None,
            span,
        })
    };
    let phase = |commands: Vec<String>| (!commands.is_empty()).then(|| body(commands)).transpose();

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
