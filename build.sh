#!/bin/sh
set -e

## Local build helper: bump the RPM release (-N) on each build, reset to 1
## when VERSION changes. See docs/build.md.

ROOT="$(cd "$(dirname "$0")" && pwd)"
CONTAINER="${CONTAINER:-electric-eel-build}"
TARGET="${TARGET:-SailfishOS-5.2.0.15-aarch64}"
# Pinned SDK image (keep in sync with .github/workflows/*.yml and
# helper/build-go-library-sdk.sh). Exported so make-app-bundle.sh's Go
# build uses the same image.
SAILFISH_SDK_IMAGE="${SAILFISH_SDK_IMAGE:-coderus/sailfishos-platform-sdk-aarch64:5.2.0.15@sha256:e5f7596d14502746b308c3dde36f65fc25d7f76c45a01acaed56a1f55b76f592}"
export SAILFISH_SDK_IMAGE SAILFISH_TARGET="$TARGET"
STATE_FILE="$ROOT/.build-release"
PRO_FILE="$ROOT/app/harbour-electric-eel.pro"

# App version comes from the .pro file (single source of truth).
VERSION="$(sed -n 's/^VERSION *= *//p' "$PRO_FILE" | head -1 | tr -d '[:space:]')"
if [ -z "$VERSION" ]; then
    echo "Could not read VERSION from $PRO_FILE" >&2
    exit 1
fi

# Release counter: increment on each build, reset to 1 when VERSION changes.
RELEASE=1
if [ -f "$STATE_FILE" ]; then
    LAST_VERSION="$(awk 'NR==1{print $1}' "$STATE_FILE")"
    LAST_RELEASE="$(awk 'NR==1{print $2}' "$STATE_FILE")"
    if [ "$LAST_VERSION" = "$VERSION" ] && [ -n "$LAST_RELEASE" ]; then
        RELEASE=$((LAST_RELEASE + 1))
    fi
fi
echo "$VERSION $RELEASE" > "$STATE_FILE"

RPM_NAME="harbour-electric-eel-${VERSION}-${RELEASE}.aarch64.rpm"
echo "Building $RPM_NAME"

"$ROOT/helper/make-app-bundle.sh"
# The container (created once, kept), the build and the Harbour check:
# tools/sdk-rpm.sh, as CI and the release run them. Only the Release is set
# in the container, from the counter above; the spec's Version is the .pro's
# (the release workflow checks they match).
RPM_RELEASE="$RELEASE" "$ROOT/tools/sdk-rpm.sh" "$CONTAINER"

mkdir -p "$ROOT/app/RPMS"
docker cp "$CONTAINER":/home/mersdk/app/RPMS/"$RPM_NAME" \
    "$ROOT/app/RPMS/"
echo "Built $ROOT/app/RPMS/$RPM_NAME"
