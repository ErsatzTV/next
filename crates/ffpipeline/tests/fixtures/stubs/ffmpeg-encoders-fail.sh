#!/bin/sh
case "$1 $2" in
  '-version '*) echo 'ffmpeg version n9.1 Copyright'; exit 0 ;;
  '-hide_banner -encoders') exit 1 ;;
esac
exit 0
