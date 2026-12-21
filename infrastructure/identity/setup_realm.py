"""Give Registry its Keycloak client for user management, on every start.

Creates or updates the confidential client `nabs-users` in the `nabs` realm with the
secret from compose.env and the `kc-admin-api` client scope, gives its service account
only the realm-management roles that user management needs (view-users, manage-users,
view-events, and view-clients, manage-clients for the API accesses of other systems), adds the client scope
`nabs-api-access` with the NABS audience to the realm's default scopes for new clients, records sign-in events for "last sign-in" and sets the sign-in session times
(signed out after 2 hours without activity, at the latest after 12 hours). New and existing installations take this same path, and running it
again changes nothing. Signs in with the bootstrap Keycloak administrator.
Environment: KEYCLOAK_URL, KEYCLOAK_ADMIN_PASSWORD, USERS_CLIENT_SECRET. Prints no secret.

With `--public-demo` (from `nabsctl demo-data`, only on a disposable deployment) it instead
reads {"username", "password", "policy"} or {"username": null} from standard input. With a
user it sets the realm's password policy to `policy`, selects the login theme nabs-demo-v1,
records the account in the realm attributes that theme shows, and sets the account's
password. Without one it undoes that, if it was done: the standard policy, nabs-v1 and no
demo attributes. Running it again changes nothing.
"""

import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ["KEYCLOAK_URL"].rstrip("/")
REALM = "nabs"
CLIENT = "nabs-users"
ROLES = ("view-users", "manage-users", "view-events", "view-clients", "manage-clients")
ADMIN_API_SCOPE = "kc-admin-api"
# Every new client gets this scope: it adds the NABS audience to the tokens of the API accesses
# that Registry creates, since Keycloak refuses protocol mappers from an account that only
# manages clients.
API_ACCESS_SCOPE = {
    "name": "nabs-api-access", "protocol": "openid-connect",
    "attributes": {"include.in.token.scope": "false", "display.on.consent.screen": "false"},
    "protocolMappers": [{
        "name": "NABS audience", "protocol": "openid-connect",
        "protocolMapper": "oidc-audience-mapper",
        "config": {"included.custom.audience": "nabs", "access.token.claim": "true",
                   "id.token.claim": "false"}}],
}
SECRET = os.environ["USERS_CLIENT_SECRET"].strip()
DEADLINE = time.monotonic() + int(os.environ.get("WAIT_SECONDS", "300"))
EVENTS_KEPT_SECONDS = 365 * 24 * 60 * 60
STANDARD = {"passwordPolicy": "length(12) and notUsername", "loginTheme": "nabs-v1"}
DEMO_THEME = "nabs-demo-v1"
DEMO_ATTRIBUTES = ("nabsPublicDemoUsername", "nabsPublicDemoPassword")
SESSION = {"ssoSessionIdleTimeout": 2 * 60 * 60, "ssoSessionMaxLifespan": 12 * 60 * 60}


def call(method, path, token=None, body=None, form=None):
    headers = {"Accept": "application/json"}
    data = None
    if token:
        headers["Authorization"] = "Bearer " + token
    if body is not None:
        data, headers["Content-Type"] = json.dumps(body).encode(), "application/json"
    if form is not None:
        data = urllib.parse.urlencode(form).encode()
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    request = urllib.request.Request(BASE + path, data=data, headers=headers, method=method)
    with urllib.request.urlopen(request, timeout=10) as response:
        text = response.read()
    return json.loads(text) if text else None


def admin_token():
    return call("POST", "/realms/master/protocol/openid-connect/token", form={
        "grant_type": "password", "client_id": "admin-cli", "username": "admin",
        "password": os.environ["KEYCLOAK_ADMIN_PASSWORD"]})["access_token"]


def setup(token):
    admin = f"/admin/realms/{REALM}"
    wanted = {"clientId": CLIENT, "name": "Not Another Business System user management",
              "protocol": "openid-connect",
              "enabled": True, "publicClient": False, "serviceAccountsEnabled": True,
              "standardFlowEnabled": False, "implicitFlowEnabled": False,
              "directAccessGrantsEnabled": False, "clientAuthenticatorType": "client-secret",
              "secret": SECRET}
    found = call("GET", f"{admin}/clients?clientId={CLIENT}", token)
    if found:
        client = found[0]["id"]
        call("PUT", f"{admin}/clients/{client}", token, {**found[0], **wanted})
    else:
        call("POST", f"{admin}/clients", token, wanted)
        client = call("GET", f"{admin}/clients?clientId={CLIENT}", token)[0]["id"]

    # Keycloak accepts a token at its Admin API only with the audience that the built-in
    # `kc-admin-api` client scope adds; without it every call answers 401.
    scopes = call("GET", f"{admin}/client-scopes", token)
    admin_api = next(scope["id"] for scope in scopes if scope["name"] == ADMIN_API_SCOPE)
    defaults = {scope["id"] for scope in call("GET", f"{admin}/clients/{client}/default-client-scopes", token)}
    if admin_api not in defaults:
        call("PUT", f"{admin}/clients/{client}/default-client-scopes/{admin_api}", token)

    access = next((scope["id"] for scope in scopes if scope["name"] == API_ACCESS_SCOPE["name"]), None)
    if access is None:
        call("POST", f"{admin}/client-scopes", token, API_ACCESS_SCOPE)
        access = next(scope["id"] for scope in call("GET", f"{admin}/client-scopes", token)
                      if scope["name"] == API_ACCESS_SCOPE["name"])
    if access not in {scope["id"] for scope in call("GET", f"{admin}/default-default-client-scopes", token)}:
        call("PUT", f"{admin}/default-default-client-scopes/{access}", token)

    account = call("GET", f"{admin}/clients/{client}/service-account-user", token)["id"]
    management = call("GET", f"{admin}/clients?clientId=realm-management", token)[0]["id"]
    roles = [call("GET", f"{admin}/clients/{management}/roles/{name}", token) for name in ROLES]
    mapped = f"{admin}/users/{account}/role-mappings/clients/{management}"
    held = {role["name"] for role in call("GET", mapped, token)}
    missing = [role for role in roles if role["name"] not in held]
    if missing:
        call("POST", mapped, token, missing)
    extra = [role for role in call("GET", mapped, token) if role["name"] not in ROLES]
    if extra:
        call("DELETE", mapped, token, extra)

    realm = call("GET", admin, token)
    if any(realm.get(key) != value for key, value in SESSION.items()):
        call("PUT", admin, token, SESSION)

    events = call("GET", f"{admin}/events/config", token)
    types = set(events.get("enabledEventTypes") or [])
    if not events.get("eventsEnabled") or "LOGIN" not in types:
        events.update({"eventsEnabled": True, "enabledEventTypes": sorted(types | {"LOGIN"}),
                       "eventsExpiration": events.get("eventsExpiration") or EVENTS_KEPT_SECONDS})
        call("PUT", f"{admin}/events/config", token, events)


def public_demo(token, demo):
    admin = f"/admin/realms/{REALM}"
    realm = call("GET", admin, token)
    attributes = realm.get("attributes") or {}
    if demo.get("username"):
        username, password = demo["username"], demo["password"]
        found = call("GET", f"{admin}/users?exact=true&username={urllib.parse.quote(username)}", token)
        if not found:
            raise SystemExit(f"public demo user {username} does not exist in Keycloak")
        wanted = {"passwordPolicy": demo["policy"], "loginTheme": DEMO_THEME}
        values = dict(zip(DEMO_ATTRIBUTES, (username, password)))
    elif realm.get("loginTheme") == DEMO_THEME or any(key in attributes for key in DEMO_ATTRIBUTES):
        wanted, values = STANDARD, {}
    else:
        return "no public demo account"
    # Keycloak replaces the realm's attributes with the map it is given, so send all of them.
    kept = {key: value for key, value in attributes.items() if key not in DEMO_ATTRIBUTES}
    if any(realm.get(key) != value for key, value in wanted.items()) or attributes != {**kept, **values}:
        call("PUT", admin, token, {**wanted, "attributes": {**kept, **values}})
    if values:
        call("PUT", f"{admin}/users/{found[0]['id']}/reset-password", token,
             {"type": "password", "value": password, "temporary": False})
        return f"public demo account {username}; password policy {demo['policy']}"
    return "public demo account removed; standard password policy and theme"


demo = json.loads(sys.stdin.readline()) if sys.argv[1:] == ["--public-demo"] else None
if not SECRET:
    sys.exit("USERS_CLIENT_SECRET is empty; run nabsctl update")
while True:
    try:
        if demo is not None:
            print(public_demo(admin_token(), demo))
            sys.exit(0)
        setup(admin_token())
        break
    except (OSError, ValueError, KeyError, IndexError, StopIteration, urllib.error.HTTPError) as error:
        if time.monotonic() > DEADLINE:
            sys.exit(f"Keycloak realm not set up: {type(error).__name__}"
                     f"{f' HTTP {error.code}' if isinstance(error, urllib.error.HTTPError) else ''}")
        time.sleep(3)
print(f"Keycloak client {CLIENT} ready with {', '.join(ROLES)}; sessions idle 2 h, max 12 h")
