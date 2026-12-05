#!/bin/sh
# Fixture `az` for the hub-sync listing tests. The signed-in account is
# $FAKE_FORGE_DIR/az-user; data lives under az/<user>/<key>.{json,status}.
d="$FAKE_FORGE_DIR"
echo "$*" >> "$d/calls.log"
[ -f "$d/hang" ] && exec sleep 30
user=$(cat "$d/az-user")
first="$1"; second="$2"
url=""
while [ $# -gt 0 ]; do
  [ "$1" = --url ] && url="$2"
  shift
done
if [ "$first" = account ] && [ "$second" = show ]; then key=account
elif [ "$first" = rest ]; then key=$(printf '%s' "$url" | sed 's/[^A-Za-z0-9]/_/g')
else exit 2; fi
base="$d/az/$user/$key"
if [ -f "$base.status" ]; then echo "error (HTTP $(cat "$base.status"))" >&2; exit 1; fi
if [ ! -f "$base.json" ]; then echo "Not Found (HTTP 404)" >&2; exit 1; fi
cat "$base.json"
# Test hook: switch the signed-in account after the first read.
if [ "$first" = rest ] && [ -f "$d/az-switch" ]; then cp "$d/az-switch" "$d/az-user"; fi
