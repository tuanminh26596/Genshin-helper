#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dist_dir="$repo/dist/fedora45"
mkdir -p "$dist_dir"
target_dir="$(cargo metadata --format-version 1 --no-deps --manifest-path "$repo/rust/Cargo.toml" |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
version="$(cargo metadata --format-version 1 --no-deps --manifest-path "$repo/rust/Cargo.toml" |
    python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "gh-app"))')"
payload_dir="$(mktemp -d "$dist_dir/.rpm-payload.XXXXXX")"
rpmbuild_dir="$(mktemp -d "$dist_dir/.rpmbuild.XXXXXX")"
audit_dir="$(mktemp -d "$dist_dir/.rpm-audit.XXXXXX")"
trap 'rm -rf -- "$payload_dir" "$rpmbuild_dir" "$audit_dir"' EXIT

cargo build --locked --release --manifest-path "$repo/rust/Cargo.toml" -p gh-app -p gh-host

install -Dm755 "$target_dir/release/GenshinHelper" "$payload_dir/usr/bin/GenshinHelper"
install -Dm755 "$target_dir/release/GenshinHelperHost" "$payload_dir/usr/bin/GenshinHelperHost"
install -Dm644 "$repo/packaging/fedora/genshin-helper.desktop" \
    "$payload_dir/usr/share/applications/genshin-helper.desktop"
install -Dm644 "$repo/assets/icons/app_compass_origin.png" \
    "$payload_dir/usr/share/icons/hicolor/256x256/apps/genshin-helper.png"
install -Dm644 "$repo/LICENSE" \
    "$payload_dir/usr/share/licenses/genshin-helper/LICENSE"
install -Dm644 "$repo/THIRD_PARTY_NOTICES.md" \
    "$payload_dir/usr/share/licenses/genshin-helper/THIRD_PARTY_NOTICES.md"
python3 "$repo/scripts/collect_licenses.py" \
    --cargo-manifest "$repo/rust/Cargo.toml" \
    --target x86_64-unknown-linux-gnu \
    --output "$payload_dir/usr/share/licenses/genshin-helper/THIRD_PARTY_LICENSES.md" \
    --copy-dir "$payload_dir/usr/share/licenses/genshin-helper/licenses" \
    --strict
license_metadata="$payload_dir/.license-metadata.json"
python3 "$repo/scripts/collect_licenses.py" \
    --cargo-manifest "$repo/rust/Cargo.toml" \
    --target x86_64-unknown-linux-gnu \
    --json \
    --output "$license_metadata" \
    --strict
license_expression="$(python3 - "$license_metadata" <<'PY'
import json
import sys

entries = json.load(open(sys.argv[1], encoding="utf-8"))
licenses = {"MIT"}
licenses.update(entry["license"] for entry in entries if entry.get("license"))
print(" AND ".join(f"({license})" if " OR " in license else license for license in sorted(licenses)))
PY
)"
rm "$license_metadata"

python3 - "$repo" "$payload_dir" <<'PY'
import json
import sys
from pathlib import Path

repo, payload = map(Path, sys.argv[1:])
destinations = (
    ("installer/native_host_manifest.firefox.json", (
        "usr/lib/mozilla/native-messaging-hosts",
        "usr/lib64/mozilla/native-messaging-hosts",
    )),
    ("installer/native_host_manifest.json", (
        "etc/opt/chrome/native-messaging-hosts",
        "etc/chromium/native-messaging-hosts",
    )),
)

for source, directories in destinations:
    manifest = json.loads((repo / source).read_text(encoding="utf-8"))
    manifest["path"] = "/usr/bin/GenshinHelperHost"
    for directory in directories:
        target = payload / directory / "com.genshinhelper.host.json"
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
PY

python3 "$repo/scripts/audit_release.py" --strict-ip --dir "$payload_dir"

mkdir -p "$rpmbuild_dir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
tar -C "$payload_dir" -czf "$rpmbuild_dir/SOURCES/genshin-helper-payload.tar.gz" .
cp "$repo/packaging/fedora/genshin-helper.spec" "$rpmbuild_dir/SPECS/genshin-helper.spec"
rpmbuild -bb \
    --define "_topdir $rpmbuild_dir" \
    --define "pkg_version $version" \
    --define "pkg_license $license_expression" \
    "$rpmbuild_dir/SPECS/genshin-helper.spec"

rpm_file="$(find "$rpmbuild_dir/RPMS" -type f \
    -name "genshin-helper-${version}-1*.rpm" -print -quit)"
if [[ -z "$rpm_file" ]]; then
    echo "rpmbuild completed without producing an RPM" >&2
    exit 1
fi
install -m 644 "$rpm_file" "$dist_dir/"

rpm2cpio "$dist_dir/$(basename "$rpm_file")" | (cd "$audit_dir" && cpio -idmu --quiet)
python3 "$repo/scripts/audit_release.py" --strict-ip --artifact "$audit_dir"
