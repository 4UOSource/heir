#!/bin/sh
# Makes a source RPM from the current commit: make-srpm.sh [OUTPUT_DIR]
# Needs git, cargo and rpm-build, and the network to fetch the libraries.
set -eu
out=$(mkdir -p "${1:-dist}" && cd "${1:-dist}" && pwd)
cd "$(dirname "$0")/.."
version=$(sed -n 's/^Version: *//p' packaging/heir.spec)
grep -q "^version = \"$version\"" Cargo.toml || { echo "Cargo.toml and heir.spec disagree on the version" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -c safe.directory='*' archive --prefix="heir-$version/" HEAD | gzip -n > "$work/heir-$version.tar.gz"
cargo vendor --locked --quiet "$work/vendor" > /dev/null
tar -C "$work" -czf "$work/heir-$version-vendor.tar.gz" vendor
rpmbuild -bs packaging/heir.spec --define "_sourcedir $work" --define "_srcrpmdir $out"
