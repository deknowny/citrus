# Example

A project whose checks are Make targets.

The example declares the same checks in `citrus.ci` and `citrus.hrs`.
In a copy of the example, remove `citrus.ci` to try the hrust configuration
with `citrus check`, `citrus targets`, or `citrus plan`. Citrus gives
`citrus.ci` and `.citrus/*.ci` precedence over `citrus.hrs`.

The hrust loader supports checks and groups, path and read globs, touched
conditions, cache overrides, and static command steps. Keep the declarations
in the root `citrus.hrs` for this version.
