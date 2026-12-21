#!/bin/bash
set -e

# Build script for DeepTerm macOS DMG installer

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
APP_NAME="DeepTerm"
APP_BUNDLE="${APP_NAME}.app"
DMG_NAME="${APP_NAME}-0.1.5-macOS"
BUILD_DIR="${PROJECT_DIR}/target/release"
BUNDLE_DIR="${BUILD_DIR}/bundle/osx"

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

# 代码签名与公证：
# - 未设置 SIGN_IDENTITY / DEVELOPER_ID 时回退 ad-hoc（仅适合本机开发）。
# - 分发必须设置 DEVELOPER_ID="Developer ID Application: ..." 且配置
#   NOTARY_PROFILE（`xcrun notarytool store-credentials <profile> ...`），
#   否则 Gatekeeper 会拦截每次安装，ad-hoc 的 cdhash 还会在每次重建后变化，
#   导致 TCC 权限与 Keychain ACL 反复失效。
SIGN_IDENTITY="${SIGN_IDENTITY:-${DEVELOPER_ID:--}}"
NOTARY_PROFILE="${NOTARY_PROFILE:-}"
if [ "$SIGN_IDENTITY" = "-" ]; then
    CODESIGN_ARGS=(--force --sign -)
else
    CODESIGN_ARGS=(--force --sign "$SIGN_IDENTITY" --options runtime --timestamp)
fi

sign_nested_bundle() {
    local identifier="$1"
    local binary="$2"
    local bundle="$3"
    codesign "${CODESIGN_ARGS[@]}" --identifier "$identifier" "$binary"
    codesign "${CODESIGN_ARGS[@]}" "$bundle"
}

notarize_and_staple() {
    local target="$1"
    local label="$2"
    echo -e "${GREEN}Notarizing ${label}...${NC}"
    xcrun notarytool submit "$target" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$target"
    xcrun stapler validate "$target"
}

echo "=== Building DeepTerm DMG Installer ==="

# Check if cargo-bundle is installed
if ! command -v cargo-bundle &> /dev/null; then
    echo -e "${YELLOW}Installing cargo-bundle...${NC}"
    cargo install cargo-bundle
fi

# Clean previous builds
echo "Cleaning previous builds..."
rm -rf "${PROJECT_DIR}/${DMG_NAME}.dmg"
rm -rf "${PROJECT_DIR}/${APP_BUNDLE}"

# Build release binary with bundle
echo -e "${GREEN}Building release bundle...${NC}"
cd "$PROJECT_DIR"
# `cargo bundle --bin deepterm` builds only the GUI. Build both release
# binaries explicitly so the nested core can never be an older artifact left
# over from a previous build.
cargo build --release -p deepterm -p daemon
# **必须显式指定 --bin deepterm**：cargo-bundle 在有多个二进制时会自己
# 挑一个（这里挑成了 deepcore），导致 bundle 的 CFBundleExecutable 指向
# 守护进程、GUI 二进制根本没进包——应用在 Dock 里点不开。
cargo bundle --release --bin deepterm

# Check if bundle was created
if [ ! -d "${BUNDLE_DIR}/${APP_BUNDLE}" ]; then
    echo -e "${RED}Error: App bundle not found at ${BUNDLE_DIR}/${APP_BUNDLE}${NC}"
    exit 1
fi

# Copy bundle to project root for DMG creation
echo "Preparing app bundle..."
cp -R "${BUNDLE_DIR}/${APP_BUNDLE}" "${PROJECT_DIR}/${APP_BUNDLE}"

# 终端守护进程必须是**独立 app bundle**，不能只作为 DeepTerm.app 里的裸
# Mach-O。macOS 的本地网络授权按 app 身份与 responsibility 归属；裸 core
# 会继承 DeepTerm.app，GUI 退出后授权失效。结构照 herdr-core：独立
# CFBundleIdentifier、独立 Info.plist、独立签名，再由 launchd 脱离 GUI
# coalition。
CORE_BIN="${PROJECT_DIR}/target/release/deepcore"
if [ ! -f "${CORE_BIN}" ]; then
    echo -e "${RED}Error: deepcore not found at ${CORE_BIN}${NC}"
    echo "Run: cargo build --release -p deepterm -p daemon"
    exit 1
fi
CORE_APP="${PROJECT_DIR}/${APP_BUNDLE}/Contents/Resources/DeepTerm Core.app"
mkdir -p "${CORE_APP}/Contents/MacOS"
cp "${CORE_BIN}" "${CORE_APP}/Contents/MacOS/deepcore"
chmod +x "${CORE_APP}/Contents/MacOS/deepcore"
CORE_VERSION=$("${CORE_BIN}" --version | awk '{print $2}')
sed "s/@VERSION@/${CORE_VERSION}/g" \
    "${PROJECT_DIR}/distribution/macos-core-Info.plist" \
    > "${CORE_APP}/Contents/Info.plist"
# Bind the stable identifier to the executable and then to its app bundle.
# A future Developer ID build keeps this same identifier for TCC persistence.
sign_nested_bundle dev.deepterm.core \
    "${CORE_APP}/Contents/MacOS/deepcore" "${CORE_APP}"
echo -e "${GREEN}DeepTerm Core.app bundled and signed.${NC}"

# holder 单独一个 app bundle：它注册 AppKit（换成 accessory app）之后活动
# 监视器显示的是 CFBundleDisplayName，和 core 共用 bundle 时会被显示成同一个
# 名字。二进制必须是同一份构建的副本——core 用 holder 的 hello.build 判断
# “新终端交给谁”，指纹不一致会让刚拉起的 holder 立刻 drain。
HOLDER_APP="${PROJECT_DIR}/${APP_BUNDLE}/Contents/Resources/DeepHolder.app"
mkdir -p "${HOLDER_APP}/Contents/MacOS"
cp "${CORE_BIN}" "${HOLDER_APP}/Contents/MacOS/deepholder"
chmod +x "${HOLDER_APP}/Contents/MacOS/deepholder"
sed "s/@VERSION@/${CORE_VERSION}/g" \
    "${PROJECT_DIR}/distribution/macos-holder-Info.plist" \
    > "${HOLDER_APP}/Contents/Info.plist"
sign_nested_bundle dev.deepterm.holder \
    "${HOLDER_APP}/Contents/MacOS/deepholder" "${HOLDER_APP}"
echo -e "${GREEN}DeepHolder.app bundled and signed.${NC}"

# **两份二进制必须来自同一份构建。** 签名会改写文件尾部，所以不能比较整个
# 文件的哈希；`identity::build_id()` 在 macOS 上取的是链接器写入的 LC_UUID，
# 签名不影响它。这里直接读 LC_UUID 断言，否则 holder 会被 core 判成旧构建。
uuid_of() {
    otool -l "$1" | awk '/LC_UUID/{found=1; next} found && $1=="uuid"{print $2; exit}'
}
CORE_UUID=$(uuid_of "${CORE_APP}/Contents/MacOS/deepcore")
HOLDER_UUID=$(uuid_of "${HOLDER_APP}/Contents/MacOS/deepholder")
if [ -z "${CORE_UUID}" ] || [ "${CORE_UUID}" != "${HOLDER_UUID}" ]; then
    echo -e "${RED}Error: core 与 holder 的 LC_UUID 不一致（${CORE_UUID} vs ${HOLDER_UUID}）${NC}"
    echo "两者必须来自同一次 cargo build，否则新 holder 会被判成旧构建并立刻 drain。"
    exit 1
fi
echo -e "${GREEN}core 与 holder 的构建指纹一致: ${CORE_UUID}${NC}"

# Compile terminfo into app bundle (matching Alacritty's build process)
echo "Compiling terminfo..."
if ! command -v tic &> /dev/null; then
    echo -e "${YELLOW}Warning: tic not found. Install ncurses to enable terminfo support.${NC}"
else
    tic -xe deepterm \
        -o "${PROJECT_DIR}/${APP_BUNDLE}/Contents/Resources" \
        "${PROJECT_DIR}/assets/terminfo/deepterm.info"
    echo -e "${GREEN}Terminfo compiled into bundle.${NC}"
fi

# Inject privacy usage descriptions. cargo-bundle cannot set these keys;
# without them macOS silently returns EPERM instead of showing a prompt.
# Keep the outer app in sync with the holder's user-folder descriptions:
# terminal children may be attributed to either responsible process.
echo "Patching Info.plist for privacy permissions..."
PLIST="${PROJECT_DIR}/${APP_BUNDLE}/Contents/Info.plist"
set_plist_string() {
    local key="$1"
    local description="$2"
    /usr/libexec/PlistBuddy -c "Add :${key} string ${description}" "${PLIST}" 2>/dev/null \
        || /usr/libexec/PlistBuddy -c "Set :${key} ${description}" "${PLIST}"
}
set_plist_string "NSLocalNetworkUsageDescription" \
    "DeepTerm 需要访问本地网络，以连接局域网中的 SSH 服务器。"
set_plist_string "NSDocumentsFolderUsageDescription" \
    "DeepTerm 需要访问“文稿”文件夹，以打开项目、编辑文件并运行终端程序。"
set_plist_string "NSDesktopFolderUsageDescription" \
    "DeepTerm 需要访问桌面，以打开项目、编辑文件并运行终端程序。"
set_plist_string "NSDownloadsFolderUsageDescription" \
    "DeepTerm 需要访问“下载”文件夹，以打开文件并运行终端程序。"
# The nested core is already signed. Sign only the outer bundle so codesign
# does not replace the core's independently bound identifier.
codesign "${CODESIGN_ARGS[@]}" "${PROJECT_DIR}/${APP_BUNDLE}"

# 公证应用本体并 stapler（使票据随 app 一起离线生效）。仅签名不公证时
# Gatekeeper 仍会在首次启动拦截，所以这里对缺配置的情况给出明确警告。
if [ "$SIGN_IDENTITY" != "-" ] && [ -n "$NOTARY_PROFILE" ]; then
    APP_NOTARY_DIR=$(mktemp -d)
    APP_NOTARY_ZIP="${APP_NOTARY_DIR}/${APP_BUNDLE}.zip"
    ditto -c -k --keepParent "${PROJECT_DIR}/${APP_BUNDLE}" "$APP_NOTARY_ZIP"
    echo -e "${GREEN}Notarizing DeepTerm.app...${NC}"
    xcrun notarytool submit "$APP_NOTARY_ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "${PROJECT_DIR}/${APP_BUNDLE}"
    xcrun stapler validate "${PROJECT_DIR}/${APP_BUNDLE}"
    rm -rf "$APP_NOTARY_DIR"
elif [ "$SIGN_IDENTITY" != "-" ]; then
    echo -e "${YELLOW}Warning: 已用 Developer ID 签名，但未设置 NOTARY_PROFILE；应用仍未公证，Gatekeeper 会拦截首次启动。${NC}"
else
    echo -e "${YELLOW}Warning: 当前是 ad-hoc 签名（未设置 DEVELOPER_ID）。仅适合本机开发：下载分发会被 Gatekeeper 拦截，且每次重建 cdhash 变化会让 TCC 权限与 Keychain 授权失效。${NC}"
fi

# 把完整组装并签好名的 app 同步回 cargo-bundle 的产物目录。
# cargo-bundle 只能产出不含嵌套守护进程的半成品；若这里不同步，
# target/release/bundle/osx/DeepTerm.app 会一直缺 DeepTerm Core.app /
# DeepHolder.app，从该路径安装后启动会报「守护进程不可用」。
echo "Syncing complete app bundle to ${BUNDLE_DIR}/${APP_BUNDLE}..."
rm -rf "${BUNDLE_DIR}/${APP_BUNDLE}"
ditto "${PROJECT_DIR}/${APP_BUNDLE}" "${BUNDLE_DIR}/${APP_BUNDLE}"

# 发版前自检：嵌套守护进程必须存在可执行，外层 app 签名必须完整有效。
for nested_bin in \
    "${BUNDLE_DIR}/${APP_BUNDLE}/Contents/Resources/DeepTerm Core.app/Contents/MacOS/deepcore" \
    "${BUNDLE_DIR}/${APP_BUNDLE}/Contents/Resources/DeepHolder.app/Contents/MacOS/deepholder"; do
    if [ ! -x "${nested_bin}" ]; then
        echo -e "${RED}Error: nested daemon missing or not executable: ${nested_bin}${NC}"
        exit 1
    fi
done
codesign --verify --deep --strict "${BUNDLE_DIR}/${APP_BUNDLE}"

# Create DMG using create-dmg if available, otherwise use hdiutil
if command -v create-dmg &> /dev/null; then
    echo -e "${GREEN}Creating DMG with create-dmg...${NC}"
    create-dmg \
        --volname "${APP_NAME} Installer" \
        --window-pos 200 120 \
        --window-size 800 400 \
        --icon-size 100 \
        --icon "${APP_BUNDLE}" 200 190 \
        --hide-extension "${APP_BUNDLE}" \
        --app-drop-link 600 185 \
        "${PROJECT_DIR}/${DMG_NAME}.dmg" \
        "${PROJECT_DIR}/${APP_BUNDLE}"
else
    echo -e "${YELLOW}create-dmg not found, using hdiutil...${NC}"

    # Create temporary directory for DMG contents
    TEMP_DIR=$(mktemp -d)
    cp -R "${PROJECT_DIR}/${APP_BUNDLE}" "${TEMP_DIR}/"

    # Create Applications folder symlink
    ln -s /Applications "${TEMP_DIR}/Applications"

    # Create the DMG
    echo "Creating DMG archive..."
    # Size the temporary image from the actual payload plus headroom for
    # HFS+ metadata, so it keeps working as the bundle grows.
    APP_SIZE_MB=$(du -sm "${TEMP_DIR}" | cut -f1)
    DMG_SIZE_MB=$((APP_SIZE_MB + 30))
    hdiutil create \
        -srcfolder "${TEMP_DIR}" \
        -volname "${APP_NAME}" \
        -fs HFS+ \
        -format UDZO \
        -size "${DMG_SIZE_MB}m" \
        -o "${PROJECT_DIR}/${DMG_NAME}.dmg"

    # Cleanup temp directory
    rm -rf "${TEMP_DIR}"
fi

# Clean up
echo "Cleaning up..."
rm -rf "${PROJECT_DIR}/${APP_BUNDLE}"

# Sign and notarize the DMG if a Developer ID identity is available.
if [ "$SIGN_IDENTITY" != "-" ]; then
    echo -e "${GREEN}Signing DMG...${NC}"
    codesign --sign "$SIGN_IDENTITY" --force --timestamp "${PROJECT_DIR}/${DMG_NAME}.dmg"
    if [ -n "$NOTARY_PROFILE" ]; then
        notarize_and_staple "${PROJECT_DIR}/${DMG_NAME}.dmg" "DMG"
    fi
fi

echo -e "${GREEN}=== Build complete: ${DMG_NAME}.dmg ===${NC}"
echo "Location: ${PROJECT_DIR}/${DMG_NAME}.dmg"
echo ""
echo "To install:"
echo "1. Double-click ${DMG_NAME}.dmg to mount it"
echo "2. Drag DeepTerm.app to the Applications folder"
echo "3. Eject the DMG and launch DeepTerm from Applications"

# Show file info
ls -lh "${PROJECT_DIR}/${DMG_NAME}.dmg"
