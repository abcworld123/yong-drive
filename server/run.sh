#!/usr/bin/env bash
# Dev loop: loads .env, lets the dev client (:3000) call the API cross-origin, and runs on :8080.
# With watchexec installed, the server rebuilds and restarts on every save.
#
#   ./run.sh                 run (restart on change when watchexec is available)
#   PORT=9000 ./run.sh       any Config variable (see src/config.rs) can be overridden
set -euo pipefail

cd "$(dirname "$0")"

if [[ -f .env ]]; then
    set -a
    # shellcheck disable=SC1091
    source .env
    set +a
fi

export CORS_ALLOWED_ORIGINS="${CORS_ALLOWED_ORIGINS:-http://localhost:3000,http://127.0.0.1:3000}"
export RUST_LOG="${RUST_LOG:-info,yong_drive_server=debug}"

if [[ -z "${AUTH_PASSWORD:-}" ]]; then
    echo "!!! AUTH_PASSWORD is empty, so every login will fail." >&2
    echo "    Put AUTH_PASSWORD='<BCrypt hash>' in .env or pass it as an environment variable." >&2
fi
if ! (exec 3<>/dev/tcp/127.0.0.1/6379) 2>/dev/null; then
    echo "!!! No Redis on localhost:6379, so logins and the listing cache will not work." >&2
fi

if command -v watchexec >/dev/null; then
    exec watchexec --restart --watch src --watch Cargo.toml -- cargo run
fi
echo "==> watchexec not found, running once (cargo install watchexec-cli for restart on save)"
exec cargo run
