#!/usr/bin/env bash
# Starts the Stalwart fixture in rootless podman on fixed localhost ports and provisions its
# domain. Safe to run again: a running fixture is left as it is.
source "$(dirname "$0")/lib.sh"

state=$(podman inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null || echo missing)
# A container created before the POP3 ports were published can't gain them: recreate it.
if [ "$state" != missing ] && ! podman inspect -f '{{json .HostConfig.PortBindings}}' "$NAME" | grep -q '"110/tcp"'; then
  podman rm -f -v "$NAME" >/dev/null
  state=missing
fi
case $state in
  true) ;;
  false) podman start "$NAME" >/dev/null ;;
  *)
    podman create --name "$NAME" -e STALWART_RECOVERY_ADMIN="$ADMIN" \
      -p "127.0.0.1:$IMAPS_PORT:993" -p "127.0.0.1:$SMTPS_PORT:465" -p "127.0.0.1:$HTTP_PORT:8080" \
      -p "127.0.0.1:$POP3S_PORT:995" -p "127.0.0.1:$POP3_PORT:110" \
      "$IMAGE" >/dev/null
    podman cp "$DIR/stalwart.json" "$NAME:/etc/stalwart/config.json"
    podman start "$NAME" >/dev/null
    ;;
esac

ready() { curl -sf -o /dev/null "http://127.0.0.1:$HTTP_PORT/healthz/ready"; }
wait_ready() {
  for _ in $(seq 240); do ready && break; sleep 0.5; done
  ready || { echo "fixture: not ready after 120 s" >&2; podman logs --tail 20 "$NAME" >&2; exit 1; }
}
wait_ready

if ! jmap '[["x:Domain/query",{},"q"]]' | grep -q '"ids":\["'; then
  jmap '[
    ["x:Domain/set",{"create":{"d":{"name":"'"$DOMAIN"'","certificateManagement":{"@type":"Manual"},
      "dkimManagement":{"@type":"Manual"},"dnsManagement":{"@type":"Manual"}}}},"c"],
    ["x:SystemSettings/set",{"update":{"singleton":{"defaultHostname":"mail.'"$DOMAIN"'","defaultDomainId":"#d"}}},"s"]
  ]' >/dev/null
fi
restart=false
# Stalwart's default inbound throttles (25 mails per sender domain and recipient per hour) make the
# send tests fail once a day's runs have used them up. Destroyed throttles apply after a restart.
if jmap '[["x:MtaInboundThrottle/query",{},"q"]]' | grep -q '"ids":\["'; then
  jmap '[["x:MtaInboundThrottle/query",{},"q"],
    ["x:MtaInboundThrottle/set",{"#destroy":{"resultOf":"q","name":"x:MtaInboundThrottle/query","path":"/ids"}},"d"]]' >/dev/null
  restart=true
fi
# Stalwart listens for POP3 with implicit TLS (995) only; add plain POP3 (110) for STLS tests.
if ! jmap '[["x:NetworkListener/get",{},"g"]]' | grep -q '"\[::\]:110"'; then
  jmap '[["x:NetworkListener/set",{"create":{"p":{"name":"pop3","bind":{"[::]:110":true},
    "protocol":"pop3","useTls":true,"implicitTls":false}}},"c"]]' >/dev/null
  restart=true
fi
if $restart; then
  podman restart "$NAME" >/dev/null
  wait_ready
fi

echo "fixture: up (IMAPS 127.0.0.1:$IMAPS_PORT, SMTPS 127.0.0.1:$SMTPS_PORT, POP3S 127.0.0.1:$POP3S_PORT, POP3 127.0.0.1:$POP3_PORT)"
