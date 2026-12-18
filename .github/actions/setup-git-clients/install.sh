#!/usr/bin/env bash
set -euo pipefail

GIT_VERSION="2.56.0"
GIT_SHA256="26c56c296b38c0695b26fa95f475f1d01704d2d38e73465ca30b0b2f5dc789d3"
GIT_LFS_VERSION="3.6.1"
GIT_LFS_SHA256="2138d2e405a12f1a088272e06790b76699b79cb90d0317b77aafaf35de908d76"

destdir="${1:-}"
as_root=()
if [ -z "$destdir" ] && [ "$(id -u)" -ne 0 ]; then
  as_root=(sudo)
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL --retry 3 "https://www.kernel.org/pub/software/scm/git/git-${GIT_VERSION}.tar.xz" -o "${tmp}/git.tar.xz"
echo "${GIT_SHA256}  ${tmp}/git.tar.xz" | sha256sum -c -
tar --no-same-owner -xJf "${tmp}/git.tar.xz" -C "$tmp"
make -C "${tmp}/git-${GIT_VERSION}" -j2 prefix=/usr/local NO_TCLTK=YesPlease all
"${as_root[@]}" make -C "${tmp}/git-${GIT_VERSION}" prefix=/usr/local NO_TCLTK=YesPlease DESTDIR="$destdir" install
archive="git-lfs-linux-amd64-v${GIT_LFS_VERSION}.tar.gz"
curl -fsSL --retry 3 "https://github.com/git-lfs/git-lfs/releases/download/v${GIT_LFS_VERSION}/${archive}" -o "${tmp}/${archive}"
echo "${GIT_LFS_SHA256}  ${tmp}/${archive}" | sha256sum -c -
tar --no-same-owner -xzf "${tmp}/${archive}" -C "$tmp"
"${as_root[@]}" install -m 0755 "${tmp}/git-lfs-${GIT_LFS_VERSION}/git-lfs" "$destdir/usr/local/bin/git-lfs"
test "$("$destdir/usr/local/bin/git" --version)" = "git version ${GIT_VERSION}"
"$destdir/usr/local/bin/git-lfs" version | grep -F "git-lfs/${GIT_LFS_VERSION} "
