"""Resolve the Swift source list for the simulator's TlkModel library."""

import json
from pathlib import Path


TLK_MODEL = "//submodules/TlkModel:TlkModel"
TLK_MODEL_SOURCES = Path("submodules/TlkModel/Sources")
OUTPUT_SUFFIXES = {"ast-dump": ".ast", "const-values": ".swiftconstvalues", "object": ".o"}


def tlk_model_source(path):
    return path.parent == TLK_MODEL_SOURCES and path.suffix == ".swift"


def captured_tlk_model_sources(graph):
    maps = [action.get("fileContents", "") for action in graph.actions
            if action["mnemonic"] == "FileWrite" and graph.label(action) == TLK_MODEL
            and any(path.name == "TlkModel.output_file_map.json" for path in graph.outputs(action))]
    if len(maps) != 1:
        return None
    rows = json.loads(maps[0])
    if (not isinstance(rows, dict) or not rows
            or not all(tlk_model_source(Path(source)) and isinstance(outputs, dict) and set(outputs) == OUTPUT_SUFFIXES.keys()
                            for source, outputs in rows.items())):
        return None
    return rows


def current_tlk_model_sources(checkout):
    return sorted(str(path.relative_to(checkout)) for path in (checkout / TLK_MODEL_SOURCES).glob("*.swift")
                  if path.is_file() and not path.is_symlink())


def replace_arguments(argv, old, new):
    start = argv.index(old[0])
    stop = start + len(old)
    old_arguments = set(old)
    if argv[start:stop] != old or [arg for arg in argv if arg in old_arguments] != old:
        raise ValueError(f"{TLK_MODEL}: the configured source or object arguments changed")
    argv[start:stop] = new


def replace_files(record, field, before, after):
    files = set(record[field])
    if not set(before) <= files:
        raise ValueError(f"{TLK_MODEL}: the configured {field} changed")
    record[field] = sorted((files - set(before)) | set(after))


def refresh_tlk_model_sources(actions, old_map, sources):
    """Update the configured Swift driver, output map and libtool inputs together."""
    if not sources:
        raise ValueError(f"{TLK_MODEL}: the source directory is empty")
    previous = sorted(old_map)
    filemap, = [row for row in actions if row["label"] == TLK_MODEL and "write" in row]
    compile_swift, = [row for row in actions if row["label"] == TLK_MODEL and "-emit-object" in row.get("argv", [])]
    archive, = [row for row in actions if row["label"] == TLK_MODEL and row["outputs"][0].endswith("libTlkModel.a")]
    first_object = Path(old_map[previous[0]]["object"])
    object_directory = first_object.parent
    if object_directory.name != "Sources" or object_directory.parent.name != "TlkModel_objs":
        raise ValueError(f"{TLK_MODEL}: the configured object directory changed")

    def output_map(source_names):
        return {source: {key: str(object_directory / (Path(source).name + suffix))
                         for key, suffix in OUTPUT_SUFFIXES.items()} for source in source_names}

    if output_map(previous) != old_map:
        raise ValueError(f"{TLK_MODEL}: the configured per-source output paths changed")
    new_map = output_map(sources)
    filemap["write"]["content"] = json.dumps(new_map, separators=(",", ":"))
    replace_arguments(compile_swift["argv"], previous, sources)
    replace_files(compile_swift, "inputs", previous, sources)
    for kind in ("const-values", "object"):
        replace_files(compile_swift, "outputs", [row[kind] for row in old_map.values()],
                      [row[kind] for row in new_map.values()])
    compile_arguments = compile_swift["argv"]
    const_output = compile_arguments.index("-emit-const-values-path") + 1
    if compile_arguments[const_output] != old_map[previous[0]]["const-values"]:
        raise ValueError(f"{TLK_MODEL}: the configured Swift constant-value output changed")
    compile_arguments[const_output] = new_map[sources[0]]["const-values"]

    old_objects = [old_map[source]["object"] for source in previous]
    new_objects = [new_map[source]["object"] for source in sources]
    replace_arguments(archive["argv"], old_objects, new_objects)
    replace_files(archive, "inputs", old_objects, new_objects)
    removed = (set(previous) - set(sources)) | (set(old_objects) - set(new_objects))
    if any(removed.intersection(row["inputs"]) for row in actions):
        raise ValueError(f"{TLK_MODEL}: another action still needs a removed input")
