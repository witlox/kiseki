# A Tenant's Own Key

A tenant can keep a key of its own in a HashiCorp Vault, in the Transit engine.
Without that key nobody reads the tenant's data from the disks of the cluster, the
keyservers' included. [What it does not protect from](#what-it-does-not-protect-from)
is below.

- It was tested with Vault 1.19; `tests/vault/run.sh` tests another version. OpenBao has the
  same interface.
- KMIP, PKCS#11 and the key services of clouds are not built.
- Without a key of its own a tenant's keys are made and kept by the cluster's
  [keyservers](../install/keyservers.md): who has those has everything.

**Decide before anything is stored.** A tenant has to say that it wants its own key before its
first key is made. There is no way from the one to the other for a tenant that has data, and no
way back.

What you need: a Vault that all storage nodes reach over HTTPS, the certificate of the tenant's
admin, and `KISEKI_KMS_HOSTS` on every storage node.

## What the tenant sets up in its Vault

1. **Let in the storage nodes, and nobody else.** Nodes log in with their own
   certificates. The same authority signs the certificates of keyservers, admins
   and tenants' clients, so the role has to name the nodes:
   `allowed_uri_sans="spiffe://cluster/fabric/*"`. Without it a stolen disk of a
   keyserver has everything that is needed to open the data.

   ```bash
   vault auth enable cert
   vault secrets enable transit
   vault write -f transit/keys/kiseki type=aes256-gcm96
   vault policy write kiseki - <<'POLICY'
   path "transit/encrypt/kiseki" { capabilities = ["update"] }
   path "transit/decrypt/kiseki" { capabilities = ["update"] }
   POLICY
   vault write auth/cert/certs/kiseki certificate=@cluster-ca.pem \
     allowed_uri_sans="spiffe://cluster/fabric/*" token_policies=kiseki token_ttl=10m
   ```

   `update` is enough. With `create` a mistyped name makes a new key.
2. **Give it the cluster's revocation list**, and each new one
   (`vault write auth/cert/crls/kiseki crl=@crl.pem`). Without it a node that
   was evicted is still let in. One that has logged in goes on with its token for
   up to 10 minutes, also when you withdraw the role. To end that at once, take the
   tokens of the nodes back; the others log in again by themselves:
   `vault lease revoke -prefix auth/cert/login`.
3. The key has to be of a type that takes associated data, such as
   `aes256-gcm96` or `chacha20-poly1305`. Others are refused.
4. **Keep a backup of the key.** There is no other copy. If it is lost, the data
   is lost.

## What the operator sets

`KISEKI_KMS_HOSTS` on every storage node: the hosts that nodes may ask, as
`vault.example.org` or `vault.example.org:8200`. A port other than 443 has to be
named. Without it no tenant can have a key of its own. Set it on all nodes
alike: one without it believes a keyserver for a moment after its start.

**Upgrade all keyservers and storage nodes before the first `mark`.** Older ones stop
at it.

## To put it into force

```bash
# A cluster admin, before the tenant stores anything. The tenant's admin can, too.
kiseki-admin own-key mark <tenant-id>
# The tenant's admin.
kiseki-admin own-key use --address https://vault.example.org:8200 \
  --vault-key kiseki --authority vault-ca.pem
kiseki-admin own-key show
```

Between the two nothing can be stored for the tenant; a client is told to try
again. **Do not have anything stored for it before `use` has ended well**: until
then the nodes cannot tell a dishonest keyserver from an honest one. `use` has one
node try the key and another one open what the first wrapped, records in the
control plane what tells the share, waits until no node works with keys that it got
before (about two minutes the first time, and `KISEKI_TENANT_KEY_TTL_SECS` has to be
the same on all nodes), and only then puts it into force. Name the
keyservers (`--keyserver`) and **all storage nodes** (`--control`), since the one
that leads the control plane has to be among them: see the
[CLI](../reference/cli.md#own-key). Only the tenant's admin can say which key it is, or
take the mark back, and the latter only until a node has wrapped a share.

`use` again changes the address, the version or the key. Nothing that is stored is sealed
again. Keep the old key until `show` says that every node has opened the new one.
A node opens it when it next needs the tenant's keys, so one that nobody asks for
the tenant's data says nothing new; a read there makes it ask.

## When the provider does not answer

- Nodes go on with the keys that they have until `KISEKI_TENANT_KEY_TTL_SECS` is
  over (60 s by default, for such a tenant at least 15 s). After that requests of
  that tenant fail and can be tried again. Other tenants do not notice.
- After five failures in a row a node leaves the provider alone for 30 s and then asks
  once. So service can come back up to half a minute after the provider does.
- A mount shows what it has for up to 300 s.
- A provider that takes connections and does not answer costs a request up to 5 s,
  until the node leaves it alone.
- A node that cannot open a tenant's keys frees no small object and no orphan, of
  any tenant, and no system key can be retired. `kiseki_own_key_failing_seconds`
  says for how long it has been so, and the node's log names the tenant.
- A node that starts waits up to 30 s for all providers together.
- See `kiseki-admin own-key show` for how each node fares with the provider.
- With `KISEKI_KMS_HOSTS` a node that is cut off from the control plane for more than
  a minute gets no tenant's keys, until it is back.

## When the tenant destroys its key

Within the same time no node reads or stores anything of that tenant any more. A
client is told to try again, not that the data is gone, because a node cannot tell
a deleted key from a withdrawn right or a mistake.

- **A [shred in Kiseki](retention-and-shred.md#crypto-shred) has to follow**: `kiseki-admin keys shred`, or as
  break-glass. Until then the cleaning up that is named above stands still.
- No retention hold stops a tenant at its own provider, and Kiseki has no record
  of it. `keys shred` does ask for holds.
- After a shred in Kiseki destroy the key at the provider, too: older backups of the
  keyservers' data still have their half.

## What it does not protect from

- A storage node has the keys in memory while it serves the tenant. Who takes
  them out of there can open what they get of that tenant's data, also later. What
  the node has opened with them, such as the secrets of S3 keys, can stay in its
  memory for a while after the key is gone.
- A node that was taken over and leads the control plane can keep any tenant from
  its data, by recording a share for it that nobody has.
- Who has the cluster's certificate authority can make itself a node. The tenant
  sees each use of its key in its Vault's audit log, and there only.
- What goes over the connection passes through the buffers of the HTTP library,
  which are not overwritten.
