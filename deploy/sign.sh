#!/bin/bash
# Signs cockpit with a certificate made on this Mac: deploy/sign.sh PREFIX FILE [IDENTIFIER]
#
# macOS remembers what a program may open, such as Documents, by its signature. Without one of
# its own, each build is another program to macOS, which then asks again after each update.
# The key stays in a keychain of its own below PREFIX and is trusted for nothing else.
set -euo pipefail
umask 077

DIR=$1/signing
FILE=$2
IDENTIFIER=${3:-local.cockpit}
NAME="cockpit local signing"
KEYCHAIN=$DIR/cockpit.keychain-db

make() {
    local new=$DIR.new pass
    rm -rf "$new"
    mkdir -p "$new"
    pass=$(/usr/bin/openssl rand -hex 24)
    printf '%s' "$pass" >"$new/password"
    cat >"$new/request" <<EOF
[req]
distinguished_name = name
x509_extensions = use
prompt = no
[name]
CN = $NAME
[use]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -config "$new/request" \
        -keyout "$new/key" -out "$new/certificate" 2>/dev/null
    /usr/bin/openssl pkcs12 -export -inkey "$new/key" -in "$new/certificate" \
        -out "$new/both" -passout "file:$new/password"
    security create-keychain -p "$pass" "$new/cockpit.keychain-db"
    security set-keychain-settings "$new/cockpit.keychain-db"
    security import "$new/both" -f pkcs12 -k "$new/cockpit.keychain-db" -P "$pass" \
        -T /usr/bin/codesign >/dev/null
    # Or macOS would ask on the screen whether codesign may use the key.
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$pass" \
        "$new/cockpit.keychain-db" >/dev/null 2>&1
    rm -f "$new/key" "$new/both" "$new/request" "$new/certificate"
    mv "$new" "$DIR"
}

[ -d "$DIR" ] || make
security unlock-keychain -p "$(cat "$DIR/password")" "$KEYCHAIN"
ID=$(security find-identity -p codesigning "$KEYCHAIN" | awk -v name="$NAME" 'index($0, name) { print $2; exit }')
[ -n "$ID" ] || { echo "no key in $KEYCHAIN" >&2; exit 1; }
codesign --force --sign "$ID" --identifier "$IDENTIFIER" --timestamp=none \
    --keychain "$KEYCHAIN" "$FILE" 2>/dev/null
codesign --verify "$FILE"
