# Shared by up.sh, down.sh and seed.sh. crates/fixture/src/lib.rs repeats the ports and accounts.
set -euo pipefail
NAME=rust-mail-fixture
IMAGE=docker.io/stalwartlabs/stalwart:v1.2.4
DOMAIN=rust-mail.test
ADMIN=admin:fixture-admin
IMAPS_PORT=31993
SMTPS_PORT=31465
POP3S_PORT=31995
POP3_PORT=31110
HTTP_PORT=31080
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

# Stalwart's management API is JMAP with the urn:stalwart:jmap capability. A rejected call still
# answers 200 (RFC 8620 §3.6), so failures are found in the body.
jmap() {
  local out
  out=$(curl -sSf -u "$ADMIN" -H 'Content-Type: application/json' "http://127.0.0.1:$HTTP_PORT/jmap/" \
    -d "{\"using\":[\"urn:ietf:params:jmap:core\",\"urn:stalwart:jmap\"],\"methodCalls\":$1}")
  if grep -qE '"not(Created|Updated|Destroyed)":\{"|\["error",' <<<"$out"; then
    echo "fixture: management call failed: $out" >&2
    return 1
  fi
  echo "$out"
}
