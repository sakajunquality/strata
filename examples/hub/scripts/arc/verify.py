"""Run the three end-to-end checks against a fresh local ARC probe."""
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time

pid = int(sys.argv[1])
log = Path(sys.argv[2])


def until(check, seconds, description):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.5)
    raise RuntimeError(f"Timed out waiting for {description}")


def objects(namespace, resource):
    raw = subprocess.check_output(
        ["kubectl", "-n", namespace, "get", resource, "-o", "json", "--request-timeout=10s"]
    )
    return json.loads(raw)["items"]


def identities():
    tokens = {}
    for subject, issued, expires in re.findall(
        r"^Verified workload (\S+) issued (\d+) expires (\d+)$", log.read_text(), re.M
    ):
        tokens.setdefault(subject, []).append((int(issued), int(expires)))
    return tokens


def control_pods():
    return {
        pod["spec"]["serviceAccountName"]: (
            pod["metadata"]["uid"], tuple(c["restartCount"] for c in pod["status"]["containerStatuses"])
        )
        for pod in objects("arc-system", "pods")
        if not pod["metadata"].get("deletionTimestamp") and pod["status"].get("containerStatuses")
    }


def idle():
    return not objects("arc-runners", "pods") and not objects("arc-runners", "ephemeralrunners")


def run_case(failure=False):
    until(idle, 60, "runner scale-down")
    offset = log.stat().st_size
    os.kill(pid, signal.SIGUSR2 if failure else signal.SIGUSR1)

    def completion():
        with log.open("rb") as stream:
            stream.seek(offset)
            trace = stream.read().decode()
        queued = re.search(r"^Queued (?:success|failure) ([\w-]+)$", trace, re.M)
        if queued:
            found = re.search(rf"^Completed {queued[1]} (.+)$", trace, re.M)
            if found:
                return json.loads(found[1])

    result = until(completion, 240, "runner completion")
    expected = "failed" if failure else "succeeded"
    if result["conclusion"] != expected or expected not in result["steps"]:
        raise RuntimeError(f"Unexpected job result: {result}")
    if not failure and result.get("marker") != "strata-ok":
        raise RuntimeError(f"Missing shell output: {result}")
    until(idle, 60, "runner scale-down after completion")
    print(f"{result}; zero runner pods and resources", flush=True)


until(lambda: len(identities()) == 2, 180, "controller and listener registration")
original = {subject: entries[0] for subject, entries in identities().items()}
pods = control_pods()
if set(pods) != {subject.rsplit(":", 1)[1] for subject in original}:
    raise RuntimeError(f"Unexpected control pods: {list(pods)}")
run_case()
run_case(failure=True)
expiry = max(expires for _, expires in original.values())
print(f"Waiting for both initial tokens to expire at UNIX time {expiry}", flush=True)
while time.time() <= expiry:
    time.sleep(min(30, max(1, expiry + 1 - time.time())))
run_case()
until(lambda: all(identities()[subject][-1][0] > issued for subject, (issued, _) in original.items()),
      330, "both rotated workload identities")
if pods != control_pods():
    raise RuntimeError("A control pod or container restarted during the rotation check")
for subject, entries in identities().items():
    print(f"{subject} issued/expiry {entries[0]} -> {entries[-1]}", flush=True)
