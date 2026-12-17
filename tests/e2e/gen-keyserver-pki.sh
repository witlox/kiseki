#!/bin/sh
# Test-only PKI for the compose keyservers (GH #109).
#
#   gen-keyserver-pki.sh OUTDIR NODE...
#
# Writes to OUTDIR (idempotent: does nothing if OUTDIR/ca.pem exists):
#   ca.pem, ca.key               test CA (insecure: test-only)
#   ks-1.pem … ks-3.pem (+.key)  keyserver certs: DNS kiseki-keyserverN,
#                                URI spiffe://cluster/keyserver/ks-N,
#                                server + client auth (members are each
#                                other's Raft clients)
#   NODE.pem (+.key)             one storage-node cert per NODE: URI
#                                spiffe://cluster/fabric/NODE, client auth
#
# A storage node fetches the system master key only with a `fabric`
# certificate, and accepts it only from a `keyserver` one (ADR-007
# amendment 2026-12-16). POSIX sh + openssl so it runs in the compose
# `keyserver-pki` init container (alpine).
set -eu

out="$1"
shift
mkdir -p "$out"
if [ -f "$out/ca.pem" ]; then
    echo "keyserver PKI already present in $out"
    exit 0
fi
cd "$out"

key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1" 2>/dev/null; }

key ca.key
openssl req -x509 -new -key ca.key -sha256 -days 3650 \
    -subj "/CN=kiseki-test-keyserver-ca/O=kiseki-test" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -out ca.pem

# leaf NAME CN EXT_FILE
leaf() {
    key "$1.key"
    openssl req -new -key "$1.key" -subj "/CN=$2/O=kiseki-test" -out "$1.csr"
    openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial \
        -days 3650 -sha256 -extfile "$3" -out "$1.pem" 2>/dev/null
    rm -f "$1.csr" "$3"
}

for n in 1 2 3; do
    cat > "ks-$n.ext" <<EOF
basicConstraints = CA:FALSE
extendedKeyUsage = serverAuth, clientAuth
subjectAltName = DNS:kiseki-keyserver$n, DNS:localhost, IP:127.0.0.1, URI:spiffe://cluster/keyserver/ks-$n
EOF
    leaf "ks-$n" "kiseki-keyserver$n" "ks-$n.ext"
done

for node in "$@"; do
    cat > "$node.ext" <<EOF
basicConstraints = CA:FALSE
extendedKeyUsage = clientAuth
subjectAltName = DNS:$node, URI:spiffe://cluster/fabric/$node
EOF
    leaf "$node" "$node" "$node.ext"
done

rm -f ca.srl
# Containers run as different users; test-only material.
chmod 0644 ./*.pem ./*.key
echo "keyserver PKI written to $out"
