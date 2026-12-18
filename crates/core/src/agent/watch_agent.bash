# The monitor and the agent have separate process groups, including when WSL
# tears down the original session. Forward the byte stream without parsing it.
owner=$1
shift
agent=
watcher=
closed=0
shutdown_agent() {
    closed=1
    if [[ -n $agent ]]; then
        kill -TERM -- "-$agent" 2>/dev/null || :
    fi
}
trap shutdown_agent HUP INT TERM

platform=$1
shift

if [[ $platform = linux ]]; then
    IFS= read -r stat < "/proc/$$/stat" || exit 125
    read -r -a fields <<< "${stat##*) }"
    IFS= read -r boot < /proc/sys/kernel/random/boot_id || exit 125
    printf '__hisyocode_agent__ %s %s:%s\n' "$$" "$boot" "${fields[19]}"
else
    printf '__hisyocode_agent__ %s\n' "$$"
fi
# The parent commits the lease before allowing an agent to start.
IFS= read -r ready && [[ $closed = 0 && ( $ready = start || $ready = start-with-stdin-eof ) ]] || exit 125

monitor=$$
exec 3<&0
set -m
/bin/sh -c 'printf "__hisyocode_provider_pid__ %s\n" "$$"; exec "$@"' hisyocode-provider "$@" < <(
    exec 2>/dev/null
    /bin/cat <&3
    exec 1>&-
    if [[ $ready = start ]]; then
        /bin/sleep 1
        kill -TERM "$monitor"
    fi
) 3<&- &
agent=$!
# Linux native launches also arm PR_SET_PDEATHSIG. Polling here covers
# macOS and the Linux parent of wsl.exe, even if the forwarding pipe backs up.
if [[ $owner != 0 ]]; then
    (
        if [[ $platform = linux ]]; then
            # The WSL relay can run as root. Reading its stat works without
            # permission to signal it, and the start time detects PID reuse.
            started=
            while IFS= read -r stat 2>/dev/null < "/proc/$owner/stat"; do
                read -r -a fields <<< "${stat##*) }"
                [[ -n $started ]] || started=${fields[19]}
                [[ ${fields[0]} != Z && ${fields[19]} = "$started" ]] || break
                /bin/sleep 0.25
            done
        else
            while kill -0 "$owner" 2>/dev/null; do /bin/sleep 0.25; done
        fi
        kill -TERM "$monitor" 2>/dev/null
    ) </dev/null >/dev/null 2>&1 3<&- &
    watcher=$!
fi
set +m
# Do not hide a provider closing its output while it is still running.
exec 3<&- 1>&- 2>&-
status=143
if [[ $closed = 0 ]]; then
    wait "$agent"
    status=$?
fi
if [[ $closed = 1 ]]; then
    shutdown_agent
    /bin/sleep 0.15
fi
kill -KILL -- "-$agent" 2>/dev/null || :
if [[ -n $watcher ]]; then
    kill -KILL -- "-$watcher" 2>/dev/null || :
    wait "$watcher" 2>/dev/null || :
fi
wait "$agent" 2>/dev/null || :
if [[ $closed = 1 ]]; then
    trap - TERM
    kill -TERM "$$"
fi
exit "$status"
