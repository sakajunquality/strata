// GitHub-compatible runner API for one repository. Start with bun scripts/arc/github-api.ts.
import { Hono } from "hono";
import { repoById } from "../../server/db";
import { registeredRunners } from "./runners";
import { checkoutArchive, checkoutSha } from "./workflow-file";
import { pushSource } from "./workflows";

function required(name: string) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name}`);
  return value;
}

// Where controllers and runners reach this service.
const origin = new URL(required("ARC_ORIGIN")).origin;
const id = required("ARC_PUSH_REPO_ID");
const repository = repoById(id);
if (!repository) throw new Error("ARC_PUSH_REPO_ID names no repository of the hub");

const app = new Hono();
app.use("*", async (c, next) => {
  await next();
  if (c.res.status !== 202) console.info(c.req.method, JSON.stringify(c.req.path), c.res.status);
});
// Read before pushes are followed: a wrong archive stops the service with nothing queued.
const archive = await checkoutArchive(required("ARC_CHECKOUT_ARCHIVE"));
registeredRunners(app, origin, id, { source: pushSource(id, `${repository.owner_name}/${repository.name}`), archive, checkoutSha });

// A container platform says where to listen; elsewhere it is the port of the origin, on loopback.
export default {
  hostname: process.env.ARC_LISTEN_HOST || "127.0.0.1",
  port: Number(process.env.PORT || new URL(origin).port || 80), fetch: app.fetch,
};
