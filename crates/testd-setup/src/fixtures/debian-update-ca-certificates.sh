#!/bin/sh
# Model Debian's ordinary update: removing a local anchor alone does not trigger rehashing.
# TESTD_DEBIAN_CA_UPDATER selects the native utility for the same disposable-directory tests.
set -eu
while [ "$#" -gt 0 ]; do
	case "$1" in
		--certsconf) configuration=$2 ;;
		--certsdir) system_certificates=$2 ;;
		--localcertsdir) local_certificates=$2 ;;
		--etccertsdir) certificates=$2 ;;
		--hooksdir) hooks=$2 ;;
		*) exit 2 ;;
	esac
	shift 2
done
[ -s "$configuration" ] && [ -d "$hooks" ]
bundle="$certificates/ca-certificates.crt"
: > "$bundle.new"
changed=0
for directory in "$system_certificates" "$local_certificates"; do
	for certificate in "$directory"/*.crt; do
		[ -f "$certificate" ] || continue
		name=${certificate##*/}
		pem="$certificates/${name%.crt}.pem"
		if [ ! -e "$pem" ] || [ "$(readlink -- "$pem")" != "$certificate" ]; then
			ln -sf -- "$certificate" "$pem"
			changed=1
		fi
		cat "$certificate" >> "$bundle.new"
		printf '\n' >> "$bundle.new"
	done
done
if [ "$changed" = 1 ]; then
	for link in "$certificates"/*; do
		if [ -L "$link" ] && [ ! -e "$link" ]; then rm -- "$link"; fi
	done
	openssl rehash "$certificates" > /dev/null
fi
if [ -s "$bundle.new" ]; then
	mv -- "$bundle.new" "$bundle"
else
	rm -- "$bundle.new"
fi
