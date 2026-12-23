#!/bin/bash
# Writes dist/_headers for static hosting (Cloudflare Pages).
#
# Trunk starts the wasm from an inline script whose text changes with every build.
# The CSP allows exactly that script by its hash, so run this after every build.
set -euo pipefail

DIST=${1:-$(cd "$(dirname "$0")/../.." && pwd)/dist}
INDEX=$DIST/index.html
if [ ! -f "$INDEX" ]; then
    echo "error: $INDEX not found; build the UI first" >&2
    exit 1
fi

# Browsers hash the script text after turning CRLF and CR into LF.
hashes=$(/usr/bin/perl -MDigest::SHA=sha256_base64 -0777 -ne '
    s/\r\n?/\n/g;
    s/<!--.*?-->//gs;
    while (/<script\b([^>]*)>(.*?)<\/script\s*>/gis) {
        my ($attrs, $body) = ($1, $2);
        next if $attrs =~ /(?:^|\s)src\s*=/i || $body eq "";
        my $h = sha256_base64($body);
        $h .= "=" while length($h) % 4;
        print " \x27sha256-$h\x27";
    }' "$INDEX")
if [ -z "$hashes" ]; then
    echo "error: no inline script in $INDEX; is it a trunk build?" >&2
    exit 1
fi

csp="default-src 'none'"
csp="$csp; script-src 'self' 'wasm-unsafe-eval'$hashes"
csp="$csp; style-src 'self' 'unsafe-inline'" # xterm.js sets styles at run time
csp="$csp; img-src 'self' data:; font-src 'self'; manifest-src 'self'"
csp="$csp; connect-src 'self' https://*.ts.net wss://*.ts.net"
csp="$csp; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"

# Pages ignores header lines over 2000 characters, which would drop the CSP silently.
if [ ${#csp} -gt 1900 ]; then
    echo "error: the policy is too long for a _headers line" >&2
    exit 1
fi

cat >"$DIST/_headers" <<EOF
/*
  Content-Security-Policy: $csp
  Strict-Transport-Security: max-age=31536000
  X-Content-Type-Options: nosniff
  X-Frame-Options: DENY
  Referrer-Policy: no-referrer
  Cross-Origin-Opener-Policy: same-origin
  Permissions-Policy: camera=(), geolocation=(), microphone=(), payment=(), usb=()
EOF
echo "Wrote $DIST/_headers"
