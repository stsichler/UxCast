#!/usr/bin/env bash
# Create what the GPL and the licenses of the dependencies demand of a release:
# license texts for the packages and the complete source, dependencies included.
# Usage: scripts/release-files.sh TAG [licenses|source]    (TAG must be checked out)
# Needs: cargo install --locked cargo-deny; cargo install --locked --features cli cargo-about
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
usage="usage: $0 TAG [licenses|source]"
tag=${1:?$usage}
case ${2:-all} in all | licenses | source) only=${2:-all} ;; *) echo "$usage" >&2; exit 1 ;; esac

if [ -n "$(git status --porcelain)" ] ||
    [ "$(git rev-parse HEAD)" != "$(git rev-parse "$tag^{commit}")" ]; then
    echo "error: $tag must be checked out, without changes" >&2
    exit 1
fi
out=target/release-files/$tag
mkdir -p "$out"

if [ "$only" != source ]; then
    std=$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html
    [ -f "$std" ] || { echo "error: no $std (rustup component add rust-docs)" >&2; exit 1; }

    cargo deny --locked check licenses bans sources
    cargo deny --locked --manifest-path gui/Cargo.toml check licenses bans sources
    cargo deny --locked --manifest-path android/native/Cargo.toml check --config "$PWD/deny.toml" licenses bans sources

    cp LICENSE "$std" "$out/"
    cargo about generate --locked --all-features --fail -o "$out/THIRD-PARTY-LICENSES.txt" about.hbs
    (cd gui && cargo about generate --locked --all-features --fail -o "../$out/THIRD-PARTY-LICENSES-gui.txt" about.hbs)
    (cd android/native && cargo about generate --locked --fail -o "../../$out/THIRD-PARTY-LICENSES-android.txt" about.hbs)
fi

if [ "$only" != licenses ]; then
    name=uxcast-$tag-source
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    git archive --prefix="$name/" "$tag" | tar -x -C "$tmp"
    (
        cd "$tmp/$name"
        config=$(cargo vendor --locked --versioned-dirs --sync gui/Cargo.toml --sync android/native/Cargo.toml vendor)
        mkdir -p .cargo
        printf '\n%s\n' "$config" >>.cargo/config.toml
    )
    tar -C "$tmp" --sort=name --owner=0 --group=0 --numeric-owner -cJf "$out/$name.tar.xz" "$name"
fi
ls -l "$out"
