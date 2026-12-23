#!/usr/bin/env python3
"""Install a fresh HiRoute workspace. Preserve the publication and acceptance gates."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import time

CHART = Path(__file__).resolve().parents[1] / "deploy/helm/hiroute"
RELEASE = "hiroute"
GATEWAY = "hiroute-gateway"
TRAFFIC = "hiroute.io/traffic"


def version():
    return next(line.split()[1] for line in (CHART / "Chart.yaml").read_text().splitlines()
                if line.startswith("version:"))


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--context", required=True, help="explicit Kubernetes context")
    cli.add_argument("-n", "--namespace", required=True, help="existing dedicated namespace")
    actions = cli.add_subparsers(dest="action", required=True)
    fresh = actions.add_parser("install", help="initialize PostgreSQL and start Management")
    fresh.add_argument("-f", "--values", action="append", required=True, help="values file, repeatable")
    gateway = actions.add_parser("gateway", help="start closed Gateways after publishing a plan")
    serve = actions.add_parser("serve", help="open the model Service after workload acceptance")
    for action in (gateway, serve):
        action.add_argument("--recover", action="store_true",
                            help="reapply an already recorded failed target phase")
    serve.add_argument("--accepted", required=True, action="store_true",
                       help="confirm per-Pod model requests and corresponding PostgreSQL receipts")
    args = cli.parse_args(argv)
    if not args.context.strip() or not args.namespace.strip():
        cli.error("context and namespace must be explicit")
    if args.action == "install" and any(path == "-" for path in args.values):
        cli.error("use a values file that Helm can read for both preflight and installation")
    helm = ["helm", "--kube-context", args.context, "-n", args.namespace]
    kube = ["kubectl", "--context", args.context, "-n", args.namespace]

    def read(command, optional=False):
        if optional:
            command = command + ["--ignore-not-found"]
        output = subprocess.run(command + ["-o", "json"], check=True,
                                stdout=subprocess.PIPE, text=True).stdout
        return None if optional and not output.strip() else json.loads(output)

    def rollout(component):
        subprocess.run(kube + ["rollout", "status", "deployment/hiroute-" + component,
                               "--timeout=5m"], check=True)

    def latest_release():
        releases = read(helm + ["list", "--filter", "^hiroute$", "--all"])
        if (len(releases) != 1 or releases[0]["name"] != RELEASE
                or releases[0]["namespace"] != args.namespace
                or releases[0]["chart"] != RELEASE + "-" + version()):
            raise SystemExit("Expected the exact HiRoute release and matching chart version in this namespace")
        release = releases[0]
        revision = release["revision"]
        if not revision.isascii() or not revision.isdecimal() or int(revision) < 1:
            raise SystemExit("Expected a positive Helm revision")
        return release["status"], revision

    def release_values(revision):
        config = read(helm + ["get", "values", RELEASE, "--revision", revision, "--all"])
        management = config.get("management") or {}
        bootstrap = config.get("bootstrap") or {}
        if management.get("paused") or management.get("gatewayDrained") or bootstrap.get("enabled"):
            raise SystemExit("Expected active Management and disabled bootstrap outside maintenance")
        return config

    def check_bootstrap():
        for job in read(kube + ["get", "jobs"])["items"]:
            name = job["metadata"]["name"]
            if name.startswith("hiroute-bootstrap-r") and name.removeprefix("hiroute-bootstrap-r").isdecimal():
                status = job.get("status", {})
                if status.get("active") or not any(
                    c["type"] == "Complete" and c["status"] == "True" for c in status.get("conditions", [])
                ):
                    raise SystemExit(f"Inspect unfinished HiRoute bootstrap Job {name} before continuing")

    def require_owned(resource, name):
        metadata = resource["metadata"]
        annotations = metadata.get("annotations", {})
        if (metadata["name"] != name or metadata["namespace"] != args.namespace
                or metadata.get("labels", {}).get("app.kubernetes.io/managed-by") != "Helm"
                or annotations.get("meta.helm.sh/release-name") != RELEASE
                or annotations.get("meta.helm.sh/release-namespace") != args.namespace):
            raise SystemExit(f"Expected {name} to belong to this Helm release")

    def check_workload(component, config, traffic=(), optional=False):
        name = RELEASE + "-" + component
        deployment = read(kube + ["get", "deployment", name], optional=optional)
        if deployment is None:
            return
        require_owned(deployment, name)
        spec = deployment["spec"]
        template = spec["template"]
        values = config[component]
        replicas = values.get("replicas", 2) if component == "gateway" else 1
        if (replicas < 1 or spec.get("replicas") != replicas or spec.get("paused")
                or not any(c["name"] == component and c["image"] == values["image"]
                           for c in template["spec"]["containers"])):
            raise SystemExit(f"Expected {name} image and active replicas to match release values")
        if traffic and template["metadata"]["labels"].get(TRAFFIC) not in traffic:
            raise SystemExit(f"Unexpected traffic label on {name} Pod template")
        return replicas

    def check_service(*expected):
        service = read(kube + ["get", "service", GATEWAY], optional="absent" in expected)
        if service is None:
            return "absent"
        require_owned(service, GATEWAY)
        selector = service["spec"].get("selector") or {}
        state = selector.get(TRAFFIC)
        if (state not in {"closed", "accepted"} or state not in expected
                or selector != {"app.kubernetes.io/name": GATEWAY, TRAFFIC: state}):
            raise SystemExit(f"Expected Gateway Service state: {' or '.join(expected)}")
        return state

    def check_endpoints(replicas=0):
        # EndpointSlice publication can lag a successful Deployment rollout.
        deadline = time.monotonic() + 30
        while True:
            slices = read(kube + ["get", "endpointslices", "-l",
                                  "kubernetes.io/service-name=" + GATEWAY])
            endpoints = [ep for item in slices["items"] for ep in item.get("endpoints", [])]
            if not replicas:
                if endpoints:
                    raise SystemExit("Gateway endpoints exist before acceptance")
                return
            ready = set()
            for endpoint in endpoints:
                conditions = endpoint.get("conditions", {})
                target = endpoint.get("targetRef", {})
                if (conditions.get("ready") is True and not conditions.get("terminating")
                        and target.get("kind") == "Pod" and target.get("uid")):
                    ready.add(target["uid"])
            if len(ready) == replicas:
                return
            if time.monotonic() >= deadline:
                raise SystemExit(f"Expected {replicas} distinct Ready endpoints for the serving Gateway")
            time.sleep(1)

    def advance(phase, bootstrap=False, release=None, recovery_values=None):
        current = latest_release()
        if release is not None and current != release:
            raise SystemExit("Helm release revision changed before upgrade")
        if recovery_values is None and current[0] != "deployed":
            raise SystemExit("Expected a deployed HiRoute release before reusing values")
        command = helm + ["upgrade", RELEASE, str(CHART), "--wait",
                          "--timeout", "15m", "--set", "phase=" + phase,
                          "--set", "bootstrap.enabled=" + str(bootstrap).lower()]
        if bootstrap:
            command.append("--wait-for-jobs")
        if recovery_values is None:
            subprocess.run(command + ["--reuse-values"], check=True)
        else:
            # Helm reuses the last deployed revision's values even when the
            # latest revision failed. Supply the failed revision's values explicitly.
            subprocess.run(command + ["--reset-values", "-f", "-"], check=True,
                           input=json.dumps(recovery_values), text=True)

    def finish_phase(target, release, config):
        serving = target == "serving"
        rollout("management")
        rollout("gateway")
        check_workload("management", config)
        replicas = check_workload("gateway", config, ("accepted",) if serving else (None,))
        if latest_release() != release:
            raise SystemExit("Helm release revision changed during post-upgrade checks")
        check_service("accepted" if serving else "closed")
        check_endpoints(replicas if serving else 0)
        if serving:
            print("Gateway Service is accepting traffic.")
        else:
            print("Gateway ready with traffic closed. Verify each Pod and its accounting receipts.")

    if args.action == "install":
        values = [part for path in args.values for part in ("-f", path)]
        # Validate the eventual serving configuration before creating any resources.
        subprocess.run(helm + ["template", RELEASE, str(CHART), "--kube-version", "1.32.0",
                               "--is-upgrade", *values, "--set", "phase=serving",
                               "--set", "bootstrap.enabled=false"], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(helm + ["install", RELEASE, str(CHART), *values, "--wait", "--timeout", "15m",
                               "--set", "phase=database", "--set", "bootstrap.enabled=false"], check=True)
        advance("database", bootstrap=True)
        advance("management")
        rollout("management")
        print("Management ready. Publish a plan and provision employee access before gateway.")
        return

    serving = args.action == "serve"
    previous, target = ("gateway", "serving") if serving else ("management", "gateway")
    status, revision = release = latest_release()
    if status not in {"deployed", "failed"}:
        raise SystemExit(f"Expected a deployed or failed HiRoute release, found {status}")
    config = release_values(revision)
    phase = config.get("phase")
    if status == "failed" and phase == target and not args.recover:
        raise SystemExit(f"Inspect failed {target} revision {revision}, then retry with --recover")
    if phase != target and (args.recover or status != "deployed" or phase != previous):
        raise SystemExit(f"Expected deployed {previous} for promotion or recorded {target} for retry")

    check_bootstrap()
    if status == "deployed" and phase == target:
        finish_phase(target, release, config)
        return

    rollout("management")
    check_workload("management", config)
    if serving:
        allowed_service = ("closed", "accepted") if args.recover else ("closed",)
        state = check_service(*allowed_service)
        if state == "closed":
            rollout("gateway")
        # Once the Service is switched, a failed serving revision can have
        # only part of its Gateway rollout complete. Reapply before waiting.
        check_workload("gateway", config, (None, "accepted") if args.recover else (None,))
        if state == "closed":
            check_service("closed")
            check_endpoints()
    else:
        allowed_service = ("closed", "absent") if args.recover else ("absent",)
        check_service(*allowed_service)
        if args.recover:
            check_workload("gateway", config, (None,), optional=True)
        check_endpoints()

    advance(target, release=release, recovery_values=config if args.recover else None)
    deployed = latest_release()
    if deployed != ("deployed", str(int(revision) + 1)):
        raise SystemExit(f"Expected a new deployed {target} revision")
    config = release_values(deployed[1])
    if config.get("phase") != target:
        raise SystemExit(f"Expected saved {target} phase after upgrade")
    finish_phase(target, deployed, config)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} exited with status {error.returncode}. Inspect the release before retrying.")
