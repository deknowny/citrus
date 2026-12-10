#!/bin/sh
set -eu

case "$1" in
    start) echo started > service.log ;;
    ready)
        grep -qx started service.log
        test ! -f fail-ready
        echo ready >> service.log
        ;;
    stop) echo stopped >> service.log ;;
    unit)
        test "$MODE" = fast
        grep -qx enabled settings.txt
        ;;
    integration)
        test "$MODE" = service
        grep -qx ready service.log
        echo checked >> service.log
        test ! -f fail-integration
        ;;
    *) exit 2 ;;
esac
