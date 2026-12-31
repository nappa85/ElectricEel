#!/usr/bin/env bash
# Builds the app RPM and runs Harbour validation in a Sailfish SDK container
# named $1: CI's harbour job, the release and build.sh. Created if missing
# (with the seccomp profile the SDK needs), reused if there and made from
# the pinned image, else made again (build.sh keeps
# one). It is left running, for the caller's own steps after (the
# SDK-target Qt tests, copying the RPMs out); a caller that wants it gone
# removes it (a trap, set before). With RPM_RELEASE, the spec's Release is
# set to it in the container only (build.sh's local counter), the tree left
# as committed.
# Needs SAILFISH_SDK_IMAGE and SAILFISH_TARGET, and the staged core bundle
# (helper/make-app-bundle.sh; .github/actions/sdk-prepare in CI).
set -euxo pipefail
name="$1"
root="$(cd "$(dirname "$0")/.." && pwd)"
: "${SAILFISH_SDK_IMAGE:?}" "${SAILFISH_TARGET:?}"
# A container from another image (the pin moved since it was made) is not
# reused: its SDK and target are not the pinned ones.
docker image inspect "$SAILFISH_SDK_IMAGE" >/dev/null 2>&1 || docker pull "$SAILFISH_SDK_IMAGE"
pinned="$(docker image inspect -f '{{.Id}}' "$SAILFISH_SDK_IMAGE")"
if docker inspect "$name" >/dev/null 2>&1 \
    && [ "$(docker inspect -f '{{.Image}}' "$name")" != "$pinned" ]; then
  docker rm -f "$name" >/dev/null
fi
if ! docker inspect "$name" >/dev/null 2>&1; then
  # The SDK's sb2d is a 32-bit i386 binary that opens its sockets via
  # socketcall(2); Docker 29.4.x's builtin seccomp profile makes socketcall
  # return ENOSYS, so sb2 (and every cgo/mb2 compile) fails. Docker's own
  # upstream default profile (moby docker-v29.9.3) allows it again.
  docker create --name "$name" \
    --security-opt "seccomp=$root/tools/sailfish-sdk-seccomp.json" \
    "$SAILFISH_SDK_IMAGE" sleep infinity
fi
docker start "$name" >/dev/null

# A reused container's tree from before goes first.
docker exec -u root "$name" rm -rf /home/mersdk/app /home/mersdk/helper
docker cp "$root/app" "$name":/home/mersdk/app
# app/tests/rustruntime.pro includes ../../helper/session/abi.
docker exec "$name" mkdir -p /home/mersdk/helper/session
docker cp "$root/helper/session/abi" "$name":/home/mersdk/helper/session/abi
docker exec -u root "$name" chown -R mersdk:mersdk /home/mersdk/app /home/mersdk/helper
if [ -n "${RPM_RELEASE:-}" ]; then
  docker exec "$name" sed -i "s/^Release:.*/Release:    $RPM_RELEASE/" \
    /home/mersdk/app/rpm/harbour-electric-eel.spec
fi
docker exec -w /home/mersdk/app "$name" mb2 --target "$SAILFISH_TARGET" build
docker exec -w /home/mersdk/app "$name" mb2 --target "$SAILFISH_TARGET" check --suites harbour
