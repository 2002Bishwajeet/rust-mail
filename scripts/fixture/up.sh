#!/usr/bin/env bash
# Starts the Stalwart fixture in rootless podman on fixed localhost ports and provisions its
# domain. Safe to run again: a running fixture is left as it is.
source "$(dirname "$0")/lib.sh"

case $(podman inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null || echo missing) in
  true) ;;
  false) podman start "$NAME" >/dev/null ;;
  *)
    podman create --name "$NAME" -e STALWART_RECOVERY_ADMIN="$ADMIN" \
      -p "127.0.0.1:$IMAPS_PORT:993" -p "127.0.0.1:$SMTPS_PORT:465" -p "127.0.0.1:$HTTP_PORT:8080" \
      "$IMAGE" >/dev/null
    podman cp "$DIR/stalwart.json" "$NAME:/etc/stalwart/config.json"
    podman start "$NAME" >/dev/null
    ;;
esac

ready() { curl -sf -o /dev/null "http://127.0.0.1:$HTTP_PORT/healthz/ready"; }
for _ in $(seq 240); do ready && break; sleep 0.5; done
ready || { echo "fixture: not ready after 120 s" >&2; podman logs --tail 20 "$NAME" >&2; exit 1; }

if ! jmap '[["x:Domain/query",{},"q"]]' | grep -q '"ids":\["'; then
  jmap '[
    ["x:Domain/set",{"create":{"d":{"name":"'"$DOMAIN"'","certificateManagement":{"@type":"Manual"},
      "dkimManagement":{"@type":"Manual"},"dnsManagement":{"@type":"Manual"}}}},"c"],
    ["x:SystemSettings/set",{"update":{"singleton":{"defaultHostname":"mail.'"$DOMAIN"'","defaultDomainId":"#d"}}},"s"]
  ]' >/dev/null
fi
# Stalwart's default inbound throttles (25 mails per sender domain and recipient per hour) make the
# send tests fail once a day's runs have used them up. Destroyed throttles apply after a restart.
if jmap '[["x:MtaInboundThrottle/query",{},"q"]]' | grep -q '"ids":\["'; then
  jmap '[["x:MtaInboundThrottle/query",{},"q"],
    ["x:MtaInboundThrottle/set",{"#destroy":{"resultOf":"q","name":"x:MtaInboundThrottle/query","path":"/ids"}},"d"]]' >/dev/null
  podman restart "$NAME" >/dev/null
  for _ in $(seq 240); do ready && break; sleep 0.5; done
  ready || { echo "fixture: not ready after restart" >&2; exit 1; }
fi

echo "fixture: up (IMAPS 127.0.0.1:$IMAPS_PORT, SMTPS 127.0.0.1:$SMTPS_PORT)"
