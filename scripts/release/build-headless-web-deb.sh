#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

version="$1"
arch="$2"
binary="$3"
output_dir="$4"
dpkg --validate-version "$version"
test "$(dpkg --print-architecture)" = "$arch"
test "$("$binary" --version)" = "cockpit-cli $version"

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT
package_root="$work_dir/cockpit-web"
install -Dm755 "$binary" "$package_root/usr/bin/cockpit-cli"
install -Dm644 docs/headless-web.md "$package_root/usr/share/doc/cockpit-web/headless-web.md"

# dpkg-shlibdeps reads the native distribution's library and symbol metadata.
mkdir -p "$work_dir/debian" "$package_root/DEBIAN"
cat > "$work_dir/debian/control" <<'EOF'
Source: cockpit-web

Package: cockpit-web
Architecture: any
EOF
substvars="$(cd "$work_dir" && dpkg-shlibdeps -O -e"$package_root/usr/bin/cockpit-cli")"
[[ "$substvars" == shlibs:Depends=?* ]]
cat > "$package_root/DEBIAN/control" <<EOF
Package: cockpit-web
Version: $version
Architecture: $arch
Maintainer: Cockpit Tools <${GITHUB_REPOSITORY_OWNER:-jlcodes99}@users.noreply.github.com>
Section: utils
Priority: optional
Depends: ${substvars#shlibs:Depends=}, ca-certificates
Description: Headless Cockpit Tools browser UI and CLI
 Run cockpit-cli serve to manage Cockpit accounts from a browser.
EOF

mkdir -p "$output_dir"
dpkg-deb --root-owner-group --build "$package_root" "$output_dir/cockpit-web_${version}_${arch}.deb"
