#!/bin/sh
# Fixture `gh` for the hub-sync listing tests. Data lives under
# $FAKE_FORGE_DIR/gh/<user>/<key>.{json,status,headers}; <user> is read from
# the token (tok-<user>), so an unexpected credential finds nothing.
d="$FAKE_FORGE_DIR"
echo "$*" >> "$d/calls.log"
[ -f "$d/hang" ] && exec sleep 30
if [ "$1" = auth ] && [ "$2" = token ]; then
  u="$6"
  if [ -f "$d/no-token-$u" ]; then echo "no oauth token found" >&2; exit 1; fi
  echo "tok-$u"
  exit 0
fi
[ "$1" = api ] || exit 2
tok="${GH_TOKEN:-$GH_ENTERPRISE_TOKEN}"
user="${tok#tok-}"
key=$(printf '%s' "$2" | sed 's/[^A-Za-z0-9]/_/g')
base="$d/gh/$user/$key"
if [ -f "$base.status" ]; then echo "error (HTTP $(cat "$base.status"))" >&2; exit 1; fi
if [ ! -f "$base.json" ]; then echo "Not Found (HTTP 404)" >&2; exit 1; fi
printf 'HTTP/2.0 200 OK\r\n'
if [ -f "$base.headers" ]; then sed 's/$/\r/' "$base.headers"; fi
printf '\r\n'
cat "$base.json"
