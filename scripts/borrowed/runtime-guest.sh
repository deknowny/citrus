#!/bin/bash
set -euo pipefail
export PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
install -d -m 755 /usr/local/lib/docker/cli-plugins /etc/docker
tar -xzf /mnt/citrus-seed/docker-engine.tgz -C /usr/local/bin --strip-components=1
install -m 755 /mnt/citrus-seed/docker-compose /usr/local/lib/docker/cli-plugins/docker-compose
cat >/etc/systemd/system/citrus-docker.service <<'UNIT'
[Unit]
After=network.target
[Service]
Type=notify
ExecStart=/usr/local/bin/dockerd --host=unix:///run/docker.sock
Restart=on-failure
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now citrus-docker.service
docker load -i /mnt/citrus-seed/hello.tar
docker tag sha256:eb84fdc6f2a3a064445bb2a2fbc89c515666c428d6c96b6ab68a4cd218819688 citrus/hello-world:arm64
