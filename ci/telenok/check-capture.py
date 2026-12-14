"""Check a reusable simulator capture against the selected published worktree."""

import json
import os
from pathlib import Path
import sys

from bazel_action_graph import ActionGraph
from ios_graph_snapshot import load_simulator_capture


capture, config = map(Path, sys.argv[1:])
graph_path = capture / "aquery.json"
try:
    graph = ActionGraph(json.loads(graph_path.read_text()))
    load_simulator_capture(capture, graph, graph_path, config, Path(os.environ["DEVELOPER_DIR"]))
except (OSError, ValueError) as error:
    sys.exit(str(error))
