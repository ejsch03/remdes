#!/usr/bin/env bash
# Measures, on the sharing computer, what the server and a viewer beside it say over a few
# runs, and sums it up:
# - how far ahead of the finished frame its first packets go, against --whole-frames;
# - encode times with and without --warm-gpu, with nvidia-smi's clocks alongside;
# - how long after the swap the viewer's pictures reach the screen, windowed and full screen
#   (on Wayland, as the compositor tells).
# The server shares what it shares by default (the portal's saved choice), and the viewer's
# window shows on it, so that what's shared changes all the time. The viewer keeps its
# settings apart from yours.
#
#     scripts/measure.sh [seconds a run]       # 25 by default; about 3 minutes in all
#     scripts/measure.sh --summary <folder>    # sums up the logs of an earlier time again
#
# Linux only; run it in the desktop session, with no other server running. The logs go to
# target/measure/<date-time>/. Needs Python 3 for the summary.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
bin=$root/target/release

summary() {
    python3 - "$1" "$2" <<'EOF'
import pathlib, re, statistics, sys

folder, skip = pathlib.Path(sys.argv[1]), int(sys.argv[2])
runs = [line.split("|")[0] for line in (folder / "runs").read_text().splitlines()]


def mean(values):
    return statistics.fmean(values) if values else None


def lines(path):
    """The per-second lines after the first `skip`, while things settled."""
    if not path.exists():
        return []
    found = [l for l in path.read_text().splitlines() if re.search(r"[\d.]+ fps\s+[\d.]+ (Mbps|shown)", l)]
    return found[skip:]


def numbers(lines, pattern, group, default=None):
    values = []
    for line in lines:
        match = re.search(pattern, line)
        if match:
            values.append(float(match.group(group)))
        elif default is not None:
            values.append(default)
    return mean(values)


def show(value, digits=1, unit=""):
    return "-" if value is None else f"{value:.{digits}f}{unit}"


rows = [("run", "fps", "encode avg", "max", "early", "ahead", "withheld",
         "latency", "viewer", "on screen", "never", "zero-copy", "vsync",
         "MHz", "video MHz", "P-states")]
for run in runs:
    server = lines(folder / f"{run}.server")
    client = lines(folder / f"{run}.client")
    encode = r"encode ([\d.]+) ms avg, ([\d.]+) ms max"
    screen = r"on screen ([\d.]+) ms after the swap \((\d+)% never, zero-copy (\d+)%, vsync (\d+)%\)"
    latency = r"latency ([\d.]+) ms \(sharer ([\d.]+), network ([\d.]+), viewer ([\d.]+)\)"
    gpu = []
    if (folder / f"{run}.gpu").exists():
        for line in (folder / f"{run}.gpu").read_text().splitlines()[2 * skip:]:
            fields = [f.strip() for f in line.split(",")]
            if len(fields) >= 3 and fields[0].isdigit() and fields[1].isdigit():
                gpu.append((int(fields[0]), int(fields[1]), fields[2]))
    states = sorted({state for *_, state in gpu})
    withheld = sum(int(m.group(1)) for l in server if (m := re.search(r"withheld (\d+)", l)))
    rows.append((
        run,
        show(numbers(server, r"([\d.]+) fps", 1), 0),
        show(numbers(server, encode, 1), 2),
        show(numbers(server, encode, 2), 2),
        show(numbers(server, r"sent while encoding (\d+)%", 1, 0.0), 0, "%"),
        show(numbers(server, r"([\d.]+) ms ahead", 1), 2),
        str(withheld),
        show(numbers(client, latency, 1)),
        show(numbers(client, latency, 4)),
        show(numbers(client, screen, 1)),
        show(numbers(client, screen, 2), 0, "%"),
        show(numbers(client, screen, 3), 0, "%"),
        show(numbers(client, screen, 4), 0, "%"),
        show(mean([g[0] for g in gpu]), 0),
        show(mean([g[1] for g in gpu]), 0),
        "/".join(states) or "-",
    ))

widths = [max(len(row[i]) for row in rows) for i in range(len(rows[0]))]
for row in rows:
    print("  ".join(cell.rjust(width) if i else cell.ljust(width)
                    for i, (cell, width) in enumerate(zip(row, widths))))
print()
print(f"Averages over each run's per-second lines, after its first {skip} seconds. Encode times")
print("are the server's (ms); early is the share of frames that went out while encoding, ahead")
print("how long before the finished frame on average (ms); latency and viewer are the viewer's")
print("(ms; viewer is its own part); on screen is from the swap to the picture showing (ms), never")
print("the share that never showed; MHz are nvidia-smi's graphics and video clocks.")
for run in runs:
    log = folder / f"{run}.server"
    said = [l for l in (log.read_text().splitlines() if log.exists() else [])
            if "NVENC" in l or "VA-API" in l]
    if said:
        print(f"Encoder: {said[0].strip()}")
        break
print(f"Logs: {folder}")
EOF
}

if [ "${1-}" = --summary ]; then
    summary "${2:?which folder}" 5
    exit
fi

secs=${1:-25}
# The first seconds of each run aren't counted: the viewer connects, and things settle.
skip=5
# Not the usual port, which may be taken.
port=54399
out=$root/target/measure/$(date +%Y%m%d-%H%M%S)

if pgrep -x server >/dev/null; then
    echo "Another server is running (pid $(pgrep -x server | tr '\n' ' ')): stop it first, its encoding would skew the numbers." >&2
    exit 1
fi
if [ -z "${WAYLAND_DISPLAY-}" ]; then
    echo "Not in a Wayland session: the viewer can't tell when its pictures reach the screen." >&2
fi
nvidia=$(command -v nvidia-smi || true)
[ -n "$nvidia" ] || echo "No nvidia-smi: no clocks alongside." >&2

(cd "$root" && cargo build --release -p server -p client)
mkdir -p "$out"

# name|server options|viewer's screen
cat >"$out/runs" <<'EOF'
baseline||windowed
whole-frames|--whole-frames|windowed
warm-gpu-10|--warm-gpu 10|windowed
warm-gpu-30|--warm-gpu 30|windowed
warm-gpu-50|--warm-gpu 50|windowed
full-screen||full screen
EOF

trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
while IFS='|' read -r name options screen; do
    echo "== $name: server ${options:-as it is}, viewer $screen, $secs s"
    settings=$out/$name-settings
    mkdir -p "$settings/remdes"
    full=false
    [ "$screen" = "full screen" ] && full=true
    echo "full_screen=$full" >"$settings/remdes/client.txt"

    # shellcheck disable=SC2086 # the options are words
    "$bin/server" --lu "127.0.0.1:$port" --no-audio --no-tray $options \
        >"$out/$name.server" 2>&1 </dev/null &
    server=$!
    for i in $(seq 600); do
        grep -q "Waiting for viewers" "$out/$name.server" && break
        kill -0 $server 2>/dev/null || break
        [ "$i" = 50 ] && echo "   (if the desktop asks what to share, pick the main screen)"
        sleep 0.1
    done
    if ! grep -q "Waiting for viewers" "$out/$name.server"; then
        echo "The server didn't start:" >&2
        tail -5 "$out/$name.server" >&2
        exit 1
    fi
    gpu=
    if [ -n "$nvidia" ]; then
        nvidia-smi --query-gpu=clocks.gr,clocks.video,pstate,utilization.gpu,utilization.encoder \
            --format=csv,noheader,nounits -lms 500 >"$out/$name.gpu" </dev/null &
        gpu=$!
    fi
    XDG_CONFIG_HOME=$settings timeout "$secs" "$bin/client" --ru "127.0.0.1:$port" --no-audio \
        >"$out/$name.client" 2>&1 </dev/null || true
    kill $server 2>/dev/null || true
    wait $server 2>/dev/null || true
    [ -z "$gpu" ] || { kill $gpu 2>/dev/null || true; wait $gpu 2>/dev/null || true; }
done <"$out/runs"
trap - EXIT

echo
summary "$out" $skip
