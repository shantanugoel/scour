#!/bin/sh
set -eu

# The daemon and Chrome listen on loopback only. Chrome's CDP port is unused without --browser.
ports=7268
for arg in "$@"; do
    if [ "$arg" = "--browser" ]; then
        ports='7268 7269'
    fi
done

has_ipv4=false
for address in $(hostname -i 2>/dev/null); do
    case "$address" in
        127.*|*:*) continue ;;
    esac
    for port in $ports; do
        socat "TCP4-LISTEN:$port,bind=$address,fork,reuseaddr" "TCP4:127.0.0.1:$port" &
    done
    has_ipv4=true
done

if [ "$has_ipv4" = false ]; then
    echo 'scour: no container IPv4 address; run the image on a Docker bridge network' >&2
    exit 1
fi

exec scour serve "$@"
