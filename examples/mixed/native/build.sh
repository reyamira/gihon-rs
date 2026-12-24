set -eu
echo native >>invocations.log
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
CARGO_TARGET_DIR="$scratch" cargo build --quiet --release --locked --offline \
    --manifest-path native/Cargo.toml
cp "$scratch/release/gihon-mixed-native" "$GIHON_OUTPUT"
