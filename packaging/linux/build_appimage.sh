#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
APPDIR="${REPO_ROOT}/target/AppDir"
BIN_PATH="${SYNCVERSE_BIN:-${REPO_ROOT}/target/release/syncverse}"
ARCH="${ARCH:-x86_64}"
OUTPUT_APPIMAGE="${REPO_ROOT}/target/Syncverse-${ARCH}.AppImage"

if [ ! -x "${BIN_PATH}" ]; then
    echo "Release binary not found at ${BIN_PATH}; building with cargo..."
    (cd "${REPO_ROOT}" && cargo build --release --workspace)
fi

rm -rf "${APPDIR}"
mkdir -p \
    "${APPDIR}/usr/bin" \
    "${APPDIR}/usr/share/applications" \
    "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
    "${APPDIR}/usr/share/metainfo"

install -m 755 "${BIN_PATH}" "${APPDIR}/usr/bin/syncverse"
install -m 644 "${REPO_ROOT}/assets/syncverse.desktop" "${APPDIR}/usr/share/applications/syncverse.desktop"
install -m 644 "${REPO_ROOT}/assets/syncverse.desktop" "${APPDIR}/syncverse.desktop"
install -m 644 "${REPO_ROOT}/assets/syncverse.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/syncverse.svg"
install -m 644 "${REPO_ROOT}/assets/syncverse.svg" "${APPDIR}/syncverse.svg"
install -m 644 \
    "${REPO_ROOT}/packaging/linux/com.syncverse.Syncverse.metainfo.xml" \
    "${APPDIR}/usr/share/metainfo/com.syncverse.Syncverse.metainfo.xml"

cat > "${APPDIR}/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export PATH="${HERE}/usr/bin:${PATH}"
exec "${HERE}/usr/bin/syncverse" "$@"
EOF
chmod 755 "${APPDIR}/AppRun"

if command -v appimagetool >/dev/null 2>&1; then
    ARCH="${ARCH}" appimagetool "${APPDIR}" "${OUTPUT_APPIMAGE}"
    echo "Built AppImage: ${OUTPUT_APPIMAGE}"
else
    echo "Staged AppDir at: ${APPDIR}"
    echo "appimagetool not found in PATH."
    echo "Install appimagetool from https://github.com/AppImage/appimagetool/releases and run:"
    echo "  ARCH=${ARCH} appimagetool \"${APPDIR}\" \"${OUTPUT_APPIMAGE}\""
fi
