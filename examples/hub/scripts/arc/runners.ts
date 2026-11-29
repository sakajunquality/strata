// GitHub's REST API for self-hosted runners, for one repository. A controller
// lists the queued runs, registers a just-in-time runner for one and starts it
// wherever it likes; the runner then takes the oldest job its labels fit.
import { SignJWT } from "jose";
import type { Context, Hono } from "hono";
import { apiUser } from "../../server/auth";
import { canRead, db, permission, repoById } from "../../server/db";
import { jobMessage, resolveActions, type PushOptions } from "./jobs";
import type { PushRun } from "./workflows";
import type { Workflow } from "./workflow-file";

type Job = { push: PushRun; jobId: string; planId: string; acquired: boolean; expires: number };
type Runner = { id: number; name: string; labels: string[]; token: string; created: number; seen: number; session?: string; job?: Job; done?: { jobId: string; planId: string } };
type Row = {
  id: number; ref: string; sha: string; path: string; workflow: string | null; status: string;
  created: number | null; runner_id: number | null; runner_name: string | null;
};

/** How a run's state here reads as GitHub's status and conclusion. */
const states: Record<string, [string, string | null]> = {
  queued: ["queued", null], running: ["in_progress", null],
  succeeded: ["completed", "success"], succeededWithIssues: ["completed", "success"], failed: ["completed", "failure"],
  canceled: ["completed", "cancelled"], abandoned: ["completed", "cancelled"], interrupted: ["completed", "cancelled"],
  skipped: ["completed", "skipped"], invalid: ["completed", "startup_failure"],
};
const columns = "id,ref,sha,path,workflow,status,created,runner_id,runner_name";
const idleSeconds = 3600;
const maxRunners = 100;

export function registeredRunners(app: Hono, origin: string, repoId: string, options: PushOptions) {
  const repository = repoById(repoId);
  if (!repository) throw Error("Unknown repository");
  const repo = `${repository.owner_name}/${repository.name}`;
  const base = `/api/v3/repos/${repo}/actions`;
  const url = origin + base;
  const signingKey = crypto.getRandomValues(new Uint8Array(32));
  const runners = new Map<number, Runner>();
  // Above every runner a past process recorded, so that an id names one runner only.
  let sequence = db.query<{ last: number | null }, []>("SELECT MAX(runner_id) AS last FROM arc_runs").get()?.last ?? 0;

  /**
   * Forgets runners whose job lease ran out, that finished, or that took no job
   * within the hour, however often they asked. Leases of jobs whose runner a
   * past process registered run out in the database alone.
   */
  function sweep() {
    options.source.expire();
    const time = Date.now();
    for (const runner of runners.values()) {
      if (runner.job && time >= runner.job.expires * 1000) {
        options.source.finish(runner.job.push, "interrupted", "Runner lease expired");
        runners.delete(runner.id);
      } else if (runner.done ? time - runner.seen >= 60_000 : !runner.job && time - runner.created >= idleSeconds * 1000) {
        runners.delete(runner.id);
      }
    }
  }
  const listed = () => { sweep(); return [...runners.values()].filter(runner => !runner.done); };
  const describe = (runner: Runner) => ({
    id: runner.id, name: runner.name, os: "unknown", ephemeral: true,
    status: runner.session && Date.now() - runner.seen < 60_000 ? "online" : "offline", busy: !!runner.job,
    labels: runner.labels.map((name, id) => ({ id: id + 1, name, type: name === "self-hosted" ? "read-only" : "custom" })),
  });

  // An access token of the hub stands where GitHub takes a personal access or installation token.
  const error = (c: Context, status: 400 | 403 | 404 | 409 | 422, message: string) => c.json({ message, status: String(status) }, status);
  function access(c: Context) {
    // Read again each time: the repository may have been made private, renamed or removed since.
    const current = repoById(repoId);
    if (!current || `${current.owner_name}/${current.name}` !== repo) return "none";
    const user = apiUser(c.req.header("authorization")?.replace(/^token /i, "Bearer "));
    return permission(current, user?.id ?? null);
  }
  app.use(`${base}/*`, async (c, next) => {
    const granted = access(c);
    sweep();
    // As GitHub does, a repository the caller cannot see is not said to exist.
    if (!canRead(granted)) return error(c, 404, "Not Found");
    if (c.req.path.startsWith(`${base}/runners`) && granted !== "admin") return error(c, 403, "Must have admin rights to Repository.");
    await next();
  });

  const time = (seconds: number | null) => seconds === null ? null : new Date(seconds * 1000).toISOString();
  const state = (row: Row) => states[row.status] ?? ["completed", "failure"];
  const definition = (row: Row) => row.workflow ? JSON.parse(row.workflow) as Workflow : null;
  const run = (row: Row) => ({
    id: row.id, name: definition(row)?.name ?? row.path, path: row.path, event: "push",
    head_branch: row.ref.replace(/^refs\/heads\//, ""), head_sha: row.sha, run_number: row.id, run_attempt: 1,
    status: state(row)[0], conclusion: state(row)[1], created_at: time(row.created),
    url: `${url}/runs/${row.id}`, jobs_url: `${url}/runs/${row.id}/jobs`, repository: { name: repository.name, full_name: repo },
  });
  // Each workflow has one job, which shares the id of its run.
  const job = (row: Row) => ({
    id: row.id, run_id: row.id, run_attempt: 1, run_url: `${url}/runs/${row.id}`, url: `${url}/jobs/${row.id}`,
    name: definition(row)?.job ?? row.path, workflow_name: definition(row)?.name ?? row.path,
    head_branch: row.ref.replace(/^refs\/heads\//, ""), head_sha: row.sha,
    status: state(row)[0], conclusion: state(row)[1], created_at: time(row.created), labels: definition(row)?.labels ?? [],
    runner_id: row.runner_id, runner_name: row.runner_name,
    runner_group_id: row.runner_id === null ? null : 1, runner_group_name: row.runner_id === null ? null : "Default", steps: [],
  });
  const find = (id: string) => /^\d+$/.test(id)
    ? db.query<Row, [string, number]>(`SELECT ${columns} FROM arc_runs WHERE repo_id=? AND id=?`).get(repoId, Number(id)) : null;
  function page(c: Context) {
    const number = (name: string, fallback: number, most: number) => {
      const value = Number(c.req.query(name) ?? fallback);
      return Number.isInteger(value) && value >= 1 ? Math.min(value, most) : fallback;
    };
    const size = number("per_page", 30, 100);
    return { size, skip: (number("page", 1, 1_000_000) - 1) * size };
  }

  app.get(`${base}/runs`, c => {
    const filters = ["repo_id=?"];
    const values: (string | number)[] = [repoId];
    const status = c.req.query("status");
    if (status !== undefined) {
      const matching = Object.keys(states).filter(key => states[key]!.includes(status));
      filters.push(`status IN (${matching.map(() => "?").join(",") || "NULL"})`);
      values.push(...matching);
    }
    for (const [name, filter] of [["branch", "ref='refs/heads/'||?"], ["head_sha", "sha=?"]] as const) {
      const value = c.req.query(name);
      if (value !== undefined) { filters.push(filter); values.push(value); }
    }
    const event = c.req.query("event");
    if (event !== undefined && event !== "push") filters.push("0");
    const where = filters.join(" AND ");
    const { size, skip } = page(c);
    const total = db.query<{ total: number }, (string | number)[]>(`SELECT COUNT(*) AS total FROM arc_runs WHERE ${where}`).get(...values)!.total;
    const rows = db.query<Row, (string | number)[]>(`SELECT ${columns} FROM arc_runs WHERE ${where} ORDER BY id DESC LIMIT ? OFFSET ?`).all(...values, size, skip);
    return c.json({ total_count: total, workflow_runs: rows.map(run) });
  });
  app.get(`${base}/runs/:id`, c => {
    const row = find(c.req.param("id"));
    return row ? c.json(run(row)) : error(c, 404, "Not Found");
  });
  app.get(`${base}/runs/:id/jobs`, c => {
    const row = find(c.req.param("id"));
    if (!row) return error(c, 404, "Not Found");
    const jobs = page(c).skip ? [] : [job(row)];
    return c.json({ total_count: 1, jobs });
  });
  app.get(`${base}/jobs/:id`, c => {
    const row = find(c.req.param("id"));
    return row ? c.json(job(row)) : error(c, 404, "Not Found");
  });

  app.get(`${base}/runners`, c => {
    const all = listed();
    const { size, skip } = page(c);
    return c.json({ total_count: all.length, runners: all.slice(skip, skip + size).map(describe) });
  });
  app.post(`${base}/runners/generate-jitconfig`, async c => {
    const body = await c.req.json().catch(() => null);
    if (!body || typeof body !== "object") return error(c, 400, "Problems parsing JSON");
    const { name, labels, runner_group_id: group, work_folder: folder = "_work" } = body as Record<string, unknown>;
    if (typeof name !== "string" || !/^[\w.-]{1,64}$/.test(name) || group !== 1 || typeof folder !== "string" ||
        !Array.isArray(labels) || !labels.length || labels.length > 100 ||
        !labels.every(label => typeof label === "string" && /^[\w.-]{1,64}$/.test(label))) {
      return error(c, 422, "Expected a name, runner_group_id 1 and between 1 and 100 labels");
    }
    const token = await new SignJWT({}).setSubject(name).setJti(crypto.randomUUID()).setIssuedAt()
      .setProtectedHeader({ alg: "HS256" }).sign(signingKey);
    // Checked and registered without a pause between, so that two requests cannot both pass.
    const current = listed();
    if (current.some(runner => runner.name === name)) return error(c, 409, "Already exists - A runner with the name " + name + " already exists.");
    if (current.length >= maxRunners) return error(c, 422, "Too many registered runners");
    const id = ++sequence;
    const runner: Runner = { id, name, token, labels: [...new Set(["self-hosted", ...labels as string[]])], created: Date.now(), seen: Date.now() };
    runners.set(id, runner);
    const encode = (value: unknown) => Buffer.from(JSON.stringify(value)).toString("base64");
    const settings = {
      agentId: id, agentName: name, poolId: 1, poolName: "Default", serverUrl: origin + "/broker/",
      serverUrlV2: origin + "/broker/", gitHubUrl: origin + "/" + repo, workFolder: folder,
      ephemeral: true, disableUpdate: true, useV2Flow: true,
    };
    console.info("Registered runner", id, name);
    return c.json({ runner: describe(runner), encoded_jit_config: encode({
      ".runner": encode(settings), ".credentials": encode({ scheme: "OAuthAccessToken", data: { token } }),
    }) }, 201);
  });
  const registered = (id: string) => listed().find(runner => String(runner.id) === id);
  app.get(`${base}/runners/:id`, c => {
    const runner = registered(c.req.param("id"));
    return runner ? c.json(describe(runner)) : error(c, 404, "Not Found");
  });
  app.delete(`${base}/runners/:id`, c => {
    const runner = registered(c.req.param("id"));
    if (!runner) return error(c, 404, "Not Found");
    if (runner.job) return error(c, 422, "Runner is currently running a job and cannot be deleted.");
    runners.delete(runner.id);
    return c.body(null, 204);
  });

  // What the runner itself talks to, with the credential of its registration.
  const calling = (c: Context) => {
    const authorization = c.req.header("authorization");
    return [...runners.values()].find(runner => authorization === "Bearer " + runner.token);
  };
  const inactiveLease = { source: "actions-run-service", code: 404, message: "Job lease is no longer active" };
  app.use("/broker/*", async (c, next) => {
    sweep();
    const runner = calling(c);
    if (!runner) return c.req.path === "/broker/renewjob" ? c.json(inactiveLease, 404) : c.body(null, 401);
    runner.seen = Date.now();
    await next();
  });
  app.post("/broker/session", c => {
    const runner = calling(c)!;
    runner.session = crypto.randomUUID();
    return c.json({ sessionId: runner.session });
  });
  app.delete("/broker/session", c => {
    const runner = calling(c)!;
    runner.session = undefined;
    // An ephemeral runner is gone with its one job, or when it leaves without having had one.
    if (!runner.job) runners.delete(runner.id);
    return c.body(null, 204);
  });
  app.get("/broker/message", async c => {
    const runner = calling(c)!;
    if (!runner.job && !runner.done) {
      const push = options.source.claim(runner);
      if (push) {
        runner.job = { push, jobId: crypto.randomUUID(), planId: crypto.randomUUID(), acquired: false, expires: Math.floor(Date.now() / 1000) + 900 };
        console.info("Assigned", push.sha, "to runner", runner.id, runner.name);
      }
    }
    // Sent again until it is acquired, in case the answer was lost on the way.
    if (!runner.job || runner.job.acquired) {
      await Bun.sleep(1000);
      return c.body(null, 202);
    }
    return c.json({ messageId: runner.job.push.id, messageType: "RunnerJobRequest", body: JSON.stringify({
      runner_request_id: runner.job.jobId, run_service_url: origin + "/broker/",
    }) });
  });
  app.post("/broker/acquirejob", async c => {
    const { job } = calling(c)!;
    const request = await c.req.json();
    if (!job || request.jobMessageId !== job.jobId) return c.json(inactiveLease, 404);
    // Only this runner holds the credential: asking again, after a lost answer, gets the same job.
    job.acquired = true;
    return c.json(jobMessage(origin, repo, {
      id: job.push.id, jobId: job.jobId, planId: job.planId, stepId: "", token: calling(c)!.token, expected: "success", push: job.push,
    }));
  });
  app.post("/broker/renewjob", async c => {
    const { job } = calling(c)!;
    const request = await c.req.json();
    const until = Math.floor(Date.now() / 1000) + 900;
    if (!job?.acquired || request.planId !== job.planId || request.jobId !== job.jobId || !options.source.renew(job.push, until))
      return c.json(inactiveLease, 404);
    job.expires = until;
    return c.json({ lockedUntil: new Date(until * 1000).toISOString() });
  });
  app.post("/broker/completejob", async c => {
    const runner = calling(c)!;
    const result = await c.req.json();
    if (!["succeeded", "succeededWithIssues", "failed", "canceled", "skipped", "abandoned"].includes(result.conclusion))
      return c.body(null, 400);
    // A result that was recorded is acknowledged again if the first answer was lost.
    if (runner.done && result.jobId === runner.done.jobId && result.planId === runner.done.planId) return c.json({});
    const job = runner.job;
    if (!job || result.jobId !== job.jobId || result.planId !== job.planId) return c.body(null, 409);
    runner.job = undefined;
    if (!options.source.finish(job.push, result.conclusion, JSON.stringify(result.stepResults ?? []))) {
      runners.delete(runner.id);
      return c.json(inactiveLease, 404);
    }
    console.info("Completed", job.push.sha, result.conclusion, "on runner", runner.id, runner.name);
    runner.done = { jobId: job.jobId, planId: job.planId };
    return c.json({});
  });
  app.post("/actions/build/:plan/jobs/:job/runnerresolve/actions", async c => {
    const job = calling(c)?.job;
    if (!job || c.req.param("plan") !== job.planId || c.req.param("job") !== job.jobId) return c.body(null, 403);
    const resolved = resolveActions((await c.req.json().catch(() => null))?.actions, origin, options.checkoutSha);
    return resolved ? c.json(resolved) : c.body(null, 422);
  });
  app.get("/checkout.tar.gz", c => c.body(options.archive));
}
