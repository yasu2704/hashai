#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output-schema) schema=$2; shift 2 ;;
        --output-last-message) output=$2; shift 2 ;;
        *) shift ;;
    esac
done
# The child (not the leader) publishes only after installing its ignored TERM
# disposition. exec preserves both its PID and that disposition across sleep.
sh -ec '
    trap "" TERM
    printf "%s\n" "$1" "$$" "$2" "$3" > ready.tmp
    mv ready.tmp ready
    exec sleep 30
' descendant "$$" "$schema" "$output" &
wait "$!"
