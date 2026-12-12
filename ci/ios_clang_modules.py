"""Describe the app's header-only Clang modules for Swift."""

from pathlib import Path


MODULES = {
    "//submodules/TlkSqlite:CTlkSqlite": ("Sources/CTlkSqlite/include/shim.h",),
    "//submodules/UIKitRuntimeUtils:UIKitRuntimeUtils": ("Source/UIKitRuntimeUtils/*.h",),
    "//submodules/tlottie:TLottieFFI": ("tlottie/include/tlottie.h",),
    "//third-party/libvpx:LibVPX": (
        "vp8.h", "vp8cx.h", "vp8dx.h", "vpx_codec.h", "vpx_decoder.h", "vpx_encoder.h", "vpx_ext_ratectrl.h",
        "vpx_frame_buffer.h", "vpx_image.h", "vpx_integer.h", "vpx_tpl.h", "vpx_version.h",
    ),
    "//third-party/mthell-engine:MTHellCallsFFI": ("include/MTHellCallsFFI.h", "include/mthell_calls.h"),
    "//third-party/mthell-engine:MTHellEngineFFI": ("include/MTHellEngineFFI.h",),
    "//third-party/mthell-engine:MTHellMediaFFI": ("include/MTHellMediaFFI.h", "include/mthell_media.h"),
    "//third-party/mthell-engine:MTHellTde2eFFI": ("include/MTHellTde2eFFI.h", "include/mthell_tde2e.h"),
    "//third-party/telenok-relay:TelenokRelayFFI": ("include/telenok_relay.h",),
}


def has_module_map(graph, action):
    if action["mnemonic"] != "FileWrite" or graph.label(action) not in MODULES:
        return False
    _, name = graph.label(action).rsplit(":", 1)
    return any(path.parts[-3:] == (name + "_modulemap", "_", "module.modulemap") for path in graph.outputs(action))


def module_map(label, output, checkout):
    package_name, name = label.removeprefix("//").split(":")
    package = Path(package_name)
    patterns = MODULES[label]
    if name == "LibVPX":
        headers = [output.parents[2] / "Public/vpx" / item for item in patterns]
    else:
        headers = []
        for pattern in patterns:
            matches = [path for path in (checkout / package).glob(pattern) if path.is_file()]
            if not matches:
                raise ValueError(f"{label}: no headers match {package / pattern}")
            headers.extend(path.relative_to(checkout) for path in matches)
    relative = "../" * len(output.parent.parts)
    lines = [f'module "{name}" {{', "    export *", ""]
    lines.extend(f'    header "{relative}{header}"' for header in sorted(headers))
    if name == "MTHellEngineFFI":
        include = package / "include/mthell_engine.h"
        if not (checkout / include).is_file():
            raise ValueError(f"{label}: missing {include}")
        lines.append(f'    textual header "{relative}{include}"')
    lines.append("")
    if name == "UIKitRuntimeUtils":
        lines.append('    use "UIKitRuntimeUtilsHooks"')
    return "\n".join([*lines, "}", ""])
