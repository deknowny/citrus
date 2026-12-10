//! Load declarations from a root citrus.hrs without running any check commands.

use std::collections::{BTreeMap, BTreeSet};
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
    delivery: Delivery,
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

    register_delivery(&mut engine, &registry);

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
    let (mut registry, mut sources) = std::thread::Builder::new()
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
    let delivery = std::mem::take(&mut registry.delivery);
    let program =
        program(registry, root, revision, &mut sources).map_err(|error| sources.render(&error))?;
    let mut project = compile::compile(&program, &sources, root, revision, true)
        .map_err(|error| sources.render(&error))?;
    delivery
        .lower(&mut project, root, revision, &mut sources)
        .map_err(|error| sources.render(&error))?;
    project.files = sources
        .files
        .iter()
        .map(|(path, _)| path.display().to_string())
        .collect();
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

#[derive(Default)]
struct Delivery {
    artifacts: BTreeMap<String, crate::deploy::Artifact>,
    environments: BTreeMap<String, Option<crate::deploy::Environment>>,
    releases: Vec<(String, Release)>,
    steps: Vec<(usize, ReleaseStep)>,
}

struct Release {
    unit: crate::release::Unit,
    rollback: Option<ReleaseStep>,
}

struct ReleaseStep {
    name: String,
    production: bool,
    run: Vec<Entry>,
    recover: Vec<Entry>,
}

impl ReleaseStep {
    fn new(name: String, production: bool) -> Self {
        Self {
            name,
            production,
            run: Vec::new(),
            recover: Vec::new(),
        }
    }

    fn lower(
        self,
        lower: &mut impl FnMut(Vec<Entry>) -> Result<Vec<crate::model::Work>, Error>,
    ) -> Result<crate::release::Step, Error> {
        Ok(crate::release::Step {
            name: self.name,
            production: self.production,
            run: lower(self.run)?,
            recover: if self.recover.is_empty() {
                Vec::new()
            } else {
                lower(self.recover)?
            },
        })
    }
}

impl Delivery {
    fn lower(
        self,
        project: &mut Project,
        root: &Path,
        revision: Option<&str>,
        sources: &mut Sources,
    ) -> Result<(), Error> {
        let span = Span::default();
        let mut releases = self.releases;
        let mut lower = |entries| {
            let body = lower_body(entries, root, revision, sources, span)?;
            let steps = compile::static_steps(&body, &[], "release step")?;
            Ok(steps
                .into_iter()
                .map(|step| {
                    let mut work = step.work;
                    if let crate::model::Work::Hrust { args, .. } = &mut work {
                        *args = compile::release_args();
                    }
                    work
                })
                .collect())
        };
        for (owner, step) in self.steps {
            releases[owner].1.unit.steps.push(step.lower(&mut lower)?);
        }
        for (name, mut release) in releases {
            release.unit.rollback = release
                .rollback
                .map(|step| step.lower(&mut lower))
                .transpose()?;
            release
                .unit
                .validate(&name)
                .map_err(|error| Error::at(span, error.to_string()))?;
            project.releases.insert(name, release.unit);
        }
        project.artifacts = self.artifacts;
        project.environments = self
            .environments
            .into_iter()
            .filter_map(|(name, env)| env.map(|env| (name, env)))
            .collect();
        Ok(())
    }

    fn release(&mut self, id: i64) -> Result<(usize, &mut Release), String> {
        let index = id
            .checked_neg()
            .and_then(|id| id.checked_sub(1))
            .filter(|id| id % 2 == 0)
            .map(|id| id as usize / 2)
            .ok_or_else(|| format!("unknown release handle {id}"))?;
        self.releases
            .get_mut(index)
            .map(|(_, release)| (index, release))
            .ok_or_else(|| format!("unknown release handle {id}"))
    }
}

fn delivery_name(name: &str) -> Result<String, String> {
    if !crate::manifest::valid_name(name) || name.contains('.') {
        return Err(format!("invalid delivery name `{name}`"));
    }
    Ok(compile::dash(name))
}

fn register_delivery(engine: &mut Engine, registry: &Arc<Mutex<Registry>>) {
    use HostType::{Bool, Int, Str, Strs, Unit};
    register(
        engine,
        registry,
        "ci::artifact",
        &[Str, Str],
        Unit,
        |r, args| {
            let [HostValue::Str(name), HostValue::Str(spec)] = args else {
                unreachable!("host signature")
            };
            let name = delivery_name(name)?;
            let artifact =
                serde_json::from_str(spec).map_err(|error| format!("artifact {name}: {error}"))?;
            if r.delivery
                .artifacts
                .insert(name.clone(), artifact)
                .is_some()
            {
                return Err(format!("duplicate artifact {name}"));
            }
            Ok(HostValue::Unit)
        },
    );
    register(
        engine,
        registry,
        "ci::environment",
        &[Str, Str],
        Unit,
        |r, args| {
            let [HostValue::Str(name), HostValue::Str(spec)] = args else {
                unreachable!("host signature")
            };
            let name = delivery_name(name)?;
            let env: Option<crate::deploy::Environment> = serde_json::from_str(spec)
                .map_err(|error| format!("environment {name}: {error}"))?;
            if let Some(env) = &env
                && env.provider != "kubernetes"
            {
                return Err(format!(
                    "environment {name}: unsupported provider {}",
                    env.provider
                ));
            }
            if r.delivery.environments.insert(name.clone(), env).is_some() {
                return Err(format!("duplicate environment {name}"));
            }
            Ok(HostValue::Unit)
        },
    );
    register(
        engine,
        registry,
        "ci::release",
        &[Str, Str, Str, Str],
        Int,
        |r, args| {
            let [
                HostValue::Str(name),
                HostValue::Str(env),
                HostValue::Str(description),
                HostValue::Str(checks),
            ] = args
            else {
                unreachable!("host signature")
            };
            let name = delivery_name(name)?;
            let environment = delivery_name(env)?;
            if r.delivery.releases.iter().any(|(known, _)| known == &name) {
                return Err(format!("duplicate release {name}"));
            }
            let id = -1 - 2 * r.delivery.releases.len() as i64;
            r.delivery.releases.push((
                name,
                Release {
                    unit: crate::release::Unit {
                        description: description.clone(),
                        environment,
                        checks: checks.clone(),
                        version: None,
                        steps: Vec::new(),
                        rollback: None,
                    },
                    rollback: None,
                },
            ));
            Ok(HostValue::Int(id))
        },
    );
    register(
        engine,
        registry,
        "ci::version",
        &[Int, Str, Strs],
        Unit,
        |r, args| {
            let [
                HostValue::Int(id),
                HostValue::Str(initial),
                HostValue::Strs(scope),
            ] = args
            else {
                unreachable!("host signature")
            };
            r.delivery.release(*id)?.1.unit.version = Some(crate::release::Version {
                initial: initial.clone(),
                scope: scope.clone(),
            });
            Ok(HostValue::Unit)
        },
    );
    register(
        engine,
        registry,
        "ci::step",
        &[Int, Str, Bool],
        Int,
        |r, args| {
            let [
                HostValue::Int(id),
                HostValue::Str(name),
                HostValue::Bool(prod),
            ] = args
            else {
                unreachable!("host signature")
            };
            let (owner, _) = r.delivery.release(*id)?;
            let handle = -2 - 2 * r.delivery.steps.len() as i64;
            r.delivery
                .steps
                .push((owner, ReleaseStep::new(delivery_name(name)?, *prod)));
            Ok(HostValue::Int(handle))
        },
    );
    for (name, lane) in [
        ("ci::step_command", "run"),
        ("ci::step_body", "run"),
        ("ci::recover_command", "recover"),
        ("ci::recover_body", "recover"),
        ("ci::rollback_command", "rollback"),
        ("ci::rollback_body", "rollback"),
    ] {
        let body = name.ends_with("_body");
        let params: &[HostType] = if body { &[Int, Str, Int] } else { &[Int, Str] };
        register(engine, registry, name, params, Unit, move |r, args| {
            let entry = match args {
                [_, HostValue::Str(command)] => Entry::Command(command.clone()),
                [_, HostValue::Str(script), HostValue::Int(timeout)] if *timeout > 0 => {
                    Entry::Body {
                        script: script.clone(),
                        timeout: *timeout as u64,
                    }
                }
                _ => return Err("a body timeout must be positive".to_owned()),
            };
            let HostValue::Int(handle) = args[0] else {
                unreachable!("host signature")
            };
            let entries = if lane == "rollback" {
                &mut r
                    .delivery
                    .release(handle)?
                    .1
                    .rollback
                    .get_or_insert_with(|| ReleaseStep::new("rollback".to_owned(), false))
                    .run
            } else {
                let index = handle
                    .checked_neg()
                    .and_then(|handle| handle.checked_sub(2))
                    .filter(|id| *id >= 0 && id % 2 == 0)
                    .map(|id| id as usize / 2);
                let (_, step) = index
                    .and_then(|index| r.delivery.steps.get_mut(index))
                    .ok_or_else(|| format!("unknown release step handle {handle}"))?;
                if lane == "recover" {
                    &mut step.recover
                } else {
                    &mut step.run
                }
            };
            entries.push(entry);
            Ok(HostValue::Unit)
        });
    }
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

#[cfg(test)]
mod delivery_tests {
    use super::*;

    #[test]
    fn delivery_preserves_artifact_keys_and_step_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            crate::repo::git()
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
        let repo = crate::repo::Repo::discover_at(root).unwrap();
        std::fs::write(
            root.join("Dockerfile"),
            "FROM scratch AS app\nCOPY data /data\n",
        )
        .unwrap();
        std::fs::write(root.join("data"), "example\n").unwrap();
        repo.git(&["add", "Dockerfile", "data"]).unwrap();
        repo.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "inputs",
        ])
        .unwrap();
        std::fs::write(
            root.join("citrus.ci"),
            r#"
#![citrus(2)]
#[inputs("Dockerfile", "data")]
#[dockerfile("Dockerfile", target = "app")]
#[build(provider = "docker")]
#[publish(repository = "example/app")]
artifact app;

#[kubernetes(namespace = "example")]
#[deploy("app", app)]
environment staging;

#[environment(staging)]
#[checks(none)]
release app_release {
    step prepare { run!("touch prepared")?; }
    #[production]
    step publish { run!("touch published")?; }
    rollback { run!("touch reverted")?; }
}
"#,
        )
        .unwrap();
        std::fs::write(root.join(FILE), r##"
fn main() -> Result<(), String> {
    ci::artifact("app", r#"{"inputs":["Dockerfile","data"],"dockerfile":{"file":"Dockerfile","target":"app"},"build":{"provider":"docker"},"publish":{"repository":"example/app"}}"#)?;
    ci::environment("staging", r#"{"provider":"kubernetes","connection":{"namespace":"example"},"workloads":{"app":{"artifact":"app"}}}"#)?;
    let release = ci::release("app-release", "staging", "", "none")?;
    let prepare = ci::step(release, "prepare", false)?;
    let publish = ci::step(release, "publish", true)?;
    ci::step_command(prepare, "touch prepared")?;
    ci::step_body(publish, "publish.hrs", 5)?;
    ci::recover_command(publish, "touch recovered")?;
    ci::rollback_command(release, "touch reverted")?;
    Ok(())
}
"##).unwrap();
        std::fs::write(
            root.join("publish.hrs"),
            r#"
fn main() -> Result<(), String> {
    assert_eq!(ci::arg("version")?, "1.2.3");
    ci::run(vec!["touch".to_string(), "published".to_string()], 2)?;
    Ok(())
}
"#,
        )
        .unwrap();
        let (ci, _) = super::super::load(root, "citrus.ci", None).unwrap();
        let (hrs, _) = load(root, None).unwrap();
        let key = |project: &Project| {
            crate::deploy::key_in_repo(&repo, "app", &project.artifacts["app"], "HEAD", None)
                .unwrap()
        };
        assert_eq!(key(&ci), key(&hrs));
        assert_eq!(
            serde_json::to_value(&ci.environments).unwrap(),
            serde_json::to_value(&hrs.environments).unwrap()
        );
        let order = |project: &Project| {
            project.releases["app-release"]
                .steps
                .iter()
                .map(|step| (step.name.clone(), step.production))
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&ci), order(&hrs));
        let unit = &hrs.releases["app-release"];
        for work in unit
            .steps
            .iter()
            .flat_map(|step| &step.run)
            .chain(&unit.steps[1].recover)
            .chain(&unit.rollback.as_ref().unwrap().run)
        {
            let work = work.map_text(|text| text.replace("{version}", "1.2.3"));
            let step = crate::model::Step {
                label: work.label(),
                work,
                span: Span::default(),
            };
            assert_eq!(crate::model::execute(&step, root, false).unwrap(), 0);
        }
        for file in ["prepared", "published", "recovered", "reverted"] {
            assert!(root.join(file).exists(), "{file}");
        }
    }
}
