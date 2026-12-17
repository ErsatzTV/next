#!/bin/sh
case "$1 $2" in
  '-version '*) echo 'ffmpeg version n9.1-etv.2 Copyright'; exit 0 ;;
  '-hide_banner -etv_capabilities') exit 1 ;;
esac
exit 0
