#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "使い方: scripts/bench-memory.sh [--bin 実行ファイル] [--out レポート.json] [--image-scale N] [--soak N]" >&2
    echo "        scripts/bench-memory.sh --compare a.json b.json [c.json ...]" >&2
}

if [[ ${1:-} == --compare ]]; then
    shift
    if (( $# < 2 )); then
        usage
        exit 2
    fi
    exec python3 - "$@" <<'PY'
import json
import sys

reports = []
try:
    for path in sys.argv[1:]:
        with open(path, encoding="utf-8") as report_file:
            reports.append(json.load(report_file))
except (OSError, ValueError) as error:
    sys.exit(f"レポートを読めませんでした: {error}")

phases = [{phase["name"]: phase for phase in report["phases"]} for report in reports]
names = dict.fromkeys(name for by_name in phases for name in by_name)
columns = [
    f'{report["version"]} {report.get("git") or ""} image×{report.get("image_scale", 1)} soak×{report.get("soak", 1)} [{index}]'
    for index, report in enumerate(reports, 1)
]

def row(label, values):
    print(f"{label:44}" + "".join(f"{str(value):>20}" for value in values))

def nested(record, keys):
    for key in keys:
        record = (record or {}).get(key)
    return record

row("phase / metric", columns)
metrics = [
    ("total MiB", ("footprint", "Ok", "total"), 2**20),
    ("heap MiB", ("footprint", "Ok", "heap"), 2**20),
    ("malloc dirty MiB", ("footprint", "Ok", "malloc_dirty"), 2**20),
    ("graphics MiB", ("footprint", "Ok", "graphics"), 2**20),
    ("last sampled MiB", ("last", "phys_footprint"), 2**20),
    ("peak MiB", ("max", "phys_footprint"), 2**20),
    ("startup ms", ("timings", "startup_ms"), 1),
    ("first draw ms", ("timings", "first_draw_ms"), 1),
    ("switch median ms", ("timings", "switch", "median_ms"), 1),
    ("switch p95 ms", ("timings", "switch", "p95_ms"), 1),
    ("switch max ms", ("timings", "switch", "max_ms"), 1),
    ("wheel inputs", ("timings", "wheel_inputs"), 0),
    ("moving frames", ("timings", "moving_frames"), 0),
    ("wheel frame p95 ms", ("timings", "wheel_frame", "p95_ms"), 1),
    ("wheel frame max ms", ("timings", "wheel_frame", "max_ms"), 1),
    ("wheel input p95 ms", ("timings", "wheel_input_interval", "p95_ms"), 1),
    ("wheel input max ms", ("timings", "wheel_input_interval", "max_ms"), 1),
    ("slope MiB/round", ("timings", "footprint_slope_bytes_per_round"), 2**20),
    ("duration ms", ("duration_ms",), 1),
    ("reload L", ("events_reload_long",), 0),
    ("list load", ("owned_load",), 0),
    ("jump frames", ("frames", "jump_frames"), 0),
    ("jump frames (rows changed)", ("frames", "jump_frames_rows_changed"), 0),
    ("chart frames", ("frames", "chart_frames"), 0),
    ("chart points", ("timings", "chart_points"), 0),
    ("graphics max MiB", ("max", "graphics"), 2**20),
    ("disk bytes", ("disk_written_bytes",), 0),
    ("journal growth bytes", ("journal_growth_bytes",), 0),
    ("visible ready ms", ("timings", "all_visible_ms"), 1),
    ("decodes", ("images", "decodes"), 0),
    ("evictions", ("images", "evictions"), 0),
    ("not ready", ("images", "not_ready"), 0),
]
for name in names:
    for label, keys, scale in metrics:
        values = [nested(by_name.get(name), keys) for by_name in phases]
        if any(value is not None for value in values):
            row(f"{name} / {label}", [
                "—" if value is None else f"{value / scale:.1f}" if scale else str(value)
                for value in values
            ])
print()
verdicts = [{v["check"]: v["status"] for v in report["verdicts"]} for report in reports]
for check in dict.fromkeys(check for verdict in verdicts for check in verdict):
    row(check, [verdict.get(check, "—") for verdict in verdicts])
for index, report in enumerate(reports, 1):
    if report.get("error"):
        print(f'[{index}] INCOMPLETE  {report["error"]}')
PY
fi

bin=""
out=""
image_scale=1
soak=1
while (( $# )); do
    case "$1" in
        --bin|--out|--image-scale|--soak)
            if (( $# < 2 )) || [[ -z $2 || $2 == --* ]]; then
                usage
                exit 2
            fi
            case "$1" in
                --bin) bin=$2 ;;
                --out) out=$2 ;;
                --image-scale)
                    if [[ ! $2 =~ ^[1-9][0-9]*$ ]]; then
                        echo "--image-scale は正の整数で指定してください" >&2
                        exit 2
                    fi
                    image_scale=$2
                    ;;
                --soak)
                    if [[ ! $2 =~ ^[1-9][0-9]*$ ]]; then
                        echo "--soak は正の整数で指定してください" >&2
                        exit 2
                    fi
                    soak=$2
                    ;;
            esac
            shift 2
            ;;
        -h|--help) usage; exit 0 ;;
        *) usage; exit 2 ;;
    esac
done

absolute_path() {
    local dir
    dir=$(cd -- "$(dirname -- "$1")" && pwd -P) || return
    printf '%s/%s\n' "$dir" "$(basename -- "$1")"
}

if [[ -z $bin ]]; then
    repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
    build_git=$(git -C "$repo" rev-parse --short HEAD 2>/dev/null || true)
    target=$(cd -- "$repo" && cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
    (cd -- "$repo" && HISYOCODE_BENCH_GIT="$build_git" cargo build --release -p hisyocode --features bench)
    bin="$target/release/hisyocode"
fi
if [[ ! -x $bin || ! -f $bin ]]; then
    echo "実行ファイルが見つかりません: $bin" >&2
    exit 2
fi
bin=$(absolute_path "$bin")

if [[ -z $out ]]; then
    out=$(mktemp "${TMPDIR:-/tmp}/hisyocode-memory.XXXXXXXX")
fi
mkdir -p -- "$(dirname -- "$out")"
out=$(absolute_path "$out")
report_tmp=$(mktemp "${out}.tmp.XXXXXXXX")

bench_home=$(mktemp -d)
trap 'rm -rf -- "$bench_home"; rm -f -- "$report_tmp"' EXIT
mkdir -p -- "$bench_home/tmp"
touch "$bench_home/.hisyocode-bench-home"
bench_user=$(id -un)

status=0
(
    cd -- "$bench_home"
    env -i HOME="$bench_home" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
        USER="$bench_user" LOGNAME="$bench_user" TMPDIR="$bench_home/tmp" \
        LANG=en_US.UTF-8 SHELL=/bin/sh HISYOCODE_BENCH_OUT="$report_tmp" \
        HISYOCODE_BENCH_IMAGE_SCALE="$image_scale" \
        HISYOCODE_BENCH_SOAK="$soak" \
        HISYOCODE_RESIDENT_APPLY=0 HISYOCODE_AUTO_TITLE=0 HISYOCODE_AUTO_WORKTREE=0 \
        HISYOCODE_AUTO_PR_LINK=0 HISYOCODE_SUGGEST_PROMPTS=0 HISYOCODE_AUTO_COMPACT=0 \
        HISYOCODE_AUTO_SETTLE=0 HISYOCODE_AUTO_ARCHIVE=0 HISYOCODE_NO_BANNER=1 \
        "$bin"
) || status=$?
if (( status == 0 )) && [[ -s $report_tmp ]] && python3 - "$report_tmp" <<'PY'
import json
import sys

try:
    with open(sys.argv[1], encoding="utf-8") as report_file:
        report = json.load(report_file)
except (OSError, ValueError):
    sys.exit(1)
if not isinstance(report, dict):
    sys.exit(1)
sys.exit(0 if report.get("error") is None and isinstance(report.get("verdicts"), list) and bool(report["verdicts"]) else 1)
PY
then
    mv -f -- "$report_tmp" "$out"
    printf 'レポート %s\n' "$out"
else
    echo "今回のレポートを確認できませんでした" >&2
    if (( status == 0 )); then status=1; fi
fi
exit "$status"
