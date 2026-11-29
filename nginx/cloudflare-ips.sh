#!/bin/sh
# Writes Cloudflare's address ranges for nginx, from the lists Cloudflare publishes:
#   nginx/cloudflare/realip.conf   set_real_ip_from lines: whose CF-Connecting-IP is believed
#   nginx/cloudflare/allow.conf    geo lines: who may connect at all
#
# Run it before the first start, and now and then (Cloudflare adds ranges rarely, and says so
# in advance), for example weekly from cron:
#   17 4 * * 1  /srv/msgproxy/nginx/cloudflare-ips.sh --reload
#
# The files are replaced only by lists that look right: a failed download or a page that is
# not a list leaves the files as they were, and the script fails.
#
#   --reload   then load the new lists into the running nginx (docker compose exec ... reload)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
out="$here/cloudflare"
base="${CLOUDFLARE_IPS_BASE:-https://www.cloudflare.com}"
reload=0
[ "${1:-}" = "--reload" ] && reload=1

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

fetch() {
    # -f: an HTTP error is a failure; no redirects to elsewhere.
    if ! curl -fsS --max-time 30 --proto '=https,http' -o "$tmp/$1" "$base/$1/"; then
        echo "cloudflare-ips: could not download $base/$1/; nothing was changed" >&2
        exit 1
    fi
}

# Each line one range, and nothing else; at least $3 of them.
check() {
    file=$1 pattern=$2 least=$3
    tr -d '\r' < "$tmp/$file" | sed '/^[[:space:]]*$/d' > "$tmp/$file.clean"
    if grep -Evq "$pattern" "$tmp/$file.clean"; then
        echo "cloudflare-ips: $base/$file/ is not a list of ranges; nothing was changed" >&2
        exit 1
    fi
    count=$(wc -l < "$tmp/$file.clean" | tr -d ' ')
    if [ "$count" -lt "$least" ]; then
        echo "cloudflare-ips: $base/$file/ has $count ranges, fewer than $least; nothing was changed" >&2
        exit 1
    fi
}

fetch ips-v4
fetch ips-v6
check ips-v4 '^([0-9]{1,3}\.){3}[0-9]{1,3}/[0-9]{1,2}$' 5
check ips-v6 '^[0-9a-fA-F:]+:[0-9a-fA-F:]*/[0-9]{1,3}$' 3

mkdir -p "$out"
stamp="# From $base/ips-v4/ and $base/ips-v6/ on $(date -u +%Y-%m-%dT%H:%M:%SZ) by nginx/cloudflare-ips.sh."
{
    echo "$stamp"
    cat "$tmp/ips-v4.clean" "$tmp/ips-v6.clean" | sed 's/^/set_real_ip_from /; s/$/;/'
} > "$tmp/realip.conf"
{
    echo "$stamp"
    cat "$tmp/ips-v4.clean" "$tmp/ips-v6.clean" | sed 's/$/ 1;/'
} > "$tmp/allow.conf"
chmod 644 "$tmp/realip.conf" "$tmp/allow.conf"
# Replaced whole, never half-written.
mv "$tmp/realip.conf" "$out/realip.conf.new" && mv "$out/realip.conf.new" "$out/realip.conf"
mv "$tmp/allow.conf" "$out/allow.conf.new" && mv "$out/allow.conf.new" "$out/allow.conf"
echo "cloudflare-ips: $(wc -l < "$tmp/ips-v4.clean" | tr -d ' ') IPv4 and $(wc -l < "$tmp/ips-v6.clean" | tr -d ' ') IPv6 ranges written to $out"

if [ "$reload" = 1 ]; then
    cd "$here/.."
    docker compose -f compose.prod.yaml exec -T nginx nginx -s reload
    echo "cloudflare-ips: nginx reloaded"
fi
