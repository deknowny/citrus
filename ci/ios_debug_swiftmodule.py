"""Verify the execroot paths in Swift's local debugger options."""

import re
import subprocess


BLOCK_SIZE = re.compile(r"^(\s*<[A-Z0-9_]+_BLOCK) NumWords=\d+( BlockCodeSize=\d+>)$")
SEARCH_PATH = re.compile(r"(\s*<SEARCH_PATH [^>]+/> blob data = ')([^']*)(')")
CLANG_OPTION = re.compile(r"(\s*<XCC [^>]+/> blob data = ')([^']*)(')")


def debugger_records(module, root, analyzer):
    output = subprocess.check_output(
        [analyzer, "--dump", "--dump-blockinfo", "--show-binary-blobs", module], text=True,
    )
    trace, summary, _ = output.partition("\nSummary of ")
    if not summary or "blob data = '_LocalDebugOptions'" not in trace:
        return None
    records = []
    clang_workdirs = 0
    next_is_workdir = False
    for line in trace.splitlines():
        if next_is_workdir:
            record = CLANG_OPTION.fullmatch(line)
            if not record or record[2] != root:
                return None
            line = record[1] + "<execution root>" + record[3]
            clang_workdirs += 1
            next_is_workdir = False
        elif (record := CLANG_OPTION.fullmatch(line)) and record[2] == "-working-directory":
            next_is_workdir = True
        elif (record := SEARCH_PATH.fullmatch(line)) and record[2].startswith(root + "/bazel-out/"):
            line = record[1] + "<execution root>" + record[2][len(root):] + record[3]
        # The encoded block length changes with the path strings above.
        records.append(BLOCK_SIZE.sub(r"\1\2", line))
    return records if clang_workdirs == 1 and not next_is_workdir else None


def debugger_paths_match(reference, candidate, reference_root, candidate_root, analyzer):
    original = debugger_records(reference, str(reference_root.resolve()), analyzer)
    return original is not None and original == debugger_records(candidate, str(candidate_root.resolve()), analyzer)
