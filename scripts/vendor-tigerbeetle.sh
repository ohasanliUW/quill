#!/usr/bin/env sh
# Builds the official TigerBeetle Rust client from source.
#
# The client is not published to crates.io (the `tigerbeetle` crate there is a
# placeholder). Its in-tree build links a static `libtb_client.a` produced by
# TigerBeetle's own Zig build, which downloads a pinned Zig into the checkout,
# so no system Zig is needed. The result is a path dependency under `vendor/`.
#
# The tag must match the TigerBeetle server version in docker-compose.yml: a
# client built without a release version stamps itself 65535.0.0, which a
# release server refuses as "client release too high".
set -eu

TAG="${TIGERBEETLE_TAG:-0.17.9}"
DEST="vendor/tigerbeetle-src"
CLIENT="$DEST/src/clients/rust"
STAMP="$CLIENT/assets/.built-for-$TAG"

cd "$(dirname "$0")/.."

if [ -f "$STAMP" ]; then
    echo "tigerbeetle client $TAG already built in $CLIENT"
    exit 0
fi

if [ ! -d "$DEST/.git" ]; then
    mkdir -p vendor
    git clone --depth 1 --branch "$TAG" https://github.com/tigerbeetle/tigerbeetle "$DEST"
fi

cd "$DEST"
git fetch --depth 1 origin "refs/tags/$TAG:refs/tags/$TAG" 2>/dev/null || true
git checkout --quiet "$TAG"
# The Zig build reads release tags and the parent commit to stamp a version.
git fetch --deepen=200 --tags

# The oldest client version this release's server accepts, per its own build.
CLIENT_MIN="$(sed -n 's/^const release_client_min = "\(.*\)";/\1/p' build.zig)"
[ -n "$CLIENT_MIN" ] || { echo "could not read release_client_min from build.zig" >&2; exit 1; }

./zig/download.sh
./zig/zig build clients:rust -Drelease \
    -Dconfig-release="$TAG" -Dconfig-release-client-min="$CLIENT_MIN"

touch "src/clients/rust/assets/.built-for-$TAG"
