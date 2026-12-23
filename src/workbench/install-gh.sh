# shellcheck shell=sh
set -eu

version=2.108.0

die() {
  echo "$*" >&2
  exit 1
}

for tool in git curl; do
  command -v "$tool" >/dev/null 2>&1 \
    || die "$tool is not in the Workbench image. Use an image that has git and curl."
done

if command -v gh >/dev/null 2>&1 || [ -x "$HOME/.local/bin/gh" ]; then
  exit 0
fi

case $(uname -m) in
  x86_64 | amd64)
    arch=amd64
    sum=09e70fd99387e52be0194131aafbac111d3404970ccc0a936f77654bba5f691e
    ;;
  aarch64 | arm64)
    arch=arm64
    sum=46bb1b078dc84ce817b6a14dc1eeb3e1d7c7e6c16f61a84b73ed8a2f4466df02
    ;;
  *) die "gh cannot be installed on a $(uname -m) Workbench. Use an image that has gh." ;;
esac

command -v sha256sum >/dev/null 2>&1 \
  || die "sha256sum is not in the Workbench image, so gh cannot be checked and was not installed. Use an image that has sha256sum or gh."

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
name="gh_${version}_linux_$arch"

curl -fsSL --retry 2 -o "$dir/gh.tar.gz" \
  "https://github.com/cli/cli/releases/download/v$version/$name.tar.gz" \
  || die "Could not download gh $version from github.com. Check the Workbench's network, or use an image that has gh."
printf '%s  %s\n' "$sum" "$dir/gh.tar.gz" | sha256sum -c - >/dev/null 2>&1 \
  || die "The checksum of the downloaded gh $version does not match. It was not installed."
tar -xzf "$dir/gh.tar.gz" -C "$dir" || die "Could not unpack gh $version."
mkdir -p "$HOME/.local/bin"
mv "$dir/$name/bin/gh" "$HOME/.local/bin/gh"
