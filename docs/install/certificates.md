# Certificates and Roles

Every connection in a cluster is TLS, and both sides show a certificate. The certificate also says **what its
holder may do**. This page makes all certificates of a cluster of three storage nodes and three keyservers with
`openssl`. If you have a certificate authority already, let it issue certificates with the same fields.

You need `openssl` 1.1.1 or later, and a machine for the CA that is not part of the cluster.

## What is in each certificate

Every certificate comes from **one CA**, which signs for this cluster only. Whoever holds the key of that CA can
make an administrator of the cluster: keep it offline.

| For | URI (subject alternative name) | DNS name | Subject | Extended key usage |
|---|---|---|---|---|
| Storage node | exactly one: `spiffe://cluster/fabric/<host>` | its host name | any | server and client |
| Keyserver | `spiffe://cluster/keyserver/<name>` | its host name | any | server and client |
| Cluster administrator | **none** | – | `CN=<person>`, `OU=admin` | client |
| On-call, read only | none | – | `CN`, `OU=sre-on-call` | client |
| On-call, may also start repairs | none | – | `CN`, `OU=sre-incident-response` | client |
| Tenant's administrator | exactly one: `spiffe://kiseki/tenant/<id>` | – | `CN=<person>`, `OU=tenant-admin` | client |
| Tenant's program or mount | exactly one: `spiffe://kiseki/tenant/<id>` | – | any, without an `OU` from this table | client |
| Receiver of a tenant's audit records | exactly one: `spiffe://kiseki/tenant/<id>` | – | `CN`, `OU=audit-receiver` | client |

All of it is compared letter by letter:

- `<host>` is the host of the node in `KISEKI_RAFT_PEERS`, in lower case and without a dot at the end. Otherwise
  the node does not start.
- `<id>` is the tenant's id in lower case with hyphens. [Creating the tenant](first-tenant.md) prints it.
- A person's certificate has one role. With two of the `OU` values for administrators it has none.
- The name in `CN` is what the audit records say. Give every person their own certificate. Some steps need two
  administrators, and compare these names.
- An administrator's certificate with a `spiffe://` URI in it cannot rotate or destroy keys.

The fields are read by `crates/kiseki-transport/src/roles.rs`. The tests make such certificates in
`crates/kiseki-acceptance/tests/steps/mtls_certs.rs` and in `tests/e2e/gen-keyserver-pki.sh`.

## 1. The CA

```bash
mkdir kiseki-ca && cd kiseki-ca && umask 077

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out ca.key
openssl req -x509 -new -key ca.key -sha256 -days 3650 -subj "/CN=kiseki-ca" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" -out ca.pem
```

## 2. A command that issues a certificate

Save this as `issue.sh` in the same directory. If there is a key of that name already, it is used again: that is
[what you want when you renew](#renew-a-certificate).

```bash
#!/bin/sh
# issue.sh NAME SUBJECT DAYS USAGE [SUBJECT-ALTERNATIVE-NAMES]
set -eu; umask 077
[ -f "$1.key" ] || openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1.key"
{
  echo "basicConstraints = critical,CA:FALSE"
  echo "extendedKeyUsage = $4"
  [ -z "${5:-}" ] || echo "subjectAltName = $5"
} > "$1.ext"
openssl req -new -key "$1.key" -subj "$2" -out "$1.csr"
openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial \
  -days "$3" -sha256 -extfile "$1.ext" -out "$1.pem"
rm "$1.csr" "$1.ext"
```

## 3. The machines

```bash
for n in 1 2 3; do
  h=node$n.example.com
  sh issue.sh node$n "/CN=$h" 365 "serverAuth, clientAuth" \
    "DNS:$h, IP:10.0.0.1$n, URI:spiffe://cluster/fabric/$h"

  h=ks$n.example.com
  sh issue.sh ks$n "/CN=$h" 365 "serverAuth, clientAuth" \
    "DNS:$h, URI:spiffe://cluster/keyserver/ks$n"
done
```

Put the real address of each node in place of `10.0.0.1$n`. NFS clients that read directly from the nodes (pNFS)
compare it. Without it they read through one node, which is slower, and the node says so in its log when it starts.

## 4. The first administrator

```bash
sh issue.sh admin-alice "/CN=alice/OU=admin" 365 "clientAuth"
```

Issue a second one for another person: [some steps](../operate/nodes.md#forcing-a-dead-node-out) need two. The
certificates of tenants come later, in [First Tenant](first-tenant.md).

## 5. Look at the result

```bash
openssl verify -CAfile ca.pem node1.pem ks1.pem admin-alice.pem
openssl x509 -in node1.pem -noout -subject -ext subjectAltName,extendedKeyUsage
```

The second command has to show:

```
subject=CN=node1.example.com
X509v3 Extended Key Usage:
    TLS Web Server Authentication, TLS Web Client Authentication
X509v3 Subject Alternative Name:
    DNS:node1.example.com, IP Address:10.0.0.11, URI:spiffe://cluster/fabric/node1.example.com
```

## 6. Bring them to the machines

`ca.pem`, the machine's own `.pem` and its own `.key`, and nothing else. **`ca.key` stays where it is.**

| Machine | Files in `/etc/kiseki/tls/` | Readable by |
|---|---|---|
| node1 | `ca.pem`, `node1.pem` as `node.pem`, `node1.key` as `node.key` | the user of the service |
| ks1 | `ca.pem`, `ks1.pem` as `keyserver.pem`, `ks1.key` as `keyserver.key` | the user of the service |

> **Back up the key files of the keyservers, and never change them.** A keyserver seals its own disk with a key
> that it makes from the bytes of this file. With another file, or the same key in another format, it cannot open
> its disk, as if that were lost ([Keys](../secure/keys.md#a-keyservers-private-key)). A storage node does not start with
> another file either. If you lose the files of all keyservers at once,
> the data of the cluster is gone.

## Renew a certificate

Certificates end; the program does not remind you. Look at `openssl x509 -in node1.pem -noout -enddate`, and renew in time.

1. Issue the certificate again **with the same `.key` file**: `issue.sh` does that if the key is in the directory.
2. Replace the `.pem` on the machine. Do not touch the `.key`.
3. Restart the program. Certificates are read at the start only. One machine at a time: for storage nodes as in
   [Upgrades](../operate/upgrades.md#node-by-node), for keyservers wait for
   `this member has a vote in both key groups` in the log before the next one.

If the key itself has to go, for example because somebody has seen it:

- **Keyserver**: it has to start with an empty data directory and get everything from the others. Do that with one
  keyserver at a time, and go on only when it has logged `this member has a vote in both key groups`. Never with a
  single keyserver, and never with more than one at once: **that loses all data of the cluster**.
- **Storage node**: stop it, put the new key and certificate in place, move the directory `keys/epochs` of its data directory
  away, and start it. That directory holds no key that data is sealed with.
- Then [revoke](#revoke-a-certificate) the old certificate.

## Revoke a certificate

A certificate is valid until it ends, unless it is on a revocation list. All listeners with TLS look at
the list in `KISEKI_CRL_PATH`. They read it **once, at the start**.

Once, in the directory of the CA:

```bash
touch index.txt; echo 01 > crlnumber
cat > crl.cnf <<'EOF'
[ca]
default_ca = kiseki
[kiseki]
database = index.txt
crlnumber = crlnumber
default_md = sha256
default_crl_days = 3650
EOF
```

For each certificate to revoke:

```bash
openssl ca -config crl.cnf -cert ca.pem -keyfile ca.key -revoke admin-alice.pem
openssl ca -config crl.cnf -cert ca.pem -keyfile ca.key -gencrl -out crl.pem
```

Bring `crl.pem` to **every** storage node and keyserver, set `KISEKI_CRL_PATH=/etc/kiseki/tls/crl.pem`, and restart
them one after the other. Until a machine has restarted, it still lets the holder in. If you have intermediate CAs, the file needs the list of
each of them: with a list in place, a certificate whose CA has none in the file is refused. The date of the next
update in the list is not checked.

To shut out one client quickly, take its rights or its [access key](../reference/cli.md#access-key) away instead: that works without a
restart.

Next: [Keyservers](keyservers.md).
