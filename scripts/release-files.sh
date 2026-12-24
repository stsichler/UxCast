#!/usr/bin/env bash
# Create what the GPL and the licenses of the dependencies demand of a release:
# license texts for the packages and the complete source, dependencies included.
# Usage: scripts/release-files.sh TAG    (TAG must be checked out)
# Needs: cargo install --locked cargo-deny; cargo install --locked --features cli cargo-about
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
tag=${1:?usage: $0 TAG}

if [ -n "$(git status --porcelain)" ] ||
    [ "$(git rev-parse HEAD)" != "$(git rev-parse "$tag^{commit}")" ]; then
    echo "error: $tag must be checked out, without changes" >&2
    exit 1
fi
std=$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html
[ -f "$std" ] || { echo "error: no $std (rustup component add rust-docs)" >&2; exit 1; }

cargo deny --locked check licenses bans sources
cargo deny --locked --manifest-path gui/Cargo.toml check licenses bans sources

out=target/release-files/$tag
name=uxcast-$tag-source
mkdir -p "$out"
cp LICENSE "$std" "$out/"
cargo about generate --locked --all-features --fail -o "$out/THIRD-PARTY-LICENSES.txt" about.hbs
(cd gui && cargo about generate --locked --all-features --fail -o "../$out/THIRD-PARTY-LICENSES-gui.txt" about.hbs)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git archive --prefix="$name/" "$tag" | tar -x -C "$tmp"
(
    cd "$tmp/$name"
    config=$(cargo vendor --locked --versioned-dirs --sync gui/Cargo.toml vendor)
    mkdir -p .cargo
    printf '\n%s\n' "$config" >>.cargo/config.toml
)
tar -C "$tmp" --sort=name --owner=0 --group=0 --numeric-owner -cJf "$out/$name.tar.xz" "$name"
ls -l "$out"
