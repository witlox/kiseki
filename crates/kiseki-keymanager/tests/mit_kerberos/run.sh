#!/usr/bin/env bash
# Tickets of a real KDC: starts one of MIT Kerberos on this machine, for itself alone, and lets a
# client of MIT Kerberos talk to `examples/accept_ticket.rs`, once with each kind of encryption.
# It needs krb5kdc, kadmin.local, kinit and a C compiler. CI has none, so nothing runs this by itself.
# Usage: run.sh <a new directory for its files>. With FIPS=1 the server is a FIPS build, and the KDC
# gives out SHA-2 only, for the session too.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
dir=$1
mkdir "$dir"
dir=$(cd "$dir" && pwd)
port=${PORT:-18888}
sha2="aes256-cts-hmac-sha384-192 aes128-cts-hmac-sha256-128"
if [ -n "${FIPS:-}" ]; then
  etypes=$sha2; only="permitted_enctypes = $sha2"; features="--features fips"
else
  etypes="$sha2 aes256-cts-hmac-sha1-96 aes128-cts-hmac-sha1-96"; only=; features=
fi
cat > "$dir/krb5.conf" <<CONF
[libdefaults]
  default_realm = EXAMPLE.ORG
  dns_lookup_kdc = false
  dns_canonicalize_hostname = false
  rdns = false
  $only
[realms]
  EXAMPLE.ORG = {
    kdc = 127.0.0.1:$port
  }
[domain_realm]
  .example.org = EXAMPLE.ORG
CONF
cat > "$dir/kdc.conf" <<CONF
[kdcdefaults]
  kdc_listen = 127.0.0.1:$port
  kdc_tcp_listen = 127.0.0.1:$port
[realms]
  EXAMPLE.ORG = {
    database_name = $dir/principal
    key_stash_file = $dir/stash
    acl_file = $dir/acl
    supported_enctypes = aes256-cts-hmac-sha384-192:normal aes128-cts-hmac-sha256-128:normal aes256-cts-hmac-sha1-96:normal aes128-cts-hmac-sha1-96:normal
  }
CONF
export KRB5_CONFIG=$dir/krb5.conf KRB5_KDC_PROFILE=$dir/kdc.conf KRB5CCNAME=FILE:$dir/cache
export KRB5RCACHENAME=none:
kdb5_util create -s -r EXAMPLE.ORG -P "$(head -c 18 /dev/urandom | base64)" > /dev/null
kadmin.local -q "addprinc -randkey alice" > /dev/null
kadmin.local -q "ktadd -norandkey -k $dir/alice.keytab alice" > /dev/null
krb5kdc -n > "$dir/kdc.log" 2>&1 & kdc=$!
trap 'kill $kdc' EXIT
cc -Wall -o "$dir/client" "$here/client.c" -lgssapi_krb5
cd "$here/../.."
cargo build --locked -q -p kiseki-keymanager $features --example accept_ticket
accept=$(cargo build --locked -q --message-format=json -p kiseki-keymanager $features --example accept_ticket |
  sed -n 's/.*"executable":"\([^"]*accept_ticket\)".*/\1/p' | tail -1)
for _ in $(seq 20); do kinit -k -t "$dir/alice.keytab" alice 2> /dev/null && break; sleep 0.1; done
klist -s
for etype in $etypes; do
  name=node-${etype//[^0-9]/}.example.org
  kadmin.local -q "addprinc -randkey -e $etype:normal nfs/$name" > /dev/null
  kadmin.local -q "ktadd -norandkey -k $dir/$name.keytab nfs/$name" > /dev/null
  for mode in answer no-answer; do
    run=$etype-$mode
    proof=; [ $mode = no-answer ] || proof=yes
    mkfifo "$dir/$run.to" "$dir/$run.from"
    tee "$dir/$run.said" < "$dir/$run.to" |
      "$accept" "$dir/$name.keytab" > "$dir/$run.from" & server=$!
    "$dir/client" "nfs@$name" $proof 3> "$dir/$run.to" 4< "$dir/$run.from"
    wait $server
    # What the unit test `tickets_of_mit_kerberos_are_taken` reads.
    {
      date +%s
      od -An -v -tx1 "$dir/$name.keytab" | tr -d ' \n'
      echo
      sed -n 's/^ticket //p' "$dir/$run.said"
    } > "$dir/$run.txt"
  done
  echo "$etype: taken, and signed and sealed messages go both ways"
done
