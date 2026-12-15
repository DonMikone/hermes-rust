#!/bin/sh
# Install hermes-rs from a GitHub release on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | sh
#
# Environment:
#   HERMES_RS_VERSION         release tag to install, e.g. v0.1.0 (default: latest)
#   HERMES_RS_INSTALL_DIR     target directory (default: ~/.local/bin)
#   HERMES_RS_DOWNLOAD_URL    base URL of the release assets (default: GitHub)
#   HERMES_RS_NO_MODIFY_PATH  set to 1 to leave shell rc files alone
#   HERMES_RS_SKIP_SETUP      set to 1 to skip `hermes-rs setup` after install
#   HERMES_RS_LIBC            gnu|musl (Linux amd64/arm64; default: gnu when glibc >= 2.28 is present)
#
# The archive is verified against the release's checksums.txt before
# anything is installed. On glibc >= 2.28 (Debian, Ubuntu, Raspberry Pi OS, …)
# amd64/arm64 get the glibc build, which local speech-to-text needs; other
# Linux systems get the static musl build.
set -eu

REPO="donmikone/hermes-rust"
INSTALL_DIR="${HERMES_RS_INSTALL_DIR:-$HOME/.local/bin}"
DOWNLOAD_URL="${HERMES_RS_DOWNLOAD_URL:-https://github.com/$REPO/releases/download}"

say() { printf 'hermes-rs install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

# fetch URL FILE downloads with curl or wget; FILE "-" writes to stdout.
fetch() {
	if command -v curl >/dev/null 2>&1; then
		curl -fsSL -o "$2" "$1"
	elif command -v wget >/dev/null 2>&1; then
		wget -q -O "$2" "$1"
	else
		die "curl or wget is required"
	fi
}

sha256() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | cut -d ' ' -f 1
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | cut -d ' ' -f 1
	else
		die "sha256sum or shasum is required to verify the download"
	fi
}

case "$(uname -s)" in
	Linux) os=linux ;;
	Darwin) os=darwin ;;
	MINGW* | MSYS* | CYGWIN*) die "on Windows use scripts/install.ps1 from PowerShell" ;;
	*) die "unsupported OS: $(uname -s)" ;;
esac
case "$(uname -m)" in
	x86_64 | amd64) arch=amd64 ;;
	aarch64 | arm64) arch=arm64 ;;
	# armv8l: 32-bit userspace on an ARMv8 CPU, runs armv7 code.
	armv7l | armv7 | armv8l) arch=armv7 ;;
	armv6l | armv6 | armv5*) die "unsupported architecture: $(uname -m) (32-bit ARM builds need ARMv7 or newer, e.g. Raspberry Pi 2 and later; Pi 1 and Zero are not supported)" ;;
	i386 | i686) arch=386 ;;
	riscv64) arch=riscv64 ;;
	*) die "unsupported architecture: $(uname -m)" ;;
esac
case "$os/$arch" in
	linux/* | darwin/amd64 | darwin/arm64) ;;
	*) die "unsupported platform: $os $(uname -m)" ;;
esac
libc=""
if [ "$os" = linux ] && { [ "$arch" = amd64 ] || [ "$arch" = arm64 ]; }; then
	case "${HERMES_RS_LIBC:-auto}" in
		gnu | musl) libc="$HERMES_RS_LIBC" ;;
		auto)
			glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
			if [ -n "$glibc" ] && [ "$(printf '%s\n2.28\n' "$glibc" | sort -V | head -n 1)" = 2.28 ]; then libc=gnu; else libc=musl; fi
			;;
		*) die "HERMES_RS_LIBC must be gnu or musl" ;;
	esac
fi

version="${HERMES_RS_VERSION:-}"
if [ -z "$version" ]; then
	version="$(fetch "https://api.github.com/repos/$REPO/releases/latest" - |
		sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
	[ -n "$version" ] || die "could not find the latest release; set HERMES_RS_VERSION"
fi
case "$version" in v*) ;; *) version="v$version" ;; esac

archive="hermes-rs_${version#v}_${os}_${arch}$([ "$libc" != gnu ] || echo _gnu).tar.gz"
tmp="$(mktemp -d)"
staged="$INSTALL_DIR/.hermes-rs.new"
trap 'rm -rf "$tmp"; rm -f "$staged"' EXIT
trap 'exit 1' INT TERM

say "downloading $archive ($version)"
fetch "$DOWNLOAD_URL/$version/$archive" "$tmp/$archive" || die "download failed: $DOWNLOAD_URL/$version/$archive"
fetch "$DOWNLOAD_URL/$version/checksums.txt" "$tmp/checksums.txt" || die "download failed: checksums.txt"

want="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/checksums.txt")"
[ -n "$want" ] || die "$archive is not listed in checksums.txt"
got="$(sha256 "$tmp/$archive")"
[ "$got" = "$want" ] || die "checksum mismatch for $archive (want $want, got $got); nothing was installed"

tar -xzf "$tmp/$archive" -C "$tmp" hermes-rs || die "archive has no hermes-rs binary"
mkdir -p "$INSTALL_DIR"
# Copy then rename, so a running hermes-rs is never half-overwritten.
cp "$tmp/hermes-rs" "$staged"
chmod 755 "$staged"
mv -f "$staged" "$INSTALL_DIR/hermes-rs"
say "installed $("$INSTALL_DIR/hermes-rs" --version | head -n 1) to $INSTALL_DIR/hermes-rs"

# PATH wiring mirrors upstream hermes scripts/install.sh: guarded line, an
# existing PATH setup for the directory wins, never append twice.
path_line="case \":\$PATH:\" in *\":$INSTALL_DIR:\"*) ;; *) export PATH=\"$INSTALL_DIR:\$PATH\" ;; esac"
path_re="^[[:space:]]*([^#[:space:]].*)?PATH=.*$INSTALL_DIR"
rc_changed=""

append_shell_path() {
	if [ -f "$1" ] && grep -E "$3" "$1" >/dev/null 2>&1; then
		return 0
	fi
	mkdir -p "$(dirname "$1")"
	printf '\n# hermes-rs command\n%s\n' "$2" >>"$1" || die "cannot update PATH in $1"
	say "added $INSTALL_DIR to PATH in $1"
	rc_changed="$1"
}

wire_shell_path() {
	case "$(basename "${SHELL:-/bin/sh}")" in
		zsh)
			append_shell_path "$HOME/.zshrc" "$path_line" "$path_re"
			append_shell_path "$HOME/.zprofile" "$path_line" "$path_re"
			;;
		fish)
			append_shell_path "$HOME/.config/fish/config.fish" "fish_add_path \"$INSTALL_DIR\"" "^[[:space:]]*fish_add_path.*$INSTALL_DIR"
			;;
		*)
			append_shell_path "$HOME/.bashrc" "$path_line" "$path_re"
			append_shell_path "$HOME/.profile" "$path_line" "$path_re"
			# A login bash reads only the first of .bash_profile, .bash_login,
			# .profile, so an existing earlier file hides the .profile line.
			for rc in "$HOME/.bash_profile" "$HOME/.bash_login"; do
				if [ -f "$rc" ]; then
					append_shell_path "$rc" "$path_line" "$path_re"
				fi
			done
			;;
	esac
}

case ":$PATH:" in
	*":$INSTALL_DIR:"*) ;;
	*)
		if [ "${HERMES_RS_NO_MODIFY_PATH:-}" = "1" ]; then
			say "$INSTALL_DIR is not on your PATH; add this to your shell profile:"
			say "  export PATH=\"$INSTALL_DIR:\$PATH\""
		else
			wire_shell_path
			if [ -n "$rc_changed" ]; then
				say "reload your shell to use hermes-rs: source $rc_changed (or open a new terminal)"
			fi
		fi
		;;
esac

if [ "${HERMES_RS_SKIP_SETUP:-}" != "1" ] && (: </dev/tty) 2>/dev/null; then
	say "starting setup (skip with HERMES_RS_SKIP_SETUP=1)"
	"$INSTALL_DIR/hermes-rs" setup </dev/tty || say "setup did not finish; rerun: hermes-rs setup"
else
	say "next: run: hermes-rs setup"
fi
