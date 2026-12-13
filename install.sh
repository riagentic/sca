#!/bin/sh
# Install the latest sca release for this user, on Linux or macOS:
#   curl -fsSL https://raw.githubusercontent.com/riagentic/sca/main/install.sh | sh
# SCA_VERSION=v1.0.0 picks a release, SCA_DIR=/some/bin another folder.
set -eu

fail() { echo "sca: $*" >&2; exit 1; }

# The last line calls main, so a download cut short runs nothing.
main() {
    repo=https://github.com/riagentic/sca
    dir=${SCA_DIR:-$HOME/.local/bin}

    case $(uname -m) in
        x86_64 | amd64) cpu=x86_64 ;;
        arm64 | aarch64) cpu=aarch64 ;;
        *) fail "no binary for $(uname -m); build it: cargo install --locked --git $repo sca" ;;
    esac
    case $(uname -s) in
        # The second one is static: it runs where glibc is old or missing.
        Linux) targets="$cpu-unknown-linux-gnu $cpu-unknown-linux-musl" ;;
        Darwin) targets=$cpu-apple-darwin ;;
        *) fail "no binary for $(uname -s); on Windows use install.ps1" ;;
    esac

    version=${SCA_VERSION:-}
    if [ -z "$version" ]; then
        version=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
        version=${version##*/}
    fi

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    from=$repo/releases/download/$version
    curl -fsSL "$from/SHA256SUMS" -o "$tmp/SHA256SUMS" || fail "no release $version"

    found=
    for target in $targets; do
        name=sca-$version-$target
        want=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
        [ -n "$want" ] || continue
        curl -fsSL "$from/$name.tar.gz" -o "$tmp/$name.tar.gz"
        got=$(if command -v sha256sum > /dev/null; then
            sha256sum "$tmp/$name.tar.gz"
        else
            shasum -a 256 "$tmp/$name.tar.gz"
        fi | cut -d ' ' -f 1)
        [ "$got" = "$want" ] || fail "checksum mismatch for $name.tar.gz"
        tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
        if "$tmp/$name/sca" -V > /dev/null 2>&1; then
            found=$tmp/$name/sca
            break
        fi
    done
    [ -n "$found" ] || fail "no binary of $version runs here; build it: cargo install --locked --git $repo sca"

    # Copy next to the target, then rename: a running sca is not disturbed.
    mkdir -p "$dir"
    cp "$found" "$dir/.sca.new"
    chmod 755 "$dir/.sca.new"
    mv -f "$dir/.sca.new" "$dir/sca"
    echo "installed $("$dir/sca" -V) in $dir"

    case ":$PATH:" in
        *":$dir:"*) return ;;
    esac
    line="export PATH=\"$dir:\$PATH\""
    shell=${SHELL:-sh}
    case ${shell##*/} in
        zsh) rc=${ZDOTDIR:-$HOME}/.zshrc ;;
        bash) if [ "$(uname -s)" = Darwin ]; then rc=$HOME/.bash_profile; else rc=$HOME/.bashrc; fi ;;
        fish) rc=${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish line="fish_add_path \"$dir\"" ;;
        *) rc=$HOME/.profile ;;
    esac
    if ! grep -qsF "$line" "$rc"; then
        mkdir -p "${rc%/*}"
        printf '\n%s\n' "$line" >> "$rc"
    fi
    echo "added $dir to PATH in $rc: open a new terminal to use sca"
}

main
