"""Run the Backend's synthetic seed for `nabsctl demo-data` on the stack's private network.

nabsctl copies the seed out of the Master Data image to /opt/nabs/seed and creates a
temporary administrator in Registry; this runner adds a temporary Keycloak client that may
sign that user in, takes one access token, runs the seed against Master Data, Inventory and
Sales (and Procurement, Documents, Manufacturing and Registry when they run and the seed can
fill them), and deletes the
client again. Standard input: one JSON line with username, password, tenant and `companies`:
the demo companies the temporary administrator may fill, each a seed profile and its
organization, the installation's own first. `warehouse` names the demo person who books the
stock: they get a new random password, so that the journal keeps a name when the administrator is
gone. With `people` (username and password each) nothing is loaded: each of them only gets
working time of their own in those companies. A profile this release's seed lacks is left out.
Standard output: the seed's JSON summary of the first company, with `companies` listing each
loaded company. Exit status 3: a company already has data of its own. Environment (from identity-setup): KEYCLOAK_URL,
KEYCLOAK_ADMIN_PASSWORD. Prints no secret.
"""

import datetime
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, "/opt/nabs/seed")
import seed_master_data  # noqa: E402
from seed_master_data import Client  # noqa: E402

KEYCLOAK = os.environ["KEYCLOAK_URL"].rstrip("/")
REALM = "nabs"
MASTER_DATA = "http://master-data:8080"
INVENTORY = "http://inventory:8093"
SALES = "http://sales:8092"
# Optional owners: passed only when they run and the seed names them in HISTORY_SERVICES.
OPTIONAL = {"procurement": ("http://procurement:8094", "/v1/procurement/order-purchase-orders?limit=1"),
            "documents": ("http://documents:8100", "/v1/documents?limit=1"),
            "manufacturing": ("http://manufacturing:8090", "/v1/manufacturing/boms?limit=1"),
            "registry": ("http://registry-peer:8096", "/v1/registry/functions")}


def call(method, url, token=None, body=None, form=None, headers=None):
    headers = {"Accept": "application/json", **(headers or {})}
    data = None
    if token:
        headers["Authorization"] = "Bearer " + token
    if body is not None:
        data, headers["Content-Type"] = json.dumps(body).encode(), "application/json"
    if form is not None:
        data = urllib.parse.urlencode(form).encode()
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=20) as response:
            status, text = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, text = error.code, error.read()
    except (urllib.error.URLError, TimeoutError, ConnectionError):
        return 0, None
    return status, (json.loads(text) if text and text[:1] in b"[{" else None)


def ok(result, what):
    status, body = result
    if status >= 300:
        sys.exit(f"demo-data: {what} answered HTTP {status}")
    return body


def sign_in(client_id, username, password):
    return call("POST", f"{KEYCLOAK}/realms/{REALM}/protocol/openid-connect/token", form={
        "grant_type": "password", "client_id": client_id, "username": username, "password": password})


def warehouse_token(admin, client_id, username):
    """Sign the warehouse person in with a password nobody else knows; none if that fails."""
    users = f"{KEYCLOAK}/admin/realms/{REALM}/users"
    status, found = call("GET", f"{users}?exact=true&username={urllib.parse.quote(username)}", admin)
    if status != 200 or not found:
        return None
    password = secrets.token_hex(24)
    call("PUT", f"{users}/{found[0]['id']}/reset-password", admin,
         {"type": "password", "value": password, "temporary": False})
    status, answer = sign_in(client_id, username, password)
    return answer["access_token"] if status == 200 else None


def own_weeks(config, companies, client_id):
    """A nicety: whoever cannot sign in or record working time goes without."""
    import demo_functions
    # The seed comes with the installed release, which can be older than this file.
    own_week = getattr(demo_functions, "own_week", None)
    filled = 0
    today = datetime.datetime.now(datetime.timezone.utc).date()
    for person in config["people"] if own_week else ():
        status, answer = sign_in(client_id, person["username"], person["password"])
        if status != 200:
            continue
        for profile, organization in companies:
            registry = Client(OPTIONAL["registry"][0], config["tenant"], organization, answer["access_token"])
            try:
                filled += own_week(registry, profile, person["username"], today)
            except seed_master_data.SeedError as error:
                print(f"demo-data: no working time for {person['username']}: {error}", file=sys.stderr)
    print(json.dumps({"state": "loaded", "own_weeks": filled}))


def main():
    config = json.loads(sys.stdin.readline())
    companies = [(company["profile"], company["organization"]) for company in config["companies"]
                 if company["profile"] in seed_master_data.PROFILES]
    if not companies:
        sys.exit("demo-data: this release's seed has none of the demo profiles; update with nabsctl update")
    admin = ok(call("POST", f"{KEYCLOAK}/realms/master/protocol/openid-connect/token", form={
        "grant_type": "password", "client_id": "admin-cli", "username": "admin",
        "password": os.environ["KEYCLOAK_ADMIN_PASSWORD"]}), "Keycloak sign-in")["access_token"]
    clients = f"{KEYCLOAK}/admin/realms/{REALM}/clients"
    client_id = "nabsctl-seed-" + secrets.token_hex(4)
    ok(call("POST", clients, admin, {
        "clientId": client_id, "name": "nabsctl demo-data (temporary)", "protocol": "openid-connect",
        "enabled": True, "publicClient": True, "standardFlowEnabled": False,
        "implicitFlowEnabled": False, "directAccessGrantsEnabled": True,
        "attributes": {"access.token.lifespan": "3600"},
        "protocolMappers": [{
            "name": "NABS audience", "protocol": "openid-connect",
            "protocolMapper": "oidc-audience-mapper",
            "config": {"included.custom.audience": "nabs", "access.token.claim": "true",
                       "id.token.claim": "false"}}],
    }), "creating the temporary client")
    created = ok(call("GET", f"{clients}?clientId={client_id}", admin), "finding the temporary client")
    try:
        if config.get("people"):
            own_weeks(config, companies, client_id)
            return
        token = ok(sign_in(client_id, config["username"], config["password"]),
                   "the temporary sign-in")["access_token"]
        warehouse = config.get("warehouse") and warehouse_token(admin, client_id, config["warehouse"])
        extra = []
        optional = []
        for name in getattr(seed_master_data, "HISTORY_SERVICES", ()):
            if name not in OPTIONAL:
                continue
            url, reader = OPTIONAL[name]
            # Not running in this deployment (its profile is off): the seed goes without it.
            if call("GET", f"{url}/health/live")[0] == 0:
                continue
            optional.append(url + reader)
            extra += [f"--{name}-url", url]
        os.environ["NABS_SEED_TOKEN"] = token
        if warehouse:
            os.environ["NABS_SEED_WAREHOUSE_TOKEN"] = warehouse
        loaded = []
        for profile, organization in companies:
            # Registry's role assignment reaches every owner within seconds, but each owner
            # reloads it on its own: wait until all that the seed writes accept the token.
            scope = {"X-Nabs-Tenant": config["tenant"], "X-Nabs-Organization": organization}
            readers = [(f"{MASTER_DATA}/v1/company-profile", (200, 404)),
                       (f"{INVENTORY}/v1/inventory/warehouses?limit=1", (200,)),
                       (f"{SALES}/v1/sales/quotations", (200,))] + [(url, (200,)) for url in optional]
            deadline = time.monotonic() + 60
            while any(call("GET", url, token, headers=scope)[0] not in accepted for url, accepted in readers):
                if time.monotonic() > deadline:
                    sys.exit("demo-data: the temporary administrator got no permissions")
                time.sleep(1)
            while warehouse and call("GET", readers[1][0], warehouse, headers=scope)[0] != 200:
                if time.monotonic() > deadline:
                    # The administrator books instead.
                    del os.environ["NABS_SEED_WAREHOUSE_TOKEN"]
                    warehouse = None
                    break
                time.sleep(1)
            summary = seed_master_data.main([
                "--base-url", MASTER_DATA, "--inventory-url", INVENTORY,
                "--sales-url", SALES, *extra, "--tenant", config["tenant"],
                "--organization", organization, "--profile", profile,
                "--into-empty-company", "--json"])
            loaded.append((profile, organization, summary))
        first = dict(loaded[0][2])
        first["companies"] = [{"profile": profile, "organization": organization, "state": summary["state"]}
                              for profile, organization, summary in loaded]
        if any(summary["state"] == "loaded" for _, _, summary in loaded):
            first["state"] = "loaded"
        print(json.dumps(first, sort_keys=True))
    finally:
        admin = ok(call("POST", f"{KEYCLOAK}/realms/master/protocol/openid-connect/token", form={
            "grant_type": "password", "client_id": "admin-cli", "username": "admin",
            "password": os.environ["KEYCLOAK_ADMIN_PASSWORD"]}), "Keycloak sign-in")["access_token"]
        call("DELETE", f"{clients}/{created[0]['id']}", admin)


if __name__ == "__main__":
    main()
