#!/bin/bash
set -euo pipefail
if (( EUID == 0 )); then
  echo "run setup.sh as your normal user, not with sudo: the build uses systemd-run --user and must not leave root-owned files in the checkout"
  exit 1
fi
source "$(dirname "$(readlink -f "$0")")/env.sh"
deps=$root/deps
sys=$WINEPREFIX/drive_c/windows/system32

MESA=(https://gitlab.freedesktop.org/mesa/mesa.git mesa-26.3.1)
# What RADV keys its pipeline cache on, in place of the id of each build, and
# the hash of the Mesa version and the patch's parts that reach a compiled
# shader. step_mesa stops when the hash no longer matches: give a new id (any
# 40 hex digits) with the hash it prints, and the pipelines are made again.
RADV_BUILD_ID=(f48b5c0d2a13e9765f0b42d8c9e5137a02f6b9d4 01b6833579ba5891)
VKD3D=(https://github.com/HansKristian-Work/vkd3d-proton 71cae091b06571e51446cf2a937f0b04c237c04d)
WINE=(https://gitlab.winehq.org/wine/wine.git)
XWIN=(https://github.com/Jake-Shadle/xwin/releases/download/0.10.0/xwin-0.10.0-x86_64-unknown-linux-musl.tar.gz d870eb4b2f390878af6da1ccd3cf321d22fcb72720984853b4be732ae597fc88)
DXC=(https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.9.2609/dxc_2026_09_29.zip ad31b1fc8443175d204f77a611fdb3ef2ec42759bdc2f1167368de24a4a7e7f1)
DXVK=(https://github.com/doitsujin/dxvk/releases/download/v3.1.1/dxvk-3.1.1.tar.gz 40565b4a724aadc4433fa4e010b4b23916d9b1f1baeee64e17186db94f54e608)
D3DCOMPILER=(https://raw.githubusercontent.com/mozilla/fxc2/9aba9b11079303d5577e0e3eb455f4d00f3b5946/dll/d3dcompiler_47.dll 4432bbd1a390874f3f0a503d45cc48d346abc3a8c0213c289f4b615bf0ee84f3)
FSR4=(https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_upscaler_dx12.dll aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace)
FSR4_FG=(https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.4.0/Kits/FidelityFX/signedbin/amd_fidelityfx_framegeneration_dx12.dll e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6)
FSR4_DRIVER=(https://loathingKernel.github.io/proton-upscalers/amdxcffx64_v4.1.1_398EA93C15D554EFB7ECE1F4CD057554.xz 4e7dc37aebea3a90e3d3cc43e24cb2b54176b2535315f20dbe63b3b7cfc56b1e)
XESS=(https://raw.githubusercontent.com/intel/xess/v3.0.2/bin/libxess.dll 251659dd84a3e84de67c886a4186e01f3eca49b00641906fe38bb6b807e5d5b7)

logged() {
  local log=$deps/$1.log
  shift
  if ! "$@" >>"$log" 2>&1; then
    tail -n 30 "$log"
    exit 1
  fi
}

fetch() {
  local url=$1 sum=$2 to=$3
  if [ -f "$to" ] && echo "$sum  $to" | sha256sum -c --status; then return; fi
  mkdir -p "$(dirname "$to")"
  echo "fetching $(basename "$to")"
  curl -fL --retry 3 -sS -o "$to.part" "$url"
  if ! echo "$sum  $to.part" | sha256sum -c --status; then echo "$url is not the file expected"; exit 1; fi
  mv "$to.part" "$to"
}

source_of() {
  local name=$1 url=$2 ref=$3 dir=$deps/$1 patch=$root/patches/$1.patch sub
  local subs=()
  for sub in "$root/patches/$name".*.patch; do
    if [ -f "$sub" ]; then subs+=("$sub"); fi
  done
  local stamp="$ref $(cat "$patch" ${subs[@]+"${subs[@]}"} | sha256sum)"
  if [ ! -d "$dir/.git" ]; then
    git init -q "$dir"
  fi

  if git -C "$dir" remote get-url origin >/dev/null 2>&1; then
      git -C "$dir" remote set-url origin "$url"
  else
      git -C "$dir" remote add origin "$url"
  fi
  if [ "$(cat "$dir/.git/um-stamp" 2>/dev/null)" = "$stamp" ]; then return; fi
  local saved_patch
  if [ -f "$dir/.git/um-patch" ]; then saved_patch=$(sha256sum < "$dir/.git/um-patch"); fi
  if [ -f "$dir/.git/um-patch" ] &&
     [ "$(patched "$dir" | sha256sum)" != "$saved_patch" ] &&
     [ "$(patched "$dir" --abbrev=7 | sha256sum)" != "$saved_patch" ]; then
    echo "deps/$name has changes the patch does not: keep them with tools/patch.sh $name"
    exit 1
  fi
  echo "fetching $name $ref"
  git -C "$dir" fetch -q --depth 1 origin "$ref"
  git -C "$dir" submodule -q foreach --recursive 'git reset -q --hard'
  git -C "$dir" reset -q --hard
  git -C "$dir" checkout -q --detach FETCH_HEAD
  git -C "$dir" submodule update -q --init --recursive --depth 1
  git -C "$dir" apply --index "$patch"
  for sub in ${subs[@]+"${subs[@]}"}; do
    git -C "$dir/$(submodule_of "$dir" "$sub")" apply --index "$sub"
  done
  patched "$dir" > "$dir/.git/um-patch"
  echo "$stamp" > "$dir/.git/um-stamp"
}

# Check whether a file is a 32-bit ELF shared object (byte 4 of an ELF header
# is its class: 01 for 32-bit, 02 for 64-bit).
is_elf32() {
  [ -r "$1" ] && [ "$(od -An -tx1 -j4 -N1 "$1" 2>/dev/null | tr -d '[:space:]')" = "01" ]
}

# A 32-bit library in standard 32-bit library dirs, LD_LIBRARY_PATH, or ldconfig.
has_lib32() {
  local lib=$1 d f
  for f in "/usr/lib/$lib" "/usr/lib32/$lib" "/usr/lib/i386-linux-gnu/$lib" "/lib/$lib" "/lib32/$lib"; do
    if is_elf32 "$f"; then return 0; fi
  done
  if [ -n "${LD_LIBRARY_PATH:-}" ]; then
    local IFS=:
    for d in $LD_LIBRARY_PATH; do
      [ -n "$d" ] && is_elf32 "$d/$lib" && return 0
    done
  fi
  if command -v ldconfig >/dev/null 2>&1; then
    while IFS= read -r f; do
      is_elf32 "$f" && return 0
    done < <(ldconfig -p 2>/dev/null | awk -v l="$lib" '$1 == l { print $NF }')
  fi
  return 1
}

# Old WoW64 Wine ships a 32-bit ntdll.so and runs on the host's 32-bit
# libraries. New WoW64 (WINEARCH=wow64 or a 64-bit-only Wine) needs no 32-bit
# host libraries. Sets OLD_WOW64_NTDLL when detected.
OLD_WOW64_NTDLL=
old_wow64() {
  OLD_WOW64_NTDLL=
  if [ "${WINEARCH:-}" = wow64 ]; then return 1; fi
  local root pat bin match
  if [ -n "${PROTON_DIR:-}" ]; then
    root=$PROTON_DIR/files
  else
    bin=$WINE_BIN
    if [[ "$bin" != */* ]]; then
      bin=$(command -v "$bin" 2>/dev/null || true)
    fi
    [ -n "$bin" ] || return 1
    root=$(dirname "$(dirname "$(readlink -f "$bin")")")
  fi
  for pat in lib lib32 lib64 lib/i386-linux-gnu; do
    for match in "$root/$pat/wine/i386-unix/ntdll.so" "$root/$pat"/*/wine/i386-unix/ntdll.so; do
      if [ -e "$match" ]; then
        OLD_WOW64_NTDLL=$match
        return 0
      fi
    done
  done
  return 1
}

# Verify 32-bit glibc and FreeType before old-WoW64 wineboot creates a fresh
# prefix. Scoped to step_prefix so build-only steps (sdk/mesa/victory) inside
# 64-bit containers are never blocked.
check_prefix_lib32() {
  if [ "${VICTORY_SKIP_LIB32_CHECK:-0}" = 1 ]; then
    echo "note: skipping 32-bit Wine prefix library check (VICTORY_SKIP_LIB32_CHECK=1)"
    return 0
  fi
  if ! old_wow64; then return 0; fi
  local lib32=()
  has_lib32 libc.so.6 || lib32+=("32-bit glibc")
  has_lib32 libfreetype.so.6 || lib32+=("32-bit FreeType")
  if (( ${#lib32[@]} )); then
    echo "install first, before the prefix is made: ${lib32[*]}" >&2
    echo "  detected old-WoW64 runtime: ${PROTON_DIR:-$WINE_BIN} ($OLD_WOW64_NTDLL)" >&2
    echo "  without 32-bit glibc/FreeType, wineboot fails or writes broken CaptionHeight=5434094 metrics" >&2
    echo "  Fedora/Nobara:   glibc.i686 freetype.i686" >&2
    echo "  Debian/Ubuntu:   libc6:i386 libfreetype6:i386 (after dpkg --add-architecture i386)" >&2
    echo "  Arch/CachyOS:    lib32-glibc lib32-freetype2 (multilib)" >&2
    echo "  alternatives:    run './setup.sh prefix' on the host (outside a 64-bit container), set WINEARCH=wow64, or override with VICTORY_SKIP_LIB32_CHECK=1" >&2
    exit 1
  fi
}

step_tools() {
  local missing=() pc=() need_mesa_deps=0 step rustup_init=0
  if ! command -v rustup >/dev/null; then
    if command -v rustup-init >/dev/null; then
      rustup_init=1
    else
      missing+=(rustup)
    fi
  fi
  for t in git curl unzip tar xz python3 pkg-config ninja glslangValidator clang-cl lld-link llvm-lib x86_64-w64-mingw32-gcc x86_64-w64-mingw32-g++ x86_64-w64-mingw32-strip cargo make flex bison systemd-run unshare; do
    if [ "$t" = cargo ] && (( rustup_init )); then continue; fi
    if [ "$t" = clang-cl ]; then
      find_clang_cl >/dev/null || missing+=("$t")
      continue
    fi
    command -v "$t" >/dev/null || missing+=("$t")
  done
  # match the pinned vkd3d-proton Meson tool names
  if ! command -v widl >/dev/null && ! command -v widl-stable >/dev/null &&
     ! command -v x86_64-w64-mingw32-widl >/dev/null; then
    missing+=(widl)
  fi
  if [ -z "${PROTON_DIR:-}" ]; then
    command -v wine >/dev/null || missing+=(wine)
  fi
  if (( ${#missing[@]} )); then
    echo "install first: ${missing[*]}"
    echo "These are executable names, not necessarily package names."
    echo "  WIDL: Fedora/Nobara: mingw-w64-tools; Debian/Ubuntu: wine64-tools or mingw-w64-tools"
  fi
  if (( rustup_init )); then
    echo "rustup is installed but not set up: run rustup-init once (Fedora's rustup package installs rustup-init), then open a new shell or put ~/.cargo/bin on PATH"
  fi
  if (( ${#missing[@]} || rustup_init )); then exit 1; fi
  for step in "$@"; do
    if [ "$step" = mesa ]; then need_mesa_deps=1; fi
  done
  if (( need_mesa_deps )); then
    for p in "libdrm >= 2.4.133" "libdrm_amdgpu >= 2.4.133" xcb xcb-randr x11-xcb \
             "xcb-dri3 >= 1.13" "xcb-present >= 1.13" xcb-shm xcb-sync "xshmfence >= 1.1" xcb-xfixes \
             "xrandr >= 1.3" "wayland-client >= 1.18" "wayland-server >= 1.18" \
             "wayland-protocols >= 1.49"; do
      pkg-config --exists "$p" 2>/dev/null || pc+=("$p")
    done
    if (( ${#pc[@]} )); then
      echo "install first: ${pc[*]}"
      local installed
      for p in "${pc[@]}"; do
        if installed=$(pkg-config --modversion "${p%% *}" 2>/dev/null); then
          echo "  $p (installed: $installed; does not satisfy requirement)"
        else
          echo "  $p (not found by pkg-config)"
        fi
      done
      echo "For outdated dependencies, use a newer build environment (e.g. Fedora Distrobox)."
      echo "  Fedora/Nobara:   libdrm-devel libxcb-devel libX11-devel libXrandr-devel libxshmfence-devel wayland-devel wayland-protocols-devel"
      echo "  Debian/Ubuntu:   libdrm-dev libxcb1-dev libxcb-randr0-dev libxcb-dri3-dev libxcb-present-dev libxcb-shm0-dev libxcb-sync-dev libxcb-xfixes0-dev libx11-dev libx11-xcb-dev libxrandr-dev libxshmfence-dev libwayland-dev wayland-protocols"
      echo "  Arch/CachyOS:    libdrm libxcb libx11 libxrandr libxshmfence wayland wayland-protocols"
      exit 1
    fi
  fi
  if ! "$deps/venv/bin/meson" --version >/dev/null 2>&1; then
    python3 -m venv --clear "$deps/venv"
    "$deps/venv/bin/pip" install -q --disable-pip-version-check meson mako pyyaml packaging
  fi
}

source "$root/tools/sdk.sh"

step_dlls() {
  if [ ! -f "$deps/dxc/dxil.dll" ]; then
    fetch "${DXC[@]}" "$deps/dxc.zip"
    unzip -q -o -j "$deps/dxc.zip" 'bin?x64?dxcompiler.dll' 'bin?x64?dxil.dll' -d "$deps/dxc" 2>/dev/null || [ -f "$deps/dxc/dxil.dll" ]
    rm "$deps/dxc.zip"
  fi
  if [ ! -f "$deps/dxgi.dll" ]; then
    fetch "${DXVK[@]}" "$deps/dxvk.tar.gz"
    tar -xzf "$deps/dxvk.tar.gz" -C "$deps" --strip-components 2 --wildcards '*/x64/dxgi.dll'
    rm "$deps/dxvk.tar.gz"
  fi
  fetch "${D3DCOMPILER[@]}" "$deps/d3dcompiler_47.dll"
}

# The patch outside the winsys, the memory calls and the command buffer: the
# parts whose change can change a compiled shader. Written the same whatever
# the user's git is set to and however many objects the checkout holds (the
# short object names of a plain diff were 7 digits here and 8 elsewhere).
radv_compiler() {
  {
    echo "${MESA[1]}"
    git -C "$deps/mesa" diff --full-index --no-color --no-ext-diff --no-textconv --no-renames \
      --src-prefix=a/ --dst-prefix=b/ -U3 --diff-algorithm=myers --indent-heuristic \
      HEAD -- . ':!src/amd/vulkan/winsys' ':!src/amd/vulkan/radv_device_memory.c' \
      ':!src/amd/vulkan/radv_radeon_winsys.h' ':!src/amd/vulkan/radv_um.h' \
      ':!src/amd/vulkan/radv_cmd_buffer.c' ':!src/amd/vulkan/radv_cmd_buffer.h' \
      ':!src/amd/vulkan/meta/radv_meta_buffer.c' ':!src/amd/vulkan/radv_query.c' \
      ':!src/amd/vulkan/radv_queue.c'
  } | sha256sum | cut -c1-16
}

step_mesa() {
  source_of mesa "${MESA[@]}"
  local b=$deps/mesa/build compiler
  compiler=$(radv_compiler)
  if [ "$compiler" != "${RADV_BUILD_ID[1]}" ]; then
    echo "the Mesa version or the compiler part of patches/mesa.patch changed:"
    echo "set RADV_BUILD_ID in setup.sh to a new id and the hash $compiler"
    exit 1
  fi
  if [ ! -f "$b/build.ninja" ]; then
    logged mesa meson setup "$b" "$deps/mesa" --prefix "$deps/mesa-inst" --buildtype release -Db_ndebug=true \
      -Dvulkan-drivers=amd -Dgallium-drivers= -Dplatforms=x11,wayland -Dllvm=disabled \
      -Dgles1=disabled -Dgles2=disabled -Dopengl=false -Dgbm=disabled -Dglx=disabled -Degl=disabled \
      -Dvideo-codecs= -Dvulkan-layers= -Dtools= -Dvalgrind=disabled
  fi
  # Release builds do not need optional Valgrind instrumentation; reset stale build caches too.
  logged mesa meson configure "$b" --prefix "$deps/mesa-inst" -Dradv-build-id="${RADV_BUILD_ID[0]}" -Dvalgrind=disabled
  echo "building mesa"
  logged mesa meson install -C "$b"
  if [ -f "$deps/mesa/.git/um-stamp" ]; then
    cp -f "$deps/mesa/.git/um-stamp" "$deps/mesa-inst/.um-stamp"
  fi
}

step_vkd3d() {
  source_of vkd3d "${VKD3D[@]}"
  local b=$deps/vkd3d/build
  if [ ! -f "$b/build.ninja" ]; then
    logged vkd3d meson setup "$b" "$deps/vkd3d" --cross-file "$deps/vkd3d/build-win64.txt" --buildtype release \
      -Denable_tests=false -Denable_extras=false
  fi
  echo "building vkd3d"
  logged vkd3d meson compile -C "$b"
  # A prefix made earlier runs the DLLs it was given: hand it the new ones.
  if [ -d "$sys" ]; then install_vkd3d; fi
}

install_vkd3d() {
  x86_64-w64-mingw32-strip -o "$sys/d3d12.dll" "$deps/vkd3d/build/libs/d3d12/d3d12.dll"
  x86_64-w64-mingw32-strip -o "$sys/d3d12core.dll" "$deps/vkd3d/build/libs/d3d12core/d3d12core.dll"
}

step_wine() {
  if [ -n "${PROTON_DIR:-}" ]; then
    echo "using Proton (${PROTON_DIR}); skipping vanilla wineserver patch build"
    return
  fi
  local ver dir=$deps/wine patch=$root/patches/wine.patch b=$deps/wineserver
  ver=$("$WINE_BIN" --version)
  local ref="${ver%% *}"
  if [ ! -d "$dir/.git" ]; then
    git init -q "$dir"
    git -C "$dir" remote add origin "${WINE[0]}"
  fi
  local stamp="$ref $(sha256sum < "$patch")"
  if [ "$(cat "$dir/.git/um-stamp" 2>/dev/null)" != "$stamp" ]; then
    echo "fetching wine $ref"
    git -C "$dir" fetch -q --depth 1 origin "$ref" || { echo "note: could not fetch tag $ref; using system wineserver"; return; }
    git -C "$dir" reset -q --hard
    git -C "$dir" checkout -q --detach FETCH_HEAD
    if ! git -C "$dir" apply --index "$patch" 2>/dev/null; then
      echo "note: patches/wine.patch does not apply to $ref (newer Wine 11.x already refactored mapped views); using system wineserver"
      git -C "$dir" reset -q --hard
      rm -rf "$b"
      return
    fi
    git -C "$dir" diff HEAD > "$dir/.git/um-patch"
    echo "$stamp" > "$dir/.git/um-stamp"
  fi
  if [ "$(cat "$b/version" 2>/dev/null)" != "$ver" ]; then rm -rf "$b"; fi
  mkdir -p "$b"
  if [ ! -f "$b/Makefile" ]; then
    (cd "$b" && logged wineserver "$deps/wine/configure" --enable-win64 --without-x --without-wayland --without-freetype --without-vulkan --disable-tests)
  fi
  echo "building wineserver"
  logged wineserver make -C "$b" -j"$(nproc)" server/wineserver
  echo "$ver" > "$b/version"
}

step_prefix() {
  if [ ! -f "$WINEPREFIX/system.reg" ]; then
    check_prefix_lib32
    echo "creating the prefix (runtime: ${PROTON_DIR:-$WINE_BIN})"
    mkdir -p "$state"
    WINEDLLOVERRIDES='mscoree,mshtml=d;winemenubuilder.exe=d' WINESERVER="$WINESERVER_BIN" "$WINE_BIN" wineboot -u
    "$WINESERVER_BIN" -w
  fi
  mkdir -p "$sys"
  install_vkd3d
  install -m 644 "$deps/dxgi.dll" "$deps/d3dcompiler_47.dll" "$sys/"
  if [ -d "$deps/fsr4/system32" ]; then install -m 644 "$deps/fsr4/system32"/*.dll "$sys/"; fi
}

step_victory() {
  echo "building victory"
  "$root/build.sh"
}

step_fsr4() {
  local bridge=
  if [ -f "${PROTON_DIR:-}/files/lib/wine/x86_64-windows/amdxc64.dll" ]; then bridge=$PROTON_DIR/files/lib/wine/x86_64-windows/amdxc64.dll; fi
  local proton
  local -a sys_ge steam_protons
  mapfile -t sys_ge < <(printf '%s\n' \
    /usr/share/steam/compatibilitytools.d/proton-ge-custom* \
    /usr/share/steam/compatibilitytools.d/GE-Proton* | sort -rV)
  mapfile -t steam_protons < <(printf '%s\n' "$HOME"/.local/share/Steam/steamapps/common/Proton* | sort -rV)
  # The Proton env.sh found first: it may be none of Steam's own.
  for proton in "$PROTON_DIR" "${sys_ge[@]}" "$HOME/.local/share/Steam/steamapps/common/Proton - Experimental" "$HOME/.local/share/Steam/steamapps/common/Proton Hotfix" "${steam_protons[@]}"; do
    if [ -n "$bridge" ]; then break; fi
    if [ -f "$proton/files/lib/wine/x86_64-windows/amdxc64.dll" ]; then bridge=$proton/files/lib/wine/x86_64-windows/amdxc64.dll; fi
  done
  if [ ! -f "$bridge" ]; then echo "amdxc64.dll comes from proton: point at one with PROTON=/path/to/proton"; exit 1; fi
  fetch "${FSR4[@]}" "$deps/fsr4/amd_fidelityfx_upscaler_dx12.dll"
  fetch "${FSR4_FG[@]}" "$deps/fsr4/amd_fidelityfx_framegeneration_dx12.dll"
  if ! echo "${FSR4_DRIVER[1]}  $deps/fsr4/system32/amdxcffx64.dll" | sha256sum -c --status 2>/dev/null; then
    mkdir -p "$deps/fsr4/system32"
    echo "fetching amdxcffx64.dll"
    curl -fL --retry 3 -sS "${FSR4_DRIVER[0]}" | xz -d > "$deps/fsr4/system32/amdxcffx64.dll.part"
    if ! echo "${FSR4_DRIVER[1]}  $deps/fsr4/system32/amdxcffx64.dll.part" | sha256sum -c --status; then echo "${FSR4_DRIVER[0]} is not the file expected"; exit 1; fi
    mv "$deps/fsr4/system32/amdxcffx64.dll.part" "$deps/fsr4/system32/amdxcffx64.dll"
  fi
  install -m 644 "$bridge" "$deps/fsr4/system32/amdxc64.dll"
  if [ -d "$sys" ]; then install -m 644 "$deps/fsr4/system32"/*.dll "$sys/"; fi
}

step_xess() {
  fetch "${XESS[@]}" "$deps/xess/libxess.dll"
}

mkdir -p "$deps"
export PATH=$deps/venv/bin:$PATH
if (( $# == 0 )); then set -- sdk dlls mesa vkd3d wine prefix victory; fi
step_tools "$@"
for step in "$@"; do
  case "$step" in
    sdk|dlls|mesa|vkd3d|wine|prefix|victory|fsr4|xess) "step_$step";;
    *) echo "usage: setup.sh [sdk|dlls|mesa|vkd3d|wine|prefix|victory|fsr4|xess]..."; exit 1;;
  esac
done
