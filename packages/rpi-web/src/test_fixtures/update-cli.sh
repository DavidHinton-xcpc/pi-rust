#!/bin/sh

print_updates_help() {
    printf 'Subcommands:\n  updates check --json  Report update state\n'
}

wait_for_release() {
    attempts=0
    while ! test -e "$0.release"; do
        attempts=$((attempts + 1))
        test "$attempts" -lt 300 || return 1
        sleep .01
    done
}

case "${0##*/}" in
    rpi-old)
        test "$1" = --help || exit 1
        printf 'Subcommands:\n  update  Update the rpi CLI\n'
        ;;
    rpi-new)
        test "$1" = --help || exit 1
        print_updates_help
        ;;
    rpi-recover)
        if [ "$1" = --help ]; then
            print_updates_help
            if [ ! -f "$0.ready" ]; then exit 3; fi
            exit 0
        fi
        printf 'inventory\n' >> "$0.calls"
        printf '%s\n' '{"host":{"name":"rpi","latest":"recovered"},"extensions":[]}'
        ;;
    rpi-refresh)
        test "$1" = updates && test "$2" = refresh && test "$3" = --json || exit 1
        printf 'refresh\n' >> "$0.calls"
        printf '%s\n' '{"host":{"name":"rpi","latest":"fresh"},"extensions":[]}'
        ;;
    rpi-retained)
        test "$1" = updates && test "$2" = refresh || exit 1
        printf 'refresh\n' >> "$0.calls"
        wait_for_release || exit 1
        printf '%s\n' '{"host":{"latest":"fresh"},"extensions":[]}'
        ;;
    rpi-proxy)
        test "$1" = updates && test "$2" = refresh || exit 1
        if ! test -e "$0.started"; then
            touch "$0.started"
            wait_for_release || exit 1
            version=first
        else
            version=second
        fi
        printf '{"host":{"latest":"%s"},"extensions":[]}\n' "$version"
        ;;
    *) exit 1 ;;
esac
