# Assembles a Swift source distribution; no Swift toolchain is needed.
set -eu
echo swift >>invocations.log
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin" "$stage/Sources/App"
cp "$GIHON_DEP_native" "$stage/bin/native"
chmod 755 "$stage/bin/native"
cp swift/Package.swift "$stage/"
cp swift/Sources/App/*.swift swift/generated/Version.swift "$stage/Sources/App/"
printf '%s\n' "$GIHON_SETTING_channel" >"$stage/channel"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --format=gnu \
    -cf "$GIHON_OUTPUT" -C "$stage" .
