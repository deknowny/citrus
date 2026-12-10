# Profiles and services

The default `fast` profile runs `api.unit`. The `with-service` profile runs
`api.integration` with a service that records its lifecycle in `service.log`.
Both checks select on `src/**` and also read `checks.sh` and `settings.txt`.
The group enables input caching and the integration check overrides it.

The example includes both configuration formats. Citrus uses `citrus.ci`
when both files are present. To try the hrust configuration, copy the example
to a scratch Git repository with only `citrus.hrs` as its configuration.
