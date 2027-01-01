#!/bin/sh
# Builds the snap in a container of its own, into target/packages. Needs snapcraft and LXD.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if ! grep -q "^version: \"$version\"" snap/snapcraft.yaml; then
    echo "Cargo.toml has version $version, and snap/snapcraft.yaml another one." >&2
    exit 1
fi

# Snapcraft copies everything in its folder, so it gets one with only the source.
source=target/snap/source
mkdir -p "$source" target/packages
git ls-files --cached --others --exclude-standard | while IFS= read -r file; do
    if [ -e "$file" ]; then printf '/%s\n' "$file"; fi
done >target/snap/files
rsync --archive --prune-empty-dirs --delete --delete-excluded --exclude=/target/ --exclude=/.git/ \
    --include='*/' --include-from=target/snap/files --exclude='*' ./ "$source/"

rm -f "$source"/*.snap
(cd "$source" && snapcraft pack "$@")
mv "$source"/*.snap target/packages/
ls -lh target/packages/*.snap
