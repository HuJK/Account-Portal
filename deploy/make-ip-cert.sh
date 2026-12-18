#!/usr/bin/env bash
# The certificate nginx shows whoever connects by address (deploy/nginx-account-portal.conf):
# one for that IP address, from the portal's own CA. Machines trust that CA (`ca_file`), so
# they do not depend on a public certificate being renewed in time.
#
#   make-ip-cert.sh <address> [dir]        dir defaults to /etc/account-portal/tls
#
# Makes dir/ca.crt + ca.key (EC P-256, 10 years) when they are not there; to keep a CA the
# nodes already trust, put its certificate and key there first. Then makes dir/ip.crt +
# ip.key for the address, valid 825 days (the longest macOS accepts, for browsers that trust
# the CA). Copy ca.crt to PORTAL_DOWNLOADS/ca.pem for node installs. Run it again before the
# address certificate ends, then `systemctl reload nginx`; the CA stays.
set -euo pipefail
addr=${1:?usage: make-ip-cert.sh <address> [dir]}
dir=${2:-/etc/account-portal/tls}
umask 077
mkdir -p "$dir"

if [ ! -s "$dir/ca.key" ]; then
	openssl ecparam -name prime256v1 -genkey -noout -out "$dir/ca.key"
	openssl req -x509 -new -key "$dir/ca.key" -sha256 -days 3650 -subj "/CN=Account Portal CA" \
		-addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
		-out "$dir/ca.crt"
fi

# Not past the CA's own end.
end=$(openssl x509 -in "$dir/ca.crt" -noout -enddate | cut -d= -f2)
left=$((($(date -d "$end" +%s) - $(date +%s)) / 86400 - 1))
days=$((left < 825 ? left : 825))
[ "$days" -gt 30 ] || {
	echo "make-ip-cert: the CA in $dir ends in $left days; move it away and run again for a new one" >&2
	exit 1
}

ext=$(mktemp)
trap 'rm -f "$ext" "$dir/ip.csr" "$dir/ip.key.new" "$dir/ip.crt.new"' EXIT
printf 'subjectAltName=IP:%s\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n' \
	"$addr" >"$ext"
openssl ecparam -name prime256v1 -genkey -noout -out "$dir/ip.key.new"
openssl req -new -key "$dir/ip.key.new" -subj "/CN=$addr" -out "$dir/ip.csr"
openssl x509 -req -in "$dir/ip.csr" -CA "$dir/ca.crt" -CAkey "$dir/ca.key" -set_serial "0x$(openssl rand -hex 16)" \
	-sha256 -days "$days" -extfile "$ext" -out "$dir/ip.crt.new"
mv "$dir/ip.key.new" "$dir/ip.key"
mv "$dir/ip.crt.new" "$dir/ip.crt"
chmod 644 "$dir/ca.crt" "$dir/ip.crt"
openssl verify -CAfile "$dir/ca.crt" "$dir/ip.crt"
openssl x509 -in "$dir/ip.crt" -noout -subject -enddate -ext subjectAltName
