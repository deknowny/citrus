//! Translate supported legacy declarations and compare the two loaded models.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use crate::error::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::lang::ast::{Attr, Block, Expr, Item, ItemKind, Program, Stmt, StrPart};
use crate::lang::{Sources, Span, compile, hrust_config};
use crate::model::{Project, Step, Work};
use crate::repo::Repo;

#[derive(Serialize)]
struct Issue {
    file: String,
    line: usize,
    column: usize,
    message: String,
}

struct Generator<'a> {
    text: String,
    issues: Vec<Issue>,
    program: &'a Program,
    sources: &'a Sources,
    project: &'a Project,
    handles: BTreeMap<String, String>,
    count: usize,
}

fn string(expr: &Expr) -> Option<String> {
    let Expr::Str(parts, _) = expr else {
        return None;
    };
    parts
        .iter()
        .map(|part| match part {
            StrPart::Lit(text) => Some(text.as_str()),
            StrPart::Expr(_) => None,
        })
        .collect()
}

fn list(items: &[String]) -> String {
    format!(
        "vec![{}]",
        items
            .iter()
            .map(|item| format!("{item:?}.to_string()"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn command_text(argv: &[String]) -> Option<String> {
    argv.iter()
        .map(|arg| {
            if arg.is_empty() || arg.contains(['\'', '\0']) {
                None
            } else {
                Some(format!("'{arg}'"))
            }
        })
        .collect::<Option<Vec<_>>>()
        .map(|words| words.join(" "))
}

fn release_command(work: &Work) -> Option<String> {
    let Work::Process { argv, env, .. } = work else {
        return None;
    };
    let words = env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .chain(argv.iter().cloned())
        .collect::<Vec<_>>();
    if words.iter().any(|word| {
        ["{version}", "{previous}", "{commit}", "{unit}"]
            .iter()
            .any(|key| word.contains(key))
    }) {
        return None;
    }
    command_text(&words)
}

impl Generator<'_> {
    fn issue(&mut self, span: Span, message: impl Into<String>) {
        let (file, line, column) = self.sources.locate(span);
        self.issues.push(Issue {
            file,
            line,
            column,
            message: message.into(),
        });
    }

    fn call(&mut self, code: impl std::fmt::Display) {
        writeln!(self.text, "    {code}?;").expect("writing to a String");
    }

    fn handle(&mut self, code: impl std::fmt::Display) -> String {
        self.count += 1;
        let handle = format!("item_{}", self.count);
        self.call(format_args!("let {handle} = {code}"));
        handle
    }

    fn attrs(&mut self, attrs: &[Attr], accepted: &[&str]) {
        for attr in attrs {
            if !accepted.contains(&attr.name.as_str()) {
                self.issue(attr.span, format!("unsupported attribute {}", attr.name));
            }
        }
    }

    fn path_expr(&mut self, expr: &Expr, field: &str, handle: &str, depth: usize, exclude: bool) {
        if depth > 64 {
            self.issue(expr.span(), "path expression is too deeply nested");
            return;
        }
        if let Some(mut glob) = string(expr) {
            if exclude {
                glob.insert(0, '!');
            }
            self.call(format_args!("ci::{field}({handle}, {})", list(&[glob])));
            return;
        }
        match expr {
            Expr::List(items, _) => {
                for item in items {
                    self.path_expr(item, field, handle, depth + 1, exclude);
                }
            }
            Expr::Binary("+", a, b, _) => {
                self.path_expr(a, field, handle, depth + 1, exclude);
                self.path_expr(b, field, handle, depth + 1, exclude);
            }
            Expr::Binary("-", a, b, _) if !exclude => {
                self.path_expr(a, field, handle, depth + 1, false);
                self.path_expr(b, field, handle, depth + 1, true);
            }
            Expr::Path(names, _) if names.len() == 1 => {
                let referent = self.program.items.iter().find(|item| item.name == names[0]);
                match referent.map(|item| &item.kind) {
                    Some(ItemKind::Const { value, .. }) => {
                        self.path_expr(value, field, handle, depth + 1, exclude);
                    }
                    Some(ItemKind::Group { .. }) if !exclude => {
                        let group = compile::dash(&names[0]);
                        self.call(format_args!(
                            "ci::group_inputs({handle}, {field:?}, {group:?})"
                        ));
                    }
                    _ => self.issue(expr.span(), format!("unsupported {field} reference")),
                }
            }
            Expr::Call { callee, args, .. } => {
                if let Expr::Path(parts, _) = &**callee
                    && let [std, paths, adapter] = parts.as_slice()
                    && std == "std"
                    && paths == "paths"
                    && matches!(
                        adapter.as_str(),
                        "cargo" | "cargo_lock" | "next" | "package"
                    )
                    && let Some(selectors) = args.iter().map(string).collect::<Option<Vec<_>>>()
                {
                    self.call(format_args!(
                        "ci::inputs_from({handle}, {field:?}, {adapter:?}, {}, {exclude})",
                        list(&selectors)
                    ));
                } else {
                    self.issue(expr.span(), "unsupported path adapter");
                }
            }
            _ => self.issue(expr.span(), format!("unsupported {field} expression")),
        }
    }

    fn common(&mut self, item: &Item, handle: &str) {
        if let Some(doc) = &item.doc {
            self.call(format_args!("ci::describe({handle}, {doc:?})"));
        }
        for attr in &item.attrs {
            match attr.name.as_str() {
                field @ ("paths" | "reads" | "outputs") => {
                    for (_, expr) in &attr.args {
                        self.path_expr(expr, field, handle, 0, false);
                    }
                }
                "profile" | "needs" => {
                    for (_, expr) in &attr.args {
                        if let Expr::Path(names, _) = expr
                            && let Some(target) =
                                self.handles.get(&compile::dash(&names.join("::"))).cloned()
                        {
                            let method = if attr.name == "needs" {
                                "needs"
                            } else {
                                "in_profile"
                            };
                            self.call(format_args!("ci::{method}({handle}, {target})"));
                        } else {
                            self.issue(expr.span(), "unsupported profile or service reference");
                        }
                    }
                }
                "env" => {
                    for (key, expr) in &attr.args {
                        if let (Some(key), Some(value)) = (key, string(expr)) {
                            self.call(format_args!("ci::env({handle}, {key:?}, {value:?})"));
                        } else {
                            self.issue(expr.span(), "computed environment value");
                        }
                    }
                }
                "env_file" => {
                    for (_, expr) in &attr.args {
                        if let Some(path) = string(expr) {
                            self.call(format_args!("ci::env_file({handle}, {path:?})"));
                        } else {
                            self.issue(expr.span(), "computed environment file");
                        }
                    }
                }
                name @ ("covers" | "replaces") => {
                    let names = attr
                        .args
                        .iter()
                        .filter_map(|(_, expr)| {
                            if let Expr::Path(parts, _) = expr {
                                Some(
                                    parts
                                        .iter()
                                        .map(|part| compile::dash(part))
                                        .collect::<Vec<_>>()
                                        .join("."),
                                )
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>();
                    self.call(format_args!("ci::{name}({handle}, {})", list(&names)));
                }
                "cache" => match attr.args.as_slice() {
                    [] => self.call(format_args!("ci::cache({handle}, true)")),
                    [(_, Expr::Bool(value, _))] => {
                        self.call(format_args!("ci::cache({handle}, {value})"))
                    }
                    _ => self.issue(attr.span, "computed cache policy"),
                },
                _ => {}
            }
        }
    }

    fn body(&mut self, body: &Block, handle: &str, phase: &str) {
        if body.stmts.is_empty() && body.tail.is_none() {
            self.issue(body.span, "empty body needs a Run-phase implementation");
        }
        for stmt in &body.stmts {
            match stmt {
                Stmt::Expr(expr @ Expr::Try(..)) => self.expression(expr, handle, phase),
                _ => self.issue(
                    body.span,
                    "body contains control flow or local bindings; port it to hrust",
                ),
            }
        }
        if let Some(tail) = &body.tail {
            self.expression(tail, handle, phase);
        }
    }

    fn expression(&mut self, expr: &Expr, handle: &str, phase: &str) {
        let expr = match expr {
            Expr::Try(inner, _) => &**inner,
            expr => expr,
        };
        if let Expr::Command {
            run: true,
            words,
            env,
            ..
        } = expr
            && let Some(argv) = words
                .iter()
                .map(|word| word.literal())
                .collect::<Option<Vec<_>>>()
            && let Some(env) = env
                .iter()
                .map(|(key, word)| word.literal().map(|word| format!("{key}={word}")))
                .collect::<Option<Vec<_>>>()
        {
            self.call(format_args!(
                "ci::argv({handle}, {phase:?}, {}, {})",
                list(&argv),
                list(&env)
            ));
            return;
        }
        if let Expr::Call { callee, args, .. } = expr
            && let Expr::Path(parts, _) = &**callee
            && parts.join("::") == "std::hrust::run"
            && let [path, Expr::Duration(seconds, _)] = args.as_slice()
            && let Some(path) = string(path)
        {
            let method = if phase == "command" {
                "body".into()
            } else {
                format!("{phase}_body")
            };
            self.call(format_args!("ci::{method}({handle}, {path:?}, {seconds})"));
            return;
        }
        self.issue(
            expr.span(),
            "unsupported executable expression; port it to a Run-phase body",
        );
    }

    fn item(&mut self, item: &Item, parent: Option<(&str, &str)>) {
        let name = compile::dash(&item.name);
        let handle = match (&item.kind, parent) {
            (ItemKind::Group { .. }, _) => self.handle(format_args!("ci::group({name:?})")),
            (ItemKind::Check { .. }, _) => self.handle(format_args!("ci::check({name:?})")),
            (ItemKind::Task { .. }, _) => self.handle(format_args!("ci::task({name:?})")),
            (ItemKind::Profile | ItemKind::Service { .. }, _) => self.handles[&name].clone(),
            _ => return,
        };
        let name = if let Some((group, group_handle)) = parent {
            self.call(format_args!("ci::in_group({handle}, {group_handle})"));
            compile::member_name(group, &item.name)
        } else {
            name
        };
        self.common(item, &handle);
        match &item.kind {
            ItemKind::Group { items } => {
                self.attrs(
                    &item.attrs,
                    &[
                        "paths", "reads", "cache", "needs", "profile", "env", "env_file", "when",
                    ],
                );
                for member in items {
                    self.item(member, Some((&item.name, &handle)));
                }
            }
            ItemKind::Check { body } => {
                self.attrs(
                    &item.attrs,
                    &[
                        "paths", "reads", "outputs", "cache", "needs", "profile", "env",
                        "env_file", "when", "meta", "covers", "replaces",
                    ],
                );
                if let Some(check) = self.project.checks.iter().find(|check| check.name == name) {
                    if let Some(cond) = &check.when {
                        let cond = serde_json::to_string(cond).expect("serializable condition");
                        self.call(format_args!("ci::when({handle}, {cond:?})"));
                    }
                    if item.attr("meta").is_some() {
                        let mut meta = check.meta.clone();
                        meta.remove("understood");
                        let spec = serde_json::to_string(&meta).expect("serializable metadata");
                        self.call(format_args!("ci::meta({handle}, {spec:?})"));
                    }
                }
                self.body(body, &handle, "command");
            }
            ItemKind::Task { body } => {
                self.attrs(&item.attrs, &[]);
                self.body(body, &handle, "command");
            }
            ItemKind::Profile => self.attrs(&item.attrs, &["env", "env_file"]),
            ItemKind::Service { start, ready, stop } => {
                self.attrs(&item.attrs, &["limit", "meta"]);
                if let Some(service) = self
                    .project
                    .services
                    .iter()
                    .find(|service| service.name == name)
                {
                    if let Some(limit) = service.limit {
                        self.call(format_args!("ci::limit({handle}, {limit})"));
                    }
                    if !service.requires.is_empty() {
                        self.call(format_args!(
                            "ci::requires({handle}, {})",
                            list(&service.requires)
                        ));
                    }
                }
                for (phase, body) in [("start", start), ("ready", ready), ("stop", stop)] {
                    if let Some(body) = body {
                        self.body(body, &handle, phase);
                    }
                }
            }
            _ => {}
        }
    }

    fn release(&mut self, item: &Item, declarations: &[crate::lang::ast::StepDecl]) {
        let name = compile::dash(&item.name);
        let unit = &self.project.releases[&name];
        self.attrs(&item.attrs, &["environment", "checks", "version"]);
        let release = self.handle(format_args!(
            "ci::release({name:?}, {:?}, {:?}, {:?})",
            unit.environment, unit.description, unit.checks
        ));
        if let Some(version) = &unit.version {
            self.call(format_args!(
                "ci::version({release}, {:?}, {})",
                version.initial,
                list(&version.scope)
            ));
        }
        for (step, declaration) in unit.steps.iter().zip(declarations) {
            self.attrs(&declaration.attrs, &["production", "recover"]);
            let handle = self.handle(format_args!(
                "ci::step({release}, {:?}, {})",
                step.name, step.production
            ));
            self.release_works(&step.run, &handle, "step_command", declaration.span);
            self.release_works(&step.recover, &handle, "recover_command", declaration.span);
        }
        if let Some(rollback) = &unit.rollback {
            if rollback.production {
                self.call(format_args!("ci::rollback_production({release}, true)"));
            }
            self.release_works(&rollback.run, &release, "rollback_command", item.span);
            self.release_works(
                &rollback.recover,
                &release,
                "rollback_recover_command",
                item.span,
            );
        }
    }

    fn release_works(&mut self, works: &[Work], handle: &str, method: &str, span: Span) {
        for work in works {
            let steps = legacy_step_works(work, self.program);
            let commands = steps.as_ref().and_then(|steps| {
                steps
                    .iter()
                    .map(|step| release_command(&step.work))
                    .collect::<Option<Vec<_>>>()
            });
            if let Some(commands) = commands {
                for command in commands {
                    self.call(format_args!("ci::{method}({handle}, {command:?})"));
                }
            } else {
                self.issue(
                    span,
                    "release action needs a manually ported Run-phase body",
                );
            }
        }
    }

    fn generate(mut self) -> (String, Vec<Issue>) {
        if !self.project.private.is_empty() {
            self.call(format_args!("ci::private({})", list(&self.project.private)));
        }
        for lane in &self.project.lanes {
            let spec = serde_json::to_string(lane).expect("serializable lane");
            self.call(format_args!("ci::lane({spec:?})"));
        }
        if let Some(board) = &self.project.work_board {
            self.call(format_args!("ci::work_board(\"schema\", {board:?})"));
        }
        for (command, description, section) in &self.project.commands {
            self.call(format_args!(
                "ci::guide_command({section:?}, {command:?}, {description:?})"
            ));
        }
        for (name, condition) in &self.project.labels {
            let condition = serde_json::to_string(condition).expect("serializable condition");
            self.call(format_args!("ci::label({name:?}, {condition:?})"));
        }
        for attr in &self.program.inner {
            match attr.name.as_str() {
                "citrus" | "private" | "lane" | "work_board" | "label" | "command" => {}
                name @ ("main" | "logs" | "receipts") => {
                    let value = match name {
                        "main" => &self.project.base,
                        "logs" => &self.project.logs,
                        _ => &self.project.receipts,
                    };
                    if let Some(value) = value {
                        self.call(format_args!("ci::project_string({name:?}, {value:?})"));
                    }
                }
                "toolchain" => self.call(format_args!(
                    "ci::toolchain({})",
                    list(&self.project.toolchain)
                )),
                "image" => {
                    if let Some(image) = &self.project.image {
                        self.call(format_args!(
                            "ci::image({:?}, {:?}, {:?})",
                            image.dockerfile,
                            image.target.as_deref().unwrap_or_default(),
                            image.context
                        ));
                    }
                }
                "runner" => {
                    if let Some(pool) = &self.project.pool {
                        let status = if pool.status.is_empty() {
                            Some(String::new())
                        } else {
                            command_text(&pool.status)
                        };
                        if let (Some(argv), Some(status)) = (command_text(&pool.argv), status) {
                            self.call(format_args!("ci::runner({argv:?}, {status:?})"));
                        } else {
                            self.issue(attr.span, "runner command contains unsupported arguments");
                        }
                    }
                }
                field @ ("signals" | "prepare" | "after_merge" | "free_version") => {
                    let argv = match field {
                        "signals" => &self.project.signals,
                        "prepare" => &self.project.prepare,
                        "after_merge" => &self.project.after_merge,
                        _ => &self.project.free_version,
                    };
                    if let Some(command) = command_text(argv) {
                        self.call(format_args!("ci::{field}({command:?})"));
                    } else {
                        self.issue(attr.span, format!("unsupported {field} command arguments"));
                    }
                }
                "cache" => match attr.args.as_slice() {
                    [(_, Expr::Bool(value, _))] => {
                        self.call(format_args!("ci::default_cache({value})"))
                    }
                    _ => self.issue(attr.span, "computed project cache policy"),
                },
                _ => self.issue(
                    attr.span,
                    format!("unsupported project attribute {}", attr.name),
                ),
            }
        }
        for item in &self.program.items {
            let kind = match item.kind {
                ItemKind::Profile => "profile",
                ItemKind::Service { .. } => "service",
                _ => continue,
            };
            let name = compile::dash(&item.name);
            let handle = self.handle(format_args!("ci::{kind}({name:?})"));
            self.handles.insert(name, handle);
        }
        for item in &self.program.items {
            match &item.kind {
                ItemKind::Artifact => {
                    let name = compile::dash(&item.name);
                    let spec = serde_json::to_string(&self.project.artifacts[&name])
                        .expect("serializable artifact");
                    self.call(format_args!("ci::artifact({name:?}, {spec:?})"));
                }
                ItemKind::Environment => {
                    let name = compile::dash(&item.name);
                    let spec = serde_json::to_string(&self.project.environments.get(&name))
                        .expect("serializable environment");
                    self.call(format_args!("ci::environment({name:?}, {spec:?})"));
                }
                ItemKind::Release { steps, .. } => self.release(item, steps),
                ItemKind::Fn(_) if item.attr("test").is_some() => self.issue(
                    item.span,
                    format!("plan test {} needs a hrust body", item.name),
                ),
                _ => self.item(item, None),
            }
        }
        if self.issues.is_empty() {
            self.text.push_str("    Ok(())\n}\n");
        } else {
            for issue in &self.issues {
                writeln!(
                    self.text,
                    "    // {}:{}:{} {}",
                    issue.file, issue.line, issue.column, issue.message
                )
                .expect("writing to a String");
            }
            self.text
                .push_str("    Err(\"migration requires manual edits\".to_string())\n}\n");
        }
        (self.text, self.issues)
    }
}

fn legacy(root: &Path) -> Result<(Program, Sources, Project)> {
    let files = crate::lang::config_files(root);
    let first = files
        .first()
        .context("no legacy Citrus configuration found")?;
    let entry = if first == "citrus.ci" {
        if root.join(".citrus").read_dir().is_ok_and(|mut entries| {
            entries.any(|item| {
                item.is_ok_and(|item| item.path().extension().is_some_and(|ext| ext == "ci"))
            })
        }) {
            bail!("both citrus.ci and .citrus/*.ci exist");
        }
        "citrus.ci"
    } else {
        ".citrus"
    };
    let (program, sources) = crate::lang::parse(root, entry, None)
        .map_err(|(error, sources)| crate::error::anyhow!(sources.render(&error)))?;
    let project = compile::compile(&program, &sources, root, None, false)
        .map_err(|error| crate::error::anyhow!(sources.render(&error)))?;
    Ok((program, sources, project))
}

fn field_diffs(left: &Value, right: &Value, path: &str, output: &mut Vec<String>) {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|key| !a.contains_key(*key))) {
                let key_path = format!("{path}.{key}");
                match (a.get(key), b.get(key)) {
                    (Some(a), Some(b)) => field_diffs(a, b, &key_path, output),
                    _ => output.push(key_path),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                field_diffs(a, b, &format!("{path}[{index}]"), output);
            }
        }
        _ if left != right => output.push(path.to_owned()),
        _ => {}
    }
}

fn normalize(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("span");
            for value in fields.values_mut() {
                normalize(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(normalize),
        _ => {}
    }
}

fn legacy_step_works(work: &Work, program: &Program) -> Option<Vec<Step>> {
    let Work::Script { item, env, .. } = work else {
        return None;
    };
    let (kind, name) = item.split_once(':')?;
    let body = if kind == "fn" {
        program.items.iter().find_map(|item| match &item.kind {
            ItemKind::Fn(function) if function.name == name => Some(&function.body),
            _ => None,
        })?
    } else {
        crate::lang::find_body(program, kind, name)?.0
    };
    let steps = compile::static_steps(body, env, item).ok()?;
    if matches!(kind, "step" | "rollback" | "fn")
        && steps
            .iter()
            .any(|step| release_command(&step.work).is_none())
    {
        return None;
    }
    Some(steps)
}

fn normalize_legacy(project: &mut Project, program: &Program) {
    let steps = |steps: &mut Vec<Step>| {
        *steps = steps
            .iter()
            .flat_map(|step| {
                legacy_step_works(&step.work, program).unwrap_or_else(|| vec![step.clone()])
            })
            .collect();
    };
    for check in &mut project.checks {
        steps(&mut check.steps);
    }
    for task in &mut project.tasks {
        steps(&mut task.steps);
    }
    for service in &mut project.services {
        steps(&mut service.start);
        steps(&mut service.ready);
        steps(&mut service.stop);
    }
    for release in project.releases.values_mut() {
        for step in release.steps.iter_mut().chain(release.rollback.iter_mut()) {
            for works in [&mut step.run, &mut step.recover] {
                *works = works
                    .iter()
                    .flat_map(|work| {
                        legacy_step_works(work, program)
                            .map(|steps| steps.into_iter().map(|step| step.work).collect())
                            .unwrap_or_else(|| vec![work.clone()])
                    })
                    .collect();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
struct BodyPair {
    item: String,
    legacy_digest: String,
    script: String,
    hrust_digest: String,
    timeout: u64,
}

fn body_pair(left: &Value, right: &Value) -> Option<BodyPair> {
    let ci = left.get("Script")?;
    let hrs = right.get("Hrust")?;
    if ci.get("env") != hrs.get("env") || ci.get("args") != hrs.get("args") {
        return None;
    }
    Some(BodyPair {
        item: ci.get("item")?.as_str()?.to_owned(),
        legacy_digest: ci.get("digest")?.as_str()?.to_owned(),
        script: hrs.get("script")?.as_str()?.to_owned(),
        hrust_digest: hrs.get("digest")?.as_str()?.to_owned(),
        timeout: hrs.get("timeout")?.as_u64()?,
    })
}

/// Accept a reviewed one-for-one replacement only at the same model position.
fn compare_bodies(
    left: &mut Value,
    right: &mut Value,
    evidence: &[BodyPair],
    found: &mut Vec<BodyPair>,
    used: &mut Vec<BodyPair>,
) {
    if let Some(pair) = body_pair(left, right) {
        if evidence.contains(&pair) {
            *right = left.clone();
            used.push(pair);
        } else {
            found.push(pair);
        }
        return;
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            let accepted_step = a
                .get("work")
                .zip(b.get("work"))
                .and_then(|(a, b)| body_pair(a, b))
                .is_some_and(|pair| evidence.contains(&pair));
            if accepted_step && let Some(label) = a.get("label") {
                b.insert("label".into(), label.clone());
            }
            for (key, a) in a {
                if let Some(b) = b.get_mut(key) {
                    compare_bodies(a, b, evidence, found, used);
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (a, b) in a.iter_mut().zip(b) {
                compare_bodies(a, b, evidence, found, used);
            }
        }
        _ => {}
    }
}

fn comparison(project: &Project) -> Result<Value> {
    let mut result = serde_json::to_value(project)?;
    result
        .as_object_mut()
        .context("project must serialize to an object")?
        .remove("files");
    result["delivery"] = json!({
        "artifacts": project.artifacts,
        "environments": project.environments,
        "releases": project.releases,
        "free_version": project.free_version,
    });
    result["effective_inputs"] = json!(
        project
            .checks
            .iter()
            .map(|check| json!({
                "follows": check.follows,
                "inferred": check.inferred,
                "known_inputs": check.known_inputs,
                "reads_via": check.reads_via,
            }))
            .collect::<Vec<_>>()
    );
    normalize(&mut result);
    Ok(result)
}

fn parity(
    repo: &Repo,
    ci: &Project,
    ci_sources: &Sources,
    paths: &[String],
    evidence: &[BodyPair],
) -> Result<(Vec<String>, Vec<BodyPair>)> {
    let (hrs, hrs_sources) =
        hrust_config::load(&repo.root, None).map_err(crate::error::Error::msg)?;
    let mut differences = Vec::new();
    let mut ci_model = comparison(ci)?;
    let mut hrs_model = comparison(&hrs)?;
    let mut unverified = Vec::new();
    let mut used = Vec::new();
    compare_bodies(
        &mut ci_model,
        &mut hrs_model,
        evidence,
        &mut unverified,
        &mut used,
    );
    field_diffs(&ci_model, &hrs_model, "project", &mut differences);
    for pair in evidence.iter().filter(|pair| !used.contains(pair)) {
        differences.push(format!(
            "unused body evidence: {} → {}",
            pair.item, pair.script
        ));
    }
    let ci_manifest = crate::manifest::Manifest::from_project(ci, ci_sources)?;
    let hrs_manifest = crate::manifest::Manifest::from_project(&hrs, &hrs_sources)?;
    let default_profiles = [None];
    let profiles = ci.profiles.iter().cloned().map(Some).collect::<Vec<_>>();
    for profile in if profiles.is_empty() {
        &default_profiles[..]
    } else {
        &profiles
    } {
        let change = crate::plan::Change {
            paths: paths.to_vec(),
            profile: profile.clone(),
            ..Default::default()
        };
        let mut ci_repo = repo.clone();
        let mut hrs_repo = repo.clone();
        if let Some(base) = &ci.base {
            ci_repo.config.plan.base.clone_from(base);
        }
        if let Some(base) = &hrs.base {
            hrs_repo.config.plan.base.clone_from(base);
        }
        let ci_before = ci_repo
            .git(&["merge-base", &ci_repo.config.plan.base, "HEAD"])
            .unwrap_or_default();
        let hrs_before = hrs_repo
            .git(&["merge-base", &hrs_repo.config.plan.base, "HEAD"])
            .unwrap_or_default();
        // The declarations already compare signal argv. Keep parity read-only.
        let mut left = ci_manifest.clone();
        let mut right = hrs_manifest.clone();
        left.signals.clear();
        right.signals.clear();
        let a = crate::plan::for_change(&ci_repo, &left, &change, &ci_before)?;
        let b = crate::plan::for_change(&hrs_repo, &right, &change, &hrs_before)?;
        field_diffs(
            &json!(a),
            &json!(b),
            &format!("plan[{}]", profile.as_deref().unwrap_or("default")),
            &mut differences,
        );
    }
    Ok((differences, unverified))
}

pub fn run(
    check: bool,
    path_file: Option<&Path>,
    body_evidence: Option<&Path>,
    json_output: bool,
) -> Result<i32> {
    let repo = Repo::discover()?;
    let (program, sources, mut project) = legacy(&repo.root)?;
    if check {
        normalize_legacy(&mut project, &program);
        let paths: Vec<String> = match path_file {
            Some(path) => std::fs::read_to_string(path)?
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect(),
            None => repo
                .files()?
                .into_iter()
                .filter(|path| !project.files.contains(path) && path != hrust_config::FILE)
                .collect(),
        };
        let evidence = body_evidence
            .map(|path| -> Result<Vec<BodyPair>> {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("read body evidence {}", path.display()))?;
                Ok(serde_json::from_str(&text)?)
            })
            .transpose()?
            .unwrap_or_default();
        let (differences, unverified) = parity(&repo, &project, &sources, &paths, &evidence)?;
        if json_output {
            println!(
                "{}",
                json!({"parity": differences.is_empty(), "differences": differences, "unverified_bodies": unverified})
            );
        } else if differences.is_empty() {
            println!("Configuration and plan match.");
        } else {
            for difference in &differences {
                println!("Different {difference}");
            }
            for pair in unverified {
                println!("Unverified {} → {}", pair.item, pair.script);
            }
        }
        return Ok(i32::from(!differences.is_empty()));
    }

    let generator = Generator {
        text: "// Generated by citrus migrate.\nfn main() -> Result<(), String> {\n".into(),
        issues: Vec::new(),
        program: &program,
        sources: &sources,
        project: &project,
        handles: BTreeMap::new(),
        count: 0,
    };
    let (text, issues) = generator.generate();
    let dest = repo.root.join(hrust_config::FILE);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&dest)
        .context("create citrus.hrs alongside the legacy configuration")?;
    if let Err(error) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(dest);
        return Err(error.into());
    }
    if json_output {
        println!(
            "{}",
            json!({"written": hrust_config::FILE, "unsupported": issues})
        );
    } else {
        println!("Wrote {}.", hrust_config::FILE);
        for issue in &issues {
            println!(
                "{}:{}:{} {}",
                issue.file, issue.line, issue.column, issue.message
            );
        }
    }
    Ok(i32::from(!issues.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_evidence_matches_the_verified_pair_and_expires_when_edited() {
        let dir = crate::tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            crate::repo::git()
                .current_dir(root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let repo = Repo::discover_at(root).unwrap();
        std::fs::write(
            root.join("citrus.ci"),
            r#"#![citrus(2)]

fn text() -> str { "demo" }

#[paths("src/**")]
check demo {
    let line = text();
    run!("printf %s {line}")?;
}
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("body.hrs"),
            include_str!("../tests/fixtures/hrust/ported-body.hrs"),
        )
        .unwrap();
        std::fs::write(
            root.join("citrus.hrs"),
            r#"
fn main() -> Result<(), String> {
    let check = ci::check("demo")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::body(check, "body.hrs", 5)?;
    Ok(())
}
"#,
        )
        .unwrap();
        let (program, sources, mut ci) = legacy(root).unwrap();
        normalize_legacy(&mut ci, &program);
        let paths = ["src/example".into()];
        let (differences, pairs) = parity(&repo, &ci, &sources, &paths, &[]).unwrap();
        assert!(!differences.is_empty());
        assert_eq!(pairs.len(), 1);
        assert!(
            parity(&repo, &ci, &sources, &paths, &pairs)
                .unwrap()
                .0
                .is_empty()
        );
        std::fs::write(root.join("body.hrs"), "fn main() {}").unwrap();
        let (differences, unverified) = parity(&repo, &ci, &sources, &paths, &pairs).unwrap();
        assert!(
            differences
                .iter()
                .any(|entry| entry.starts_with("unused body evidence:"))
        );
        assert_eq!(unverified.len(), 1);
    }

    #[test]
    fn migrate_static_configuration_and_check_parity() {
        let dir = crate::tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            crate::repo::git()
                .current_dir(root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let repo = Repo::discover_at(root).unwrap();
        let ci = format!(
            "{}\n{}",
            concat!(
                r#"#![citrus(2)]
#![cache(false)]

#[env(MODE = "fast")]
profile fast;

#[env(MODE = "service")]
profile with_service;

#[limit(1)]
service demo_service {
    start { run!("sh checks.sh start")?; }
    ready { run!("sh checks.sh ready")?; }
    stop { run!("sh checks.sh stop")?; }
}

#[paths("src/**")]
#[reads("checks.sh", "settings.txt")]
#[profile(fast)]
#[cache]
group api {
    check unit {
        run!("sh checks.sh unit")?;
    }

    #[profile(with_service)]
    #[needs(demo_service)]
    #[cache(false)]
    check integration {
        run!("sh checks.sh integration")?;
    }
}

#[paths("*.md")]
check lint {
    run!("echo lint")?;
}
"#,
                r#"
const ASSETS = ["assets/**"];
const DRAFTS = ["assets/draft/**"];
const PUBLISHED = ASSETS - DRAFTS;

#[paths(PUBLISHED)]
#[reads(ASSETS - DRAFTS)]
check assets {
    run!("echo assets")?;
}
"#,
                r#"#![work_board(origin = "https://example.invalid/team/demo.git")]
#![command("task", "citrus do prepare", "Prepare a checkout")]
#![label("source", touched(["src/**"]))]

#[paths("src/**")]
group config_example {
    check small { run!("echo small")?; }

    #[env_file("test.env")]
    #[meta(requires = ["demo"], local = true, size = 2)]
    #[covers(small)]
    check large { run!("echo large")?; }
}
"#
            ),
            r#"
#[paths("src/**")]
group components {
    check worker::unit { run!("echo unit")?; }
}

#[inputs("src/**")]
artifact demo;

environment staging;

#[environment(staging)]
#[checks(none)]
release demo_release {
    step prepare { run!("touch prepare")?; }
    #[production]
    #[recover(resume)]
    step publish { run!("touch publish")?; }
    #[production]
    rollback { run!("touch rollback")?; }
}

fn resume(r: Release) -> Result<()> { run!("touch recover") }
"#
        );
        let ci = format!(
            "{ci}\n{}",
            r#"#[paths(library)]
#[reads(library, std::paths::cargo("library", "utility"))]
check compile_libs { run!("echo build")?; }

#[paths("src/**")]
group library {}
"#
        );
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"library\", \"utility\"]\n",
        )
        .unwrap();
        for name in ["library", "utility"] {
            std::fs::create_dir(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        }
        std::fs::write(root.join("citrus.ci"), ci).unwrap();
        let (program, sources, mut ci) = legacy(root).unwrap();
        let (text, issues) = Generator {
            text: "fn main() -> Result<(), String> {\n".into(),
            issues: Vec::new(),
            program: &program,
            sources: &sources,
            project: &ci,
            handles: BTreeMap::new(),
            count: 0,
        }
        .generate();
        assert!(issues.is_empty());
        std::fs::write(root.join(hrust_config::FILE), text).unwrap();
        normalize_legacy(&mut ci, &program);
        for path in [
            "src/example.txt",
            "assets/button.png",
            "assets/draft/button.png",
        ] {
            let differences = parity(&repo, &ci, &sources, &[path.into()], &[]).unwrap().0;
            assert!(differences.is_empty(), "{path}: {differences:#?}");
        }
    }

    #[test]
    fn migrate_private_paths_and_lanes() {
        let dir = crate::tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            crate::repo::git()
                .current_dir(root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let repo = Repo::discover_at(root).unwrap();
        std::fs::write(
            root.join("citrus.ci"),
            r#"#![citrus(2)]
#![private("local-settings/**", ["scratch/*.key"])]
#![private(".credentials")]
#![lane("device", capacity = 1, ttl = 120, legacy_lock = "/tmp/example-device.lock", legacy_priority = "/tmp/example-device.priority", about = "Shared test device")]
#![lane("renderer", capacity = 2)]

#[paths("src/**")]
check smoke {
    run!("echo smoke")?;
}
"#,
        )
        .unwrap();
        let (program, sources, mut ci) = legacy(root).unwrap();
        let (text, issues) = Generator {
            text: "fn main() -> Result<(), String> {\n".into(),
            issues: Vec::new(),
            program: &program,
            sources: &sources,
            project: &ci,
            handles: BTreeMap::new(),
            count: 0,
        }
        .generate();
        assert!(issues.is_empty());
        std::fs::write(root.join(hrust_config::FILE), text).unwrap();
        normalize_legacy(&mut ci, &program);
        let differences = parity(&repo, &ci, &sources, &["src/example.txt".into()], &[])
            .unwrap()
            .0;
        assert!(differences.is_empty(), "{differences:#?}");
    }

    #[test]
    fn migrate_reports_unsupported_constructs_with_locations() {
        let dir = crate::tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("citrus.ci"),
            r#"#![citrus(2)]
#[paths("src/**")]
check dynamic {
    let name = "example";
    run!("echo {name}")?;
}
"#,
        )
        .unwrap();
        let (program, sources, project) = legacy(root).unwrap();
        let (text, issues) = Generator {
            text: "fn main() -> Result<(), String> {\n".into(),
            issues: Vec::new(),
            program: &program,
            sources: &sources,
            project: &project,
            handles: BTreeMap::new(),
            count: 0,
        }
        .generate();
        assert_eq!(issues.len(), 2);
        assert!(
            issues
                .iter()
                .all(|issue| issue.file == "citrus.ci" && issue.line >= 3 && issue.column > 0)
        );
        std::fs::write(root.join(hrust_config::FILE), text).unwrap();
        assert!(
            hrust_config::load(root, None)
                .unwrap_err()
                .contains("migration requires manual edits")
        );
    }

    #[test]
    fn bundled_hrust_projects_load_and_self_plan_test_passes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        for dir in [
            "",
            "examples/make",
            "examples/profiled",
            "examples/node",
            "examples/hrust",
            "examples/monorepo-remote",
        ] {
            let (project, _) = hrust_config::load(&root.join(dir), None)
                .unwrap_or_else(|error| panic!("{dir}: {error}"));
            assert!(!project.checks.is_empty(), "{dir}");
        }
        let outcomes = hrust_config::run_tests(root, Some("agent_changes")).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].failure.is_none(), "{:?}", outcomes[0].failure);
    }
}
