import { expect, spyOn, test } from "bun:test";
import { Hono } from "hono";
import { fixedJobs } from "../scripts/arc/jobs";
import { parseWorkflow, readWorkflow } from "../scripts/arc/workflow-file";

test("workflow size is bounded even without a Content-Length header", async () => {
  const chunk = new Uint8Array(64 * 1024);
  let canceled = false;
  const stream = new ReadableStream({ pull(controller) { controller.enqueue(chunk); }, cancel() { canceled = true; } });
  expect(await readWorkflow(new Response(stream))).toBeNull();
  expect(canceled).toBe(true);
  const limit = "x".repeat(1024 * 1024);
  expect((await readWorkflow(new Response(limit)))?.length).toBe(limit.length);
});

test("one acquisition wins, renewal extends the actual lease, and abandoned fixed jobs release demand", async () => {
  const app = new Hono();
  const jobs = fixedJobs(app, "http://localhost", "demo/project");
  const start = Date.now();
  const clock = spyOn(Date, "now").mockReturnValue(start);
  try {
    await jobs.enqueueFixed("success");
    const response = await app.request("/_apis/runtime/runnerscalesets/1/generatejitconfig", {
      method: "POST", body: JSON.stringify({ name: "test-runner" }),
    });
    const config = JSON.parse(Buffer.from((await response.json()).encodedJITConfig, "base64").toString());
    const { data } = JSON.parse(Buffer.from(config[".credentials"], "base64").toString());
    const headers = { authorization: "Bearer " + data.token };
    const notice = await (await app.request("/broker/message", { headers })).json();
    const jobId = JSON.parse(notice.body).runner_request_id;
    const post = (path: string, body: unknown) => app.request("/broker/" + path, {
      method: "POST", headers, body: JSON.stringify(body),
    });
    const attempts = await Promise.all([1, 2].map(() => post("acquirejob", { jobMessageId: jobId })));
    expect(attempts.map(r => r.status).sort()).toEqual([200, 409]);
    expect(await attempts.find(r => !r.ok)!.json()).toMatchObject({ source: "actions-run-service", code: 409 });
    const payload = await attempts.find(r => r.ok)!.json();
    const identity = { planId: payload.plan.planId, jobId };
    clock.mockReturnValue(start + 14 * 60_000);
    expect((await post("renewjob", { ...identity, jobId: "other" })).status).toBe(404);
    const renewed = await post("renewjob", identity);
    const deadline = Date.parse((await renewed.json()).lockedUntil);
    expect(deadline).toBeGreaterThan(start + 15 * 60_000);
    clock.mockReturnValue(start + 16 * 60_000);
    expect((await post("session", {})).status).toBe(200);
    clock.mockReturnValue(deadline + 1);
    expect(await (await post("renewjob", identity)).json()).toMatchObject({ source: "actions-run-service", code: 404 });
    await Bun.sleep(1100);
    expect(jobs.assigned()).toBe(0);
    jobs.acknowledge(jobs.revision());
    await jobs.enqueueFixed("failure");
    expect(jobs.assigned()).toBe(1);
  } finally {
    clock.mockRestore();
  }
});

test("workflow aliases cannot expand the queued step data beyond the size limit", () => {
  const workflow = "on: push\njobs:\n  test:\n    runs-on: probe-set\n    steps:\n" +
    "      - &step {run: " + "a".repeat(65536) + "}\n" + "      - *step\n".repeat(16);
  expect(() => parseWorkflow(workflow, "test.yml", "probe-set")).toThrow();
});
