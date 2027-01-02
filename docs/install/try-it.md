# Try It on One Machine

A server on your own machine, to look at Kiseki and to develop against it.

> **Not for data that you want to keep.** What this page starts has no certificates and asks nobody who they are: everybody who reaches
> its ports may read and change everything. What is stored there stays open when you turn protection on later. For a real
> cluster begin with [Plan a Cluster](planning.md).

## With Docker

You need Docker with Compose, and `curl`. The image is built from source at the first start, which takes a while.

```bash
git clone https://github.com/witlox/kiseki.git
cd kiseki
docker compose up --build --detach --wait
```

`--wait` returns when the server has its key from the keyservers and can store data. Ask it yourself:

```bash
curl -s http://localhost:9090/health        # OK
```

What runs then:

| Container | Port on your machine | What for |
|---|---|---|
| `kiseki-server` | 9000 | S3 |
| | 2049 | NFS |
| | 9090 | [web page](../operate/dashboard.md) at <http://localhost:9090/ui>, metrics, `/health` |
| | 9100, 9101 | gRPC |
| `kiseki-keyserver1` to `3` | – | the keys |
| `keyserver-pki` | – | makes the certificates of the keyservers, and ends |
| `jaeger` | 16686 | traces at <http://localhost:16686> |
| `keycloak` | 8080 | an identity provider for the tests; the server does not use it |

Store something and read it back:

```bash
curl -X PUT http://localhost:9000/test-bucket
curl -X PUT --data-binary 'hello' http://localhost:9000/test-bucket/hello.txt
curl http://localhost:9000/test-bucket/hello.txt
```

The administrator's program is in the container:

```bash
docker compose exec kiseki-server kiseki-admin status
```

`docker compose down` stops it, and `docker compose down --volumes` removes its data too. Names and small files may be in the container itself and not in
its volume: take `docker compose down` as the end of your data either way.

## Three nodes

```bash
docker compose -f docker-compose.3node.yml up --build --detach --wait
for port in 9090 9091 9092; do curl -s http://localhost:$port/health; echo; done
```

S3 is at the ports 9000, 9010 and 9020, and the web page is at 9090, 9091 and 9092. Stop the first stack before: they use the same ports.
`docker-compose.3node-tls.yml` is for the tests of NFS over TLS.

## From source, without Docker

[Build it](../develop/build-and-test.md#build), and start the server with
[`examples/single-machine.env`](https://github.com/witlox/kiseki/blob/main/examples/single-machine.env):

```bash
cargo build --release -p kiseki-server --bins
set -a; . examples/single-machine.env; set +a
./target/release/kiseki-server
```

It takes no arguments; all its settings are environment variables. This file sets `KISEKI_PROFILE=dev` and
`KISEKI_DEV_INSECURE_MASTER_KEY=1`: instead of a keyserver, a key that is written in the source code. The data is in `~/kiseki-data`. The
listeners are on `127.0.0.1`, but for port 9150, which listens on every address: block it in your firewall.

The `curl` commands above work for it too. `Ctrl-C` ends it cleanly.

## Where to go from here

- [S3](../clients/s3.md), [NFS](../clients/nfs.md), [FUSE Mount](../clients/fuse-mount.md), [Python and C](../clients/python-and-c.md)
- [Plan a Cluster](planning.md)
