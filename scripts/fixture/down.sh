#!/usr/bin/env bash
# Stops the fixture and deletes its data.
source "$(dirname "$0")/lib.sh"
podman rm -f -v "$NAME" >/dev/null 2>&1 || true
echo "fixture: down"
