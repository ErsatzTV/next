#!/bin/sh
for last; do :; done
printf '%s\n' "$@" > "$last"
echo '{"streams":[{"closed_captions":1,"refs":16}]}'
