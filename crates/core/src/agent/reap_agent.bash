# $1 is the monitor PID and $2 is its boot ID and /proc start time.
# $3 is set only for Claude resume, whose older launches had no lease.
pid=$1
identity=$2
legacy=$3
result=gone
matches() {
    [[ -e /proc/$pid/stat ]] || return 1
    if ! IFS= read -r stat 2>/dev/null < "/proc/$pid/stat"; then
        [[ -e /proc/$pid/stat ]] && return 2
        return 1
    fi
    read -r -a fields <<< "${stat##*) }"
    [[ ${fields[0]} != Z && $boot:${fields[19]} = "$identity" ]]
}
if [[ -n $pid ]]; then
    IFS= read -r boot < /proc/sys/kernel/random/boot_id || exit 125
    matches
    case $? in
        0)
            signalled=gone
            if kill -TERM "$pid" 2>/dev/null; then signalled=killed; fi
            for (( attempt=0; attempt<60; attempt++ )); do
                matches
                case $? in
                    1) result=$signalled; break ;;
                    2) exit 125 ;;
                esac
                sleep 0.05
            done
            (( attempt < 60 )) || exit 125
            ;;
        2) exit 125 ;;
    esac
    printf '%s %s\n' "$result" "$pid"
fi

# An exact argv match can stop a duplicate launch of a pre-lease Claude
# session. Leave unmatched or externally owned processes alone.
if [[ -n $legacy ]]; then
    for cmdline in /proc/[0-9]*/cmdline; do
        argv=()
        mapfile -d '' -t argv 2>/dev/null < "$cmdline" || continue
        executable=${argv[0]##*/}
        if [[ $executable != claude && ! ($executable = node && ${argv[1]} = */@anthropic-ai/claude-code/cli.js) ]]; then
            continue
        fi
        [[ ${argv[1]} = -p || ${argv[2]} = -p ]] || continue
        resumed=
        for (( i=2; i<${#argv[@]}; i++ )); do
            case ${argv[i]} in
                --fork-session) resumed=; break ;;
                --resume) resumed=${argv[i+1]} ;;
            esac
        done
        if [[ $resumed = "$legacy" ]]; then
            found=${cmdline#/proc/}
            printf 'busy %s\n' "${found%/cmdline}"
            exit 0
        fi
    done
fi
