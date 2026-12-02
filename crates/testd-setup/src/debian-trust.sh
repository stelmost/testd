# Included by lib.rs; paths are shell-quoted by Rust. An empty links directory selects Fedora.
check_debian_directory() {
	[ -d "$trust_links_directory" ] && [ ! -L "$trust_links_directory" ]
}

check_debian_pem() {
	[ -n "$trust_links_directory" ] || return 0
	check_debian_directory || return 1
	trust_pem="$trust_links_directory/testd-root.pem"
	if [ -e "$trust_pem" ] || [ -L "$trust_pem" ]; then
		[ -L "$trust_pem" ] && [ "$(readlink -- "$trust_pem")" = "$trust_anchor" ] || return 1
	fi
}

# Removal calls this only after validating the receipt and any remaining anchor.
# Only OpenSSL hash names pointing to the known PEM alias belong to this chain.
# Hash collisions pointing elsewhere and other administrator-created aliases are preserved.
debian_hash_links() {
	for trust_link in "$trust_links_directory"/????????.*; do
		trust_name=${trust_link##*/}
		trust_hash=${trust_name%.*}
		trust_number=${trust_name##*.}
		case "$trust_hash" in *[!0-9a-fA-F]*) continue ;; esac
		case "$trust_number" in ''|*[!0-9]*) continue ;; esac
		[ -L "$trust_link" ] || continue
		trust_target=$(readlink -- "$trust_link") || return 1
		case "$trust_target" in
			testd-root.pem|"$trust_pem")
				case "$1" in
					check) return 1 ;;
					remove) rm -- "$trust_link" || return 1 ;;
					*) return 1 ;;
				esac ;;
		esac
	done
}

require_debian_links_absent() {
	[ -n "$trust_links_directory" ] || return 0
	check_debian_directory || return 1
	trust_pem="$trust_links_directory/testd-root.pem"
	[ ! -e "$trust_pem" ] && [ ! -L "$trust_pem" ] || return 1
	debian_hash_links check
}

remove_debian_links() {
	[ -n "$trust_links_directory" ] || return 0
	check_debian_pem || return 1
	debian_hash_links remove || return 1
	if [ -L "$trust_pem" ]; then
		[ "$(readlink -- "$trust_pem")" = "$trust_anchor" ] || return 1
		rm -- "$trust_pem" || return 1
	fi
}

# Ordinary update-ca-certificates can leave the bundle unchanged and skip rehashing
# after a local anchor disappears. Keep the receipt until both forms of trust are gone.
verify_debian_bundle_absent() {
	[ -n "$trust_links_directory" ] || return 0
	[ ! -e "$trust_anchor" ] && [ ! -L "$trust_anchor" ] || return 1
	[ -f "$trust_bundle" ] || return 1
	awk '
		/-----BEGIN CERTIFICATE-----/ { certificates++ }
		/[^[:space:]]/ { nonempty = 1 }
		END { if (nonempty && !certificates) exit 1 }
	' "$trust_bundle" || return 1
	# These long-standing OpenSSL commands decode every certificate without consulting host trust.
	openssl crl2pkcs7 -nocrl -certfile "$trust_bundle" -out "$temporary.pkcs7" || return 1
	openssl pkcs7 -in "$temporary.pkcs7" -print_certs -out "$temporary.bundle" || return 1
	awk '
		/-----BEGIN CERTIFICATE-----/ { inside = 1; body = ""; next }
		/-----END CERTIFICATE-----/ {
			if (FILENAME == ARGV[1]) expected = body
			else if (body == expected) found = 1
			inside = 0
			next
		}
		inside { gsub(/[[:space:]]/, ""); body = body $0 }
		END { if (expected == "" || found) exit 1 }
	' "$temporary" "$temporary.bundle"
}
