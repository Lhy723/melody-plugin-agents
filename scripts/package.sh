#!/usr/bin/env bash
#
# 打包 melody.agents 插件包（macOS arm64 / Windows x86_64 各一份）。
#
# 依赖（当前尚未全部落地，缺任何一个都会在下面的 preflight 里直接报错退出）：
#   - crates/agents-daemon  → 二进制 melody-agents      （sidecar 主进程）
#   - crates/agents-mcp     → 二进制 melody-agents-mcp  （伴生 stdio MCP Server）
#   - crates/agents-cli     → 二进制 melody-agents-cli  （伴生命令行工具）
#
# 产物：dist/melody.agents-<version>-<target>.zip 与同名 .sha256
#   包内布局（与 plugin.toml 的 [sidecar_entries] 严格一致）：
#     plugin.toml
#     bin/melody-agents-<platform>
#     bin/melody-agents-mcp-<platform>
#     bin/melody-agents-cli-<platform>
#   <platform> = macos-aarch64 | windows-x86_64（Windows 侧全部带 .exe 后缀）。
#
# 兼容性：macOS 自带 /bin/bash 仍是 3.2，本脚本不使用 bash 4+ 语法
# （无 mapfile / 关联数组 / ${var,,} / local -n）；变量后紧跟中文标点时一律写
# ${VAR}，否则 bash 3.2 会把非 ASCII 字节吞进变量名。

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT}"

say() { printf '==> %s\n' "$*"; }
die() { printf '打包失败：%s\n' "$*" >&2; exit 1; }

# ── 0. 前置依赖 ───────────────────────────────────────────────────────────────
for crate in agents-daemon agents-mcp agents-cli; do
  if [ ! -f "crates/${crate}/Cargo.toml" ]; then
    die "缺少 crates/${crate}：本脚本依赖 daemon / mcp / cli 三个二进制，请先落地该 crate"
  fi
done

command -v cargo >/dev/null 2>&1 || die "找不到 cargo（请先安装 Rust 工具链）"

# ── 1. 版本单一真源：plugin.toml，且必须与 [workspace.package].version 一致 ────
VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' plugin.toml | head -n 1)"
[ -n "${VERSION}" ] || die "无法从 plugin.toml 读到 version 字段"

CARGO_VERSION="$(
  awk -F'"' '
    /^\[workspace\.package\]/ { inside = 1; next }
    /^\[/ { inside = 0 }
    inside && $1 ~ /^version[[:space:]]*=[[:space:]]*$/ { print $2; exit }
  ' Cargo.toml
)"
[ -n "${CARGO_VERSION}" ] || die "无法从 Cargo.toml 读到 [workspace.package].version"
if [ "${VERSION}" != "${CARGO_VERSION}" ]; then
  die "版本不一致：plugin.toml = ${VERSION}，Cargo.toml = ${CARGO_VERSION}"
fi

# ── 2. 平台识别 ───────────────────────────────────────────────────────────────
case "$(uname -s)" in
  Darwin) HOST_OS="macos" ;;
  MINGW* | MSYS* | CYGWIN*) HOST_OS="windows" ;;
  *) die "不支持的平台：$(uname -s)（只打包 macOS / Windows）" ;;
esac

case "$(uname -m)" in
  arm64 | aarch64) HOST_ARCH="aarch64" ;;
  x86_64 | x86-64 | amd64) HOST_ARCH="x86_64" ;;
  *) die "不支持的架构：$(uname -m)" ;;
esac

PLATFORM_KEY="${HOST_OS}-${HOST_ARCH}"
EXE=""
if [ "${HOST_OS}" = "windows" ]; then
  EXE=".exe"
fi

TARGET="$(rustc -vV | sed -n 's/^host: //p')"
[ -n "${TARGET}" ] || die "无法确定目标三元组（rustc -vV 没有 host 行）"

say "目标平台 ${PLATFORM_KEY}（${TARGET}），版本 ${VERSION}"

# ── 3. 构建 ───────────────────────────────────────────────────────────────────
say "构建 release 二进制"
cargo build --release --locked -p agents-daemon -p agents-mcp -p agents-cli

# ── 4. 组装暂存目录 ───────────────────────────────────────────────────────────
DIST="${ROOT}/dist"
STAGE="${DIST}/.stage-$$"
rm -rf "${STAGE}"
mkdir -p "${STAGE}/bin" "${DIST}"

cleanup() { rm -rf "${STAGE}"; }
trap cleanup EXIT INT TERM

file_size() { wc -c < "$1" | tr -d ' '; }

# 尊重 CARGO_TARGET_DIR：CI 与本地都可能把它指到仓库外（缓存/临时盘）。
CARGO_OUT="${CARGO_TARGET_DIR:-target}"

copy_binary() {
  # $1 = cargo 产物名（不含 .exe）；$2 = 包内文件名（不含 .exe）
  src="${CARGO_OUT}/release/$1${EXE}"
  dst="${STAGE}/bin/$2${EXE}"
  if [ ! -f "${src}" ]; then
    die "缺少构建产物：${src}（请确认对应 crate 声明了 [[bin]] name = \"$1\"）"
  fi
  cp "${src}" "${dst}"
  chmod 0755 "${dst}"
  say "打包 $(basename "${dst}")（$(file_size "${dst}") 字节）"
}

ENTRY_NAME="melody-agents-${PLATFORM_KEY}"
copy_binary "melody-agents" "${ENTRY_NAME}"
copy_binary "melody-agents-mcp" "melody-agents-mcp-${PLATFORM_KEY}"
copy_binary "melody-agents-cli" "melody-agents-cli-${PLATFORM_KEY}"
cp plugin.toml "${STAGE}/plugin.toml"

# 包内入口必须与清单里当前平台的 [sidecar_entries] 完全一致，避免「装上去跑不起来」。
MANIFEST_ENTRY="$(
  awk -F'"' -v key="${PLATFORM_KEY}" '$0 ~ "^" key "[[:space:]]*=" { print $2; exit }' plugin.toml
)"
[ -n "${MANIFEST_ENTRY}" ] || die "plugin.toml 的 [sidecar_entries] 缺少 ${PLATFORM_KEY}"
EXPECTED_ENTRY="bin/${ENTRY_NAME}${EXE}"
if [ "${MANIFEST_ENTRY}" != "${EXPECTED_ENTRY}" ]; then
  die "清单入口不一致：plugin.toml 写的是 ${MANIFEST_ENTRY}，本次打包产出 ${EXPECTED_ENTRY}"
fi

# ── 5. 包内容体检 ─────────────────────────────────────────────────────────────
SETTINGS_HITS="$(find "${STAGE}" -name 'settings.json' -print)"
[ -z "${SETTINGS_HITS}" ] || die "包内不得包含 settings.json（由宿主持久化，插件包只带默认声明）"

NON_REGULAR="$(find "${STAGE}" ! -type d ! -type f -print)"
[ -z "${NON_REGULAR}" ] || die "包内不得包含符号链接或其他特殊文件：${NON_REGULAR}"

BAD_PATHS="$(
  cd "${STAGE}" && find . ! -type d | sed 's|^\./||' |
    awk '/^\// || /(^|\/)\.\.(\/|$)/ { print }'
)"
[ -z "${BAD_PATHS}" ] || die "包内路径非法（绝对路径或上级引用）：${BAD_PATHS}"

EXPECTED_FILES="plugin.toml
bin/${ENTRY_NAME}${EXE}
bin/melody-agents-mcp-${PLATFORM_KEY}${EXE}
bin/melody-agents-cli-${PLATFORM_KEY}${EXE}"
ACTUAL_FILES="$(cd "${STAGE}" && find . ! -type d | sed 's|^\./||' | LC_ALL=C sort)"
EXPECTED_SORTED="$(printf '%s\n' "${EXPECTED_FILES}" | LC_ALL=C sort)"
if [ "${ACTUAL_FILES}" != "${EXPECTED_SORTED}" ]; then
  printf '实际包内文件：\n%s\n期望：\n%s\n' "${ACTUAL_FILES}" "${EXPECTED_SORTED}" >&2
  die "包内文件清单与预期不符"
fi

# ── 6. 压缩 ───────────────────────────────────────────────────────────────────
ZIP_NAME="melody.agents-${VERSION}-${TARGET}.zip"
rm -f "${DIST}/${ZIP_NAME}"

if command -v zip >/dev/null 2>&1; then
  ( cd "${STAGE}" && zip -q -r -X "${ZIP_NAME}" plugin.toml bin )
  mv "${STAGE}/${ZIP_NAME}" "${DIST}/${ZIP_NAME}"
elif command -v 7z >/dev/null 2>&1; then
  ( cd "${STAGE}" && 7z a -tzip -bso0 -bsp0 "${ZIP_NAME}" plugin.toml bin )
  mv "${STAGE}/${ZIP_NAME}" "${DIST}/${ZIP_NAME}"
else
  die "需要 zip 或 7z 才能产出插件包"
fi

# 压缩后再审计一遍条目名：反斜杠分隔、绝对路径、`..` 都会被宿主拒绝。
if command -v unzip >/dev/null 2>&1; then
  BAD_ZIP_ENTRIES="$(
    unzip -Z1 "${DIST}/${ZIP_NAME}" | awk '/^\// || /\\/ || /(^|\/)\.\.(\/|$)/ { print }'
  )"
  [ -z "${BAD_ZIP_ENTRIES}" ] || die "zip 条目名非法：${BAD_ZIP_ENTRIES}"
else
  say "跳过 zip 条目审计（本机没有 unzip，包内文件已在暂存目录校验）"
fi

# ── 7. 校验和与报告 ───────────────────────────────────────────────────────────
if command -v sha256sum >/dev/null 2>&1; then
  ( cd "${DIST}" && sha256sum "${ZIP_NAME}" > "${ZIP_NAME}.sha256" )
elif command -v shasum >/dev/null 2>&1; then
  ( cd "${DIST}" && shasum -a 256 "${ZIP_NAME}" > "${ZIP_NAME}.sha256" )
else
  die "需要 sha256sum 或 shasum"
fi

ZIP_SIZE="$(file_size "${DIST}/${ZIP_NAME}")"
SHA256="$(cut -d' ' -f1 "${DIST}/${ZIP_NAME}.sha256")"

say "产物 dist/${ZIP_NAME}"
say "大小 ${ZIP_SIZE} 字节"
say "sha256 ${SHA256}"
