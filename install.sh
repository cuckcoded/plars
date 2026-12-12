#!/bin/sh
# Build Plars and install it.
#
#   ./install.sh                     build and install for you, in ~/.local
#   PREFIX=/usr/local ./install.sh   install elsewhere (asks for sudo if needed)
#   ./install.sh --uninstall         remove it again (same PREFIX)
set -eu
cd "$(dirname "$0")"

PREFIX=${PREFIX:-$HOME/.local}
APP=io.github.plars.Plars

# sudo only for the copying, never for the build (it would leave root-owned files in target/)
SUDO=
dir=$PREFIX
while [ ! -e "$dir" ]; do dir=$(dirname "$dir"); done
[ -w "$dir" ] || SUDO=sudo

# the menu's MIME cache is shared with other apps: rebuild it, never delete it
refresh_menu() {
    if command -v update-desktop-database >/dev/null && [ -d "$PREFIX/share/applications" ]; then
        $SUDO update-desktop-database -q "$PREFIX/share/applications" || true
    fi
}

if [ "${1:-}" = --uninstall ]; then
    $SUDO rm -f "$PREFIX/bin/plars" "$PREFIX/share/applications/$APP.desktop" \
        "$PREFIX/share/icons/hicolor/scalable/apps/$APP.svg"
    $SUDO rm -rf "$PREFIX/share/plars"
    refresh_menu
    echo "Plars removed from $PREFIX"
    exit 0
fi

hint() {
    if command -v pacman >/dev/null; then echo "  sudo pacman -S --needed $1"
    elif command -v apt-get >/dev/null; then echo "  sudo apt install $2"
    elif command -v dnf >/dev/null; then echo "  sudo dnf install $3"
    fi
}

if ! command -v cargo >/dev/null; then
    echo "Rust is needed to build Plars: https://rustup.rs" >&2
    hint rust "cargo" "cargo" >&2
    exit 1
fi
if ! command -v pkg-config >/dev/null; then
    echo "pkg-config is needed to find the GTK libraries." >&2
    hint pkgconf "pkg-config build-essential" "pkgconf-pkg-config gcc" >&2
    exit 1
fi

missing=
for lib in gtk4:4.18 libadwaita-1:1.8 gtksourceview-5:5.12; do
    name=${lib%:*} min=${lib#*:}
    pkg-config --atleast-version="$min" "$name" ||
        missing="$missing
  $name $min or newer (found: $(pkg-config --modversion "$name" 2>/dev/null || echo none))"
done
if [ -n "$missing" ]; then
    echo "Plars needs these libraries (with their development files):$missing" >&2
    hint "gtk4 libadwaita gtksourceview5" "libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev" \
        "gtk4-devel libadwaita-devel gtksourceview5-devel" >&2
    exit 1
fi

features=
if ! pkg-config --exists webkitgtk-6.0; then
    features=--no-default-features
    echo "WebKitGTK 6.0 not found: building without it. The tinymist preview, package READMEs"
    echo "and the docs then open in your web browser; the built-in renderer works as usual. To include it:"
    hint webkitgtk-6.0 libwebkitgtk-6.0-dev webkitgtk6.0-devel
fi

cargo build --release $features

$SUDO install -Dm755 target/release/plars "$PREFIX/bin/plars"
$SUDO install -Dm644 data/language-specs/typst.lang "$PREFIX/share/plars/language-specs/typst.lang"
$SUDO install -Dm644 data/icons/plars-git-symbolic.svg "$PREFIX/share/plars/icons/plars-git-symbolic.svg"
$SUDO install -Dm644 "data/applications/$APP.desktop" "$PREFIX/share/applications/$APP.desktop"
$SUDO install -Dm644 "data/icons/$APP.svg" "$PREFIX/share/icons/hicolor/scalable/apps/$APP.svg"
refresh_menu

echo "Plars installed in $PREFIX"
case ":$PATH:" in
    *":$PREFIX/bin:"*) ;;
    *) echo "Note: $PREFIX/bin isn't on your PATH; add it to start Plars by typing 'plars'." ;;
esac
command -v tinymist >/dev/null ||
    echo "Note: tinymist isn't installed. Completion, diagnostics, export and the debugger need it (https://github.com/Myriad-Dreamin/tinymist); the preview works without it."
