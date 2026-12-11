"""Read the configured Bazel action graph used by the Citrus iOS migration."""

from collections import Counter
from functools import cached_property
from pathlib import PurePosixPath


class ActionGraph:
    def __init__(self, data):
        self.actions = data["actions"]
        self.targets = {entry["id"]: entry["label"] for entry in data["targets"]}
        self.target_rules = {entry["id"]: entry.get("ruleClassId") for entry in data["targets"]}
        self.rules = {entry["id"]: entry["name"] for entry in data.get("ruleClasses", [])}
        self.fragments = {entry["id"]: entry for entry in data["pathFragments"]}
        self.artifacts = {entry["id"]: entry for entry in data["artifacts"]}
        self.sets = {entry["id"]: entry for entry in data["depSetOfFiles"]}
        self.paths = {}

    def path(self, fragment_id):
        if fragment_id in self.paths:
            return self.paths[fragment_id]
        entry = self.fragments[fragment_id]
        parent = self.path(entry["parentId"]) if "parentId" in entry else PurePosixPath()
        # A fragment is one path component. The only root we use is execroot.
        label = entry["label"]
        if not label or label in (".", "..") or "/" in label:
            raise ValueError(f"invalid execroot path fragment {label!r}")
        self.paths[fragment_id] = parent / label
        return self.paths[fragment_id]

    def artifact(self, artifact_id):
        return self.path(self.artifacts[artifact_id]["pathFragmentId"])

    def label(self, action):
        return self.targets[action["targetId"]]

    def rule(self, action):
        return self.rules.get(self.target_rules[action["targetId"]])

    def input_ids(self, action):
        visited = set()
        inputs = set()
        pending = list(action.get("inputDepSetIds", []))
        while pending:
            set_id = pending.pop()
            if set_id in visited:
                continue
            visited.add(set_id)
            entry = self.sets[set_id]
            inputs.update(entry.get("directArtifactIds", []))
            pending.extend(entry.get("transitiveDepSetIds", []))
        return inputs

    def inputs(self, action):
        return (self.artifact(artifact_id) for artifact_id in self.input_ids(action))

    def outputs(self, action):
        return (self.artifact(artifact_id) for artifact_id in action.get("outputIds", []))

    @cached_property
    def producers(self):
        producers = {}
        for index, action in enumerate(self.actions):
            for artifact_id in action.get("outputIds", []):
                producers.setdefault(artifact_id, []).append(index)
        return producers

    @staticmethod
    def argv(action):
        params = {record["execPath"]: record["arguments"] for record in action.get("paramFiles", [])}
        command = []
        for arg in action["arguments"]:
            command.extend(params.get(arg[1:], [arg]) if arg.startswith("@") else [arg])
        return command

    @staticmethod
    def swift_argv(action):
        # Bazel's Swift response-file parser removes the quotes retained in
        # aquery's Make.py compiler options, such as "-j" and "2".
        return [arg[1:-1] if arg.startswith('"') and arg.endswith('"') else arg
                for arg in ActionGraph.argv(action)]

    def inventory(self):
        return {
            "actions": len(self.actions),
            "artifacts": len(self.artifacts),
            "mnemonics": dict(sorted(Counter(a["mnemonic"] for a in self.actions).items())),
        }
