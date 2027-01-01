#!/usr/bin/env bash
# Test the key provider client (ADR-028, "As built") against a real Vault, in a container that is
# gone afterwards. `VAULT_IMAGE` names another version, or OpenBao.
set -euo pipefail
cd "$(dirname "$0")/../.."
image="${VAULT_IMAGE:-hashicorp/vault:1.19}"
dir="$(mktemp -d "${TMPDIR:-/tmp}/kiseki-vault.XXXXXX")"
chmod 777 "$dir"
name="kiseki-vault-test-$$"
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; rm -r -- "$dir" 2>/dev/null || true' EXIT
port="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
docker run -d --name "$name" --cap-add IPC_LOCK --network host -v "$dir:/certs" \
  --entrypoint vault "$image" server -dev-tls -dev-tls-cert-dir=/certs \
  -dev-tls-san=localhost -dev-root-token-id=root "-dev-listen-address=127.0.0.1:$port" >/dev/null
up=""
for _ in $(seq 50); do
  curl -fsk "https://localhost:$port/v1/sys/health" >/dev/null 2>&1 && up=1 && break
  sleep 0.2
done
if [ -z "$up" ]; then docker logs "$name" | tail -20; exit 1; fi
KISEKI_TEST_VAULT="https://localhost:$port" KISEKI_TEST_VAULT_CA="$dir/vault-ca.pem" \
  cargo test --locked -p kiseki-server --bin kiseki-server -- --ignored --exact --nocapture \
  own_keys::tests::real_vault::a_real_vault_does_what_is_asked_of_it
