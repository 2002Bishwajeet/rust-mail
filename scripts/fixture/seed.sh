#!/usr/bin/env bash
# Resets the fixture to its known state: deletes every account, recreates alice and bob
# (password <name>-fixture-pw), and appends corpus/<mailbox>/*.eml to alice's mailboxes.
# Bob starts empty. Needs up.sh first.
source "$(dirname "$0")/lib.sh"

domain=$(jmap '[["x:Domain/query",{},"q"]]' | grep -oE '"ids":\["[^"]+"' | cut -d'"' -f4)
[ -n "$domain" ] || { echo "fixture: no domain, run scripts/fixture/up.sh first" >&2; exit 1; }

user() { echo '"'"$1"'":{"@type":"User","name":"'"$1"'","domainId":"'"$domain"'","credentials":{"0":{"@type":"Password","secret":"'"$1"'-fixture-pw"}}}'; }
jmap '[
  ["x:Account/query",{},"q"],
  ["x:Account/set",{"#destroy":{"resultOf":"q","name":"x:Account/query","path":"/ids"}},"d"],
  ["x:Account/set",{"create":{'"$(user alice),$(user bob)"'}},"c"]
]' >/dev/null

imap=(curl -sSf --insecure -u "alice@$DOMAIN:alice-fixture-pw")
"${imap[@]}" "imaps://127.0.0.1:$IMAPS_PORT/" -X 'CREATE Archive (USE (\Archive))' >/dev/null
count=0
for eml in "$DIR"/corpus/*/*.eml; do
  mailbox=$(basename "$(dirname "$eml")")
  # Stalwart names the \Sent mailbox "Sent Items".
  [ "$mailbox" = Sent ] && mailbox=Sent%20Items
  "${imap[@]}" -T "$eml" "imaps://127.0.0.1:$IMAPS_PORT/$mailbox"
  count=$((count + 1))
done
echo "fixture: seeded alice@$DOMAIN with $count messages, bob@$DOMAIN empty"
