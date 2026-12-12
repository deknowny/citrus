def direct_bundle_script(content, python, mode, control, *, store_archive=False):
    unpack = 'unzip -qq -d "$WORK_DIR" "$UNPROCESSED_ARCHIVE_PATH"'
    test_archive = 'unzip -t -qq "$OUTPUT_PATH"'
    if content.count(unpack) != 1 or content.count(test_archive) != 1 or "readonly SHOULD_VERIFY=1\n" not in content:
        raise ValueError("the simulator signing recipe has changed")
    tool = [python, mode, str(BUNDLE_DIRECTORY_TOOL)]
    assemble = shlex.join([*tool, control]) + ' "$WORK_DIR"'
    verify = shlex.join([*tool, "--verify"]) + ' "$OUTPUT_PATH"'
    if store_archive:
        # The app bundler reopens embedded ZIPs before compressing the IPA.
        content = content.replace("readonly SHOULD_COMPRESS=1\n", "readonly SHOULD_COMPRESS=0\n")
    return (
        content.replace(unpack, assemble).replace(test_archive, verify)
        .replace("Verify the CRC checksums in the zip file by running unzip -t", "Verify the CRC of each archive entry")
    )


def fuse_simulator_bundle(actions, stage, target):
    bundles = [row for row in actions if row["outputs"][0].endswith("/unprocessed_archive.zip")]
    if not any(row["label"] == target for row in bundles):
        raise ValueError("missing the unsigned simulator application archive")
    writes = {name: row["write"] for row in actions if "write" in row for name in row["outputs"]}
    for bundle in bundles:
        archive, = bundle["outputs"]
        consumers = [row for row in actions if archive in row["inputs"]]
        if len(consumers) != 1 or consumers[0]["label"] != bundle["label"]:
            raise ValueError(f"{archive}: expected one signing action to consume the unsigned archive")
        signer = consumers[0]
        output, = signer["outputs"]
        # A debug framework can use the bundle ZIP as-is without unpacking it.
        if signer["argv"] == ["/bin/bash", "-c", f"cp -p '{archive}' '{output}'"]:
            continue
        python, mode, tool, control = bundle["argv"]
        if mode != "-B" or not tool.endswith("/bundletool/bundletool.py"):
            raise ValueError(f"{archive}: unexpected simulator bundle tool")
        script = Path(signer["argv"][0]).relative_to(stage)
        generated = writes[str(script)]
        generated["content"] = direct_bundle_script(
            generated["content"], python, mode, control, store_archive=output.endswith(".zip"),
        )
        inputs = (set(signer["inputs"]) - {archive}) | set(bundle["inputs"]) | {str(BUNDLE_DIRECTORY_TOOL)}
        signer["inputs"] = sorted(inputs)
        signer["env"] = {**bundle["env"], **signer["env"]}
        actions.remove(bundle)
