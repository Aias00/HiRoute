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
    actions.add_parser("gateway", help="start closed Gateways after publishing a plan")
    serve = actions.add_parser("serve", help="open the model Service after workload acceptance")
    serve.add_argument("--accepted", required=True, action="store_true",
                       help="confirm per-Pod model requests and corresponding PostgreSQL receipts")
    args = cli.parse_args(argv)
    if not args.context.strip() or not args.namespace.strip():
        cli.error("context and namespace must be explicit")
    if args.action == "install" and any(path == "-" for path in args.values):
        cli.error("use a values file that Helm can read for both preflight and installation")
    helm = ["helm", "--kube-context", args.context, "-n", args.namespace]
    kube = ["kubectl", "--context", args.context, "-n", args.namespace]

    def read(command):
        return json.loads(subprocess.run(command + ["-o", "json"], check=True,
                                         stdout=subprocess.PIPE, text=True).stdout)

    def rollout(component):
        subprocess.run(kube + ["rollout", "status", "deployment/hiroute-" + component,
                               "--timeout=5m"], check=True)

    def require_phase(expected):
        releases = read(helm + ["list", "--filter", "^hiroute$", "--all"])
        if (len(releases) != 1 or releases[0]["name"] != RELEASE
                or releases[0]["status"] != "deployed" or releases[0]["chart"] != "hiroute-" + version()):
            raise SystemExit("Expected a deployed HiRoute release matching this chart")
        config = read(helm + ["get", "values", RELEASE])
        if config.get("phase") != expected or config.get("management", {}).get("paused"):
            raise SystemExit(f"Expected active {expected} phase")

    def check_service(opened):
        state = "accepted" if opened else "closed"
        selector = read(kube + ["get", "service", "hiroute-gateway"])["spec"]["selector"]
        if selector.get("hiroute.io/traffic") != state:
            raise SystemExit(f"Expected {state} Gateway selector")
        # EndpointSlice publication can lag a successful Deployment rollout.
        deadline = time.monotonic() + 30
        while True:
            slices = read(kube + ["get", "endpointslices", "-l",
                                  "kubernetes.io/service-name=hiroute-gateway"])
            endpoints = [ep for item in slices["items"] for ep in item.get("endpoints", [])]
            if not opened:
                if endpoints:
                    raise SystemExit("Gateway endpoints exist before acceptance")
                return
            if any(ep.get("conditions", {}).get("ready") is True for ep in endpoints):
                return
            if time.monotonic() >= deadline:
                raise SystemExit("Serving upgrade applied but no Ready endpoints were observed")
            time.sleep(1)

    def advance(phase, bootstrap=False):
        command = helm + ["upgrade", RELEASE, str(CHART), "--reuse-values", "--wait",
                          "--timeout", "15m", "--set", "phase=" + phase,
                          "--set", "bootstrap.enabled=" + str(bootstrap).lower()]
        if bootstrap:
            command.append("--wait-for-jobs")
        subprocess.run(command, check=True)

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
    elif args.action == "gateway":
        require_phase("management")
        rollout("management")
        advance("gateway")
        rollout("gateway")
        check_service(False)
        print("Gateway ready with traffic closed. Verify each Pod and its accounting receipts.")
    else:
        require_phase("gateway")
        rollout("management")
        rollout("gateway")
        check_service(False)
        advance("serving")
        rollout("gateway")
        check_service(True)
        print("Gateway Service is accepting traffic.")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} exited with status {error.returncode}. Inspect the release before retrying.")
