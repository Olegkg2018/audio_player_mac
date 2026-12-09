#!/usr/bin/env bash
# Собирает «Audio Player.app» и DMG-образ для установки.
#
#   scripts/bundle-macos.sh              # под текущий процессор
#   scripts/bundle-macos.sh --universal  # Apple Silicon + Intel в одном файле
#
# Результат: target/bundle/Audio Player.app и target/bundle/AudioPlayer-<версия>.dmg.
# Подпись ad-hoc: на своём Mac запускается сразу, на чужом при первом запуске
# нужно открыть через правый клик → «Открыть» (нотаризация требует платного
# аккаунта Apple Developer, см. README).
set -euo pipefail

cd "$(dirname "$0")/.."

APP_NAME="Audio Player"
BIN_NAME="audio_player_mac"
BUNDLE_ID="io.github.olegkg2018.audioplayer"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
OUT="target/bundle"
APP="$OUT/$APP_NAME.app"

universal=false
[[ "${1:-}" == "--universal" ]] && universal=true

if $universal; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin
    cargo build --release --target aarch64-apple-darwin
    cargo build --release --target x86_64-apple-darwin
    BIN="$OUT/$BIN_NAME"
    mkdir -p "$OUT"
    lipo -create -output "$BIN" \
        "target/aarch64-apple-darwin/release/$BIN_NAME" \
        "target/x86_64-apple-darwin/release/$BIN_NAME"
else
    cargo build --release
    BIN="target/release/$BIN_NAME"
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/$BIN_NAME"

# Иконка: из assets/icon.png (1024×1024) делаем icns всех нужных размеров.
ICONSET="$OUT/AppIcon.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
    sips -z $size $size assets/icon.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double assets/icon.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"
rm -rf "$ICONSET"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundleDisplayName</key><string>$APP_NAME</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>$BIN_NAME</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleDevelopmentRegion</key><string>ru</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP"

# DMG: приложение и ярлык на «Программы», чтобы установить перетаскиванием.
DMG="$OUT/AudioPlayer-$VERSION.dmg"
STAGE="$OUT/dmg"
rm -rf "$STAGE" "$DMG"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"

echo "Готово:"
echo "  $APP"
echo "  $DMG"
