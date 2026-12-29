#!/usr/bin/env bash
# Foreground virtual desktop for a logged-in user. Do not change the
# physical desktop's display configuration, session bus or approval policy.
set -euo pipefail
umask 077
export PATH=/usr/bin:/bin

die() { printf 'airhand-headless: %s\n' "$*" >&2; exit 1; }
usage() {
  echo 'Usage: airhand-headless [--check] {x11|wayland} [WIDTHxHEIGHT]'
  echo 'Default: 1920x1080. --check tests the display only, without starting Airhand.'
}
check=false
if [[ ${1:-} == --check ]]; then check=true; shift; fi
case ${1:-} in
  -h|--help) usage; exit 0 ;;
  x11|wayland) backend=$1 ;;
  *) usage >&2; exit 2 ;;
esac
(( $# <= 2 )) || { usage >&2; exit 2; }
size=${2-1920x1080}
[[ $size =~ ^([1-9][0-9]{2,3})x([1-9][0-9]{2,3})$ ]] || die 'Expected WIDTHxHEIGHT'
width=${BASH_REMATCH[1]}
height=${BASH_REMATCH[2]}
(( width >= 800 && width <= 4096 && height >= 600 && height <= 4096 )) ||
  die 'Width must be 800–4096 and height 600–4096'
(( UID != 0 && UID == EUID )) || die 'Use a regular user login, not root'
if ! $check; then
  [[ -t 0 && -t 1 && -x /usr/bin/airhand ]] ||
    die 'Use an interactive login terminal and install the Airhand package first'
fi
deps=(dbus-daemon)
if [[ $backend == x11 ]]; then
  deps+=(Xvfb xauth mcookie xdpyinfo openbox xterm)
else
  deps+=(sway swaymsg foot jq)
fi
for cmd in "${deps[@]}"; do
  command -v "$cmd" >/dev/null || die "Missing dependency: $cmd"
done

dir=$(mktemp -d /tmp/airhand-headless.XXXXXXXX)
children=()
# shellcheck disable=SC2317
stop() {
  (( $# )) || return 0
  kill -TERM "$@" 2>/dev/null || true
  for _ in {1..30}; do
    kill -0 "$@" 2>/dev/null || break
    sleep 0.1
  done
  kill -KILL "$@" 2>/dev/null || true
  wait "$@" 2>/dev/null || true
}
# shellcheck disable=SC2317
cleanup() {
  trap - EXIT
  trap '' INT TERM HUP
  if (( ${#children[@]} )); then
    # Stop clients before destroying their display.
    stop "${children[@]:1}"
    stop "${children[0]}"
  fi
  rm -rf --one-file-system -- "$dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# Retain account storage, not the caller's display, D-Bus, SSH or
# compositor sockets. All children see the same private runtime directory.
session=(env -i "PATH=$PATH" "HOME=$HOME" "USER=$(id -un)" "LOGNAME=$(id -un)"
  "SHELL=${SHELL:-/bin/bash}" "LANG=${LANG:-C.UTF-8}" "XDG_RUNTIME_DIR=$dir"
  "XDG_SESSION_TYPE=$backend" "DBUS_SESSION_BUS_ADDRESS=unix:path=$dir/bus")
for var in XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME XDG_CACHE_HOME LC_ALL LC_CTYPE; do
  if [[ -v $var ]]; then session+=("$var=${!var}"); fi
done
spawn() {
  "${session[@]}" "$@" </dev/null &
  children+=("$!")
}

if [[ $backend == x11 ]]; then
  auth=$dir/Xauthority
  touch "$auth"
  cookie=$(mcookie)
  # The server needs the cookie before choosing its free display number.
  printf 'add :0 MIT-MAGIC-COOKIE-1 %s\n' "$cookie" | "${session[@]}" xauth -q -f "$auth"
  spawn Xvfb -displayfd 3 -screen 0 "${size}x24" -nolisten tcp \
    -noreset -auth "$auth" 3>"$dir/display"
  for _ in {1..100}; do
    [[ -s $dir/display ]] && break
    kill -0 "${children[0]}" 2>/dev/null || die 'Xvfb failed to start'
    sleep 0.1
  done
  if ! read -r n <"$dir/display" || [[ ! $n =~ ^[0-9]+$ ]]; then
    die 'Missing Xvfb display number'
  fi
  printf 'add :%s MIT-MAGIC-COOKIE-1 %s\n' "$n" "$cookie" | "${session[@]}" xauth -q -f "$auth"
  unset cookie
  session+=("DISPLAY=:$n" "XAUTHORITY=$auth" XDG_CURRENT_DESKTOP=AirhandVirtual:Openbox)
  "${session[@]}" xdpyinfo >/dev/null || die 'Cannot access authenticated Xvfb'
  if "${session[@]}" XAUTHORITY=/dev/null xdpyinfo >/dev/null 2>&1; then
    die 'Xvfb accepted an unauthenticated connection'
  fi
else
  printf 'xwayland disable\noutput HEADLESS-1 mode --custom %s\nbindsym Mod4+Return exec foot\n' \
    "$size" >"$dir/sway.conf"
  spawn env WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=1 WLR_RENDERER=pixman \
    sway -c "$dir/sway.conf"
  ready=false
  for _ in {1..100}; do
    kill -0 "${children[0]}" 2>/dev/null || die 'Sway failed to start'
    for ipc in "$dir"/sway-ipc.*.sock; do
      [[ -S $ipc ]] || continue
      for wl in "$dir"/wayland-*; do
        [[ -S $wl ]] || continue
        if "${session[@]}" swaymsg -s "$ipc" -r -t get_outputs 2>/dev/null |
          jq -e --argjson w "$width" --argjson h "$height" \
            'length == 1 and .[0].active and .[0].name == "HEADLESS-1"
             and .[0].rect.width == $w and .[0].rect.height == $h' >/dev/null; then
          ready=true
          break 3
        fi
      done
    done
    sleep 0.1
  done
  $ready || die 'Missing or incorrectly sized Sway virtual output'
  session+=("WAYLAND_DISPLAY=${wl##*/}" "SWAYSOCK=$ipc" XDG_CURRENT_DESKTOP=AirhandVirtual:sway)
fi

echo "Private $backend display ready ($size)."
if $check; then exit 0; fi
spawn dbus-daemon --session --nofork --address="unix:path=$dir/bus"
for _ in {1..50}; do
  [[ -S $dir/bus ]] && break
  sleep 0.1
done
[[ -S $dir/bus ]] || die 'Private D-Bus failed to start'
if [[ $backend == x11 ]]; then
  spawn openbox --config-file /etc/xdg/openbox/rc.xml
  spawn xterm -title 'Airhand virtual desktop'
else
  spawn foot --log-level=error --override=workers=2 --title='Airhand virtual desktop'
  echo 'Sway: use allow-wlr in the host console for this session. No XWayland clipboard.'
fi
terminal=${children[-1]}
echo 'Sharing uses your existing settings and pairings. Type quit to stop the entire desktop.'
"${session[@]}" /usr/bin/airhand --serve <&0 &
host=$!
children+=("$host")
status=0
wait -n -p finished "${children[@]}" || status=$?
if [[ ${finished:-} == "$terminal" ]]; then
  # Closing the initial terminal is not a request to close the session.
  unset 'children[-2]'
  status=0
  wait -n -p finished "${children[@]}" || status=$?
fi
[[ ${finished:-} == "$host" ]] || die 'A virtual desktop component exited'
exit "$status"
