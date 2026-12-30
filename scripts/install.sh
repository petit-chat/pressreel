#!/bin/sh
# Installs pressreel on macOS or Linux: downloads the release for this
# computer, checks its SHA-256 against the release's SHA256SUMS, and puts
# the binary in ~/.local/bin. Nothing needs sudo.
#
#   curl -fsSL https://github.com/petit-chat/pressreel/releases/latest/download/install.sh | sh
#
#   PRESSREEL_VERSION=v0.2.0   a given release instead of the latest
#   PRESSREEL_BIN=/some/dir    another folder for the binary
set -eu

die() {
    echo "pressreel install: $*" >&2
    exit 1
}

# All in a function called on the last line: a download cut halfway runs
# nothing.
main() {
    repo=petit-chat/pressreel
    version=${PRESSREEL_VERSION:-latest}
    [ "$version" = latest ] || version=v${version#v} # 0.2.0 or v0.2.0
    bin=${PRESSREEL_BIN:-$HOME/.local/bin}

    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) target=aarch64-apple-darwin ;;
        Darwin-x86_64) target=x86_64-apple-darwin ;;
        Linux-x86_64) target=x86_64-unknown-linux-musl ;;
        Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
        *) die "no build for $(uname -s) $(uname -m). Build it from the source: cargo install --git https://github.com/$repo" ;;
    esac

    if [ "$version" = latest ]; then
        url=https://github.com/$repo/releases/latest/download
    else
        url=https://github.com/$repo/releases/download/$version
    fi

    # curl on macOS and most Linux; wget on minimal ones (Alpine, Debian slim).
    if command -v curl > /dev/null; then
        get() { curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"; }
    elif command -v wget > /dev/null; then
        get() { wget -q --https-only -O "$2" "$1"; }
    else
        die "needs curl or wget"
    fi
    if command -v sha256sum > /dev/null; then
        sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
    elif command -v shasum > /dev/null; then
        sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
    else
        die "needs sha256sum or shasum to check the download"
    fi

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    archive=pressreel-$target.tar.gz
    echo "Downloading $archive ($version) …"
    get "$url/$archive" "$tmp/$archive" || die "cannot download $url/$archive"
    get "$url/SHA256SUMS" "$tmp/SHA256SUMS" || die "cannot download $url/SHA256SUMS"

    # A download that does not match is never installed.
    expected=$(grep " \*\{0,1\}$archive\$" "$tmp/SHA256SUMS" | cut -d ' ' -f 1)
    [ -n "$expected" ] || die "$archive is not in SHA256SUMS"
    [ "$(sha256 "$tmp/$archive")" = "$expected" ] || die "$archive does not match its SHA-256: not installed"

    tar -xzf "$tmp/$archive" -C "$tmp" pressreel
    mkdir -p "$bin"
    # Copied next to the old one, then renamed over it: a running pressreel
    # keeps its file, and a half-copied binary is never left in place.
    cp "$tmp/pressreel" "$bin/.pressreel.new"
    chmod 755 "$bin/.pressreel.new"
    mv -f "$bin/.pressreel.new" "$bin/pressreel"

    echo "Installed $("$bin/pressreel" version) in $bin."
    case ":$PATH:" in
        *":$bin:"*) ;;
        *) echo "Add $bin to your PATH, for example in ~/.profile or ~/.zshrc: export PATH=\"$bin:\$PATH\"" ;;
    esac
    echo "Next: pressreel add <blog-url>"
}

main "$@"
