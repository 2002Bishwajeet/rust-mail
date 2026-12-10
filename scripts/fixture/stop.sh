#!/usr/bin/env bash
# Stops the fixture but keeps its data, as a server outage would; up.sh starts it again.
source "$(dirname "$0")/lib.sh"
podman stop --time 1 "$NAME" >/dev/null
echo "fixture: stopped"
