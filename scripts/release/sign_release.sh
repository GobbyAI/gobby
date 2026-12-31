#!/usr/bin/env bash
# Sign the release checksum list or a single manifest with the CI release key.
set +x
set -euo pipefail

mode=${1:-}
if [[ ($mode == sums && $# -ge 2) || ($mode == file && $# -eq 2) ]]; then
    shift
else
    echo 'Usage: sign_release.sh sums <asset>... | file <manifest>' >&2
    exit 2
fi

if [[ -z ${GOBBY_RELEASE_SIGNING_KEY:-} ]]; then
    echo 'GOBBY_RELEASE_SIGNING_KEY is required' >&2
    exit 1
fi
signing_key=$GOBBY_RELEASE_SIGNING_KEY
unset GOBBY_RELEASE_SIGNING_KEY

openssl_version=$(openssl version)
if [[ ! $openssl_version =~ ^OpenSSL\ ([0-9]+)\. ]] || (( BASH_REMATCH[1] < 3 )); then
    echo 'OpenSSL 3 or later is required for Ed25519 release signing' >&2
    exit 1
fi

output_dir=.
if [[ $mode == file && $1 == */* ]]; then
    output_dir=$(dirname -- "$1")
fi
umask 077
stage=$(mktemp -d "$output_dir/.release-signing.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
printf '%s\n' "$signing_key" > "$stage/key.pem"
unset signing_key

if [[ $mode == sums ]]; then
    sha256sum -- "$@" | LC_ALL=C sort -k2 > "$stage/SHA256SUMS"
    input=$stage/SHA256SUMS
    signature=SHA256SUMS.sig
else
    input=$1
    signature=$input.sig
fi

openssl pkeyutl -sign -inkey "$stage/key.pem" -rawin -in "$input" -out "$stage/signature"
if [[ $mode == sums ]]; then
    mv -- "$input" SHA256SUMS
fi
mv -- "$stage/signature" "$signature"
