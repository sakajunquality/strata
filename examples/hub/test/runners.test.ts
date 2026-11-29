// The GitHub-compatible runner API, driven as a controller and then as the runner it registered.
import { expect, spyOn, test } from "bun:test";
import { Hono } from "hono";

process.env.HUB_DB = ":memory:";
const { db, now } = await import("../server/db");
const { createToken } = await import("../server/auth");
const { registeredRunners } = await import("../scripts/arc/runners");
const { pushQueue } = await import("../scripts/arc/workflows");
const { parseWorkflow } = await import("../scripts/arc/workflow-file");

function account(name: string) {
  const { lastInsertRowid } = db.run("INSERT INTO owners (name, kind, created_at) VALUES (?, 'user', ?)", [name, now()]);
  return { authorization: "Bearer " + createToken(Number(lastInsertRowid), "test"), id: Number(lastInsertRowid) };
}
const owner = account("jit-owner");
const stranger = account("jit-stranger");
function repository(name: string, isPrivate: number) {
  const id = crypto.randomUUID();
  db.run("INSERT INTO repos (id, owner_id, name, private, created_at) VALUES (?, ?, ?, ?, ?)", [id, owner.id, name, isPrivate, now()]);
  return id;
}
function queue(repo: string, cursor: string, runsOn: string) {
  const workflow = parseWorkflow(`name: Build\non: push\njobs:\n  check:\n    runs-on: ${runsOn}\n    steps:\n      - run: echo ok\n`, "build.yml");
  db.run("INSERT INTO arc_runs(repo_id,cursor,ref,sha,path,workflow,status,created) VALUES(?,?,'refs/heads/main',?,'.github/workflows/build.yml',?,'queued',?)",
    [repo, cursor, cursor.repeat(40).slice(0, 40), JSON.stringify(workflow), now()]);
}
function service(repo: string) {
  const app = new Hono();
  registeredRunners(app, "http://actions.test", repo, { source: pushQueue(repo), archive: new ArrayBuffer(0), checkoutSha: "0".repeat(40) });
  return (method: string, path: string, authorization?: string, body?: unknown) => app.request(path, {
    method, headers: authorization ? { authorization } : {}, body: body === undefined ? undefined : JSON.stringify(body),
  });
}
const decode = (text: string) => JSON.parse(Buffer.from(text, "base64").toString());

test("runs-on takes one label or several, and a scale set only its own name", () => {
  const workflow = (runsOn: string) => `on: push\njobs:\n  a:\n    runs-on: ${runsOn}\n    steps:\n      - run: echo ok\n`;
  expect(parseWorkflow(workflow("[self-hosted, linux]"), "a.yml")?.labels).toEqual(["self-hosted", "linux"]);
  expect(parseWorkflow(workflow("pool"), "a.yml", "pool")?.labels).toEqual(["pool"]);
  expect(() => parseWorkflow(workflow("other"), "a.yml", "pool")).toThrow();
  expect(() => parseWorkflow(workflow("${{ matrix.os }}"), "a.yml")).toThrow();
  expect(() => parseWorkflow(workflow("[]"), "a.yml")).toThrow();
});

test("a controller finds a queued job, registers a runner for it, and the runner runs it", async () => {
  const repo = repository("project", 1);
  const call = service(repo);
  const actions = "/api/v3/repos/jit-owner/project/actions";
  queue(repo, "a", "[self-hosted, gpu]");
  queue(repo, "b", "small");

  // A private repository is not said to exist to those who cannot read it.
  expect((await call("GET", `${actions}/runs`)).status).toBe(404);
  expect((await call("GET", `${actions}/runs`, stranger.authorization)).status).toBe(404);
  expect((await call("POST", `${actions}/runners/generate-jitconfig`, stranger.authorization, {})).status).toBe(404);

  const queued = await (await call("GET", `${actions}/runs?status=queued&per_page=1`, owner.authorization)).json();
  expect(queued.total_count).toBe(2);
  expect(queued.workflow_runs).toHaveLength(1);
  expect(queued.workflow_runs[0]).toMatchObject({ name: "Build", event: "push", head_branch: "main", status: "queued", conclusion: null });
  expect((await (await call("GET", `${actions}/runs?status=in_progress`, owner.authorization)).json()).total_count).toBe(0);
  expect((await (await call("GET", `${actions}/runs?head_sha=${"a".repeat(40)}`, owner.authorization)).json()).total_count).toBe(1);
  const first = (await (await call("GET", `${actions}/runs?status=queued`, "token " + owner.authorization.slice(7))).json()).workflow_runs[1];
  const { jobs } = await (await call("GET", `${actions}/runs/${first.id}/jobs`, owner.authorization)).json();
  expect(jobs[0]).toMatchObject({ run_id: first.id, name: "check", status: "queued", labels: ["self-hosted", "gpu"], runner_id: null });

  const register = (name: string, labels: unknown) => call("POST", `${actions}/runners/generate-jitconfig`, owner.authorization, { name, labels, runner_group_id: 1 });
  expect((await register("bad name", ["gpu"])).status).toBe(422);
  expect((await register("jit-1", [])).status).toBe(422);
  const created = await register("jit-1", ["gpu"]);
  expect(created.status).toBe(201);
  const registration = await created.json();
  expect(registration.runner).toMatchObject({ name: "jit-1", status: "offline", busy: false });
  expect(registration.runner.labels.map((label: { name: string }) => label.name)).toEqual(["self-hosted", "gpu"]);
  expect((await register("jit-1", ["gpu"])).status).toBe(409);
  const config = decode(registration.encoded_jit_config);
  expect(decode(config[".runner"])).toMatchObject({ agentName: "jit-1", serverUrlV2: "http://actions.test/broker/", ephemeral: true });
  const runner = "Bearer " + decode(config[".credentials"]).data.token;

  expect((await call("GET", "/broker/message", owner.authorization)).status).toBe(401);
  expect((await call("POST", "/broker/session", runner, {})).status).toBe(200);
  // The older run asks for labels this runner has; the other asks for one it lacks.
  const notice = await (await call("GET", "/broker/message", runner)).json();
  const jobId = JSON.parse(notice.body).runner_request_id;
  const listed = await (await call("GET", `${actions}/runners`, owner.authorization)).json();
  expect(listed).toMatchObject({ total_count: 1, runners: [{ id: registration.runner.id, status: "online", busy: true }] });
  expect((await call("DELETE", `${actions}/runners/${registration.runner.id}`, owner.authorization)).status).toBe(422);
  expect((await call("POST", "/broker/acquirejob", runner, { jobMessageId: "other" })).status).toBe(404);
  const message = await (await call("POST", "/broker/acquirejob", runner, { jobMessageId: jobId })).json();
  expect(message.steps[0].inputs.map[0].value).toBe("echo ok");
  expect((await (await call("POST", "/broker/acquirejob", runner, { jobMessageId: jobId })).json()).jobId).toBe(jobId);
  const running = await (await call("GET", `${actions}/jobs/${first.id}`, owner.authorization)).json();
  expect(running).toMatchObject({ status: "in_progress", runner_id: registration.runner.id, runner_name: "jit-1" });
  const identity = { planId: message.plan.planId, jobId };
  expect((await call("POST", "/broker/renewjob", runner, identity)).status).toBe(200);
  expect((await call("POST", "/broker/completejob", runner, { ...identity, conclusion: "succeeded" })).status).toBe(200);
  expect((await call("POST", "/broker/completejob", runner, { ...identity, conclusion: "failed" })).status).toBe(200);
  expect((await call("DELETE", "/broker/session", runner)).status).toBe(204);

  // The runner went with its job; what it ran stays on record.
  expect((await (await call("GET", `${actions}/runners`, owner.authorization)).json()).total_count).toBe(0);
  expect((await call("GET", "/broker/message", runner)).status).toBe(401);
  expect(await (await call("GET", `${actions}/runs/${first.id}`, owner.authorization)).json()).toMatchObject({ status: "completed", conclusion: "success" });
  expect((await (await call("GET", `${actions}/runs?status=success`, owner.authorization)).json()).total_count).toBe(1);
  expect(await (await call("GET", `${actions}/jobs/${first.id}`, owner.authorization)).json()).toMatchObject({ conclusion: "success", runner_name: "jit-1" });

  // Neither is a run taken that does not say which labels it needs, as those queued for a scale set once did not.
  db.run("INSERT INTO arc_runs(repo_id,cursor,ref,sha,path,workflow,status) VALUES(?,'old','refs/heads/main','old','old.yml',?,'queued')",
    [repo, JSON.stringify({ name: "Old", job: "old", steps: [{ run: "true" }] })]);
  // A scale set takes neither of the runs queued for other labels, only the one that names none.
  expect(pushQueue(repo, "probe-set").claim()?.path).toBe("old.yml");
  db.run("UPDATE arc_runs SET status='succeeded',checkout_hash=NULL WHERE repo_id=? AND path='old.yml'", [repo]);
  expect(pushQueue(repo, "probe-set").claim()).toBeNull();
  expect(pushQueue(repo, "small").claim()?.sha).toBe("b".repeat(40));
  db.run("UPDATE arc_runs SET status='queued',checkout_hash=NULL WHERE repo_id=? AND sha=?", [repo, "b".repeat(40)]);
  // A runner without the label the remaining job asks for is given nothing, and can be removed.
  const idle = await (await register("jit-2", ["gpu"])).json();
  const idleRunner = "Bearer " + decode(decode(idle.encoded_jit_config)[".credentials"]).data.token;
  expect((await call("GET", "/broker/message", idleRunner)).status).toBe(202);
  expect((await call("DELETE", `${actions}/runners/${idle.runner.id}`, owner.authorization)).status).toBe(204);
  expect((await call("GET", "/broker/message", idleRunner)).status).toBe(401);
  expect((await call("GET", `${actions}/runners/${idle.runner.id}`, owner.authorization)).status).toBe(404);
});

test("anyone may read the runs of a public repository, but only its admins manage runners", async () => {
  const repo = repository("open", 0);
  const call = service(repo);
  const actions = "/api/v3/repos/jit-owner/open/actions";
  queue(repo, "c", "small");
  expect((await (await call("GET", `${actions}/runs`)).json()).total_count).toBe(1);
  expect((await call("GET", `${actions}/runners`, stranger.authorization)).status).toBe(403);
  expect((await call("POST", `${actions}/runners/generate-jitconfig`, stranger.authorization, { name: "x", labels: ["small"], runner_group_id: 1 })).status).toBe(403);
  expect((await call("GET", `${actions}/runners`, owner.authorization)).status).toBe(200);
});

test("permissions, leases and registrations are checked as they stand, not as they stood", async () => {
  const repo = repository("shifting", 0);
  const call = service(repo);
  const actions = "/api/v3/repos/jit-owner/shifting/actions";
  queue(repo, "d", "small");
  expect((await call("GET", `${actions}/runs`)).status).toBe(200);
  db.run("UPDATE repos SET private=1 WHERE id=?", [repo]);
  expect((await call("GET", `${actions}/runs`)).status).toBe(404);

  // A job whose runner an earlier process registered: nobody here holds its lease.
  db.run("UPDATE arc_runs SET status='running',expires=? WHERE repo_id=?", [now() - 1, repo]);
  const runs = await (await call("GET", `${actions}/runs`, owner.authorization)).json();
  expect(runs.workflow_runs[0]).toMatchObject({ status: "completed", conclusion: "cancelled" });

  const register = (name: string) => call("POST", `${actions}/runners/generate-jitconfig`, owner.authorization, { name, labels: ["none"], runner_group_id: 1 });
  const both = await Promise.all([register("twin"), register("twin")]);
  expect(both.map(response => response.status).sort()).toEqual([201, 409]);

  // Asking for work does not keep a runner that is never given any.
  const registration = await both.find(response => response.ok)!.json();
  const runner = "Bearer " + decode(decode(registration.encoded_jit_config)[".credentials"]).data.token;
  const start = Date.now();
  const clock = spyOn(Date, "now").mockReturnValue(start + 59 * 60_000);
  try {
    expect((await call("GET", "/broker/message", runner)).status).toBe(202);
    clock.mockReturnValue(start + 61 * 60_000);
    expect((await call("GET", "/broker/message", runner)).status).toBe(401);
  } finally {
    clock.mockRestore();
  }
});
