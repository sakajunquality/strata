// The scale set runs one job at a time from the push queue or the fixed-job probe.
import { SignJWT } from "jose";
import type { Hono } from "hono";

import type { PushRun, pushSource } from "./workflows";

export type PushOptions = { source: ReturnType<typeof pushSource>; archive: ArrayBuffer; checkoutSha: string };
type Conclusion = "success" | "failure";
async function newJob(expected: Conclusion, id: number, signingKey: Uint8Array, push?: PushRun) {
  const expires = Math.floor(Date.now() / 1000) + 900;
  const token = await new SignJWT({}).setSubject(String(id)).setIssuedAt()
    .setProtectedHeader({ alg: "HS256" }).sign(signingKey);
  return {
    expires, expected, id, push, closed: false, jobId: crypto.randomUUID(), planId: crypto.randomUUID(), stepId: crypto.randomUUID(),
    token, assigned: true, acquired: false, runner: "", sessionId: crypto.randomUUID(),
  };
}
const encode = (value: unknown) => Buffer.from(JSON.stringify(value)).toString("base64");

type Assigned = { id: number; jobId: string; planId: string; stepId: string; token: string; expected: Conclusion; push?: PushRun };
/** What a runner is sent when it acquires a job: the steps, their context and the credentials to report back with. */
export function jobMessage(origin: string, repo: string, current: Assigned) {
  const mapping = (key: string, value: unknown) => ({ type: 2, map: [{ key, value }] });
  const script = current.expected === "success" ? 'echo strata-ok | tee marker\necho "marker=$(cat marker)" >> "$GITHUB_OUTPUT"' : "exit 1";
  const push = current.push;
  const workflow = push?.definition;
  const context = { repository: repo, workflow: workflow?.name ?? "probe", ...(push && {
    sha: push.sha, ref: push.ref, event_name: "push", server_url: push.gitUrl, repository_owner: repo.split("/")[0],
    run_id: String(push.id), run_attempt: "1",
  }) };
  const steps = workflow?.steps.map((step, index) => ({
    id: crypto.randomUUID(), type: "action", contextName: "step" + index, condition: "success()",
    displayName: step.name ?? ("run" in step ? "Run shell command" : step.uses),
    ...("run" in step ? { reference: { type: "script" }, inputs: mapping("script", step.run) } :
      { reference: { type: "repository", repositoryType: "GitHub", name: "actions/checkout", ref: step.uses.split("@")[1] } }),
  }));
  return {
    messageType: "RunnerJobRequest", requestId: current.id, jobId: current.jobId, jobDisplayName: workflow?.name ?? "Strata probe", jobName: workflow?.job ?? "probe",
    plan: { planId: current.planId, planType: "Build", version: 12 }, timeline: { id: current.jobId }, workspace: {},
    resources: { endpoints: [{ name: "SystemVssConnection", url: origin + "/broker/",
      authorization: { scheme: "OAuth", parameters: { AccessToken: current.token } }, data: {} }] },
    variables: { "system.github.job": { value: workflow?.job ?? "probe" }, ...(push && {
      "system.github.token": { value: push.checkout, isSecret: true },
      "system.jobRequestType": { value: "RunnerJobRequest" }, "system.github.launch_endpoint": { value: origin },
    }) },
    contextData: { strategy: { t: 2, d: [] }, matrix: { t: 2, d: [] }, github: { t: 2, d: Object.entries(context).map(([k,v]) => ({ k,v })) } },
    steps: steps ?? [{ id: current.stepId, type: "action", reference: { type: "script" }, contextName: "fixed",
      displayName: "Fixed command", condition: "success()", inputs: mapping("script", script) }],
    jobOutputs: push ? undefined : mapping("marker", { type: 3, expr: "steps.fixed.outputs.marker" }),
  };
}

/** Where a runner downloads the actions a job uses: only the pinned checkout. Null for anything else. */
export function resolveActions(refs: unknown, origin: string, checkoutSha: string) {
  const actions: Record<string, unknown> = {};
  if (!Array.isArray(refs)) return null;
  for (const ref of refs as ({ action?: unknown; version?: unknown } | null)[]) {
    if (ref?.action !== "actions/checkout" || typeof ref.version !== "string" || !["v4", checkoutSha].includes(ref.version)) return null;
    actions[`actions/checkout@${ref.version}`] = {
      name: ref.action, resolved_name: ref.action, resolved_sha: checkoutSha, version: ref.version,
      tar_url: origin + "/checkout.tar.gz",
    };
  }
  return { actions };
}

export function fixedJobs(app: Hono, origin: string, repo: string, options?: PushOptions) {
  let job: Awaited<ReturnType<typeof newJob>> | undefined;
  let preparing = false;
  let sequence = 0;
  let revision = 1;
  let acknowledged = 0;
  const changes = new EventTarget();
  const runnerKey = crypto.getRandomValues(new Uint8Array(32));

  function publish() {
    revision++;
    changes.dispatchEvent(new Event("change"));
  }

  function waitFor(event: string, timeout: number) {
    return new Promise<void>(resolve => {
      const finish = () => {
        clearTimeout(timer);
        changes.removeEventListener(event, finish);
        resolve();
      };
      const timer = setTimeout(finish, timeout);
      changes.addEventListener(event, finish, { once: true });
    });
  }

  async function enqueue(expected: Conclusion, push?: PushRun) {
    if (preparing || job?.assigned || (job && acknowledged < revision)) {
      console.info("Waiting for the current job and its scale-down acknowledgement");
      return;
    }
    preparing = true;
    try {
      job = await newJob(expected, ++sequence, runnerKey, push);
      publish();
      console.info("Queued", push ? push.sha : expected, job.jobId);
    } finally {
      preparing = false;
    }
  }
  function expireJob() {
    if (job && (job.assigned || !job.closed) && Date.now() >= job.expires * 1000) {
      if (job.push) options!.source.finish(job.push, "interrupted", "Runner lease expired");
      job.assigned = false;
      job.closed = true;
      publish();
    }
  }
  const dispatch = async () => {
    try {
      expireJob();
      if (options && (!job || (!job.assigned && job.closed && acknowledged >= revision))) {
        const run = options.source.claim();
        if (run) await enqueue("success", run);
      }
    } catch (error) { console.error("ARC dispatch:", error); }
    setTimeout(dispatch, 1000).unref();
  };
  void dispatch();
  if (options) {
    app.post("/actions/build/:plan/jobs/:job/runnerresolve/actions", async c => {
      if (!job?.assigned || !job.push || c.req.param("plan") !== job.planId || c.req.param("job") !== job.jobId ||
          c.req.header("authorization") !== "Bearer " + job.token) return c.body(null, 403);
      const resolved = resolveActions((await c.req.json().catch(() => null))?.actions, origin, options.checkoutSha);
      return resolved ? c.json(resolved) : c.body(null, 422);
    });
    app.get("/checkout.tar.gz", c => c.body(options.archive));
  }

  const agents = "/_apis/distributedtask/pools/0/agents";
  const agent = () => job?.assigned && job.runner ? { id: job.id, name: job.runner, runnerScaleSetId: 1 } : undefined;
  app.get(agents, c => {
    const current = agent();
    const list = current && current.name === c.req.query("agentName") ? [current] : [];
    return c.json({ count: list.length, value: list });
  });
  app.get(`${agents}/:id`, c => {
    const current = agent();
    return current?.id === Number(c.req.param("id")) ? c.json(current) : c.body(null, 404);
  });
  app.delete(`${agents}/:id`, c => agent()?.id === Number(c.req.param("id")) ? c.body(null, 409) : c.body(null, 204));
  app.post("/_apis/runtime/runnerscalesets/1/generatejitconfig", async c => {
    if (!job?.assigned) return c.body(null, 404);
    const { name, workFolder } = await c.req.json();
    if (job.runner && job.runner !== name) return c.body(null, 409);
    job.runner = name;
    const settings = {
      agentId: job.id, agentName: name, poolId: 1, poolName: "Default", serverUrl: origin + "/broker/",
      serverUrlV2: origin + "/broker/", gitHubUrl: origin + "/" + repo, workFolder: workFolder || "_work",
      ephemeral: true, disableUpdate: true, useV2Flow: true,
    };
    return c.json({ runner: agent(), encodedJITConfig: encode({
      ".runner": encode(settings), ".credentials": encode({ scheme: "OAuthAccessToken", data: { token: job.token } }),
    }) });
  });

  const inactiveLease = { source: "actions-run-service", code: 404, message: "Job lease is no longer active" };
  app.use("/broker/*", async (c, next) => {
    if (!job || Date.now() >= job.expires * 1000 || c.req.header("authorization") !== "Bearer " + job.token) {
      if (c.req.path === "/broker/renewjob") return c.json(inactiveLease, 404);
      return c.body(null, 401);
    }
    await next();
  });
  app.post("/broker/session", c => c.json({ sessionId: job!.sessionId }));
  app.delete("/broker/session", c => { job!.closed = true; return c.body(null, 204); });
  app.get("/broker/message", async c => {
    const current = job!;
    if (current.acquired || !current.assigned) {
      await Bun.sleep(1000);
      return c.body(null, 202);
    }
    return c.json({ messageId: current.id, messageType: "RunnerJobRequest", body: JSON.stringify({
      runner_request_id: current.jobId, run_service_url: origin + "/broker/",
    }) });
  });
  app.post("/broker/acquirejob", async c => {
    const current = job!;
    const request = await c.req.json();
    if (current !== job || !current.assigned || Date.now() >= current.expires * 1000 || request.jobMessageId !== current.jobId)
      return c.json(inactiveLease, 404);
    if (current.acquired) return c.json({ source: "actions-run-service", code: 409, message: "Job already acquired" }, 409);
    current.acquired = true;
    return c.json(jobMessage(origin, repo, current));
  });
  app.post("/broker/renewjob", async c => {
    const current = job!;
    const request = await c.req.json();
    const until = Math.floor(Date.now() / 1000) + 900;
    if (current !== job || !current.assigned || !current.acquired || Date.now() >= current.expires * 1000 ||
        request.planId !== current.planId || request.jobId !== current.jobId ||
        (current.push && !options!.source.renew(current.push, until))) {
      return c.json(inactiveLease, 404);
    }
    current.expires = until;
    return c.json({ lockedUntil: new Date(until * 1000).toISOString() });
  });
  app.post("/broker/completejob", async c => {
    const result = await c.req.json();
    if (!["succeeded", "succeededWithIssues", "failed", "canceled", "skipped", "abandoned"].includes(result.conclusion))
      return c.body(null, 400);
    if (result.jobId !== job!.jobId || result.planId !== job!.planId) return c.body(null, 409);
    console.info("Completed", result.jobId, JSON.stringify({ conclusion: result.conclusion,
      marker: result.outputs?.marker?.value, steps: result.stepResults?.map((s: { conclusion: unknown }) => s.conclusion) }));
    if (job!.assigned) {
      if (job!.push) options!.source.finish(job!.push, result.conclusion, JSON.stringify(result.stepResults ?? []));
      job!.assigned = false;
      publish();
    }
    // Let ARC observe zero demand before the ephemeral runner exits.
    if (acknowledged < revision) await waitFor("ack", 5000);
    return c.json({});
  });
  return {
    enqueueFixed: (expected: Conclusion) => enqueue(expected),
    assigned: () => Number(job?.assigned ?? false),
    revision: () => revision,
    wait: () => waitFor("change", 2000),
    acknowledge(id: number) {
      if (id !== revision) return;
      acknowledged = id;
      changes.dispatchEvent(new Event("ack"));
    },
  };
}
