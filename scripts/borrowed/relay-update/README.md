# MacBook Docker Desktop relay updates

The one-time installer replaces the relay LaunchAgent and adds a launchd timer
under the dedicated `citrus` account. The timer downloads a signed relay release
into `/Library/CitrusDocker/inbox`. The launcher in the Docker Desktop owner's
GUI session copies the release into its private directory, verifies the
relay-specific signed manifest with the installed Citrus release key, checks
the binary hash and macOS code signature, and starts the verified copy. The
owner, upstream socket and launchd definitions remain fixed on the MacBook.
Worker release manifests use a different signature domain.

The launcher waits for Docker slot directories to clear before restarting.
A failed candidate leaves the previous verified release running. The original
LaunchAgent is preserved at `/Library/CitrusDocker/original-relay.plist`.
The install and upgrades retain the same filtered Unix socket and loopback port.

Run `package.py` from Mac Home with the reviewed Citrus commit, the existing
MacBook release key and public key, and the static distribution directory.
The supplied commit determines the exact relay source. The build runs its relay
tests before compiling and signing. For subsequent releases add
`--channel-only`. This replaces the channel candidate atomically without
rewriting the admin installer. Publish rollback source as a new generation.

The Mac Home distribution listener serves the signed package and initial
installer on `100.65.131.113:18080`. Distribute the installer's SHA-256 through
the lead. The download, `--verify`, and sudo installation use that same file.
After install or update, confirm the activation line in
`/Library/CitrusDocker/run/relay.log`, then run `docker-negative` and
`docker-health` before assigning ordinary Docker checks.
