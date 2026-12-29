#!/usr/bin/env bash
#
# Idle benchmark of a running Dotlore: one markdown row of CPU, RSS and thread
# figures, measured on a seeded fixture (or an already running app).
#
#   pnpm bench:idle --app <bin> --fixture <dir> [--warmup S] [--window S]
#                   [--close-window] [--record <file> --label <text>]
#   pnpm bench:idle --attach <pid> [--fixture <dir>] [--window S] ...
#   pnpm bench:idle --app <bin> --fixture <dir> --count [--count-git] ...
#
# --app launches <bin> twice under /usr/bin/time -l with
# DOTLORE_HOME=<dir>/home HOME=<dir>/user CFFIXED_USER_HOME=<dir>/user, from a
# copy of its .app (a bare binary is wrapped in one) under <dir>/bench-app
# whose bundle id is dev.dinhanhthi.dotlore.bench, ad-hoc signed, so its
# WebKit data, caches and defaults never meet an installed Dotlore's.
# Run A lives for the warm-up only;
# run B for the warm-up, the sampled window and a closing `sample` of one
# daemon period for T_blk, P_mirror and P_chain: 30 s plus the fixture's
# idle_ms_median (cycles.json), rounded up, as the next poll starts 30 s after
# a cycle ends. Without a usable idle_ms_median (--attach with no fixture) it
# samples 40 s and the `sample s` column gets a `*`. C_self comes from
# `ps -o time=` deltas during run B's window only. Each run's children
# CPU is its user+sys (which counts reaped git children) minus the app's own
# CPU read just before TERM, so the app's startup cost cancels out:
# C_all = C_self + (children_B - children_A) / (real_B - real_A).
# --attach measures a running app without launching anything, so it has no
# C_all.
#
# --count is a count run, not a CPU run: one launch of a bench-counters build
# (cargo build --release --features bench-counters,tauri/custom-protocol),
# whose stderr has `dotlore-bench: ...` lines. After the warm-up (and the
# window close) it waits for a daemon cycle to end, counts for the window,
# waits for the next cycle end, and reports cycles, status emits per cycle,
# encryption_status calls per minute, and own_data_lost and has_bundles calls
# per cycle (the own-data checks that ran, not memo hits). --count-git (implies --count) also puts
# a git shim first on the app's PATH, in $TMPDIR/dotlore-bench/gitcount: it
# answers --exec-path with its own directory (the engine runs
# <exec-path>/git), logs every other argv and execs the real git; the row
# then has git spawns per daemon cycle (one idle poll).
#
# The fixture comes from `idle_bench seed` and `idle_bench cycles`
# (src-tauri/examples/idle_bench.rs); this script never seeds one.
#
# Developer script: the "no shell, ever" invariant is about the engine, not
# this.
set -euo pipefail

# Built on macOS tools (`sample`, `/usr/bin/time -l`, .app bundles).
if [ "$(uname -s)" != "Darwin" ]; then
	echo "error: scripts/bench-idle.sh runs on macOS only" >&2
	exit 1
fi

SEED_CMD="cargo run --release --manifest-path src-tauri/Cargo.toml --example idle_bench --"
STEP=5

app=""
fixture_arg=""
attach=""
warmup=120
window=300
close_window=0
count=0
count_git=0
record=""
label=""
BENCH_ID="dev.dinhanhthi.dotlore.bench"
app_path="$PATH" # the launched app's PATH; --count-git puts its shim first
run_app=""       # the isolated copy of --app that runs

die() {
	echo "error: $*" >&2
	exit 2
}

usage() {
	sed -n '3,/^# Developer script/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

need_value() {
	[ "$#" -ge 2 ] || die "$1 needs a value"
}

while [ "$#" -gt 0 ]; do
	case "$1" in
	--app)
		need_value "$@"
		app="$2"
		shift 2
		;;
	--fixture)
		need_value "$@"
		fixture_arg="$2"
		shift 2
		;;
	--attach)
		need_value "$@"
		attach="$2"
		shift 2
		;;
	--warmup)
		need_value "$@"
		warmup="$2"
		shift 2
		;;
	--window)
		need_value "$@"
		window="$2"
		shift 2
		;;
	--close-window)
		close_window=1
		shift
		;;
	--count)
		count=1
		shift
		;;
	--count-git)
		count=1
		count_git=1
		shift
		;;
	--record)
		need_value "$@"
		record="$2"
		shift 2
		;;
	--label)
		need_value "$@"
		label="$2"
		shift 2
		;;
	-h | --help)
		usage
		exit 0
		;;
	--)
		shift
		;;
	*)
		die "unknown argument: $1 (see --help)"
		;;
	esac
done

for n in "$warmup" "$window"; do
	case "$n" in
	'' | *[!0-9]*) die "--warmup and --window expect whole seconds" ;;
	esac
done
[ "$window" -ge "$STEP" ] || die "--window must be at least $STEP seconds"
if [ -n "$app" ] && [ -n "$attach" ]; then
	die "--app and --attach are exclusive"
fi
[ -n "$app" ] || [ -n "$attach" ] || die "pass --app <bin> --fixture <dir>, or --attach <pid>"
if [ -n "$record" ] && [ -z "$label" ]; then
	die "--record needs --label"
fi
if [ -n "$app" ]; then
	[ -x "$app" ] || die "$app is not an executable"
	[ -n "$fixture_arg" ] || die "--app needs --fixture <dir>"
fi
if [ "$count" -eq 1 ] && [ -z "$app" ]; then
	die "--count and --count-git need --app (a bench-counters build)"
fi
if [ -n "$attach" ]; then
	case "$attach" in
	'' | *[!0-9]*) die "--attach expects a pid" ;;
	esac
	kill -0 "$attach" 2>/dev/null || die "no process $attach"
fi

# --- fixture ---------------------------------------------------------------

seed_hint() {
	local shape=f1
	case "$(basename "$fixture_arg")" in
	F3 | f3) shape=f3 ;;
	esac
	echo "seed it first (into an empty or new folder), from the repo root:" >&2
	echo "  $SEED_CMD seed --out \"$fixture_arg\" --shape $shape --scale 1 --devices 2" >&2
	echo "  $SEED_CMD cycles --out \"$fixture_arg\" -k 10" >&2
}

json_get() {
	plutil -extract "$2" raw -o - "$1" 2>/dev/null
}

# One daemon period in whole seconds: 30 s poll plus idle_ms_median from
# <dir>/cycles.json, rounded up. Prints nothing when the value is missing or
# not a number.
daemon_period() {
	local ms
	ms="$(json_get "$1/cycles.json" idle_ms_median)" || return 0
	[[ "$ms" =~ ^[0-9]+(\.[0-9]+)?$ ]] || return 0
	awk -v ms="$ms" 'BEGIN { s = ms / 1000; c = int(s); if (c < s) c++; print 30 + c }'
}

fixture=""
shape="-"
scale="-"
devices="-"
tracked="-"
receive_only=0
sample_s=40
sample_col="40*"
if [ -n "$fixture_arg" ]; then
	if [ ! -f "$fixture_arg/fixture.json" ]; then
		echo "error: $fixture_arg/fixture.json is missing" >&2
		seed_hint
		exit 1
	fi
	# Canonical, as the seeder stored the root paths: a /var/... HOME would
	# make the app misread the fake ~/.claude root.
	fixture="$(cd -P "$fixture_arg" && pwd -P)"
	if [ ! -f "$fixture/cycles.json" ]; then
		echo "error: $fixture/cycles.json is missing; run:" >&2
		echo "  $SEED_CMD cycles --out \"$fixture_arg\" -k 10" >&2
		exit 1
	fi
	shape="$(json_get "$fixture/fixture.json" shape)" || die "fixture.json has no shape"
	scale="$(json_get "$fixture/fixture.json" scale)" || die "fixture.json has no scale"
	devices="$(json_get "$fixture/fixture.json" devices)" || die "fixture.json has no devices"
	c_scale="$(json_get "$fixture/cycles.json" scale)" || die "cycles.json has no scale"
	c_devices="$(json_get "$fixture/cycles.json" devices)" || die "cycles.json has no devices"
	tracked="$(json_get "$fixture/cycles.json" tracked_total)" || die "cycles.json has no tracked_total"
	if [ "$scale" != "$c_scale" ]; then
		echo "error: cycles.json scale $c_scale differs from fixture.json scale $scale; re-run cycles" >&2
		exit 1
	fi
	if [ "$devices" != 2 ] || [ "$c_devices" != 2 ]; then
		echo "error: devices must be 2 (fixture.json $devices, cycles.json $c_devices); re-seed" >&2
		seed_hint
		exit 1
	fi
	if [ "$(json_get "$fixture/fixture.json" receive_only || true)" = true ]; then
		receive_only=1
		shape="$shape-ro"
	fi
	period="$(daemon_period "$fixture")"
	if [ -n "$period" ]; then
		sample_s="$period"
		sample_col="$period"
	else
		echo "warning: cycles.json has no numeric idle_ms_median; sampling ${sample_s}s" >&2
	fi
fi

# --- processes and cleanup -------------------------------------------------

tmp="$(mktemp -d "${TMPDIR:-/tmp}/bench-idle.XXXXXX")"
launched=""  # app pids this script started
time_pids="" # their /usr/bin/time parents
helpers=""   # sample / osascript

alive() {
	kill -0 "$1" 2>/dev/null
}

# Bounded wait for a pid this shell did not necessarily start.
wait_gone() {
	local pid="$1" secs="$2" i=0
	while alive "$pid" && [ "$i" -lt $((secs * 10)) ]; do
		sleep 0.1
		i=$((i + 1))
	done
	! alive "$pid"
}

# git children the app left behind keep running after it ends.
fixture_procs() {
	[ -n "$fixture" ] || return 0
	pgrep -f "$fixture/home" || true
}

settle_children() {
	local i=0 left
	while [ "$i" -lt 30 ]; do
		left="$(fixture_procs)"
		[ -n "$left" ] || return 0
		sleep 1
		i=$((i + 1))
	done
	left="$(fixture_procs)"
	if [ -n "$left" ]; then
		echo "warning: ending leftover fixture processes:" $left >&2
		kill -TERM $left 2>/dev/null || true
	fi
}

cleanup() {
	local pid
	trap - EXIT INT TERM
	for pid in $helpers; do
		alive "$pid" && kill -TERM "$pid" 2>/dev/null
	done
	for pid in $launched; do
		if alive "$pid"; then
			kill -TERM "$pid" 2>/dev/null || true
			wait_gone "$pid" 10 || kill -KILL "$pid" 2>/dev/null || true
		fi
	done
	for pid in $time_pids; do
		wait_gone "$pid" 10 || kill -KILL "$pid" 2>/dev/null || true
	done
	[ -z "$launched" ] || settle_children
	[ -z "$fixture" ] || rm -rf "$fixture/bench-app"
	# CFFIXED_USER_HOME moves WebKit data and caches into the fixture, but
	# cfprefsd still writes the bench id's (empty) defaults to the real home.
	if [ -n "$run_app" ]; then
		defaults delete "$BENCH_ID" >/dev/null 2>&1 || true
		rm -f "$HOME/Library/Preferences/$BENCH_ID.plist"
	fi
	[ "$count_git" -eq 0 ] || rm -rf "${TMPDIR:-/tmp}"/dotlore-bench/gitcount
	rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# The copy of --app that runs: its .app (or a bare binary wrapped in one)
# under <fixture>/bench-app with the bench bundle id, ad-hoc signed. An
# installed Dotlore keeps its own WebKit data, caches and defaults, which are
# keyed by bundle id. Sets run_app.
isolate_app() {
	local dir exe bundle="$fixture/bench-app/Dotlore.app"
	dir="$(cd -P "$(dirname "$app")" && pwd -P)"
	exe="$(basename "$app")"
	rm -rf "$fixture/bench-app"
	mkdir -p "$fixture/bench-app"
	case "$dir" in
	*.app/Contents/MacOS)
		ditto "${dir%/Contents/MacOS}" "$bundle"
		;;
	*)
		mkdir -p "$bundle/Contents/MacOS"
		cp "$app" "$bundle/Contents/MacOS/$exe"
		cat >"$bundle/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>Dotlore</string>
	<key>CFBundleExecutable</key>
	<string>$exe</string>
	<key>CFBundleIdentifier</key>
	<string>$BENCH_ID</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
</dict>
</plist>
EOF
		;;
	esac
	plutil -replace CFBundleIdentifier -string "$BENCH_ID" "$bundle/Contents/Info.plist"
	codesign --force --deep --sign - "$bundle" >/dev/null 2>&1 || die "ad-hoc signing $bundle failed"
	run_app="$bundle/Contents/MacOS/$exe"
	echo "app: $run_app ($BENCH_ID)" >&2
}

# Launch the app under /usr/bin/time; sets app_pid and time_pid.
launch() {
	local name="$1" i=0
	DOTLORE_HOME="$fixture/home" HOME="$fixture/user" CFFIXED_USER_HOME="$fixture/user" \
		PATH="$app_path" \
		/usr/bin/time -l -o "$tmp/time-$name.txt" "$run_app" >"$tmp/app-$name.log" 2>&1 &
	time_pid=$!
	time_pids="$time_pids $time_pid"
	app_pid=""
	while [ -z "$app_pid" ] && [ "$i" -lt 100 ]; do
		app_pid="$(pgrep -P "$time_pid" || true)"
		[ -n "$app_pid" ] && break
		alive "$time_pid" || early_exit "$name"
		sleep 0.1
		i=$((i + 1))
	done
	[ -n "$app_pid" ] || die "run $name: no app process under /usr/bin/time ($time_pid)"
	launched="$launched $app_pid"
	echo "run $name: launched app pid $app_pid (time pid $time_pid)" >&2
}

# A launch that ends on its own (an app.lock held by another instance on this
# fixture, a crash) would make every figure garbage.
early_exit() {
	echo "error: run $1: the app exited early (is $fixture/home/app.lock held by another instance?)" >&2
	tail -n 5 "$tmp/app-$1.log" >&2 || true
	exit 1
}

# Sleep in short slices so an early exit aborts at once.
hold() {
	local name="$1" until=$(($(date +%s) + $2))
	while [ "$(date +%s)" -lt "$until" ]; do
		alive "$app_pid" || early_exit "$name"
		sleep 1
	done
	alive "$app_pid" || early_exit "$name"
}

# Read the app's own CPU, TERM it and wait for time's report; sets real,
# self (the app alone) and children (user+sys minus self).
# Not for $(...): `wait` only works on this shell's own children.
finish() {
	local name="$1" times cpu
	self="$(cpu_secs "$app_pid")" || early_exit "$name"
	[ -n "$self" ] || early_exit "$name"
	kill -TERM "$app_pid" 2>/dev/null || true
	wait_gone "$app_pid" 30 || kill -KILL "$app_pid" 2>/dev/null || true
	wait "$time_pid" || true
	times="$(awk '/ real / && / user / && / sys/ { r = $1; c = $3 + $5 } END { if (r != "") print r, c }' \
		"$tmp/time-$name.txt")"
	[ -n "$times" ] || die "run $name: no times in /usr/bin/time output"
	read -r real cpu <<<"$times"
	children="$(awk -v c="$cpu" -v s="$self" 'BEGIN { printf "%.2f", c - s }')"
	echo "run $name: real ${real}s, user+sys ${cpu}s, self ${self}s, children ${children}s" >&2
	case "$children" in
	-*)
		echo "warning: run $name: children CPU was negative ($children s); clamped to 0" >&2
		children=0
		;;
	esac
}

load_avg() {
	sysctl -n vm.loadavg | awk '{ print $2 }'
}

webcontent_pids() {
	{ pgrep -f 'MacOS/com\.apple\.WebKit\.WebContent' || true; } | sort
}

cpu_secs() {
	ps -o time= -p "$1" | awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; printf "%.2f\n", s }'
}

threads() {
	ps -M -p "$1" | awk 'END { print NR - 1 }'
}

close_main_window() {
	local pid="$1" out="$tmp/osascript.txt" helper i=0
	osascript -e "tell application \"System Events\"
		set p to first process whose unix id is $pid
		if (count of windows of p) is 0 then return \"none\"
		click (first button of window 1 of p whose subrole is \"AXCloseButton\")
		return \"closed\"
	end tell" >"$out" 2>&1 &
	helper=$!
	helpers="$helpers $helper"
	while alive "$helper" && [ "$i" -lt 150 ]; do
		sleep 0.1
		i=$((i + 1))
	done
	if alive "$helper"; then
		kill -TERM "$helper" 2>/dev/null || true
		echo "window-closed: N/A (osascript timed out)" >&2
		return 1
	fi
	wait "$helper" || true
	if [ "$(cat "$out")" = closed ]; then
		echo "window-closed: yes" >&2
		return 0
	fi
	echo "window-closed: N/A ($(head -n 1 "$out"))" >&2
	return 1
}

# Append a row to --record: under the file's last table when that table has
# the same header, else under a new one.
record_row() {
	local header="$1" sep="$2" row="$3" last last_header
	[ -n "$record" ] || return 0
	last="$(grep -v '^[[:space:]]*$' "$record" 2>/dev/null | tail -n 1 || true)"
	last_header="$(grep '^| label |' "$record" 2>/dev/null | tail -n 1 || true)"
	case "$last" in
	\|*)
		if [ "$last_header" = "$header" ]; then
			echo "$row" >>"$record"
		else
			printf '\n%s\n%s\n%s\n' "$header" "$sep" "$row" >>"$record"
		fi
		;;
	*) printf '\n%s\n%s\n%s\n' "$header" "$sep" "$row" >>"$record" ;;
	esac
	echo "recorded in $record" >&2
}

# Device 1's id in an idle_bench fixture; a receive-only fixture must never
# get a bundle of it.
DEV1_ID="11111111111111111111111111111111"

own_bundles() {
	find "$fixture/provider" -path "*/devices/$DEV1_ID/*.bundle*" 2>/dev/null | wc -l | tr -d ' '
}

check_receive_only() {
	[ "$receive_only" -eq 1 ] || return 0
	local n
	n="$(own_bundles)"
	[ "$n" -eq 0 ] || die "device 1 published $n bundle(s): the fixture is no longer receive-only; re-seed it"
}

# --- count run ---------------------------------------------------------------

git_log=""

# The --count-git shim; sets git_log and app_path. The engine's git child
# environment holds only PATH, so the paths are baked in.
install_git_shim() {
	local dir real
	dir="${TMPDIR:-/tmp}"
	dir="${dir%/}/dotlore-bench/gitcount"
	real="$(git --exec-path)/git"
	[ -x "$real" ] || die "no git at $real"
	case "$dir$real" in
	*"'"*) die "a quote in $dir or $real" ;;
	esac
	mkdir -p "$dir"
	git_log="$dir/git.log"
	: >"$git_log"
	cat >"$dir/git" <<EOF
#!/bin/sh
# bench-idle.sh --count-git: answer --exec-path with this directory, log
# every other call, run the real git.
if [ "\$#" -eq 1 ] && [ "\$1" = --exec-path ]; then
	echo '$dir'
	exit 0
fi
printf 'spawn %s\n' "\$*" >>'$git_log'
exec '$real' "\$@"
EOF
	chmod +x "$dir/git"
	app_path="$dir:$PATH"
	echo "git shim: $dir/git -> $real" >&2
}

# cycle ends, status emits, encryption_status calls, git spawns,
# own_data_lost and has_bundles calls so far.
counts() {
	local g=0
	[ -z "$git_log" ] || g="$(grep -c '^spawn ' "$git_log" || true)"
	awk -v g="$g" '
		/^dotlore-bench: cycle end$/ { c++ }
		/^dotlore-bench: status emit/ { e++ }
		/^dotlore-bench: encryption_status$/ { s++ }
		/^dotlore-bench: own_data_lost / { o++ }
		/^dotlore-bench: has_bundles / { h++ }
		END { printf "%d %d %d %d %d %d\n", c, e, s, g, o, h }' "$tmp/app-$1.log"
}

cycle_ends() {
	grep -c '^dotlore-bench: cycle end$' "$tmp/app-$1.log" || true
}

# Wait for a daemon cycle to end after this call; the next one starts a
# poll (30 s) later, so a snapshot taken now falls between two cycles.
next_cycle_end() {
	local name="$1" seen until
	seen="$(cycle_ends "$name")"
	until=$(($(date +%s) + 3 * sample_s + 60))
	while [ "$(date +%s)" -lt "$until" ]; do
		alive "$app_pid" || early_exit "$name"
		[ "$(cycle_ends "$name")" -le "$seen" ] || return 0
		sleep 0.2
	done
	die "run $name: no daemon cycle ended in time (is --app a bench-counters build?)"
}

count_run() {
	local c0 e0 s0 g0 o0 h0 t0 c1 e1 s1 g1 o1 h1 t1 state=open figures
	[ "$count_git" -eq 0 ] || install_git_shim
	load="$(load_avg)"
	echo "count run: warm-up ${warmup}s, window ${window}s, load average $load" >&2
	launch C
	hold C "$warmup"
	if [ "$close_window" -eq 1 ]; then
		if close_main_window "$app_pid"; then
			state=closed
		else
			state=N/A
		fi
	fi
	next_cycle_end C
	t0=$(date +%s)
	read -r c0 e0 s0 g0 o0 h0 <<<"$(counts C)"
	hold C "$window"
	next_cycle_end C
	t1=$(date +%s)
	read -r c1 e1 s1 g1 o1 h1 <<<"$(counts C)"
	finish C
	settle_children
	check_receive_only
	if [ "$state" = open ] && [ "$s1" -eq 0 ]; then
		echo "warning: no encryption_status call at all with the window open: did the frontend load?" >&2
	fi
	figures="$(awk -v c="$((c1 - c0))" -v e="$((e1 - e0))" -v s="$((s1 - s0))" -v g="$((g1 - g0))" \
		-v o="$((o1 - o0))" -v h="$((h1 - h0))" -v t="$((t1 - t0))" -v git="$count_git" 'BEGIN {
		gp = git && c > 0 ? sprintf("%.1f", g / c) : "n/a"
		ep = c > 0 ? sprintf("%.2f", e / c) : "n/a"
		sm = t > 0 ? sprintf("%.2f", s * 60 / t) : "n/a"
		op = c > 0 ? sprintf("%.2f", o / c) : "n/a"
		hp = c > 0 ? sprintf("%.2f", h / c) : "n/a"
		printf "%d | %d | %s | %s | %d | %s | %d | %s | %d | %s | %d | %s\n", t, c, git ? g : "n/a", gp, e, ep, s, sm, o, op, h, hp
	}')"
	echo "count: cycles $c0..$c1, status emits $e0..$e1, encryption_status $s0..$s1, git $g0..$g1, own_data_lost $o0..$o1, has_bundles $h0..$h1" >&2
	local header="| label | shape | scale | devices | tracked | window | load | count s | cycles | git spawns | git/poll | status emits | emits/cycle | encryption_status | enc/min | own_data_lost | odl/cycle | has_bundles | hb/cycle |"
	local sep="|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
	local row="| ${label:--} | $shape | $scale | $devices | $tracked | $state | $load | $figures |"
	echo "$header" >&2
	echo "$row"
	record_row "$header" "$sep" "$row"
}

# --- runs ------------------------------------------------------------------

if [ -n "$app" ]; then
	others="$(pgrep -x dotlore || true)"
	if [ -n "$others" ]; then
		echo "warning: another dotlore is running (pids" $others"); its load adds noise" >&2
	fi
	if [ -n "$(fixture_procs)" ]; then
		die "processes still use $fixture/home:" $(fixture_procs)
	fi
	isolate_app
	if [ "$count" -eq 1 ]; then
		count_run
		exit 0
	fi

	echo "run A: warm-up ${warmup}s" >&2
	launch A
	hold A "$warmup"
	finish A
	real_a="$real" self_a="$self" children_a="$children"
	settle_children

	web_before="$(webcontent_pids)"
	load="$(load_avg)"
	echo "run B: warm-up ${warmup}s, window ${window}s, load average $load" >&2
	launch B
	hold B "$warmup"
	pid="$app_pid"
else
	pid="$attach"
	load="$(load_avg)"
	echo "attach: pid $pid, window ${window}s, load average $load" >&2
fi

window_state=open
if [ "$close_window" -eq 1 ]; then
	if close_main_window "$pid"; then
		window_state=closed
	else
		window_state=N/A
	fi
fi
if [ -n "$app" ]; then
	web_new="$(comm -13 <(echo "$web_before") <(webcontent_pids) | tr '\n' ' ')"
fi

# Deadline-based, so a slow `ps` under load does not stretch the window.
samples="$tmp/samples.txt"
: >"$samples"
start=$(date +%s)
i=0
while [ $((i * STEP)) -le "$window" ]; do
	target=$((start + i * STEP))
	now=$(date +%s)
	[ "$now" -ge "$target" ] || sleep $((target - now))
	alive "$pid" || {
		echo "error: app $pid exited during the window" >&2
		exit 1
	}
	echo "$(date +%s) $(cpu_secs "$pid") $(ps -o rss= -p "$pid" | tr -d ' ') $(threads "$pid")" >>"$samples"
	i=$((i + 1))
done

web_rss="n/a"
if [ -n "$app" ] && [ -n "${web_new// /}" ]; then
	web_rss="$(ps -o rss= -p "$(echo $web_new | tr ' ' ',')" 2>/dev/null |
		awk '{ s += $1; n++ } END { if (n) printf "%.1f", s / 1024; else print "n/a" }')" || web_rss="n/a"
fi

echo "sample: ${sample_s} s of pid $pid" >&2
sample "$pid" "$sample_s" -file "$tmp/sample.txt" >/dev/null 2>&1 &
helper=$!
helpers="$helpers $helper"
wait "$helper" || die "sample $pid failed"

if [ -n "$app" ]; then
	finish B
	real_b="$real" self_b="$self" children_b="$children"
	settle_children
	check_receive_only
	errors="$(grep -c '^dotlore:' "$tmp/app-B.log" || true)"
	if [ "$errors" -gt 0 ]; then
		echo "warning: run B logged $errors dotlore: line(s); the row may be invalid:" >&2
		grep '^dotlore:' "$tmp/app-B.log" | head -n 5 >&2
	fi
fi

# --- figures ---------------------------------------------------------------

# t cpu rss threads -> c_self rss_min rss_max rss_end t_range span
read -r c_self rss_min rss_max rss_end t_range span <<<"$(awk '
	NR == 1 { t0 = $1; c0 = $2; mn = $3; mx = $3; tmn = $4; tmx = $4 }
	{ t1 = $1; c1 = $2; r = $3
	  if ($3 < mn) mn = $3; if ($3 > mx) mx = $3
	  if ($4 < tmn) tmn = $4; if ($4 > tmx) tmx = $4 }
	END {
		span = t1 - t0
		cs = span > 0 ? sprintf("%.2f", (c1 - c0) / span * 100) : "n/a"
		printf "%s %.1f %.1f %.1f %d %d\n", cs, mn / 1024, mx / 1024, r / 1024, tmx - tmn, span
	}' "$samples")"
echo "window: ${span}s measured over $(wc -l <"$samples" | tr -d ' ') samples" >&2

c_all="n/a"
cpu_poll="n/a"
if [ -n "$app" ]; then
	read -r c_all cpu_poll d_real <<<"$(awk -v cs="$c_self" -v ra="$real_a" -v ka="$children_a" \
		-v rb="$real_b" -v kb="$children_b" 'BEGIN {
		d = rb - ra
		if (d <= 0 || cs == "n/a") { print "n/a n/a " d; exit }
		c = cs + (kb - ka) / d * 100
		printf "%.2f %.2f %.2f\n", c, c * 30 / 100, d
	}')"
	echo "C_all: self_A=${self_a}s self_B=${self_b}s children_A=${children_a}s children_B=${children_b}s" \
		"span real_B - real_A = ${d_real}s" >&2
fi

# Call graph only: counts are inclusive, so a frame counts only when no
# ancestor on its path matched the same pattern. Symbols are Rust v0-mangled
# (length-prefixed names); the demangled form is matched too.
read -r t_blk n_sync n_rts n_chain d_total d_idle d_chain n_daemon <<<"$(awk '
	function m(s, re1, re2) { return s ~ re1 || s ~ re2 }
	function end_thread() {
		if (!th) return
		if (has_tf) tblk++
		if (is_daemon) { nd++; dt += total; di += t_recv; dc += t_chain }
		th = 0
	}
	/^Call graph:/ { on = 1; next }
	on && (/^Total number in stack/ || /^[[:space:]]*$/) { end_thread(); on = 0; next }
	!on { next }
	{
		if (!match($0, /^[ +!:|]*[0-9]+ /)) next
		len = RLENGTH
		pre = substr($0, 1, len)
		sub(/[0-9]+ $/, "", pre)
		# Depth is where the count starts: counts differ in width.
		col = length(pre)
		n = substr($0, col + 1, len - col) + 0
		s = substr($0, len + 1)
		if (pre !~ /\+/ && s ~ /^Thread_/) {
			end_thread()
			th = 1; total = n; has_tf = 0; is_daemon = 0; t_recv = 0; t_chain = 0
			d_sync = d_rts = d_chain = d_recv = 0
			next
		}
		if (d_sync && col <= d_sync) d_sync = 0
		if (d_rts && col <= d_rts) d_rts = 0
		if (d_chain && col <= d_chain) d_chain = 0
		if (d_recv && col <= d_recv) d_recv = 0
		if (m(s, "(^|[^0-9])13tracked_files", "::tracked_files([^a-z0-9_]|$)")) has_tf = 1
		if (m(s, "(^|[^0-9])6daemon3run", "daemon::run([^a-z0-9_]|$)")) is_daemon = 1
		# The daemon calls sync_root_watched; sync_root is its wrapper.
		if (!d_sync && (m(s, "(^|[^0-9])9sync_root", "::sync_root([^a-z0-9_]|$)") ||
			m(s, "17sync_root_watched", "::sync_root_watched([^a-z0-9_]|$)"))) { ns += n; d_sync = col }
		# root_to_staging* is inlined in release builds: count the mirror
		# pass by its outer frames too (outermost match only, as above).
		if (!d_rts && (m(s, "(^|[^0-9])15root_to_staging", "::root_to_staging([^a-z0-9_]|$)") ||
			m(s, "6mirror11mirror_root", "mirror::mirror_root([^a-z0-9_]|$)") ||
			m(s, "4Repo16mirror_pass_with", "Repo::mirror_pass_with([^a-z0-9_]|$)"))) { nr += n; d_rts = col }
		if (!d_chain && (m(s, "6mirror10open_chain", "mirror::open_chain([^a-z0-9_]|$)") ||
			m(s, "6mirror7inspect", "mirror::inspect([^a-z0-9_]|$)"))) { nc += n; t_chain += n; d_chain = col }
		# recv_timeout is inlined in release builds: the idle wait is then
		# std::sync::mpmc::list::Channel<dotlore::daemon::Event>::recv.
		if (!d_recv && (m(s, "(^|[^0-9])12recv_timeout", "::recv_timeout([^a-z0-9_]|$)") ||
			m(s, "4mpmc4listI[A-Za-z0-9_]*7Channel[A-Za-z0-9_]*6daemon5EventE4recv([^a-z0-9_]|$)",
				"mpmc::list::Channel<([a-z0-9_]+::)*daemon::Event>>?::recv([^a-z0-9_]|$)"))) { t_recv += n; d_recv = col }
	}
	END {
		end_thread()
		printf "%d %d %d %d %d %d %d %d\n", tblk, ns, nr, nc, dt, di, dc, nd
	}' "$tmp/sample.txt")"
echo "sample frames: sync_root=$n_sync mirror_pass=$n_rts open_chain+inspect=$n_chain (daemon thread $d_chain)" \
	"daemon_threads=$n_daemon daemon_total=$d_total daemon_idle(recv_timeout)=$d_idle tracked_files_threads=$t_blk" >&2

read -r p_mirror p_chain <<<"$(awk -v s="$n_sync" -v r="$n_rts" -v t="$d_total" -v i="$d_idle" -v c="$d_chain" 'BEGIN {
	pm = s > 0 ? sprintf("%.2f", r / s) : "n/a"
	pc = t - i > 0 ? sprintf("%.2f", c / (t - i)) : "n/a"
	print pm, pc
}')"

header="| label | shape | scale | devices | tracked | window | load | sample s | C_self % | C_all % | CPU-s/poll | RSS min MB | RSS max MB | RSS end MB | T_range | T_blk | P_mirror | P_chain | WebContent MB |"
sep="|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
row="| ${label:--} | $shape | $scale | $devices | $tracked | $window_state | $load | $sample_col | $c_self | $c_all | $cpu_poll | $rss_min | $rss_max | $rss_end | $t_range | $t_blk | $p_mirror | $p_chain | $web_rss |"

echo "$header" >&2
echo "$row"
record_row "$header" "$sep" "$row"
