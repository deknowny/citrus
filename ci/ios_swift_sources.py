"""Resolve source lists for simulator libraries with a simple Swift glob."""

import ast
import json
from pathlib import Path


OUTPUT_SUFFIXES = {"ast-dump": ".ast", "const-values": ".swiftconstvalues", "object": ".o"}


def swift_source_directory(module):
    return Path("submodules") / module / "Sources"


def swift_source_label(module):
    return f"//submodules/{module}:{module}"


def source_module(path):
    package = path.parent.parent.name
    if path.suffix == ".swift" and package.isidentifier() and path.parent == swift_source_directory(package):
        return package
    return None


def literal_glob(expression):
    if (isinstance(expression, ast.Call) and isinstance(expression.func, ast.Name) and expression.func.id == "glob"
            and len(expression.args) == 1 and not expression.keywords and isinstance(expression.args[0], ast.List)):
        patterns = expression.args[0].elts
        if all(isinstance(item, ast.Constant) and isinstance(item.value, str) for item in patterns):
            return [item.value for item in patterns]
    return []


def uses_source_glob(checkout, module):
    package = checkout / swift_source_directory(module).parent
    build_path = package / "BUILD.bazel"
    if not build_path.is_file():
        build_path = package / "BUILD"
    try:
        statements = ast.parse(build_path.read_text(), filename=str(build_path)).body
    except (OSError, SyntaxError):
        return False
    loaded = False
    primary = 0
    for statement in statements:
        if not (isinstance(statement, ast.Expr) and isinstance(statement.value, ast.Call)
                and isinstance(statement.value.func, ast.Name)):
            return False
        call = statement.value
        name = call.func.id
        if name == "load":
            if call.keywords or not all(isinstance(argument, ast.Constant) for argument in call.args):
                return False
            names = [argument.value for argument in call.args]
            if not names or names[0] != "@build_bazel_rules_swift//swift:swift.bzl" or "swift_library" not in names[1:]:
                return False
            loaded = True
            continue
        if name not in {"swift_library", "swift_test"} or call.args or any(item.arg is None for item in call.keywords):
            return False
        attributes = {item.arg: item.value for item in call.keywords}
        target = attributes.get("name")
        if not isinstance(target, ast.Constant):
            return False
        patterns = literal_glob(attributes.get("srcs"))
        if name == "swift_library" and target.value == module and patterns == ["Sources/**/*.swift"]:
            primary += 1
        elif not patterns or not set(patterns) <= {"Fixtures/**/*.swift", "Tests/**/*.swift"}:
            return False
    return loaded and primary == 1


def captured_swift_sources(graph, checkout):
    candidates = {}
    for action in graph.actions:
        mnemonic = action["mnemonic"]
        if mnemonic not in {"FileWrite", "SwiftCompile", "CppArchive"}:
            continue
        label = graph.label(action)
        module = label.rpartition(":")[2]
        if module.isidentifier() and label == swift_source_label(module):
            candidates.setdefault(module, {}).setdefault(mnemonic, []).append(action)
    discovered = {}
    for module, actions in candidates.items():
        writes = [action for action in actions.get("FileWrite", []) if "fileContents" in action
                  and any(path.name == f"{module}.output_file_map.json" for path in graph.outputs(action))]
        compiles = actions.get("SwiftCompile", [])
        archives = [action for action in actions.get("CppArchive", [])
                    if any(path.name == f"lib{module}.a" for path in graph.outputs(action))]
        if len(writes) != 1 or len(compiles) != 1 or len(archives) != 1 or not uses_source_glob(checkout, module):
            continue
        file_map = json.loads(writes[0]["fileContents"])
        if not isinstance(file_map, dict) or not file_map or not all(
            source_module(Path(source)) == module and isinstance(outputs, dict) and set(outputs) == OUTPUT_SUFFIXES.keys()
            and all(isinstance(value, str) for value in outputs.values())
            for source, outputs in file_map.items()
        ):
            continue
        # Check the captured Swift and libtool argv and output contracts before
        # accepting membership edits on this checkout.
        label = swift_source_label(module)
        recipes = [
            {"label": label, "write": {}, "inputs": list(map(str, graph.inputs(writes[0]))),
             "outputs": list(map(str, graph.outputs(writes[0])))},
            *({"label": label, "argv": graph.argv(action),
               "inputs": list(map(str, graph.inputs(action))), "outputs": list(map(str, graph.outputs(action)))}
              for action in (compiles[0], archives[0])),
        ]
        try:
            refresh_swift_sources(recipes, module, file_map, sorted(file_map))
        except ValueError:
            continue
        discovered[module] = file_map
    return discovered


def current_swift_sources(checkout, module):
    return sorted(str(path.relative_to(checkout)) for path in (checkout / swift_source_directory(module)).glob("*.swift")
                  if path.is_file() and not path.is_symlink())


def replace_arguments(argv, old, new, label):
    start = argv.index(old[0])
    stop = start + len(old)
    old_arguments = set(old)
    if argv[start:stop] != old or [arg for arg in argv if arg in old_arguments] != old:
        raise ValueError(f"{label}: the configured source or object arguments changed")
    argv[start:stop] = new


def replace_files(record, field, before, after):
    files = set(record[field])
    if not set(before) <= files:
        raise ValueError(f"{record['label']}: the configured {field} changed")
    record[field] = sorted((files - set(before)) | set(after))


def refresh_swift_sources(actions, module, old_map, sources):
    """Update the configured Swift driver, output map and libtool inputs together."""
    label = swift_source_label(module)
    if not sources:
        raise ValueError(f"{label}: the source directory is empty")
    previous = sorted(old_map)
    module_actions = [row for row in actions if row["label"] == label]
    filemap, = [row for row in module_actions if "write" in row
                and Path(row["outputs"][0]).name == f"{module}.output_file_map.json"]
    compile_swift, = [row for row in module_actions if "-emit-object" in row.get("argv", [])]
    archive, = [row for row in module_actions if Path(row["outputs"][0]).name == f"lib{module}.a"]
    first_object = Path(old_map[previous[0]]["object"])
    object_directory = first_object.parent
    if object_directory.name != "Sources" or object_directory.parent.name != f"{module}_objs":
        raise ValueError(f"{label}: the configured object directory changed")

    def output_map(source_names):
        return {source: {key: str(object_directory / (Path(source).name + suffix))
                         for key, suffix in OUTPUT_SUFFIXES.items()} for source in source_names}

    if output_map(previous) != old_map:
        raise ValueError(f"{label}: the configured per-source output paths changed")
    new_map = output_map(sources)
    filemap["write"]["content"] = json.dumps(new_map, separators=(",", ":"))
    replace_arguments(compile_swift["argv"], previous, sources, label)
    replace_files(compile_swift, "inputs", previous, sources)
    for kind in ("const-values", "object"):
        replace_files(compile_swift, "outputs", [row[kind] for row in old_map.values()],
                      [row[kind] for row in new_map.values()])
    compile_arguments = compile_swift["argv"]
    const_output = compile_arguments.index("-emit-const-values-path") + 1
    if compile_arguments[const_output] != old_map[previous[0]]["const-values"]:
        raise ValueError(f"{label}: the configured Swift constant-value output changed")
    compile_arguments[const_output] = new_map[sources[0]]["const-values"]

    old_objects = [old_map[source]["object"] for source in previous]
    new_objects = [new_map[source]["object"] for source in sources]
    replace_arguments(archive["argv"], old_objects, new_objects, label)
    replace_files(archive, "inputs", old_objects, new_objects)
    removed = (set(previous) - set(sources)) | (set(old_objects) - set(new_objects))
    if any(removed.intersection(row["inputs"]) for row in actions):
        raise ValueError(f"{label}: another action still needs a removed input")
