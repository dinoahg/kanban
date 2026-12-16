#!/usr/bin/env bash
#
# Start the kanban server on port 51111.
#
# Usage:
#   ./start.sh            Start the server (builds first if the binary is missing)
#   ./start.sh --build    Rebuild the web UI and release binaries, then start
#   ./start.sh --help     Show usage
#
# If port 51111 is already in use, the process listening on it is killed
# (SIGTERM, then SIGKILL if it doesn't exit) before the server starts.
# The server runs in the foreground; press Ctrl+C to stop it.

set -euo pipefail

PORT=51111
BIN="target/release/server"

usage() {
  cat <<EOF
Usage: ./start.sh [--build] [-h|--help]

Starts the kanban server on port $PORT (http://127.0.0.1:$PORT).
If the port is already in use, the process listening on it is killed first.

Options:
  --build     Rebuild the web UI and release binaries before starting
  -h, --help  Show this help
EOF
}

BUILD=0
for arg in "$@"; do
  case "$arg" in
    --build) BUILD=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $arg" >&2; usage >&2; exit 1 ;;
  esac
done

cd "$(dirname "${BASH_SOURCE[0]}")"

if [[ $BUILD -eq 0 && ! -x $BIN ]]; then
  echo "$BIN not found; building."
  BUILD=1
fi

if [[ $BUILD -eq 1 ]]; then
  pnpm --filter @vibe/local-web run build
  cargo build --release --bin server --bin vibe-kanban-mcp
fi

pids=$(lsof -ti "tcp:$PORT" -sTCP:LISTEN || true)
if [[ -n $pids ]]; then
  echo "Port $PORT in use by PID(s): $(echo $pids | tr '\n' ' '); killing."
  kill $pids 2>/dev/null || true
  for _ in $(seq 1 50); do
    lsof -ti "tcp:$PORT" -sTCP:LISTEN >/dev/null 2>&1 || break
    sleep 0.1
  done
  pids=$(lsof -ti "tcp:$PORT" -sTCP:LISTEN || true)
  if [[ -n $pids ]]; then
    kill -9 $pids 2>/dev/null || true
    sleep 0.5
  fi
fi

echo "Starting server on port $PORT"
PORT=$PORT exec "./$BIN"
