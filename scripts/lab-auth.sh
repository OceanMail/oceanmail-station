#!/usr/bin/env bash
# Laboratory credential for lab and CI scripts (station #116).
#
# The Station's loopback diagnostic routes (/api/v1/station,
# /api/v1/queues/outbound*, /api/v1/security/storage) need a credential with
# station_status_read. Only /api/v1/health is public. Source this file, then:
#
#   lab_auth_setup            # new token, auth file, OCEANMAIL_LAB_AUTH_FILE
#   lab_curl URL              # curl -fsS with the token
#
# The token is random per run, expires after six hours and is never written
# to an evidence directory. Laboratory only: not a production credential.

# Print a new random token (64 lowercase hex characters).
lab_auth_new_token() {
    python3 -c 'import secrets; print(secrets.token_hex(32))'
}

# Print the Station laboratory auth file for one token. Permissions default
# to station_status_read; give others after the token to replace them.
lab_auth_json() { # token [permission...]
    python3 - "$@" <<'PY'
import json, sys, time
print(json.dumps({
    "laboratory_only": True,
    "credentials": [{
        "token": sys.argv[1],
        "user_id": "lab-status",
        "role": "operator",
        "permissions": sys.argv[2:] or ["station_status_read"],
        "device_id": "lab-script",
        "device_trusted": True,
        "account_grants": [],
        "expires_at_unix": int(time.time()) + 6 * 3600,
    }],
}))
PY
}

# Create the token and an owner-only auth file for a Station this shell
# starts, and export OCEANMAIL_LAB_AUTH_FILE and OCEANMAIL_LAB_MODE=1 for it
# (the file is ignored outside lab mode, station #188).
lab_auth_setup() {
    local dir
    LAB_TOKEN="$(lab_auth_new_token)"
    dir="$(mktemp -d "${TMPDIR:-/tmp}/oceanmail-lab-auth.XXXXXX")"
    (umask 077 && lab_auth_json "$LAB_TOKEN" >"$dir/auth.json")
    export OCEANMAIL_LAB_AUTH_FILE="$dir/auth.json"
    export OCEANMAIL_LAB_MODE=1
}

# curl -fsS with the laboratory token.
lab_curl() {
    curl -fsS -H "Authorization: Bearer $LAB_TOKEN" "$@"
}
