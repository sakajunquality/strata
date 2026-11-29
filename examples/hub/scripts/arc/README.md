# ARC job and workload identity probe

This standalone service runs a fixed shell step on an ephemeral official runner.
It uses ARC 0.15.1, one repository, one scale set, one job at a time and in-memory
state. A successful step echoes `strata-ok` and returns it as a workflow output.
The failure step exits with status 1.

## Bootstrap identity

The controller and listener each have a loopback sidecar and their own projected
Kubernetes ServiceAccount token (audience `strata-arc`, lifetime ten minutes).
The sidecar reads the mounted file on every registration request. ARC's chart
requires a value in `github_token`; the fixture supplies the public literal
`local-bootstrap`. Only the short-lived signed workload token authenticates the
request at the probe. Runner pods receive a separate job credential.

## Reproduce on Docker Desktop

Use Bash, Bun, jq, kind, kubectl and Helm. Start in `examples/hub/scripts/arc`.
Use a separate terminal for the job signals, or run the probe in the background
as below. These values assume Docker Desktop routes `host.docker.internal` to
the host loopback interface.

```bash
work=$(mktemp -d)
export KUBECONFIG="$work/config"
kind create cluster --name strata-job-probe --kubeconfig "$KUBECONFIG"
charts=oci://ghcr.io/actions/actions-runner-controller-charts
helm install arc-controller "$charts/gha-runner-scale-set-controller" --version 0.15.1 \
  -n arc-system --create-namespace --wait
kubectl create namespace arc-runners
kubectl -n arc-system create configmap strata-identity --from-file=identity.py
jq '{spec:{template:{spec:.}}}' pod-spec.json > "$work/controller.json"
kubectl patch deployment -n arc-system arc-controller-gha-rs-controller --patch-file "$work/controller.json"

runner_image=ghcr.io/actions/actions-runner@sha256:6d0b2d80d80f143f77dcb676e50920100bbb547e39e883454d57f45ab8c31300
jq --arg img "$runner_image" '{
  listenerTemplate:{spec:(.containers += [{name:"listener"}])},
  template:{spec:{containers:[{name:"runner",image:$img,command:["/home/runner/run.sh"]}]}}
}' pod-spec.json > "$work/set.json"

export ARC_BOOTSTRAP_ORIGIN=http://127.0.0.1:29419
export ARC_ORIGIN=http://host.docker.internal:29418 ARC_REPOSITORY=demo/project
export ARC_OIDC_AUDIENCE=strata-arc
export ARC_OIDC_ISSUER=$(kubectl get --raw /.well-known/openid-configuration | jq -r .issuer)
export ARC_JWKS_FILE="$work/keys.json"
kubectl get --raw /openid/v1/jwks > "$ARC_JWKS_FILE"
# ARC derives the listener name from the namespace, group and bootstrap URL.
export ARC_OIDC_SUBJECT=system:serviceaccount:arc-system:arc-controller-gha-rs-controller,system:serviceaccount:arc-system:probe-set-5bf45f8f-listener
(cd ../.. && bun install --frozen-lockfile)
bun probe.ts > "$work/probe.log" 2>&1 &
probe_pid=$!

helm install probe-set "$charts/gha-runner-scale-set" --version 0.15.1 -n arc-runners \
  --set githubConfigUrl="$ARC_BOOTSTRAP_ORIGIN/$ARC_REPOSITORY" \
  --set githubConfigSecret.github_token=local-bootstrap \
  --set minRunners=0 --set maxRunners=1 -f "$work/set.json"
```

Run the end-to-end check with the same kubeconfig. It queues the success and
failure jobs, waits for both original workload tokens to expire, and runs a
third job. It checks the workflow output, the failed step, scale-down to zero
pods and EphemeralRunner resources, and both ServiceAccounts' new issue times.
It also checks that the control-plane pods and their containers stayed up.

```bash
python3 verify.py "$probe_pid" "$work/probe.log"
```

For individual jobs, send `kill -USR1 "$probe_pid"` (success) or
`kill -USR2 "$probe_pid"` (failure). Run the automated check against a fresh
probe before experimenting with individual jobs.

```bash
kill "$probe_pid"
kind delete cluster --name strata-job-probe --kubeconfig "$KUBECONFIG"
```

## Run workflows from a private Strata repository

For the local configuration above, create the private repository `demo/project`
in Hub. Start Strata with the Hub authorization hook and use a service-owned
`STRATA_ADMIN_TOKEN` for the management API. Run one probe process for the
repository. Before starting `bun probe.ts`, configure these additional variables:

```bash
export HUB_DB=/absolute/path/to/hub.sqlite
export STRATA_URL=http://127.0.0.1:8080
export STRATA_PUBLIC_URL=http://host.docker.internal:8080
# Use the same STRATA_ADMIN_TOKEN as Hub.
export ARC_PUSH_REPO_ID=$(sqlite3 "$HUB_DB" "SELECT repos.id FROM repos JOIN owners ON owners.id=repos.owner_id WHERE owners.name='demo' AND repos.name='project'")
export ARC_SCALE_SET=probe-set
export ARC_CHECKOUT_ARCHIVE="$work/checkout.tar.gz"
curl -fsSL https://codeload.github.com/actions/checkout/tar.gz/11bd71901bbe5b1630ceea73d27597364c9af683 -o "$ARC_CHECKOUT_ARCHIVE"
```

The probe checks the archive digest at startup. The official runner retrieves the
action from the probe. Checkout fetches the repository directly from Strata with
a job-specific, read-only credential. Hub revokes it when the job finishes,
with a 15-minute maximum lifetime.

Push a branch with `.github/workflows/build.yml`:

```yaml
name: Verify checkout
on: push
jobs:
  check:
    runs-on: probe-set
    steps:
      - uses: actions/checkout@v4
      - name: Check the pushed revision
        run: test "$(git rev-parse HEAD)" = "$GITHUB_SHA"
```

Open `/api/repos/demo/project/actions/runs` in your signed-in Hub session for
the latest 100 runs, including their refs, commit SHAs, workflow paths, results
and step details. Repository read permission is required.

The consumer starts at the oldest retained event on first use and resumes from
its own cursor. It records the cursor and runs for each event in one SQLite
transaction. It reads workflows from the pushed commit, queues successive runs
and executes one job at a time. After an interruption, an abandoned running job
is marked interrupted when its lease expires. The runner renews its execution
lease while the job is active. The checkout credential retains its original
15-minute expiry. The 1 MiB input limit applies to the workflow file and its expanded step data.

The supported subset is branch pushes, one job per workflow, a literal scale
set name, literal shell steps and checkout v4. The `v4` alias selects the
pinned v4.2.2 archive above. Unsupported push workflow syntax is recorded as
an invalid run. This setup uses local HTTP, a JWKS snapshot and an in-memory
ARC session.

## GitHub-compatible runner API

Runners that are not managed by ARC, such as one Cloud Run job execution per
workflow job, are registered through the same REST API a controller uses with
GitHub. `github-api.ts` serves it for one repository, in place of the probe:
start one or the other for a repository, not both.

```bash
export HUB_DB=/absolute/path/to/hub.sqlite
export STRATA_URL=http://127.0.0.1:8080 STRATA_PUBLIC_URL=http://127.0.0.1:8080
# Use the same STRATA_ADMIN_TOKEN as Hub.
export ARC_ORIGIN=http://127.0.0.1:29418
export ARC_PUSH_REPO_ID=...            # as above
export ARC_CHECKOUT_ARCHIVE=...        # as above
bun github-api.ts
```

It listens on the port of `ARC_ORIGIN` on loopback. Where a platform assigns
the port, it listens on `PORT`; set `ARC_LISTEN_HOST=0.0.0.0` there.

The API is under `$ARC_ORIGIN/api/v3`, the base URL a GitHub Enterprise Server
client is given. Callers authenticate with a Hub access token, sent as
`Authorization: Bearer <token>`. Reading runs and jobs takes read permission on
the repository; everything under `runners` takes admin permission.

| | |
|---|---|
| `GET /repos/<owner>/<repo>/actions/runs` | Runs, newest first. Filters: `status` (`queued`, `in_progress`, `completed` or a conclusion), `branch`, `head_sha`, `event`; `per_page` and `page`. |
| `GET /repos/<owner>/<repo>/actions/runs/<id>` | One run. |
| `GET /repos/<owner>/<repo>/actions/runs/<id>/jobs` | Its job, with the `labels` it asks for and the runner that took it. |
| `GET /repos/<owner>/<repo>/actions/jobs/<id>` | One job. |
| `POST /repos/<owner>/<repo>/actions/runners/generate-jitconfig` | Registers an ephemeral runner from `name`, `labels`, `runner_group_id` (1) and `work_folder`. Answers with `runner` and `encoded_jit_config`. |
| `GET /repos/<owner>/<repo>/actions/runners` | The registered runners, with `status` and `busy`. |
| `GET`, `DELETE /repos/<owner>/<repo>/actions/runners/<id>` | One runner; removing it. A runner with a job is not removed (422). |

A controller polls for queued runs, reads the labels of their jobs, registers
a runner carrying them and starts the official runner with the result:

```bash
api=$ARC_ORIGIN/api/v3/repos/demo/project/actions
curl -H "Authorization: Bearer $HUB_TOKEN" "$api/runs?status=queued"
config=$(curl -H "Authorization: Bearer $HUB_TOKEN" -X POST "$api/runners/generate-jitconfig" \
  -d '{"name":"runner-1","runner_group_id":1,"labels":["cloud-run"]}' | jq -r .encoded_jit_config)
./run.sh --jitconfig "$config"
```

Here `runs-on` may be one label or a list, such as `[self-hosted, cloud-run]`.
A runner takes the oldest queued job whose labels it all carries
(`self-hosted` is added to every runner), and several runners work side by
side. It runs that one job and is then removed. A runner that takes no job
for an hour is removed too. The supported workflow subset is otherwise the one above.

Registered runners are held in memory: run one instance, and expect a restart
to forget them. Their jobs are then marked interrupted when the lease expires.
The runner must reach `ARC_ORIGIN`, and Strata at `STRATA_PUBLIC_URL`.
