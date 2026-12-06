#!/bin/bash
source "$(dirname "$(readlink -f "$0")")/env.sh"
mode=$1; shift
case "$mode" in
  shaders|warm|play|replay) ;;
  doctor) exec "$root/tools/doctor.sh" "$@";;
  *) echo "usage: run.sh doctor|shaders|warm|play [VAR=value...]"; exit 1;;
esac
if [ ! -d "${GAME:-}" ]; then echo "no game: write GAME=/path/to/your/dump in $root/run.conf"; exit 1; fi
if [ -z "${EXE:-}" ]; then
  if [ -f "$root/target/x86_64-pc-windows-msvc/release/victory.exe" ]; then
    exe="$root/target/x86_64-pc-windows-msvc/release/victory.exe"
  else
    exe="$root/target/x86_64-pc-windows-msvc/diag/victory.exe"
  fi
else
  exe="$EXE"
fi
# NVIDIA's cache of play runs keeps the release build's pipelines alone (env.sh).
if [ -n "${nvidia_cache_ours:-}" ]; then
  if [ "$mode" != play ]; then
    export __GL_SHADER_DISK_CACHE_PATH=$state/nvidia-shaders-$mode
  elif [ "$exe" != "$root/target/x86_64-pc-windows-msvc/release/victory.exe" ]; then
    # Another build (diagnostics): its compute pipelines took 106 ms each
    # without the driver's cache on disk, 1,490 ms with a new one of its own.
    export __GL_SHADER_DISK_CACHE=0 __GL_SHADER_DISK_CACHE_PATH=$state/nvidia-shaders-other
  fi
fi
# (The driver does not make the folder: without it, nothing is cached.)
[ "$VICTORY_GPU" = nvidia ] && mkdir -p "$__GL_SHADER_DISK_CACHE_PATH"
# A copy of a cache (local/nvidia-shaders-golden) put back before each release
# play run, VICTORY_NV_GOLDEN=1 only: it was the remedy for the cache's misses
# before their cause was found (the embedded samplers' places, above), and
# would now throw away what runs add.
if [ -n "${nvidia_cache_ours:-}" ] && [ "$__GL_SHADER_DISK_CACHE_PATH" = "$state/nvidia-shaders" ] &&
  [ -d "$state/nvidia-shaders-golden" ] && [ "${VICTORY_NV_GOLDEN:-0}" = 1 ]; then
  entries() { find "$1" -name '*.toc' -printf '%s\n' | awk '{n += $1 / 32} END {printf "%d", n}'; }
  echo "NVIDIA cache: $(entries "$__GL_SHADER_DISK_CACHE_PATH") entries; the golden copy's $(entries "$state/nvidia-shaders-golden") put back"
  rsync -a --delete "$state/nvidia-shaders-golden/" "$__GL_SHADER_DISK_CACHE_PATH/"
fi
# (Kept: the loop below unsets every VICTORY_ variable, this one too.)
gpu=${VICTORY_GPU:-}
if [ "$gpu" = nvidia ]; then driver=$VICTORY_UM_LAYER/libvictory_um.so; else driver=$VK_DRIVER_FILES; fi
if [ ! -f "$exe" ] || [ ! -f "$driver" ]; then echo "not built yet: run $root/setup.sh"; exit 1; fi
for dev in /sys/bus/pci/devices/*; do
  if [ "$(cat "$dev/vendor")" = 0x1002 ] && [[ $(cat "$dev/class") = 0x03* ]]; then
    echo on | sudo -n tee "$dev/power/control" >/dev/null 2>&1
  fi
done
for k in $(env | grep -o '^VICTORY_[A-Z0-9_]*'); do unset "$k"; done
# Ray tracing off by default: the title's rays cost ~10 ms a frame here (+3-6 fps
# without them) and the light estimate stands in for them (crates/victory-gpu/src/ambient.rs).
# VICTORY_BVH_BUILDER=1 (in run.conf or on the command line) turns it on.
export VICTORY_BVH_BUILDER=0 VICTORY_BVH_IN_PLACE=1
# NVIDIA: the layer gives the descriptor heap's embedded samplers the same
# places every run, so the driver's cache keeps pipelines with static samplers
# (nvidia/README.md; VICTORY_UM_SAMPLER_PLACES= empty: not).
[ "$gpu" = nvidia ] && export VICTORY_UM_SAMPLER_PLACES=$state/sampler-places.txt
# NVIDIA: its compiler takes 41-79 s for the ray-traced sun shadow pipelines;
# warm gives each 180 s (not 45) before it counts it as hung and lists it as bad.
[ "$gpu" = nvidia ] && export VICTORY_WARM_LONGEST_S=180
mkdir -p "$state/cache" "$state/data" "$state/run" "$state/mesa-cache" "$state/vkd3d-cache"
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b;winemenubuilder.exe=d'
export VICTORY_GAME_DIR=$(win "$GAME") VICTORY_CACHE_DIR=$(win "$state/cache") VICTORY_DATA_DIR=$(win "$state/data")
export VICTORY_DXC=$(win "$root/deps/dxc") VICTORY_DXIL=$(win "$root/deps/dxc/dxil.dll")
if [ -f "$root/deps/fsr4/amd_fidelityfx_upscaler_dx12.dll" ]; then
  export VICTORY_FIDELITYFX_DIR=$(win "$root/deps/fsr4") FSR4_UPGRADE=1
fi
export DISABLE_LSFGVK=1
unset MLFG_UPGRADE FSR_FG_WATERMARK || true
export RADV_PERFTEST="${RADV_PERFTEST:+$RADV_PERFTEST,}nosam"
if [ "${MUTE:-0}" = 1 ]; then source "$root/tools/mute.sh"; mute; fi
# Re-apply user overrides from run.conf (so VICTORY_* settings in run.conf stick),
# then apply explicit CLI VAR=value arguments on top.
if [ -f "$root/run.conf" ]; then
  set -a
  source "$root/run.conf"
  set +a
fi
for kv in "$@"; do case "$kv" in *=*) export "$kv";; esac; done
# VICTORY_DLSS=<mode> (quality, balanced, performance): NVIDIA DLSS does the
# title's upscaling (crates/victory-gpu/src/dlss.rs). It needs Streamline's
# files (deps/streamline, from VIctory-SandBar's build), NVAPI (Proton's
# dxvk-nvapi) and the driver's NGX loader (nvngx.dll) in the prefix, as
# Proton itself puts them there.
if [ -n "${VICTORY_DLSS:-}" ] && [ "$VICTORY_DLSS" != 0 ]; then
  sys32=$WINEPREFIX/drive_c/windows/system32
  ngx=$(dirname "$(readlink -f /usr/lib64/libGLX_nvidia.so.0 2>/dev/null || echo /usr/lib64/x)")/nvidia/wine
  nvapi=${PROTON_DIR:+$PROTON_DIR/files/lib/wine/nvapi/x86_64-windows/nvapi64.dll}
  if [ ! -f "$root/deps/streamline/sl.interposer.dll" ] || [ ! -f "$root/deps/d3d11.dll" ] || [ ! -f "${nvapi:-/x}" ] || [ ! -f "$ngx/nvngx.dll" ]; then
    echo "VICTORY_DLSS: missing deps/streamline, deps/d3d11.dll, Proton's nvapi64.dll or the driver's nvngx.dll; DLSS left off"
    unset VICTORY_DLSS
  else
    # dxvk-nvapi imports d3d11, which this prefix lacks: DXVK's, of the same
    # release as deps/dxgi.dll (3.1.1).
    for f in "$nvapi" "$ngx/nvngx.dll" "$ngx/_nvngx.dll" "$root/deps/d3d11.dll"; do
      [ -f "$f" ] && ! cmp -s "$f" "$sys32/${f##*/}" && cp -f "$f" "$sys32/"
    done
    export VICTORY_STREAMLINE_DIR=$(win "$root/deps/streamline")
    export DXVK_ENABLE_NVAPI=1 NVIDIA_WINE_DLL_DIR=$ngx
    WINEDLLOVERRIDES="$WINEDLLOVERRIDES;nvapi64,d3d11=n"
  fi
fi
# VICTORY_UM_LAYER_DISABLE=1: without NVIDIA's layer (unified memory then
# falls back to copies). The layer is named in VK_INSTANCE_LAYERS, and the
# loader keeps a layer named there whatever its disable_environment says.
if [ "${VICTORY_UM_LAYER_DISABLE:-0}" = 1 ] && [ -n "${VK_INSTANCE_LAYERS:-}" ]; then
  VK_INSTANCE_LAYERS=$(echo "$VK_INSTANCE_LAYERS" | tr ':' '\n' | grep -v '^VK_LAYER_VICTORY_unified_memory$' | paste -sd:)
  if [ -n "$VK_INSTANCE_LAYERS" ]; then export VK_INSTANCE_LAYERS; else unset VK_INSTANCE_LAYERS; fi
fi
if [ "${VICTORY_NATIVE_COMPUTE:-}" = 1 ] && [ -z "${VICTORY_NATIVE_COMPUTE_ONLY:-}" ]; then
  export VICTORY_NATIVE_COMPUTE_ONLY=$(win "$root/config/native-compute.txt")
fi
# One game (or warm) at a time: two hold the card's memory and its processor
# window (BAR1) together, and on NVIDIA that ran the driver out of mapping
# space and hung the whole machine.
if pgrep -f 'victory\.exe (run|warm)' >/dev/null; then
  echo "not started: VIctory is running already ($(pgrep -f 'victory\.exe (run|warm)' | head -3 | tr '\n' ' '))"
  exit 1
fi
avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
kept=$(sudo -n cat /sys/kernel/debug/ttm/page_pool 2>/dev/null | awk '/^total/{for(i=1;i<NF;i++) if($(i+1)=="of"){print int($i/256); exit}}')
avail=$((avail+${kept:-0}))
cap=$((avail - (${KEEP_FREE:-8192})))
if (( cap < 2048 )); then
  if [ "$mode" != play ]; then echo "not enough free memory: $avail MiB available"; exit 1; fi
  cap=2048
fi
log=
if [ ! -f /proc/self/fd/1 ] || { [ "$mode" = play ] && [ -n "${AUTO_ENTER:-}" ] && [ "$AUTO_ENTER" != 0 ]; }; then
  log=$state/run/$mode-$(date +%Y%m%d-%H%M%S).log
  ln -sfn "$log" "$state/run/last.log"
  exec > >(tee "$log") 2>&1
fi
echo "Runtime: ${PROTON_DIR:-$WINE_BIN} | Binary: $exe"
# What the machine lacks, in short (run.sh doctor: everything); it does not
# stop the run.
if [ "$mode" = play ]; then
  "$root/tools/doctor.sh" --brief "$@" | sed 's/^/doctor: /'
  [ "${PIPESTATUS[0]}" = 0 ] || echo "doctor: something above FAILs; run.sh doctor tells more"
fi
# AUTO_ENTER=1: Enter at the game's account picker, pressed through the
# stand-in pad (VICTORY_KEYS: no focus, no X11 needed) at times past it, and no
# more once the world draws (VICTORY_KEYS_WORLD_DRAWS: 1,000 draws a frame or
# more; the picker, menus and loading screens draw a few hundred at most).
# Reported to work where key events sent to the window did not.
# AUTO_ENTER=xtest: as before, once its menu has stayed open a few seconds by
# its log (tools/press.py, X11; the keyboard goes back to the window that had it).
if [ "$mode" = play ] && [ "${AUTO_ENTER:-0}" = 1 ]; then
  export VICTORY_KEYS=${VICTORY_KEYS:-25:Enter,30:Enter,35:Enter,45:Enter,60:Enter,75:Enter,90:Enter}
  export VICTORY_KEYS_WORLD=${VICTORY_KEYS_WORLD:-100000:Enter}
  export VICTORY_KEYS_WORLD_DRAWS=${VICTORY_KEYS_WORLD_DRAWS:-1000:1000000}
elif [ "$mode" = play ] && [ "${AUTO_ENTER:-0}" = xtest ]; then
  (python3 "$root/tools/press.py" --log "$log" --wait 7200 --settle "${AUTO_ENTER_AFTER:-3}" Return >/dev/null 2>&1 &)
fi
cd "$root"
case "$mode" in
  shaders) args=(shaders "$(win "$GAME/shaders.rpf")");;
  warm) args=(warm --used); if [ "${WARM_AGAIN:-0}" = 1 ]; then args+=(--again); fi
    if [ -n "${WARM_LIMIT:-}" ]; then args+=(--limit "$WARM_LIMIT"); fi
    if [ -n "${WARM_JOBS:-}" ]; then args+=(--jobs "$WARM_JOBS"); fi;;
  play) args=(run "$(win "$GAME/game_scarlett_master.exe")" --execute --console "${CONSOLE:-series-x}");;
  replay) read -r -a extra <<< "${REPLAY_ARGS:-}"; args=(replay "$(win "$REPLAY_DIR")" "${extra[@]}");;
esac
exec systemd-run --user --scope --collect -q --unit "um-$mode-$$" -p "MemoryMax=${cap}M" -p MemorySwapMax=2G -- \
  unshare -rnm --propagation private "$root/tools/play-wine.sh" "$exe" "${args[@]}"
