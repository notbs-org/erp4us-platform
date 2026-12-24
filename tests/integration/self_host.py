#!/usr/bin/env python3
"""Install Not Another Business System with `nabsctl init` and `nabsctl up` and prove it end to end.

Usage:
  self_host.py --nabsctl PATH --check-config
      Generate a stack and check the Compose model (no containers): no model service
      without a provider, the test model only when compose.env chooses models.mock.yaml.
  self_host.py --nabsctl PATH [--backend DIR] --ui DIR
      On a disposable Docker host: start the core with the Backend images pinned in
      images.lock (or built from --backend) and the UI built from its checkout, then
        (a) find the Keycloak console and master realm only on the loopback admin port, sign in through
            the real Keycloak login form with the generated administrator
            (authorization code + PKCE, as the Workspace does) and call the owners with
            that access token through the TLS proxy,
        (b) ask the Registry assistant, answered through LiteLLM and the test model, which
            compose.env chooses explicitly (NABS_MODEL_GATEWAY_CONFIG=models.mock.yaml),
        (c) upload a document to Documents (Garage) and download it unchanged, search it
            with the embedding route of the test model, then sign out with id_token_hint:
            no Keycloak confirmation, straight back to /local-access,
        (d) `nabsctl backup create` and `backup verify`, refuse a damaged copy, run
            `nabsctl update`, then `down` and `backup restore` into a new deployment and
            find the administrator, the article and the document again.
        (f) after (a): add a warehouse user through the users API, sign in as that user,
            change its roles and see the change apply, refuse to disable the last
            administrator, then remove the user; and the same with `nabsctl user` and
            `nabsctl role`.
        (h) after (f): connect a program over MCP as a person does: refused until an
            administrator switches it on, registration, sign-in with PKCE and consent, a
            read tool, the two kinds of tokens refused at each other's place, disconnected.
        (e) before (d): with the diagnostics profile and `nabsctl agent`, list the service
            releases, restart Master Data and let an update to a broken image roll back,
            all through the admin API.
        (i) before (d): `nabsctl renew-certificates` replaces the local CA; the proxy serves the
            new certificate and the old CA no longer verifies it.
        (g) after (d), on the disposable deployment with Sales, Purchasing and Inventory:
            `demo-data` refuses the company with data, `reset` refuses a wrong host name
            and `reset --yes` empties it; `demo-data --users` loads the seed with stock and
            open quotations and a user whose role writes everywhere but only reads in
            Administration; that user is the public demo account with the password `demo`,
            which the login page shows; it signs in and works; a second run changes nothing.
            Before that, compose.env loses the test model: `up` says it removed it, no model
            service runs and the assistant says it is off.
"""

import argparse
import base64
from hashlib import sha256
from html import unescape
from http.client import HTTPSConnection
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import ssl
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import parse_qs, urlencode, urlsplit
from uuid import uuid4

PLATFORM = Path(__file__).resolve().parents[2]
HOST = "nabs.localhost"
# The IDs of the installation's own company, which nabsctl init generated.
COMPANY = {}
DEMO_SECOND_ORGANIZATION = "b7c41e2a-5d3f-4c8e-9a61-2f0d8e7c5b39"
DEMO_THIRD_ORGANIZATION = "c4d9a3f6-1e27-4b85-b0c3-7a5e2d9f6b14"
CLIENT = "nabs-workspace"
# Counts objects per bucket with the Garage admin API from inside the private network.
COUNT = """
import json, urllib.request
token = open("/run/nabs/garage-admin-token").read().strip()
counts = {}
for bucket in ("documents", "article-images"):
    request = urllib.request.Request(f"http://object-storage:3903/v1/bucket?globalAlias={bucket}",
                                     headers={"Authorization": "Bearer " + token})
    counts[bucket] = json.load(urllib.request.urlopen(request, timeout=10))["objects"]
print(json.dumps(counts))
"""


class Site:
    """HTTPS to the proxy on loopback, verified against the installation's own CA."""

    def __init__(self, ca_file, port=443):
        self.context = ssl.create_default_context(cafile=str(ca_file))
        self.port = port
        self.cookies = {}

    def request(self, method, path, body=None, headers=None):
        raw = socket.create_connection(("127.0.0.1", self.port), timeout=60)
        connection = HTTPSConnection(HOST, self.port, context=self.context, timeout=60)
        connection.sock = self.context.wrap_socket(raw, server_hostname=HOST)
        headers = dict(headers or {})
        if self.cookies:
            headers["Cookie"] = "; ".join(f"{k}={v}" for k, v in self.cookies.items())
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            data = response.read()
            for header, value in response.getheaders():
                if header.lower() == "set-cookie":
                    name, _, rest = value.partition("=")
                    self.cookies[name.strip()] = rest.split(";", 1)[0]
            return response.status, dict((k.lower(), v) for k, v in response.getheaders()), data
        finally:
            connection.close()


def relative(url):
    parts = urlsplit(url)
    if parts.hostname not in (None, HOST):  # the consent page posts to a path of the same host
        raise RuntimeError(f"Unexpected redirect host in {url}")
    return parts.path + ("?" + parts.query if parts.query else "")


def form(html):
    match = re.search(r'<form[^>]*action="([^"]+)"', html)
    if not match:
        raise RuntimeError(f"No form on the Keycloak page: {html[:400]!r}")
    return relative(unescape(match.group(1)))


def accept(site, token, email):
    """The invited person sets a password with the link, which then ends."""
    headers = {"Content-Type": "application/json"}
    post = lambda action, body: site.request(
        "POST", f"/v1/registry/invitations:{action}", json.dumps(body), headers)
    status, _, body = post("read", {"token": token})
    if status != 200 or json.loads(body)["email"] != email:
        raise RuntimeError(f"The invitation does not name {email}: HTTP {status} {body[:200]!r}")
    password = secrets.token_urlsafe(18)
    # Keycloak's policy refuses the user name; the link works once.
    for choice, expected in ((email, 422), (password, 204), (password, 404)):
        status, _, body = post("accept", {"token": token, "password": choice})
        if status != expected:
            raise RuntimeError(f"Accepting the invitation: HTTP {status} instead of {expected} {body[:200]!r}")
    return password


def sign_in(site, username, password, shows=None):
    """Authorization code flow with PKCE through Keycloak's own pages, as a browser does; the
    login page must contain `shows` if given."""
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    state = secrets.token_urlsafe(16)
    redirect = f"https://{HOST}/auth/callback"
    query = urlencode({"client_id": CLIENT, "redirect_uri": redirect, "response_type": "code",
                       "scope": "openid", "state": state, "code_challenge": challenge,
                       "code_challenge_method": "S256"})
    status, _, page = site.request("GET", f"/realms/nabs/protocol/openid-connect/auth?{query}")
    if status != 200 or b"kc-form-login" not in page:
        raise RuntimeError(f"Keycloak login page: HTTP {status}")
    if b"nabs" not in page:
        raise RuntimeError("The login page does not use the nabs-v1 theme")
    if shows is not None and shows.encode() not in page:
        raise RuntimeError(f"The login page does not show {shows!r}")
    form_headers = {"Content-Type": "application/x-www-form-urlencoded"}
    status, headers, page = site.request("POST", form(page.decode()),
                                         urlencode({"username": username, "password": password}),
                                         form_headers)
    changed = None
    for _ in range(3):
        # Keycloak may send a new account to its required-action page instead of showing it.
        location = headers.get("location", "") if status == 302 else ""
        if "/login-actions/" not in location:
            break
        status, headers, page = site.request("GET", relative(location))
    if status == 200 and b"password-new" in page:
        # The generated first-login password is temporary: Keycloak requires a new one.
        changed = secrets.token_urlsafe(18)
        status, headers, page = site.request(
            "POST", form(page.decode()),
            urlencode({"password-new": changed, "password-confirm": changed}), form_headers)
    if status != 302:
        raise RuntimeError(f"Keycloak did not accept the administrator: HTTP {status} {page[:300]!r}")
    callback = urlsplit(headers["location"])
    params = parse_qs(callback.query)
    if callback.path != "/auth/callback" or params.get("state") != [state]:
        raise RuntimeError(f"Keycloak redirected to an unexpected callback: {callback.path}")
    status, _, data = site.request(
        "POST", "/realms/nabs/protocol/openid-connect/token",
        urlencode({"grant_type": "authorization_code", "client_id": CLIENT, "code": params["code"][0],
                   "redirect_uri": redirect, "code_verifier": verifier}), form_headers)
    if status != 200:
        raise RuntimeError(f"Token exchange failed: HTTP {status} {data[:300]!r}")
    tokens = json.loads(data)
    site.id_token = tokens.get("id_token")
    return tokens["access_token"], changed


def sign_out(site):
    """Sign out as the Workspace does (ui#430): with id_token_hint Keycloak ends the
    session without its confirmation page and returns to /local-access."""
    if not getattr(site, "id_token", None):
        raise RuntimeError("Keycloak returned no ID token for the sign-out hint")
    back = f"https://{HOST}/local-access"
    query = urlencode({"client_id": CLIENT, "post_logout_redirect_uri": back,
                       "id_token_hint": site.id_token})
    status, headers, page = site.request("GET", f"/realms/nabs/protocol/openid-connect/logout?{query}")
    if status != 302 or headers.get("location") != back:
        raise RuntimeError(f"Sign-out did not return to the access page: HTTP {status} "
                           f"{headers.get('location')!r} {page[:200]!r}")
    status, _, page = site.request("GET", "/local-access")
    if status != 200 or b"<html" not in page.lower():
        raise RuntimeError(f"The access page after sign-out: HTTP {status}")
    # The Keycloak session is gone: a silent sign-in now asks for the login form.
    query = urlencode({"client_id": CLIENT, "redirect_uri": f"https://{HOST}/auth/callback",
                       "response_type": "code", "scope": "openid", "prompt": "none",
                       "state": secrets.token_urlsafe(16), "code_challenge_method": "S256",
                       "code_challenge": secrets.token_urlsafe(32)})
    status, headers, _ = site.request("GET", f"/realms/nabs/protocol/openid-connect/auth?{query}")
    if status != 302 or "error=login_required" not in headers.get("location", ""):
        raise RuntimeError(f"The Keycloak session survived sign-out: HTTP {status}")


class Api:
    def __init__(self, site, token, organization=None):
        self.site, self.token = site, token
        self.organization = organization or COMPANY["organization"]

    def __call__(self, method, path, body=None, *, content_type=None, token=True):
        headers = {"Accept": "application/json", "X-Nabs-Tenant": COMPANY["tenant"],
                   "X-Nabs-Organization": self.organization}
        if token:
            headers["Authorization"] = "Bearer " + self.token
        if isinstance(body, (dict, list)):
            body, content_type = json.dumps(body).encode(), "application/json"
        if content_type:
            headers["Content-Type"] = content_type
        status, response_headers, data = self.site.request(method, path, body, headers)
        parsed = json.loads(data) if data and "json" in response_headers.get("content-type", "") else data
        return status, parsed

    def ok(self, expected, method, path, body=None, **kwargs):
        status, body = self(method, path, body, **kwargs)
        if status != expected:
            raise RuntimeError(f"{method} {path.split('?')[0]}: HTTP {status} {body!r:.300}")
        return body


def pdf(label):
    body = f"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Title ({label}) >>\nendobj\n".encode()
    return body + (f"xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 >>\n"
                   f"startxref\n{len(body)}\n%%EOF\n").encode()


def eventually(check, seconds):
    """Poll `check` until it returns true; role changes apply within seconds, not at once."""
    deadline = monotonic() + seconds
    while not check():
        if monotonic() > deadline:
            return False
        sleep(0.5)
    return True


DIAGNOSE_USERS_CLIENT = r"""
import base64, json, os, urllib.error, urllib.parse, urllib.request
def req(path, data=None, token=None, host=None):
    headers = {"Accept": "application/json"}
    if token: headers["Authorization"] = "Bearer " + token
    if host: headers["Host"] = host
    if data: headers["Content-Type"] = "application/x-www-form-urlencoded"
    r = urllib.request.Request("http://keycloak:8080" + path, data=data, headers=headers)
    try:
        with urllib.request.urlopen(r, timeout=10) as resp: return resp.status, resp.read()
    except urllib.error.HTTPError as e: return e.code, e.read()
form = urllib.parse.urlencode({"grant_type": "client_credentials", "client_id": "nabs-users",
    "client_secret": os.environ["USERS_CLIENT_SECRET"].strip()}).encode()
for host in (None, "127.0.0.1:8180"):
    status, body = req("/realms/nabs/protocol/openid-connect/token", form, host=host)
    print("token", host, status)
    if status != 200: print(body[:300]); continue
    token = json.loads(body)["access_token"]
    claims = json.loads(base64.urlsafe_b64decode(token.split(".")[1] + "=="))
    print("iss", claims.get("iss"), "roles", claims.get("resource_access", {}).get("realm-management"))
    for path in ("/admin/realms/nabs/users?briefRepresentation=true&first=0&max=1000", "/admin/realms/nabs/events?type=LOGIN&max=1"):
        status, body = req(path, token=token, host=host)
        print(path.split("?")[0], host, status, body[:300])
"""


def diagnose_users_client(stack):
    """Temporary: why Registry's Keycloak client is refused (status codes only, no secret)."""
    subprocess.run([NABSCTL_FOR_DIAGNOSIS[0], "--root", stack.parent, "--platform-dir", PLATFORM,
                    "compose", "--", "run", "--rm", "--no-deps", "identity-setup",
                    "python", "-c", DIAGNOSE_USERS_CLIENT], timeout=120)
    subprocess.run([NABSCTL_FOR_DIAGNOSIS[0], "--root", stack.parent, "--platform-dir", PLATFORM,
                    "compose", "--", "logs", "registry", "keycloak", "--tail", "40"], timeout=120)


NABSCTL_FOR_DIAGNOSIS = []


def users_and_roles(stack, call, article):
    """Users and roles through Registry, applied by every owner without a new token."""
    areas = {area["id"]: area for area in call.ok(200, "GET", "/v1/admin/permissions")["areas"]}
    labels = {p["id"]: p["label"] for p in areas["sales"]["permissions"]}
    if labels.get("sales.quotation.issue") != "Create and issue quotations":
        raise RuntimeError(f"Permissions must carry business labels: {labels}")
    roles = {role["id"]: role for role in call.ok(200, "GET", "/v1/admin/roles")["roles"]}
    if not {"administrator", "sales", "purchasing", "warehouse"} <= roles.keys():
        raise RuntimeError(f"The predefined roles are missing: {sorted(roles)}")
    status, users = call("GET", "/v1/admin/users")
    if status != 200:
        diagnose_users_client(stack)
        raise RuntimeError(f"GET /v1/admin/users: HTTP {status} {users!r:.300}")
    admin = next(user for user in users["users"] if user["username"] == "admin")
    if admin["roles"] != ["administrator"]:
        raise RuntimeError(f"The first administrator must hold the Administrator role: {admin}")
    effect = users["takes_effect_within_seconds"] + 10

    email = f"lena.lager.{uuid4().hex[:8]}@example.com"
    added = call.ok(201, "POST", "/v1/admin/users", {
        "first_name": "Lena", "last_name": "Lager", "email": email, "roles": ["warehouse"]})
    user = added["user"]["id"]
    token, _ = sign_in(Site(stack / "tls/ca.pem"), email, accept(call.site, added["invitation"]["token"], email))
    worker = Api(call.site, token)
    if not eventually(lambda: worker("GET", f"/v1/articles/{article}")[0] == 200, effect):
        raise RuntimeError("The warehouse role does not let the new user read articles")
    if not eventually(lambda: worker("GET", "/v1/workspace/preferences/articles")[0] == 404, effect):
        raise RuntimeError("The new warehouse user should have no saved article columns")
    status, _ = worker("POST", "/v1/articles:register", {"sku": "NM-DENIED", "name": "Denied"})
    if status != 403:
        raise RuntimeError(f"The warehouse role must not create articles: HTTP {status}")
    call.ok(200, "PUT", f"/v1/admin/users/{user}/roles", {"roles": []})
    if not eventually(lambda: worker("GET", f"/v1/articles/{article}")[0] == 403, effect):
        raise RuntimeError("Taking the role away did not apply to the same token")
    status, problem = call("POST", f"/v1/admin/users/{admin['id']}/disable")
    if status != 409:
        raise RuntimeError(f"The last administrator must not be disabled: HTTP {status} {problem!r:.200}")
    call.ok(204, "DELETE", f"/v1/admin/users/{user}")
    print("(f) Users and roles: added a warehouse user, signed in, changed its roles, "
          "kept the last administrator, removed the user", flush=True)
    api_accesses(stack, call, article, effect)


def prepared_change(call, rpc, names):
    """The program prepares an article once the company allows it; the person confirms it."""
    if any(name.startswith("propose_") for name in names):
        raise RuntimeError("A program may prepare changes although only reading is on")
    call.ok(200, "PUT", "/v1/admin/mcp-access", {"enabled": True, "proposals": True})
    if "propose_article" not in {tool["name"] for tool in rpc("tools/list")["tools"]}:
        raise RuntimeError("The program is not offered propose_article")
    sku = "MCP-" + secrets.token_hex(4).upper()
    data = rpc("tools/call", {"name": "propose_article", "arguments": {
        "language": "en", "sku": sku, "name": "Prepared over MCP"}})["structuredContent"]["data"]
    if not data["prepared"]:
        raise RuntimeError(f"propose_article prepared nothing: {data!r:.300}")
    proposal = parse_qs(urlsplit(data["confirm_at"]).query)["proposal"][0]
    stored = call.ok(200, "GET", f"/v1/workspace/proposals/{proposal}")
    if (stored["status"], stored["details"]["program"]) != ("pending", "Stack test"):
        raise RuntimeError(f"Unexpected proposal: {stored!r:.300}")
    if call("GET", f"/v1/articles:find-by-sku?sku={sku}")[0] != 404:
        raise RuntimeError("The article exists before the person confirmed it")
    call.ok(201, "POST", f"/v1/workspace/proposals/{proposal}/confirmation")
    call.ok(200, "GET", f"/v1/articles:find-by-sku?sku={sku}")


def own_ai_program(stack, call, token, password):
    """A person's own AI program over MCP, from switched off to disconnected."""
    status, switch = call("GET", "/v1/admin/mcp-access")
    if status == 404:
        print("(h) MCP: the pinned Registry does not offer it yet; skipped", flush=True)
        return
    if status != 200 or any(switch.values()):
        raise RuntimeError(f"MCP access must be off by default: HTTP {status} {switch!r:.200}")
    site = Site(stack / "tls/ca.pem")
    site_json = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    back = "http://127.0.0.1:45671/callback"
    register = ("POST", "/realms/nabs/clients-registrations/openid-connect",
                json.dumps({"client_name": "Stack test", "client_uri": "https://program.example",
                            "redirect_uris": [back]}), site_json)
    if site.request(*register)[0] != 403:
        raise RuntimeError("A program must not register while MCP access is off")
    call.ok(200, "PUT", "/v1/admin/mcp-access", {"enabled": True})
    address = relative(call.ok(200, "GET", "/v1/workspace/mcp")["address"])

    def rpc(bearer, method, params=None):
        status, headers, data = site.request(
            "POST", address, json.dumps({"jsonrpc": "2.0", "id": 1, "method": method,
                                         "params": params or {}}),
            {**site_json, **({"Authorization": "Bearer " + bearer} if bearer else {})})
        return status, headers, data

    status, headers, _ = rpc(None, "tools/list")
    challenge = re.search(r'resource_metadata="([^"]+)".*scope="nabs-mcp"',
                          headers.get("www-authenticate", ""))
    if status != 401 or not challenge:
        raise RuntimeError(f"MCP without a token: HTTP {status} {headers}")
    metadata = json.loads(site.request("GET", relative(challenge.group(1)))[2])
    if not metadata["resource"].endswith(address):
        raise RuntimeError(f"Unexpected resource metadata {metadata}")
    status, _, data = site.request("GET", "/.well-known/oauth-authorization-server/realms/nabs")
    if status != 200 or json.loads(data)["issuer"] != metadata["authorization_servers"][0]:
        raise RuntimeError(f"Authorization server metadata: HTTP {status}")
    client = json.loads(site.request(*register)[2])["client_id"]

    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    query = urlencode({"client_id": client, "redirect_uri": back, "response_type": "code",
                       "scope": "nabs-mcp offline_access", "state": "s", "code_challenge": challenge,
                       "code_challenge_method": "S256", "resource": metadata["resource"]})
    form_headers = {"Content-Type": "application/x-www-form-urlencoded"}
    _, _, page = site.request("GET", f"/realms/nabs/protocol/openid-connect/auth?{query}")
    status, headers, page = site.request("POST", form(page.decode()), urlencode(
        {"username": "admin", "password": password}), form_headers)
    if status == 302 and not headers["location"].startswith(back):
        status, headers, page = site.request("GET", relative(headers["location"]))
    if status != 200 or b"Stack test" not in page:
        raise RuntimeError(f"Keycloak did not ask for consent: HTTP {status}")
    code = re.search(rb'name="code" value="([^"]+)"', page)
    status, headers, _ = site.request("POST", form(page.decode()), urlencode(
        {"accept": "Yes", **({"code": code.group(1).decode()} if code else {})}), form_headers)
    if status != 302 or not headers["location"].startswith(back):
        raise RuntimeError(f"No authorization code after consent: HTTP {status}")
    code = parse_qs(urlsplit(headers["location"]).query)["code"][0]
    status, _, data = site.request("POST", "/realms/nabs/protocol/openid-connect/token", urlencode(
        {"grant_type": "authorization_code", "client_id": client, "code": code,
         "redirect_uri": back, "code_verifier": verifier}), form_headers)
    program = json.loads(data)["access_token"]

    names = {tool["name"] for tool in json.loads(rpc(program, "tools/list")[2])["result"]["tools"]}
    inside = {"purchase_proposal", "active_users", "ai_spend", "quotation_calculation",
              "similar_calculations", "calculation_changes"}
    if "article_search" not in names or names & inside:
        raise RuntimeError(f"Unexpected MCP tools: {sorted(names)}")
    result = json.loads(rpc(program, "tools/call", {"name": "article_search", "arguments": {}})[2])
    if not result["result"]["structuredContent"]["data"]["total"]:
        raise RuntimeError(f"article_search over MCP found nothing: {result!r:.300}")
    if "proposals" in switch:
        prepared_change(call, lambda method, params=None: json.loads(
            rpc(program, method, params)[2])["result"], names)
    if Api(site, program)("GET", "/v1/articles?limit=1")[0] != 401:
        raise RuntimeError("An API accepted a program's token")
    if rpc(token, "tools/list")[0] != 401:
        raise RuntimeError("The MCP endpoint accepted an API token")
    connected = call.ok(200, "GET", "/v1/workspace/mcp")["programs"]
    if [(row["id"], row["name"]) for row in connected] != [(client, "Stack test")]:
        raise RuntimeError(f"Unexpected connected programs: {connected}")
    call.ok(204, "DELETE", f"/v1/workspace/mcp/programs/{client}")
    if rpc(program, "tools/list")[0] != 401:
        raise RuntimeError("A disconnected program can still read")
    call.ok(200, "PUT", "/v1/admin/mcp-access", {"enabled": False})
    print("(h) MCP: off by default, registered, signed in with consent, read with the person's "
          "rights, tokens kept apart, disconnected", flush=True)


def api_accesses(stack, call, article, effect):
    """API accesses through the proxy: create, sign in with client credentials, rotate, delete."""
    call.ok(200, "GET", "/v1/admin/api-accesses")
    status, created = call("POST", "/v1/admin/api-accesses",
                           {"name": f"Proxy check {uuid4().hex[:6]}", "roles": ["warehouse"]})
    if status != 201:
        diagnose_users_client(stack)
        raise RuntimeError(f"POST /v1/admin/api-accesses: HTTP {status} {created!r:.300}")
    access = created["api_access"]

    def client_token(secret):
        path = relative(created["token_url"])
        body = urlencode({"grant_type": "client_credentials", "client_id": access["client_id"],
                          "client_secret": secret}).encode()
        status, _, data = call.site.request(
            "POST", path, body, {"Content-Type": "application/x-www-form-urlencoded"})
        return json.loads(data)["access_token"] if status == 200 else None

    token = client_token(created["client_secret"])
    if not token:
        raise RuntimeError("The API access could not get a token with client credentials")
    claims = json.loads(base64.urlsafe_b64decode(token.split(".")[1] + "=="))
    audience = claims.get("aud") if isinstance(claims.get("aud"), list) else [claims.get("aud")]
    if "nabs" not in audience or claims.get("name") != access["name"]:
        raise RuntimeError(f"API access token lacks the NABS audience or its name: "
                           f"aud={claims.get('aud')!r} name={claims.get('name')!r}")
    if not eventually(lambda: Api(call.site, token)("GET", f"/v1/articles/{article}")[0] == 200, effect):
        raise RuntimeError("The API access with the warehouse role cannot read articles")
    rotated = call.ok(200, "POST", f"/v1/admin/api-accesses/{access['id']}/secret")
    if client_token(created["client_secret"]) or not client_token(rotated["client_secret"]):
        raise RuntimeError("Rotating must replace the API access secret at once")
    call.ok(204, "DELETE", f"/v1/admin/api-accesses/{access['id']}")
    print("(f) API accesses: created, got a token, read an article, rotated, deleted", flush=True)


def command_line(nabsctl, stack):
    """`nabsctl user` and `nabsctl role` run Registry's own checks inside its container."""
    base = [nabsctl, "--root", stack.parent, "--platform-dir", PLATFORM, "--output", "json"]
    json_of = lambda *args: json.loads(subprocess.check_output([*base, *args], timeout=120))
    roles = {role["id"] for role in json_of("role", "list")["roles"]}
    if not {"administrator", "sales", "purchasing", "warehouse"} <= roles:
        raise RuntimeError(f"nabsctl role list misses predefined roles: {sorted(roles)}")
    email = f"mia.muster.{uuid4().hex[:8]}@example.com"
    added = json_of("user", "add", "--email", email, "--first-name", "Mia", "--last-name", "Muster",
                    "--role", "purchasing")
    link = added["invitation"]["link"]
    if not link.startswith(f"https://{HOST}"):
        raise RuntimeError(f"nabsctl user add prints a link to another address: {link}")
    site = Site(stack / "tls/ca.pem")
    sign_in(site, email, accept(site, link.partition("#")[2], email))
    listed = {user["username"]: user for user in json_of("user", "list")["users"]}
    if listed.get(email, {}).get("roles") != ["purchasing"]:
        raise RuntimeError(f"nabsctl user list does not show the new user: {sorted(listed)}")
    json_of("user", "remove", "--email", email)
    refused = subprocess.run([*base, "user", "remove", "--email", f"admin@{HOST}"],
                             capture_output=True, timeout=120)
    if refused.returncode != 10 or json.loads(refused.stderr)["code"] != "access_refused":
        raise RuntimeError(f"nabsctl must not remove the last administrator: {refused.stderr!r}")
    print("    nabsctl user add/list/remove and role list through Registry; the last administrator stays",
          flush=True)


def prove(nabsctl, stack):
    NABSCTL_FOR_DIAGNOSIS[:] = [nabsctl]
    site = Site(stack / "tls/ca.pem")
    status, _, index = site.request("GET", "/")
    if status != 200 or b"<html" not in index.lower():
        raise RuntimeError(f"The Workspace UI did not answer: HTTP {status}")
    status, _, oidc = site.request("GET", "/demo-oidc.json")
    if status != 200 or json.loads(oidc)["issuer"] != f"https://{HOST}/realms/nabs":
        raise RuntimeError("The Workspace does not offer the Keycloak sign-in")
    config = json.loads(oidc)
    if set(config) != {"issuer", "clientId", "workspaceOrigin", "workspaceAssistant", "workspaceDemo"}:
        raise RuntimeError(f"The core Workspace needs sign-in settings without purchasing reminders: {config!r}")

    for path in ("/admin/master/console/", "/realms/master/.well-known/openid-configuration",
                 "/realms/nabs/../master/.well-known/openid-configuration",
                 "/realms/nabs/..%2fmaster/.well-known/openid-configuration"):
        status, _, _ = site.request("GET", path)
        if status != 404:
            raise RuntimeError(f"The Workspace address must not serve Keycloak's administration: {path} HTTP {status}")
    status, headers, _ = Site(stack / "tls/ca.pem", 8444).request("GET", "/admin/master/console/")
    if status != 200 and not (status == 302 and headers.get("location", "").startswith(f"https://{HOST}:8444/")):
        raise RuntimeError(f"The Keycloak console must answer on the loopback admin port: HTTP {status}")
    print("    Keycloak console and master realm only on the loopback admin port, not on the Workspace address", flush=True)

    password = (stack / "admin-password").read_text().strip()
    token, changed = sign_in(site, "admin", password)
    if not changed:
        raise RuntimeError("Keycloak did not ask to replace the first-login password")
    print("(a) Signed in as admin through Keycloak's login form; the first-login password had to be replaced",
          flush=True)
    call = Api(site, token)
    status, _ = call("POST", "/v1/articles:register", {"sku": "X", "name": "x"}, token=False)
    if status != 401:
        raise RuntimeError(f"Master Data accepted a request without a token: HTTP {status}")
    article = call.ok(201, "POST", "/v1/articles:register", {"sku": "NM-MOTOR", "name": "Servo motor"})
    print(f"    Master Data accepted the Keycloak token: Article {article['id']}", flush=True)
    layout = "/v1/workspace/preferences/articles"
    columns = ["status", "stock"]
    call.ok(404, "GET", layout)
    call.ok(200, "PUT", layout, {"expected_revision": 0, "columns": columns})
    call.ok(409, "PUT", layout, {"expected_revision": 0, "columns": []})
    if call.ok(200, "GET", layout) != {"revision": 1, "columns": columns}:
        raise RuntimeError("A stale edit replaced the saved article columns")
    users_and_roles(stack, call, article["id"])
    own_ai_program(stack, call, token, changed)
    command_line(nabsctl, stack)

    answer = call.ok(200, "POST", "/v1/workspace/goals",
                     {"text": "Which parts mention Servo motor?", "mode": "assistant_v1", "allow_model": True})
    if (answer.get("kind") != "assistant_answer" or answer.get("grounding") != "verified"
            or "NM-MOTOR" not in answer.get("answer", "") or answer["usage"]["model_calls"] < 1):
        raise RuntimeError(f"Unexpected assistant result: {json.dumps(answer)[:600]}")
    print(f"(b) Assistant answered via Registry -> LiteLLM -> test model: {answer['answer']!r}", flush=True)

    counts = lambda: json.loads(subprocess.check_output(
        [nabsctl, "--root", stack.parent, "--platform-dir", PLATFORM, "compose", "--", "run", "--rm",
         "--no-deps", "-T", "--entrypoint", "python", "object-storage-init", "-c", COUNT], timeout=300))
    before = counts()
    data = pdf("Servo motor datasheet")
    staged = call.ok(201, "POST", "/v1/documents/uploads", {
        "command_id": uuid4().hex, "file_name": "datasheet.pdf", "media_type": "application/pdf",
        "size_bytes": len(data), "sha256": sha256(data).hexdigest(),
        "document": {"title": "Servo motor datasheet", "references": [{"kind": "article", "id": article["id"]}]},
    })
    upload = f"/v1/documents/uploads/{staged['upload_id']}"
    call.ok(200, "PUT", upload + "/content", data, content_type="application/pdf")
    finalized = call.ok(201, "POST", upload + "/finalize")
    document_id = finalized["document"]["document_id"]
    grant = call.ok(201, "POST", f"/v1/documents/{document_id}/versions/1/download-grants")
    downloaded = call.ok(200, "POST", grant["redeem_path"], {"grant": grant["grant"]})
    if downloaded != data:
        raise RuntimeError("The downloaded document differs from the upload")
    after = counts()
    if after["documents"] <= before["documents"]:
        raise RuntimeError(f"The document did not land in Garage: {before} -> {after}")
    print(f"(c) Document of {len(data)} bytes stored in Garage and downloaded unchanged", flush=True)
    # compose.env chose the test model, whose embedding route nabsctl switches on: the question is embedded too.
    search = lambda: call.ok(200, "POST", "/v1/documents/search", {"query": "servo motor datasheet"})
    if not eventually(lambda: search()["ranking"] == "hybrid", 60):
        raise RuntimeError(f"Document search did not use the embedding route: {search()!r:.400}")
    print("    Document search ranked by keywords and the embedding route", flush=True)
    sign_out(site)
    print("    Signed out without a Keycloak confirmation, back on /local-access", flush=True)
    return {"password": changed or password, "article": article["id"], "document": document_id,
            "data": data}


def admin(site, token, method, path, body=None):
    """A platform call: no company selectors, as the admin panel sends it."""
    headers = {"Accept": "application/json", "Authorization": "Bearer " + token}
    if body is not None:
        body, headers["Content-Type"] = json.dumps(body).encode(), "application/json"
    status, _, data = site.request(method, path, body, headers)
    return status, json.loads(data) if data else None


def panel(nabsctl, root, proof):
    """Restart and update single services as the admin panel does, through the host agent."""
    base = [nabsctl, "--root", root, "--platform-dir", PLATFORM]
    subprocess.run([*base, "up", "--profile", "diagnostics"], check=True, timeout=1800)
    # The agent reads a platform copy whose images.lock names a broken Master Data image.
    broken = root.parent / "broken-platform"
    shutil.copytree(PLATFORM, broken, ignore=shutil.ignore_patterns(".git", "target"))
    lock = (broken / "images.lock").read_text()
    registry = next(line.split("=", 1)[1] for line in lock.splitlines() if line.startswith("registry="))
    (broken / "images.lock").write_text("".join(
        f"master-data={registry}\n" if line.startswith("master-data=") else line
        for line in lock.splitlines(keepends=True)))
    agent = subprocess.Popen([nabsctl, "--root", root, "--platform-dir", broken, "agent"])
    try:
        site = Site(root / "stack/tls/ca.pem")
        token, _ = sign_in(site, "admin", proof["password"])
        deadline = monotonic() + 60
        while (status := admin(site, token, "GET", "/v1/admin/service-releases"))[0] != 200:
            if monotonic() > deadline:
                raise RuntimeError(f"No service releases from the agent: {status}")
        rows = {row["service_id"]: row for row in status[1]["services"]}
        if not rows["master-data"]["update_available"] or rows["ui"]["update_available"]:
            raise RuntimeError(f"Unexpected update candidates: {rows}")
        deployment = json.loads((root / "deployment.json").read_text())["deployment_id"]

        def operate(kind, operation, confirm):
            target = {"deployment_id": deployment, "service_id": "master-data"}
            if operation != "restart":
                target["operation"] = operation
            status, preview = admin(site, token, "POST", f"/v1/admin/{kind}:preview", target)
            if status != 200:
                raise RuntimeError(f"{operation} preview: HTTP {status} {preview}")
            return admin(site, token, "POST", f"/v1/admin/{kind}:execute",
                         {"preview_id": preview["preview_id"], "target": target, confirm: True})

        restarted = operate("service-restarts", "restart", "confirm_restart")
        if restarted != (200, {"state": "restarted", "reason": "restart_verified"}):
            raise RuntimeError(f"Restart from the panel failed: {restarted}")
        rolled = operate("service-updates", "update", "confirm_update")
        if rolled != (503, {"state": "rolled_back", "reason": "rolled_back"}):
            raise RuntimeError(f"A broken update must roll back: {rolled}")
        status, after = admin(site, token, "GET", "/v1/admin/service-releases")
        installed = {row["service_id"]: row["installed"] for row in after["services"]}
        if installed["master-data"] != rows["master-data"]["installed"]:
            raise RuntimeError(f"Master Data did not return to its image: {after}")
        outcomes = [(entry["operation"], entry["outcome"]) for entry in after["history"][:2]]
        if outcomes != [("update", "rolled_back"), ("restart", "restart_verified")]:
            raise RuntimeError(f"The panel must show the agent's operations: {after['history']}")
        call = Api(site, token)
        call.ok(200, "GET", f"/v1/articles/{proof['article']}")
        print("(e) Admin API through the host agent: releases listed, Master Data restarted, "
              "a broken update rolled back", flush=True)
    finally:
        agent.terminate()
        agent.wait(timeout=30)


def restored(nabsctl, root, proof):
    """Back up the running stack, update it, then restore the backup into a new deployment."""
    base = [nabsctl, "--root", root, "--platform-dir", PLATFORM, "--output", "json"]
    bundle = Path(json.loads(subprocess.check_output([*base, "backup", "create"], timeout=1800))["bundle"])
    subprocess.run([*base, "backup", "verify", bundle], check=True, timeout=600)
    damaged = root.parent / "damaged-backup"
    shutil.copytree(bundle, damaged)
    with (damaged / "stack.tar").open("r+b") as archive:
        archive.seek(100)
        archive.write(b"X")
    denied = subprocess.run([*base, "backup", "verify", damaged], capture_output=True, timeout=600)
    if denied.returncode != 4 or json.loads(denied.stderr)["code"] != "backup_integrity":
        raise RuntimeError(f"verify must refuse a damaged backup: {denied.stderr!r}")
    update = json.loads(subprocess.check_output([*base, "update"], timeout=3600))
    if update["added_settings"] or update["changed_images"] or update["up"]["assistant_switched_off"]:
        raise RuntimeError(f"update of an unchanged release must change nothing: {update}")
    print(f"(d) Backup {bundle.name} verified, a damaged copy refused, update recreated the stack",
          flush=True)

    subprocess.run([*base, "down"], check=True, timeout=600)
    second = root.parent / "restored"
    again = [nabsctl, "--root", second, "--platform-dir", PLATFORM, "--output", "json"]
    try:
        subprocess.run([*again, "backup", "restore", bundle], check=True, timeout=3600)
        site = Site(second / "stack/tls/ca.pem")
        token, _ = sign_in(site, "admin", proof["password"])
        call = Api(site, token)
        article = call.ok(200, "GET", f"/v1/articles/{proof['article']}")
        if article.get("sku") != "NM-MOTOR":
            raise RuntimeError(f"The restored article differs: {article}")
        if call.ok(200, "GET", "/v1/workspace/preferences/articles") != {
                "revision": 1, "columns": ["status", "stock"]}:
            raise RuntimeError("The restored administrator lost the saved article columns")
        grant = call.ok(201, "POST", f"/v1/documents/{proof['document']}/versions/1/download-grants")
        if call.ok(200, "POST", grant["redeem_path"], {"grant": grant["grant"]}) != proof["data"]:
            raise RuntimeError("The restored document differs from the upload")
        print("    Restored into a new deployment: same administrator password, article and document",
              flush=True)
    finally:
        subprocess.run([*again, "down", "--volumes"], timeout=600)


def renewed(nabsctl, root):
    """New certificates under a new CA: the proxy serves them after the restart."""
    ca = root / "stack/tls/ca.pem"
    old = root.parent / "old-ca.pem"
    shutil.copyfile(ca, old)
    base = [nabsctl, "--root", root, "--platform-dir", PLATFORM, "--output", "json"]
    report = json.loads(subprocess.check_output([*base, "renew-certificates"], timeout=1800))
    if report["own_site_certificate"] or not report["restarted"]:
        raise RuntimeError(f"Unexpected renew-certificates result: {report}")
    status, _, _ = Site(ca).request("GET", "/")
    if status != 200:
        raise RuntimeError(f"The Workspace under the new certificate: HTTP {status}")
    try:
        Site(old).request("GET", "/")
    except ssl.SSLCertVerificationError:
        print("(i) renew-certificates replaced the local CA; the proxy serves the new certificate", flush=True)
    else:
        raise RuntimeError("The proxy still serves a certificate of the old CA")


def finished_run(call):
    """A workshop's day in one step: something whose parts are in stock is built, reported and booked."""
    warehouse = call.ok(200, "GET", "/v1/inventory/warehouses?limit=1")["rows"][0]["id"]
    location = call.ok(200, "GET", f"/v1/inventory/warehouses/{warehouse}/locations?limit=1")["rows"][0]["id"]
    for bom in call.ok(200, "GET", "/v1/manufacturing/boms?status=released&limit=50")["items"]:
        needs = call.ok(200, "GET", f"/v1/procurement/material-needs?sku={bom['sku']}"
                                    f"&product_revision={bom['revision']}&quantity=1")
        for build in needs["builds"]:
            detail = call.ok(200, "GET", f"/v1/manufacturing/boms/{build['sku']}/{build['product_revision']}")
            if not build["ready"] or detail["source"] != "authored":
                continue
            run = uuid4()
            posting = f"/v1/inventory/stock-runs/{run}/posting"
            call.ok(201, "POST", f"/v1/manufacturing/stock-runs/{run}/completion", {
                "sku": build["sku"], "revision": build["product_revision"], "bom_version": detail["version"],
                "warehouse_id": warehouse, "location_id": location, "unit": "EA",
                "planned_output": "1", "good_output": "1", "unexplained_shortfall": "0",
                "inputs": [{"sku": line["sku"], "revision": line.get("revision"), "quantity": str(line["pieces"])}
                           for line in detail["lines"]]})
            posted, again = call.ok(201, "POST", posting), call.ok(200, "POST", posting)
            moved = {movement["sku"] for movement in posted["movements"]}
            if (posted["posting_id"] != again["posting_id"]
                    or moved != {build["sku"], *(line["sku"] for line in detail["lines"])}):
                raise RuntimeError(f"A finished run is booked once, with every part: {posted!r:.400}")
            print(f"    finished run: 1 {build['name']} from {len(detail['lines'])} parts, stock booked", flush=True)
            return
    raise RuntimeError("The demo company should have something whose parts are in stock")


def demo(nabsctl, root):
    """Demo data, a user from an operator file and one reset (the deployment is disposable)."""
    base = [nabsctl, "--root", root, "--platform-dir", PLATFORM, "--output", "json"]
    # Without an AI provider of its own the installation has no model: no test model either.
    env = root / "stack/compose.env"
    env.write_text("".join(line for line in env.read_text().splitlines(keepends=True)
                           if not line.startswith("NABS_MODEL_GATEWAY_CONFIG=")))
    started = json.loads(subprocess.check_output(
        [*base, "up", "--profile", "sales", "--profile", "purchasing", "--profile", "inventory"], timeout=1800))
    if not started["assistant_switched_off"]:
        raise RuntimeError(f"up must say that it removed the test model: {json.dumps(started)[:400]}")
    containers = subprocess.check_output([*base, "compose", "--", "--profile", "*", "ps", "-a",
                                          "--format", "{{.Service}}"], text=True, timeout=120).split()
    if {"model-mock", "model-gateway", "registry-ledger"} & set(containers):
        raise RuntimeError(f"Model services must not run without a provider: {sorted(containers)}")
    print("    Without a provider up removed the test model and the gateway", flush=True)
    refused = subprocess.run([*base, "demo-data"], capture_output=True, timeout=1800)
    if refused.returncode != 12 or json.loads(refused.stderr.splitlines()[-1])["code"] != "company_not_empty":
        raise RuntimeError(f"demo-data must refuse a company with data: {refused.stderr[-300:]!r}")
    wrong = subprocess.run([*base, "reset"], input=b"not-the-host\n", capture_output=True, timeout=120)
    if wrong.returncode != 11:
        raise RuntimeError(f"reset must ask for the host name: {wrong.stderr[-300:]!r}")
    def created(volume):
        volumes = json.loads(subprocess.check_output(
            [*base, "compose", "--", "--profile", "*", "config", "--format", "json"], timeout=120))["volumes"]
        return subprocess.check_output(["docker", "volume", "inspect", "--format", "{{.CreatedAt}}",
                                        volumes[volume]["name"]], text=True, timeout=30)

    before = {volume: created(volume) for volume in ("mongo-data", "registry-ledger")}
    subprocess.run([*base, "reset", "--yes"], check=True, timeout=1800)
    if created("registry-ledger") != before["registry-ledger"] or created("mongo-data") == before["mongo-data"]:
        raise RuntimeError("reset must delete the data and keep the month's AI cost")

    files = root.parent / "demo-users"
    files.mkdir()
    password = "demo"
    (files / "visitor-password").write_text(password + "\n")
    (files / "visitor-password").chmod(0o600)
    (files / "users.json").write_text(json.dumps({
        "roles": [{"name": "Visitor", "areas": {"*": "all", "administration": "read"}}],
        "users": [{"email": "vera.visitor@example.com", "first_name": "Vera", "last_name": "Visitor",
                   "roles": ["Visitor"], "password_file": "visitor-password", "public_demo": True}]}))
    loaded = json.loads(subprocess.check_output([*base, "demo-data", "--users", files / "users.json"],
                                                timeout=1800))
    seed = loaded["seed"]
    if (loaded["state"] != "loaded" or seed["articles_created"] != seed["articles"] or not seed["stock_booked"]
            or seed["quotations_issued"] != 2 or loaded["users"] != [
                {"name": "vera.visitor@example.com", "outcome": "created"}]):
        raise RuntimeError(f"Unexpected demo-data result: {json.dumps(loaded)[:600]}")
    roles = {role["name"]: role for role in json.loads(subprocess.check_output([*base, "role", "list"],
                                                                               timeout=120))["roles"]}
    granted = set(roles["Visitor"]["permissions"])
    if "registry.users.manage" in granted or not {"platform.logs.read", "sales.quotation.issue"} <= granted:
        raise RuntimeError(f"The Visitor role must only read in Administration: {sorted(granted)}")

    site = Site(root / "stack/tls/ca.pem")
    token, changed = sign_in(site, "vera.visitor@example.com", password,
                             shows="Demo access: vera.visitor@example.com / demo")
    if changed:
        raise RuntimeError("A password from the users file must not need a change")
    call = Api(site, token)
    if not eventually(lambda: call("GET", "/v1/articles?limit=1")[0] == 200, 30):
        raise RuntimeError("The demo user cannot read articles")
    answer = call.ok(200, "POST", "/v1/workspace/goals",
                     {"text": "Which parts mention Servo motor?", "mode": "assistant_v1", "allow_model": True})
    if answer.get("kind") != "clarification" or answer.get("reason") != "model_disabled":
        raise RuntimeError(f"The assistant must be off without a provider: {json.dumps(answer)[:600]}")
    print("    Without a provider the assistant says it is off; no test model answers", flush=True)
    # Three demo companies: the German and the English machine builder and the bookstore.
    organizations = [COMPANY["organization"], DEMO_SECOND_ORGANIZATION, DEMO_THIRD_ORGANIZATION]
    companies = seed.get("companies", [])
    if ([(company["profile"], company["organization"], company["state"]) for company in companies]
            != [(profile, organization, "loaded") for profile, organization in zip(
                ("machine-builder-de", "machine-builder", "bookstore"), organizations)]):
        raise RuntimeError(f"Expected the three demo companies: {companies!r:.400}")
    # The company switcher offers all three, the installation's first; the file's user has them.
    eventually(lambda: len(call.ok(200, "GET", "/v1/session")["grants"]) == 3, 30)
    grants = call.ok(200, "GET", "/v1/session")["grants"]
    if [grant["organization_id"] for grant in grants] != organizations:
        raise RuntimeError(f"Expected three demo companies, the installation's first: {grants!r:.400}")
    names = [Api(site, token, organization).ok(200, "GET", "/v1/company-profile")["legal_name"]
             for organization in organizations]
    if names != ["Musterwerk Maschinenbau GmbH", "Example Machine Works GmbH", "Buchhandlung am Beispielplatz"]:
        raise RuntimeError(f"Unexpected demo company names: {names!r}")
    print(f"    demo companies: {names[0]} (default), {names[1]}, {names[2]}", flush=True)
    status, _, oidc = site.request("GET", "/demo-oidc.json")
    if status != 200 or json.loads(oidc).get("workspaceAttention") is not True:
        raise RuntimeError("The purchasing profile is missing Today")
    today = call.ok(200, "GET", "/v1/workspace/attention-today")
    quotations = call.ok(200, "GET", "/v1/sales/quotations")["items"]
    counts = {item["key"]: item["count"] for item in today["items"]}
    if "history" in seed:
        # A seed with months of business: purchases are overdue and unconfirmed, quotations in every state.
        if not (counts.get("overdue_purchase_orders") and counts.get("unconfirmed_purchase_orders")):
            raise RuntimeError(f"The demo history should show purchase orders needing attention: {today!r:.400}")
        if not {"issued", "declined"} <= {quotation["status"] for quotation in quotations}:
            raise RuntimeError(f"Expected quotations in every state: {quotations!r:.400}")
    else:
        if today["items"] != [{"key": f"{view}_purchase_orders", "count": 0, "filter": {view: True}}
                              for view in ("overdue", "unconfirmed")]:
            raise RuntimeError("The new demo company should have no purchase orders needing attention")
        if sorted(quotation["status"] for quotation in quotations) != ["issued", "issued"]:
            raise RuntimeError(f"Expected two open quotations: {quotations!r:.400}")
    # The Workspace's order board and order file, through the ingress.
    board = call.ok(200, "GET", "/v1/sales/board/sales-order")
    orders = call.ok(200, "GET", "/v1/sales/orders?limit=1")["items"]
    if orders:
        call.ok(200, "GET", f"/v1/sales/orders/{orders[0]['id']}/file")
    elif "history" in seed:
        raise RuntimeError("The demo history should contain sales orders")
    print(f"    order board: {len(board.get('items', []))} cards; order file read: {bool(orders)}", flush=True)
    # "Meine Aufgaben" through the ingress: the demo user is alone in its own role, so the
    # history's open work (unconfirmed orders, quotations to convert) is theirs.
    tasks = call.ok(200, "GET", "/v1/workspace/tasks")
    if "history" in seed and not tasks.get("mine"):
        raise RuntimeError(f"The demo history should give the demo user open tasks: {tasks!r:.400}")
    print(f"    tasks: {len(tasks.get('mine', []))} mine, {len(tasks.get('unowned', []))} open in the area",
          flush=True)
    if "history" in seed:
        # The pinned seed's counts, so the log shows what the demo contains.
        history = {key: value for key, value in seed["history"].items() if isinstance(value, (int, float))}
        print(f"    demo history: {json.dumps(history, sort_keys=True)}", flush=True)
    # Services from before the net material needs cannot tell what is ready to build.
    if call("GET", "/v1/manufacturing/stock-runs?limit=1")[0] == 200:
        finished_run(call)
    status, _ = call("POST", "/v1/admin/users", {"first_name": "No", "last_name": "Body",
                                                 "email": "no.body@example.com", "roles": []})
    if status != 403:
        raise RuntimeError(f"The demo user must not change users: HTTP {status}")
    again = json.loads(subprocess.check_output([*base, "demo-data", "--users", files / "users.json"],
                                               timeout=1800))
    if again["state"] != "already_loaded" or again["users"][0]["outcome"] != "exists":
        raise RuntimeError(f"A second demo-data run must change nothing: {json.dumps(again)[:400]}")
    # With a provider, the three companies share its models; the list and the month's cost survive a reset.
    choose_test_model(root)
    profiles = ["--profile", "sales", "--profile", "purchasing", "--profile", "inventory"]
    subprocess.run([*base, "up", *profiles], check=True, timeout=1800)
    question = {"text": "Which parts mention Servo motor?", "mode": "assistant_v1", "allow_model": True}

    def answers():
        return [Api(site, token, organization).ok(200, "POST", "/v1/workspace/goals", question).get("reason")
                for organization in organizations]

    token, _ = sign_in(Site(root / "stack/tls/ca.pem"), "vera.visitor@example.com", password)
    if answers()[1:] != ["model_disabled"] * 2:
        raise RuntimeError(f"Only the installation's company may use the models before demo-data: {answers()!r}")
    shared = json.loads(subprocess.check_output([*base, "demo-data"], timeout=1800))
    if not shared["models_shared"] or "model_disabled" in answers():
        raise RuntimeError(f"All demo companies must share the models: {answers()!r}")
    print("    the three demo companies share one model configuration", flush=True)
    print(f"(g) demo-data refused a used company, reset emptied it, the seed loaded {seed['articles']} articles, "
          f"stock and {seed['quotations_issued']} open quotations in {seed.get('seconds')} s; the file's user, the public demo "
          "account with a short password, signs in, works and only reads in Administration; a second run "
          "changed nothing", flush=True)
    if "history" in seed:
        loaded_history = {key: value for key, value in seed["history"].items() if key != "orders"}
        print(f"    demo history: {json.dumps(loaded_history, sort_keys=True)[:800]}", flush=True)


def check_config(nabsctl, root):
    stack = root / "stack"
    compose = [nabsctl, "--root", root, "--platform-dir", PLATFORM, "compose", "--"]
    model = json.loads(subprocess.check_output([*compose, "--profile", "*", "config", "--format", "json"],
                                               timeout=120))
    services, networks = model["services"], model["networks"]
    published = sorted((name, port.get("host_ip"), port.get("published"))
                       for name, service in services.items() for port in service.get("ports", []))
    if published != [("proxy", "127.0.0.1", "443"), ("proxy", "127.0.0.1", "8444")]:
        raise SystemExit(f"Only the TLS proxy may publish ports, on loopback by default: {published}")
    for name in ("model", "objects", "identity-db", "model-egress"):
        if not networks[name].get("internal"):
            raise SystemExit(f"Network {name} must be internal by default")
    backend = {"master-data", "registry", "documents", "documents-relay", "delivery-init", "article-relay", "article-receipts",
              "article-replay", "article-config-reader", "registry-ledger", "ui", "sales", "sales-relay", "sales-shipments-init", "sales-shipments",
              "procurement", "procurement-consumer-init", "procurement-relay",
              "procurement-purchase-receipts", "inventory", "inventory-provision", "inventory-consumer-init", "inventory-worker",
              "inventory-purchase-worker", "inventory-purchase-relay",
              "manufacturing", "diagnostics"}
    for name, service in services.items():
        image = service["image"]
        if name in backend:
            if not image.startswith("nabs-local/") and "@sha256:" not in image:
                raise SystemExit(f"{name} must use images.lock or the development build: {image}")
        elif "@sha256:" not in image:
            raise SystemExit(f"{name} must pin its image by digest: {image}")
    for name in backend | {"proxy", "registry-peer", "object-storage", "model-mock", "identity-keys"}:
        service = services[name]
        if service.get("cap_drop") != ["ALL"] or not service.get("read_only"):
            raise SystemExit(f"{name} must run read-only without capabilities")
    for name in ("keycloak", "model-gateway"):
        if services[name].get("cap_drop") != ["ALL"]:
            raise SystemExit(f"{name} must drop all capabilities")
    diagnostics = services["diagnostics"]
    agent = [volume for volume in diagnostics["volumes"] if volume["target"] == "/run/nabs-agent"]
    if (diagnostics.get("user") != "10001:10001" or len(agent) != 1
            or agent[0]["source"] != str(stack / "agent")
            or diagnostics["environment"]["NABS_RESTART_AGENT_UID"] != str(os.geteuid())):
        raise SystemExit("Diagnostics must reach the host agent's socket as user 10001")
    if services["registry"].get("network_mode") != "service:registry-peer":
        raise SystemExit("Registry must stay in the bridge's loopback namespace")
    for path in ("compose.env", "admin-password"):
        if (stack / path).stat().st_mode & 0o077:
            raise SystemExit(f"{path} must be private")
    services = lambda: set(subprocess.check_output([*compose, "config", "--services"], text=True,
                                                   timeout=120).split())
    models = {"model-mock", "model-gateway", "registry-ledger"}
    if services() & models:
        raise SystemExit(f"Without a provider no model service may start: {sorted(services() & models)}")
    choose_test_model(root)
    if not models <= services():
        raise SystemExit("compose.env chose the test model, but it would not start")
    # A platform copy whose images.lock lacks the UI image: up must refuse it.
    unpublished = root.parent / "unpublished-platform"
    shutil.copytree(PLATFORM, unpublished, ignore=shutil.ignore_patterns(".git", "target"))
    lock = unpublished / "images.lock"
    lock.write_text("".join("ui=\n" if line.startswith("ui=") else line
                            for line in lock.read_text().splitlines(keepends=True)))
    denied = subprocess.run([nabsctl, "--root", root, "--platform-dir", unpublished, "--output", "json", "up"],
                            capture_output=True, timeout=60)
    if denied.returncode != 5 or json.loads(denied.stderr)["code"] != "images_unpublished":
        raise SystemExit(f"up must refuse unpublished images without a build: {denied.stderr!r}")
    print("Generated stack: TLS ports on loopback only, private networks, pinned or locked images, "
          "hardened services, private secrets; up refuses unpublished images")


def choose_test_model(root):
    """Choose the test model as the AI provider, as only tests and development do: the assistant,
    the mail analysis and the search embeddings then answer synthetically."""
    with (root / "stack/compose.env").open("a") as env:
        env.write("NABS_MODEL_GATEWAY_CONFIG=./infrastructure/local-services/models.mock.yaml\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--nabsctl", type=Path, required=True)
    parser.add_argument("--check-config", action="store_true")
    parser.add_argument("--backend", type=Path)
    parser.add_argument("--ui", type=Path)
    args = parser.parse_args()
    nabsctl = args.nabsctl.resolve()
    with TemporaryDirectory(prefix="nabs-self-host-") as directory:
        root = Path(directory) / "deployment"
        subprocess.run([nabsctl, "--root", root, "init", "--disposable"], check=True, timeout=120)
        COMPANY.update(json.loads((root / "stack/install.json").read_text())["company"])
        if args.check_config:
            check_config(nabsctl, root)
            return
        choose_test_model(root)
        base = [nabsctl, "--root", root, "--platform-dir", PLATFORM]
        started = monotonic()
        try:
            # Images come from images.lock unless --backend/--ui build them from a checkout.
            build = ["--build-from", args.backend.resolve()] if args.backend else []
            if args.ui:
                build += ["--ui-from", args.ui.resolve()]
            subprocess.run([*base, "up", *build],
                           check=True, timeout=5400)
            print(f"nabsctl up finished in {monotonic() - started:.0f} s", flush=True)
            proof = prove(nabsctl, root / "stack")
            panel(nabsctl, root, proof)
            renewed(nabsctl, root)
            restored(nabsctl, root, proof)
            demo(nabsctl, root)
        except (KeyError, RuntimeError, ValueError, OSError, subprocess.CalledProcessError,
                subprocess.TimeoutExpired):
            subprocess.run([*base, "compose", "--", "ps", "-a"], timeout=120)
            subprocess.run([*base, "compose", "--", "logs", "--no-color", "--tail", "80"], timeout=300)
            raise
        finally:
            subprocess.run([*base, "down", "--volumes"], timeout=600)
        print(f"Self-hosted install proven in {monotonic() - started:.0f} s", flush=True)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"Self-host check failed: {' '.join(map(str, error.cmd[:6]))}")
