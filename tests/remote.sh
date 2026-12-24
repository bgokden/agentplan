#!/usr/bin/env bash
# Opens the dashboard from another computer in the ways the README describes.
# Two containers stand in for the computers. Needs Docker and a Linux build.
# Usage: tests/remote.sh target/debug/agentplan
set -euo pipefail

binary=$(realpath "$1")
repo=$(realpath "$(dirname "$0")/..")
net=agentplan-remote-$$
server=$net-server
laptop=$net-laptop

cleanup() {
  docker rm -f "$server" "$laptop" >/dev/null 2>&1 || true
  docker network rm "$net" >/dev/null 2>&1 || true
}
trap cleanup EXIT

on() { docker exec "$@"; }
# The HTTP status the laptop gets, or 000 if it cannot connect.
status() { on "$laptop" curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$@" || true; }
expect() {
  if [ "$2" != "$3" ]; then echo "FAILED: $1: expected $2, got $3"; exit 1; fi
  echo "ok: $1"
}
# Reading, writing and live updates, as a browser at this address does them.
works_at() {
  expect "$1 shows the dashboard" 200 "$(status "$1/")"
  expect "$1 accepts changes" 200 "$(status -H "Origin: $1" -H 'Content-Type: application/json' -d '{"goal":"remote"}' "$1/api/projects")"
  expect "$1 sends live updates" 101 "$(status --http1.1 --max-time 2 -H "Origin: $1" -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
    -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' "$1/api/live")"
  expect "$1 refuses other websites" 403 "$(status -H 'Origin: http://evil.example' -H 'Content-Type: application/json' -d '{"goal":"no"}' "$1/api/projects")"
}

docker build -q -t agentplan-remote - >/dev/null <<'IMAGE'
FROM ubuntu:24.04
RUN apt-get update -qq && apt-get install -qq -y curl openssh-client openssh-server >/dev/null && mkdir -p /run/sshd
IMAGE
docker network create "$net" >/dev/null
# Debug builds read the dashboard from the repository.
docker run -d --init --name "$server" --network "$net" -v "$repo:$repo:ro" -v "$binary:/usr/local/bin/agentplan:ro" agentplan-remote sleep infinity >/dev/null
docker run -d --init --name "$laptop" --network "$net" agentplan-remote sleep infinity >/dev/null
address=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$server")

on "$laptop" ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519
on "$laptop" cat /root/.ssh/id_ed25519.pub | on -i "$server" sh -c 'mkdir -p -m 700 /root/.ssh && cat > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys'
on "$server" /usr/sbin/sshd

echo "== By default, only through SSH"
on "$server" agentplan start --background --no-open
expect "direct access is refused" 000 "$(status "http://$address:7842/api/health")"
on "$laptop" ssh -f -N -o StrictHostKeyChecking=accept-new -o ExitOnForwardFailure=yes -L 7842:localhost:7842 "$server"
works_at http://localhost:7842
on "$server" agentplan stop

echo "== Listening on the machine's address"
on "$server" agentplan start --background --no-open --host "$address"
works_at "http://$address:7842"
expect "an unknown name is refused" 403 "$(status "http://$server:7842/api/health")"
on "$server" agentplan stop

echo "== With a name"
on "$server" agentplan start --background --no-open --host "$address" --allow-host "$server"
works_at "http://$server:7842"
on "$server" agentplan stop
echo "All remote access checks passed"
