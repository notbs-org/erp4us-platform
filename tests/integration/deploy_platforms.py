#!/usr/bin/env python3
"""Deploy deploy/compose.yaml the way its users do and prove the installation end to end.

Usage (on a disposable Docker host, synthetic data only):
  deploy_platforms.py compose
      `docker compose up` of deploy/compose.yaml from this checkout.
  deploy_platforms.py portainer --ref REF [--repository URL]
      Portainer CE (already running on https://127.0.0.1:9443, no administrator yet) creates the
      stack from the Git repository: Stacks -> Add stack -> Repository, through its API.
  deploy_platforms.py coolify --ref REF [--repository URL]
      Coolify (installed with its install script, API on http://127.0.0.1:8000) deploys the
      repository as a Docker Compose application with the domain https://nabs.localhost on the
      proxy's plain HTTP port; its own proxy terminates TLS.

Each run proves: the init service generated every secret, every service is healthy, the
Workspace answers on the host name, `admin` signs in through Keycloak with NABS_ADMIN_PASSWORD
and must replace it, Master Data stores and returns an article, the Registry assistant says it is off (no
model, no test model), sign-out ends the Keycloak session, only the
proxy publishes ports and those on loopback, then a full restart and a redeploy of the same
reference keep data, settings and credentials.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import subprocess
import sys
from time import monotonic, sleep
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import self_host  # noqa: E402  (Keycloak sign-in and API helpers)

PLATFORM = Path(__file__).resolve().parents[2]
COMPOSE = PLATFORM / "deploy/compose.yaml"
HOST = self_host.HOST
PYTHON = "docker.io/library/python:3.13-alpine@sha256:d76f585fb0d5107dd47143da5e61554fd9cae656a30f3470f815cb8475769b6a"
# Services that run once per start; every other service must be running (and healthy).
ONE_SHOT = {"nabs-init", "mongo-init", "mongo-users", "object-storage-init", "identity-keys",
            "identity-setup", "delivery-init", "registry-ledger-owner", "registry-ledger",
            "sales-shipments-init", "procurement-consumer-init", "inventory-provision",
            "inventory-consumer-init"}
PRIVATE_PORTS = {"mongo": 27017, "keycloak-db": 5432, "nats": 4222, "object-storage": 3900}


def log(message):
    print(message, flush=True)


def docker(*args, check=True, timeout=600):
    result = subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout)
    if check and result.returncode:
        raise RuntimeError(f"docker {' '.join(args[:3])}: {result.stderr.strip()[:800]}")
    return result.stdout


def services():
    """The service names of the deploy file (two-space keys under `services:`)."""
    text = COMPOSE.read_text()
    block = text.split("\nservices:\n", 1)[1].split("\nnetworks:\n", 1)[0]
    return set(re.findall(r"^  ([a-z0-9-]+):$", block, re.M))


class InsecureSite(self_host.Site):
    """HTTPS to a proxy whose certificate this test does not know (Coolify's own)."""

    def __init__(self, port=443):  # noqa: super().__init__ needs a CA file
        self.context = ssl.create_default_context()
        self.context.check_hostname = False
        self.context.verify_mode = ssl.CERT_NONE
        self.port = port
        self.cookies = {}


class Platform:
    project = None
    verified_tls = True

    def containers(self):
        rows = docker("ps", "-a", "--filter", f"label=com.docker.compose.project={self.project}",
                      "--format", "{{json .}}")
        result = {}
        for line in rows.splitlines():
            row = json.loads(line)
            labels = dict(item.split("=", 1) for item in row["Labels"].split(",") if "=" in item)
            service = labels.get("com.docker.compose.service")
            if service:
                result[service] = row
        return result

    def state_volume(self):
        names = [name for name in docker("volume", "ls", "-q").split() if name.endswith("nabs-state")]
        names = [name for name in names if self.project.lower() in name.lower()] or names
        if len(names) != 1:
            raise RuntimeError(f"Expected one nabs-state volume, found {names}")
        return names[0]

    def state_file(self, path):
        return docker("run", "--rm", "--network", "none", "-v", f"{self.state_volume()}:/v:ro",
                      PYTHON, "cat", f"/v/deployment/stack/{path}")

    def site(self):
        if not self.verified_tls:
            return InsecureSite()
        ca = Path(os.environ.get("RUNNER_TEMP", "/tmp")) / f"nabs-{self.project}-ca.pem"
        ca.write_text(self.state_file("tls/ca.pem"))
        return self_host.Site(ca, 443)

    def wait_healthy(self, seconds=1500):
        expected = services()
        deadline = monotonic() + seconds
        while True:
            containers = self.containers()
            problems = []
            for service in sorted(expected):
                row = containers.get(service)
                if row is None:
                    problems.append(f"{service}: missing")
                    continue
                state, status = row["State"], row["Status"]
                if service in ONE_SHOT:
                    if state == "exited" and "Exited (0)" in status:
                        continue
                    if state == "exited" or state == "restarting":
                        raise RuntimeError(f"{service} failed: {status}\n{self.logs(service)}")
                    problems.append(f"{service}: {status}")
                elif state != "running" or "starting" in status or "unhealthy" in status:
                    if state in ("exited", "dead") or "unhealthy" in status:
                        if monotonic() > deadline - seconds + 120 and state != "running":
                            raise RuntimeError(f"{service} stopped: {status}\n{self.logs(service)}")
                    problems.append(f"{service}: {status}")
            if not problems:
                return
            if monotonic() > deadline:
                raise RuntimeError("Not healthy in time: " + "; ".join(problems))
            sleep(10)

    def init_started(self):
        """When nabs-init last started; a restart or redeploy runs it again."""
        row = self.containers().get("nabs-init")
        # The platform may remove the container between the two calls.
        return docker("inspect", "--format", "{{.State.StartedAt}}", row["ID"], check=False).strip() if row else ""

    def wait_rerun(self, before, seconds=900):
        # Some platforms answer before they have replaced the containers.
        deadline = monotonic() + seconds
        while self.init_started() in ("", before, "0001-01-01T00:00:00Z"):
            if monotonic() > deadline:
                raise RuntimeError("nabs-init did not start again")
            sleep(5)

    def logs(self, service, tail=60):
        row = self.containers().get(service)
        if not row:
            return ""
        result = subprocess.run(["docker", "logs", "--tail", str(tail), row["ID"]],
                                capture_output=True, text=True, timeout=120)
        return (result.stdout + result.stderr)[-6000:]

    def dump(self):
        for service, row in sorted(self.containers().items()):
            log(f"  {service}: {row['State']} {row['Status']}")
        for service, row in sorted(self.containers().items()):
            if row["State"] != "running" or "unhealthy" in row["Status"] or service == "nabs-init":
                log(f"--- {service}\n{self.logs(service)}")


class Compose(Platform):
    """`docker compose up` of the deploy file from this checkout."""

    def __init__(self, password):
        self.project = "nabs-compose"
        self.env = {**os.environ, "NABS_HOST": HOST, "NABS_ADMIN_PASSWORD": password,
                    "NABS_HTTPS_PORT": "443"}

    def compose(self, *args, timeout=1800):
        subprocess.run(["docker", "compose", "-p", self.project, "-f", str(COMPOSE), *args],
                       check=True, env=self.env, timeout=timeout)

    def deploy(self):
        self.compose("up", "--detach", "--build", "--quiet-pull")

    def restart(self):
        self.compose("down")
        self.compose("up", "--detach")

    def redeploy(self):
        self.deploy()

    def remove(self):
        self.compose("down", "--volumes", timeout=600)


class Http:
    def __init__(self, base, context=None):
        self.base, self.context, self.headers = base, context, {}

    def __call__(self, method, path, body=None, *, form=None, expect=(200, 201, 202, 204)):
        headers = dict(self.headers)
        data = None
        if form is not None:
            boundary = secrets.token_hex(8)
            parts = [f"--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                     for k, v in form.items()]
            data = ("".join(parts) + f"--{boundary}--\r\n").encode()
            headers["Content-Type"] = f"multipart/form-data; boundary={boundary}"
        elif body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(self.base + path, data, headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=900, context=self.context) as response:
                status, text = response.status, response.read().decode()
        except urllib.error.HTTPError as error:
            status, text = error.code, error.read().decode()
        if status not in expect:
            raise RuntimeError(f"{method} {path}: HTTP {status} {text[:1500]}")
        return json.loads(text) if text.strip().startswith(("{", "[")) else text


class Portainer(Platform):
    """Portainer CE: Stacks -> Add stack -> Repository, through the same API its UI uses."""

    def __init__(self, password, repository, ref):
        context = ssl.create_default_context()
        context.check_hostname, context.verify_mode = False, ssl.CERT_NONE
        self.api = Http("https://127.0.0.1:9443/api", context)
        self.project = "nabs"
        self.repository, self.ref = repository, ref
        self.env = [{"name": "NABS_HOST", "value": HOST},
                    {"name": "NABS_ADMIN_PASSWORD", "value": password},
                    {"name": "NABS_HTTPS_PORT", "value": "443"}]
        self.stack = None
        self.endpoint = None

    def reference(self):
        # Users deploy a release tag; the branch is for trying changes before a release.
        kind = "tags" if re.fullmatch(r"\d{4}\.\d{2}\.\d{2}\.\d+", self.ref) else "heads"
        return f"refs/{kind}/{self.ref}"

    def login(self):
        deadline = monotonic() + 300
        while True:
            try:
                self.api("GET", "/system/status")
                break
            except (OSError, RuntimeError):
                if monotonic() > deadline:
                    raise
                sleep(3)
        password = secrets.token_urlsafe(18)
        # A new Portainer prints a one-time setup token; its setup screen asks for it.
        startup = subprocess.run(["docker", "logs", "portainer"], capture_output=True, text=True).stderr
        tokens = re.findall(r"setup_token=([0-9a-f]+)", startup + subprocess.run(
            ["docker", "logs", "portainer"], capture_output=True, text=True).stdout)
        self.api.headers["X-Setup-Token"] = tokens[-1] if tokens else ""
        self.api("POST", "/users/admin/init", {"Username": "admin", "Password": password})
        del self.api.headers["X-Setup-Token"]
        token = self.api("POST", "/auth", {"Username": "admin", "Password": password})["jwt"]
        self.api.headers["Authorization"] = f"Bearer {token}"
        endpoints = self.api("GET", "/endpoints")
        if not endpoints:
            endpoints = [self.api("POST", "/endpoints", form={"Name": "local", "EndpointCreationType": "1"})]
        self.endpoint = endpoints[0]["Id"]
        version = self.api("GET", "/system/version")
        log(f"Portainer {version.get('ServerVersion', version)} with the local Docker environment")

    def deploy(self):
        self.login()
        started = monotonic()
        stack = self.api("POST", f"/stacks/create/standalone/repository?endpointId={self.endpoint}", {
            "name": self.project, "repositoryURL": self.repository,
            "repositoryReferenceName": self.reference(), "composeFile": "deploy/compose.yaml",
            "repositoryAuthentication": False, "env": self.env})
        self.stack = stack["Id"]
        log(f"Portainer created and started stack {self.stack} in {monotonic() - started:.0f} s")

    def restart(self):
        self.api("POST", f"/stacks/{self.stack}/stop?endpointId={self.endpoint}")
        self.api("POST", f"/stacks/{self.stack}/start?endpointId={self.endpoint}")

    def redeploy(self):
        self.api("PUT", f"/stacks/{self.stack}/git/redeploy?endpointId={self.endpoint}", {
            "repositoryReferenceName": self.reference(), "env": self.env,
            "prune": False, "pullImage": True})

    def remove(self):
        if self.stack:
            self.api("DELETE", f"/stacks/{self.stack}?endpointId={self.endpoint}")


class Coolify(Platform):
    """Coolify: a public Git repository as a Docker Compose application, through its API."""

    verified_tls = False

    def __init__(self, password, repository, ref):
        self.api = Http("http://127.0.0.1:8000/api/v1")
        self.password, self.repository, self.ref = password, repository, ref
        self.uuid = None
        self.project = None

    def token(self):
        """An API token of the root user, as Keys & Tokens in the UI creates one."""
        plain = secrets.token_hex(24)
        digest = hashlib.sha256(plain.encode()).hexdigest()
        sql = ("UPDATE instance_settings SET is_api_enabled = true;"
               "INSERT INTO personal_access_tokens (tokenable_type, tokenable_id, name, token, abilities,"
               " team_id, created_at, updated_at) VALUES ('App\\Models\\User', 0, 'nabs-ci',"
               f" '{digest}', '[\"root\"]', 0, now(), now()) RETURNING id;")
        output = docker("exec", "coolify-db", "sh", "-c",
                        'psql -qtA -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "$0"', sql)
        return f"{output.split()[-1]}|{plain}"

    def wait_deployment(self, deployment, seconds=2400):
        deadline = monotonic() + seconds
        while True:
            result = self.api("GET", f"/deployments/{deployment}")
            status = result.get("status")
            if status == "finished":
                return
            if status in ("failed", "cancelled-by-user", "cancelled"):
                logs = result.get("logs") or "[]"
                try:
                    lines = [entry.get("output", "") for entry in json.loads(logs)]
                except ValueError:
                    lines = [str(logs)]
                raise RuntimeError("Coolify deployment " + status + ":\n" + "\n".join(lines)[-8000:])
            if monotonic() > deadline:
                raise RuntimeError(f"Coolify deployment still {status}")
            sleep(10)

    def deploy_now(self):
        result = self.api("POST", f"/deploy?uuid={self.uuid}&force=false")
        deployment = result["deployments"][0]["deployment_uuid"]
        self.wait_deployment(deployment)

    def set_env(self, key, value):
        try:
            self.api("POST", f"/applications/{self.uuid}/envs", {"key": key, "value": value})
        except RuntimeError:
            self.api("PATCH", f"/applications/{self.uuid}/envs", {"key": key, "value": value})

    def deploy(self):
        deadline = monotonic() + 600
        while True:
            try:
                urllib.request.urlopen("http://127.0.0.1:8000/api/health", timeout=10)
                break
            except OSError:
                if monotonic() > deadline:
                    raise
                sleep(5)
        self.api.headers["Authorization"] = f"Bearer {self.token()}"
        log(f"Coolify {self.api('GET', '/version')}")
        servers = self.api("GET", "/servers")
        server = servers[0]["uuid"]
        self.api("POST", f"/servers/{server}/validate", expect=(200, 201, 202, 400))
        deadline = monotonic() + 300
        while not self.api("GET", f"/servers/{server}").get("settings", {}).get("is_reachable"):
            if monotonic() > deadline:
                raise RuntimeError(f"Coolify cannot reach its server: {self.api('GET', f'/servers/{server}').get('settings')}")
            sleep(5)
        project = self.api("POST", "/projects", {"name": "NABS"})["uuid"]
        application = self.api("POST", "/applications/public", {
            "project_uuid": project, "server_uuid": server, "environment_name": "production",
            "git_repository": self.repository, "git_branch": self.ref, "build_pack": "dockercompose",
            "base_directory": "/deploy", "docker_compose_location": "/compose.yaml",
            "ports_exposes": "8081", "instant_deploy": False, "name": "nabs",
            # The domain of the service proxy, as set in the UI; Coolify forwards to port 8081.
            "docker_compose_domains": [{"name": "proxy", "domain": f"https://{HOST}:8081"}]})
        self.uuid = self.project = application["uuid"]
        self.set_env("NABS_HOST", HOST)
        self.set_env("NABS_ADMIN_PASSWORD", self.password)
        started = monotonic()
        self.deploy_now()
        log(f"Coolify built and deployed the application in {monotonic() - started:.0f} s")

    def restart(self):
        result = self.api("POST", f"/applications/{self.uuid}/restart")
        if isinstance(result, dict) and result.get("deployment_uuid"):
            self.wait_deployment(result["deployment_uuid"])

    def redeploy(self):
        self.deploy_now()

    def wait_healthy(self, seconds=1500):
        super().wait_healthy(seconds)
        # Coolify's own proxy picks up the new route a little after the containers are healthy.
        deadline = monotonic() + 300
        while True:
            try:
                status, _, _ = self.site().request("GET", "/")
                if status < 500 and status != 404:
                    return
                problem = f"HTTP {status}"
            except OSError as error:
                problem = str(error)
            if monotonic() > deadline:
                raise RuntimeError(f"Coolify's proxy does not serve {HOST}: {problem}")
            sleep(5)

    def remove(self):
        pass


def published(platform):
    ports = []
    for service, row in platform.containers().items():
        for mapping in filter(None, (part.strip() for part in row.get("Ports", "").split(","))):
            if "->" in mapping:
                ports.append((service, mapping.split("->")[0]))
    return sorted(set(ports))


def private(platform):
    ports = published(platform)
    outside = [(service, port) for service, port in ports
               if service != "proxy" or not port.startswith(("127.0.0.1:", "[::1]:"))]
    if outside:
        raise RuntimeError(f"Only the proxy may publish ports, on loopback: {ports}")
    for service, port in PRIVATE_PORTS.items():
        with socket.socket() as connection:
            connection.settimeout(2)
            if connection.connect_ex(("127.0.0.1", port)) == 0:
                raise RuntimeError(f"{service} answers on 127.0.0.1:{port}")
    log(f"    Only the proxy publishes ports, on loopback ({', '.join(p for _, p in ports) or 'none'}); "
        "databases, NATS and object storage are unreachable from the host")


def prove_first(platform, password):
    init = platform.logs("nabs-init")
    if "initialized for https://" + HOST not in init:
        raise RuntimeError(f"nabs-init did not initialize the installation:\n{init}")
    if password in init:
        raise RuntimeError("nabs-init printed the first password")
    log("(1) nabs-init generated the installation's secrets; every service is healthy")
    site = platform.site()
    status, _, index = site.request("GET", "/")
    if status != 200 or b"<html" not in index.lower():
        raise RuntimeError(f"The Workspace UI did not answer: HTTP {status}")
    status, _, oidc = site.request("GET", "/demo-oidc.json")
    config = json.loads(oidc) if status == 200 else {}
    if config.get("issuer") != f"https://{HOST}/realms/nabs" or config.get("workspaceAttention") is not True:
        raise RuntimeError(f"Unexpected Workspace sign-in settings: HTTP {status} {oidc[:300]!r}")
    status, _, _ = site.request("GET", "/admin/master/console/")
    if status != 404:
        raise RuntimeError(f"The Keycloak console must not be served on the Workspace address: HTTP {status}")
    log("(2) Workspace at https://" + HOST + " with Keycloak as issuer; no Keycloak console there")
    token, changed = self_host.sign_in(site, "admin", password)
    if not changed:
        raise RuntimeError("Keycloak did not ask to replace NABS_ADMIN_PASSWORD at the first sign-in")
    call = self_host.Api(site, token)
    article = call.ok(201, "POST", "/v1/articles:register", {"sku": "DP-PUMP", "name": "Synthetic pump"})
    read = call.ok(200, "GET", f"/v1/articles/{article['id']}")
    if read.get("sku", read.get("article", {}).get("sku")) != "DP-PUMP":
        raise RuntimeError(f"Master Data returned another article: {read!r:.300}")
    log("(3) admin signed in with NABS_ADMIN_PASSWORD and had to set a new password; "
        f"article {article['id']} "
        "created and read back")
    answer = call.ok(200, "POST", "/v1/workspace/goals",
                     {"text": "Which parts mention Synthetic pump?", "mode": "assistant_v1", "allow_model": True})
    if answer.get("kind") != "clarification" or answer.get("reason") != "model_disabled":
        raise RuntimeError(f"The assistant must be off without a model: {json.dumps(answer)[:600]}")
    log("(4) The assistant is off and says so; no model, no test model")
    self_host.sign_out(site)
    log("(5) Signed out; the Keycloak session ended")
    private(platform)
    return {"password": changed, "article": article["id"],
            "env": hashlib.sha256(platform.state_file("compose.env").encode()).hexdigest()}


def prove_again(platform, proof, step):
    init = platform.logs("nabs-init")
    if "settings checked for https://" + HOST not in init:
        raise RuntimeError(f"nabs-init did not run again:\n{init}")
    if hashlib.sha256(platform.state_file("compose.env").encode()).hexdigest() != proof["env"]:
        raise RuntimeError("The generated secrets changed")
    site = platform.site()
    token, changed = self_host.sign_in(site, "admin", proof["password"])
    if changed:
        raise RuntimeError("Keycloak asked for a new password again")
    call = self_host.Api(site, token)
    call.ok(200, "GET", f"/v1/articles/{proof['article']}")
    self_host.sign_out(site)
    private(platform)
    log(f"({step}) Secrets unchanged, admin signs in with the chosen password, the article is still there")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("platform", choices=["compose", "portainer", "coolify"])
    parser.add_argument("--repository", default="https://github.com/notbs-org/platform")
    parser.add_argument("--ref")
    args = parser.parse_args()
    password = "First-" + secrets.token_urlsafe(12)
    if args.platform == "compose":
        platform = Compose(password)
    elif args.platform == "portainer":
        platform = Portainer(password, args.repository, args.ref)
    else:
        platform = Coolify(password, args.repository, args.ref)
    started = monotonic()
    try:
        platform.deploy()
        platform.wait_healthy()
        log(f"Deployed and healthy after {monotonic() - started:.0f} s")
        proof = prove_first(platform, password)
        before = platform.init_started()
        platform.restart()
        platform.wait_rerun(before)
        platform.wait_healthy()
        prove_again(platform, proof, 6)
        log("    after a full restart (stop and start of every container)")
        before = platform.init_started()
        platform.redeploy()
        platform.wait_rerun(before)
        platform.wait_healthy()
        prove_again(platform, proof, 7)
        log("    after a redeploy of the same reference")
        stats = docker("stats", "--no-stream", "--format", "{{.Name}} {{.MemUsage}}")
        total = 0.0
        for line in stats.splitlines():
            usage = line.split()[1]
            value = float(usage.rstrip("GiBMKk"))
            total += value * (1024 if usage.endswith("GiB") else 1 / 1024 if usage.endswith("KiB") else 1)
        log(f"Memory in use by all containers on the host: {total / 1024:.1f} GiB")
    except (KeyError, RuntimeError, ValueError, OSError, subprocess.CalledProcessError,
            subprocess.TimeoutExpired):
        platform.dump()
        raise
    log(f"{args.platform}: deploy/compose.yaml proven in {monotonic() - started:.0f} s")


if __name__ == "__main__":
    main()
