from pathlib import Path
import sys

from ios_simulator_seal import catalog_seal_matches

before, after = map(Path, sys.argv[1:])
prefix = "Payload/Telenok.app/"
changed = [prefix + path for path in ("Telenok", "Frameworks/TlkUI.framework/TlkUI", "_CodeSignature/CodeResources")]
assert catalog_seal_matches(before, after, changed)
print("Both IPA seals, ad-hoc signature flags, entitlements and all linker stub bindings passed")
