// Isolated ARC registration probe. Start with bun scripts/arc/probe.ts.
import { createLocalJWKSet, jwtVerify, SignJWT } from "jose";
import { checkoutSha } from "./workflow-file";
import { fixedJobs } from "./jobs";
import { Hono } from "hono";

function required(name: string) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name}`);
  return value;
}

const repo = required("ARC_REPOSITORY");
if (!/^[\w.-]+\/[\w.-]+$/.test(repo)) throw new Error("Expected owner/repository");
const issuer = required("ARC_OIDC_ISSUER");
const subjects = required("ARC_OIDC_SUBJECT").split(",");
const audience = required("ARC_OIDC_AUDIENCE");
const keys = createLocalJWKSet(await Bun.file(required("ARC_JWKS_FILE")).json());
const signingKey = crypto.getRandomValues(new Uint8Array(32));
const origin = new URL(required("ARC_ORIGIN")).origin;

async function issue(kind: string, expiresAt: number) {
  return new SignJWT({}).setSubject(repo).setIssuer(origin).setAudience(kind)
    .setIssuedAt().setExpirationTime(expiresAt).setProtectedHeader({ alg: "HS256" }).sign(signingKey);
}

const app = new Hono();
app.use("*", async (c, next) => {
  await next();
  if (c.res.status !== 202) console.info(c.req.method, c.req.path, c.res.status);
});
app.post(`/api/v3/repos/${repo}/actions/runners/registration-token`, async c => {
  const match = /^Bearer (\S+)$/.exec(c.req.header("authorization") ?? "");
  if (!match) return c.body(null, 401);
  try {
    const { payload } = await jwtVerify(match[1], keys, {
      issuer, audience, algorithms: ["RS256"], requiredClaims: ["exp"],
    });
    if (!subjects.includes(payload.sub ?? "")) return c.body(null, 401);
    console.info("Verified workload", payload.sub, "issued", payload.iat, "expires", payload.exp);
    const expiry = Math.min(payload.exp!, Math.floor(Date.now() / 1000) + 300);
    return c.json({ token: await issue("registration", expiry), expires_at: new Date(expiry * 1000).toISOString() }, 201);
  } catch {
    return c.body(null, 401);
  }
});

app.post("/api/v3/actions/runner-registration", async c => {
  const match = /^RemoteAuth (\S+)$/.exec(c.req.header("authorization") ?? "");
  if (!match) return c.body(null, 401);
  try {
    const { payload } = await jwtVerify(match[1], signingKey, {
      issuer: origin, audience: "registration", subject: repo, algorithms: ["HS256"],
    });
    const request = await c.req.json();
    if (request.url !== `${process.env.ARC_BOOTSTRAP_ORIGIN ?? origin}/${repo}` || request.runner_event !== "register") return c.body(null, 403);
    return c.json({ url: origin, token: await issue("scale-set", payload.exp!) });
  } catch {
    return c.body(null, 401);
  }
});

app.use("/_apis/*", async (c, next) => {
  const match = /^Bearer (\S+)$/.exec(c.req.header("authorization") ?? "");
  if (!match) return c.body(null, 401);
  try {
    await jwtVerify(match[1], signingKey, { issuer: origin, audience: "scale-set", subject: repo, algorithms: ["HS256"] });
  } catch {
    return c.body(null, 401);
  }
  await next();
});

app.get("/_apis/runtime/runnergroups/", c => {
  const groups = c.req.query("groupName") === "Default" ? [{ id: 1, name: "Default", isDefaultGroup: true }] : [];
  return c.json({ count: groups.length, value: groups });
});

// Only the default group and one scale set are needed for this probe.
type ScaleSet = { id: number; name: string; runnerGroupId: number; runnerGroupName: string };
let scaleSet: ScaleSet | undefined;
const sets = "/_apis/runtime/runnerscalesets";
app.get(sets, c => {
  const matches = scaleSet && (!c.req.query("name") || scaleSet.name === c.req.query("name")) ? [scaleSet] : [];
  return c.json({ count: matches.length, value: matches });
});
app.post(sets, async c => {
  const data = await c.req.json();
  if (typeof data.name !== "string" || data.runnerGroupId !== 1) return c.body(null, 400);
  if (scaleSet) return c.body(null, 409);
  scaleSet = { id: 1, name: data.name, runnerGroupId: 1, runnerGroupName: "Default" };
  return c.json(scaleSet);
});

app.get(`${sets}/1`, c => scaleSet ? c.json(scaleSet) : c.body(null, 404));

async function pushOptions(id: string) {
  const { pushSource } = await import("./workflows");
  const archive = await Bun.file(required("ARC_CHECKOUT_ARCHIVE")).arrayBuffer();
  if (new Bun.CryptoHasher("sha256").update(archive).digest("hex") !== "d208694f0c6bafcc85c43bf998637d17c10ff2a09d807325ed8f31a1d86e299d")
    throw Error("Unexpected checkout archive digest");
  return { source: pushSource(id, repo, required("ARC_SCALE_SET")), archive, checkoutSha };
}
const jobs = fixedJobs(app, origin, repo, process.env.ARC_PUSH_REPO_ID === undefined ? undefined : await pushOptions(required("ARC_PUSH_REPO_ID")));
if (process.env.ARC_PUSH_REPO_ID === undefined) {
  process.on("SIGUSR1", () => void jobs.enqueueFixed("success"));
  process.on("SIGUSR2", () => void jobs.enqueueFixed("failure"));
}
let session: { id: string; token: string; expires: number } | undefined;
app.post(`${sets}/1/sessions`, c => {
  if (!scaleSet) return c.body(null, 404);
  session = { id: crypto.randomUUID(), token: crypto.randomUUID(), expires: Date.now() + 300_000 };
  return c.json({
    sessionId: session.id, runnerScaleSet: scaleSet, statistics: { totalAssignedJobs: jobs.assigned() },
    messageQueueUrl: `${origin}/queue/${session.id}`, messageQueueAccessToken: session.token,
  });
});

app.get("/queue/:id", async c => {
  if (!session || c.req.param("id") !== session.id || Date.now() >= session.expires ||
      c.req.header("authorization") !== `Bearer ${session.token}`) return c.body(null, 401);
  const last = Number(c.req.query("lastMessageId") || 0);
  if (last === jobs.revision()) await jobs.wait();
  if (last < jobs.revision()) {
    return c.json({ messageId: jobs.revision(), messageType: "RunnerScaleSetJobMessages", body: "[]",
      statistics: { totalAssignedJobs: jobs.assigned() } });
  }
  return c.body(null, 202);
});
app.delete("/queue/:id/:message", c => {
  if (!session || session.id !== c.req.param("id") || Date.now() >= session.expires ||
      c.req.header("authorization") !== `Bearer ${session.token}`) return c.body(null, 401);
  jobs.acknowledge(Number(c.req.param("message")));
  return c.body(null, 204);
});
app.delete(`${sets}/1/sessions/:id`, c => {
  if (session?.id === c.req.param("id")) session = undefined;
  return c.body(null, 204);
});
app.patch(`${sets}/1/sessions/:id`, c => {
  if (!session || session.id !== c.req.param("id")) return c.body(null, 404);
  session.token = crypto.randomUUID();
  session.expires = Date.now() + 300_000;
  return c.json({ sessionId: session.id, messageQueueUrl: `${origin}/queue/${session.id}`,
    messageQueueAccessToken: session.token, statistics: { totalAssignedJobs: jobs.assigned() } });
});

export default { hostname: "127.0.0.1", port: Number(new URL(origin).port), fetch: app.fetch };
