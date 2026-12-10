# Profiles and services

The default `fast` profile runs `api.unit`. The `with-service` profile runs
`api.integration` with a service that records its lifecycle in `service.log`.
Both checks select on `src/**` and also read `checks.sh` and `settings.txt`.
The group enables input caching and the integration check overrides it.

The project declares the profiles and service phases in `citrus.hrs`.
