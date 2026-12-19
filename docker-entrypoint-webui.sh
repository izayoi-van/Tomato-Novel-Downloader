#!/usr/bin/env bash
set -euo pipefail

args=()

has_server=false
for arg in "$@"; do
  if [ "$arg" = "--server" ]; then
    has_server=true
    break
  fi
done

if [ "$has_server" = false ]; then
  args+=("--server")
fi

if [ -n "${TOMATO_DATA_DIR:-}" ]; then
  args+=("--data-dir" "${TOMATO_DATA_DIR}")
fi

# The server reads TOMATO_WEB_PASSWORD directly from its environment.
exec /app/tomato-novel-downloader "${args[@]}" "$@"
