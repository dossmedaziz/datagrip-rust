#!/usr/bin/env bash
# Throwaway servers for the integration tests.
#   tests/servers.sh up | down | test [cargo test args]
# Uses only containers, a network and an image named rgtest-*.
set -euo pipefail
cd "$(dirname "$0")/.."
KEYS="${RG_KEYS:-$PWD/target/rgtest}"
case "${1:-}" in
up)
  mkdir -p "$KEYS"
  [ -f "$KEYS/id_plain" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEYS/id_plain"
  [ -f "$KEYS/id_enc" ] || ssh-keygen -q -t ed25519 -N keypass -f "$KEYS/id_enc"
  [ -f "$KEYS/id_rsa" ] || ssh-keygen -q -t rsa -b 3072 -N '' -f "$KEYS/id_rsa"
  cat "$KEYS"/id_*.pub > "$KEYS/authorized_keys"
  cat > "$KEYS/Dockerfile" <<'D'
FROM postgres:16
RUN apt-get update && apt-get install -y --no-install-recommends openssh-server && mkdir -p /run/sshd && useradd -m -s /bin/bash tunnel && echo 'tunnel:tunnelpass' | chpasswd && mkdir -p /home/tunnel/.ssh
COPY authorized_keys /home/tunnel/.ssh/authorized_keys
RUN chown -R tunnel /home/tunnel/.ssh && chmod 700 /home/tunnel/.ssh && chmod 600 /home/tunnel/.ssh/authorized_keys
ENTRYPOINT ["/usr/sbin/sshd","-D","-e"]
D
  docker build -q -t rgtest-sshd "$KEYS"
  docker network create rgtest
  docker run -d --name rgtest-pg --network rgtest -e POSTGRES_PASSWORD=pgpass -p 127.0.0.1:55432:5432 postgres:16 \
    -c ssl=on -c ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem -c ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key
  docker run -d --name rgtest-my --network rgtest -e MYSQL_ROOT_PASSWORD=mypass -p 127.0.0.1:53306:3306 mysql:8.4
  docker run -d --name rgtest-maria --network rgtest -e MARIADB_ROOT_PASSWORD=mypass -p 127.0.0.1:53307:3306 mariadb:11
  docker run -d --name rgtest-ssh --network rgtest -p 127.0.0.1:52222:22 rgtest-sshd
  echo "Give the databases about 20 seconds to start." ;;
down)
  docker rm -f rgtest-pg rgtest-my rgtest-maria rgtest-ssh || true
  docker network rm rgtest || true
  docker image rm rgtest-sshd || true ;;
test)
  shift
  RG_KEYS="$KEYS" BURROW_KNOWN_HOSTS="$KEYS/known_hosts" cargo test --test servers -- --ignored "$@" ;;
*) echo "usage: $0 up|down|test"; exit 2 ;;
esac
