#!/usr/bin/env bash
# Build routerlab and install it under /opt/routerlab, then restart the service.
#   deploy/deploy.sh            build + install + restart
#   deploy/deploy.sh --no-build install what is already built
# One-time host setup (nginx site, certificate, password) is in deploy/README.md.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

if [[ "${1:-}" != "--no-build" ]]; then
    cargo build --release
    (cd dashboard && npm run build)
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin"
cp target/release/routerlab "$stage/bin/"
cp -r scenarios "$stage/scenarios"
cp -r dashboard/dist "$stage/dashboard"
find "$stage/dashboard" -name '*.map' -delete   # source maps are not needed in production

sudo mkdir -p /opt/routerlab
sudo rsync -a --delete --chown=root:root --chmod=D755,F644 "$stage/" /opt/routerlab/
sudo chmod 755 /opt/routerlab/bin/routerlab
sudo install -m 644 deploy/routerlab.service /etc/systemd/system/routerlab.service
sudo systemctl daemon-reload
sudo systemctl enable routerlab.service >/dev/null
sudo systemctl restart routerlab.service
sleep 1
systemctl --no-pager --lines=5 status routerlab.service
