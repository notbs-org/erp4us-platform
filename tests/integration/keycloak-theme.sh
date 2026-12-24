#!/bin/sh
# Exercise presentation with disposable credentials on loopback only.
set -eu
umask 077
root=$(CDPATH='' cd "$(dirname "$0")/../.." && pwd)
theme="$root/infrastructure/keycloak/themes/nabs-v1"
browser="$root/tests/integration/keycloak-theme"

port=${NABS_THEME_PORT:-29443}
callback_port=${NABS_THEME_CALLBACK_PORT:-29444}
for candidate in "$port" "$callback_port"; do
    case "$candidate" in
        ''|0*|*[!0-9]*|??????*) echo 'Use ports between 1024 and 65535.' >&2; exit 2 ;;
    esac
    if [ "$candidate" -lt 1024 ] || [ "$candidate" -gt 65535 ]; then
        echo 'Use ports between 1024 and 65535.' >&2
        exit 2
    fi
done
[ "$port" -ne "$callback_port" ] || { echo 'Use distinct ports.' >&2; exit 2; }
if [ ! -x "$browser/node_modules/.bin/playwright" ]; then
    echo 'Install the locked browser dependencies first (see infrastructure/keycloak/README.md).' >&2
    exit 1
fi
origin="https://127.0.0.1:$port"
fixture=$(mktemp -d "${TMPDIR:-/tmp}/nabs-theme.XXXXXX")
image="nabs-theme-rehearsal:${fixture##*.}"
cleanup() {
    status=$?
    if [ -s "$fixture/container.cid" ]; then
        docker rm -fv "$(cat "$fixture/container.cid")" >/dev/null || status=1
    fi
    if docker image inspect "$image" >/dev/null 2>&1; then
        docker image rm "$image" >/dev/null || status=1
    fi
    rm -f "$fixture/container.cid" "$fixture/tls.crt" "$fixture/tls.key" \
        "$fixture/theme-check-realm.json" || status=1
    rmdir "$fixture" || status=1
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# Use the published build of this exact Dockerfile and patch when one exists;
# building Keycloak from source with Maven takes long and depends on Maven Central.
context="$root/infrastructure/preview-identity"
source_tag=$(cat "$context/Dockerfile" "$context/guava-dependency.patch" | sha256sum | cut -c1-16)
prebuilt="${NABS_PREVIEW_IDENTITY_REPOSITORY:-ghcr.io/notbs-org/preview-keycloak}:src-$source_tag"
if docker pull --platform linux/amd64 "$prebuilt" >/dev/null 2>&1; then
    docker tag "$prebuilt" "$image"
    docker image rm "$prebuilt" >/dev/null
else
    echo "No published $prebuilt; building from source." >&2
    docker build --platform linux/amd64 --tag "$image" "$context"
fi
image_id=$(docker image inspect --format '{{.Id}}' "$image")
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=127.0.0.1' \
    -addext 'subjectAltName=IP:127.0.0.1' -keyout "$fixture/tls.key" -out "$fixture/tls.crt" 2>/dev/null

export NABS_THEME_ORIGIN="$origin"
export NABS_THEME_CALLBACK_PORT="$callback_port"
NABS_THEME_PASSWORD="Theme-$(openssl rand -hex 20)"
export NABS_THEME_PASSWORD
python3 - "$fixture/theme-check-realm.json" <<'PY'
import json
import os
import sys
from pathlib import Path


def user(username, required_actions=()):
    return {
        "username": username, "enabled": True, "firstName": "Theme", "lastName": "Check",
        "email": f"{username}@example.test",
        "requiredActions": list(required_actions),
        "credentials": [{"type": "password", "value": os.environ["NABS_THEME_PASSWORD"]}],
    }


Path(sys.argv[1]).write_text(json.dumps({
    "realm": "theme-check", "enabled": True, "displayName": "Not Another Business System",
    "registrationAllowed": False,
    "loginTheme": "nabs-v1", "internationalizationEnabled": True,
    "supportedLocales": ["en", "de"], "defaultLocale": "en", "resetPasswordAllowed": True,
    "clients": [{
        "clientId": "theme-browser", "description": "Synthetic <b>Works</b>\nPlant North", "protocol": "openid-connect",
        "publicClient": True, "standardFlowEnabled": True,
        "directAccessGrantsEnabled": False, "implicitFlowEnabled": False,
        "redirectUris": [f"http://127.0.0.1:{os.environ['NABS_THEME_CALLBACK_PORT']}/return"],
        "attributes": {"pkce.code.challenge.method": "S256"},
    }],
    "users": [user("theme-reader"), user("theme-update", ("UPDATE_PASSWORD",))],
}) + "\n")
PY
# The private host directory is never mounted; only these disposable files are.
chmod 644 "$fixture/tls.key" "$fixture/tls.crt" "$fixture/theme-check-realm.json"
docker run -d --pull never --platform linux/amd64 --cidfile "$fixture/container.cid" \
    --cap-drop ALL --security-opt no-new-privileges:true --memory 768m --cpus 2 \
    -e 'JAVA_OPTS_KC_HEAP=-Xms96m -Xmx384m' \
    -p "127.0.0.1:$port:8443" \
    --mount "type=bind,src=$theme,dst=/opt/keycloak/themes/nabs-v1,readonly" \
    --mount "type=bind,src=$fixture/tls.crt,dst=/opt/keycloak/theme-check.crt,readonly" \
    --mount "type=bind,src=$fixture/tls.key,dst=/opt/keycloak/theme-check.key,readonly" \
    --mount "type=bind,src=$fixture/theme-check-realm.json,dst=/opt/keycloak/data/import/theme-check-realm.json,readonly" \
    "$image_id" start-dev --import-realm --hostname="$origin" --http-enabled=false \
    --https-certificate-file=/opt/keycloak/theme-check.crt \
    --https-certificate-key-file=/opt/keycloak/theme-check.key >/dev/null

python3 - "$origin" "$fixture/tls.crt" <<'PY'
import ssl
import sys
import time
from urllib.error import URLError
from urllib.request import HTTPSHandler, ProxyHandler, build_opener

origin, certificate = sys.argv[1:]
opener = build_opener(ProxyHandler({}), HTTPSHandler(context=ssl.create_default_context(cafile=certificate)))
deadline = time.monotonic() + 90
while time.monotonic() < deadline:
    try:
        with opener.open(origin + "/realms/theme-check/.well-known/openid-configuration",
                         timeout=2) as response:
            if response.status == 200:
                break
    except (URLError, TimeoutError, ConnectionError):
        pass
    time.sleep(1)
else:
    raise SystemExit("Disposable Keycloak realm did not become ready")
PY

cd "$browser"
./node_modules/.bin/playwright test
