#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="2.0.0"
ARCH="amd64"
PKG_NAME="dictado-local"
STAGE="$ROOT/dist/stage"
OUT_DEB="$ROOT/dist/${PKG_NAME}_${VERSION}_${ARCH}.deb"

rm -rf "$STAGE"
mkdir -p "$STAGE/DEBIAN" \
         "$STAGE/usr/bin" \
         "$STAGE/usr/lib/dictado-local" \
         "$STAGE/usr/share/applications" \
         "$STAGE/usr/share/icons/hicolor/scalable/apps"

install -m 755 "$ROOT/target/release/dictado-daemon" "$STAGE/usr/bin/dictado-daemon"
install -m 755 "$ROOT/target/release/dictado-worker" "$STAGE/usr/bin/dictado-worker"
install -m 755 "$ROOT/target/release/dictado-ui"     "$STAGE/usr/bin/dictado-ui"

# Comando lanzador principal compatible con el .desktop anterior (`dictado-local`)
cat > "$STAGE/usr/bin/dictado-local" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--background" ]]; then
    exec /usr/bin/dictado-daemon
fi
/usr/bin/dictado-daemon >/dev/null 2>&1 &
exec /usr/bin/dictado-ui "$@"
EOF
chmod 755 "$STAGE/usr/bin/dictado-local"

# Librerías runtime de Sherpa-ONNX + ONNX Runtime
install -m 644 "$ROOT/third_party/sherpa-onnx/lib/libsherpa-onnx-c-api.so" "$STAGE/usr/lib/dictado-local/"
install -m 644 "$ROOT/third_party/sherpa-onnx/lib/libonnxruntime.so" "$STAGE/usr/lib/dictado-local/"

# Icono SVG propio
cat > "$STAGE/usr/share/icons/hicolor/scalable/apps/dictado-local.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <rect width="64" height="64" rx="16" fill="#1b202b"/>
  <path d="M32 13 C36 22 45 31 45 40 A13 13 0 1 1 19 40 C19 31 28 22 32 13 Z" fill="#6b9eff"/>
</svg>
EOF

# Entrada de menú de aplicaciones
cat > "$STAGE/usr/share/applications/dictado-local.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Dictado local
Comment=Dictado por voz local ligero en Rust (Parakeet / Groq)
Exec=/usr/bin/dictado-local
Icon=dictado-local
Terminal=false
Categories=Utility;Audio;Accessibility;
StartupNotify=false
EOF

cat > "$STAGE/DEBIAN/control" <<EOF
Package: ${PKG_NAME}
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Maintainer: Ale <ale@localhost>
Depends: libc6, libpulse0, libx11-6, libgl1, xclip, pulseaudio-utils
Description: Dictado por voz local ligero para Linux X11 (Cinnamon)
 Reescritura nativa en Rust con daemon ultraligero (~10-15 MB RAM en reposo),
 worker aislado Sherpa-ONNX (Parakeet v3 int8 / Canary) con política adaptativa
 de RAM, cliente Groq HTTP/2, diccionario, estilos, snippets e interfaz bajo demanda.
EOF

mkdir -p "$ROOT/dist"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT_DEB"
rm -rf "$STAGE"
ls -lh "$OUT_DEB"
