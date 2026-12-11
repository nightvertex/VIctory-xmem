#!/bin/bash
# Display driver, HDR, and Vulkan swapchain present-mode setup for run.sh.
# Sourced by run.sh after run.conf and CLI VAR=value overrides are applied.

_display_env_append_colon() {
  local var_name=$1
  local entry=$2
  local current=${!var_name:-}
  case ":$current:" in
    *":$entry:"*) return 0 ;;
  esac
  if [ -n "$current" ]; then
    export "$var_name=$current:$entry"
  else
    export "$var_name=$entry"
  fi
}

_display_env_append_dlloverride() {
  local entry=$1
  local current=${WINEDLLOVERRIDES:-}
  case ";$current;" in
    *";$entry;"*) return 0 ;;
  esac
  if [ -n "$current" ]; then
    export WINEDLLOVERRIDES="$current;$entry"
  else
    export WINEDLLOVERRIDES="$entry"
  fi
}

# Normalize and apply VICTORY_WAYLAND, VICTORY_WAYLAND_MONITOR, VICTORY_HDR,
# and VICTORY_PRESENT_MODE for `mode=play`.
display_env_apply() {
  local mode=${1:-play}
  [ "$mode" = play ] || return 0

  local want_wayland=0
  case "${VICTORY_WAYLAND:-}" in
    1|true|yes|on) want_wayland=1 ;;
    0|false|no|off) want_wayland=0 ;;
    "")
      if [ "${PROTON_ENABLE_WAYLAND:-0}" = 1 ] || [ "${PROTON_USE_WAYLAND:-0}" = 1 ]; then
        want_wayland=1
      fi
      ;;
    *)
      echo "warning: unknown VICTORY_WAYLAND='${VICTORY_WAYLAND}' (expected 0 or 1)" >&2
      ;;
  esac

  local wayland_active=0
  if [ "$want_wayland" = 1 ]; then
    if [ -z "${WAYLAND_DISPLAY:-}" ]; then
      echo "warning: VICTORY_WAYLAND=1 requested, but WAYLAND_DISPLAY is unset; using default X11/XWayland driver" >&2
    elif [ -n "${GAMESCOPE_WAYLAND_DISPLAY:-}" ] && [ "${WAYLAND_DISPLAY:-}" != "$GAMESCOPE_WAYLAND_DISPLAY" ]; then
      echo "note: running inside gamescope without --expose-wayland; skipping VICTORY_WAYLAND=1 so the game stays inside gamescope" >&2
    else
      export WINE_GRAPHICS_DRIVER=wayland
      export WINE_USE_EGL=1
      export WINE_DISABLE_FULLSCREEN_HACK=1
      export WINE_MOVE_HACK="${WINE_MOVE_HACK:-1}"
      _display_env_append_dlloverride "winewayland.drv=b"
      local mon=${VICTORY_WAYLAND_MONITOR:-}
      mon=${mon#"${mon%%[![:space:]]*}"}
      mon=${mon%"${mon##*[![:space:]]}"}
      if [ -n "$mon" ] && [ "${mon,,}" != auto ]; then
        export WAYLANDDRV_PRIMARY_MONITOR="$mon"
      elif [ -z "${WAYLANDDRV_PRIMARY_MONITOR:-}" ] && [ -n "${PROTON_WAYLAND_MONITOR:-}" ]; then
        export WAYLANDDRV_PRIMARY_MONITOR="$PROTON_WAYLAND_MONITOR"
      fi
      wayland_active=1
    fi
  elif [ "${WINE_GRAPHICS_DRIVER:-}" = wayland ]; then
    wayland_active=1
  fi

  if [ "${VICTORY_HDR:-0}" = 1 ]; then
    if [ -z "${DXVK_HDR+x}" ]; then
      export DXVK_HDR=1
    fi
    if [ "$wayland_active" = 1 ] && [ "${DISABLE_WINE_HDR_COLORSPACE_LAYER:-0}" != 1 ]; then
      local hdr_layer_dir=""
      if [ -n "${PROTON_DIR:-}" ] && [ -d "$PROTON_DIR/files/share/hdr-colorspace/explicit_layer.d" ]; then
        hdr_layer_dir="$PROTON_DIR/files/share/hdr-colorspace/explicit_layer.d"
      fi
      if [ -n "$hdr_layer_dir" ]; then
        _display_env_append_colon VK_ADD_LAYER_PATH "$hdr_layer_dir"
        if [ -n "${VK_LAYER_PATH:-}" ]; then
          _display_env_append_colon VK_LAYER_PATH "$hdr_layer_dir"
        fi
        export WINE_HDR_COLORSPACE_LAYER=1
      fi
    fi
  fi

  local pm=${VICTORY_PRESENT_MODE:-}
  pm=${pm#"${pm%%[![:space:]]*}"}
  pm=${pm%"${pm##*[![:space:]]}"}
  pm=${pm,,}
  case "$pm" in
    ""|auto|default) ;;
    mailbox) export VKD3D_SWAPCHAIN_PRESENT_MODE=MAILBOX ;;
    fifo) export VKD3D_SWAPCHAIN_PRESENT_MODE=FIFO ;;
    immediate) export VKD3D_SWAPCHAIN_PRESENT_MODE=IMMEDIATE ;;
    fifo_relaxed) export VKD3D_SWAPCHAIN_PRESENT_MODE=FIFO_RELAXED ;;
    fifo_latest_ready) export VKD3D_SWAPCHAIN_PRESENT_MODE=FIFO_LATEST_READY ;;
    *)
      echo "warning: unknown VICTORY_PRESENT_MODE='${VICTORY_PRESENT_MODE}' (expected auto, mailbox, fifo, immediate, fifo_relaxed, fifo_latest_ready)" >&2
      ;;
  esac
}
