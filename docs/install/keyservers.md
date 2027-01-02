# Keyservers

The keyservers hold the keys with which the storage nodes seal everything. Install them first: a storage node without
them takes and gives no data. This page sets up three, `ks1` to `ks3`.

> **All data of the cluster depends on the disks and the certificate keys of these machines.** If all keyservers lose theirs,
> nobody can read any file again. See [Keys](../secure/keys.md).

**You need:** three machines that are not storage nodes ([why](planning.md#what-a-cluster-is-made-of)), their
[certificates](certificates.md), and a local disk with ext4 or XFS for the data directory. On a file system that never
overwrites in place, such as btrfs or ZFS, a destroyed key can stay on the disk, and the keyserver warns of it.

## 1. The program

From the archive `kiseki-server-<architecture>.tar.gz` of a [release](https://github.com/witlox/kiseki/releases) (built on Rocky Linux 9), which has
`kiseki-server`, `kiseki-keyserver` and `kiseki-admin` in it, or [built from source](../develop/build-and-test.md#build). On each of the three:

```bash
# Its user may run it and not read it: then Linux lets no other program of that user look into it.
sudo install -o root -g root -m 0711 kiseki-keyserver /usr/local/bin/
sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin kiseki-keys
sudo install -d -m 0700 -o kiseki-keys -g kiseki-keys /var/lib/kiseki-keyserver
sudo install -d -m 0755 /etc/kiseki
sudo install -d -m 0750 -g kiseki-keys /etc/kiseki/tls
```

## 2. The certificates

On ks1; on the others with their own files:

```bash
sudo install -m 0644 ca.pem /etc/kiseki/tls/ca.pem
sudo install -m 0644 ks1.pem /etc/kiseki/tls/keyserver.pem
sudo install -m 0640 -g kiseki-keys ks1.key /etc/kiseki/tls/keyserver.key
```

## 3. The settings

Take [`examples/keyserver.env`](https://github.com/witlox/kiseki/blob/main/examples/keyserver.env) as `/etc/kiseki/keyserver.env`, mode
`0600`, and put your names in. The three files differ in one line only, `KISEKI_KEYSERVER_NODE_ID`:

```
KISEKI_KEYSERVER_NODE_ID=1
KISEKI_KEYSERVER_PEERS=1=ks1.example.com:9401,2=ks2.example.com:9401,3=ks3.example.com:9401
KISEKI_KEYSERVER_GRPC_ADDR=0.0.0.0:9400
KISEKI_DATA_DIR=/var/lib/kiseki-keyserver
KISEKI_CA_PATH=/etc/kiseki/tls/ca.pem
KISEKI_CERT_PATH=/etc/kiseki/tls/keyserver.pem
KISEKI_KEY_PATH=/etc/kiseki/tls/keyserver.key
KISEKI_KEYSERVER_AUDIT_ADDRS=node1.example.com:9100,node2.example.com:9100,node3.example.com:9100
```

- The host of its own entry in `KISEKI_KEYSERVER_PEERS` is also the address on which a keyserver listens for the others. It has to lead
  to this machine on this machine too: an entry such as `127.0.1.1 ks1.example.com` in `/etc/hosts`, which some
  installers write, has to go.
- `KISEKI_KEYSERVER_AUDIT_ADDRS` are the storage nodes. They keep the record of every rotation and every deletion of a
  key, and without a record nothing of that is done. They need not run yet.
- There is no `KISEKI_PROFILE`: that means production, and storage nodes and keyservers must have the same.
- All variables: [Settings](../reference/settings.md#keyserver).

## 4. Start

Take [`examples/kiseki-keyserver.service`](https://github.com/witlox/kiseki/blob/main/examples/kiseki-keyserver.service) as
`/etc/systemd/system/kiseki-keyserver.service`, on all three, and then:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now kiseki-keyserver
```

**Start all three for the first time.** They make the first key only when every one of them has said that it has none yet. Later two of three are enough.

## How you see that it works

```bash
journalctl -u kiseki-keyserver | grep 'keyserver: '
```

On each of the three there is, after a few seconds:

```
keyserver: joining the key group
keyserver: holding the current epoch; serving
keyserver: this member has a vote in both key groups
```

## What can go wrong

| What you see | Why | What to do |
|---|---|---|
| `refusing to start`, with the name of a variable | It is missing or malformed. Each message names it. | Correct it. |
| `refusing to start`, about locking memory | The right to lock memory is missing. | `LimitMEMLOCK=infinity` in the unit |
| `joining the key group`, and nothing after it | The first start, and one of the others is not there or cannot be reached at port 9401; or its certificate has no `spiffe://cluster/keyserver/…`. | Start all three. Look at their logs, the firewall and the [certificates](certificates.md#what-is-in-each-certificate). |
| It cannot open its data after a change of the certificate | The private key is another file than before. | Put the old `.key` back. |
| `this member has no vote in a key group` | It is being taken in again. | Wait. **Do not stop or empty another one meanwhile.** |

## Afterwards

- Nothing of a keyserver is backed up by Kiseki. What a copy of its disk is worth, and what it endangers, is in
  [Keys](../secure/keys.md#copies-of-a-keyservers-data).
- Keep a copy of the three `.key` files in a safe place.
- Stop a keyserver with `systemctl stop` (the unit sends `SIGINT`), and never more than one at a time.

Next: [Storage Nodes](storage-nodes.md).
