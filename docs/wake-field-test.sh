#!/bin/sh
# Plain sh (BusyBox ash on Sailfish): POSIX syntax plus `local`, which ash,
# dash and bash all support. No bash-only syntax.
# ElectricEel Bluetooth wake field test. Run as root (devel-su) on the phone.
#
#   wake-field-test.sh start    preflight checks, then record in the background
#   wake-field-test.sh start cd ElectricEel closed: the recorder itself keeps an
#                               Adapter1.ConnectDevice to the car pending
#                               (needs bluetoothd -E), re-issued with no gaps
#   wake-field-test.sh status   GO/NO-GO check and a summary so far
#   wake-field-test.sh stop     stop recording, ask for your notes, pack results
#
# Records, with wall-clock times: every suspend/resume (detected as a gap in a
# 1-second loop), which interrupts and wakeup sources fired across each resume,
# Bluetooth interrupt/wakeup-source counters, MCE display/suspend signals, the
# system journal, kernel log, HCI traffic (if btmon exists), ElectricEel's
# "Let the phone sleep" setting and whether the app is running. It takes no
# wakelock and does not keep the phone awake.
#
# See wake-field-test.md for the walk protocol.

set -u
SELF=$(readlink -f "$0")
STATE=/run/eel-wake-test
UHOME=$(getent passwd 100000 2>/dev/null | cut -d: -f6)
[ -n "$UHOME" ] || UHOME=/home/defaultuser
OUTROOT="$UHOME/Documents/ElectricEel-waketest"
BTRE='bt|bgf|blue|wcn|conn'   # also matches MCE's mce_bluez_wait
MAX_RUN_S=$((3 * 3600))
# The car's Bluetooth address, for `start cd` only: CAR=AA:BB:CC:DD:EE:FF
CAR=${CAR:-}
MODE=app

die() { echo "ERROR: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run as root: devel-su, then run this script again"

ts() { date '+%H:%M:%S'; }

# coreutils timeout is not installed on every Sailfish image
tmo() { if command -v timeout >/dev/null; then timeout "$@"; else shift; "$@"; fi; }

CONFIG=""
find_config() {
    [ -n "$CONFIG" ] && [ -f "$CONFIG" ] && { echo "$CONFIG"; return; }
    find "$UHOME/.config" "$UHOME/.local/share" -path '*electric*' -name config.json 2>/dev/null | head -n 1
}

# "Let the phone sleep while the car is away": phone_may_sleep in config.json
# (true/false); builds before 0.4.0-10 wrote cpu_keepalive "never" instead.
phone_may_sleep() {
    [ -n "$CONFIG" ] && [ -f "$CONFIG" ] || CONFIG=$(find_config)
    local f=$CONFIG
    [ -n "$f" ] || { echo "config-not-found"; return; }
    local v; v=$(grep -o '"phone_may_sleep" *: *[a-z]*' "$f" | sed 's/.*: *//')
    [ -n "$v" ] || { grep -q '"cpu_keepalive" *: *"never"' "$f" && v=true; }
    echo "${v:-false}"
}

app_running() { pgrep -f harbour-electric-eel >/dev/null && echo yes || echo no; }

# MCE setting /system/osso/dsm/display/autosuspend_policy (mce modules/display.h):
# 0 disabled, 1 enabled, 2 early-only, 3 disable-on-charger
suspend_policy() {
    local v
    v=$(dbus-send --system --print-reply --dest=com.nokia.mce /com/nokia/mce/request \
        com.nokia.mce.request.get_config objpath:/system/osso/dsm/display/autosuspend_policy 2>/dev/null |
        awk '/int32/ { print $NF; exit }')
    case "$v" in
        0) echo disabled ;; 1) echo enabled ;; 2) echo early-only ;; 3) echo disable-on-charger ;;
        *) echo "unknown($v)" ;;
    esac
}

battery_status() {
    local d
    for d in /sys/class/power_supply/*; do
        [ "$(cat "$d/type" 2>/dev/null)" = Battery ] && { cat "$d/status"; return; }
    done
    echo unknown
}

find_adapter() {
    tmo 5 dbus-send --system --print-reply --dest=org.bluez / \
        org.freedesktop.DBus.ObjectManager.GetManagedObjects 2>/dev/null |
        grep -o 'object path "/org/bluez/hci[0-9]*"' | head -n 1 | cut -d'"' -f2
}

car_connected() {  # adapter -> yes/no
    local p="$1/dev_$(echo "$CAR" | tr : _)"
    tmo 5 dbus-send --system --print-reply --dest=org.bluez "$p" \
        org.freedesktop.DBus.Properties.Get string:org.bluez.Device1 string:Connected 2>/dev/null |
        awk '/boolean/ { print ($NF == "true") ? "yes" : "no"; f=1 } END { if (!f) print "no" }'
}

# Keep one Adapter1.ConnectDevice to the car pending at all times. While the
# link is up, poll it; when it drops or a request ends, issue the next one at
# once. Only an immediate failure waits a little, so it cannot spin.
cdloop() {
    local D=$1 L=$1/connectdevice.log hci n=0 t0 t1 out
    hci=$(find_adapter); hci=${hci:-/org/bluez/hci0}
    echo "$(ts) cdloop start adapter=$hci car=$CAR" >> "$L"
    while :; do
        if [ "$(car_connected "$hci")" = yes ]; then
            echo "$(ts) link up; waiting for it to drop" >> "$L"
            while [ "$(car_connected "$hci")" = yes ]; do sleep 2; done
            echo "$(ts) link down" >> "$L"
        fi
        n=$((n + 1)); t0=$(date +%s)
        echo "$(ts) request $n: ConnectDevice pending (suspends=$(suspend_success))" >> "$L"
        out=$(gdbus call --system --timeout 3600 --dest org.bluez --object-path "$hci" \
            --method org.bluez.Adapter1.ConnectDevice \
            "{'Address': <'$CAR'>, 'AddressType': <'public'>}" 2>&1 | tr '\n' ' ')
        t1=$(date +%s)
        echo "$(ts) request $n ended after $((t1 - t0))s wall (suspends=$(suspend_success)): $out" >> "$L"
        echo "EEL-WAKE-TEST connectdevice request $n ended: $out" 2>/dev/null > /dev/kmsg
        [ $((t1 - t0)) -lt 3 ] && sleep 5
    done
}

suspend_success() { cat /sys/power/suspend_stats/success 2>/dev/null || echo '?'; }

# "irq<TAB>total<TAB>description" for every line of /proc/interrupts
snap_int() {
    awk 'NR>1 { id=$1; sub(":","",id); n=0; i=2
               while (i<=NF && $i ~ /^[0-9]+$/) { n+=$i; i++ }
               d=""; for (; i<=NF; i++) d=d " " $i
               printf "%s\t%s\t%s\n", id, n, d }' /proc/interrupts
}

# "name/wakeupN<TAB>event_count<TAB>wakeup_count" for every wakeup source
# (names are not unique, so the sysfs directory is part of the key)
snap_ws() {
    if ls /sys/class/wakeup/*/name >/dev/null 2>&1; then
        grep -r . /sys/class/wakeup/*/name /sys/class/wakeup/*/event_count \
                   /sys/class/wakeup/*/wakeup_count 2>/dev/null |
        awk -F: '{ n=split($1,p,"/"); dir=p[n-1]; key=p[n]; v=substr($0, length($1)+2)
                   val[dir,key]=v; dirs[dir]=1 }
                 END { for (d in dirs) printf "%s/%s\t%s\t%s\n", val[d,"name"], d, val[d,"event_count"], val[d,"wakeup_count"] }' |
        sort
    elif [ -r /sys/kernel/debug/wakeup_sources ]; then
        awk -F'\t+' 'NR>1 { printf "%s\t%s\t%s\n", $1, $3, $4 }' /sys/kernel/debug/wakeup_sources | sort
    fi
}

diff_int() {  # prev cur -> changed lines
    awk -F'\t' 'NR==FNR { p[$1]=$2; next }
                ($1 in p) && $2 != p[$1] { printf "  irq %-6s +%-6d %s\n", $1, $2-p[$1], $3 }' "$1" "$2"
}

diff_ws() {
    awk -F'\t' 'NR==FNR { e[$1]=$2; w[$1]=$3; next }
                ($1 in e) && ($2 != e[$1] || $3 != w[$1]) {
                    printf "  wakeup-source %-28s events +%d  wakeups +%d\n", $1, $2-e[$1], $3-w[$1] }' "$1" "$2"
}

preflight() {
    local ok=1
    echo "== Preflight $(date)"
    echo "-- device"
    grep -h -E '^(NAME|VERSION_ID)=' /etc/os-release 2>/dev/null
    cat /etc/hw-release 2>/dev/null | grep -E '^(NAME|MODEL)='
    uname -r
    echo "-- checks"
    local pol; pol=$(suspend_policy)
    echo "MCE suspend policy: $pol"
    case "$pol" in
        enabled|disable-on-charger) echo "  OK   the phone is allowed to fully suspend" ;;
        *) echo "  FAIL must be 'enabled'. As root: dbus-send --system --type=method_call --dest=com.nokia.mce /com/nokia/mce/request com.nokia.mce.request.set_config objpath:/system/osso/dsm/display/autosuspend_policy variant:int32:1"; ok=0 ;;
    esac
    local f bat; bat=$(battery_status)
    for f in /sys/class/power_supply/*/online; do
        [ -r "$f" ] && echo "power supply $(basename "$(dirname "$f")") online=$(cat "$f")"
    done
    echo "Battery status: $bat"
    if [ "$bat" = Discharging ]; then echo "  OK   running on battery"
    else echo "  FAIL unplug the charger/USB cable (battery must say Discharging)"; ok=0; fi
    echo "ElectricEel running: $(app_running)"
    local hci
    hci=$(find_adapter)
    echo "Bluetooth adapter: ${hci:-not found}"
    if [ "$MODE" = cd ]; then
        [ "$(app_running)" = no ] || { echo "  FAIL close ElectricEel (swipe it away) for this test"; ok=0; }
        command -v gdbus >/dev/null || { echo "  FAIL gdbus missing"; ok=0; }
        if tmo 5 dbus-send --system --print-reply --dest=org.bluez "${hci:-/org/bluez/hci0}" \
            org.freedesktop.DBus.Introspectable.Introspect 2>/dev/null | grep -q ConnectDevice; then
            echo "  OK   Adapter1.ConnectDevice available (bluetoothd -E)"
        else echo "  FAIL Adapter1.ConnectDevice missing: bluetoothd is not running with -E"; ok=0; fi
    else
        [ "$(app_running)" = yes ] || { echo "  FAIL open ElectricEel first"; ok=0; }
        echo "Let the phone sleep: $(phone_may_sleep)  (config: $(find_config))"
        [ "$(phone_may_sleep)" = true ] || { echo "  FAIL turn on ElectricEel -> Settings -> Let the phone sleep while the car is away"; ok=0; }
    fi
    echo "Bluetooth adapter powered: $(tmo 5 dbus-send --system --print-reply --dest=org.bluez "${hci:-/org/bluez/hci0}" \
        org.freedesktop.DBus.Properties.Get string:org.bluez.Adapter1 string:Powered 2>/dev/null |
        awk '/boolean/ { print $NF }')"
    echo "Connected Bluetooth devices (a watch or headset adds noise: disconnect it if you can):"
    tmo 5 dbus-send --system --print-reply --dest=org.bluez / \
        org.freedesktop.DBus.ObjectManager.GetManagedObjects 2>/dev/null |
    awk 'index($0, "object path \"/org/bluez/hci") { dev = ($0 ~ /dev_/) ? $NF : "" }
         index($0, "string \"Connected\"") { getline; if ($NF == "true" && dev != "") print "  " dev }' | sort -u
    echo "Active userspace wakelocks now: $(cat /sys/power/wake_lock 2>/dev/null)"
    echo "-- tools"
    for f in btmon dbus-monitor journalctl; do
        command -v $f >/dev/null && echo "  $f: yes" || echo "  $f: MISSING"
    done
    command -v btmon >/dev/null ||
        echo "  (optional: 'pkcon install bluez5-tools' adds btmon, which records when the car's messages reach the phone)"
    echo "-- Bluetooth-looking interrupts"
    snap_int | grep -i -E "$BTRE" || echo "  none matched"
    echo "-- Bluetooth-looking wakeup sources"
    snap_ws | grep -i -E "$BTRE" || echo "  none matched"
    if mount | grep -q debugfs || mount -t debugfs none /sys/kernel/debug 2>/dev/null; then
        if [ -d /sys/kernel/debug/irq/irqs ]; then
            echo "-- wake-enabled state of Bluetooth interrupts (debugfs)"
            local id
            for id in $(snap_int | grep -i -E "$BTRE" | cut -f1); do
                [ -r /sys/kernel/debug/irq/irqs/$id ] || continue
                echo "irq $id:"; grep -i -E 'wake|istate|dstate|IRQD_WAKEUP' /sys/kernel/debug/irq/irqs/$id | sed 's/^/  /'
            done
        fi
    fi
    echo "== Preflight result: $([ $ok = 1 ] && echo PASS || echo FAIL)"
    [ $ok = 1 ]
}

sampler() {
    local D=$1 L=$1/timeline.log W=$1/work start now prev gap last_beat
    mkdir -p "$W"
    CONFIG=$(find_config)
    start=$(date +%s); prev=$start; last_beat=$start
    local mode app susp pol
    mode=$(phone_may_sleep); app=$(app_running); susp=$(suspend_success); pol=$(suspend_policy)
    snap_int > "$W/int.prev"; snap_ws > "$W/ws.prev"
    echo "$(ts) START keepawake=$mode app=$app suspends=$susp policy=$pol" >> "$L"
    while :; do
        sleep 1
        now=$(date +%s)
        snap_int > "$W/int.cur"; snap_ws > "$W/ws.cur"
        gap=$((now - prev))
        if [ $gap -ge 4 ]; then
            {
                echo "$(ts) RESUME after ${gap}s asleep/frozen; suspends=$(suspend_success) pm_wakeup_irq=$(cat /sys/power/pm_wakeup_irq 2>/dev/null || echo '?') last_failed_dev=$(cat /sys/power/suspend_stats/last_failed_dev 2>/dev/null)"
                echo "  changed across the sleep (whatever woke the phone is in here):"
                diff_int "$W/int.prev" "$W/int.cur"
                diff_ws "$W/ws.prev" "$W/ws.cur"
                echo "  userspace wakelocks now: $(cat /sys/power/wake_lock 2>/dev/null)"
            } >> "$L"
            echo "EEL-WAKE-TEST resume mark $(date '+%F %T') gap=${gap}s" 2>/dev/null > /dev/kmsg
        else
            {
                diff_int "$W/int.prev" "$W/int.cur" | grep -i -E "$BTRE" | sed "s/^/$(ts) BT/"
                diff_ws "$W/ws.prev" "$W/ws.cur" | grep -i -E "$BTRE" | sed "s/^/$(ts) BT/"
            } >> "$L"
        fi
        local s; s=$(suspend_success)
        [ "$s" != "$susp" ] && [ $gap -lt 4 ] && echo "$(ts) suspend count $susp -> $s (short suspend, under 4 s)" >> "$L"
        susp=$s
        local m a p
        m=$(phone_may_sleep); a=$(app_running)
        [ "$m" != "$mode" ] && echo "$(ts) SETTING phone_may_sleep: $mode -> $m" >> "$L"; mode=$m
        [ "$a" != "$app" ] && echo "$(ts) APP running: $app -> $a" >> "$L"; app=$a
        if [ $((now - last_beat)) -ge 60 ]; then
            p=$(suspend_policy)
            [ "$p" != "$pol" ] && echo "$(ts) MCE suspend policy: $pol -> $p" >> "$L"; pol=$p
            echo "$(ts) alive" >> "$L"; last_beat=$now
        fi
        mv "$W/int.cur" "$W/int.prev"; mv "$W/ws.cur" "$W/ws.prev"
        prev=$now
        if [ $((now - start)) -ge $MAX_RUN_S ]; then
            echo "$(ts) auto-stop after 3 hours" >> "$L"
            sh "$SELF" stop --auto
            exit 0
        fi
    done
}

start_bg() {  # name, command...: start detached in its own session
    local name=$1; shift
    setsid "$@" > /dev/null 2>&1 < /dev/null &
    echo $! > "$STATE/$name.pid"
}

cmd_start() {
    [ -e "$STATE/dir" ] && die "a test is already running ($(cat "$STATE/dir")); run: $SELF stop"
    local D; D="$OUTROOT/$(date +%Y%m%d-%H%M%S)"
    mkdir -p "$D" "$STATE" || die "cannot create $D"
    preflight > "$D/preflight.txt" 2>&1
    local rc=$?
    cat "$D/preflight.txt"
    if [ $rc != 0 ]; then
        echo
        echo "Fix the FAIL lines above and run start again. Nothing is recording."
        rm -rf "$D" "$STATE"; exit 1
    fi
    echo "$D" > "$STATE/dir"
    date +%s > "$STATE/start"
    suspend_success > "$STATE/susp0"
    cat /proc/interrupts > "$D/interrupts.start"
    snap_ws > "$D/wakeup-sources.start"
    cat /sys/kernel/debug/wakeup_sources > "$D/debug-wakeup-sources.start" 2>/dev/null
    start_bg sampler sh "$SELF" __sampler "$D"
    start_bg journal sh -c "exec journalctl -f -n 0 -o short-precise > '$D/journal.log'"
    start_bg kmsg sh -c "exec cat /dev/kmsg > '$D/kmsg.log'"
    command -v dbus-monitor >/dev/null &&
        start_bg mce sh -c "dbus-monitor --system \"type='signal',sender='com.nokia.mce'\" | while IFS= read -r l; do echo \"\$(date '+%H:%M:%S') \$l\"; done > '$D/mce-signals.log'"
    command -v btmon >/dev/null && start_bg btmon btmon -w "$D/hci.btsnoop"
    echo "$MODE" > "$STATE/mode"
    [ "$MODE" = cd ] && start_bg cdloop sh "$SELF" __cdloop "$D"
    sleep 2
    echo
    echo "Recording to $D"
    echo "Now: lock the screen (power button) and leave the phone untouched for 5 minutes."
    echo "Then run: $SELF status"
}

cmd_status() {
    [ -e "$STATE/dir" ] || die "no test running"
    local D; D=$(cat "$STATE/dir")
    local resumes; resumes=$(grep -c ' RESUME ' "$D/timeline.log" 2>/dev/null)
    local s0 s1; s0=$(cat "$STATE/susp0"); s1=$(suspend_success)
    echo "Running for $(( ($(date +%s) - $(cat "$STATE/start")) / 60 )) min, recording to $D"
    echo "Kernel suspends since start: $s0 -> $s1"
    echo "Resumes seen by the recorder: $resumes"
    echo "phone_may_sleep: $(phone_may_sleep)   ElectricEel running: $(app_running)   MCE suspend policy: $(suspend_policy)"
    local pid alive=0 dead=""
    for pid in "$STATE"/*.pid; do
        kill -0 "$(cat "$pid")" 2>/dev/null && alive=$((alive+1)) || dead="$dead $(basename "$pid" .pid)"
    done
    echo "Recorder processes running: $alive${dead:+ (stopped:$dead)}"
    echo
    if [ "${resumes:-0}" -ge 1 ] && case "$dead" in *sampler*) false;; *) true;; esac; then
        echo "GO: the phone suspends and the recorder survives it. Go to the car."
    else
        echo "NO-GO: the phone did not suspend (or the recorder stopped). Do not go to the car."
        echo "Run: $SELF stop   and send the results file."
    fi
    echo
    if [ "$(cat "$STATE/mode" 2>/dev/null)" = cd ]; then
        echo "ConnectDevice loop:"
        tail -n 6 "$D/connectdevice.log" 2>/dev/null
    else
        echo "ElectricEel pending connect (from its phone-key log):"
        grep -h -E "pending connect|passive|ConnectDevice" "$UHOME"/Documents/ElectricEel/phone-key-$(date +%F).log 2>/dev/null | tail -n 6
    fi
    echo
    echo "Last lines:"
    tail -n 8 "$D/timeline.log"
}

ask() {  # file, question
    local a
    printf '%s\n> ' "$2"
    IFS= read -r a
    printf '%s\n  %s\n' "$2" "$a" >> "$1"
}

cmd_stop() {
    [ -e "$STATE/dir" ] || die "no test running"
    local D; D=$(cat "$STATE/dir")
    local pid
    for pid in "$STATE"/*.pid; do
        [ "$(basename "$pid")" = sampler.pid ] && [ "${1:-}" = --auto ] && continue
        # every recorder runs in its own session: end the whole session
        pkill -TERM -s "$(cat "$pid")" 2>/dev/null
        kill -TERM "$(cat "$pid")" 2>/dev/null
    done
    sleep 1
    cat /proc/interrupts > "$D/interrupts.end"
    snap_ws > "$D/wakeup-sources.end"
    cat /sys/kernel/debug/wakeup_sources > "$D/debug-wakeup-sources.end" 2>/dev/null
    for f in "$UHOME"/Documents/ElectricEel/phone-key-$(date +%F).log \
             "$UHOME"/Documents/ElectricEel/phone-key-$(date -d "@$(( $(date +%s) - 86400 ))" +%F 2>/dev/null).log; do
        [ -f "$f" ] && cp "$f" "$D/"
    done
    if [ "${1:-}" != --auto ] && [ -t 0 ]; then
        local N="$D/notes.txt"
        echo; echo "Your notes (press Enter to skip a question):"
        if [ "$(cat "$STATE/mode" 2>/dev/null)" = cd ]; then
            ask "$N" "Roughly when did you reach the car, and when did you leave it?"
        else
            ask "$N" "Visit 1: did the car unlock on the first pull? (yes / no / after N pulls)"
            ask "$N" "Visit 2 (pull as soon as you arrive): did it unlock, and how fast? (instant / 1-3 s / longer / no)"
        fi
        ask "$N" "Anything unusual (car messages, app errors, you touched the phone)?"
    fi
    local T="$OUTROOT/eel-wake-test-$(basename "$D").tar.gz"
    tar -czf "$T" -C "$OUTROOT" "$(basename "$D")"
    chown -R 100000:100000 "$OUTROOT" 2>/dev/null
    rm -rf "$STATE"
    echo
    echo "Done. Send this file: $T"
    return 0
}

case "${1:-}" in
    start)
        if [ "${2:-}" = cd ]; then
            MODE=cd
            echo "$CAR" | grep -Eq '^([0-9A-F]{2}:){5}[0-9A-F]{2}$' ||
                die "start cd needs the car's address: CAR=AA:BB:CC:DD:EE:FF $0 start cd"
        fi
        cmd_start ;;
    status) cmd_status ;;
    stop) shift; cmd_stop "$@" ;;
    __sampler) sampler "$2" ;;
    __cdloop) cdloop "$2" ;;
    *) echo "usage: $SELF start [cd]|status|stop"; exit 2 ;;
esac
