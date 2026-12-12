"""Stage the pinned CMake and FlatBuffers downloads for iOS host tools."""

from pathlib import Path
import re


HOST_TOOLS = {"//third-party/flatc:flatc", "//third-party/yasm:yasm"}
GENRULE_SETUP = "external/bazel_tools/tools/genrule/genrule-setup.sh"
DOWNLOAD_NAMES = {"cmake_tar_gz", "flatbuffers_zip"}


def host_tool_action(graph, action):
    return action["mnemonic"] == "Genrule" and graph.label(action) in HOST_TOOLS


def host_download_name(path):
    if len(path.parts) >= 4 and path.parts[-2:] == ("file", "downloaded") and path.parts[-3].startswith("+http_file+"):
        candidate = path.parts[-3].removeprefix("+http_file+")
        if candidate in DOWNLOAD_NAMES:
            return candidate
    return None


def download_action(name, path, manifest):
    for block in re.findall(r"^http_file\(\n(.*?)^\)", manifest, flags=re.MULTILINE | re.DOTALL):
        if not re.search(rf'^\s*name\s*=\s*"{name}",', block, flags=re.MULTILINE):
            continue
        sha = re.search(r'^\s*sha256\s*=\s*"([0-9a-f]{64})",', block, flags=re.MULTILINE)
        url = re.search(r'^\s*urls\s*=\s*\["(https://[^"]+)"\],', block, flags=re.MULTILINE)
        if sha and url:
            return {
                "label": f"//build-system:{name}",
                "argv": ["/bin/bash", "-euo", "pipefail", "-c",
                         '/usr/bin/curl --fail --silent --show-error --location --retry 3 "$1" --output "$3"\n'
                         'printf "%s  %s\\n" "$2" "$3" | /usr/bin/shasum -a 256 --check',
                         "download", url[1], sha[1], str(path)],
                "inputs": [],
                "outputs": [str(path)],
            }
    raise ValueError(f"{name}: HTTPS URL and SHA-256 are required in MODULE.bazel")


def genrule_command(argv, inputs):
    setup = f"source {GENRULE_SETUP}; "
    if len(argv) >= 3 and argv[:2] == ["/bin/bash", "-c"] and argv[2].startswith(setup):
        inputs.discard(Path(GENRULE_SETUP))
        return ["/bin/bash", "-euo", "pipefail", "-c", argv[2].removeprefix(setup), *argv[3:]]
    return argv
