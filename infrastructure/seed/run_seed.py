"""Run the Backend's synthetic seed for `nabsctl demo-data` on the stack's private network.

nabsctl copies the seed out of the Master Data image to /opt/nabs/seed and creates a
temporary administrator in Registry; this runner adds a temporary Keycloak client that may
sign that user in, takes one access token, runs the seed against Master Data, Inventory and
Sales (and Procurement, Documents and Manufacturing when they run and the seed can fill
them), and deletes the
client again. Standard input: one JSON line with username, password,
profile, tenant and organization, and optionally `organizations`: the installation's companies the
temporary administrator may fill. When the profile is machine-builder, the seed names its demo
companies (DEMO_COMPANIES) and two organizations are given, each company goes into its own
organization, the first (German) one into the installation's own company. Standard output: the
seed's JSON summary of the first company, with `companies` listing each loaded company. Exit status 3:
a company already has data of its own. Environment (from identity-setup): KEYCLOAK_URL,
KEYCLOAK_ADMIN_PASSWORD. Prints no secret.
"""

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

KEYCLOAK = os.environ["KEYCLOAK_URL"].rstrip("/")
REALM = "nabs"
MASTER_DATA = "http://master-data:8080"
INVENTORY = "http://inventory:8093"
SALES = "http://sales:8092"
# Optional owners: passed only when they run and the seed names them in HISTORY_SERVICES.
OPTIONAL = {"procurement": ("http://procurement:8094", "/v1/procurement/order-purchase-orders?limit=1"),
            "documents": ("http://documents:8100", "/v1/documents?limit=1"),
            "manufacturing": ("http://manufacturing:8090", "/v1/manufacturing/boms?limit=1")}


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


def main():
    config = json.loads(sys.stdin.readline())
    if config["profile"] not in getattr(seed_master_data, "PROFILES", {config["profile"]: None}):
        sys.exit(f"demo-data: this release's seed has no profile {config['profile']}; update with nabsctl update")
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
        token = ok(call("POST", f"{KEYCLOAK}/realms/{REALM}/protocol/openid-connect/token", form={
            "grant_type": "password", "client_id": client_id, "username": config["username"],
            "password": config["password"]}), "the temporary sign-in")["access_token"]
        organizations = config.get("organizations") or [config["organization"]]
        profiles = [config["profile"]]
        companies = getattr(seed_master_data, "DEMO_COMPANIES", ())
        if config["profile"] == "machine-builder" and len(companies) > 1 and len(organizations) > 1:
            profiles = list(companies)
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
        loaded = []
        for profile, organization in zip(profiles, organizations):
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
